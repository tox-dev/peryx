use std::future::IntoFuture as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::ensure;
use axum::routing::get;
use axum::{Json, Router};
use reqwest::Client;
use serde_json::json;
use sha1::{Digest as _, Sha1};

use crate::package::verified;

pub(super) struct Pin<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub integrity: &'a str,
}

pub(super) const CORPUS: &[Pin<'_>] = &[
    Pin {
        name: "typescript",
        version: "5.9.3",
        integrity: "sha512-jl1vZzPDinLr9eUt3J/t7V6FgNEw9QjvBPdysz9KfQDD41fQrC2Y4vKQdiaUpFT4bXlb1RHhLpp8wtm6M5TgSw==",
    },
    Pin {
        name: "lodash",
        version: "4.17.21",
        integrity: "sha512-v2kDEe57lecTulaDIuNTPy3Ry4gLGJ6Z1O3vE1krgXZNrsQ+LFTGHVxVjcXPs17LhbZVGedAJv8XZ1tvj5FvSg==",
    },
    Pin {
        name: "prettier",
        version: "3.6.2",
        integrity: "sha512-I7AIg5boAr5R0FFtJ6rCfD+LFsWHp81dolrFD8S79U9tb8Az2nGrJncnMSnys+bpQJfRUzqs9hnA81OAA3hCuQ==",
    },
    Pin {
        name: "react",
        version: "19.2.0",
        integrity: "sha512-tmbWg6W31tQLeB5cdIBOicJDJRR2KzXsV7uSK9iNfLWQ5bIZfxuPEHp7M8wiHyHnn0DD1i7w3Zmin0FtkrwoCQ==",
    },
    Pin {
        name: "@types/estree",
        version: "1.0.8",
        integrity: "sha512-dWHzHa2WqEXI/O1E9OjrocMTKJl2mSrEolh1Iomrv6U+JuNwaHXsXx9bLu5gG7BUWFIN0skIQJQ/L1rIex4X6w==",
    },
];

impl Pin<'_> {
    pub fn download(&self, registry: &str) -> String {
        if registry.contains("/api/v4/projects/") && registry.ends_with("/packages/npm") {
            return format!("{registry}/{0}/-/{0}-{1}.tgz", self.name, self.version);
        }
        format!("{registry}/{}", self.tarball())
    }

    pub fn tarball(&self) -> String {
        let file = self.name.rsplit('/').next().expect("package name");
        format!("{}/-/{file}-{}.tgz", self.name, self.version)
    }
}

pub(super) struct Fixture {
    pub url: String,
    pub requests: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    pub async fn start(http: &Client, origin: &str, pins: &[Pin<'_>]) -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(AtomicUsize::new(0));
        let mut router = Router::new();
        for pin in pins {
            let name = pin.name;
            let version = pin.version;
            let path = pin.tarball();
            let bytes = http
                .get(format!("{origin}/{path}"))
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            let dist = json!({"tarball":format!("{url}/{path}"),"integrity":pin.integrity,"shasum":hex::encode(Sha1::digest(&bytes))});
            ensure!(verified(&dist, &bytes), "integrity mismatch for {name}@{version}");
            let package = json!({
                "_id":name, "name":name, "dist-tags":{"latest": version},
                "versions": { version: {"_id":format!("{name}@{version}"),"name":name,"version":version,"dist":dist} }
            });
            let metadata = get(async move || Json(package));
            router = router
                .route(&format!("/{name}"), metadata.clone())
                .route(&format!("/{path}"), get(async move || bytes));
            if name.contains('/') {
                for slash in ["%2f", "%2F"] {
                    router = router.route(&format!("/{}", name.replace('/', slash)), metadata.clone());
                }
            }
        }
        let counter = requests.clone();
        let router = router.route_layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                counter.fetch_add(1, Ordering::Relaxed);
                async move { next.run(req).await }
            },
        ));
        let task = tokio::spawn(axum::serve(listener, router).into_future());
        Ok(Self { url, requests, task })
    }
}

pub(super) fn project(path: &Path, registry: &str, pins: &[Pin<'_>]) -> anyhow::Result<()> {
    let mut project = json!({"name":"bench","version":"1.0.0","dependencies":{}});
    let mut lock = json!({"name":"bench","version":"1.0.0","lockfileVersion":3,"packages":{}});
    for pin in pins {
        project["dependencies"][pin.name] = pin.version.into();
        lock["packages"][format!("node_modules/{}", pin.name)] = json!({
            "version":pin.version, "resolved":pin.download(registry), "integrity":pin.integrity
        });
    }
    lock["packages"][""] = project.clone();
    std::fs::write(path.join("package.json"), serde_json::to_vec(&project)?)?;
    std::fs::write(path.join("package-lock.json"), serde_json::to_vec(&lock)?)?;
    Ok(())
}
