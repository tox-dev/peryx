use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use peryx::config::{AvailabilityConfig, Config, ReplicationConfig, SecretSource, from_toml};
use peryx::server::{build_router, build_state, router_for};
use peryx_core::Digest;
use peryx_core::{NodeRole, TopologyConfig, TopologyMember, TopologyMode};
use peryx_ha::{BlobWriteDurability, CommittedBlob, WriteDurability};
use peryx_ha_distributed::{ConsensusMember, ConsensusPlan, DatacenterId, OwnershipGroup};
use peryx_identity::{ArtifactDigest, RevocationReason, UserId};
use peryx_storage::meta::CheckpointState;
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha512};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt as _;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn registry(dir: &TempDir, upstream: &str, offline: bool) -> Router {
    build_router(&config(dir, upstream, offline)).unwrap()
}

fn config(dir: &TempDir, upstream: &str, offline: bool) -> Config {
    let config = format!(
        r#"
[[index]]
name = "remote"
ecosystem = "npm"
[[index.upstream]]
name = "primary"
url = "{upstream}/"

[[index]]
name = "local"
ecosystem = "npm"
hosted = true
[[index.access_token]]
name = "writer"
secret = "test-secret"
actions = ["write"]

[[index]]
name = "all"
route = "team/npm"
ecosystem = "npm"
layers = ["remote", "local"]
write_target = "local"
[index.policy]
protected_resources = ["internal"]
max_resources = 1
"#
    );
    let mut config = Config::default()
        .apply(from_toml("test.toml".into(), &config).unwrap())
        .unwrap();
    dir.path().clone_into(&mut config.data_dir);
    config.offline = offline;
    config
}

fn package(name: &str, version: &str, url: &str) -> Value {
    json!({
        "name": name,
        "dist-tags": {"latest": version},
        "versions": {version: {"name": name, "version": version,
            "dist": {"tarball":url,"integrity":format!("sha512-{}",STANDARD.encode(Sha512::digest(b"contents")))}
        }}
    })
}

fn publish(name: &str, version: &str) -> Value {
    let mut document = package(name, version, "http://publisher.invalid/file");
    document["_attachments"] =
        json!({format!("{name}-{version}.tgz"):{"data":STANDARD.encode(b"contents"),"length":8}});
    document
}

async fn request(router: &Router, method: &str, path: &str, body: &str, expected: StatusCode) -> Bytes {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "registry.test")
        .header("authorization", "Bearer test-secret")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(status, expected, "{method} {path} {bytes:?}");
    bytes
}

#[tokio::test]
async fn virtual_publish_shadows_remote_and_preserves_older_versions() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = registry(&dir, &upstream.uri(), false);
    for version in ["1.0.0", "2.0.0"] {
        request(
            &router,
            "PUT",
            "/team/npm/@org%2fpkg",
            &publish("@org/pkg", version).to_string(),
            StatusCode::CREATED,
        )
        .await;
    }
    let bytes = request(&router, "GET", "/team/npm/@org%2Fpkg", "", StatusCode::OK).await;
    let doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc["dist-tags"]["latest"], "2.0.0");
    assert!(doc.get("_attachments").is_none());
    assert_eq!(
        doc["versions"]["1.0.0"]["dist"]["tarball"],
        "http://registry.test/team/npm/@org/pkg/-/pkg-1.0.0.tgz"
    );
    assert_eq!(
        request(&router, "GET", "/team/npm/@org/pkg/-/pkg-1.0.0.tgz", "", StatusCode::OK).await,
        "contents"
    );
    let latest = request(&router, "GET", "/local/@org/pkg/latest", "", StatusCode::OK).await;
    assert_eq!(serde_json::from_slice::<Value>(&latest).unwrap()["version"], "2.0.0");
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn cached_tarball_survives_offline_restart() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let url = upstream.uri();
    Mock::given(method("GET"))
        .and(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package("pkg", "1.0.0", &format!("{url}/bytes"))))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/bytes"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("contents"))
        .expect(1)
        .mount(&upstream)
        .await;
    for offline in [false, true] {
        let router = registry(&dir, &url, offline);
        let doc = request(&router, "GET", "/team/npm/pkg", "", StatusCode::OK).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&doc).unwrap()["versions"]["1.0.0"]["dist"]["tarball"],
            "http://registry.test/team/npm/pkg/-/pkg-1.0.0.tgz"
        );
        assert_eq!(
            request(&router, "GET", "/remote/pkg/-/pkg-1.0.0.tgz", "", StatusCode::OK).await,
            "contents"
        );
    }
}

