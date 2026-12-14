use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use super::{
    Absent, Cell, Metric, Party, Report, Row, Table, anchor, baseline, complete_row, cost_rows, cost_rows_per_request,
    load, network_row, publish_to, repo_root, report_path, row, summarize, table, thousands,
};
use crate::context::BenchmarkContext;
use crate::servers::Server;
use crate::stats::Summary;
use crate::usage::Cost;

fn base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

fn probe(url: &str) -> String {
    url.to_owned()
}

fn command(_: &BenchmarkContext, _: u16, _: &Path) -> Command {
    Command::new("true")
}

fn server(name: &'static str) -> Server {
    Server {
        name,
        homepage: "https://example.invalid",
        version: "1.0.0",
        base_url: Arc::new(base_url),
        probe: Arc::new(probe),
        command: Some(Arc::new(command)),
        setup: None,
        configure: None,
        teardown: None,
    }
}

#[test]
fn server_fixture_preserves_lifecycle_callbacks() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let context = BenchmarkContext::new(directory.path().join("peryx"), directory.path().join("report.toml"));
    let fixture = server("fixture");
    let base = (fixture.base_url)(8080);
    assert_eq!(
        (
            base.as_str(),
            (fixture.probe)(&base),
            (fixture.command.expect("fixture command"))(&context, 8080, directory.path()).get_program(),
        ),
        (
            "http://127.0.0.1:8080/",
            "http://127.0.0.1:8080/".to_owned(),
            std::ffi::OsStr::new("true"),
        )
    );
}

#[test]
fn report_store_merges_tables() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("nested/report.toml");
    for name in ["first", "second"] {
        publish_to(
            &path,
            name,
            Table {
                label: name.to_owned(),
                baseline: "peryx".to_owned(),
                parties: Vec::new(),
                rows: Vec::new(),
            },
        )
        .expect("table is published");
    }
    assert_eq!(
        load(&path).expect("report loads"),
        Report {
            tables: BTreeMap::from([
                (
                    "first".to_owned(),
                    Table {
                        label: "first".to_owned(),
                        baseline: "peryx".to_owned(),
                        parties: Vec::new(),
                        rows: Vec::new(),
                    },
                ),
                (
                    "second".to_owned(),
                    Table {
                        label: "second".to_owned(),
                        baseline: "peryx".to_owned(),
                        parties: Vec::new(),
                        rows: Vec::new(),
                    },
                ),
            ]),
        }
    );
}

#[test]
fn report_store_rejects_invalid_documents() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("report.toml");
    std::fs::write(&path, "tables = 1").expect("fixture writes");
    let error = publish_to(
        &path,
        "new",
        Table {
            label: String::new(),
            baseline: String::new(),
            parties: Vec::new(),
            rows: Vec::new(),
        },
    )
    .expect_err("invalid tables value fails");
    assert!(error.to_string().contains("`tables` is not a TOML table"));
}

#[test]
fn report_store_rejects_a_path_without_a_filename() {
    assert!(
        publish_to(
            Path::new(""),
            "new",
            Table {
                label: String::new(),
                baseline: String::new(),
                parties: Vec::new(),
                rows: Vec::new(),
            },
        )
        .is_err()
    );
}

#[test]
fn report_load_describes_missing_and_malformed_files() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let missing = directory.path().join("missing.toml");
    assert!(
        load(&missing)
            .expect_err("missing report fails")
            .to_string()
            .contains("cannot read")
    );
    let malformed = directory.path().join("malformed.toml");
    std::fs::write(&malformed, "=").expect("fixture writes");
    assert!(
        load(&malformed)
            .expect_err("malformed report fails")
            .to_string()
            .contains("not a valid report")
    );
}

#[test]
fn rows_format_measurements_and_absence() {
    let values = summarize(&[vec![0.000_5], vec![0.5], Vec::new()]);
    let seconds = row("latency", &values, 1, Metric::Seconds, Absent::Failed);
    let rate = network_row("rate", &values, 1, Metric::Rate("req/s"), Absent::NoServer);
    assert_eq!(
        (
            seconds.cells.iter().map(|cell| cell.text.as_str()).collect::<Vec<_>>(),
            seconds.cells.iter().map(|cell| cell.ratio.as_str()).collect::<Vec<_>>(),
            seconds.higher_is_better,
            rate.network_bound,
            rate.higher_is_better,
        ),
        (
            vec!["500 µs", "500 ms", "error"],
            vec!["<0.01x", "≈1.00x", "n/a"],
            false,
            true,
            true,
        )
    );
}

#[test]
fn incomplete_measurements_fail_without_discarding_samples() {
    let result = complete_row(
        "latency",
        &[vec![1.0, 2.0], vec![3.0]],
        2,
        0,
        Metric::Seconds,
        Absent::Failed,
    );

    assert_eq!(
        result
            .cells
            .iter()
            .map(|cell| (cell.text.as_str(), cell.value, cell.samples.as_slice()))
            .collect::<Vec<_>>(),
        vec![("1.5 s", Some(1.5), &[1.0, 2.0][..]), ("error", None, &[3.0][..]),]
    );
}

