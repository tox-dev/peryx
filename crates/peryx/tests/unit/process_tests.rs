use std::collections::{BTreeMap, BTreeSet};

use rstest::rstest;
use rustls::crypto::aws_lc_rs::default_provider;

use super::*;
use crate::config::{
    AcmeConfig, AvailabilityConfig, AvailabilityListenerConfig, AvailabilityListenerTls, DcMember, DcMembership,
    DcRole, IndexKind, PrefetchConfig, ReplicationConfig, SecretSource, TlsConfig, UpstreamConfig,
    UpstreamRoutingConfig, UpstreamTlsConfig, WebhookConfig, WebhookSecret,
};
use crate::tests::support::{
    plugins, plugins_with_blob_references, plugins_with_broken_blob_references, plugins_without_retention,
};

fn cancelled() -> tokio_util::sync::CancellationToken {
    let cancellation = tokio_util::sync::CancellationToken::new();
    cancellation.cancel();
    cancellation
}

fn local_config(directory: &tempfile::TempDir, plugins: &peryx_plugin_registry::PluginRegistry) -> Config {
    Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: directory.path().to_path_buf(),
        ..Config::with_plugins(plugins)
    }
}

#[rstest::rstest]
#[case(plugins_with_blob_references, false)]
#[case(plugins_with_broken_blob_references, true)]
fn test_checkpoint_blob_scanners_return_digests_or_error(
    #[case] registry: fn() -> peryx_plugin_registry::PluginRegistry,
    #[case] expected_error: bool,
) {
    let directory = tempfile::tempdir().unwrap();
    let plugins = registry();
    let config = local_config(&directory, &plugins);
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();
    let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();

    assert_eq!(
        state
            .checkpoint_blob_digests(&peryx_storage::meta::CheckpointState::default())
            .is_err(),
        expected_error
    );
}

fn certificate_files(directory: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let cert = directory.path().join("certificate.pem");
    let key_path = directory.path().join("key.pem");
    std::fs::write(&cert, certificate.pem()).unwrap();
    std::fs::write(&key_path, key.serialize_pem()).unwrap();
    (cert, key_path)
}

async fn tls_config(directory: &tempfile::TempDir) -> axum_server::tls_rustls::RustlsConfig {
    let (cert, key) = certificate_files(directory);
    load_tls_config(&cert, &key).await.unwrap()
}

fn make_service() -> MakeService {
    axum::Router::new()
        .route("/ready", axum::routing::get(|| async { "ready" }))
        .into_make_service_with_connect_info::<std::net::SocketAddr>()
}

#[test]
fn test_logging_layers_cover_formats_and_platform_sinks() {
    drop(fmt_layer(LogFormat::Pretty, std::io::sink));
    drop(fmt_layer(LogFormat::Json, std::io::sink));
    #[cfg(not(target_os = "linux"))]
    assert_eq!(
        journald_layer(LogFormat::Pretty)
            .err()
            .expect("journald is unavailable off Linux")
            .to_string(),
        "the journald log sink is only available on Linux"
    );
    #[cfg(target_os = "linux")]
    let _ = journald_layer(LogFormat::Pretty);
    let _ = syslog_layer(LogFormat::Pretty);
    let _ = syslog_layer(LogFormat::Json);
    let directory = tempfile::tempdir().unwrap();
    // Every sink arm has to run in this one binary: llvm-cov scores a function by its best
    // instantiation, so arms split across two compilations still read as uncovered.
    for sink in [LogSink::Stdout, LogSink::File, LogSink::Journald, LogSink::Syslog] {
        let _ = logging_layer(&LogConfig {
            sink,
            file: Some(directory.path().join("peryx.log")),
            ..LogConfig::default()
        });
    }
}

/// The scheduler needs BOTH conditions: a read-only or replica node has nowhere to write what it
/// would schedule, and a `None` jobs mode means the operator asked for no local maintenance at all.
/// Either one alone still has to suppress it.
#[tokio::test]
async fn test_start_process_tasks_gates_the_scheduler_on_write_access_and_local_mode() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    for (read_only, mode, expect_scheduler) in [
        (false, config::JobsMode::Local, true),
        (true, config::JobsMode::Local, false),
        (false, config::JobsMode::None, false),
    ] {
        let mut config = local_config(&directory, &plugins);
        config.read_only = read_only;
        config.jobs.mode = mode;
        let active = crate::server::activate_plugins(&config, &plugins).unwrap();
        let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();
        let mut tasks = ProcessTasks::new(tokio_util::sync::CancellationToken::new());

        start_process_tasks(&config, &state, false, &mut tasks);

        assert_eq!(
            tasks.scheduler.is_some(),
            expect_scheduler,
            "read_only={read_only} mode={mode:?}"
        );
        tasks.shutdown().await.unwrap();
    }
}

/// A read-only node records no decisions, so it has no writer to drain. A writable one must drain
/// the queue at shutdown, or the decisions still queued are lost with the process.
#[tokio::test]
async fn test_start_process_tasks_registers_the_policy_decision_writer_only_on_a_writable_node() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    for read_only in [false, true] {
        let mut config = local_config(&directory, &plugins);
        config.read_only = read_only;
        let active = crate::server::activate_plugins(&config, &plugins).unwrap();
        let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();
        let mut tasks = ProcessTasks::new(tokio_util::sync::CancellationToken::new());

        start_process_tasks(&config, &state, false, &mut tasks);

        assert_eq!(tasks.policy_decisions.is_some(), !read_only, "read_only={read_only}");
        tasks.shutdown().await.unwrap();
    }
}

