#![cfg(feature = "bench")]

#[test]
fn benchmark_cli_accepts_separate_machine_and_measurement_reports() {
    let output = std::process::Command::new(peryx_test_support::cargo_binary("peryx-bench-npm"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("--machine-report <PATH>"));
    assert!(help.contains("--report <PATH>"));
}

#[test]
fn hosted_runs_skip_local_builds_and_reject_revision_comparisons() {
    let dir = tempfile::tempdir().unwrap();
    for (args, message) in [
        (vec!["ab", "main"], "ab requires locally built servers"),
        (vec![], "unknown npm registry"),
    ] {
        let output = std::process::Command::new(peryx_test_support::cargo_binary("peryx-bench-npm"))
            .args([
                "--skip",
                "machine",
                "--hosted",
                "unknown=https://example.org",
                "--scratch",
            ])
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!String::from_utf8(output.stdout).unwrap().contains("building peryx"));
        assert!(String::from_utf8(output.stderr).unwrap().contains(message));
    }
}