#[test]
fn rows_format_ranges_units_and_missing_baselines() {
    let values = summarize(&[
        vec![61.0, 62.0],
        vec![1.0, 1.5],
        vec![0.001, 0.002],
        vec![1_234.0, 1_235.0],
    ]);
    let minutes = row("minutes", &values[..1], 9, Metric::Seconds, Absent::Failed);
    let seconds = row("seconds", &values[1..2], 0, Metric::Seconds, Absent::Failed);
    let millis = row("millis", &values[2..3], 0, Metric::Seconds, Absent::Failed);
    let amount = row("amount", &values[3..], 0, Metric::Amount("items"), Absent::Failed);
    assert_eq!(
        (
            minutes.cells[0].text.as_str(),
            minutes.cells[0].ratio.as_str(),
            minutes.cells[0].spread.as_str(),
            minutes.cells[0].range.as_str(),
            seconds.cells[0].text.as_str(),
            millis.cells[0].text.as_str(),
            amount.cells[0].text.as_str(),
        ),
        (
            "1m 01.5s",
            "-",
            "±1%",
            "1m 01.0s..1m 02.0s",
            "1.2 s",
            "1.5 ms",
            "1,235 items"
        )
    );
}

#[test]
fn server_selection_and_table_follow_named_parties() {
    let servers = [server("other"), server("direct"), server("peryx")];
    assert_eq!((baseline(&servers), anchor(&servers)), (1, 2));
    assert_eq!(
        table("label", &servers, 1, Vec::new()),
        Table {
            label: "label".to_owned(),
            baseline: "direct".to_owned(),
            parties: vec![
                Party {
                    name: "other".to_owned(),
                    url: "https://example.invalid".to_owned(),
                    version: "1.0.0".to_owned(),
                },
                Party {
                    name: "direct".to_owned(),
                    url: "https://example.invalid".to_owned(),
                    version: "1.0.0".to_owned(),
                },
                Party {
                    name: "peryx".to_owned(),
                    url: "https://example.invalid".to_owned(),
                    version: "1.0.0".to_owned(),
                },
            ],
            rows: Vec::new(),
        }
    );
}

#[test]
fn server_selection_falls_back_to_first_party() {
    let servers = [server("first"), server("second")];
    assert_eq!((baseline(&servers), anchor(&servers)), (0, 0));
}

#[test]
fn resource_rows_price_server_and_request_costs() {
    let servers = [server("direct"), server("peryx")];
    let costs = [
        None,
        Some(vec![Cost {
            cpu_seconds: 2.0,
            peak_rss_bytes: 4_000_000,
        }]),
    ];
    let rows = cost_rows(&servers, &costs);
    let request_rows = cost_rows_per_request(&servers, &costs, &[None, Some(vec![2_000])]);
    assert_eq!(
        (
            rows.iter().map(|row| row.cells[1].text.as_str()).collect::<Vec<_>>(),
            request_rows
                .iter()
                .map(|row| row.cells[1].text.as_str())
                .collect::<Vec<_>>(),
        ),
        (vec!["2.0 s", "4 MB"], vec!["1.0 s", "4 MB"])
    );
}

#[test]
fn public_report_types_preserve_serialized_fields() {
    let row = Row {
        name: "metric".to_owned(),
        cells: vec![Cell {
            text: "1".to_owned(),
            ratio: "1x".to_owned(),
            tint: "par".to_owned(),
            spread: String::new(),
            range: String::new(),
            noisy: false,
            outliers: 0,
            value: Some(1.0),
            samples: vec![1.0],
        }],
        network_bound: false,
        higher_is_better: false,
    };
    assert_eq!(toml::from_str::<Row>(&toml::to_string(&row).unwrap()).unwrap(), row);
}

#[test]
fn summaries_keep_each_partys_distribution() {
    assert_eq!(
        summarize(&[vec![1.0], Vec::new()]),
        vec![
            Some(Summary {
                samples: vec![1.0],
                median: 1.0,
                min: 1.0,
                max: 1.0,
                cv: 0.0,
                outliers: 0,
                n: 1,
            }),
            None,
        ]
    );
}

#[test]
fn report_path_follows_the_repository_root() {
    let root = repo_root();
    assert_eq!(report_path(), root.join("site/data/bench/report.toml"));
}

#[test]
fn cell_tints_rank_each_party_on_a_logarithmic_ladder() {
    let values = summarize(&[vec![2.0], vec![20.0], vec![200.0]]);
    let seconds = row("seconds", &values, 0, Metric::Seconds, Absent::Failed);
    let rate = row("rate", &values, 0, Metric::Rate("req/s"), Absent::Failed);
    assert_eq!(
        (
            seconds.cells.iter().map(|cell| cell.tint.as_str()).collect::<Vec<_>>(),
            rate.cells.iter().map(|cell| cell.tint.as_str()).collect::<Vec<_>>(),
        ),
        (vec!["faster", "slow", "worst"], vec!["worst", "slow", "faster"])
    );
}

#[test]
fn a_single_round_reports_neither_spread_nor_range() {
    let values = summarize(&[vec![1.0]]);
    let single = row("single", &values, 0, Metric::Seconds, Absent::Failed);
    assert_eq!(
        (single.cells[0].spread.as_str(), single.cells[0].range.as_str()),
        ("", "")
    );
}

#[test]
fn request_normalization_skips_rounds_that_served_nothing() {
    let servers = [server("direct"), server("peryx")];
    let costs = [
        None,
        Some(vec![
            Cost {
                cpu_seconds: 2.0,
                peak_rss_bytes: 4_000_000,
            },
            Cost {
                cpu_seconds: 1.0,
                peak_rss_bytes: 1_000_000,
            },
        ]),
    ];
    let rows = cost_rows_per_request(&servers, &costs, &[None, Some(vec![2_000, 0])]);
    assert_eq!(rows[0].cells[1].text.as_str(), "1.0 s");
}

#[test]
fn thousands_group_only_between_digits() {
    assert_eq!(
        (thousands(123.0), thousands(1_234_567.0)),
        ("123".to_owned(), "1,234,567".to_owned())
    );
}