/// Cache warming needs BOTH conditions too: a read-only node cannot record a refreshed cache page,
/// and a replica already receives cache state through replication rather than fetching it itself.
#[tokio::test]
async fn test_start_process_tasks_warms_the_cache_only_when_writable_and_primary() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    for (read_only, is_replica, expect_warming) in [(false, false, true), (true, false, false), (false, true, false)] {
        let mut config = local_config(&directory, &plugins);
        config.read_only = read_only;
        config.indexes[0].kind = IndexKind::Cached {
            routing: UpstreamRoutingConfig {
                upstreams: vec![UpstreamConfig {
                    name: "primary".to_owned(),
                    url: "http://127.0.0.1:1".to_owned(),
                    artifact_url: None,
                    trusted_hosts: Vec::new(),
                    username: None,
                    password: None,
                    token: None,
                    credential_exec: None,
                    credential_refresh: None,
                    tls: UpstreamTlsConfig::default(),
                }],
                fallback: true,
                protected: Vec::new(),
                pins: BTreeMap::new(),
            },
            upstream_concurrency: 1,
            offline: false,
            prefetch: Box::new(PrefetchConfig::default()),
        };
        let active = crate::server::activate_plugins(&config, &plugins).unwrap();
        let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();
        let mut tasks = ProcessTasks::new(tokio_util::sync::CancellationToken::new());

        start_process_tasks(&config, &state, is_replica, &mut tasks);

        assert_eq!(
            tasks.cache_warming.len(),
            usize::from(expect_warming),
            "read_only={read_only} is_replica={is_replica}"
        );
        tasks.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn test_start_process_tasks_retains_journal_only_when_writable_and_not_a_replica() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    for (read_only, is_replica, expected) in [(false, false, true), (true, false, false), (false, true, false)] {
        let mut config = local_config(&directory, &plugins);
        config.read_only = read_only;
        let active = crate::server::activate_plugins(&config, &plugins).unwrap();
        let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();
        let mut tasks = ProcessTasks::new(tokio_util::sync::CancellationToken::new());

        start_process_tasks(&config, &state, is_replica, &mut tasks);

        assert_eq!(
            tasks.journal_retention.is_some(),
            expected,
            "read_only={read_only} is_replica={is_replica}"
        );
        tasks.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn test_start_process_tasks_publishes_a_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let config = local_config(&directory, &plugins);
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();
    let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();
    let mut tasks = ProcessTasks::new(tokio_util::sync::CancellationToken::new());

    start_process_tasks(&config, &state, false, &mut tasks);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while state.serving.meta.checkpoint_manifest().unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    assert!(state.serving.meta.checkpoint_manifest().unwrap().is_some());
    tasks.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_start_process_tasks_leaves_the_checkpoint_unpublished_when_scanning_fails() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins_with_broken_blob_references();
    let config = local_config(&directory, &plugins);
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();
    let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();
    let mut tasks = ProcessTasks::new(tokio_util::sync::CancellationToken::new());

    start_process_tasks(&config, &state, false, &mut tasks);
    assert!(tasks.journal_retention.is_some());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    assert!(state.serving.meta.checkpoint_manifest().unwrap().is_none());
    tasks.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_start_process_tasks_does_not_retain_a_replica_configuration_as_a_writer() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let mut config = local_config(&directory, &plugins);
    config.availability = AvailabilityConfig::Dc(ReplicationConfig::Replica {
        upstream: "https://writer.example/".to_owned(),
        token: SecretSource::Literal("secret".to_owned()),
        poll_interval: std::time::Duration::from_secs(1),
        page_size: std::num::NonZeroUsize::MIN,
    });
    config.writer_identity = Some("writer".to_owned());
    peryx_storage::meta::MetaStore::open(config.data_dir.join("peryx.redb"))
        .unwrap()
        .claim_writer_identity("writer")
        .unwrap();
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();
    let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();
    let mut tasks = ProcessTasks::new(tokio_util::sync::CancellationToken::new());

    start_process_tasks(&config, &state, false, &mut tasks);

    assert!(tasks.journal_retention.is_none());
    tasks.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_journal_retention_publishes_then_prunes_every_record() {
    let directory = tempfile::tempdir().unwrap();
    let meta = peryx_storage::meta::MetaStore::open(directory.path().join("meta.redb")).unwrap();
    let blobs = peryx_storage::blob::BlobStorage::filesystem(directory.path().join("blobs"));
    meta.commit_driver_txn(|_| {
        Ok::<_, peryx_storage::meta::MetaError>((
            (),
            (0..=JOURNAL_PRUNE_BATCH)
                .map(|serial| serial.to_string().into_bytes())
                .collect(),
        ))
    })
    .unwrap();
    let identity = peryx_storage::meta::CheckpointIdentity {
        source: "primary-a".to_owned(),
        protocol_version: peryx_ha_distributed::PROTOCOL_VERSION,
        schema_version: u32::from(peryx_ha_distributed::SCHEMA_VERSION.0),
    };

    let scan: CheckpointBlobScan = Arc::new(|state| Ok(state.blobs().iter().map(|blob| blob.sha256.clone()).collect()));
    let pruned = retain_journal(
        &meta,
        &blobs,
        &identity,
        &scan,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let expected_serial = u64::try_from(JOURNAL_PRUNE_BATCH).unwrap() + 1;

    assert_eq!(pruned, JOURNAL_PRUNE_BATCH + 1);
    assert!(meta.journal_after(0, 10).unwrap().is_empty());
    assert_eq!(meta.journal_floor().unwrap(), Some(expected_serial + 1));
    let checkpoint = meta.checkpoint_manifest().unwrap().unwrap();
    assert_eq!(checkpoint.serial, expected_serial);
    assert_eq!(
        retain_journal(
            &meta,
            &blobs,
            &identity,
            &scan,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap(),
        0
    );
    assert_eq!(meta.checkpoint_manifest().unwrap(), Some(checkpoint));
}

#[tokio::test]
async fn test_journal_retention_resolves_a_legacy_blob_size() {
    let directory = tempfile::tempdir().unwrap();
    let meta = peryx_storage::meta::MetaStore::open(directory.path().join("meta.redb")).unwrap();
    let blobs = peryx_storage::blob::BlobStorage::filesystem(directory.path().join("blobs"));
    let digest = blobs.put_bytes(b"legacy").await.unwrap();
    meta.commit_driver_txn(|txn| {
        txn.put("oci\u{0}bm\u{0}store\u{0}app\u{0}legacy", b"")?;
        Ok::<_, peryx_storage::meta::MetaError>(((), vec![b"{}".to_vec()]))
    })
    .unwrap();
    let expected = digest.as_str().to_owned();
    let scan: CheckpointBlobScan = Arc::new(move |_| Ok(BTreeSet::from([expected.clone()])));

    retain_journal(
        &meta,
        &blobs,
        &peryx_storage::meta::CheckpointIdentity {
            source: "local".to_owned(),
            protocol_version: peryx_ha_distributed::PROTOCOL_VERSION,
            schema_version: u32::from(peryx_ha_distributed::SCHEMA_VERSION.0),
        },
        &scan,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(
        meta.checkpoint().unwrap().unwrap().state.blobs(),
        &BTreeSet::from([peryx_storage::meta::DriverBlobReference {
            sha256: digest.as_str().to_owned(),
            size: 6,
        }])
    );
}

fn legacy_retention_fixture(
    directory: &tempfile::TempDir,
) -> (
    peryx_storage::meta::MetaStore,
    peryx_storage::blob::BlobStorage,
    peryx_storage::meta::CheckpointIdentity,
) {
    let meta = peryx_storage::meta::MetaStore::open(directory.path().join("meta.redb")).unwrap();
    meta.commit_driver_txn(|txn| {
        txn.put("legacy", b"row")?;
        Ok::<_, peryx_storage::meta::MetaError>(((), vec![b"{}".to_vec()]))
    })
    .unwrap();
    (
        meta,
        peryx_storage::blob::BlobStorage::filesystem(directory.path().join("blobs")),
        peryx_storage::meta::CheckpointIdentity {
            source: "local".to_owned(),
            protocol_version: peryx_ha_distributed::PROTOCOL_VERSION,
            schema_version: u32::from(peryx_ha_distributed::SCHEMA_VERSION.0),
        },
    )
}

#[tokio::test]
async fn test_journal_retention_propagates_publication_failure() {
    let directory = tempfile::tempdir().unwrap();
    let meta = peryx_storage::meta::MetaStore::open(directory.path().join("meta.redb")).unwrap();
    let blobs = peryx_storage::blob::BlobStorage::filesystem(directory.path().join("blobs"));
    let identity = peryx_storage::meta::CheckpointIdentity {
        source: "local".to_owned(),
        protocol_version: peryx_ha_distributed::PROTOCOL_VERSION,
        schema_version: u32::from(peryx_ha_distributed::SCHEMA_VERSION.0),
    };
    let scan: CheckpointBlobScan = Arc::new(|_| Err("scan failed".to_owned()));

    assert!(
        retain_journal(
            &meta,
            &blobs,
            &identity,
            &scan,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .is_err()
    );
    run_journal_retention(meta, blobs, identity, scan, cancelled()).await;
}

#[tokio::test]
async fn test_journal_retention_stops_legacy_size_recovery_when_cancelled() {
    let directory = tempfile::tempdir().unwrap();
    let (meta, blobs, identity) = legacy_retention_fixture(&directory);
    let digest = "a".repeat(64);
    let scan: CheckpointBlobScan = Arc::new(move |_| Ok(BTreeSet::from([digest.clone()])));

    assert_eq!(
        retain_journal(&meta, &blobs, &identity, &scan, &cancelled(),)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn test_journal_retention_rejects_an_invalid_legacy_digest() {
    let directory = tempfile::tempdir().unwrap();
    let (meta, blobs, identity) = legacy_retention_fixture(&directory);
    let scan: CheckpointBlobScan = Arc::new(|_| Ok(BTreeSet::from(["invalid".to_owned()])));

    let error = retain_journal(
        &meta,
        &blobs,
        &identity,
        &scan,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert_eq!(error.to_string(), "checkpoint scanner returned invalid sha256 invalid");
}

#[tokio::test]
async fn test_journal_retention_rejects_a_missing_legacy_blob() {
    let directory = tempfile::tempdir().unwrap();
    let (meta, blobs, identity) = legacy_retention_fixture(&directory);
    let digest = "a".repeat(64);
    let expected = digest.clone();
    let scan: CheckpointBlobScan = Arc::new(move |_| Ok(BTreeSet::from([digest.clone()])));

    let error = retain_journal(
        &meta,
        &blobs,
        &identity,
        &scan,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert_eq!(error.to_string(), format!("checkpoint blob {expected} is missing"));
}

/// The file sink's directory is whatever the configured path's parent is, as long as that parent
/// is not empty (a bare filename with no directory component falls back to the current directory
/// instead of an unusable empty one).
#[test]
fn test_logging_layer_writes_the_file_sink_under_its_configured_directory() {
    let directory = tempfile::tempdir().unwrap();
    let logs = directory.path().join("logs");
    std::fs::create_dir(&logs).unwrap();
    let (layer, guard) = logging_layer(&LogConfig {
        sink: LogSink::File,
        file: Some(logs.join("peryx.log")),
        ..LogConfig::default()
    })
    .unwrap();
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!("test event");
    });
    drop(guard);

    assert!(
        std::fs::read_dir(&logs).unwrap().next().is_some(),
        "expected a rolling log file under the configured directory"
    );
}

#[tokio::test]
async fn test_process_tasks_propagate_cache_warming_failure() {
    let mut tasks = ProcessTasks::new(tokio_util::sync::CancellationToken::new());
    let (started, ready) = tokio::sync::oneshot::channel();
    tasks.spawn_cache_warming(async move {
        started.send(()).unwrap();
        anyhow::bail!("warm failed")
    });
    ready.await.unwrap();

    assert!(tasks.shutdown().await.unwrap_err().to_string().contains("warm failed"));
}

#[tokio::test]
async fn test_finish_process_combines_owner_failures() {
    let error = finish_process(
        Err(anyhow::anyhow!("server failed")),
        ProcessTasks::new(tokio_util::sync::CancellationToken::new()),
        Box::new(|| Box::pin(async { Err(anyhow::anyhow!("availability failed")) })),
    )
    .await
    .unwrap_err()
    .to_string();

    assert!(error.contains("public server: server failed"), "{error}");
    assert!(error.contains("availability shutdown: availability failed"), "{error}");
}

#[tokio::test]
async fn test_plain_availability_listener_reports_address_and_stops() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let listener = prepared_plain_availability_listener(listener).unwrap();

    assert_eq!(listener.address(), address);
    listener.serve(axum::Router::new(), cancelled()).unwrap().await.unwrap();
}

#[tokio::test]
async fn test_tls_availability_listener_reports_address_and_stops() {
    let directory = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let listener = prepared_availability_listener(
        listener,
        AvailabilityListenerTransport::Tls(tls_config(&directory).await),
    )
    .unwrap();

    assert_eq!(listener.address(), address);
    listener.serve(axum::Router::new(), cancelled()).unwrap().await.unwrap();
}

#[tokio::test]
async fn test_prepared_http_serves_before_shutdown() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let server = tokio::spawn(
        PreparedPublicServer(prepared_http(listener, make_service(), 1, shutdown.clone()).unwrap()).serve(),
    );
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.ends_with("ready"), "{response}");
    shutdown.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn test_prepared_tls_stops_on_cancellation() {
    let directory = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();

    PreparedPublicServer(prepared_tls(listener, tls_config(&directory).await, make_service(), 0, cancelled()).unwrap())
        .serve()
        .await
        .unwrap();
}

#[tokio::test]
async fn test_manual_tls_entrypoints_stop_on_cancellation() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let mut config = local_config(&directory, &plugins);
    assert!(prepare_availability_listener(&config).await.unwrap().is_none());
    let (cert, key) = certificate_files(&directory);
    config.tls = Some(TlsConfig::Manual {
        cert: cert.clone(),
        key: key.clone(),
    });
    config.availability_listener = Some(AvailabilityListenerConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        tls: Some(AvailabilityListenerTls { cert, key }),
        allow_remote_plaintext: false,
    });

    prepare_public_server(
        &config,
        config.listen_address().unwrap(),
        axum::Router::new(),
        None,
        cancelled(),
    )
    .await
    .unwrap()
    .serve()
    .await
    .unwrap();
    prepare_availability_listener(&config)
        .await
        .unwrap()
        .unwrap()
        .serve(axum::Router::new(), cancelled())
        .unwrap()
        .await
        .unwrap();
}

#[test]
fn test_server_reports_public_tls_file_failure() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let mut config = local_config(&directory, &plugins);
    let cert = directory.path().join("missing-cert.pem");
    let key = directory.path().join("missing-key.pem");
    config.tls = Some(TlsConfig::Manual {
        cert: cert.clone(),
        key: key.clone(),
    });
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();

    let error = run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("load TLS cert {} and key {}", cert.display(), key.display())
    );
}

#[tokio::test]
async fn test_acme_entrypoint_stops_on_cancellation() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let mut config = local_config(&directory, &plugins);
    config.tls = Some(TlsConfig::Acme(AcmeConfig {
        domains: vec!["localhost".to_owned()],
        contact: "operator@example.test".to_owned(),
        cache_dir: directory.path().join("acme"),
        staging: true,
    }));

    prepare_public_server(
        &config,
        config.listen_address().unwrap(),
        axum::Router::new(),
        None,
        cancelled(),
    )
    .await
    .unwrap()
    .serve()
    .await
    .unwrap();
}

#[rstest]
#[case::staging(true, "https://acme-staging-v02.api.letsencrypt.org/directory")]
#[case::production(false, "https://acme-v02.api.letsencrypt.org/directory")]
fn test_acme_directory_follows_the_staging_setting(#[case] staging: bool, #[case] expected: &str) {
    assert_eq!(acme_directory(staging), expected);
}

#[test]
fn test_log_nodelay_accepts_success_and_failure() {
    log_nodelay(Ok(()));
    log_nodelay(Err(std::io::Error::other("nodelay failed")));
}

#[test]
fn test_rustls_provider_install_is_idempotent() {
    install_rustls_provider();
    install_rustls_provider();

    assert!(rustls::crypto::CryptoProvider::get_default().is_some());
}

struct FailingWriter;

impl std::io::Write for FailingWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("write failed"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn test_banner_rendering_covers_terminal_modes_and_write_failure() {
    let address = "127.0.0.1:8080".parse().unwrap();
    let mut hidden = Vec::new();
    write_banner(
        &mut hidden,
        false,
        BannerStyle {
            unicode: false,
            colour: "",
        },
        &address,
        0,
        "http",
        None,
    )
    .unwrap();
    assert!(hidden.is_empty());

    for (unicode, colour, indexes, expected) in [
        (
            true,
            "\x1b[38;5;208m",
            1,
            "1 index, listening on https://127.0.0.1:8080",
        ),
        (false, "", 2, "2 indexes, listening on https://127.0.0.1:8080"),
    ] {
        let mut output = Vec::new();
        write_banner(
            &mut output,
            true,
            BannerStyle { unicode, colour },
            &address,
            indexes,
            "https",
            None,
        )
        .unwrap();
        assert!(String::from_utf8(output).unwrap().contains(expected));
    }

    write_banner_logged(
        &mut FailingWriter,
        true,
        BannerStyle {
            unicode: false,
            colour: "",
        },
        &address,
        1,
        "http",
        None,
    );
    std::io::Write::flush(&mut FailingWriter).unwrap();
    print_banner(&address, 1, "http", None);
}

#[test]
fn test_banner_names_the_initial_administrator_password_file() {
    let mut output = Vec::new();

    write_banner(
        &mut output,
        true,
        BannerStyle {
            unicode: false,
            colour: "",
        },
        &"127.0.0.1:8080".parse().unwrap(),
        1,
        "http",
        Some(Path::new("/srv/peryx/initial-admin-password")),
    )
    .unwrap();

    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("-> created administrator admin, password in /srv/peryx/initial-admin-password\n")
    );
}

#[test]
fn test_local_server_creates_the_initial_administrator_only_on_first_start() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let config = local_config(&directory, &plugins);
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();
    let path = directory.path().join("initial-admin-password");

    run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap();
    let password = std::fs::read_to_string(&path).unwrap();
    run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap();

    assert_eq!(std::fs::read_to_string(&path).unwrap(), password);
    let store = peryx_storage::meta::MetaStore::open_existing(directory.path().join("peryx.redb")).unwrap();
    let authenticated = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(peryx_driver::users::UserService::new(store).authenticate("admin", &password))
        .unwrap();
    assert!(authenticated.is_some());
}

