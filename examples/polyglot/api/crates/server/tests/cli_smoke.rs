use std::process::Command;

#[test]
fn api_server_prints_health_payload_from_nickel_config() {
    let out = Command::new(env!("CARGO_BIN_EXE_api-server"))
        .arg("--health")
        .output()
        .expect("run api-server");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("\"status\":\"ok\""), "stdout: {stdout}");
    assert!(
        stdout.contains("\"service_name\":\"anneal-polyglot-demo\""),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("\"schema_version\":1"), "stdout: {stdout}");
}

#[test]
fn ts_export_emits_typescript_interfaces() {
    let out = Command::new(env!("CARGO_BIN_EXE_ts-export"))
        .output()
        .expect("run ts-export");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("export interface AppConfig"));
    assert!(stdout.contains("export interface HealthResponse"));
}