#[rstest]
#[case::wrong_name("/local/other", StatusCode::BAD_REQUEST)]
#[case::cached("/remote/pkg", StatusCode::METHOD_NOT_ALLOWED)]
#[case::traversal("/local/..", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn rejected_publish(#[case] path: &str, #[case] status: StatusCode) {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    request(&router, "PUT", path, &publish("pkg", "1.0.0").to_string(), status).await;
    request(&router, "GET", "/local/pkg", "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn tags_point_only_to_published_versions() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let tags = "/team/npm/-/package/pkg/dist-tags";
    for tag in ["v1", "v1.0.0", "v1.x", "~v1.2"] {
        request(
            &router,
            "PUT",
            &format!("{tags}/{tag}"),
            r#""1.0.0""#,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    request(&router, "DELETE", &format!("{tags}/v1"), "", StatusCode::NOT_FOUND).await;
    for tag in ["v~1", "~~1"] {
        let url = format!("{tags}/{tag}");
        request(&router, "PUT", &url, r#""1.0.0""#, StatusCode::OK).await;
        request(&router, "DELETE", &url, "", StatusCode::OK).await;
    }
    let tag = format!("{tags}/vnext");
    request(&router, "PUT", &tag, r#""2.0.0""#, StatusCode::NOT_FOUND).await;
    request(&router, "PUT", &tag, r#""1.0.0""#, StatusCode::OK).await;
    let bytes = request(&router, "GET", tags, "", StatusCode::OK).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"vnext":"1.0.0","latest":"1.0.0"})
    );
    assert_eq!(
        get_json(&router, "/team/npm/pkg/vnext").await["dist"]["tarball"],
        "http://registry.test/team/npm/pkg/-/pkg-1.0.0.tgz"
    );
    request(&router, "DELETE", &tag, "", StatusCode::OK).await;
    request(&router, "GET", "/local/pkg/vnext", "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn version_cannot_be_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    let body = publish("pkg", "1.0.0").to_string();
    let put = |path| {
        let req = Request::put(path)
            .header("authorization", "Bearer test-secret")
            .body(Body::from(body.clone()))
            .unwrap();
        router.clone().oneshot(req)
    };
    let (first, second) = tokio::join!(put("/local/pkg"), put("/team/npm/pkg"));
    let mut statuses = [first.unwrap().status(), second.unwrap().status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
}

#[tokio::test]
async fn anonymous_write_is_rejected_before_body_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    let req = Request::put("/team/npm/pkg").body(Body::empty()).unwrap();
    assert_eq!(router.oneshot(req).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::bad_digest("sha512-wrong")]
#[case::bad_encoding("invalid")]
#[case::unsupported("sha0-bad")]
#[tokio::test]
async fn invalid_publish_digest(#[case] digest: &str) {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    let mut body = publish("pkg", "1.0.0");
    body["versions"]["1.0.0"]["dist"]["integrity"] = digest.into();
    request(&router, "PUT", "/local/pkg", &body.to_string(), StatusCode::BAD_REQUEST).await;
    request(&router, "GET", "/local/pkg", "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn protected_package_miss_stays_local() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = registry(&dir, &upstream.uri(), false);
    request(&router, "GET", "/team/npm/internal", "", StatusCode::FORBIDDEN).await;
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[rstest]
#[case::wrong_digest(200)]
#[case::missing_tarball(404)]
#[tokio::test]
async fn invalid_upstream_tarballs_are_never_cached(#[case] status: u16) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let url = upstream.uri();
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package("pkg", "1.0.0", &format!("{url}/bytes"))))
        .mount(&upstream)
        .await;
    Mock::given(path("/bytes"))
        .respond_with(ResponseTemplate::new(status).set_body_bytes("wrong"))
        .expect(2)
        .mount(&upstream)
        .await;
    let router = registry(&dir, &url, false);
    for _ in 0..2 {
        request(
            &router,
            "GET",
            "/remote/pkg/-/pkg-1.0.0.tgz",
            "",
            StatusCode::BAD_GATEWAY,
        )
        .await;
    }
    assert_eq!(get_json(&router, "/remote/-/v1/search").await["total"], 0);
}

#[rstest]
#[case::missing_package("GET", "/remote/pkg", StatusCode::NOT_FOUND)]
#[case::malformed_scope("GET", "/local/@scope", StatusCode::NOT_FOUND)]
#[case::invalid_scope("GET", "/local/@../pkg", StatusCode::NOT_FOUND)]
#[case::ping("GET", "/team/npm/-/ping", StatusCode::OK)]
#[case::audit("POST", "/remote/-/npm/v1/security/audits/quick", StatusCode::NOT_FOUND)]
#[case::delete_version("DELETE", "/local/pkg", StatusCode::METHOD_NOT_ALLOWED)]
#[tokio::test]
async fn endpoints(#[case] method: &str, #[case] path: &str, #[case] status: StatusCode) {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    request(&router, method, path, "", status).await;
}

#[tokio::test]
async fn virtual_quota_counts_hosted_packages() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    request(
        &router,
        "PUT",
        "/local/first",
        &publish("first", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    request(
        &router,
        "PUT",
        "/team/npm/second",
        &publish("second", "1.0.0").to_string(),
        StatusCode::INSUFFICIENT_STORAGE,
    )
    .await;
    request(&router, "GET", "/local/second", "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn revocation_blocks_an_existing_tarball() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "http://localhost", true)).unwrap();
    let router = router_for(state.clone(), Router::new());
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let url = "/local/pkg/-/pkg-1.0.0.tgz";
    assert!(request(&router, "HEAD", url, "", StatusCode::OK).await.is_empty());
    let digest = ArtifactDigest::from_sha256(Digest::of(b"contents").as_str()).unwrap();
    state
        .serving
        .revocations
        .put(
            &digest,
            &RevocationReason::new("withdrawn").unwrap(),
            &UserId::random(),
            1,
        )
        .unwrap();
    request(&router, "GET", url, "", StatusCode::FORBIDDEN).await;
    assert!(browse_package(&state, "pkg").await.is_none());
    assert_eq!(
        get_json(&router, "/+ui/browse?index=local").await["sections"][0]["rows"],
        json!([])
    );
    assert_eq!(get_json(&router, "/local/-/v1/search?text=pkg").await["total"], 0);
}

#[tokio::test]
async fn published_blob_is_reachable_from_live_and_checkpoint_rows() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "http://localhost", true)).unwrap();
    let router = router_for(state.clone(), Router::new());
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let meta = &state.serving.meta;
    let live = state
        .driver_set()
        .blob_reference_drivers()
        .next()
        .unwrap()
        .referenced_blob_digests(meta)
        .unwrap();
    assert_eq!(live, [Digest::of(b"contents").as_str().to_owned()].into());
    let mut rows = std::collections::BTreeMap::new();
    rows.insert("other".to_owned(), vec![]);
    meta.visit_driver_prefix("", |key, bytes| {
        rows.insert(key.to_owned(), bytes.to_vec());
    })
    .unwrap();
    let checkpoint = CheckpointState::from_parts(
        rows,
        std::collections::BTreeMap::new(),
        std::collections::BTreeSet::new(),
    );
    assert_eq!(state.driver_set().checkpoint_blob_digests(&checkpoint).unwrap(), live);
}

#[tokio::test]
async fn discovery_uses_the_virtual_route() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    let bytes = request(&router, "GET", "/team/npm/+api", "", StatusCode::OK).await;
    let response: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response["index"]["urls"]["registry"], "http://registry.test/team/npm/");
}

#[test]
fn protocol_classifies_tarballs_separately_from_metadata() {
    use peryx_driver::rate_limit::RouteClass;
    let plugin = peryx_ecosystem_npm::registration();
    let driver = plugin.registration.driver();
    for path in [
        "reg/pkg/-/pkg-1.0.0.tgz",
        "reg/pkg/-/pkg-1.0.0.tgz/",
        "reg/pkg%2F-%2Fpkg-1.0.0%2Etgz",
    ] {
        assert_eq!(driver.classify_route(path), RouteClass::Artifact);
    }
    assert_eq!(driver.classify_route("reg/@org%2fpkg"), RouteClass::Metadata);
    for path in [
        "reg/-/ping",
        "reg/-/whoami",
        "reg/-/v1/search",
        "reg/-/package/pkg/dist-tags",
    ] {
        assert_eq!(driver.classify_route(path), RouteClass::Metadata);
    }
    assert!(plugin.registration.webhook_events().is_empty());
}

#[rstest]
#[case::not_found(404, StatusCode::NOT_FOUND)]
#[case::denied(403, StatusCode::BAD_GATEWAY)]
#[case::different_name(200, StatusCode::BAD_GATEWAY)]
#[tokio::test]
async fn upstream_errors(#[case] code: u16, #[case] expected: StatusCode) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(code).set_body_json(package(
            "other",
            "1.0.0",
            "https://other.invalid/data",
        )))
        .mount(&upstream)
        .await;
    let router = registry(&dir, &upstream.uri(), false);
    request(&router, "GET", "/remote/pkg", "", expected).await;
}

#[tokio::test]
async fn metadata_refresh_keeps_matching_blobs_and_survives_an_outage() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let url = upstream.uri();
    let mut settings = config(&dir, &url, false);
    settings.cache_ttl_secs = 0;
    let router = build_router(&settings).unwrap();
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package("pkg", "1.0.0", &format!("{url}/bytes"))))
        .up_to_n_times(2)
        .expect(2)
        .mount(&upstream)
        .await;
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(501))
        .expect(1..)
        .mount(&upstream)
        .await;
    Mock::given(path("/bytes"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("contents"))
        .expect(1)
        .mount(&upstream)
        .await;
    for _ in 0..3 {
        assert_eq!(
            request(&router, "GET", "/remote/pkg/-/pkg-1.0.0.tgz", "", StatusCode::OK).await,
            "contents"
        );
    }
}

#[tokio::test]
async fn foreign_tarball_is_not_fetched() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let foreign = MockServer::start().await;
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package("pkg", "1.0.0", &foreign.uri())))
        .mount(&upstream)
        .await;
    let router = registry(&dir, &upstream.uri(), false);
    request(
        &router,
        "GET",
        "/remote/pkg/-/pkg-1.0.0.tgz",
        "",
        StatusCode::BAD_GATEWAY,
    )
    .await;
    assert!(foreign.received_requests().await.unwrap().is_empty());
    drop(router);
    let router = registry(&dir, &upstream.uri(), true);
    request(&router, "GET", "/remote/pkg/-/pkg-1.0.0.tgz", "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn rejected_blob_write_releases_quota() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "http://localhost", true)).unwrap();
    let router = router_for(state.clone(), Router::new());
    let digest = Digest::of(b"contents");
    let file = state.serving.blobs.filesystem_store().unwrap().path_for(&digest);
    std::fs::create_dir_all(file.parent().unwrap().parent().unwrap()).unwrap();
    std::fs::write(file.parent().unwrap(), b"blocked").unwrap();
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        state.serving.meta.quota_usage("local").unwrap(),
        peryx_storage::meta::QuotaUsage::default()
    );
    request(&router, "GET", "/local/pkg", "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn invalid_settings_name_the_index_and_key() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "http://localhost", true);
    settings.indexes[1]
        .ecosystem_settings
        .insert("unexpected".into(), true.into());
    let err = build_router(&settings).unwrap_err();
    assert!(
        format!("{err:#}").contains("local: unknown field `unexpected`"),
        "{err:#}"
    );
}

#[tokio::test]
async fn tls_uses_https_for_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "http://localhost", true);
    settings.tls = Some(peryx::config::TlsConfig::Manual {
        cert: "cert.pem".into(),
        key: "key.pem".into(),
    });
    let router = build_router(&settings).unwrap();
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let bytes = request(&router, "GET", "/local/pkg/latest", "", StatusCode::OK).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["dist"]["tarball"],
        "https://registry.test/local/pkg/-/pkg-1.0.0.tgz"
    );
}

#[tokio::test]
async fn scope_grants_bind_the_decoded_package_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "http://localhost", true);
    settings.indexes[1].tokens[0].resources = vec!["@org/*".into()];
    let router = build_router(&settings).unwrap();
    request(
        &router,
        "PUT",
        "/team/npm/@other%2fpkg",
        &publish("@other/pkg", "1.0.0").to_string(),
        StatusCode::FORBIDDEN,
    )
    .await;
    request(
        &router,
        "PUT",
        "/team/npm/@org%2fpkg",
        &publish("@org/pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
}

#[tokio::test]
async fn virtual_upload_size_limit_applies_to_decoded_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "http://localhost", true);
    settings.indexes[2].policy.max_artifact_size_bytes = Some(7);
    let router = build_router(&settings).unwrap();
    request(
        &router,
        "PUT",
        "/team/npm/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::PAYLOAD_TOO_LARGE,
    )
    .await;
}

