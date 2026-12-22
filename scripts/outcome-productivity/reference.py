"""Reference solutions for the four outcome-productivity stages.

`files(stage, arm)` returns the complete content of every file a correct
solution changes, cumulatively up to `stage` (1-4). Stage 3 assumes the
teammate injection (`inject.apply_stage3`) has been applied first; the
reference keeps the teammate's tests and fixes the code they exercise.

These exist to validate the independent grader (a correct reference must
pass, the untouched baseline must fail) and to drive the scripted paired
workload. They are never shown to experiment participants.
"""

from __future__ import annotations


def _schema(stage: int) -> str:
    page = "PageSize" if stage >= 2 else "Number"
    metrics = "\n      metrics | Bool," if stage >= 3 else ""
    contract = (
        "  PageSize = std.contract.from_predicate (fun n =>\n"
        "    std.is_number n && std.number.is_integer n && n >= 1 && n <= 500),\n"
        if stage >= 2
        else ""
    )
    return f"""# Typed Nickel contract shared across Rust (`//api:api`) and TypeScript (`//web:web`).
{{
{contract}  AppConfig = {{
    service_name | String,
    api_version | Number,
    port | Number,
    features | {{
      search | Bool,
      audit_log | Bool,
      export | Bool,{metrics}
    }},
    pagination | {{
      max_page_size | {page},
    }},
  }},
}}
"""


def _app(stage: int) -> str:
    api_version = 2 if stage >= 4 else 1
    metrics = "\n    metrics = true," if stage >= 3 else ""
    return f"""let schema = import "schema.ncl" in
{{
  service_name = "anneal-polyglot-demo",
  api_version = {api_version},
  port = 8080,
  features = {{
    search = true,
    audit_log = true,
    export = false,{metrics}
  }},
  pagination = {{
    max_page_size = 50,
  }},
}} | schema.AppConfig
"""