#[test]
fn test_banner_style_covers_terminal_capabilities() {
    assert!(banner_environment().locale.is_ascii());
    for (environment, expected) in [
        (
            BannerEnvironment {
                locale: "en_us.utf-8".to_owned(),
                no_color: true,
                color_term: "truecolor".to_owned(),
                term: "xterm-256color".to_owned(),
            },
            (true, ""),
        ),
        (
            BannerEnvironment {
                locale: "C".to_owned(),
                no_color: false,
                color_term: "24bit".to_owned(),
                term: String::new(),
            },
            (false, "\x1b[38;2;247;120;0m"),
        ),
        (
            BannerEnvironment {
                locale: "c.utf8".to_owned(),
                no_color: false,
                color_term: String::new(),
                term: "xterm-256color".to_owned(),
            },
            (true, "\x1b[38;5;208m"),
        ),
        (
            BannerEnvironment {
                locale: "C".to_owned(),
                no_color: false,
                color_term: String::new(),
                term: String::new(),
            },
            (false, ""),
        ),
    ] {
        let style = banner_style(&environment);
        assert_eq!((style.unicode, style.colour), expected);
    }
}

#[tokio::test]
async fn test_acme_helpers_cover_shutdown_events_and_join_failures() {
    let cancellation = cancelled();
    drive_acme(
        futures_util::stream::iter(Vec::<Result<&str, &str>>::new()),
        cancellation,
    )
    .await
    .unwrap();
    assert_eq!(
        drive_acme(
            futures_util::stream::iter(vec![Ok::<_, &str>("renewed"), Err("failed")]),
            tokio_util::sync::CancellationToken::new()
        )
        .await
        .unwrap_err()
        .to_string(),
        "ACME state failed: failed"
    );
    assert_eq!(
        drive_acme(
            futures_util::stream::iter(Vec::<Result<&str, &str>>::new()),
            tokio_util::sync::CancellationToken::new()
        )
        .await
        .unwrap_err()
        .to_string(),
        "ACME state reached unexpected EOF"
    );

    assert!(join_acme_task(tokio::spawn(async { Ok(()) }).await).is_ok());
    assert_eq!(
        join_acme_task(tokio::spawn(async { Err(anyhow::anyhow!("task failed")) }).await)
            .unwrap_err()
            .to_string(),
        "task failed"
    );
    assert!(
        join_acme_task(tokio::spawn(async { panic!("task panicked") }).await)
            .unwrap_err()
            .to_string()
            .contains("join ACME task")
    );
}

