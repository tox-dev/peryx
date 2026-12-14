use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use peryx_bench_core::context::BenchmarkContext;
use sha2::{Digest as _, Sha512};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

use super::*;

fn tarball(name: &str) -> Vec<u8> {
    let json = serde_json::to_vec(&serde_json::json!({"name":name,"version":"1.0.0"})).unwrap();
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_size(json.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "package/package.json", json.as_slice())
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

#[tokio::test]
async fn compares_locked_installs_and_http_reads_with_a_local_origin() {
    let source = MockServer::start().await;
    let root = tempfile::tempdir().unwrap();
    let context = BenchmarkContext::with_scratch(
        peryx_test_support::peryx_binary(),
        root.path().join("report.toml"),
        root.path().into(),
    );
    let names = ["pkg", "@org/lib"];
    let bodies = names.map(tarball);
    let integrity = bodies
        .each_ref()
        .map(|bytes| format!("sha512-{}", STANDARD.encode(Sha512::digest(bytes))));
    let pins = [0, 1].map(|i| Pin {
        name: names[i],
        version: "1.0.0",
        integrity: &integrity[i],
    });
    for (pin, body) in pins.iter().zip(bodies) {
        Mock::given(path(format!("/{}", pin.tarball())))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .expect(1)
            .mount(&source)
            .await;
    }
    let suite = Suite {
        origin: &source.uri(),
        pins: &pins,
    };
    let matches = suite
        .configure(clap::Command::new(suite.name()))
        .get_matches_from(["npm"]);
    let http = peryx_bench_core::servers::http_client().unwrap();
    suite
        .run(BenchmarkRun {
            context: &context,
            rounds: 1,
            only: "peryx,direct",
            skip: &["machine".into()],
            http: &http,
            matches: &matches,
        })
        .await
        .unwrap();
    let report = peryx_bench_core::report::load(context.report_path()).unwrap();
    assert_eq!(report.tables.len(), 5);
    for (part, count) in [
        ("install", 2),
        ("parallel", 2),
        ("endpoints", 2),
        ("throughput", 3),
        ("load", 6),
    ] {
        let table = &report.tables[part];
        assert_eq!(table.baseline, "peryx");
        assert_eq!(table.parties[1].name, "direct");
        assert_eq!(table.parties[0].version, env!("CARGO_PKG_VERSION"));
        assert_eq!(table.rows.len(), if part == "load" { count + 2 } else { count });
        if part == "load" {
            for i in 0..3 {
                for (response, scheduled) in table.rows[i].cells.iter().zip(&table.rows[i + 3].cells) {
                    assert!(response.value.unwrap() <= scheduled.value.unwrap());
                }
            }
        }
        for row in &table.rows[..count] {
            for cell in &row.cells {
                assert_eq!(cell.samples.len(), 1);
                assert!(cell.value.unwrap() > 0.0);
            }
        }
    }
    let rss = report.tables["load"]
        .rows
        .iter()
        .find(|row| row.name == "server peak memory")
        .unwrap();
    assert!(rss.cells[0].value.unwrap() > 0.0);
    assert!(rss.cells[1].value.is_none());
}

#[test]
fn verdaccio_uses_a_private_store_and_the_fixture_uplink() {
    let root = tempfile::tempdir().unwrap();
    let context = BenchmarkContext::new("peryx".into(), root.path().join("report.toml"));
    let [_, server, _] = servers::all("http://127.0.0.1:8080");
    let url = (server.base_url)(1234);
    assert_eq!((server.probe)(&url), "http://127.0.0.1:1234/-/ping");
    server.setup.unwrap()(1234, root.path()).unwrap();
    let config = root.path().join("config.yaml");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("storage: ./storage"));
    assert!(text.contains("url: http://127.0.0.1:8080"));
    let command = server.command.unwrap()(&context, 1234, root.path());
    assert_eq!(command.get_args().last(), Some(config.as_os_str()));
}

#[tokio::test]
async fn corrupt_upstream_never_becomes_a_benchmark_sample() {
    let source = MockServer::start().await;
    let pin = &CORPUS[0];
    Mock::given(path(format!("/{}", pin.tarball())))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("wrong"))
        .mount(&source)
        .await;
    let http = peryx_bench_core::servers::http_client().unwrap();
    let error = Fixture::start(&http, &source.uri(), &CORPUS[..1]).await.err().unwrap();
    assert!(error.to_string().contains("integrity mismatch"));
}

#[tokio::test]
async fn missing_tarball_fails_the_install_instead_of_reporting_its_time() {
    let upstream = MockServer::start().await;
    let pin = &CORPUS[0];
    Mock::given(path(format!("/{}", pin.tarball())))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&upstream)
        .await;
    let root = tempfile::tempdir().unwrap();
    let error = install(root.path(), &upstream.uri(), &CORPUS[..1], 1)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("npm ci failed"));
    assert!(error.to_string().contains("404"));
}

#[test]
fn hosted_targets_require_a_known_registry_and_a_public_url() {
    for name in ["peryx", "verdaccio", "artifactory", "nexus", "gitlab", "gitea"] {
        let server = servers::hosted(&format!("{name}=https://example.org/npm/")).unwrap();
        assert_eq!(server.name, name);
        assert_eq!((server.base_url)(0), "https://example.org/npm");
        assert!(server.command.is_none());
    }
    for target in [
        "peryx",
        "other=https://example.org",
        "gitlab=file:///tmp",
        "nexus=https://user:pass@example.org",
        "peryx=https://example.org/?key",
        "peryx=https://example.org/#tag",
    ] {
        assert!(servers::hosted(target).is_err(), "{target}");
    }
}

