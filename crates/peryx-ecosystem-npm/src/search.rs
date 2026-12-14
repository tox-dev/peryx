use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use peryx_core::{BrowseCell, BrowsePage, BrowseRow, BrowseSection};
use peryx_driver::ServingState;
use peryx_driver::serving::{BrowseDriver, BrowseError, BrowseRequest};
use peryx_identity::{Action, ArtifactDigest, BasicCredentials, ResourceMatch, authorize};
use peryx_index::{IndexKind, composed_indexes, leaf_order};
use peryx_policy::PolicyAction;
use peryx_search::{
    ContentSource, IndexerCtx, ResourceUpdate, SearchDocument, SearchDocumentProvider, SearchError, document_key,
};
use peryx_storage::meta::DigestRevocationState;
use peryx_upstream::UpstreamRouter;
use serde_json::{Value, json};

use crate::store::{Record, key};
use crate::{ECOSYSTEM, Npm};

mod browse;

struct Route {
    composed: Vec<usize>,
    leaves: Vec<usize>,
    limit: Option<u64>,
}

impl Route {
    fn new(ctx: &IndexerCtx<'_>, position: usize) -> Self {
        let composed = composed_indexes(ctx.indexes, position);
        let limit = composed
            .iter()
            .filter_map(|&pos| ctx.index_at(pos).policy.max_artifact_size())
            .min();
        Self {
            composed,
            leaves: leaf_order(ctx.indexes, &[position]),
            limit,
        }
    }

    fn permits_size(&self, record: &Record, version: &str) -> bool {
        self.limit
            .is_none_or(|limit| record.sizes.get(version).is_some_and(|size| *size <= limit))
    }

    fn names(&self, ctx: &IndexerCtx<'_>) -> Result<BTreeSet<String>, SearchError> {
        let mut names = BTreeSet::new();
        for &pos in &self.leaves {
            let prefix = key(ctx.index_at(pos), "");
            for row in ctx.meta.driver_prefix_keys(&prefix)? {
                names.insert(row[prefix.len()..].to_owned());
            }
        }
        Ok(names)
    }
}

struct Hit {
    document: SearchDocument,
    record: Arc<Record>,
}

impl Hit {
    fn package(&self) -> Value {
        let record = &self.record;
        let name = &record.package.name;
        let version = &record.package.tags["latest"];
        let manifest = &record.package.versions[version];
        let mut maintainers = Vec::new();
        if let Some(people) = manifest["maintainers"].as_array() {
            for person in people {
                if let Some(username) = person["username"].as_str().or_else(|| person["name"].as_str()) {
                    maintainers.push(json!({"username":username}));
                }
            }
        }
        let mut package = json!({"name":name,"version":version,"maintainers":maintainers});
        if let Some(date) = record.package.time.get(version).and_then(Value::as_str) {
            package["date"] = date.into();
        }
        for field in ["description", "keywords", "license", "author", "deprecated"] {
            if let Some(value) = manifest.get(field) {
                package[field] = value.clone();
            }
        }
        package
    }
}

const MAX_MISSING: usize = 4096;

pub struct Catalog {
    missing: Mutex<BTreeSet<(String, String)>>,
    routes: HashMap<String, UpstreamRouter>,
    records: moka::sync::Cache<String, Arc<Record>>,
    generation: Mutex<u64>,
}

impl Catalog {
    pub fn new(routes: &HashMap<String, UpstreamRouter>) -> Self {
        Self {
            missing: Mutex::default(),
            routes: routes.clone(),
            generation: Mutex::new(0),
            records: moka::sync::Cache::builder()
                .max_capacity(32 * 1024 * 1024)
                .weigher(|_: &String, record: &Arc<Record>| {
                    u32::try_from(
                        serde_json::to_vec(record.as_ref())
                            .expect("serializable npm record")
                            .len(),
                    )
                    .unwrap_or(u32::MAX)
                })
                .build(),
        }
    }

