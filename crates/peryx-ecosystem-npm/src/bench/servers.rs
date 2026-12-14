use std::process::Command;
use std::sync::Arc;

use peryx_bench_core::servers::Server;

pub(super) fn all(upstream: &str) -> [Server; 3] {
    let fixture = upstream.to_owned();
    let peryx = format!(
        r#"[[index]]
name = "npm"
ecosystem = "npm"
[[index.upstream]]
name = "fixture"
url = "{upstream}/"
trusted_hosts = ["127.0.0.1"]
"#
    );
    let verdaccio = format!(
        r"storage: ./storage
uplinks:
  fixture:
    url: {upstream}
    maxage: 1h
packages:
  '**':
    access: $all
    proxy: fixture
log: {{ type: stdout, format: pretty, level: error }}
"
    );
    [
        Server {
            name: "peryx",
            homepage: "https://peryx.readthedocs.io/",
            version: "",
            base_url: Arc::new(|port| format!("http://127.0.0.1:{port}/npm")),
            probe: Arc::new(|url| format!("{url}/-/ping")),
            setup: Some(Arc::new(move |_, state| {
                std::fs::write(state.join("peryx.toml"), &peryx)?;
                Ok(())
            })),
            command: Some(Arc::new(|context, port, state| {
                let mut command = Command::new(context.peryx_binary());
                command
                    .args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
                    .arg("--data-dir")
                    .arg(state)
                    .arg("--config")
                    .arg(state.join("peryx.toml"));
                command
            })),
            configure: None,
            teardown: None,
        },
        Server {
            name: "verdaccio",
            homepage: "https://www.verdaccio.org/",
            version: "",
            base_url: Arc::new(|port| format!("http://127.0.0.1:{port}")),
            probe: Arc::new(|url| format!("{url}/-/ping")),
            setup: Some(Arc::new(move |_, state| {
                std::fs::write(state.join("config.yaml"), &verdaccio)?;
                Ok(())
            })),
            command: Some(Arc::new(|_, port, state| {
                let mut command = Command::new("verdaccio");
                command
                    .args(["--listen", &format!("127.0.0.1:{port}"), "--config"])
                    .arg(state.join("config.yaml"));
                command
            })),
            configure: None,
            teardown: None,
        },
        Server {
            name: "direct",
            homepage: "#compared-registries",
            version: "in-memory fixture v1",
            base_url: Arc::new(move |_| fixture.clone()),
            probe: Arc::new(str::to_owned),
            setup: None,
            command: None,
            configure: None,
            teardown: None,
        },
    ]
}

pub(super) fn hosted(value: &str) -> anyhow::Result<Server> {
    let Some((name, url)) = value.split_once('=') else {
        anyhow::bail!("expected NAME=URL for a hosted registry");
    };
    let (name, homepage) = match name {
        "peryx" => ("peryx", "https://peryx.readthedocs.io/"),
        "verdaccio" => ("verdaccio", "https://www.verdaccio.org/"),
        "nexus" => ("nexus", "https://help.sonatype.com/en/npm-registry.html"),
        "gitlab" => ("gitlab", "https://docs.gitlab.com/user/packages/npm_registry/"),
        "gitea" => ("gitea", "https://docs.gitea.com/usage/packages/npm/"),
        "artifactory" => (
            "artifactory",
            "https://docs.jfrog.com/artifactory/docs/npm-repositories",
        ),
        _ => anyhow::bail!("unknown npm registry {name}"),
    };
    let url = url::Url::parse(url)?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected a public HTTP registry URL without credentials, query or fragment"
    );
    let root = url.as_str().trim_end_matches('/').to_owned();
    Ok(Server {
        name,
        homepage,
        version: "",
        base_url: Arc::new(move |_| root.clone()),
        probe: Arc::new(str::to_owned),
        command: None,
        setup: None,
        configure: None,
        teardown: None,
    })
}