#[rstest]
#[case::missing_digest(json!({}),StatusCode::BAD_REQUEST)]
#[case::legacy_shasum(json!({"shasum":"4a756ca07e9487f482465a99e8286abc86ba4dc7"}),StatusCode::CREATED)]
#[case::bad_shasum(json!({"shasum":"invalid"}),StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn legacy_integrity(#[case] mut dist: Value, #[case] status: StatusCode) {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    let mut body = publish("pkg", "1.0.0");
    dist["tarball"] = "http://publisher.invalid/file".into();
    body["versions"]["1.0.0"]["dist"] = dist;
    request(&router, "PUT", "/local/pkg", &body.to_string(), status).await;
}

#[tokio::test]
async fn publish_rejects_a_tag_for_another_version() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    let mut body = publish("pkg", "1.0.0");
    body["dist-tags"]["latest"] = "2.0.0".into();
    request(&router, "PUT", "/local/pkg", &body.to_string(), StatusCode::BAD_REQUEST).await;
}

#[tokio::test]
async fn basic_credentials_accept_an_unscoped_attachment_filename() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "http://localhost", true);
    let mut body = publish("@team/pkg", "1.0.0");
    body["_attachments"] = publish("pkg", "1.0.0")["_attachments"].take();
    let req = Request::put("/local/@team%2fpkg")
        .header(
            "authorization",
            format!("Basic {}", STANDARD.encode("writer:test-secret")),
        )
        .body(Body::from(body.to_string()))
        .unwrap();
    assert_eq!(router.oneshot(req).await.unwrap().status(), StatusCode::CREATED);
}

#[tokio::test]
async fn invalid_digest_stops_reclamation() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "http://localhost", true)).unwrap();
    let router = router_for(state.clone(), Router::new());
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let mut rows = std::collections::BTreeMap::new();
    let digest = Digest::of(b"contents");
    state
        .serving
        .meta
        .visit_driver_prefix("", |key, bytes| {
            let corrupt = std::str::from_utf8(bytes).unwrap().replace(digest.as_str(), "broken");
            rows.insert(key.to_owned(), corrupt.into_bytes());
        })
        .unwrap();
    let meta = &state.serving.meta;
    for (key, value) in &rows {
        meta.put_driver_value(key, value).unwrap();
    }
    request(
        &router,
        "GET",
        "/local/-/v1/search",
        "",
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    let error = state
        .driver_set()
        .blob_reference_drivers()
        .next()
        .unwrap()
        .referenced_blob_digests(meta)
        .unwrap_err();
    assert!(error.contains("invalid npm digest"), "{error}");
    let checkpoint = CheckpointState::from_parts(
        rows,
        std::collections::BTreeMap::new(),
        std::collections::BTreeSet::new(),
    );
    let err = state.driver_set().checkpoint_blob_digests(&checkpoint).unwrap_err();
    assert!(err.to_string().contains("invalid npm digest"), "{err}");
}

