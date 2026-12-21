//! Minimal stdio JSON-RPC shell exposing Honey harness commands to headless callers.
//!
//! This is the architectural bridge that lets Honey be driven the way mainstream
//! harnesses (ACP / OpenHands SDK) are driven: over stdin/stdout with newline-
//! delimited JSON-RPC, instead of exclusively through Tauri webview IPC.
//!
//! Protocol:
//!   - Each inbound request is one JSON object per line (Content-Length framing
//!     is intentionally omitted for v0; newline-delimited is enough for a prototype).
//!   - Each outbound response is one JSON object per line.
//!   - Requests:  `{"jsonrpc":"2.0","id":<number>,"method":"<name>","params":{...}}`
//!   - Responses: `{"jsonrpc":"2.0","id":<number>,"result":<any>}` or
//!     `{"jsonrpc":"2.0","id":<number>,"error":{"code":<int>,"message":<str>}}`
//!
//! Supported methods (v0):
//!   - `initialize` -> `{"protocol":"honey-stdio/0","capabilities":[...]}`
//!   - `honey_foundation_info` -> delegates to [`crate::honey::foundation_info`]
//!   - `honey_list_adapters` -> delegates to [`crate::honey::list_adapters_summary`]
//!   - `honey_lock_region_by_hwnd` -> OSWorld-style deterministic pin: accepts
//!     `{hwnd: <hwnd>, rect: {x,y,width,height}}`, resolves the window directly
//!     (skip hit-test), then calls `confirm_region_lock_with_window`. This is the
//!     headless equivalent of the Tauri command
//!     `honey_confirm_logical_region_selection` with `target_hwnd` set.
//!
//! This shell is intentionally tiny: it proves the protocol seam exists and works
//! against the real [`HoneyState`], without re-implementing 44 Tauri commands.
//! Once the seam is accepted, additional commands can be added by matching on
//! `method` and calling the same pure functions the Tauri commands call.

use std::io::{BufRead, Write};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::honey::{HoneyError, HoneyState};

const PROTOCOL: &str = "honey-stdio/0";

#[derive(Debug, Deserialize)]
struct RpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    id: serde_json::Value,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct RpcResponse {
    jsonrpc: &'static str,
    id: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcResponse {
    fn ok(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }
    fn err(id: serde_json::Value, code: i64, message: String) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError { code, message }),
        }
    }
}

/// Runs the stdio read-eval-print loop until stdin closes.
///
/// This is intentionally blocking and synchronous: it is the entry point for a
/// detached headless process. Callers that want async should spawn this on its
/// own thread.
pub fn run_stdio_loop(state: Arc<HoneyState>) -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) if l.trim().is_empty() => continue,
            Ok(l) => l,
            Err(e) => return Err(e),
        };

        let resp = match serde_json::from_str::<RpcRequest>(&line) {
            Ok(req) => dispatch(&state, &req),
            Err(e) => {
                RpcResponse::err(serde_json::Value::Null, -32700, format!("parse error: {e}"))
            }
        };

        serde_json::to_writer(&mut handle, &resp)?;
        handle.write_all(b"\n")?;
        handle.flush()?;
    }
    Ok(())
}

