use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use percent_encoding::percent_decode_str;
use peryx_core::Digest;
use peryx_driver::discovery::BaseUrl;
use peryx_driver::rate_limit::RouteClass;
use peryx_driver::serving::IndexedProtocolDriver;
use peryx_driver::{Index, IndexKind, ServingState};
use peryx_ha::ArtifactSource;
use peryx_identity::{Action, BasicCredentials, Denial, ResourceMatch, authorize, parse_basic, strip_auth_scheme};
use peryx_index::serving::flight_gate;
use peryx_index::{composed_indexes, leaf_order};
use peryx_policy::PolicyAction;
use serde_json::json;

use crate::Npm;
use crate::cache::{self, MAX_TARBALL};
use crate::package::{
    Package, Publication, basename, parse_path, publication, rewrite_manifest, valid_component, valid_tag,
};
use crate::store::{Record, check_digest, key};

#[async_trait]
impl IndexedProtocolDriver for Npm {
    fn classify_route(&self, path: &str) -> RouteClass {
        if percent_decode_str(path)
            .decode_utf8_lossy()
            .trim_end_matches('/')
            .rsplit_once("/-/")
            .is_some_and(|(_, file)| file.strip_suffix(".tgz").is_some() && !file.contains('/'))
        {
            RouteClass::Artifact
        } else {
            RouteClass::Metadata
        }
    }

    async fn get(
        &self,
        state: Arc<ServingState>,
        position: usize,
        rest: String,
        uri: Uri,
        headers: HeaderMap,
        method: Method,
    ) -> Response {
        if rest == "-/v1/search" {
            return crate::search::search(state, position, uri, credentials(&headers))
                .await
                .unwrap_or_else(error);
        }
        read(&state, position, &rest, &uri, &headers, method == Method::HEAD)
            .await
            .unwrap_or_else(error)
    }

    async fn put(&self, state: Arc<ServingState>, request: Request) -> Response {
        write(&state, request).await.unwrap_or_else(error)
    }

    async fn post(&self, state: Arc<ServingState>, path: String, request: Request) -> Response {
        crate::audit::bulk(&state, &path, request).await.unwrap_or_else(error)
    }

    async fn delete(&self, state: Arc<ServingState>, request: Request) -> Response {
        write(&state, request).await.unwrap_or_else(error)
    }
}

fn error(status: StatusCode) -> Response {
    (status, Json(json!({"error": status.canonical_reason()}))).into_response()
}

pub fn credentials(headers: &HeaderMap) -> Option<BasicCredentials> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    strip_auth_scheme(value, "Bearer")
        .map(|token| BasicCredentials {
            user: "npm".to_owned(),
            password: token.to_owned(),
        })
        .or_else(|| parse_basic(value))
}

pub fn permit(
    state: &ServingState,
    index: &Index,
    credential: Option<&BasicCredentials>,
    name: &str,
    action: Action,
) -> Result<(), StatusCode> {
    let identity = index.acl.identify_credentials(credential, (state.clock)());
    authorize(&identity.principal, &index.acl, ResourceMatch::Pattern(name), action).map_err(
        |denial| match denial {
            Denial::Unauthenticated => StatusCode::UNAUTHORIZED,
            Denial::Forbidden | Denial::Unavailable => StatusCode::FORBIDDEN,
        },
    )?;
    let action = if action == Action::Read {
        PolicyAction::Serve
    } else {
        PolicyAction::Upload
    };
    index
        .policy
        .check_resource(action, name)
        .map_err(|_| StatusCode::FORBIDDEN)
}

