//! Teammate test: the metrics feature flag reaches the Rust catalog.
use std::process::Command;

#[test]
fn catalog_includes_metrics_item_after_export() {
    let out = Command::new(env!("CARGO_BIN_EXE_api-server"))
        .arg("--catalog")
        .output()
        .expect("run api-server --catalog");
    assert!(out.status.success());
    let stdout: String = String::from_utf8(out.stdout)
        .unwrap()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let export = stdout.find("\"export\"").expect("export item present");
    let metrics = stdout
        .find("{\"id\":\"metrics\",\"title\":\"Metrics\",\"enabled\":true}")
        .expect("metrics item present and enabled");
    assert!(export < metrics, "metrics must follow export: {stdout}");
}
