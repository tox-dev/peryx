use std::collections::BTreeMap;
use std::io::Read as _;
use std::time::Duration;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use peryx_driver::ServingState;
use peryx_identity::Action;
use peryx_index::{IndexKind, composed_indexes, leaf_order};
use peryx_policy::PolicyAction;

use crate::protocol::{credentials, permit};

const BULK: &str = "-/npm/v1/security/advisories/bulk";
const LIMIT: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub struct Targets(pub BTreeMap<String, (String, String)>);

pub async fn bulk(state: &ServingState, path: &str, request: Request) -> Result<Response, StatusCode> {
    let (position, BULK) = state.resolve_position(path).ok_or(StatusCode::NOT_FOUND)? else {
        return Err(StatusCode::NOT_FOUND);
    };
    let (index, source) = state
        .plugin_service::<Targets>()
        .and_then(|t| t.0.get(&state.index_at(position).name))
        .ok_or(StatusCode::NOT_FOUND)?;
    let leaves = leaf_order(&state.indexes, &[position]);
    let cached = leaves
        .iter()
        .map(|&p| state.index_at(p))
        .find(|i| i.name == *index && i.proxy_client().is_some())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let router = state
        .upstream_routes
        .get(index)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let client = router.source(source).ok_or(StatusCode::SERVICE_UNAVAILABLE)?.client();
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, LIMIT).await.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let mut decoded = Vec::new();
    let bytes = match parts
        .headers
        .get(header::CONTENT_ENCODING)
        .map(axum::http::HeaderValue::as_bytes)
    {
        None | Some(b"identity") => body.as_ref(),
        Some(b"gzip") => {
            flate2::read::GzDecoder::new(body.as_ref())
                .take(LIMIT as u64 + 1)
                .read_to_end(&mut decoded)
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            if decoded.len() > LIMIT {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            &decoded
        }
        _ => return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    };
    let packages: BTreeMap<String, Vec<String>> = serde_json::from_slice(bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let credential = credentials(&parts.headers);
    let composed = composed_indexes(&state.indexes, position);
    for (name, versions) in &packages {
        if crate::package::parse_path(name) != Some((name.as_str(), ""))
            || versions.iter().any(|v| semver::Version::parse(v).is_err())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        for &pos in &composed {
            let item = state.index_at(pos);
            permit(state, item, credential.as_ref(), name, Action::Read)?;
            item.policy
                .check_resource(PolicyAction::Cached, name)
                .map_err(|_| StatusCode::FORBIDDEN)?;
            if matches!(item.kind, IndexKind::Hosted { .. })
                && state
                    .meta
                    .get_driver_value(&crate::store::key(item, name))
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                    .is_some()
            {
                return Err(StatusCode::FORBIDDEN);
            }
        }
        if !router.candidates(name).any(|s| s.name() == source) {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    let _permit = state
        .upstream_limits
        .acquire(&cached.name)
        .await
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let url = url::Url::parse(&format!("{}/{BULK}", client.base_url().trim_end_matches('/')))
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let mut response = client
        .request_without_auth_or_redirects(Method::POST, &url)
        .map_err(|_| StatusCode::BAD_GATEWAY)?
        .timeout(Duration::from_secs(30))
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&packages).map_err(|_| StatusCode::BAD_REQUEST)?)
        .send()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !response.status().is_success() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| StatusCode::BAD_GATEWAY)? {
        if data.len() + chunk.len() > LIMIT {
            return Err(StatusCode::BAD_GATEWAY);
        }
        data.extend_from_slice(&chunk);
    }
    let advisories: BTreeMap<String, Vec<serde_json::Value>> =
        serde_json::from_slice(&data).map_err(|_| StatusCode::BAD_GATEWAY)?;
    Ok(Json(advisories).into_response())
}