#[tokio::test]
async fn test_acme_supervision_reports_early_worker_failure() {
    let server_stop = tokio_util::sync::CancellationToken::new();
    let server = server_stop.clone();
    let acme_task = tokio::spawn(async { anyhow::bail!("ACME worker failed") });
    let error = supervise_acme(
        Box::pin(async move {
            server.cancelled_owned().await;
            Ok(())
        }),
        acme_task,
        tokio_util::sync::CancellationToken::new(),
        tokio_util::sync::CancellationToken::new(),
        Box::new(move || server_stop.cancel()),
    )
    .await
    .unwrap_err();

    assert_eq!(error.to_string(), "ACME worker failed");
}

#[tokio::test]
async fn test_acme_supervision_stops_worker_after_server_completion() {
    let acme_shutdown = tokio_util::sync::CancellationToken::new();
    let worker_shutdown = acme_shutdown.clone();
    let acme_task = tokio::spawn(async move {
        worker_shutdown.cancelled_owned().await;
        Ok(())
    });

    supervise_acme(
        Box::pin(async { Ok(()) }),
        acme_task,
        tokio_util::sync::CancellationToken::new(),
        acme_shutdown,
        Box::new(std::thread::yield_now),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_acme_supervision_stops_server_after_shutdown() {
    let server_stop = tokio_util::sync::CancellationToken::new();
    let server = server_stop.clone();
    let acme_shutdown = tokio_util::sync::CancellationToken::new();
    let worker_shutdown = acme_shutdown.clone();

    supervise_acme(
        Box::pin(async move {
            server.cancelled_owned().await;
            Ok(())
        }),
        tokio::spawn(async move {
            worker_shutdown.cancelled_owned().await;
            Ok(())
        }),
        cancelled(),
        acme_shutdown,
        Box::new(move || server_stop.cancel()),
    )
    .await
    .unwrap();
}

fn acme_acceptor() -> (AcmeAcceptor, rustls::pki_types::CertificateDer<'static>) {
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let server_config = |protocol: &[u8]| {
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();
        config.alpn_protocols = vec![protocol.to_vec()];
        Arc::new(config)
    };
    let acceptor = AcmeAcceptor {
        challenge: server_config(b"acme-tls/1"),
        serving: server_config(b"http/1.1"),
    };
    (acceptor, certificate.der().clone())
}

#[rstest]
#[case::serving(b"http/1.1", Ok("http/1.1"))]
#[case::challenge(b"acme-tls/1", Err("TLS-ALPN-01 validation request"))]
// Production serves without ALPN; the test advertises one so a swapped config fails visibly.
#[case::unknown_protocol(b"h2", Err("peer doesn't support any known protocol"))]
#[tokio::test]
async fn test_acme_acceptor_routes_the_handshake_by_protocol(
    #[case] protocol: &[u8],
    #[case] expected: Result<&str, &str>,
) {
    use axum_server::accept::Accept as _;

    let (acceptor, certificate) = acme_acceptor();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![protocol.to_vec()];
    let (server_side, client_side) = tokio::io::duplex(16 * 1024);
    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let connect = tokio_rustls::TlsConnector::from(Arc::new(client)).connect(server_name, client_side);

    let (accepted, _) = tokio::join!(acceptor.accept(server_side, "service"), connect);

    let negotiated = accepted
        .map(|(stream, service)| (stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec), service))
        .map_err(|error| error.to_string());
    let expected = expected
        .map(|protocol| (Some(protocol.as_bytes().to_vec()), "service"))
        .map_err(str::to_owned);
    assert_eq!(negotiated, expected);
}

#[tokio::test]
async fn test_acme_acceptor_rejects_a_non_tls_client() {
    use axum_server::accept::Accept as _;
    use tokio::io::AsyncWriteExt as _;

    let (acceptor, _) = acme_acceptor();
    let (server_side, mut client_side) = tokio::io::duplex(1024);
    client_side.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();

    let error = acceptor.accept(server_side, ()).await.err().unwrap();

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

// paused-clock-safe: the client is an in-memory duplex stream, so no socket work is outstanding
#[rstest]
#[case::before_the_hello(false)]
#[case::after_the_hello(true)]
#[tokio::test(start_paused = true)]
async fn test_acme_acceptor_times_out_a_silent_client(#[case] sends_hello: bool) {
    use axum_server::accept::Accept as _;
    use tokio::io::AsyncWriteExt as _;

    let (acceptor, _) = acme_acceptor();
    let (server_side, mut client_side) = tokio::io::duplex(16 * 1024);
    if sends_hello {
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut client = rustls::ClientConnection::new(Arc::new(config), server_name).unwrap();
        let mut hello = Vec::new();
        client.write_tls(&mut hello).unwrap();
        client_side.write_all(&hello).await.unwrap();
    }
    let started = tokio::time::Instant::now();

    let error = tokio::time::timeout(Duration::from_secs(11), acceptor.accept(server_side, ()))
        .await
        .unwrap()
        .err()
        .unwrap();

    assert_eq!(
        (error.kind(), started.elapsed()),
        (std::io::ErrorKind::TimedOut, Duration::from_secs(10))
    );
}

#[tokio::test]
async fn test_prepared_acme_stops_on_cancellation() {
    let directory = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let acme = AcmeConfig {
        domains: vec!["localhost".to_owned()],
        contact: "operator@example.test".to_owned(),
        cache_dir: directory.path().join("acme"),
        staging: true,
    };

    PreparedPublicServer(prepared_acme(listener, acme, make_service(), 0, cancelled()).unwrap())
        .serve()
        .await
        .unwrap();
}

#[test]
fn test_config_snippet_command_uses_active_plugins() {
    use clap::Parser as _;

    let plugins = plugins();
    let cli = Cli::parse_from([
        "peryx",
        "config-snippet",
        "--base-url",
        "https://packages.example/cache",
        "--index",
        "main",
        "client.conf",
    ]);

    run_with_plugins(cli, &plugins).unwrap();
}

#[cfg(feature = "self-update")]
#[test]
fn test_update_message_reports_current_and_new_versions() {
    assert_eq!(update_message(None), "peryx is already up to date");
    assert_eq!(update_message(Some("1.2.3")), "updated to 1.2.3");
}

#[test]
fn test_local_server_stops_with_writable_cached_index() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let mut config = local_config(&directory, &plugins);
    config.indexes[0].kind = IndexKind::Cached {
        routing: UpstreamRoutingConfig {
            upstreams: vec![UpstreamConfig {
                name: "primary".to_owned(),
                url: "http://127.0.0.1:1".to_owned(),
                artifact_url: None,
                trusted_hosts: Vec::new(),
                username: None,
                password: None,
                token: None,
                credential_exec: None,
                credential_refresh: None,
                tls: UpstreamTlsConfig::default(),
            }],
            fallback: true,
            protected: Vec::new(),
            pins: BTreeMap::new(),
        },
        upstream_concurrency: 1,
        offline: false,
        prefetch: Box::new(PrefetchConfig::default()),
    };
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();

    run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap();
}

#[test]
fn test_local_server_completes_cache_warming_before_shutdown() {
    use std::io::{BufRead as _, Read as _, Write as _};

    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_address = upstream.local_addr().unwrap();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let stop = shutdown.clone();
    let responder = std::thread::spawn(move || {
        let result = (|| -> std::io::Result<String> {
            let (stream, _) = upstream.accept()?;
            let mut stream = std::io::BufReader::new(stream);
            let mut request_line = String::new();
            stream.read_line(&mut request_line)?;
            let mut header = String::new();
            while stream.read_line(&mut header)? != 0 && header != "\r\n" {
                header.clear();
            }
            stream
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            stream.get_mut().shutdown(std::net::Shutdown::Write)?;
            let mut discarded = Vec::new();
            stream.read_to_end(&mut discarded)?;
            Ok(request_line)
        })();
        stop.cancel();
        result
    });
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let mut config = local_config(&directory, &plugins);
    config.indexes[0].kind = IndexKind::Cached {
        routing: UpstreamRoutingConfig {
            upstreams: vec![UpstreamConfig {
                name: "primary".to_owned(),
                url: format!("http://{upstream_address}"),
                artifact_url: None,
                trusted_hosts: Vec::new(),
                username: None,
                password: None,
                token: None,
                credential_exec: None,
                credential_refresh: None,
                tls: UpstreamTlsConfig::default(),
            }],
            fallback: true,
            protected: Vec::new(),
            pins: BTreeMap::new(),
        },
        upstream_concurrency: 1,
        offline: false,
        prefetch: Box::new(PrefetchConfig::default()),
    };
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();

    run_server_until_with_active_plugins(&config, &active, shutdown).unwrap();
    assert_eq!(responder.join().unwrap().unwrap(), "HEAD / HTTP/1.1\r\n");
}

#[test]
fn test_read_only_local_server_stops_without_background_tasks() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let mut config = local_config(&directory, &plugins);
    config.read_only = true;
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();

    run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap();
}

