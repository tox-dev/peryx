#[tokio::main]
async fn main() -> anyhow::Result<()> {
    peryx_bench::run(peryx_ecosystem_npm::bench::BENCHMARK_SUITE).await
}