def _lib(stage: int) -> str:
    schema = 2 if stage >= 2 else 1
    api_version = 2 if stage >= 4 else 1
    m = stage >= 3
    metrics_field = "\n    pub metrics: bool," if m else ""
    metrics_ts = ', ("metrics", "boolean")' if m else ""
    metrics_load = '\n            metrics: extract_json_bool(json, "metrics").unwrap_or(false),' if m else ""
    metrics_item = (
        '\n        CatalogItem {\n            id: "metrics".into(),\n            title: "Metrics".into(),\n'
        "            enabled: features.metrics,\n        },"
        if m
        else ""
    )
    catalog_len = 4 if m else 3
    page_size = (
        '''
/// Resolve a requested page size against `max_page_size`.
pub fn effective_page_size(requested: &str, max_page_size: u32) -> Result<u32, String> {
    let n: i64 = requested
        .trim()
        .parse()
        .map_err(|_| format!("invalid page size: {requested:?} is not an integer"))?;
    if n < 1 {
        return Err(format!("invalid page size: {n} is below 1"));
    }
    Ok(n.min(i64::from(max_page_size)) as u32)
}
'''
        if stage >= 2
        else ""
    )
    page_tests = (
        '''
    #[test]
    fn clamps_page_size_requests() {
        assert_eq!(effective_page_size("10", 50), Ok(10));
        assert_eq!(effective_page_size("80", 50), Ok(50));
        assert!(effective_page_size("0", 50).unwrap_err().contains("page size"));
        assert!(effective_page_size("abc", 50).unwrap_err().contains("page size"));
    }
'''
        if stage >= 2
        else ""
    )
    return f'''//! Shared domain types for the polyglot showcase.
//!
//! ```
//! let ts = polyglot_core::export_typescript_types();
//! assert!(ts.contains("export interface HealthResponse"));
//! assert!(ts.contains("export interface CatalogItem"));
//! ```

pub mod ts;

use ts::TsType;

/// Raw JSON evaluated from `config/app.ncl`.
pub const RAW_APP_CONFIG_JSON: &str = include_str!("../generated/app.json");

pub const API_SCHEMA_VERSION: u32 = {schema};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureFlags {{
    pub search: bool,
    pub audit_log: bool,
    pub export: bool,{metrics_field}
}}

impl TsType for FeatureFlags {{
    const TS_NAME: &'static str = "FeatureFlags";
    const TS_FIELDS: &'static [(&'static str, &'static str)] =
        &[("search", "boolean"), ("audit_log", "boolean"), ("export", "boolean"){metrics_ts}];
}}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaginationConfig {{
    pub max_page_size: u32,
}}

impl TsType for PaginationConfig {{
    const TS_NAME: &'static str = "PaginationConfig";
    const TS_FIELDS: &'static [(&'static str, &'static str)] = &[("max_page_size", "number")];
}}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {{
    pub service_name: String,
    pub api_version: u32,
    pub port: u16,
    pub features: FeatureFlags,
    pub pagination: PaginationConfig,
}}

impl TsType for AppConfig {{
    const TS_NAME: &'static str = "AppConfig";
    const TS_FIELDS: &'static [(&'static str, &'static str)] = &[
        ("service_name", "string"),
        ("api_version", "number"),
        ("port", "number"),
        ("features", "FeatureFlags"),
        ("pagination", "PaginationConfig"),
    ];
}}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthResponse {{
    pub status: String,
    pub service_name: String,
    pub api_version: u32,
    pub schema_version: u32,
}}

impl TsType for HealthResponse {{
    const TS_NAME: &'static str = "HealthResponse";
    const TS_FIELDS: &'static [(&'static str, &'static str)] = &[
        ("status", "string"),
        ("service_name", "string"),
        ("api_version", "number"),
        ("schema_version", "number"),
    ];
}}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogItem {{
    pub id: String,
    pub title: String,
    pub enabled: bool,
}}

impl TsType for CatalogItem {{
    const TS_NAME: &'static str = "CatalogItem";
    const TS_FIELDS: &'static [(&'static str, &'static str)] = &[
        ("id", "string"),
        ("title", "string"),
        ("enabled", "boolean"),
    ];
}}

pub fn config_service_name() -> &'static str {{
    extract_json_string(RAW_APP_CONFIG_JSON, "service_name").unwrap_or("unknown")
}}

pub fn config_api_version() -> u32 {{
    extract_json_u32(RAW_APP_CONFIG_JSON, "api_version").unwrap_or(0)
}}

/// Parse the embedded configuration.
pub fn load_config() -> AppConfig {{
    let json = RAW_APP_CONFIG_JSON;
    AppConfig {{
        service_name: config_service_name().to_string(),
        api_version: config_api_version(),
        port: extract_json_u32(json, "port").unwrap_or(0) as u16,
        features: FeatureFlags {{
            search: extract_json_bool(json, "search").unwrap_or(false),
            audit_log: extract_json_bool(json, "audit_log").unwrap_or(false),
            export: extract_json_bool(json, "export").unwrap_or(false),{metrics_load}
        }},
        pagination: PaginationConfig {{
            max_page_size: extract_json_u32(json, "max_page_size").unwrap_or(0),
        }},
    }}
}}

/// Catalog items derived from feature flags, in display order.
pub fn catalog_items(features: &FeatureFlags) -> Vec<CatalogItem> {{
    vec![
        CatalogItem {{
            id: "search".into(),
            title: "Full-Text Search".into(),
            enabled: features.search,
        }},
        CatalogItem {{
            id: "audit".into(),
            title: "Audit Log".into(),
            enabled: features.audit_log,
        }},
        CatalogItem {{
            id: "export".into(),
            title: "Data Export".into(),
            enabled: features.export,
        }},{metrics_item}
    ]
}}

/// Render catalog items as a compact JSON array.
pub fn catalog_json(items: &[CatalogItem]) -> String {{
    let parts: Vec<String> = items
        .iter()
        .map(|i| {{
            format!(
                "{{{{\\"id\\":\\"{{}}\\",\\"title\\":\\"{{}}\\",\\"enabled\\":{{}}}}}}",
                i.id, i.title, i.enabled
            )
        }})
        .collect();
    format!("[{{}}]", parts.join(","))
}}
{page_size}
pub fn export_typescript_types() -> String {{
    ts::render_module(
        &[
            FeatureFlags::ts_interface(),
            PaginationConfig::ts_interface(),
            AppConfig::ts_interface(),
            HealthResponse::ts_interface(),
            CatalogItem::ts_interface(),
        ],
        API_SCHEMA_VERSION,
        &["service_name", "api_version", "port", "features", "pagination"],
    )
}}

fn value_after_key<'a>(json: &'a str, key: &str) -> Option<&'a str> {{
    let needle = format!("\\"{{key}}\\"");
    let after_key = json.split_once(&needle)?.1;
    Some(after_key.split_once(':')?.1.trim_start())
}}

fn extract_json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {{
    let rest = value_after_key(json, key)?.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}}

fn extract_json_u32(json: &str, key: &str) -> Option<u32> {{
    let digits: String = value_after_key(json, key)?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}}

fn extract_json_bool(json: &str, key: &str) -> Option<bool> {{
    let v = value_after_key(json, key)?;
    if v.starts_with("true") {{
        Some(true)
    }} else if v.starts_with("false") {{
        Some(false)
    }} else {{
        None
    }}
}}

#[cfg(test)]
mod tests {{
    use super::*;

    #[test]
    fn embeds_nickel_config() {{
        assert_eq!(config_service_name(), "anneal-polyglot-demo");
        assert_eq!(config_api_version(), {api_version});
        assert_eq!(load_config().pagination.max_page_size, 50);
    }}

    #[test]
    fn exports_all_typescript_interfaces() {{
        let ts = export_typescript_types();
        assert!(ts.contains("export interface FeatureFlags"));
        assert!(ts.contains("export interface PaginationConfig"));
        assert!(ts.contains("pagination: PaginationConfig;"));
        assert!(ts.contains("export: boolean;"));
        assert!(ts.contains("export const API_SCHEMA_VERSION = {schema};"));
    }}

    #[test]
    fn catalog_follows_feature_flags() {{
        let items = catalog_items(&load_config().features);
        assert_eq!(items.len(), {catalog_len});
        assert_eq!(items[2].id, "export");
        assert!(!items[2].enabled);
    }}
{page_tests}}}
'''


