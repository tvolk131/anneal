//! Tauri IPC contract models anchored to upstream `tauri-apps/tauri`
//! `examples/api/src-tauri/src/cmd.rs` (tag `tauri-v2.13.1`, commit `e8a798648533`).
//!
//! Every public IPC struct derives `serde::{Serialize, Deserialize}` and
//! `ts_rs::TS` so `export-ts` emits TypeScript declarations directly from the
//! Rust definitions.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use ts_rs::TS;

/// Upstream `RequestBody` payload accepted by `perform_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RequestBody {
    pub id: i32,
    pub name: String,
}

/// Upstream `LogScope` capability rule evaluated by `log_operation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LogScope {
    pub event: String,
}

/// Upstream `ApiResponse` returned by `perform_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ApiResponse {
    pub message: String,
}

/// Upstream `AssetMedia` manifest returned by `asset_media`.
///
/// Upstream stores `PathBuf` / `&'static str` entries which serialize as JSON
/// strings across Tauri's IPC bridge; `String` preserves the exact JSON wire
/// shape without linking Tauri's platform runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AssetMedia {
    pub files: Option<BTreeMap<String, String>>,
    pub out_of_scope: String,
}

/// Arguments object passed to `invoke("log_operation", args)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LogOperationArgs {
    pub event: String,
    pub payload: Option<String>,
}

/// Arguments object passed to `invoke("perform_request", args)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PerformRequestArgs {
    pub endpoint: String,
    pub body: RequestBody,
}

/// Arguments object passed to `invoke("asset_media", args)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AssetMediaArgs {
    pub download: bool,
}

/// Structured command error surfaced over the headless IPC dispatcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CommandError {
    pub code: String,
    pub detail: String,
}

impl RequestBody {
    /// Representative valid value used by `export-ts` to derive runtime
    /// JSON field checks from the single Rust struct definition.
    pub fn contract_sample() -> Self {
        Self {
            id: 1,
            name: "sample".to_owned(),
        }
    }
}

impl ApiResponse {
    /// Representative valid response value for runtime contract schema emission.
    pub fn contract_sample() -> Self {
        Self {
            message: "message response".to_owned(),
        }
    }
}