#[test]
fn test_local_server_stops_its_configured_webhook_worker() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins();
    let mut config = local_config(&directory, &plugins);
    config.indexes[0].webhooks.push(WebhookConfig {
        name: "audit".to_owned(),
        url: "http://127.0.0.1:1/events".to_owned(),
        secret: WebhookSecret::Literal("test-webhook-signing-secret-32-bytes".to_owned()),
        events: vec!["upload".to_owned()],
    });
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();
    run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap();
}

#[cfg(unix)]
#[test]
fn test_inherited_listener_descriptor_validates_the_bound_address() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let inherited =
        inherited_listener_from_descriptor(listener.try_clone().unwrap().into(), address, "TEST_FD").unwrap();
    assert_eq!(inherited.local_addr().unwrap(), address);

    let error =
        inherited_listener_from_descriptor(listener.into(), "127.0.0.1:1".parse().unwrap(), "TEST_FD").unwrap_err();
    assert!(error.to_string().contains("expected 127.0.0.1:1"), "{error}");
    drop(duplicate_inherited_descriptor(2, "TEST_FD").unwrap());
    assert!(
        duplicate_inherited_descriptor(i32::MAX, "TEST_FD")
            .unwrap_err()
            .to_string()
            .contains("duplicate listener descriptor from TEST_FD")
    );
}