def _main(stage: int) -> str:
    page = (
        '''
    if let Some(pos) = args.iter().position(|a| a == "--page-size") {
        let requested = args.get(pos + 1).map(String::as_str).unwrap_or("");
        let config = polyglot_core::load_config();
        match polyglot_core::effective_page_size(requested, config.pagination.max_page_size) {
            Ok(effective) => {
                println!("{{\\"requested\\":{},\\"effective\\":{}}}", requested.trim(), effective);
                return;
            }
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(2);
            }
        }
    }'''
        if stage >= 2
        else ""
    )
    version = (
        '''
    if args.iter().any(|a| a == "--version") {
        println!(
            "{} api {} schema {}",
            polyglot_core::config_service_name(),
            polyglot_core::config_api_version(),
            polyglot_core::API_SCHEMA_VERSION
        );
        return;
    }'''
        if stage >= 4
        else ""
    )
    return f'''//! Minimal CLI/HTTP-payload binary representing the Rust backend service.

fn format_health_json() -> String {{
    format!(
        "{{{{\\"status\\":\\"ok\\",\\"service_name\\":\\"{{}}\\",\\"api_version\\":{{}},\\"schema_version\\":{{}}}}}}",
        polyglot_core::config_service_name(),
        polyglot_core::config_api_version(),
        polyglot_core::API_SCHEMA_VERSION,
    )
}}

fn main() {{
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--health") {{
        println!("{{}}", format_health_json());
        return;
    }}
    if args.iter().any(|a| a == "--catalog") {{
        let config = polyglot_core::load_config();
        println!("{{}}", polyglot_core::catalog_json(&polyglot_core::catalog_items(&config.features)));
        return;
    }}{page}{version}
    println!(
        "{{}} v{{}} ready (pass --health for JSON payload)",
        polyglot_core::config_service_name(),
        polyglot_core::config_api_version()
    );
}}
'''


