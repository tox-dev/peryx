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