#[test]
fn test_distributed_server_installs_plugin_runtime_and_stops() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins_without_retention();
    let mut config = local_config(&directory, &plugins);
    config.writer_identity = Some("writer".to_owned());
    config.availability = AvailabilityConfig::Dc(ReplicationConfig::Primary {
        source: "writer".to_owned(),
        token: SecretSource::Literal("replication-token".to_owned()),
    });
    config.dc_membership = Some(DcMembership {
        group: "group-a".to_owned(),
        members: vec![DcMember {
            node: "writer".to_owned(),
            dc: "dc-a".to_owned(),
            address: "http://127.0.0.1:9000".to_owned(),
            role: DcRole::Writer,
        }],
    });
    config.availability_listener = Some(AvailabilityListenerConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        tls: None,
        allow_remote_plaintext: false,
    });
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();
    run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap();

    config.indexes[0].webhooks.push(WebhookConfig {
        name: "audit".to_owned(),
        url: "http://127.0.0.1:1/events".to_owned(),
        secret: WebhookSecret::Literal("test-webhook-signing-secret-32-bytes".to_owned()),
        events: vec!["upload".to_owned()],
    });
    run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap();

    config.read_only = true;
    run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap();
}

#[test]
fn test_distributed_server_releases_listener_after_public_bind_failure() {
    let public_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let public_address = public_listener.local_addr().unwrap();
    let availability_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let availability_address = availability_listener.local_addr().unwrap();
    drop(availability_listener);
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins_without_retention();
    let mut config = local_config(&directory, &plugins);
    config.host = public_address.ip().to_string();
    config.port = public_address.port();
    config.writer_identity = Some("writer".to_owned());
    config.availability = AvailabilityConfig::Dc(ReplicationConfig::Primary {
        source: "writer".to_owned(),
        token: SecretSource::Literal("replication-token".to_owned()),
    });
    config.availability_listener = Some(AvailabilityListenerConfig {
        bind: availability_address,
        tls: None,
        allow_remote_plaintext: false,
    });
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();

    let error = run_server_until_with_active_plugins(&config, &active, cancelled()).unwrap_err();

    assert!(
        error
            .to_string()
            .contains(&format!("bind HTTP listener on {public_address}"))
    );
    drop(std::net::TcpListener::bind(availability_address).unwrap());
}