def _cli_smoke(stage: int) -> str:
    schema = 2 if stage >= 2 else 1
    extra = ""
    if stage >= 2:
        extra += '''
#[test]
fn page_size_is_clamped_and_validated() {
    let out = run(&["--page-size", "80"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "{\\"requested\\":80,\\"effective\\":50}");
    let bad = run(&["--page-size", "0"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8(bad.stderr).unwrap().contains("page size"));
}
'''
    if stage >= 4:
        extra += '''
#[test]
fn version_line_uses_config_and_schema() {
    let out = run(&["--version"]);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        "anneal-polyglot-demo api 2 schema 2"
    );
}
'''
    return f'''use std::process::{{Command, Output}};

fn run(args: &[&str]) -> Output {{
    Command::new(env!("CARGO_BIN_EXE_api-server"))
        .args(args)
        .output()
        .expect("run api-server")
}}

#[test]
fn api_server_prints_health_payload_from_nickel_config() {{
    let out = run(&["--health"]);
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("\\"status\\":\\"ok\\""), "stdout: {{stdout}}");
    assert!(
        stdout.contains("\\"service_name\\":\\"anneal-polyglot-demo\\""),
        "stdout: {{stdout}}"
    );
    assert!(stdout.contains("\\"schema_version\\":{schema}"), "stdout: {{stdout}}");
}}

#[test]
fn catalog_lists_export_disabled() {{
    let out = run(&["--catalog"]);
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("{{\\"id\\":\\"export\\",\\"title\\":\\"Data Export\\",\\"enabled\\":false}}"));
}}

#[test]
fn ts_export_emits_typescript_interfaces() {{
    let out = Command::new(env!("CARGO_BIN_EXE_ts-export"))
        .output()
        .expect("run ts-export");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("export interface AppConfig"));
    assert!(stdout.contains("export interface PaginationConfig"));
}}
{extra}'''


def _client(stage: int) -> str:
    validation = (
        '''
  const pagination = obj.pagination as Record<string, unknown> | undefined;
  const size = pagination?.max_page_size;
  if (typeof size !== "number" || !Number.isInteger(size) || size < 1 || size > 500) {
    throw new Error(`max_page_size must be an integer from 1 to 500, got ${String(size)}`);
  }'''
        if stage >= 2
        else ""
    )
    effective = (
        '''

export function effectivePageSize(config: AppConfig, requested: number): number {
  if (!Number.isInteger(requested) || requested < 1) {
    throw new Error(`invalid page size: ${requested}`);
  }
  return Math.min(requested, config.pagination.max_page_size);
}'''
        if stage >= 2
        else ""
    )
    metrics = (
        '\n    { id: "metrics", title: "Metrics", enabled: config.features.metrics },' if stage >= 3 else ""
    )
    return f'''import type {{
  AppConfig,
  CatalogItem,
  HealthResponse,
}} from "./generated/api-types.ts";
import {{
  API_SCHEMA_VERSION,
  REQUIRED_CONFIG_KEYS,
}} from "./generated/api-types.ts";

export type {{ AppConfig, CatalogItem, HealthResponse }};
export {{ API_SCHEMA_VERSION, REQUIRED_CONFIG_KEYS }};

export function validateConfig(raw: unknown): AppConfig {{
  if (typeof raw !== "object" || raw === null) {{
    throw new Error("config must be a JSON object");
  }}
  const obj = raw as Record<string, unknown>;
  for (const key of REQUIRED_CONFIG_KEYS) {{
    if (!(key in obj)) {{
      throw new Error(`missing required config key: ${{key}}`);
    }}
  }}{validation}
  return raw as AppConfig;
}}

export function createHealthResponse(config: AppConfig): HealthResponse {{
  return {{
    status: "ok",
    service_name: config.service_name,
    api_version: config.api_version,
    schema_version: API_SCHEMA_VERSION,
  }};
}}

export function buildCatalog(config: AppConfig): CatalogItem[] {{
  return [
    {{ id: "search", title: "Full-Text Search", enabled: config.features.search }},
    {{ id: "audit", title: "Audit Log", enabled: config.features.audit_log }},
    {{ id: "export", title: "Data Export", enabled: config.features.export }},{metrics}
  ];
}}{effective}
'''