fn dispatch(state: &Arc<HoneyState>, req: &RpcRequest) -> RpcResponse {
    match req.method.as_str() {
        "initialize" => RpcResponse::ok(
            req.id.clone(),
            serde_json::json!({
                "protocol": PROTOCOL,
                "capabilities": [
                    "honey_foundation_info",
                    "honey_list_adapters",
                    "honey_lock_region_by_hwnd",
                    "honey_clear_region_lock",
                    "honey_sidecar_health",
                    "honey_list_software",
                    "honey_get_software_coverage_stats",
                ],
            }),
        ),
        "honey_foundation_info" => match state.foundation_info_serde() {
            Ok(v) => RpcResponse::ok(req.id.clone(), v),
            Err(e) => RpcResponse::err(req.id.clone(), -32000, e.to_string()),
        },
        "honey_list_adapters" => match state.list_adapters_serde() {
            Ok(v) => RpcResponse::ok(req.id.clone(), v),
            Err(e) => RpcResponse::err(req.id.clone(), -32000, e.to_string()),
        },
        "honey_lock_region_by_hwnd" => match lock_region_by_hwnd(state, &req.params) {
            Ok(v) => RpcResponse::ok(req.id.clone(), v),
            Err(e) => RpcResponse::err(req.id.clone(), -32000, e.to_string()),
        },
        "honey_clear_region_lock" => match state.clear_region_lock() {
            Ok(()) => RpcResponse::ok(req.id.clone(), serde_json::json!({"cleared": true})),
            Err(e) => RpcResponse::err(req.id.clone(), -32000, e.to_string()),
        },
        "honey_sidecar_health" => match state.sidecar().probe_health() {
            Ok(report) => serde_json::to_value(&report)
                .map(|v| RpcResponse::ok(req.id.clone(), v))
                .unwrap_or_else(|e| {
                    RpcResponse::err(
                        req.id.clone(),
                        -32000,
                        format!("sidecar health serialize failed: {e}"),
                    )
                }),
            Err(e) => RpcResponse::err(req.id.clone(), -32000, e.to_string()),
        },
        "honey_list_software" => match state.assets().list_software() {
            Ok(list) => serde_json::to_value(&list)
                .map(|v| RpcResponse::ok(req.id.clone(), v))
                .unwrap_or_else(|e| {
                    RpcResponse::err(
                        req.id.clone(),
                        -32000,
                        format!("list_software serialize failed: {e}"),
                    )
                }),
            Err(e) => RpcResponse::err(req.id.clone(), -32000, e.to_string()),
        },
        "honey_get_software_coverage_stats" => {
            let software_id = req
                .params
                .get("softwareId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    HoneyError::InvalidInput("params.softwareId (string) is required".to_owned())
                });
            match software_id {
                Ok(id) => match state.assets().get_software_coverage_stats(id) {
                    Ok(stats) => serde_json::to_value(&stats)
                        .map(|v| RpcResponse::ok(req.id.clone(), v))
                        .unwrap_or_else(|e| {
                            RpcResponse::err(
                                req.id.clone(),
                                -32000,
                                format!("coverage_stats serialize failed: {e}"),
                            )
                        }),
                    Err(e) => RpcResponse::err(req.id.clone(), -32000, e.to_string()),
                },
                Err(e) => RpcResponse::err(req.id.clone(), -32000, e.to_string()),
            }
        }
        other => RpcResponse::err(req.id.clone(), -32601, format!("method not found: {other}")),
    }
}

/// Parses `{hwnd, rect}` and runs the OSWorld-style deterministic pin chain:
///   hwnd -> WindowSnapshot (with self-pid / pid==0 / minimized / invalid-bounds refusals)
///        -> ScreenRect -> confirm_region_lock_with_window -> ActiveRegionLock
///
/// This is the headless equivalent of the Tauri command
/// `honey_confirm_logical_region_selection(selection, Some(target_hwnd))`, minus the
/// Tauri webview adapter (CSS->physical conversion, picker overlay close).
fn lock_region_by_hwnd(
    state: &Arc<HoneyState>,
    params: &serde_json::Value,
) -> Result<serde_json::Value, HoneyError> {
    use crate::honey::region::ScreenRect;
    use crate::honey::region_picker::resolve_external_target_window;

    let hwnd: u64 = params
        .get("hwnd")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| HoneyError::InvalidInput("params.hwnd (u64) is required".to_owned()))?;
    let rect_v = params
        .get("rect")
        .ok_or_else(|| HoneyError::InvalidInput("params.rect is required".to_owned()))?;
    // Accept both camelCase (ScreenRect's own serde convention) and snake_case.
    let rect: ScreenRect = serde_json::from_value(rect_v.clone()).map_err(|e| {
        HoneyError::InvalidInput(format!(
            "params.rect must be ScreenRect {{x,y,width,height}}: {e}"
        ))
    })?;
    if !rect.is_valid() {
        return Err(HoneyError::InvalidInput(format!(
            "rect invalid: width/height must be positive (got {rect:?})"
        )));
    }

    // Reuse the single canonical external-target resolver so the self-pid /
    // pid==0 / minimized / invalid-bounds refusals live in exactly one place.
    let window =
        resolve_external_target_window(state.window_inspector().as_ref(), None, Some(hwnd), None)?;
    let lock = state.confirm_region_lock_with_window(rect, &window)?;
    serde_json::to_value(&lock)
        .map_err(|e| HoneyError::Internal(format!("region lock serialize failed: {e}")))
}