struct FailingAvailabilityListener(std::net::SocketAddr);

impl peryx_ha_distributed::PreparedAvailabilityListener for FailingAvailabilityListener {
    fn address(&self) -> std::net::SocketAddr {
        self.0
    }

    fn serve(
        self: Box<Self>,
        _: axum::Router,
        _: tokio_util::sync::CancellationToken,
    ) -> Result<peryx_ha_distributed::AvailabilityListenerFuture, peryx_ha_distributed::AvailabilityListenerError> {
        Err(peryx_ha_distributed::AvailabilityListenerError::setup(
            std::io::Error::other(format!("injected failure at {}", self.address())),
        ))
    }
}

#[tokio::test]
async fn test_prepared_process_rolls_back_an_activation_failure() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = plugins_without_retention();
    let mut config = local_config(&directory, &plugins);
    config.writer_identity = Some("writer".to_owned());
    config.availability = AvailabilityConfig::Dc(ReplicationConfig::Primary {
        source: "writer".to_owned(),
        token: SecretSource::Literal("replication-token".to_owned()),
    });
    let active = crate::server::activate_plugins(&config, &plugins).unwrap();
    let state = crate::server::build_state_with_active_plugins(&config, &active).unwrap();
    let availability = prepare_distributed_availability(
        &config,
        &active,
        &state,
        Some(Box::new(FailingAvailabilityListener("127.0.0.1:1".parse().unwrap()))),
    )
    .await
    .unwrap();

    let error = run_prepared_process(
        &config,
        config.listen_address().unwrap(),
        state,
        Some(availability),
        None,
        cancelled(),
    )
    .await
    .unwrap_err();

    assert!(
        error.to_string().contains("injected failure at 127.0.0.1:1"),
        "{error:#}"
    );
}

#[test]
fn test_availability_listener_reuses_an_inherited_socket() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    let selected = availability_listener_or_bind(Some(listener), "127.0.0.1:1".parse().unwrap()).unwrap();

    assert_eq!(selected.local_addr().unwrap(), address);
}

#[test]
fn test_availability_listener_reports_bind_failure() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    let error = availability_listener_or_bind(None, address).unwrap_err();

    assert_eq!(error.to_string(), format!("bind availability listener at {address}"));
}
