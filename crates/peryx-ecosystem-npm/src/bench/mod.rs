mod fixture;
mod servers;
mod workloads;

use std::sync::atomic::Ordering;

use anyhow::{Context as _, ensure};
use peryx_bench_core::report::{Absent, Metric, complete_row, cost_rows, table};
use peryx_bench_core::servers::Server;
use peryx_bench_core::suite::{BenchmarkRun, BenchmarkSuite};
use peryx_bench_core::usage::Usage;

use fixture::{CORPUS, Fixture, Pin};
use workloads::{endpoints, install, load, throughput};

struct Suite<'a> {
    origin: &'a str,
    pins: &'a [Pin<'a>],
}

pub static BENCHMARK_SUITE: &dyn BenchmarkSuite = &Suite {
    origin: "https://registry.npmjs.org",
    pins: CORPUS,
};

#[async_trait::async_trait]
impl BenchmarkSuite for Suite<'_> {
    fn name(&self) -> &'static str {
        "npm"
    }

    fn configure(&self, command: clap::Command) -> clap::Command {
        command.arg(
            clap::Arg::new("hosted")
                .long("hosted")
                .value_name("NAME=URL")
                .help("Compare pre-populated hosted registries. Repeat for each server.")
                .action(clap::ArgAction::Append),
        )
    }

    fn external_servers(&self, matches: &clap::ArgMatches) -> bool {
        matches.contains_id("hosted")
    }

    async fn run(&self, run: BenchmarkRun<'_>) -> anyhow::Result<()> {
        ensure!(run.rounds > 0, "at least one round required");
        let (fixture, servers) = if let Some(targets) = run.matches.get_many::<String>("hosted") {
            let mut servers = Vec::new();
            for target in targets {
                let server = servers::hosted(target)?;
                ensure!(
                    !servers.iter().any(|s: &Server| s.name == server.name),
                    "duplicate registry {}",
                    server.name
                );
                servers.push(server);
            }
            (None, servers)
        } else {
            let fixture = Fixture::start(run.http, self.origin, self.pins).await?;
            let servers = servers::all(&fixture.url).into();
            (Some(fixture), servers)
        };
        let servers = servers
            .into_iter()
            .filter(|server| run.only.is_empty() || run.only.split(',').any(|name| name == server.name))
            .collect::<Vec<_>>();
        ensure!(!servers.is_empty(), "no matching npm registry");
        if fixture.is_none() {
            for server in &servers {
                let root = tempfile::tempdir_in(run.context.scratch())?;
                let registry = (server.base_url)(0);
                workloads::preflight(&registry, self.pins).await?;
                install(root.path(), &registry, self.pins, 1)
                    .await
                    .with_context(|| format!("warming {}", server.name))?;
            }
        }
        for (part, label) in [
            ("install", "One npm ci"),
            ("parallel", "Four simultaneous npm ci clients"),
            ("throughput", "Tarball throughput"),
            ("endpoints", "Warm metadata, eight concurrent requests"),
            ("load", "Metadata latency at 500 requests/s"),
        ] {
            if !run.skip.iter().any(|skip| skip == part) {
                self.measure(&run, fixture.as_ref(), &servers, part, label).await?;
            }
        }
        Ok(())
    }
}

impl Suite<'_> {
    async fn measure(
        &self,
        run: &BenchmarkRun<'_>,
        fixture: Option<&Fixture>,
        servers: &[Server],
        part: &str,
        label: &str,
    ) -> anyhow::Result<()> {
        let mut rows = Vec::new();
        let mut costs = vec![None; servers.len()];
        for round in 0..run.rounds {
            for offset in 0..servers.len() {
                let index = (round + offset) % servers.len();
                let server = &servers[index];
                println!("[{part}] {} round {}", server.name, round + 1);
                let root = tempfile::tempdir_in(run.context.scratch())?;
                let active = server.start(run.context, root.path(), run.http).await?;
                let registry = &active.url;
                let usage = Usage::watch(active.pid().filter(|_| part == "load"))?;
                let samples = match part {
                    "install" | "parallel" => {
                        let clients = if part == "install" { 1 } else { 4 };
                        let first = install(root.path(), registry, self.pins, clients).await?;
                        if let Some(fixture) = fixture {
                            let before = fixture.requests.load(Ordering::Relaxed);
                            let warm = install(root.path(), registry, self.pins, clients).await?;
                            ensure!(
                                active.pid().is_none() || fixture.requests.load(Ordering::Relaxed) == before,
                                "warm install contacted the fixture"
                            );
                            vec![
                                ("cold cache", Metric::Seconds, first),
                                ("warm cache", Metric::Seconds, warm),
                            ]
                        } else {
                            vec![("hosted", Metric::Seconds, first)]
                        }
                    }
                    "throughput" => throughput(run.http, registry, &self.pins[0], fixture.is_some()).await?,
                    "endpoints" => endpoints(run.http, registry, self.pins).await?,
                    _ => load(run.http, registry, &self.pins[0]).await?,
                };
                if let Some(cost) = usage.finish()? {
                    costs[index].get_or_insert_with(Vec::new).push(cost);
                }
                for (position, (name, metric, value)) in samples.into_iter().enumerate() {
                    if position == rows.len() {
                        rows.push((name, metric, vec![Vec::new(); servers.len()]));
                    }
                    rows[position].2[index].push(value);
                }
            }
        }
        let mut report = rows
            .into_iter()
            .map(|(name, metric, series)| complete_row(name, &series, run.rounds, 0, metric, Absent::Failed))
            .collect::<Vec<_>>();
        if part == "load" && fixture.is_some() {
            report.extend(cost_rows(servers, &costs));
        }
        let mut result = table(label, servers, 0, report);
        for (server, party) in servers.iter().zip(&mut result.parties) {
            if let Some(command) = &server.command {
                let cmd = command(run.context, 0, run.context.scratch());
                let version = std::process::Command::new(cmd.get_program())
                    .arg("--version")
                    .output()?;
                ensure!(version.status.success(), "{} --version failed", server.name);
                String::from_utf8(version.stdout)?
                    .trim()
                    .trim_start_matches("peryx ")
                    .trim_start_matches('v')
                    .clone_into(&mut party.version);
            }
        }
        let key = if fixture.is_some() {
            part.to_owned()
        } else {
            format!("hosted_{part}")
        };
        run.context.publish(&key, result).context("publish npm measurements")
    }
}

#[cfg(test)]
#[path = "../../tests/unit/bench.rs"]
mod tests;
