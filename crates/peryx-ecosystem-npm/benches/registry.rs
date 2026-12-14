#![allow(
    clippy::significant_drop_tightening,
    reason = "criterion_group! expands to a temporary flagged by this nursery lint"
)]

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use peryx_driver::AppState;
use peryx_ecosystem_npm::{ECOSYSTEM, registration};
use peryx_identity::{Action, Glob, Grant, IndexAcl, NamedToken};
use peryx_index::{Index, IndexKind};
use peryx_policy::Policy;
use peryx_storage::blob::BlobStore;
use peryx_storage::meta::MetaStore;
use peryx_upstream::{NamedUpstream, UpstreamClient, UpstreamRouter};
use serde_json::json;
use sha2::{Digest as _, Sha512};
use tower::ServiceExt as _;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn index(name: &str, kind: IndexKind) -> Index {
    Index {
        name: name.to_owned(),
        route: name.to_owned(),
        ecosystem: ECOSYSTEM,
        kind,
        policy: Policy::default(),
        acl: IndexAcl::default(),
    }
}

fn registry(dir: &tempfile::TempDir, upstream: &str) -> Router {
    let mut hosted = index("local", IndexKind::Hosted { volatile: false });
    hosted.acl.tokens.push(NamedToken {
        name: "writer".to_owned(),
        secret: "bench-token".to_owned(),
        grants: vec![Grant {
            resources: vec![Glob::new("*")],
            actions: [Action::Write].into(),
        }],
        expires_at: None,
    });
    let cached = index(
        "remote",
        IndexKind::Cached {
            client: UpstreamClient::new(upstream).unwrap(),
            offline: false,
        },
    );
    let virtual_index = index(
        "all",
        IndexKind::Virtual {
            layers: vec![0, 1],
            write_target: Some(0),
        },
    );
    let mut state = AppState::with_clock(
        MetaStore::open(dir.path().join("meta.redb")).unwrap(),
        BlobStore::new(dir.path().join("blobs")),
        60,
        vec![hosted, cached, virtual_index],
        Arc::new(|| 1000),
    );
    let source = NamedUpstream::new("primary", UpstreamClient::new(upstream).unwrap());
    Arc::get_mut(&mut state.serving)
        .unwrap()
        .upstream_routes
        .insert("remote".to_owned(), UpstreamRouter::new(vec![source]).unwrap());
    registration()
        .runtime
        .install(&mut state.runtime_install_context().unwrap(), &[])
        .unwrap();
    peryx_http::router(Arc::new(state))
}

async fn get(app: &Router, uri: &str) -> usize {
    let request = Request::get(uri)
        .header("host", "registry.test")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    to_bytes(response.into_body(), usize::MAX).await.unwrap().len()
}

fn bench_registry(criterion: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(MockServer::start());
    let dir = tempfile::tempdir().unwrap();
    let app = registry(&dir, &server.uri());
    let bytes = vec![0x71; 65536];
    let dist = json!({"tarball":format!("{}/file.tgz",server.uri()),"integrity":format!("sha512-{}",STANDARD.encode(Sha512::digest(&bytes)))});
    let versions = (0..100)
        .map(|patch| {
            let version = format!("1.0.{patch}");
            (
                version.clone(),
                json!({"name":"external","version":version,"dist":dist,"dependencies":{"dep":"^1.0.0"}}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let package = json!({"name":"external","dist-tags":{"latest":"1.0.99"},"versions":versions});
    let body = json!({"name":"@org/lib","dist-tags":{"latest":"1.0.0"},
        "versions":{"1.0.0":{"name":"@org/lib","version":"1.0.0","dist":dist}},
        "_attachments":{"lib-1.0.0.tgz":{"data":STANDARD.encode(&bytes),"length":bytes.len()}}})
    .to_string();
    let publish = || {
        Request::put("/all/@org%2flib")
            .header("authorization", "Bearer bench-token")
            .body(Body::from(body.clone()))
            .unwrap()
    };
    runtime.block_on(async {
        Mock::given(path("/external"))
            .respond_with(ResponseTemplate::new(200).set_body_json(package))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/file.tgz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(get(&app, "/all/external/-/external-1.0.99.tgz").await, bytes.len());
        assert_eq!(
            app.clone().oneshot(publish()).await.unwrap().status(),
            StatusCode::CREATED
        );
    });
    for (name, uri) in [
        ("npm_hosted_scoped_metadata", "/local/@org%2flib"),
        ("npm_virtual_dist_tag", "/all/@org%2flib/latest"),
        ("npm_cached_metadata_100_versions", "/remote/external"),
        ("npm_cached_latest_100_versions", "/all/external/latest"),
        ("npm_virtual_cached_tarball_64k", "/all/external/-/external-1.0.99.tgz"),
    ] {
        criterion.bench_function(name, |bencher| {
            bencher.to_async(&runtime).iter(|| get(&app, uri));
        });
    }
    criterion.bench_function("npm_virtual_publish_64k", |bencher| {
        bencher.iter_batched_ref(
            || {
                let dir = tempfile::tempdir().unwrap();
                (registry(&dir, &server.uri()), dir, Some(publish()))
            },
            |(app, _, request)| {
                let response = runtime.block_on(app.clone().oneshot(request.take().unwrap())).unwrap();
                assert_eq!(response.status(), StatusCode::CREATED);
            },
            BatchSize::PerIteration,
        );
    });
    runtime.block_on(server.verify());
}

criterion_group!(benches, bench_registry);
criterion_main!(benches);
