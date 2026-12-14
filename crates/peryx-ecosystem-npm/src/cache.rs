use axum::http::StatusCode;
use peryx_driver::{Index, IndexKind, ServingState};
use peryx_policy::PolicyAction;

use crate::package::{Package, verified};
use crate::store::Record;

pub const MAX_TARBALL: usize = 100 * 1024 * 1024;

pub async fn load(
    state: &ServingState,
    index: &Index,
    key: &str,
    name: &str,
    requested: Option<&str>,
) -> Result<Option<Record>, StatusCode> {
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
    let ttl = stored
        .as_ref()
        .and_then(|record| record.fresh_secs)
        .unwrap_or(state.ttl_secs)
        .min(state.ttl_secs);
    if index.proxy_client().is_none()
        || state.read_only
        || stored.as_ref().is_some_and(|r| now.saturating_sub(r.fetched) < ttl)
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
        let (bytes, headers) = match client.fetch_limited_with_headers(&url, 32 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(err) if err.status() == Some(404) => {
                if stored.as_ref().is_some_and(|record| record.source == source.name()) {
                    evict(state, key, name)?;
                    stored = None;
                }
                continue;
            }
            Err(err) => {
                source.mark_unhealthy();
                if err.status().is_none_or(|status| status >= 500)
                    && let Some(record) = stored.filter(|r| {
                        !r.must_revalidate
                            && peryx_index::serving::within_stale_bound(now, state.max_stale_secs, r.fetched, ttl)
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
        let first_fill = stored.is_none() && requested.is_some_and(|version| package.versions.contains_key(version));
        let mut record = stored.unwrap_or_default();
        record.blobs.retain(|version, _| {
            package
                .versions
                .get(version)
                .is_some_and(|new| new["dist"] == record.package.versions[version]["dist"])
        });
        record.sizes.retain(|version, _| record.blobs.contains_key(version));
        record.package = package;
        source.name().clone_into(&mut record.source);
        record.fetched = now;
        let policy = peryx_upstream::response_cache_policy(&headers);
        record.fresh_secs = policy.fresh_secs;
        record.must_revalidate = policy.must_revalidate.unwrap_or(false);
        if policy.storable {
            if !first_fill {
                record.save(state, key)?;
            }
        } else {
            evict(state, key, name)?;
            record.transient = true;
        }
        return Ok(Some(record));
    }
    Ok(None)
}

fn evict(state: &ServingState, key: &str, name: &str) -> Result<(), StatusCode> {
    state
        .meta
        .delete_driver_value(key)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    crate::search::invalidate(state, Some((key, name)));
    Ok(())
}

pub async fn download(
    state: &ServingState,
    index: &Index,
    record: &mut Record,
    version: &str,
    key: &str,
    composed: &[usize],
) -> Result<axum::body::Bytes, StatusCode> {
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
    let bound = composed
        .iter()
        .filter_map(|&position| {
            let policy = &state.index_at(position).policy;
            let limit = usize::try_from(policy.max_artifact_size()?).ok()?;
            (limit < MAX_TARBALL).then_some((limit, policy))
        })
        .min_by_key(|&(limit, _)| limit);
    let limit = bound.map_or(MAX_TARBALL, |(limit, _)| limit);
    let (bytes, headers) = client
        .fetch_limited_with_headers(url.as_str(), limit)
        .await
        .map_err(|error| match (error, bound) {
            (peryx_upstream::UpstreamError::ResponseTooLarge { .. }, Some((_, policy))) => {
                policy.record_size_limit_exceeded(PolicyAction::Cached, name, limit as u64);
                StatusCode::FORBIDDEN
            }
            _ => StatusCode::BAD_GATEWAY,
        })?;
    for &position in composed {
        state
            .index_at(position)
            .policy
            .check_size(PolicyAction::Cached, name, bytes.len() as u64)
            .map_err(|_| StatusCode::FORBIDDEN)?;
    }
    let writer = if record.transient || !peryx_upstream::response_cache_policy(&headers).storable {
        None
    } else {
        let mut writer = state
            .blobs
            .begin()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        writer
            .write_chunk(bytes.clone())
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Some(writer)
    };
    if !verified(dist, &bytes) {
        return Err(StatusCode::BAD_GATEWAY);
    }
    if let Some(writer) = writer {
        let staged = writer.finish().await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        record.add(state, key, version, staged).await?;
    } else {
        crate::store::check_digest(state, &peryx_core::Digest::of(&bytes))?;
    }
    Ok(bytes)
}
