//! Shared domain types for the polyglot showcase.
//!
//! Embeds the Nickel-evaluated `app.json` (routed by Anneal from
//! `//config:app_config`) and exports TypeScript definitions consumed by
//! `//web:web` via `//api:ts_types`.
//!
//! ```
//! let ts = polyglot_core::export_typescript_types();
//! assert!(ts.contains("export interface HealthResponse"));
//! assert!(ts.contains("export interface CatalogItem"));
//! ```

pub mod ts;

use ts::TsType;

/// Raw JSON evaluated from `//config:app_config` (`config/app.ncl`).
pub const RAW_APP_CONFIG_JSON: &str = include_str!("../generated/app.json");

pub const API_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureFlags {
    pub search: bool,
    pub audit_log: bool,
}

impl TsType for FeatureFlags {
    const TS_NAME: &'static str = "FeatureFlags";
    const TS_FIELDS: &'static [(&'static str, &'static str)] =
        &[("search", "boolean"), ("audit_log", "boolean")];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub service_name: String,
    pub api_version: u32,
    pub port: u16,
    pub features: FeatureFlags,
}

impl TsType for AppConfig {
    const TS_NAME: &'static str = "AppConfig";
    const TS_FIELDS: &'static [(&'static str, &'static str)] = &[
        ("service_name", "string"),
        ("api_version", "number"),
        ("port", "number"),
        ("features", "FeatureFlags"),
    ];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthResponse {
    pub status: String,
    pub service_name: String,
    pub api_version: u32,
    pub schema_version: u32,
}

impl TsType for HealthResponse {
    const TS_NAME: &'static str = "HealthResponse";
    const TS_FIELDS: &'static [(&'static str, &'static str)] = &[
        ("status", "string"),
        ("service_name", "string"),
        ("api_version", "number"),
        ("schema_version", "number"),
    ];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogItem {
    pub id: String,
    pub title: String,
    pub enabled: bool,
}

impl TsType for CatalogItem {
    const TS_NAME: &'static str = "CatalogItem";
    const TS_FIELDS: &'static [(&'static str, &'static str)] = &[
        ("id", "string"),
        ("title", "string"),
        ("enabled", "boolean"),
    ];
}

/// Extract a string value for `"key": "value"` from the Nickel-evaluated JSON.
pub fn config_service_name() -> &'static str {
    extract_json_string(RAW_APP_CONFIG_JSON, "service_name").unwrap_or("unknown")
}

/// Extract the numeric `api_version` from the Nickel-evaluated JSON.
pub fn config_api_version() -> u32 {
    extract_json_u32(RAW_APP_CONFIG_JSON, "api_version").unwrap_or(0)
}

/// Render the TypeScript module consumed by `//web:web`.
pub fn export_typescript_types() -> String {
    ts::render_module(
        &[
            FeatureFlags::ts_interface(),
            AppConfig::ts_interface(),
            HealthResponse::ts_interface(),
            CatalogItem::ts_interface(),
        ],
        API_SCHEMA_VERSION,
        &["service_name", "api_version", "port", "features"],
    )
}

fn extract_json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let after_key = json.split_once(&needle)?.1;
    let after_colon = after_key.split_once(':')?.1.trim_start();
    let rest = after_colon.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn extract_json_u32(json: &str, key: &str) -> Option<u32> {
    let needle = format!("\"{key}\"");
    let after_key = json.split_once(&needle)?.1;
    let after_colon = after_key.split_once(':')?.1.trim_start();
    let digits: String = after_colon
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeds_nickel_config() {
        assert_eq!(config_service_name(), "anneal-polyglot-demo");
        assert_eq!(config_api_version(), 1);
    }

    #[test]
    fn exports_all_typescript_interfaces() {
        let ts = export_typescript_types();
        assert!(ts.contains("export interface FeatureFlags"));
        assert!(ts.contains("export interface AppConfig"));
        assert!(ts.contains("export interface HealthResponse"));
        assert!(ts.contains("export interface CatalogItem"));
        assert!(ts.contains("export const API_SCHEMA_VERSION = 1;"));
    }
}