#[tokio::test]
async fn hosted_gitlab_reads_scoped_attachments_and_checks_shasums() {
    let source = MockServer::start().await;
    let registry = "/api/v4/projects/1/packages/npm";
    let name = "@org/lib";
    let bytes = tarball(name);
    let integrity = format!("sha512-{}", STANDARD.encode(Sha512::digest(&bytes)));
    let shasum = hex::encode(sha1::Sha1::digest(&bytes));
    Mock::given(path(format!("{registry}/@org/lib/-/@org/lib-1.0.0.tgz")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
        .mount(&source)
        .await;
    Mock::given(path(format!("{registry}/@org%2flib")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "versions":{"1.0.0":{"dist":{"shasum":shasum}}}
        })))
        .mount(&source)
        .await;
    let suite = Suite {
        origin: "https://unused.invalid",
        pins: &[Pin {
            name,
            version: "1.0.0",
            integrity: &integrity,
        }],
    };
    let root = tempfile::tempdir().unwrap();
    let context = BenchmarkContext::with_scratch(
        peryx_test_support::peryx_binary(),
        root.path().join("report.toml"),
        root.path().into(),
    );
    let target = format!("gitlab={}{registry}/", source.uri());
    let matches = suite
        .configure(clap::Command::new(suite.name()))
        .get_matches_from(["npm", "--hosted", &target]);
    let http = peryx_bench_core::servers::http_client().unwrap();
    suite
        .run(BenchmarkRun {
            context: &context,
            rounds: 1,
            only: "",
            skip: &["load".into()],
            http: &http,
            matches: &matches,
        })
        .await
        .unwrap();
    let report = peryx_bench_core::report::load(context.report_path()).unwrap();
    assert_eq!(report.tables.len(), 4);
    for (part, count) in [("install", 1), ("parallel", 1), ("throughput", 2), ("endpoints", 2)] {
        let table = &report.tables[&format!("hosted_{part}")];
        assert_eq!(table.baseline, "gitlab");
        assert_eq!(table.rows.len(), count);
        for row in &table.rows {
            assert!(!row.name.contains("cold"));
            assert!(row.cells[0].value.unwrap() > 0.0);
        }
    }
}

#[tokio::test]
async fn hosted_preflight_rejects_redirects_to_another_registry() {
    let source = MockServer::start().await;
    Mock::given(path(format!("/{}", CORPUS[0].tarball())))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "https://example.invalid/"))
        .expect(1)
        .mount(&source)
        .await;
    let target = format!("peryx={}", source.uri());
    let matches = BENCHMARK_SUITE
        .configure(clap::Command::new("npm"))
        .get_matches_from(["npm", "--hosted", &target]);
    let root = tempfile::tempdir().unwrap();
    let context = BenchmarkContext::with_scratch(
        peryx_test_support::peryx_binary(),
        root.path().join("report.toml"),
        root.path().into(),
    );
    let http = peryx_bench_core::servers::http_client().unwrap();
    let error = BENCHMARK_SUITE
        .run(BenchmarkRun {
            context: &context,
            rounds: 1,
            only: "",
            skip: &[],
            http: &http,
            matches: &matches,
        })
        .await
        .unwrap_err();
    assert!(!context.report_path().exists());
    assert!(error.to_string().contains("unexpected redirect"));
}

#[tokio::test]
async fn hosted_runs_reject_duplicate_names_and_wrong_installed_packages() {
    let source = MockServer::start().await;
    let bytes = tarball("other");
    let integrity = format!("sha512-{}", STANDARD.encode(Sha512::digest(&bytes)));
    Mock::given(path("/pkg/-/pkg-1.0.0.tgz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
        .expect(2)
        .mount(&source)
        .await;
    let suite = Suite {
        origin: "https://unused.invalid",
        pins: &[Pin {
            name: "pkg",
            version: "1.0.0",
            integrity: &integrity,
        }],
    };
    let target = format!("peryx={}", source.uri());
    let root = tempfile::tempdir().unwrap();
    let context = BenchmarkContext::with_scratch(
        peryx_test_support::peryx_binary(),
        root.path().join("report.toml"),
        root.path().into(),
    );
    let http = peryx_bench_core::servers::http_client().unwrap();
    for (args, message) in [
        (
            vec!["npm", "--hosted", &target, "--hosted", &target],
            "duplicate registry peryx",
        ),
        (
            vec!["npm", "--hosted", &target],
            "warming peryx: wrong installed package",
        ),
    ] {
        let matches = suite.configure(clap::Command::new("npm")).get_matches_from(args);
        let error = suite
            .run(BenchmarkRun {
                context: &context,
                rounds: 1,
                only: "",
                skip: &[],
                http: &http,
                matches: &matches,
            })
            .await
            .unwrap_err();
        assert_eq!(format!("{error:#}"), message);
        assert!(!context.report_path().exists());
    }
}

#[tokio::test]
async fn latency_rejects_a_successful_response_with_the_wrong_metadata() {
    let source = MockServer::start().await;
    let pin = &CORPUS[0];
    Mock::given(path(format!("/{}", pin.name)))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "versions":{pin.version:{"dist":{"integrity":"wrong"}}}
        })))
        .expect(1)
        .mount(&source)
        .await;
    let http = peryx_bench_core::servers::http_client().unwrap();
    let error = workloads::load(&http, &source.uri(), pin).await.err().unwrap();
    assert!(error.to_string().contains("wrong metadata"));
}
