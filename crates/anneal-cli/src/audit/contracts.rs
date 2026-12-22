//! Static hints only. A generator dependency says nothing about coverage,
//! which artifacts it produces, or which consumers should receive them.
use super::scan::{read_bounded_text, WorkspaceScan, MAX_MANIFEST_BYTES};
use super::{Basis, Finding, Severity};
use std::path::Path;

pub(super) fn manifest(name: &str) -> bool {
    matches!(
        name,
        "Cargo.toml"
            | "pyproject.toml"
            | "package.json"
            | "Chart.yaml"
            | "buf.gen.yaml"
            | "buf.gen.yml"
            | "schema.prisma"
            | "sqlc.yaml"
            | "sqlc.yml"
    )
}

const PROTO: (&str, &str) = ("Protobuf", "Check wire compatibility with a released schema and exercise old and new readers against each other's messages.");
const DATABASE: (&str, &str) = ("Database schema", "Apply migrations to a scratch database, regenerate bindings and run application queries against it.");
const WASM: (&str, &str) = ("WebAssembly", "Route the module and JavaScript bindings together into the frontend build and test the bundled exports.");
const NATIVE: (&str, &str) = ("Python native extension", "Build a wheel, install it into a clean environment and import the extension outside the checkout.");
const MOBILE: (&str, &str) = ("UniFFI", "Generate bindings and the native library from the same Rust revision and check each supported consumer.");
const TAURI: (&str, &str) = (
    "Tauri commands",
    "Generate command bindings from the Rust API and type-check the frontend against them.",
);
const GRAPHQL: (&str, &str) = ("GraphQL", "Validate operations and their shared fragments against the schema before checking generated client types.");
const DEPLOY: (&str, &str) = ("Helm chart", "Render manifests locally for each values file and validate application settings without contacting a cluster.");

pub(super) fn inspect(root: &Path, scan: &WorkspaceScan, findings: &mut Vec<Finding>) {
    for file in &scan.contract_files {
        let Some(text) = read_bounded_text(root, file, MAX_MANIFEST_BYTES + 1)
            .filter(|s| s.len() <= MAX_MANIFEST_BYTES)
        else {
            continue;
        };
        let mut hint = |(kind, suggestion): (&str, &str), signal: &str| {
            findings.push(Finding {
                code: "contract_integration",
                basis: Basis::Heuristic,
                severity: Severity::Info,
                subject: file.clone(),
                summary: format!("{kind} integration to review in `{file}`"),
                evidence: vec![signal.to_owned()],
                suggestion: suggestion.to_owned(),
            });
        };
        let key = |name: &str| {
            text.lines()
                .any(|s| s.starts_with(name) && s[name.len()..].starts_with(':'))
        };
        match Path::new(file)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
        {
            "Cargo.toml" => {
                let Ok(doc) = toml::from_str::<toml::Table>(&text) else {
                    continue;
                };
                let has = |section: &str, name: &str| {
                    doc.get(section).and_then(|t| t.get(name)).is_some()
                };
                if has("dependencies", "tauri-specta") {
                    hint(TAURI, "tauri-specta dependency");
                }
                if has("dependencies", "uniffi") || has("build-dependencies", "uniffi") {
                    hint(MOBILE, "uniffi dependency");
                }
                if has("dependencies", "wasm-bindgen")
                    && doc
                        .get("lib")
                        .and_then(|lib| lib.get("crate-type"))
                        .and_then(toml::Value::as_array)
                        .is_some_and(|items| items.iter().any(|v| v.as_str() == Some("cdylib")))
                {
                    hint(WASM, "cdylib with wasm-bindgen dependency");
                }
                if ["prost-build", "tonic-build", "tonic-prost-build"]
                    .iter()
                    .any(|name| has("build-dependencies", name))
                {
                    hint(PROTO, "Prost or Tonic build dependency");
                }
            }
            "pyproject.toml" => {
                let Ok(doc) = toml::from_str::<toml::Table>(&text) else {
                    continue;
                };
                if doc
                    .get("build-system")
                    .and_then(|t| t.get("build-backend"))
                    .and_then(toml::Value::as_str)
                    == Some("maturin")
                {
                    hint(NATIVE, "maturin build backend");
                }
            }
            "package.json" => {
                let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let has = |name: &str| {
                    ["dependencies", "devDependencies"].iter().any(|section| {
                        doc.get(section)
                            .and_then(|s| s.get(name))
                            .is_some_and(|v| v.is_string())
                    })
                };
                if has("@graphql-codegen/cli") || has("relay-compiler") {
                    hint(GRAPHQL, "GraphQL client generator dependency");
                }
                if has("vite-plugin-wasm") || has("vite-plugin-wasm-pack") {
                    hint(WASM, "Vite WebAssembly plugin dependency");
                }
                if has("prisma") && has("@prisma/client") {
                    hint(DATABASE, "Prisma generator and client dependencies");
                }
            }
            "Chart.yaml" if key("apiVersion") && key("name") && key("version") => {
                hint(DEPLOY, "Helm chart metadata")
            }
            "buf.gen.yaml" | "buf.gen.yml" if key("plugins") => {
                hint(PROTO, "Buf generation plugins")
            }
            "sqlc.yaml" | "sqlc.yml" if key("sql") => hint(DATABASE, "sqlc configuration"),
            "schema.prisma"
                if text
                    .lines()
                    .any(|line| line.trim_start().starts_with("generator ")) =>
            {
                hint(DATABASE, "Prisma generator block")
            }
            _ => {}
        }
    }
}
