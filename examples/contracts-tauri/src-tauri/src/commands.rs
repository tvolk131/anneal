//! Headless implementations of the upstream Tauri `examples/api` commands.
//!
//! These mirror the command semantics (`CommandScope` allow/deny checks in
//! `log_operation`, `perform_request`, and `asset_media`) without linking
//! WebKit/WRY or opening a GUI window.

use crate::contract::{
    ApiResponse, AssetMedia, AssetMediaArgs, CommandError, LogOperationArgs, LogScope,
    PerformRequestArgs, RequestBody,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// Pure-Rust mirror of `tauri::ipc::CommandScope<LogScope>`.
#[derive(Debug, Clone, Default)]
pub struct ScopePolicy {
    pub allows: Vec<LogScope>,
    pub denies: Vec<LogScope>,
}

impl ScopePolicy {
    pub fn default_api_scope() -> Self {
        Self {
            allows: vec![
                LogScope {
                    event: "tauri-click".to_owned(),
                },
                LogScope {
                    event: "asset-refresh".to_owned(),
                },
            ],
            denies: vec![LogScope {
                event: "denied-event".to_owned(),
            }],
        }
    }
}

/// Mirrors upstream `#[command] pub fn log_operation`.
pub fn log_operation(
    event: String,
    payload: Option<String>,
    scope: &ScopePolicy,
) -> Result<(), &'static str> {
    if scope.denies.iter().any(|s| s.event == event) {
        Err("denied")
    } else if !scope.allows.iter().any(|s| s.event == event) {
        Err("not allowed")
    } else {
        let _audit_line = format_audit_entry(&event, payload.as_deref());
        Ok(())
    }
}

/// Internal helper — editing this implementation body does not alter any
/// exported TypeScript contract types.
fn format_audit_entry(event: &str, payload: Option<&str>) -> String {
    match payload {
        Some(text) => format!("[audit] {event}: {text}"),
        None => format!("[audit] {event}: <empty>"),
    }
}

/// Mirrors upstream `#[command] pub fn perform_request`.
pub fn perform_request(endpoint: String, body: RequestBody) -> ApiResponse {
    let _summary = format!("{endpoint} #{} ({})", body.id, body.name);
    ApiResponse {
        message: "message response".to_owned(),
    }
}

/// Mirrors upstream `#[command] pub async fn asset_media` against a virtual
/// cache root (no network fetches or host filesystem writes).
pub fn asset_media(cache_root: &str, download: bool) -> Result<AssetMedia, String> {
    const MEDIA_NAMES: &[&str] = &["image.jpg", "video.mp4", "video.webm", "audio.mp3"];
    let files = if download {
        let mut map = BTreeMap::new();
        for name in MEDIA_NAMES {
            map.insert((*name).to_owned(), format!("{cache_root}/asset-view/{name}"));
        }
        Some(map)
    } else {
        None
    };

    Ok(AssetMedia {
        files,
        out_of_scope: format!("{cache_root}/not-in-the-asset-scope.txt"),
    })
}

/// Headless JSON IPC dispatcher exercising the same command names and
/// `serde_json` wire format as Tauri's `invoke()` bridge.
pub fn dispatch_invoke(
    cmd: &str,
    raw_args: Value,
    scope: &ScopePolicy,
) -> Result<Value, CommandError> {
    match cmd {
        "log_operation" => {
            let args: LogOperationArgs = serde_json::from_value(raw_args).map_err(|e| {
                CommandError {
                    code: "invalid_args".to_owned(),
                    detail: e.to_string(),
                }
            })?;
            log_operation(args.event, args.payload, scope).map_err(|reason| CommandError {
                code: "scope_rejected".to_owned(),
                detail: reason.to_owned(),
            })?;
            Ok(Value::Null)
        }
        "perform_request" => {
            let args: PerformRequestArgs = serde_json::from_value(raw_args).map_err(|e| {
                CommandError {
                    code: "invalid_args".to_owned(),
                    detail: e.to_string(),
                }
            })?;
            let resp = perform_request(args.endpoint, args.body);
            serde_json::to_value(resp).map_err(|e| CommandError {
                code: "encode_failed".to_owned(),
                detail: e.to_string(),
            })
        }
        "asset_media" => {
            let args: AssetMediaArgs = serde_json::from_value(raw_args).map_err(|e| {
                CommandError {
                    code: "invalid_args".to_owned(),
                    detail: e.to_string(),
                }
            })?;
            let media = asset_media("/virtual-cache", args.download).map_err(|detail| {
                CommandError {
                    code: "asset_error".to_owned(),
                    detail,
                }
            })?;
            serde_json::to_value(media).map_err(|e| CommandError {
                code: "encode_failed".to_owned(),
                detail: e.to_string(),
            })
        }
        other => Err(CommandError {
            code: "unknown_command".to_owned(),
            detail: format!("unknown command: {other}"),
        }),
    }
}
