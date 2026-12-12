//! Minimal CLI/HTTP-payload binary representing the Rust backend service.

fn format_health_json() -> String {
    let status = "ok";
    format!(
        "{{\"status\":\"{}\",\"service_name\":\"{}\",\"api_version\":{},\"schema_version\":{}}}",
        status,
        polyglot_core::config_service_name(),
        polyglot_core::config_api_version(),
        polyglot_core::API_SCHEMA_VERSION,
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--health") {
        println!("{}", format_health_json());
        return;
    }
    println!(
        "{} v{} ready (pass --health for JSON payload)",
        polyglot_core::config_service_name(),
        polyglot_core::config_api_version()
    );
}
