use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, ensure};
use futures_util::stream::{self, StreamExt as _, TryStreamExt as _};
use peryx_bench_core::report::Metric;
use reqwest::Client;
use serde_json::Value;

use super::fixture::{Pin, project};
use crate::package::verified;

pub(super) type Sample = (&'static str, Metric, f64);

pub(super) async fn install(root: &Path, registry: &str, pins: &[Pin<'_>], clients: usize) -> anyhow::Result<f64> {
    let projects = (0..clients)
        .map(|_| {
            let dir = tempfile::tempdir_in(root)?;
            project(dir.path(), registry, pins)?;
            Ok(dir)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let start = Instant::now();
    futures_util::future::try_join_all(projects.iter().map(|dir| async move {
        let mut cmd = tokio::process::Command::new("npm");
        cmd.current_dir(dir.path()).kill_on_drop(true).args([
            "ci",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--no-update-notifier",
            "--fetch-retries=0",
            "--cache",
            "./cache",
            "--registry",
            registry,
        ]);
        let result = tokio::time::timeout(Duration::from_secs(120), cmd.output()).await??;
        ensure!(
            result.status.success(),
            "npm ci failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok::<_, anyhow::Error>(())
    }))
    .await?;
    let seconds = start.elapsed().as_secs_f64();
    for dir in &projects {
        for pin in pins {
            let manifest = dir.path().join("node_modules").join(pin.name).join("package.json");
            let package: Value = serde_json::from_slice(&std::fs::read(manifest)?)?;
            ensure!(
                package["name"] == pin.name && package["version"] == pin.version,
                "wrong installed package"
            );
        }
    }
    Ok(seconds)
}

async fn get(http: &Client, url: &str) -> anyhow::Result<axum::body::Bytes> {
    let response = http.get(url).send().await?.error_for_status()?;
    ensure!(
        response.status().is_success() && response.url().as_str() == url,
        "unexpected redirect for {url}"
    );
    Ok(response.bytes().await?)
}

pub(super) async fn preflight(registry: &str, pins: &[Pin<'_>]) -> anyhow::Result<()> {
    let http = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()?;
    for pin in pins {
        let bytes = get(&http, &pin.download(registry)).await?;
        ensure!(
            verified(&serde_json::json!({"integrity":pin.integrity}), &bytes),
            "wrong hosted tarball for {}",
            pin.name
        );
    }
    Ok(())
}

pub(super) async fn throughput(
    http: &Client,
    registry: &str,
    pin: &Pin<'_>,
    cold_cache: bool,
) -> anyhow::Result<Vec<Sample>> {
    let url = pin.download(registry);
    let start = Instant::now();
    let reference = get(http, &url).await?;
    let cold = start.elapsed().as_secs_f64();
    ensure!(
        verified(&serde_json::json!({"integrity":pin.integrity}), &reference),
        "wrong tarball"
    );
    let size = f64::from(u32::try_from(reference.len())?) / 1e6;
    let reference = &reference;
    let mut rows = Vec::new();
    if cold_cache {
        rows.push(("cold, one download", Metric::Rate("MB/s"), size / cold));
    }
    for (label, streams) in [("warm, one stream", 1), ("warm, eight streams", 8)] {
        let start = Instant::now();
        let transfers = stream::iter(0..32).map(|_| get(http, &url)).buffer_unordered(streams);
        transfers
            .try_for_each(|bytes| async move {
                ensure!(bytes == reference, "tarball changed on a warm read");
                Ok(())
            })
            .await?;
        rows.push((label, Metric::Rate("MB/s"), 32.0 * size / start.elapsed().as_secs_f64()));
    }
    Ok(rows)
}

async fn metadata(http: &Client, registry: &str, pin: &Pin<'_>, url: &str) -> anyhow::Result<axum::body::Bytes> {
    let bytes = get(http, url).await?;
    let doc: Value = serde_json::from_slice(&bytes)?;
    let dist = &doc["versions"][pin.version]["dist"];
    if dist.get("integrity").is_none() {
        let bytes = get(http, &pin.download(registry)).await?;
        ensure!(
            verified(dist, &bytes) && verified(&serde_json::json!({"integrity":pin.integrity}), &bytes),
            "wrong shasum for {}",
            pin.name
        );
    } else {
        ensure!(dist["integrity"] == pin.integrity, "wrong metadata for {}", pin.name);
    }
    Ok(bytes)
}

pub(super) async fn endpoints(http: &Client, registry: &str, pins: &[Pin<'_>]) -> anyhow::Result<Vec<Sample>> {
    let mut rows = Vec::new();
    for (label, pin) in [
        ("package metadata", &pins[0]),
        ("scoped metadata", pins.last().context("empty corpus")?),
    ] {
        let url = format!("{registry}/{}", pin.name.replace('/', "%2f"));
        let reference = &metadata(http, registry, pin, &url).await?;
        let start = Instant::now();
        stream::iter(0..1000)
            .map(|_| get(http, &url))
            .buffer_unordered(8)
            .try_for_each(|bytes| async move {
                ensure!(bytes == *reference, "metadata changed on a warm read");
                Ok(())
            })
            .await?;
        rows.push((label, Metric::Rate("req/s"), 1000.0 / start.elapsed().as_secs_f64()));
    }
    Ok(rows)
}

pub(super) async fn load(http: &Client, registry: &str, pin: &Pin<'_>) -> anyhow::Result<Vec<Sample>> {
    let url = format!("{registry}/{}", pin.name.replace('/', "%2f"));
    let reference = &metadata(http, registry, pin, &url).await?;
    let start = tokio::time::Instant::now();
    let latencies = stream::iter(0..1000)
        .map(|index| {
            let scheduled = start + Duration::from_millis(2 * index);
            let url = &url;
            async move {
                tokio::time::sleep_until(scheduled).await;
                let sent = tokio::time::Instant::now();
                let bytes = get(http, url).await?;
                let received = tokio::time::Instant::now();
                ensure!(bytes == *reference, "metadata changed under load");
                Ok::<_, anyhow::Error>((
                    (received - scheduled).as_secs_f64() * 1e6,
                    (received - sent).as_secs_f64() * 1e6,
                ))
            }
        })
        .buffer_unordered(1000)
        .try_collect::<Vec<_>>()
        .await?;
    let (mut latencies, mut responses): (Vec<_>, Vec<_>) = latencies.into_iter().unzip();
    latencies.sort_unstable_by(f64::total_cmp);
    responses.sort_unstable_by(f64::total_cmp);
    Ok(vec![
        ("response p50", Metric::Amount("µs"), responses[499]),
        ("response p95", Metric::Amount("µs"), responses[949]),
        ("response p99", Metric::Amount("µs"), responses[989]),
        ("scheduled p50", Metric::Amount("µs"), latencies[499]),
        ("scheduled p95", Metric::Amount("µs"), latencies[949]),
        ("scheduled p99", Metric::Amount("µs"), latencies[989]),
    ])
}
