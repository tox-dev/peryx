use axum::http::StatusCode;
use peryx_driver::{Index, IndexKind, ServingState};
use peryx_policy::PolicyAction;

use crate::package::{Package, verified};
use crate::store::Record;

pub const MAX_TARBALL: usize = 100 * 1024 * 1024;

pub async fn load(state: &ServingState, index: &Index, key: &str, name: &str) -> Result<Option<Record>, StatusCode> {
    let mut stored = Record::load(&state.meta, key)?;
    if !matches!(index.kind, IndexKind::Cached { .. }) {
        return Ok(stored);
    }
    let router = state
        .upstream_routes
        .get(&index.name)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let now = (state.clock)();
    stored = stored.filter(|record| router.candidates(name).any(|source| source.name() == record.source));
    if index.proxy_client().is_none()
        || state.read_only
        || stored
            .as_ref()
            .is_some_and(|r| now.saturating_sub(r.fetched) < state.ttl_secs)
    {
        return Ok(stored);
    }
    let _permit = state
        .upstream_limits
        .acquire(&index.name)
        .await
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    for source in router.candidates(name) {
        let client = source.client();
        let url = format!(
            "{}/{}",
            client.base_url().trim_end_matches('/'),
            name.replace('/', "%2f")
        );
        let bytes = match client.fetch_bytes_limited(&url, 32 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(err) if err.status() == Some(404) => continue,
            Err(err) => {
                source.mark_unhealthy();
                if err.status().is_none_or(|status| status >= 500)
                    && let Some(record) = stored.filter(|r| {
                        peryx_index::serving::within_stale_bound(now, state.max_stale_secs, r.fetched, state.ttl_secs)
                    })
                {
                    return Ok(Some(record));
                }
                return Err(StatusCode::BAD_GATEWAY);
            }
        };
        let mut package: Package = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)?;
        package.fields.remove("_attachments");
        if !package.valid(name) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        source.mark_healthy();
        let mut record = stored.unwrap_or_default();
        record.blobs.retain(|version, _| {
            package
                .versions
                .get(version)
                .is_some_and(|new| new["dist"] == record.package.versions[version]["dist"])
        });
        record.package = package;
        source.name().clone_into(&mut record.source);
        record.fetched = now;
        record.save(state, key)?;
        return Ok(Some(record));
    }
    Ok(None)
}

pub async fn download(
    state: &ServingState,
    index: &Index,
    record: &mut Record,
    version: &str,
    key: &str,
) -> Result<peryx_core::Digest, StatusCode> {
    if state.read_only || index.proxy_client().is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    let name = &record.package.name;
    let source = state.upstream_routes[&index.name]
        .source(&record.source)
        .ok_or(StatusCode::BAD_GATEWAY)?;
    let dist = &record.package.versions[version]["dist"];
    let url = url::Url::parse(dist["tarball"].as_str().ok_or(StatusCode::BAD_GATEWAY)?)
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let client = source.client();
    if url.origin() != client.base().origin() || !url.username().is_empty() || url.password().is_some() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let _permit = state
        .upstream_limits
        .acquire(&index.name)
        .await
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let bytes = client
        .fetch_bytes_limited(url.as_str(), MAX_TARBALL)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !verified(dist, &bytes) {
        return Err(StatusCode::BAD_GATEWAY);
    }
    index
        .policy
        .check_size(PolicyAction::Cached, name, bytes.len() as u64)
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let digest = record.add(state, version, &bytes).await?;
    record.save(state, key)?;
    Ok(digest)
}