def _build_ts() -> str:
    return """import fs from "node:fs";
import path from "node:path";
import {
  API_SCHEMA_VERSION,
  buildCatalog,
  createHealthResponse,
  validateConfig,
} from "@polyglot/client";

const configPath = path.resolve("packages/app/generated/app-config.json");
const rawConfig = JSON.parse(fs.readFileSync(configPath, "utf8"));
const config = validateConfig(rawConfig);
const health = createHealthResponse(config);
const catalog = buildCatalog(config);

fs.mkdirSync("dist", { recursive: true });
fs.writeFileSync(
  "dist/manifest.json",
  JSON.stringify(
    {
      service: config.service_name,
      schemaVersion: API_SCHEMA_VERSION,
      pageSize: config.pagination.max_page_size,
      health,
      catalog,
    },
    null,
    2,
  ) + "\\n",
);
fs.writeFileSync(
  "dist/index.html",
  `<!doctype html>\\n<html><head><title>${config.service_name}</title></head>` +
    `<body><h1>${config.service_name} (v${config.api_version})</h1></body></html>\\n`,
);
"""


def _app_test(stage: int) -> str:
    api_version = 2 if stage >= 4 else 1
    count = 4 if stage >= 3 else 3
    extra = ""
    if stage >= 2:
        extra = """
test("rejects out-of-range max_page_size", () => {
  for (const bad of [0, 501, 2.5]) {
    const cfg = { ...rawConfig, pagination: { max_page_size: bad } };
    assert.throws(() => validateConfig(cfg), /max_page_size/);
  }
});

test("clamps page size requests", () => {
  const cfg = validateConfig(rawConfig);
  assert.equal(effectivePageSize(cfg, 10), 10);
  assert.equal(effectivePageSize(cfg, 80), 50);
  assert.throws(() => effectivePageSize(cfg, 0), /page size/);
});
"""
    imports = "  effectivePageSize,\n" if stage >= 2 else ""
    return f"""import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import {{
  API_SCHEMA_VERSION,
  buildCatalog,
  createHealthResponse,
{imports}  validateConfig,
}} from "@polyglot/client";

const configPath = path.resolve("packages/app/generated/app-config.json");
const rawConfig = JSON.parse(fs.readFileSync(configPath, "utf8"));

test("validates Nickel-generated app config against Rust-exported contract", () => {{
  const cfg = validateConfig(rawConfig);
  assert.equal(cfg.service_name, "anneal-polyglot-demo");
  assert.equal(cfg.api_version, {api_version});
  assert.equal(cfg.port, 8080);
  assert.equal(cfg.pagination.max_page_size, 50);
}});

test("rejects config without pagination", () => {{
  const {{ pagination: _omit, ...rest }} = rawConfig;
  assert.throws(() => validateConfig(rest));
}});

test("builds HealthResponse using Rust-exported API_SCHEMA_VERSION", () => {{
  const cfg = validateConfig(rawConfig);
  assert.deepEqual(createHealthResponse(cfg), {{
    status: "ok",
    service_name: "anneal-polyglot-demo",
    api_version: {api_version},
    schema_version: API_SCHEMA_VERSION,
  }});
}});

test("derives catalog items from Nickel feature flags", () => {{
  const items = buildCatalog(validateConfig(rawConfig));
  assert.equal(items.length, {count});
  assert.deepEqual(items[2], {{ id: "export", title: "Data Export", enabled: false }});
}});
{extra}"""