#[tokio::test]
async fn inconsistent_quota_record_rejects_publication() {
    use peryx_storage::meta::{AccountingClass, NewQuotaReservation, QuotaLimits};
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "http://localhost", true)).unwrap();
    let router = router_for(state.clone(), Router::new());
    let digest = Digest::of(b"contents");
    state
        .serving
        .meta
        .reserve_quota(
            NewQuotaReservation {
                repository: "local",
                resource: Some("other"),
                group: Some("1.0.0"),
                digest: digest.as_str(),
                bytes: 1,
                class: AccountingClass::Hosted,
                created_at_unix: 1,
            },
            QuotaLimits::default(),
        )
        .unwrap();
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    request(&router, "GET", "/local/pkg", "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn metadata_failure_during_upload_does_not_acknowledge_a_publish() {
    use peryx_storage::meta::MetaStore;
    use peryx_test_support::fault::{backend, faulted};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let (inner, fault) = backend();
    let mut state = build_state(&config(&dir, "http://localhost", true)).unwrap();
    let serving = &mut Arc::get_mut(&mut state).unwrap().serving;
    Arc::get_mut(serving).unwrap().meta = MetaStore::open_backend(faulted(&inner, &fault)).unwrap();
    let plugin = peryx_ecosystem_npm::registration().registration.driver();
    let request = Request::put("/local/pkg")
        .header("authorization", "Bearer test-secret")
        .body(Body::from(publish("pkg", "1.0.0").to_string()))
        .unwrap();
    let mut publish = plugin.indexed().unwrap().put(serving.clone(), request);
    let pending = std::future::poll_fn(|cx| std::task::Poll::Ready(publish.as_mut().poll(cx))).await;
    assert!(pending.is_pending());
    assert_eq!(serving.meta.quota_usage("local").unwrap().resources.reserved, 1);
    fault.arm(0);
    assert_eq!(publish.await.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(fault.triggered());
    fault.disable();
}

async fn metadata(router: &Router) -> Value {
    serde_json::from_slice(&request(router, "GET", "/team/npm/pkg?write=true", "", StatusCode::OK).await).unwrap()
}

#[tokio::test]
async fn token_identity_is_scoped_to_the_registry() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "https://registry.example", true);
    let response = request(&router, "GET", "/team/npm/-/whoami", "", StatusCode::OK).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&response).unwrap(),
        json!({"username":"writer"})
    );
    request(&router, "GET", "/remote/-/whoami", "", StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn deprecation_changes_only_the_warning() {
    let dir = tempfile::tempdir().unwrap();
    let router = registry(&dir, "https://registry.example", true);
    let path = "/local/pkg";
    request(
        &router,
        "PUT",
        path,
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    request(
        &router,
        "PUT",
        path,
        &publish("pkg", "2.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let mut doc = metadata(&router).await;
    let dist = doc["versions"]["1.0.0"]["dist"].clone();
    doc["versions"]["1.0.0"]["dist"] = Value::Null;
    doc["versions"]["1.0.0"]["deprecated"] = json!(true);
    request(&router, "PUT", path, &doc.to_string(), StatusCode::BAD_REQUEST).await;
    doc["versions"]["1.0.0"]["deprecated"] = json!("use v2");
    request(&router, "PUT", path, &doc.to_string(), StatusCode::OK).await;
    request(&router, "PUT", path, &doc.to_string(), StatusCode::CONFLICT).await;
    let updated = metadata(&router).await;
    assert_eq!(updated["versions"]["1.0.0"]["deprecated"], "use v2");
    assert_eq!(updated["versions"]["1.0.0"]["dist"], dist);
    request(
        &router,
        "PUT",
        path,
        &package("pkg", "1.0.0", "unused").to_string(),
        StatusCode::BAD_REQUEST,
    )
    .await;
}

#[tokio::test]
async fn unpublish_releases_quota_and_moves_latest() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "https://registry.example", true);
    settings.indexes[1].tokens[0]
        .actions
        .insert(peryx_identity::Action::Delete);
    let router = build_router(&settings).unwrap();
    for v in ["1.0.0", "1.1.0", "1.2.0"] {
        request(
            &router,
            "PUT",
            "/team/npm/pkg",
            &publish("pkg", v).to_string(),
            StatusCode::CREATED,
        )
        .await;
    }
    let mut doc = metadata(&router).await;
    let path = format!("/team/npm/pkg/-rev/{}", doc["_rev"].as_str().unwrap());
    request(&router, "PUT", &path, &doc.to_string(), StatusCode::BAD_REQUEST).await;
    doc["versions"].as_object_mut().unwrap().remove("1.2.0");
    request(&router, "PUT", &path, &doc.to_string(), StatusCode::OK).await;
    request(&router, "DELETE", &path, "", StatusCode::CONFLICT).await;
    let updated = metadata(&router).await;
    assert_eq!(updated["dist-tags"]["latest"], "1.1.0");
    let rev = updated["_rev"].as_str().unwrap();
    request(
        &router,
        "DELETE",
        &format!("/local/pkg/-/pkg-1.2.0.tgz/-rev/{rev}"),
        "",
        StatusCode::NOT_FOUND,
    )
    .await;
    request(&router, "GET", "/local/pkg/-/pkg-1.2.0.tgz", "", StatusCode::NOT_FOUND).await;
    request(&router, "DELETE", &format!("/local/pkg/-rev/{rev}"), "", StatusCode::OK).await;
    request(&router, "GET", "/local/pkg", "", StatusCode::NOT_FOUND).await;
    request(
        &router,
        "PUT",
        "/team/npm/other",
        &publish("other", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn unpublish_requires_delete_grant_and_volatile_storage(#[case] volatile: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "https://registry.example", true);
    settings.indexes[1].kind = peryx::config::IndexKind::Hosted { volatile };
    if !volatile {
        settings.indexes[1].tokens[0]
            .actions
            .insert(peryx_identity::Action::Delete);
    }
    let router = build_router(&settings).unwrap();
    request(&router, "DELETE", "/local/pkg/-rev/revision", "", StatusCode::FORBIDDEN).await;
}

fn primary() -> AvailabilityConfig {
    AvailabilityConfig::Dc(ReplicationConfig::Primary {
        source: "writer-a".into(),
        token: SecretSource::Literal("secret".into()),
    })
}

struct Peer(peryx_storage::blob::BlobStorage);

#[async_trait::async_trait]
impl peryx_ha::BlobAvailability for Peer {
    async fn ensure_local(
        &self,
        digest: &Digest,
    ) -> Result<Option<peryx_core::BlobMetadata>, peryx_ha::BlobAvailabilityError> {
        self.0.put_bytes_as(b"contents", digest).await.unwrap();
        Ok(self.0.head(digest).await.unwrap())
    }
}

struct MetadataDurability(bool);

#[async_trait::async_trait]
impl peryx_ha::MetadataWriteDurability for MetadataDurability {
    async fn confirm_metadata(&self, write: peryx_ha::CommittedMetadata<'_>) -> WriteDurability {
        assert_eq!(write.authority(), "npm:@org/pkg");
        if self.0 || write.kind() == peryx_ha::OperationKind::Delete {
            WriteDurability::Confirmed {
                scope: peryx_core::BlobDurability::Filesystem,
            }
        } else {
            WriteDurability::Unavailable
        }
    }
}

struct Durability(std::sync::atomic::AtomicBool);

#[async_trait::async_trait]
impl BlobWriteDurability for Durability {
    async fn confirm(&self, write: CommittedBlob<'_>) -> WriteDurability {
        assert_eq!(write.authority(), "npm:@org/pkg");
        assert_eq!(write.digest(), &Digest::of(b"contents"));
        assert_eq!(write.size(), 8);
        assert!(write.commit().is_some());
        if self.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
            WriteDurability::Confirmed {
                scope: write.evidence().scope(),
            }
        } else {
            WriteDurability::Pending
        }
    }
}

#[rstest]
#[case::dc(TopologyMode::Dc, true, "east", false)]
#[case::ha(TopologyMode::Ha, true, "east", false)]
#[case::pending(TopologyMode::Dc, false, "east", false)]
#[case::wrong_home(TopologyMode::Ha, false, "west", false)]
#[case::expired(TopologyMode::Ha, false, "east", true)]
#[tokio::test]
async fn journal_tracks_hosted_writes(
    #[case] mode: TopologyMode,
    #[case] confirmed: bool,
    #[case] home: &str,
    #[case] expired: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "https://registry.example", true);
    settings.indexes[1].tokens[0]
        .actions
        .insert(peryx_identity::Action::Delete);
    settings.availability = primary();
    let mut state = build_state(&settings).unwrap();
    let app = Arc::get_mut(&mut state).unwrap();
    let address = "http://127.0.0.1:4460/";
    let plan = ConsensusPlan::new(
        "east".into(),
        true,
        &[ConsensusMember {
            datacenter: "east".into(),
            address: address.into(),
        }],
        dir.path().join("raft/log.redb"),
        "test".into(),
        "test-token".into(),
    )
    .unwrap();
    let node = plan.ignite(app.serving.meta.clone()).await.unwrap();
    let mut capabilities = peryx_ha::AvailabilityCapabilities::default();
    if mode == TopologyMode::Ha {
        let mut group = OwnershipGroup::new((*node).clone(), DatacenterId(home.into()));
        if expired {
            group = group.with_clock(Arc::new(|| 1234));
        }
        capabilities.ownership = Some(Arc::new(group));
    }
    app.install_distributed_availability(peryx_ha::AvailabilityStateInstall {
        role: NodeRole::Writer,
        topology: TopologyConfig {
            mode,
            group: Some("test".into()),
            members: vec![TopologyMember {
                node: "primary".into(),
                dc: "east".into(),
                address: address.into(),
                role: NodeRole::Writer,
            }],
            local_node: Some("primary".into()),
        },
        blobs: peryx_ha::BlobServices::new(
            Some(Arc::new(Peer(app.serving.blobs.clone()))),
            Arc::new(Durability(confirmed.into())),
        )
        .with_metadata_durability(Arc::new(MetadataDurability(confirmed))),
        analytics: Arc::new(peryx_ha_distributed::DistributedAnalyticsCompleteness),
        capabilities,
        authority_drainer: None,
    })
    .unwrap();
    let router = router_for(state.clone(), Router::new());
    let path = "/local/@org%2fpkg";
    let status = if confirmed {
        StatusCode::CREATED
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    request(&router, "PUT", path, &publish("@org/pkg", "1.0.0").to_string(), status).await;
    let journal = state.serving.meta.journal_after(0, 10).unwrap();
    if expired || home != "east" {
        assert!(journal.is_empty());
        request(&router, "GET", path, "", StatusCode::NOT_FOUND).await;
        return;
    }
    assert_eq!(journal.len(), 1);
    assert_eq!(
        state
            .serving
            .meta
            .quota_usage("local")
            .unwrap()
            .artifact_bytes
            .committed,
        8
    );
    if !confirmed {
        request(
            &router,
            "PUT",
            path,
            &publish("@org/pkg", "1.0.0").to_string(),
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(state.serving.meta.journal_after(0, 10).unwrap().len(), 1);
    }
    assert_eq!(journal[0].blobs[0].sha256, Digest::of(b"contents").as_str());
    let meta = &state.serving.meta;
    let bytes = meta.get_driver_value("npm:hosted/local/@org/pkg").unwrap().unwrap();
    let alias = String::from_utf8(bytes).unwrap().replace("@org/pkg", "@org/pkg-copy");
    meta.put_driver_value("npm:hosted/local/@org/pkg-copy", alias.as_bytes())
        .unwrap();
    let digest = Digest::of(b"contents");
    assert!(state.serving.blobs.delete(&digest).await.unwrap());
    meta.delete_artifact_placement(digest.as_str()).unwrap();
    let search = "/local/+search?q=pkg&availability=local";
    assert_eq!(get_json(&router, search).await["total"], 0);
    assert_eq!(
        request(&router, "GET", "/local/@org%2fpkg/-/pkg-1.0.0.tgz", "", StatusCode::OK).await,
        "contents"
    );
    assert_eq!(get_json(&router, search).await["total"], 2);
    meta.delete_artifact_placement(digest.as_str()).unwrap();
    state.serving.bump_search_epoch();
    assert_eq!(get_json(&router, search).await["total"], 0);
    meta.record_committed_placement(digest.as_str(), peryx_ha::ArtifactSource::Proxy);
    peryx_ha::ReplicaViewApplier::apply_blob_commit(
        &*state,
        &[peryx_ha::BlobCommit {
            digest: digest.as_str().into(),
            keys: vec!["npm:hosted/local/@org/pkg-copy".into()],
        }],
    );
    assert_eq!(get_json(&router, search).await["total"], 2);
    let key = journal[0].mutations[0].key();
    assert_eq!(key, "npm:hosted/local/@org/pkg");
    let keys = [key.to_owned(), "other:key".to_owned()];
    let driver = state.replicated_apply_drivers().next().unwrap();
    assert_eq!(
        driver.apply_replicated_changes(&state.serving, &keys).unwrap(),
        [key].into()
    );
    request(
        &router,
        "PUT",
        "/local/-/package/@org%2fpkg/dist-tags/beta",
        r#""1.0.0""#,
        if confirmed {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
    )
    .await;
    let doc: Value = serde_json::from_slice(&request(&router, "GET", path, "", StatusCode::OK).await).unwrap();
    let rev = doc["_rev"].as_str().unwrap();
    request(&router, "DELETE", &format!("{path}/-rev/{rev}"), "", StatusCode::OK).await;
    let journal = state.serving.meta.journal_after(1, 10).unwrap();
    assert_eq!(journal.len(), 2);
    assert!(
        matches!(&journal[1].mutations[0],peryx_storage::meta::DriverMutation::Delete{key:deleted} if deleted==key)
    );
}

#[tokio::test]
async fn missing_blob_cannot_be_served_from_metadata_alone() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "https://registry.example", true)).unwrap();
    let router = router_for(state.clone(), Router::new());
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    assert!(state.serving.blobs.delete(&Digest::of(b"contents")).await.unwrap());
    request(&router, "GET", "/local/pkg/-/pkg-1.0.0.tgz", "", StatusCode::NOT_FOUND).await;
}

async fn get_json(router: &Router, path: &str) -> Value {
    serde_json::from_slice(&request(router, "GET", path, "", StatusCode::OK).await).unwrap()
}

#[tokio::test]
async fn virtual_search_omits_published_packages_blocked_on_the_route() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "http://localhost", true);
    settings.indexes[2].policy.block_resources.push("pkg".into());
    let router = build_router(&settings).unwrap();
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(get_json(&router, "/local/-/v1/search").await["total"], 1);
    assert_eq!(get_json(&router, "/team/npm/-/v1/search").await["total"], 0);
    let listing = get_json(&router, "/+ui/browse?index=team%2Fnpm").await;
    assert_eq!(listing["sections"][0]["rows"], json!([]));
}

#[tokio::test]
async fn search_follows_hosted_precedence_and_protection() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = registry(&dir, &upstream.uri(), false);
    for name in ["internal", "external", "broken"] {
        let mut doc = package(name, "2.0.0", "https://example.test/file");
        doc["versions"]["2.0.0"]["maintainers"] = json!([{"name":"alice"},{"username":"bob"},null]);
        if name == "broken" {
            doc["dist-tags"]["latest"] = json!("missing");
        }
        Mock::given(path(format!("/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc))
            .expect(1)
            .mount(&upstream)
            .await;
        request(&router, "GET", &format!("/remote/{name}"), "", StatusCode::OK).await;
    }
    let listing = get_json(&router, "/+ui/browse?index=team%2Fnpm").await;
    let rows = listing["sections"][0]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["cells"][0]["text"], "external");
    assert_eq!(get_json(&router, "/team/npm/-/v1/search?text=null").await["total"], 0);
    let search = "/team/npm/-/v1/search?text=external&size=1&from=0&quality=0";
    assert_eq!(
        get_json(&router, search).await["objects"][0]["package"]["maintainers"],
        json!([{"username":"alice"},{"username":"bob"}])
    );
    assert_eq!(
        get_json(&router, search).await["objects"][0]["package"]["version"],
        "2.0.0"
    );
    assert_eq!(get_json(&router, "/team/npm/-/v1/search").await["total"], 1);
    let global = "/team/npm/+search?q=external";
    assert_eq!(get_json(&router, global).await["results"][0]["type"], "cached");
    let mut doc = publish("external", "1.0.0");
    doc["versions"]["1.0.0"]["description"] = json!("Private library");
    doc["versions"]["1.0.0"]["keywords"] = json!(["test-keyword"]);
    request(&router, "PUT", "/local/external", &doc.to_string(), StatusCode::CREATED).await;
    let found = get_json(&router, "/team/npm/-/v1/search?text=private+Library+test-keyword").await;
    let published = get_json(&router, "/local/external").await["time"]["1.0.0"].clone();
    assert!(published.as_str().unwrap().ends_with('Z'));
    assert_eq!(
        found["objects"][0]["package"],
        json!({"name":"external","version":"1.0.0","description":"Private library","keywords":["test-keyword"],"maintainers":[],"date":published})
    );
    assert_eq!(get_json(&router, global).await["results"][0]["type"], "uploaded");
    request(
        &router,
        "DELETE",
        "/local/-/package/external/dist-tags/latest",
        "",
        StatusCode::OK,
    )
    .await;
    assert_eq!(get_json(&router, search).await["total"], 0);
    assert_eq!(get_json(&router, global).await["total"], 0);
    assert_eq!(upstream.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn search_filters_private_names_before_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "https://example.test", true);
    settings.indexes[1].anonymous_read = Some(false);
    settings.indexes[1].tokens[0]
        .actions
        .insert(peryx_identity::Action::Read);
    let router = build_router(&settings).unwrap();
    request(
        &router,
        "PUT",
        "/local/private",
        &publish("private", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(get_json(&router, "/+search?q=private").await["total"], 0);
    request(
        &router,
        "PUT",
        "/local/another",
        &publish("another", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(get_json(&router, "/+search?q=another").await["total"], 0);
    let path = "/team/npm/-/v1/search?text=private";
    assert_eq!(get_json(&router, path).await["total"], 1);
    let response = router
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"objects":[],"total":0})
    );
}

#[tokio::test]
async fn legacy_login_accepts_only_configured_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "https://example.test", true)).unwrap();
    let router = router_for(state.clone(), Router::new());
    let path = "/team/npm/-/user/org.couchdb.user:writer";
    request(
        &router,
        "PUT",
        path,
        r#"{"name":"writer","password":"wrong"}"#,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let bytes = request(
        &router,
        "PUT",
        path,
        r#"{"name":"writer","password":"test-secret"}"#,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["token"], "test-secret");
    let principal = peryx_ecosystem_npm::registration().rate_limit_principal.unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("authorization", "Bearer test-secret".parse().unwrap());
    assert_eq!(
        principal.resolve(&state.serving, Some(2), &headers),
        peryx_identity::Principal::Named {
            subject: "writer".into()
        }
    );
}

#[test]
fn npmrc_scopes_credentials_to_the_route() {
    let snippet = peryx_ecosystem_npm::registration().snippets.unwrap();
    let base = peryx_driver::discovery::BaseUrl::parse("https://registry.test").unwrap();
    assert_eq!(
        snippet.text(&base, "team/npm", true, "npmrc").unwrap().unwrap(),
        "registry=https://registry.test/team/npm/\n//registry.test/team/npm/:_authToken=${NPM_TOKEN}\n"
    );
    assert_eq!(
        snippet.text(&base, "team/npm", false, "npmrc").unwrap().unwrap(),
        "registry=https://registry.test/team/npm/\n"
    );
    assert!(snippet.text(&base, "team/npm", true, "pip").unwrap().is_none());
}

const AUDIT: &str = "/team/npm/-/npm/v1/security/advisories/bulk";

fn audit_settings(dir: &TempDir, upstream: &MockServer) -> Config {
    let mut settings = config(dir, &upstream.uri(), false);
    settings.indexes[2]
        .ecosystem_settings
        .insert("audit_upstream".into(), "remote/primary".into());
    settings
}

#[tokio::test]
async fn audit_does_not_forward_private_or_pinned_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let mut settings = audit_settings(&dir, &upstream);
    if let peryx::config::IndexKind::Cached { routing, .. } = &mut settings.indexes[0].kind {
        let mut other = routing.upstreams[0].clone();
        "other".clone_into(&mut other.name);
        routing.upstreams.push(other);
        routing.pins.insert("pinned".into(), "other".into());
    }
    let router = build_router(&settings).unwrap();
    request(
        &router,
        "PUT",
        "/local/private",
        &publish("private", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    for name in ["internal", "private", "pinned"] {
        request(
            &router,
            "POST",
            AUDIT,
            &json!({name:["1.0.0"],"pkg":["1.2.3"]}).to_string(),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    request(
        &router,
        "POST",
        "/remote/-/npm/v1/security/advisories/bulk",
        "{}",
        StatusCode::NOT_FOUND,
    )
    .await;
    request(
        &router,
        "POST",
        AUDIT,
        r#"{"pkg":["invalid"]}"#,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn audit_sends_only_validated_packages() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = build_router(&audit_settings(&dir, &upstream)).unwrap();
    let result = json!({"pkg":[{"id":17,"severity":"high"}]});
    Mock::given(method("POST"))
        .and(path("/-/npm/v1/security/advisories/bulk"))
        .and(wiremock::matchers::body_json(json!({"pkg":["1.2.3"]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(&result))
        .expect(1)
        .mount(&upstream)
        .await;
    let response = gzip_audit(&router, br#"{"pkg":["1.2.3"]}"#).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), result);
    let requests = upstream.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("authorization"));
}

async fn gzip_audit(router: &Router, bytes: &[u8]) -> axum::response::Response {
    use std::io::Write as _;
    let mut encoded = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoded.write_all(bytes).unwrap();
    let req = Request::post(AUDIT)
        .header("authorization", "Bearer test-secret")
        .header("content-encoding", "gzip")
        .body(Body::from(encoded.finish().unwrap()))
        .unwrap();
    router.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn audit_rejects_oversized_or_unsupported_requests() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = build_router(&audit_settings(&dir, &upstream)).unwrap();
    let oversized = vec![b' '; 8 * 1024 * 1024 + 1];
    assert_eq!(
        gzip_audit(&router, &oversized).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let req = Request::post(AUDIT)
        .header("content-encoding", "unknown")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(req).await.unwrap().status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(oversized))
        .expect(1)
        .mount(&upstream)
        .await;
    request(&router, "POST", AUDIT, "{}", StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn audit_does_not_follow_redirects() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = build_router(&audit_settings(&dir, &upstream)).unwrap();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/redirect"))
        .expect(1)
        .mount(&upstream)
        .await;
    request(&router, "POST", AUDIT, "{}", StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn audit_requires_a_named_source() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "https://example.test", false);
    settings.indexes[0]
        .ecosystem_settings
        .insert("audit_upstream".into(), true.into());
    assert!(format!("{:#}", build_router(&settings).unwrap_err()).contains("audit_upstream requires index/source"));
}

#[tokio::test]
async fn provenance_binds_the_scoped_name_and_tarball() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "https://example.test", true);
    settings.indexes[1].tokens[0]
        .actions
        .insert(peryx_identity::Action::Delete);
    let router = build_router(&settings).unwrap();
    let mut doc = publish("@org/pkg", "1.0.0");
    let path = "/team/npm/@org%2fpkg";
    let proof = "/team/npm/-/npm/v1/attestations/@org/pkg@1.0.0";
    let mut statement = json!({"predicateType":"https://slsa.dev/provenance/v1","subject":[{"name":"pkg:npm/%40org/pkg@1.0.0","digest":{"sha512":"wrong"}}]});
    let attachment = &mut doc["_attachments"]["@org/pkg-1.0.0.sigstore"];
    *attachment = json!({"data":"invalid","length":0});
    request(&router, "PUT", path, &doc.to_string(), StatusCode::BAD_REQUEST).await;
    for status in [StatusCode::BAD_REQUEST, StatusCode::CREATED] {
        let bundle =
            json!({"dsseEnvelope":{"payload":STANDARD.encode(statement.to_string()),"signatures":[{"sig":"test"}]}});
        let data = bundle.to_string();
        doc["_attachments"]["@org/pkg-1.0.0.sigstore"] = json!({"data":data,"length":data.len()});
        request(&router, "PUT", path, &doc.to_string(), status).await;
        if status == StatusCode::CREATED {
            let info = get_json(&router, path).await;
            assert_eq!(
                info["versions"]["1.0.0"]["dist"]["attestations"]["url"],
                format!("http://registry.test{proof}")
            );
            assert_eq!(
                get_json(&router, &format!("{path}/latest")).await,
                info["versions"]["1.0.0"]
            );
            assert_eq!(get_json(&router, proof).await["attestations"][0]["bundle"], bundle);
            let page = get_json(&router, "/+ui/browse?index=local&package=%40org%2Fpkg").await;
            assert_eq!(
                page["sections"][0]["entries"][2]["href"],
                "/local/-/npm/v1/attestations/@org/pkg@1.0.0"
            );
        }
        statement["subject"][0]["digest"]["sha512"] = json!(hex::encode(Sha512::digest(b"contents")));
    }
    doc["_attachments"]["unrelated"] = json!({"length":0,"data":""});
    request(&router, "PUT", path, &doc.to_string(), StatusCode::BAD_REQUEST).await;
    request(
        &router,
        "PUT",
        path,
        &publish("@org/pkg", "2.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let mut update = get_json(&router, path).await;
    let rev = update["_rev"].as_str().unwrap().to_owned();
    update["versions"].as_object_mut().unwrap().remove("1.0.0");
    request(
        &router,
        "PUT",
        &format!("{path}/-rev/{rev}"),
        &update.to_string(),
        StatusCode::OK,
    )
    .await;
    request(&router, "GET", proof, "", StatusCode::NOT_FOUND).await;
}

#[test]
fn npm_openapi_distinguishes_publishing_from_reading() {
    let spec: Value = serde_json::from_str(&peryx::api::openapi_json()).unwrap();
    let endpoint = &spec["paths"]["/{route}/{package}"];
    assert!(endpoint["put"]["responses"]["409"].is_object());
    assert!(endpoint["get"]["responses"]["200"].is_object());
    assert!(
        spec["paths"]["/{route}/-/v1/search"]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "text")
    );
}

#[tokio::test]
async fn cache_maintenance_preserves_hosted_versions() {
    use peryx_ecosystem_npm::ECOSYSTEM;
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let state = build_state(&config(&dir, &upstream.uri(), false)).unwrap();
    let router = router_for(state.clone(), Router::new());
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package("pkg", "1.0.0", "https://example.test/file")))
        .expect(1)
        .mount(&upstream)
        .await;
    request(&router, "GET", "/remote/pkg", "", StatusCode::OK).await;
    for version in ["1.0.0", "2.0.0"] {
        request(
            &router,
            "PUT",
            "/local/pkg",
            &publish("pkg", version).to_string(),
            StatusCode::CREATED,
        )
        .await;
    }
    let drivers = state.driver_set();
    let meta = &state.serving.meta;
    let summary = drivers
        .get_index_summary(&ECOSYSTEM)
        .unwrap()
        .summarize_indexes(meta, &["local".into(), "remote".into()], 1)
        .unwrap();
    assert_eq!(summary["remote"].resource_count, 1);
    assert_eq!(summary["local"].write_count, 2);
    assert_eq!(summary["local"].recent_writes.len(), 1);
    assert!(summary["local"].recent_writes[0].written_at.is_some());
    let inspect = drivers
        .cache_inspect_drivers()
        .find(|(id, _)| **id == ECOSYSTEM)
        .unwrap()
        .1;
    let pages = inspect.served_cache_pages(&state.serving, &["remote"]).unwrap();
    assert_eq!(pages[0].resource, "pkg");
    assert!(pages[0].record_bytes > pages[0].body_bytes);
    let purge = drivers.get_cache_purge(&ECOSYSTEM).unwrap();
    for apply in [false, true] {
        let report = purge
            .purge_served_resource(state.serving.clone(), "remote", "pkg", apply)
            .await
            .unwrap();
        assert_eq!(report.categories[0].1, 1);
        assert_eq!(
            inspect.served_cache_record_counts(&state.serving).unwrap()[0].1,
            u64::from(!apply)
        );
    }
    assert_eq!(get_json(&router, "/local/pkg/latest").await["version"], "2.0.0");
    let fsck = drivers.fsck_drivers().find(|(id, _)| **id == ECOSYSTEM).unwrap().1;
    let mut report = Vec::new();
    assert_eq!(
        fsck.fsck_metadata(meta, &state.serving.blobs, &state.serving.indexes, &mut report)
            .unwrap(),
        0
    );
    meta.put_driver_value("npm:cached/remote/pkg", b"invalid").unwrap();
    assert!(inspect.served_cache_pages(&state.serving, &["remote"]).is_err());
    assert_eq!(
        fsck.fsck_metadata(meta, &state.serving.blobs, &state.serving.indexes, &mut report)
            .unwrap(),
        1
    );
    assert!(String::from_utf8(report).unwrap().contains("npm:cached/remote/pkg"));
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn browse_respects_layer_access(#[case] public: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "https://example.test", true);
    settings.indexes[1].anonymous_read = Some(public);
    let state = build_state(&settings).unwrap();
    let router = router_for(state.clone(), Router::new());
    request(
        &router,
        "PUT",
        "/local/@team%2Fwidgets",
        &publish("@team/widgets", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let access = peryx_driver::access::ReadAccess::from_headers(&state.serving, &axum::http::HeaderMap::new());
    let driver = state.driver_set().get_browse(&peryx_ecosystem_npm::ECOSYSTEM).unwrap();
    let browse = || {
        driver.browse(peryx_driver::serving::BrowseRequest {
            state: state.serving.clone(),
            position: 2,
            raw_query: String::new(),
            access: &access,
            base: None,
        })
    };
    state
        .serving
        .meta
        .put_driver_value("npm:cached/remote/internal", b"invalid")
        .unwrap();
    let page = browse().await.unwrap().unwrap();
    assert_eq!(page.title, "all");
    let peryx_core::BrowseSection::Table { rows, .. } = &page.sections[0] else {
        panic!("missing package table")
    };
    assert_eq!(rows.len(), usize::from(public));
    if public {
        let cells = &rows[0].cells;
        assert_eq!(cells[0].text, "@team/widgets");
        assert_eq!(cells[1].text, "1.0.0");
        assert_eq!(
            cells[0].href.as_deref(),
            Some("/browse?index=team%2Fnpm&package=%40team%2Fwidgets")
        );
        let detail = get_json(&router, "/+ui/browse?index=team%2Fnpm&package=%40team%2Fwidgets").await;
        assert_eq!(detail["command"], "npm install @team/widgets@1.0.0");
        assert_eq!(
            detail["sections"][0]["entries"][0]["href"],
            "/team/npm/@team/widgets/-/widgets-1.0.0.tgz"
        );
        state
            .serving
            .meta
            .put_driver_value("npm:cached/remote/external", b"invalid")
            .unwrap();
        assert!(matches!(
            browse().await,
            Err(peryx_driver::serving::BrowseError::Internal(_))
        ));
        request(
            &router,
            "GET",
            "/+ui/browse?index=team%2Fnpm",
            "",
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .await;
    } else {
        assert!(browse_package(&state, "@team%2Fwidgets").await.is_none());
    }
}

#[rstest]
#[case(1, "/local/pkg", false, StatusCode::INSUFFICIENT_STORAGE)]
#[case(1, "/local/pkg", true, StatusCode::CREATED)]
#[case(2, "/team/npm/pkg", false, StatusCode::INSUFFICIENT_STORAGE)]
#[tokio::test]
async fn package_limit_counts_each_release(
    #[case] position: usize,
    #[case] route: &str,
    #[case] audit: bool,
    #[case] expected: StatusCode,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "http://localhost", true);
    settings.indexes[position].policy.max_resource_size_bytes = Some(15);
    settings.indexes[position].policy.quota_audit = audit;
    let router = build_router(&settings).unwrap();
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    request(&router, "PUT", route, &publish("pkg", "2.0.0").to_string(), expected).await;
}

#[tokio::test]
async fn upstream_expiry_evicts_deleted_packages() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let mut settings = config(&dir, &upstream.uri(), false);
    settings.cache_ttl_secs = 300;
    let mut state = build_state(&settings).unwrap();
    let now = Arc::new(AtomicI64::new(1000));
    let clock = now.clone();
    Arc::get_mut(&mut Arc::get_mut(&mut state).unwrap().serving)
        .unwrap()
        .clock = Arc::new(move || clock.load(Ordering::Relaxed));
    let router = router_for(state, Router::new());
    Mock::given(path("/pkg"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Cache-Control", "max-age=60, s-maxage=10")
                .set_body_json(package("pkg", "1.0.0", &upstream.uri())),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&upstream)
        .await;
    get_json(&router, "/remote/pkg").await;
    assert_eq!(get_json(&router, "/remote/-/v1/search").await["total"], 1);
    now.store(1009, Ordering::Relaxed);
    get_json(&router, "/remote/pkg").await;
    now.store(1010, Ordering::Relaxed);
    request(&router, "GET", "/remote/pkg", "", StatusCode::NOT_FOUND).await;
    assert_eq!(get_json(&router, "/remote/-/v1/search").await["total"], 0);
    drop(router);
    let offline = registry(&dir, &upstream.uri(), true);
    request(&offline, "GET", "/remote/pkg", "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn private_upstream_response_is_not_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = registry(&dir, &upstream.uri(), false);
    Mock::given(path("/pkg"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Cache-Control", "private")
                .set_body_json(package("pkg", "1.0.0", &format!("{}/bytes", upstream.uri()))),
        )
        .mount(&upstream)
        .await;
    assert_eq!(get_json(&router, "/remote/pkg").await["name"], "pkg");
    Mock::given(path("/bytes"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("contents"))
        .mount(&upstream)
        .await;
    assert_eq!(
        request(&router, "GET", "/remote/pkg/-/pkg-1.0.0.tgz", "", StatusCode::OK).await,
        "contents"
    );
    assert_eq!(get_json(&router, "/remote/-/v1/search").await["total"], 0);
}

#[tokio::test]
async fn virtual_cache_miss_enforces_the_route_size_limit() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let mut settings = config(&dir, &upstream.uri(), false);
    settings.indexes[2].policy.max_artifact_size_bytes = Some(7);
    let state = build_state(&settings).unwrap();
    let router = router_for(state.clone(), Router::new());
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package(
            "pkg",
            "1.0.0",
            &format!("{}/bytes", upstream.uri()),
        )))
        .mount(&upstream)
        .await;
    Mock::given(path("/bytes"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("contents"))
        .expect(2)
        .mount(&upstream)
        .await;
    request(
        &router,
        "GET",
        "/team/npm/pkg/-/pkg-1.0.0.tgz",
        "",
        StatusCode::FORBIDDEN,
    )
    .await;
    state.serving.meta.shutdown_policy_decisions();
    let history = state
        .serving
        .meta
        .query_policy_decisions(&peryx_storage::meta::PolicyDecisionQuery {
            repository: Some("all".into()),
            resource: Some("pkg".into()),
            rule: Some("max-artifact-size".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(history.decisions.len(), 1);
    assert_eq!(
        request(&router, "GET", "/remote/pkg/-/pkg-1.0.0.tgz", "", StatusCode::OK).await,
        "contents"
    );
}

#[tokio::test]
async fn cached_older_release_counts_as_local_and_refills_after_blob_loss() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let url = format!("{}/bytes", upstream.uri());
    let mut doc = package("pkg", "2.0.0", &url);
    doc["versions"]["1.0.0"] = package("pkg", "1.0.0", &url)["versions"]["1.0.0"].take();
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(doc))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/bytes"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("contents"))
        .expect(2)
        .mount(&upstream)
        .await;
    let mut settings = config(&dir, &upstream.uri(), false);
    settings.indexes[2].policy.max_artifact_size_bytes = Some(7);
    let state = build_state(&settings).unwrap();
    let router = router_for(state.clone(), Router::new());
    let search = "/remote/+search?q=pkg&availability=local";
    get_json(&router, "/remote/pkg").await;
    assert_eq!(get_json(&router, search).await["total"], 0);
    let path = "/remote/pkg/-/pkg-1.0.0.tgz";
    assert_eq!(request(&router, "GET", path, "", StatusCode::OK).await, "contents");
    let blocked = get_json(&router, "/+ui/browse?index=team%2Fnpm&package=pkg&version=1.0.0").await;
    assert_eq!(blocked["badges"][1]["label"], "blocked by size policy");
    assert!(blocked["sections"][0]["entries"][0]["href"].is_null());
    assert!(blocked["command"].is_null());
    assert_eq!(get_json(&router, search).await["total"], 1);
    assert_eq!(
        get_json(&router, "/team/npm/+search?q=pkg&availability=local").await["total"],
        0
    );
    request(
        &router,
        "GET",
        "/team/npm/pkg/-/pkg-1.0.0.tgz",
        "",
        StatusCode::FORBIDDEN,
    )
    .await;
    request(
        &router,
        "PUT",
        "/local/copy",
        &publish("copy", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    state
        .serving
        .meta
        .delete_artifact_placement(Digest::of(b"contents").as_str())
        .unwrap();
    state.serving.bump_search_epoch();
    let detail = "/+ui/browse?index=remote&package=pkg&version=1.0.0";
    assert_eq!(
        get_json(&router, detail).await["badges"][1]["label"],
        "location unknown"
    );
    let copy = "/local/+search?q=copy&availability=local";
    assert_eq!(get_json(&router, copy).await["total"], 0);
    assert_eq!(get_json(&router, search).await["total"], 0);
    assert!(state.serving.blobs.delete(&Digest::of(b"contents")).await.unwrap());
    let latest = "/remote/pkg/-/pkg-2.0.0.tgz";
    assert_eq!(request(&router, "GET", latest, "", StatusCode::OK).await, "contents");
    assert_eq!(get_json(&router, copy).await["total"], 1);
    assert_eq!(get_json(&router, detail).await["badges"][1]["label"], "local");
    assert_eq!(request(&router, "GET", path, "", StatusCode::OK).await, "contents");
}

#[tokio::test]
async fn offline_search_honors_a_new_source_pin() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package("pkg", "1.0.0", &upstream.uri())))
        .expect(1)
        .mount(&upstream)
        .await;
    let router = registry(&dir, &upstream.uri(), false);
    get_json(&router, "/remote/pkg").await;
    assert_eq!(get_json(&router, "/remote/+search?q=pkg").await["total"], 1);
    drop(router);
    let mut settings = config(&dir, &upstream.uri(), true);
    if let peryx::config::IndexKind::Cached { routing, .. } = &mut settings.indexes[0].kind {
        let mut other = routing.upstreams[0].clone();
        "other".clone_into(&mut other.name);
        routing.upstreams.push(other);
        routing.pins.insert("pkg".into(), "other".into());
    }
    let router = build_router(&settings).unwrap();
    request(&router, "GET", "/remote/pkg", "", StatusCode::NOT_FOUND).await;
    assert_eq!(get_json(&router, "/remote/-/v1/search").await["total"], 0);
    assert_eq!(get_json(&router, "/remote/+search?q=pkg").await["total"], 0);
}

#[rstest]
#[case("no-cache")]
#[case("s-maxage=0")]
#[case("max-age=0, must-revalidate")]
#[tokio::test]
async fn required_revalidation_prevents_stale_reads(#[case] directive: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = registry(&dir, &upstream.uri(), false);
    Mock::given(path("/pkg"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Cache-Control", directive)
                .set_body_json(package("pkg", "1.0.0", &upstream.uri())),
        )
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(501))
        .mount(&upstream)
        .await;
    assert_eq!(get_json(&router, "/remote/pkg").await["name"], "pkg");
    request(&router, "GET", "/remote/pkg", "", StatusCode::BAD_GATEWAY).await;
}

#[rstest]
#[case("127.0.0.1:443", "https://packages.example")]
#[case("192.0.2.1:443", "http://backend:4433")]
#[tokio::test]
async fn tarball_origin_respects_proxy_trust(#[case] peer: &str, #[case] origin: &str) {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "http://localhost", true);
    settings.rate_limit.trusted_proxies = vec!["127.0.0.1/32".parse().unwrap()];
    let router = build_router(&settings).unwrap();
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    let req = Request::get("/team/npm/pkg/latest")
        .header("host", "backend:4433")
        .header("x-forwarded-host", "packages.example")
        .header("x-forwarded-proto", "https")
        .extension(axum::extract::ConnectInfo(
            peer.parse::<std::net::SocketAddr>().unwrap(),
        ))
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(req).await.unwrap();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc["dist"]["tarball"], format!("{origin}/team/npm/pkg/-/pkg-1.0.0.tgz"));
}

#[tokio::test]
async fn nested_metadata_cannot_leave_unreadable_records() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let state = build_state(&config(&dir, &upstream.uri(), false)).unwrap();
    let router = router_for(state.clone(), Router::new());
    let mut extra = Value::Null;
    for _ in 0..126 {
        extra = Value::Array(vec![extra]);
    }
    let mut remote = package("pkg", "1.0.0", &upstream.uri());
    remote["extra"] = extra.clone();
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote))
        .mount(&upstream)
        .await;
    request(&router, "GET", "/remote/pkg", "", StatusCode::BAD_GATEWAY).await;
    let mut doc = publish("pkg", "1.0.0");
    doc["extra"] = extra;
    request(&router, "PUT", "/local/pkg", &doc.to_string(), StatusCode::BAD_REQUEST).await;
    assert!(
        state
            .serving
            .blobs
            .head(&Digest::of(b"contents"))
            .await
            .unwrap()
            .is_none()
    );
    request(
        &router,
        "PUT",
        "/local/pkg",
        &publish("pkg", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(get_json(&router, "/local/pkg/latest").await["version"], "1.0.0");
    assert_eq!(get_json(&router, "/remote/-/v1/search").await["total"], 0);
}

#[tokio::test]
async fn checkpoint_replacement_reloads_cached_search_results() {
    use peryx_ha::ReplicaViewApplier as _;
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(&dir, "http://localhost", true);
    settings.availability = primary();
    let state = build_state(&settings).unwrap();
    let router = router_for(state.clone(), Router::new());
    let key = "npm:hosted/local/pkg";
    let search = "/local/-/v1/search";
    let mut first = publish("pkg", "1.0.0");
    first["versions"]["1.0.0"]["description"] = json!("original");
    request(&router, "PUT", "/local/pkg", &first.to_string(), StatusCode::CREATED).await;
    let global = "/local/+search?q=pkg&availability=local";
    assert_eq!(get_json(&router, global).await["total"], 1);
    let checkpoint = state.serving.meta.get_driver_value(key).unwrap().unwrap();
    let mut second = publish("pkg", "2.0.0");
    second["versions"]["2.0.0"]["description"] = json!("replacement");
    request(&router, "PUT", "/local/pkg", &second.to_string(), StatusCode::CREATED).await;
    assert_eq!(get_json(&router, global).await["results"][0]["summary"], "replacement");
    assert_eq!(
        get_json(&router, search).await["objects"][0]["package"]["version"],
        "2.0.0"
    );
    state.serving.meta.put_driver_value(key, &checkpoint).unwrap();
    state.invalidate_checkpoint();
    state.replace_checkpoint(1).unwrap();
    let restored = get_json(&router, global).await;
    assert_eq!(restored["total"], 1);
    assert_eq!(restored["results"][0]["summary"], "original");
    assert_eq!(
        get_json(&router, search).await["objects"][0]["package"]["version"],
        "1.0.0"
    );
}

#[tokio::test]
async fn search_recovers_when_missing_versions_exceed_the_tracking_limit() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "https://registry.example", true)).unwrap();
    let router = router_for(state.clone(), Router::new());
    let meta = &state.serving.meta;
    let mut record = json!({
        "package": package("original", "1.0.0", "https://registry.example/bytes"),
        "source": "", "fetched": 0, "blobs": {"1.0.0": Digest::of(b"contents").as_str()}
    });
    for patch in 0..4096_u32 {
        let version = format!("0.0.{patch}");
        record["package"]["versions"][&version] = json!({"name": "original", "version": version});
        record["blobs"][&version] = json!(Digest::of(&patch.to_be_bytes()).as_str());
    }
    meta.put_driver_value("npm:hosted/local/original", &serde_json::to_vec(&record).unwrap())
        .unwrap();
    let search = "/local/+search?q=original&availability=local";
    assert_eq!(get_json(&router, search).await["total"], 0);
    request(
        &router,
        "PUT",
        "/local/copy",
        &publish("copy", "1.0.0").to_string(),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(get_json(&router, search).await["total"], 1);
}

async fn browse_package(state: &peryx_driver::AppState, name: &str) -> Option<peryx_core::BrowsePage> {
    let access = peryx_driver::access::ReadAccess::from_headers(&state.serving, &axum::http::HeaderMap::new());
    state
        .driver_set()
        .get_browse(&peryx_ecosystem_npm::ECOSYSTEM)
        .unwrap()
        .browse(peryx_driver::serving::BrowseRequest {
            state: state.serving.clone(),
            position: 2,
            raw_query: format!("package={name}"),
            access: &access,
            base: None,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn browse_cached_release_without_latest() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let router = registry(&dir, &upstream.uri(), false);
    let mut doc = package("widgets", "2.0.0", "https://example.test/file");
    doc["versions"]["1.0.0"] = package("widgets", "1.0.0", "https://example.test/file")["versions"]["1.0.0"].take();
    doc["dist-tags"] = json!({"next":"2.0.0"});
    doc["readme"] = json!("# Widgets\n\n<script>bad()</script>");
    doc["versions"]["2.0.0"]["dependencies"] = json!({"react":"^19"});
    Mock::given(path("/widgets"))
        .respond_with(ResponseTemplate::new(200).set_body_json(doc))
        .expect(1)
        .mount(&upstream)
        .await;
    get_json(&router, "/remote/widgets").await;
    let listing = get_json(&router, "/+ui/browse?index=remote").await;
    assert_eq!(listing["sections"][0]["rows"][0]["cells"][1]["text"], "2.0.0");
    let detail = get_json(&router, "/+ui/browse?index=remote&package=widgets").await;
    assert_eq!(detail["badges"][0]["label"], "cached");
    assert_eq!(detail["badges"][1]["label"], "metadata only");
    assert_eq!(detail["subtitle"], "2.0.0");
    let first = get_json(&router, "/+ui/browse?index=remote&package=widgets&version=1.0.0").await;
    assert_eq!(first["command"], "npm install widgets@1.0.0");
    assert_eq!(detail["sections"][1]["rows"][0]["cells"][1]["text"], "next");
    assert_eq!(detail["sections"][2]["entries"][0]["value"], "^19");
    let html = detail["sections"][3]["html"].as_str().unwrap();
    assert!(html.contains("<h1>Widgets</h1>"));
    assert!(!html.contains("script"));
    for query in [
        "package=widgets&version=9",
        "package=missing",
        "package=widgets%2Fother",
        "package=internal",
    ] {
        request(
            &router,
            "GET",
            &format!("/+ui/browse?index=team%2Fnpm&{query}"),
            "",
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

#[tokio::test]
async fn npm_browse_dispatch_rejects_unrelated_routes() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(&config(&dir, "https://example.test", true)).unwrap();
    let driver = peryx_ecosystem_npm::registration().browse.unwrap();
    for uri in ["/+ui/project?index=local", "/+ui/browse?index=other"] {
        let response = driver
            .dispatch(state.clone(), Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn locked_install_commits_one_reference_with_local_placement() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let url = upstream.uri();
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package("pkg", "1.0.0", &format!("{url}/bytes"))))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/bytes"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("contents"))
        .expect(1)
        .mount(&upstream)
        .await;
    let state = build_state(&config(&dir, &url, false)).unwrap();
    let router = router_for(state.clone(), Router::new());
    let meta = &state.serving.meta;
    let revision = meta.reference_revision().unwrap();
    let serial = meta.current_serial().unwrap();
    let path = "/remote/pkg/-/pkg-1.0.0.tgz";
    assert_eq!(request(&router, "GET", path, "", StatusCode::OK).await, "contents");
    assert_eq!(meta.reference_revision().unwrap(), revision + 1);
    assert_eq!(meta.current_serial().unwrap(), serial);
    assert_eq!(
        get_json(&router, "/remote/+search?q=pkg&availability=local").await["total"],
        1
    );
    assert_eq!(get_json(&router, "/remote/pkg/latest").await["version"], "1.0.0");
}

#[tokio::test]
async fn metadata_alone_cannot_satisfy_an_offline_install() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    let url = upstream.uri();
    Mock::given(path("/pkg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(package("pkg", "1.0.0", &format!("{url}/bytes"))))
        .expect(1)
        .mount(&upstream)
        .await;
    {
        let router = registry(&dir, &url, false);
        assert_eq!(get_json(&router, "/remote/pkg/latest").await["version"], "1.0.0");
    }
    let router = registry(&dir, &url, true);
    assert_eq!(get_json(&router, "/remote/pkg/latest").await["version"], "1.0.0");
    request(&router, "GET", "/remote/pkg/-/pkg-1.0.0.tgz", "", StatusCode::NOT_FOUND).await;
}