async fn read(
    state: &ServingState,
    position: usize,
    path: &str,
    uri: &Uri,
    headers: &HeaderMap,
    head: bool,
) -> Result<Response, StatusCode> {
    let path = percent_decode_str(path)
        .decode_utf8()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if path == "-/ping" {
        return Ok(Json(json!({})).into_response());
    }
    if path == "-/whoami" {
        let subject = identify(state, position, credentials(headers).as_ref()).ok_or(StatusCode::UNAUTHORIZED)?;
        return Ok(Json(json!({"username":subject})).into_response());
    }
    let tags = path
        .strip_prefix("-/package/")
        .and_then(|s| s.strip_suffix("/dist-tags"));
    let attestation = path
        .strip_prefix("-/npm/v1/attestations/")
        .and_then(|s| s.rsplit_once('@'));
    let target = attestation.map_or_else(|| tags.unwrap_or(&path), |(name, _)| name);
    let (name, rest) = parse_path(target).ok_or(StatusCode::NOT_FOUND)?;
    let credential = credentials(headers);
    let composed = composed_indexes(&state.indexes, position);
    for &pos in &composed {
        permit(state, state.index_at(pos), credential.as_ref(), name, Action::Read)?;
    }
    let requested = rest
        .strip_prefix("-/")
        .and_then(|file| file.strip_prefix(basename(name)))
        .and_then(|s| s.strip_prefix('-'))
        .and_then(|s| s.strip_suffix(".tgz"));
    for leaf in leaf_order(&state.indexes, &[position]) {
        let index = state.index_at(leaf);
        if matches!(index.kind, IndexKind::Cached { .. }) {
            for &pos in &composed {
                state
                    .index_at(pos)
                    .policy
                    .check_resource(PolicyAction::Cached, name)
                    .map_err(|_| StatusCode::FORBIDDEN)?;
            }
        }
        let key = key(index, name);
        let _guard = flight_gate(&state.cache.inflight, &key).lock().await;
        let Some(mut record) = cache::load(state, index, &key, name, requested).await? else {
            continue;
        };
        if let Some((_, version)) = attestation {
            return record
                .attestations
                .remove(version)
                .map(|data| Json(data).into_response())
                .ok_or(StatusCode::NOT_FOUND);
        }
        if tags.is_some() && rest.is_empty() {
            return Ok(Json(record.package.tags).into_response());
        }
        if rest.starts_with("-/") {
            let version = requested
                .filter(|v| record.package.versions.contains_key(*v))
                .ok_or(StatusCode::NOT_FOUND)?;
            if let Some(hex) = record.blobs.get(version) {
                let digest = Digest::from_hex(hex).ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
                let source = if matches!(index.kind, IndexKind::Cached { .. }) {
                    ArtifactSource::Proxy
                } else {
                    ArtifactSource::Hosted
                };
                match tarball(state, &digest, source, &composed, name, head).await {
                    Err(StatusCode::NOT_FOUND) if source.has_upstream() => {}
                    response => return response,
                }
            }
            let bytes = cache::download(state, index, &mut record, version, &key, &composed).await?;
            return Ok(download_response(
                bytes.len() as u64,
                if head { Body::empty() } else { Body::from(bytes) },
            ));
        }
        let base = BaseUrl::from_request(headers, uri, false).ok_or(StatusCode::BAD_REQUEST)?;
        let mut root = base.join(&format!("/{}", state.index_at(position).route));
        if state.tls_terminated && root.starts_with("http:") {
            root.insert(4, 's');
        }
        return metadata(record, &root, rest);
    }
    Err(StatusCode::NOT_FOUND)
}

fn metadata(mut record: Record, root: &str, requested: &str) -> Result<Response, StatusCode> {
    let package = &mut record.package;
    let rewrite = |version: &str, manifest: &mut serde_json::Value| {
        rewrite_manifest(
            root,
            &package.name,
            version,
            manifest,
            record.attestations.contains_key(version),
        );
    };
    if requested.is_empty() {
        for (version, manifest) in &mut package.versions {
            rewrite(version, manifest);
        }
        return Ok(Json(record.package).into_response());
    }
    let version = package.tags.get(requested).map_or(requested, String::as_str);
    let mut manifest = package.versions.remove(version).ok_or(StatusCode::NOT_FOUND)?;
    rewrite(version, &mut manifest);
    Ok(Json(manifest).into_response())
}

