use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Json;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use peryx_core::{BrowseCell, BrowsePage, BrowseRow, BrowseSection};
use peryx_driver::ServingState;
use peryx_driver::serving::{BrowseDriver, BrowseError, BrowseRequest, ClientDiscovery};
use peryx_identity::{Action, ArtifactDigest, BasicCredentials};
use peryx_index::{IndexKind, composed_indexes, leaf_order};
use peryx_policy::PolicyAction;
use peryx_search::{
    ContentSource, IndexerCtx, ResourceUpdate, SearchDocument, SearchDocumentProvider, SearchError, document_key,
};
use peryx_storage::meta::DigestRevocationState;
use serde_json::{Value, json};

use crate::store::{Record, key};
use crate::{ECOSYSTEM, Npm};

fn names(ctx: &IndexerCtx<'_>, position: usize) -> Result<BTreeSet<String>, SearchError> {
    let mut names = BTreeSet::new();
    for pos in leaf_order(ctx.indexes, &[position]) {
        let prefix = key(ctx.index_at(pos), "");
        for row in ctx.meta.driver_prefix_keys(&prefix)? {
            names.insert(row[prefix.len()..].to_owned());
        }
    }
    Ok(names)
}

struct Hit {
    document: SearchDocument,
    package: Value,
}

fn lookup(ctx: &IndexerCtx<'_>, position: usize, name: &str) -> Result<Option<Hit>, SearchError> {
    let composed = composed_indexes(ctx.indexes, position);
    let index = ctx.index_at(position);
    for leaf in leaf_order(ctx.indexes, &[position]) {
        let source = ctx.index_at(leaf);
        let cached = matches!(source.kind, IndexKind::Cached { .. });
        for &pos in &composed {
            let policy = &ctx.index_at(pos).policy;
            if policy.check_resource(PolicyAction::Serve, name).is_err()
                || cached && policy.check_resource(PolicyAction::Cached, name).is_err()
            {
                return Ok(None);
            }
        }
        let Some(raw) = ctx.meta.get_driver_value(&key(source, name))? else {
            continue;
        };
        let record: Record = serde_json::from_slice(&raw)?;
        let Some(version) = record.package.tags.get("latest") else {
            return Ok(None);
        };
        let Some(manifest) = record.package.versions.get(version) else {
            return Ok(None);
        };
        let digest = record.blobs.get(version);
        if let Some(artifact) = digest.and_then(|d| ArtifactDigest::from_sha256(d).ok())
            && ctx
                .meta
                .digest_revocation(&artifact)?
                .is_some_and(|r| matches!(r.state, DigestRevocationState::Active))
        {
            return Ok(None);
        }
        let summary = manifest["description"].as_str().map(str::to_owned);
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
        return Ok(Some(Hit {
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
                available_locally: digest.is_some(),
                text: format!(
                    "{name} {} {}",
                    summary.as_deref().unwrap_or_default(),
                    manifest["keywords"]
                ),
                summary,
            },
            package,
        }));
    }
    Ok(None)
}

fn searchable(ctx: &IndexerCtx<'_>, position: usize) -> bool {
    ctx.index_at(position).ecosystem == ECOSYSTEM
        && composed_indexes(ctx.indexes, position)
            .iter()
            .skip(1)
            .all(|&pos| ctx.index_at(pos).acl.anonymous_read)
}

impl SearchDocumentProvider for Npm {
    fn documents(&self, ctx: &IndexerCtx<'_>) -> Result<Vec<SearchDocument>, SearchError> {
        let mut documents = Vec::new();
        for pos in 0..ctx.indexes.len() {
            if searchable(ctx, pos) {
                for name in names(ctx, pos)? {
                    if let Some(hit) = lookup(ctx, pos, &name)? {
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
                if let Some(hit) = lookup(ctx, pos, name)? {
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
        let composed = composed_indexes(ctx.indexes, position);
        let mut objects = Vec::new();
        let mut total = 0;
        for name in names(&ctx, position)? {
            if composed.iter().any(|&pos| {
                crate::protocol::permit(&state, ctx.index_at(pos), credential.as_ref(), &name, Action::Read).is_err()
            }) {
                continue;
            }
            let Some(hit) = lookup(&ctx, position, &name)? else {
                continue;
            };
            let text = hit.document.text.to_lowercase();
            if query.split_whitespace().all(|term| text.contains(term)) {
                if total >= from && objects.len() < size {
                    objects.push(json!({"package":hit.package}));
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
impl BrowseDriver for Npm {
    async fn browse(&self, request: BrowseRequest<'_>) -> Result<Option<BrowsePage>, BrowseError> {
        let ctx = request.state.indexer_ctx();
        let index = ctx.index_at(request.position);
        let mut rows = Vec::new();
        let browse_error = |error: SearchError| BrowseError::Internal(error.to_string());
        for name in names(&ctx, request.position).map_err(browse_error)? {
            if request
                .access
                .authorize_read(
                    &request.state,
                    request.position,
                    peryx_identity::ResourceMatch::Pattern(&name),
                )
                .is_err()
            {
                continue;
            }
            let Some(hit) = lookup(&ctx, request.position, &name).map_err(browse_error)? else {
                continue;
            };
            let mut href = self.client_endpoint(&index.route);
            peryx_core::url_encoding::push_component(&mut href, &name);
            rows.push(BrowseRow {
                cells: vec![
                    BrowseCell {
                        text: name,
                        href: Some(href),
                        code: true,
                    },
                    BrowseCell {
                        text: hit.package["version"].as_str().expect("latest tag").to_owned(),
                        code: true,
                        href: None,
                    },
                    BrowseCell {
                        text: hit.document.summary.unwrap_or_default(),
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
                columns: vec!["Package".into(), "Latest".into(), "Description".into()],
                rows,
                empty: "No packages with a latest tag.".into(),
            }],
            ..BrowsePage::default()
        }))
    }
}