    fn load(&self, ctx: &IndexerCtx<'_>, key: &str) -> Result<Option<Arc<Record>>, SearchError> {
        if let Some(record) = self.records.get(key) {
            return Ok(Some(record));
        }
        let generation = *self.generation.lock().expect("catalog generation");
        let Some(raw) = ctx.meta.get_driver_value(key)? else {
            return Ok(None);
        };
        let mut record: Record = serde_json::from_slice(&raw)?;
        record.package.fields.clear();
        record.attestations.clear();
        let package = &mut record.package;
        package.tags.retain(|tag, _| tag == "latest");
        let latest = package.tags.get("latest");
        package.time.retain(|version, _| Some(version) == latest);
        let display = latest.cloned().or_else(|| {
            package
                .versions
                .keys()
                .max_by_key(|v| semver::Version::parse(v).ok())
                .cloned()
        });
        package.versions.retain(|version, _| Some(version) == display.as_ref());
        for fields in package.versions.values_mut().filter_map(Value::as_object_mut) {
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "description" | "keywords" | "license" | "author" | "deprecated" | "maintainers"
                )
            });
        }
        let record = Arc::new(record);
        // A concurrent write may have invalidated this row while we parsed it.
        let current = self.generation.lock().expect("catalog generation");
        if *current == generation {
            self.records.insert(key.to_owned(), record.clone());
        }
        drop(current);
        Ok(Some(record))
    }

    fn resolve(
        &self,
        ctx: &IndexerCtx<'_>,
        route: &Route,
        name: &str,
        full: bool,
    ) -> Result<Option<(Arc<Record>, bool)>, SearchError> {
        let denied = |action| {
            route
                .composed
                .iter()
                .any(|&pos| ctx.index_at(pos).policy.check_resource(action, name).is_err())
        };
        if denied(PolicyAction::Serve) {
            return Ok(None);
        }
        let mut checked_cache = false;
        for &leaf in &route.leaves {
            let source = ctx.index_at(leaf);
            let cached = matches!(source.kind, IndexKind::Cached { .. });
            if cached && !checked_cache {
                if denied(PolicyAction::Cached) {
                    return Ok(None);
                }
                checked_cache = true;
            }
            let key = key(source, name);
            let record = if full {
                ctx.meta
                    .get_driver_value(&key)?
                    .map(|raw| serde_json::from_slice(&raw))
                    .transpose()?
                    .map(Arc::new)
            } else {
                self.load(ctx, &key)?
            };
            let Some(record) = record else {
                continue;
            };
            if cached
                && !self.routes.get(&source.name).is_some_and(|router| {
                    router
                        .candidates(name)
                        .any(|candidate| candidate.name() == record.source)
                })
            {
                continue;
            }
            return Ok(Some((record, cached)));
        }
        Ok(None)
    }

    fn lookup(
        &self,
        ctx: &IndexerCtx<'_>,
        route: &Route,
        name: &str,
        include_placement: bool,
    ) -> Result<Option<Hit>, SearchError> {
        let index = ctx.index_at(route.composed[0]);
        let Some((record, cached)) = self.resolve(ctx, route, name, false)? else {
            return Ok(None);
        };
        let Some(version) = record.package.tags.get("latest") else {
            return Ok(None);
        };
        let Some(manifest) = record.package.versions.get(version) else {
            return Ok(None);
        };
        if let Some(digest) = record.blobs.get(version)
            && revoked(ctx, digest)?
        {
            return Ok(None);
        }
        let available_locally = include_placement && available_locally(self, ctx, &record, route)?;
        let summary = manifest["description"].as_str().map(str::to_owned);
        Ok(Some(Hit {
            document: SearchDocument {
                display_label: name.into(),
                resource_key: name.into(),
                route: index.route.clone(),
                index: index.name.clone(),
                ecosystem: ECOSYSTEM.as_str().into(),
                source: if cached {
                    ContentSource::Cached
                } else {
                    ContentSource::Uploaded
                },
                available_locally,
                text: format!(
                    "{name} {} {}",
                    summary.as_deref().unwrap_or_default(),
                    manifest
                        .get("keywords")
                        .filter(|value| !value.is_null())
                        .map(ToString::to_string)
                        .unwrap_or_default()
                ),
                summary,
            },
            record,
        }))
    }
}