async fn tarball(
    state: &ServingState,
    digest: &Digest,
    source: ArtifactSource,
    composed: &[usize],
    name: &str,
    head: bool,
) -> Result<Response, StatusCode> {
    check_digest(state, digest)?;
    let meta = if let Some(meta) = state
        .blobs
        .head(digest)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        meta
    } else {
        let meta = state
            .ensure_blob_local(digest)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .ok_or(StatusCode::NOT_FOUND)?;
        state.meta.record_committed_placement(digest.as_str(), source);
        crate::search::placed(state, digest.as_str());
        meta
    };
    for &position in composed {
        state
            .index_at(position)
            .policy
            .check_size(PolicyAction::Serve, name, meta.bytes)
            .map_err(|_| StatusCode::FORBIDDEN)?;
    }
    let body = if head {
        Body::empty()
    } else {
        peryx_driver::body::blob_read(
            state
                .blobs
                .open(digest, None)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        )
    };
    Ok(download_response(meta.bytes, body))
}

fn download_response(size: u64, body: Body) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
        ],
        body,
    )
        .into_response()
}

async fn write(state: &ServingState, request: Request) -> Result<Response, StatusCode> {
    let (parts, body) = request.into_parts();
    let (position, path) = state
        .resolve_position(parts.uri.path().trim_start_matches('/'))
        .ok_or(StatusCode::NOT_FOUND)?;
    let index = state.index_at(position);
    let path = percent_decode_str(path)
        .decode_utf8()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if parts.method == Method::PUT
        && let Some(user) = path.strip_prefix("-/user/org.couchdb.user:")
    {
        return login(state, position, user, body).await;
    }
    let tags = path.strip_prefix("-/package/");
    let (name, rest) = parse_path(tags.unwrap_or(&path)).ok_or(StatusCode::BAD_REQUEST)?;
    let revision = rest.strip_prefix("-rev/").filter(|_| tags.is_none());
    let tag = match tags {
        Some(_) => Some(
            rest.strip_prefix("dist-tags/")
                .filter(|tag| {
                    if parts.method == Method::DELETE {
                        valid_component(tag)
                    } else {
                        valid_tag(tag)
                    }
                })
                .ok_or(StatusCode::BAD_REQUEST)?,
        ),
        None if revision.is_some() => None,
        None if parts.method == Method::DELETE && rest.starts_with("-/") => return Err(StatusCode::NOT_FOUND),
        None if rest.is_empty() && parts.method == Method::PUT => None,
        None => return Err(StatusCode::METHOD_NOT_ALLOWED),
    };
    let hosted = match index.kind {
        IndexKind::Hosted { .. } => index,
        IndexKind::Virtual {
            write_target: Some(pos),
            ..
        } => state.index_at(pos),
        _ => return Err(StatusCode::METHOD_NOT_ALLOWED),
    };
    let action = if revision.is_some() {
        Action::Delete
    } else {
        Action::Write
    };
    permit(state, hosted, credentials(&parts.headers).as_ref(), name, action)?;
    index
        .policy
        .check_resource(PolicyAction::Upload, name)
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let key = key(hosted, name);
    if let Some(revision) = revision {
        if !matches!(hosted.kind, IndexKind::Hosted { volatile: true }) {
            return Err(StatusCode::FORBIDDEN);
        }
        let update = if parts.method == Method::DELETE {
            None
        } else {
            let bytes = to_bytes(body, 32 * 1024 * 1024)
                .await
                .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
            Some(serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?)
        };
        let _guard = flight_gate(&state.cache.inflight, &key).lock().await;
        Record::load(&state.meta, &key)?
            .ok_or(StatusCode::NOT_FOUND)?
            .unpublish(state, hosted, revision, update)
            .await?;
        return Ok(Json(json!({"ok":true})).into_response());
    }
    if let Some(tag) = tag {
        let version = if parts.method == Method::DELETE {
            None
        } else {
            let bytes = to_bytes(body, 1024).await.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
            Some(serde_json::from_slice::<String>(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?)
        };
        let _guard = flight_gate(&state.cache.inflight, &key).lock().await;
        let mut record = Record::load(&state.meta, &key)?.ok_or(StatusCode::NOT_FOUND)?;
        if let Some(version) = version {
            if !record.package.versions.contains_key(&version) {
                return Err(StatusCode::NOT_FOUND);
            }
            record.package.tags.insert(tag.to_owned(), version);
        } else {
            record.package.tags.remove(tag).ok_or(StatusCode::NOT_FOUND)?;
        }
        record.edit(state, &key).await?;
        return Ok(Json(json!({"ok":true})).into_response());
    }
    publish(state, index, hosted, name, key, body).await
}

async fn publish(
    state: &ServingState,
    index: &Index,
    hosted: &Index,
    name: &str,
    key: String,
    body: Body,
) -> Result<Response, StatusCode> {
    let body = to_bytes(body, MAX_TARBALL * 4 / 3 + 1024 * 1024)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let document: Publication = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let operation = format!("{key}:{}", Digest::of(&body).as_str());
    drop(body);
    if document.attachments.is_none() {
        return deprecate(state, &key, name, document.package).await;
    }
    let (package, bytes, provenance) = publication(name, document).ok_or(StatusCode::BAD_REQUEST)?;
    let limit = [index, hosted]
        .iter()
        .filter_map(|target| target.policy.max_artifact_size())
        .min()
        .unwrap_or(u64::MAX);
    if bytes.len() as u64 > limit.min(MAX_TARBALL as u64) {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let _guard = flight_gate(&state.cache.inflight, &key).lock().await;
    let mut record = Record::load(&state.meta, &key)?.unwrap_or_default();
    let (version, manifest) = package.versions.into_iter().next().expect("one published version");
    if record.package.versions.contains_key(&version) {
        crate::commit::retry(state, name, &operation, bytes, record.blobs[&version].as_str()).await?;
    } else {
        record.package.name = package.name;
        record.package.fields.extend(package.fields);
        let date = time::OffsetDateTime::from_unix_timestamp((state.clock)())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        record.package.time.insert(version.clone(), date.into());
        record.package.versions.insert(version.clone(), manifest);
        if let Some(bundle) = provenance {
            record.attestations.insert(version.clone(), bundle);
        }
        record.package.tags.extend(package.tags);
        record.package.revise();
        record
            .publish(state, index, hosted, &version, bytes, &operation)
            .await?;
    }
    Ok((StatusCode::CREATED, Json(json!({"ok":true,"id":name}))).into_response())
}

async fn deprecate(state: &ServingState, key: &str, name: &str, update: Package) -> Result<Response, StatusCode> {
    if update.name != name || !update.fields.contains_key("_rev") {
        return Err(StatusCode::BAD_REQUEST);
    }
    let _guard = flight_gate(&state.cache.inflight, key).lock().await;
    let mut record = Record::load(&state.meta, key)?.ok_or(StatusCode::NOT_FOUND)?;
    if update.fields.get("_rev") != record.package.fields.get("_rev")
        || !update.versions.keys().eq(record.package.versions.keys())
    {
        return Err(StatusCode::CONFLICT);
    }
    for (version, manifest) in &mut record.package.versions {
        if let Some(message) = update.versions[version].get("deprecated") {
            if !message.is_string() {
                return Err(StatusCode::BAD_REQUEST);
            }
            manifest["deprecated"] = message.clone();
        }
    }
    record.edit(state, key).await?;
    Ok(Json(json!({"ok":true})).into_response())
}

fn identify(state: &ServingState, position: usize, credentials: Option<&BasicCredentials>) -> Option<String> {
    for pos in composed_indexes(&state.indexes, position) {
        let identity = state
            .index_at(pos)
            .acl
            .identify_credentials(credentials, (state.clock)());
        if let peryx_identity::Principal::Named { subject } = identity.principal {
            return Some(subject);
        }
    }
    None
}

impl peryx_driver::serving::RateLimitPrincipal for Npm {
    fn resolve(&self, state: &ServingState, position: Option<usize>, headers: &HeaderMap) -> peryx_identity::Principal {
        position
            .and_then(|pos| identify(state, pos, credentials(headers).as_ref()))
            .map_or(peryx_identity::Principal::Anonymous, |subject| {
                peryx_identity::Principal::Named { subject }
            })
    }
}

#[derive(serde::Deserialize)]
struct Login {
    name: String,
    password: String,
}

async fn login(state: &ServingState, position: usize, user: &str, body: Body) -> Result<Response, StatusCode> {
    let bytes = to_bytes(body, 16 * 1024)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let login: Login = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let credential = BasicCredentials {
        user: login.name,
        password: login.password,
    };
    if credential.user != user || identify(state, position, Some(&credential)).as_deref() != Some(user) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"ok":true,"token":credential.password})),
    )
        .into_response())
}