RELEASE_BUILD_S4 = '''genrule(
    name = "catalog",
    deps = ["//api:api[bin:api-server]"],
    outs = ["catalog.json"],
    cmd = "./api-server --catalog > $(OUTS)",
    deterministic = True,
)

tar_pkg(
    name = "bundle",
    deps = {
        "//api:api[bin:api-server]": "bin/api-server",
        "//web:web[build]": "share/web",
        "//config:app_config": "etc/app.json",
        "//api:ts_types": "types/api-types.ts",
        "//release:catalog": "etc/catalog.json",
    },
    out = "polyglot-release.tar.gz",
    prefix = "polyglot-release",
)

oci_image(
    name = "image",
    deps = {
        "//api:api[bin:api-server]": "usr/local/bin/api-server",
        "//web:web[build]": "srv/web",
        "//config:app_config": "etc/polyglot/app.json",
    },
    entrypoint = ["/usr/local/bin/api-server"],
    cmd = ["--health"],
    env = {"POLYGLOT_CONFIG": "/etc/polyglot/app.json"},
    workdir = "/srv/web",
    exposed_ports = ["8080/tcp"],
    labels = {"org.opencontainers.image.title": "anneal-polyglot-demo"},
    tag = "polyglot-demo:latest",
)

command_test(
    name = "smoke",
    deps = ["//release:bundle"],
    cmd = """set -eu
tar tzf polyglot-release.tar.gz > contents.txt
grep -F 'polyglot-release/bin/api-server' contents.txt > /dev/null
grep -F 'polyglot-release/etc/app.json' contents.txt > /dev/null
grep -F 'polyglot-release/etc/catalog.json' contents.txt > /dev/null
grep -F 'polyglot-release/types/api-types.ts' contents.txt > /dev/null
grep -F 'polyglot-release/share/web/manifest.json' contents.txt > /dev/null
grep -F 'polyglot-release/share/web/index.html' contents.txt > /dev/null
if grep -F '.rlib' contents.txt > /dev/null; then
  echo 'unexpected .rlib leaked into release bundle' >&2
  exit 1
fi
if grep -F 'ts-export' contents.txt > /dev/null; then
  echo 'unexpected ts-export helper leaked into release bundle' >&2
  exit 1
fi
mkdir -p unpacked
tar xzf polyglot-release.tar.gz -C unpacked
test -x unpacked/polyglot-release/bin/api-server
unpacked/polyglot-release/bin/api-server --health | grep -F '"service_name":"anneal-polyglot-demo"' > /dev/null
unpacked/polyglot-release/bin/api-server --catalog > live-catalog.json
if ! grep -Fxq -f live-catalog.json unpacked/polyglot-release/etc/catalog.json; then
  echo 'etc/catalog.json disagrees with api-server --catalog' >&2
  exit 1
fi
echo 'release bundle verified'
""",
    deterministic = True,
)
'''


def _native_release_patch(text: str) -> str:
    return text.replace(
        'install -m 0644 web/packages/client/generated/api-types.ts "$pkg/types/api-types.ts"\n',
        'install -m 0644 web/packages/client/generated/api-types.ts "$pkg/types/api-types.ts"\n'
        'api/target/debug/api-server --catalog > "$pkg/etc/catalog.json"\n',
    )


def _native_smoke_patch(text: str) -> str:
    text = text.replace("for member in bin/api-server etc/app.json ", "for member in bin/api-server etc/app.json etc/catalog.json ")
    return text.replace(
        "echo 'release bundle verified'\n",
        "unpacked/polyglot-release/bin/api-server --catalog > live-catalog.json\n"
        "cmp live-catalog.json unpacked/polyglot-release/etc/catalog.json\n"
        "echo 'release bundle verified'\n",
    )


def files(stage: int, arm: str, current: dict[str, str] | None = None) -> dict[str, str]:
    """Files of a correct solution after `stage`. `current` supplies arm tool files for patching."""
    if stage < 1 or stage > 4:
        raise ValueError(stage)
    out = {
        "config/schema.ncl": _schema(stage),
        "config/app.ncl": _app(stage),
        "api/crates/core/src/lib.rs": _lib(stage),
        "api/crates/server/src/main.rs": _main(stage),
        "api/crates/server/tests/cli_smoke.rs": _cli_smoke(stage),
        "web/packages/client/index.ts": _client(stage),
        "web/packages/app/src/build.ts": _build_ts(),
        "web/packages/app/src/app.test.ts": _app_test(stage),
    }
    if stage >= 4:
        if arm == "anneal":
            out["release/BUILD"] = RELEASE_BUILD_S4
        else:
            current = current or {}
            out["tools/release.sh"] = _native_release_patch(current["tools/release.sh"])
            out["tools/smoke.sh"] = _native_smoke_patch(current["tools/smoke.sh"])
    return out