fn available_locally(
    catalog: &Catalog,
    ctx: &IndexerCtx<'_>,
    record: &Record,
    route: &Route,
) -> Result<bool, SearchError> {
    for (version, digest) in &record.blobs {
        if !route.permits_size(record, version) {
            continue;
        }
        // A refill must see the miss even when it races the placement read.
        let mut missing = catalog.missing.lock().expect("missing npm digests");
        let local = ctx
            .meta
            .get_artifact_placement(digest)?
            .is_some_and(|placement| placement.availability.is_local());
        if !local && missing.len() < MAX_MISSING {
            missing.insert((digest.clone(), record.package.name.clone()));
        }
        drop(missing);
        if local && !revoked(ctx, digest)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn placed(state: &ServingState, digest: &str) {
    let mut missing = catalog(state).missing.lock().expect("missing npm digests");
    if missing.len() == MAX_MISSING {
        state.bump_search_epoch();
        missing.clear();
        return;
    }
    // The journal page that restores a digest may name only one of its packages.
    let restored = missing
        .range((digest.to_owned(), String::new())..)
        .take_while(|(hex, _)| hex == digest)
        .cloned()
        .collect::<Vec<_>>();
    for pair in restored {
        state.invalidate_search_resource(&pair.1);
        missing.remove(&pair);
    }
}

fn revoked(ctx: &IndexerCtx<'_>, digest: &str) -> Result<bool, SearchError> {
    let artifact =
        ArtifactDigest::from_sha256(digest).map_err(|_| SearchError::Indexer("invalid npm digest".into()))?;
    Ok(ctx
        .meta
        .digest_revocation(&artifact)?
        .is_some_and(|row| row.state == DigestRevocationState::Active))
}

pub fn invalidate(state: &ServingState, resource: Option<(&str, &str)>) {
    let catalog = catalog(state);
    let mut generation = catalog.generation.lock().expect("catalog generation");
    *generation = generation.wrapping_add(1);
    if let Some((key, name)) = resource {
        catalog.records.invalidate(key);
        drop(generation);
        state.invalidate_search_resource(name);
    } else {
        catalog.records.invalidate_all();
    }
}

fn catalog(state: &ServingState) -> &Catalog {
    state.plugin_service::<Catalog>().expect("installed npm catalog")
}

fn searchable(ctx: &IndexerCtx<'_>, position: usize) -> bool {
    ctx.index_at(position).ecosystem == ECOSYSTEM
        && composed_indexes(ctx.indexes, position)
            .iter()
            .skip(1)
            .all(|&pos| ctx.index_at(pos).acl.anonymous_read)
}

impl SearchDocumentProvider for Catalog {
    fn documents(&self, ctx: &IndexerCtx<'_>) -> Result<Vec<SearchDocument>, SearchError> {
        let mut documents = Vec::new();
        for pos in 0..ctx.indexes.len() {
            if searchable(ctx, pos) {
                let route = Route::new(ctx, pos);
                for name in route.names(ctx)? {
                    if let Some(hit) = self.lookup(ctx, &route, &name, true)? {
                        documents.push(hit.document);
                    }
                }
            }
        }
        Ok(documents)
    }

    fn resource_update(&self, ctx: &IndexerCtx<'_>, name: &str) -> Result<ResourceUpdate, SearchError> {
        let mut update = ResourceUpdate::default();
        for (pos, index) in ctx.indexes.iter().enumerate() {
            if searchable(ctx, pos) {
                update.keys.push(document_key(&index.route, name));
                if let Some(hit) = self.lookup(ctx, &Route::new(ctx, pos), name, true)? {
                    update.documents.push(hit.document);
                }
            }
        }
        Ok(update)
    }
}

pub async fn search(
    state: Arc<ServingState>,
    position: usize,
    uri: Uri,
    credential: Option<BasicCredentials>,
) -> Result<Response, StatusCode> {
    let mut from = 0usize;
    let mut size = 20usize;
    let mut query = String::new();
    for (key, value) in url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "text" => query = value.to_lowercase(),
            "from" => from = value.parse().map_err(|_| StatusCode::BAD_REQUEST)?,
            "size" => size = value.parse::<usize>().map_err(|_| StatusCode::BAD_REQUEST)?.min(250),
            _ => {}
        }
    }
    tokio::task::spawn_blocking(move || {
        let ctx = state.indexer_ctx();
        let route = Route::new(&ctx, position);
        let now = (state.clock)();
        let readers = route
            .composed
            .iter()
            .map(|&pos| {
                let acl = &ctx.index_at(pos).acl;
                (acl, acl.identify_credentials(credential.as_ref(), now).principal)
            })
            .collect::<Vec<_>>();
        let mut objects = Vec::new();
        let mut total = 0;
        for name in route.names(&ctx)? {
            if readers
                .iter()
                .any(|(acl, principal)| authorize(principal, acl, ResourceMatch::Pattern(&name), Action::Read).is_err())
            {
                continue;
            }
            let Some(hit) = catalog(&state).lookup(&ctx, &route, &name, false)? else {
                continue;
            };
            let text = hit.document.text.to_lowercase();
            if query.split_whitespace().all(|term| text.contains(term)) {
                if total >= from && objects.len() < size {
                    objects.push(json!({"package":hit.package()}));
                }
                total += 1;
            }
        }
        Ok::<_, SearchError>(Json(json!({"objects":objects,"total":total})).into_response())
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[async_trait::async_trait]
impl peryx_driver::serving::EcosystemBrowse for Npm {
    fn paths(&self) -> &'static [&'static str] {
        &["/+ui/browse"]
    }

    async fn dispatch(&self, state: Arc<peryx_driver::AppState>, request: axum::extract::Request) -> Response {
        if request.uri().path() != "/+ui/browse" {
            return StatusCode::NOT_FOUND.into_response();
        }
        let raw_query = request.uri().query().unwrap_or_default();
        let position = url::form_urlencoded::parse(raw_query.as_bytes())
            .find(|(key, _)| key == "index")
            .and_then(|(_, route)| {
                state
                    .serving
                    .indexes
                    .iter()
                    .position(|index| index.route == route && index.ecosystem == ECOSYSTEM)
            });
        let Some(position) = position else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let access = peryx_driver::access::ReadAccess::for_request(&state.serving, request.headers());
        match self
            .browse(BrowseRequest {
                state: state.serving.clone(),
                position,
                raw_query: raw_query.to_owned(),
                access: &access,
                base: None,
            })
            .await
        {
            Ok(Some(page)) => ([(axum::http::header::CACHE_CONTROL, "no-store")], Json(page)).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

#[async_trait::async_trait]
impl BrowseDriver for Npm {
    async fn browse(&self, request: BrowseRequest<'_>) -> Result<Option<BrowsePage>, BrowseError> {
        let raw_query = request.raw_query;
        let access = request.access.clone();
        let state = request.state;
        let position = request.position;
        tokio::task::spawn_blocking(move || {
            let ctx = state.indexer_ctx();
            let index = ctx.index_at(position);
            let query = url::form_urlencoded::parse(raw_query.as_bytes())
                .into_owned()
                .collect::<HashMap<_, _>>();
            if let Some(name) = query.get("package") {
                if crate::package::parse_path(name) != Some((name, ""))
                    || access
                        .authorize_read(&state, position, ResourceMatch::Pattern(name))
                        .is_err()
                {
                    return Ok(None);
                }
                return browse::package(
                    catalog(&state),
                    &ctx,
                    position,
                    name,
                    query.get("version").map(String::as_str),
                )
                .map_err(browse_error);
            }
            let route = Route::new(&ctx, position);
            let readers = route
                .composed
                .iter()
                .map(|&pos| access.for_index(ctx.index_at(pos)))
                .collect::<Vec<_>>();
            let mut rows = Vec::new();
            for name in route.names(&ctx).map_err(browse_error)? {
                if readers
                    .iter()
                    .any(|reader| reader.authorize_resource(ResourceMatch::Pattern(&name)).is_err())
                {
                    continue;
                }
                let Some((record, _)) = catalog(&state)
                    .resolve(&ctx, &route, &name, false)
                    .map_err(browse_error)?
                else {
                    continue;
                };
                let Some((version, manifest)) = record.package.versions.first_key_value() else {
                    continue;
                };
                if let Some(digest) = record.blobs.get(version)
                    && revoked(&ctx, digest).map_err(browse_error)?
                {
                    continue;
                }
                let href = browse::url(&index.route, &name);
                rows.push(BrowseRow {
                    cells: vec![
                        BrowseCell {
                            text: name,
                            href: Some(href),
                            code: true,
                        },
                        BrowseCell {
                            text: version.clone(),
                            code: true,
                            href: None,
                        },
                        BrowseCell {
                            text: manifest["description"].as_str().unwrap_or_default().to_owned(),
                            ..BrowseCell::default()
                        },
                    ],
                    ..BrowseRow::default()
                });
            }
            Ok(Some(BrowsePage {
                title: index.name.clone(),
                sections: vec![BrowseSection::Table {
                    heading: "Packages".into(),
                    columns: vec!["Package".into(), "Version".into(), "Description".into()],
                    rows,
                    empty: "No packages to display.".into(),
                }],
                ..BrowsePage::default()
            }))
        })
        .await
        .map_err(browse_error)?
    }
}

fn browse_error(error: impl std::fmt::Display) -> BrowseError {
    BrowseError::Internal(error.to_string())
}