impl HoneyState {
    /// SERDE-friendly wrapper around `foundation_info` for the stdio shell.
    fn foundation_info_serde(&self) -> Result<serde_json::Value, HoneyError> {
        let info = self.foundation_info();
        serde_json::to_value(&info)
            .map_err(|e| HoneyError::Internal(format!("foundation_info serialize failed: {e}")))
    }

    /// SERDE-friendly wrapper around the adapters summary for the stdio shell.
    fn list_adapters_serde(&self) -> Result<serde_json::Value, HoneyError> {
        let summary = self.adapters().list_adapters()?;
        serde_json::to_value(&summary)
            .map_err(|e| HoneyError::Internal(format!("adapters summary serialize failed: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::error::FixedClock;

    fn test_state() -> Arc<HoneyState> {
        let dir = std::env::temp_dir().join(format!("honey-stdio-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let state = HoneyState::in_memory(dir, clock).expect("build in-memory state");
        Arc::new(state)
    }

    #[test]
    fn stdio_dispatch_initialize_returns_protocol_capabilities() {
        let state = test_state();
        let req: RpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
                .expect("valid request");
        let resp = dispatch(&state, &req);
        let result = resp.result.expect("initialize returns result");
        assert_eq!(result["protocol"], PROTOCOL);
        assert!(result["capabilities"].is_array());
    }

    #[test]
    fn stdio_dispatch_unknown_method_returns_method_not_found() {
        let state = test_state();
        let req: RpcRequest = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":2,"method":"does_not_exist","params":{}}"#,
        )
        .expect("valid request");
        let resp = dispatch(&state, &req);
        let err = resp.error.expect("unknown method returns error");
        assert_eq!(err.code, -32601);
    }

    #[test]
    fn stdio_dispatch_foundation_info_returns_real_payload() {
        let state = test_state();
        let req: RpcRequest = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":3,"method":"honey_foundation_info","params":{}}"#,
        )
        .expect("valid request");
        let resp = dispatch(&state, &req);
        let result = resp.result.expect("foundation_info returns result");
        assert!(
            !result.is_null(),
            "foundation_info should return non-null payload"
        );
    }

    #[test]
    fn stdio_lock_region_missing_hwnd_returns_invalid_input() {
        let state = test_state();
        // No hwnd, no rect — should fail InvalidInput, not panic.
        let req: RpcRequest = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":4,"method":"honey_lock_region_by_hwnd","params":{}}"#,
        )
        .expect("valid request");
        let resp = dispatch(&state, &req);
        let err = resp.error.expect("missing params returns error");
        assert_eq!(err.code, -32000);
        assert!(
            err.message.contains("hwnd") || err.message.contains("rect"),
            "error should name the missing field, got: {}",
            err.message
        );
    }

    #[test]
    fn stdio_lock_region_hwnd_zero_returns_window_lost() {
        // hwnd=0 must be refused by resolve_external_target_window (hard rule).
        // This proves the stdio shell inherits the same safety invariant as the
        // Tauri command path.
        let state = test_state();
        let req: RpcRequest = serde_json::from_str(concat!(
            r#"{"jsonrpc":"2.0","id":5,"method":"honey_lock_region_by_hwnd","params":{"#,
            r#""hwnd":0,"rect":{"x":0,"y":0,"width":100,"height":100}}}"#,
        ))
        .expect("valid request");
        let resp = dispatch(&state, &req);
        let err = resp.error.expect("hwnd=0 returns error");
        assert_eq!(err.code, -32000);
        assert!(
            err.message.to_lowercase().contains("non-zero")
                || err.message.to_lowercase().contains("window"),
            "hwnd=0 should be refused by resolver, got: {}",
            err.message
        );
    }
}
