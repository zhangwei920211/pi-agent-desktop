use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use image::GenericImageView;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::honey::error::{Clock, HoneyError, HoneyResult};
use crate::honey::sidecar::{SidecarManager, EXPECTED_MCP_PROTOCOL_VERSION};

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Minimum fallback bounding-box tolerance (px) used when UIA returns `untrusted_source`.
pub const MIN_UNTRUSTED_BOUNDS_TOLERANCE_PX: f64 = 12.0;

/// Physical pixel bounding rectangle `[x, y, width, height]` in virtual screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CropRegion {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Target descriptor sent to `cua-driver` (`kind = "window"`, `pid`, `window_id`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub struct CuaActionTarget {
    pub kind: String,
    pub pid: u32,
    pub window_id: u64,
}

impl CuaActionTarget {
    pub fn window(pid: u32, window_id: u64) -> Self {
        Self {
            kind: "window".to_owned(),
            pid,
            window_id,
        }
    }
}

/// Disk-backed screenshot evidence receipt following the `ObservationPack` contract (zero Base64).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPack {
    pub capture_id: String,
    pub session_id: String,
    pub file_path: String,
    pub sha256: String,
    pub width: u32,
    pub height: u32,
    pub cropped_to_region: bool,
    pub captured_at_ms: i64,
}

/// Conservative `verify_state` predicate verdict mirroring `cua-driver-contract`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Satisfied,
    Unsatisfied,
    Unknown,
}

/// Structured unknown reason returned by `cua-driver` `verify_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    InvalidPredicate,
    UnsupportedPredicate,
    UntrustedSource,
    MultiMatch,
    TargetMissing,
    ObservationUnavailable,
    StabilityUnproven,
}

/// Individual predicate verdict inside `verify_state` output.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PredicateOutcome {
    pub index: u64,
    pub status: VerificationStatus,
    #[serde(default)]
    pub unknown_reason: Option<UnknownReason>,
    #[serde(default)]
    pub observed_json: Option<String>,
}

/// Wire output structure returned by `cua-driver` `verify_state`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VerifyStateOutput {
    pub status: VerificationStatus,
    pub stable: bool,
    pub elapsed_ms: u64,
    pub samples: u64,
    pub predicates: Vec<PredicateOutcome>,
}

/// Conservative evaluation result of `verify_state` + `untrusted_source` fallback logic.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct VerificationEvaluation {
    pub verified: bool,
    pub used_bounds_fallback: bool,
    pub untrusted_source_detected: bool,
    pub summary: String,
}

/// Extracted `cua-driver` `tools/call` transport port for live stdio MCP or deterministic unit mocks.
pub trait CuaRpcTransport: Send + Sync {
    // Only the desktop router can authorize a focus transfer. Never forward
    // it as an unchecked tool call to a standalone sidecar.
    fn bring_to_front(&self, _target: &CuaActionTarget) -> HoneyResult<()> {
        Err(HoneyError::WindowLost("focus handoff unavailable".into()))
    }

    fn bind_capture(&self, _window: CropRegion, _allowed: CropRegion) -> HoneyResult<()> {
        Ok(())
    }
    fn pin_engine(&self, _engine: &str) -> HoneyResult<()> {
        Ok(())
    }
    fn send_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> HoneyResult<serde_json::Value>;
}

struct RpcJob {
    method: String,
    params: serde_json::Value,
    reply_tx: std::sync::mpsc::Sender<HoneyResult<serde_json::Value>>,
}

/// Bounded stdio MCP JSON-RPC 2.0 transport connected to a spawned `cua-driver` sidecar.
pub struct StdioCuaTransport {
    tx: mpsc::Sender<RpcJob>,
    next_id: AtomicU64,
    owner: SidecarManager,
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
}

impl StdioCuaTransport {
    /// Spawns `cua-driver.exe` cleanly via [`SidecarManager`], negotiates MCP `initialize`,
    /// and dispatches subsequent JSON-RPC calls over a bounded channel (`capacity = 32`).
    pub fn spawn(sidecar: &SidecarManager) -> HoneyResult<Self> {
        let resolution = sidecar.resolve_binary()?;
        let mut cmd = Command::new(&resolution.driver_exe);
        cmd.args(["mcp", "--direct"]);
        Self::launch(
            cmd,
            sidecar.clone(),
            super::sidecar::EXPECTED_MCP_SERVER_NAME,
        )
    }

    pub(super) fn launch(
        mut cmd: Command,
        sidecar: SidecarManager,
        expected: &'static str,
    ) -> HoneyResult<Self> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|err| {
            HoneyError::SidecarUnavailable(format!("failed to start desktop engine: {err}"))
        })?;

        #[cfg(windows)]
        let job = super::input_arbiter::contain(&mut child)?;
        let mut stdin = child.stdin.take().ok_or_else(|| {
            HoneyError::SidecarUnavailable("cua-driver child missing piped stdin".to_owned())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            HoneyError::SidecarUnavailable("cua-driver child missing piped stdout".to_owned())
        })?;

        sidecar.register_child(child)?;
        let sidecar_cleanup = sidecar.clone();

        let (tx, mut rx) = mpsc::channel::<RpcJob>(32);
        std::thread::Builder::new()
            .name("honey-cua-stdio".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut rpc_id = 1_u64;

                let init_params = serde_json::json!({
                    "protocolVersion": EXPECTED_MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "honey-desktop",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                });
                let init_res = write_and_wait_jsonrpc(
                    &mut stdin,
                    &mut reader,
                    rpc_id,
                    "initialize",
                    &init_params,
                )
                .and_then(|info| {
                    let server = &info["serverInfo"];
                    if server["name"] != expected
                        || (expected == "agent-desktop" && server["version"] != "1.4.1")
                    {
                        return Err(HoneyError::ContractMismatch(format!(
                            "unexpected {expected} MCP server identity"
                        )));
                    }
                    Ok(info)
                });
                rpc_id = rpc_id.saturating_add(1);

                if init_res.is_ok() {
                    let notif = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/initialized",
                        "params": {}
                    });
                    if let Ok(line) = serde_json::to_string(&notif) {
                        let _ = writeln!(stdin, "{line}");
                        let _ = stdin.flush();
                    }
                }

                if let Err(init_err) = init_res {
                    if let Some(job) = rx.blocking_recv() {
                        let _ = job.reply_tx.send(Err(init_err));
                    }
                    let _ = sidecar_cleanup.shutdown_all();
                    return;
                }

                while let Some(job) = rx.blocking_recv() {
                    let id = rpc_id;
                    rpc_id = rpc_id.saturating_add(1);
                    let outcome = write_and_wait_jsonrpc(
                        &mut stdin,
                        &mut reader,
                        id,
                        &job.method,
                        &job.params,
                    );
                    let is_io_err = matches!(outcome, Err(HoneyError::SidecarUnavailable(_)));
                    let _ = job.reply_tx.send(outcome);
                    if is_io_err {
                        break;
                    }
                }
                let _ = sidecar_cleanup.shutdown_all();
            })
            .map_err(|err| {
                HoneyError::Internal(format!("failed to start cua stdio worker thread: {err}"))
            })?;

        Ok(Self {
            tx,
            next_id: AtomicU64::new(2),
            owner: sidecar,
            #[cfg(windows)]
            _job: job,
        })
    }
}

impl Drop for StdioCuaTransport {
    fn drop(&mut self) {
        let _ = self.owner.shutdown_all();
    }
}

impl CuaRpcTransport for StdioCuaTransport {
    fn send_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> HoneyResult<serde_json::Value> {
        let _seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let timeout = if method == "tools/list"
            || params
                .get("name")
                .and_then(|v| v.as_str())
                .is_some_and(|n| n == "get_window_state")
        {
            std::time::Duration::from_secs(15)
        } else {
            std::time::Duration::from_secs(8)
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let job = RpcJob {
            method: method.to_owned(),
            params,
            reply_tx,
        };
        self.tx.try_send(job).map_err(|err| {
            HoneyError::SidecarUnavailable(format!(
                "cua stdio request queue saturated or closed: {err}"
            ))
        })?;
        reply_rx.recv_timeout(timeout).map_err(|err| {
            HoneyError::SidecarUnavailable(format!(
                "cua stdio RPC `{method}` timed out or channel closed after {}s: {err}",
                timeout.as_secs()
            ))
        })?
    }
}

fn write_and_wait_jsonrpc(
    stdin: &mut std::process::ChildStdin,
    reader: &mut BufReader<std::process::ChildStdout>,
    id: u64,
    method: &str,
    params: &serde_json::Value,
) -> HoneyResult<serde_json::Value> {
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    });
    let line = serde_json::to_string(&payload)
        .map_err(|err| HoneyError::Internal(format!("failed to encode json-rpc request: {err}")))?;
    writeln!(stdin, "{line}").map_err(|err| {
        HoneyError::SidecarUnavailable(format!("cua-driver stdin write failed: {err}"))
    })?;
    stdin.flush().map_err(|err| {
        HoneyError::SidecarUnavailable(format!("cua-driver stdin flush failed: {err}"))
    })?;

    let mut raw_line = String::new();
    loop {
        raw_line.clear();
        let n = reader.read_line(&mut raw_line).map_err(|err| {
            HoneyError::SidecarUnavailable(format!("cua-driver stdout read failed: {err}"))
        })?;
        if n == 0 {
            return Err(HoneyError::SidecarUnavailable(
                "cua-driver closed stdout unexpectedly".to_owned(),
            ));
        }
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| {
            HoneyError::Internal(format!("invalid JSON-RPC response from cua-driver: {err}"))
        })?;

        let msg_id = msg.get("id").and_then(|v| v.as_u64());
        if msg_id != Some(id) {
            continue;
        }

        if let Some(err_obj) = msg.get("error") {
            let err_msg = err_obj
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown cua-driver RPC error");
            return Err(HoneyError::SidecarUnavailable(format!(
                "cua-driver RPC error on `{method}`: {err_msg}"
            )));
        }

        return Ok(msg
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null));
    }
}

/// High-level `cua-driver` gateway enforcing consistent `session` IDs, disk captures, and safe verification.
#[derive(Clone)]
pub struct CuaGateway {
    transport: Arc<dyn CuaRpcTransport>,
    captures_dir: PathBuf,
    clock: Arc<dyn Clock>,
}

impl CuaGateway {
    pub fn new(
        transport: Arc<dyn CuaRpcTransport>,
        captures_dir: PathBuf,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            transport,
            captures_dir,
            clock,
        }
    }

    pub fn pin_engine(&self, engine: &str) -> HoneyResult<()> {
        self.transport.pin_engine(engine)
    }

    pub(super) fn bring_to_front(
        &self,
        target: &CuaActionTarget,
        window: CropRegion,
        allowed: CropRegion,
    ) -> HoneyResult<()> {
        self.transport.bind_capture(window, allowed)?;
        self.transport.bring_to_front(target)
    }

    pub fn captures_dir(&self) -> &Path {
        &self.captures_dir
    }

    pub fn call_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> HoneyResult<serde_json::Value> {
        let raw_result = self.transport.send_request(
            "tools/call",
            serde_json::json!({
                "name": tool_name,
                "arguments": arguments
            }),
        )?;

        extract_mcp_tool_payload(tool_name, raw_result)
    }

    /// Lists currently open desktop windows via `cua-driver` `list_windows`.
    pub fn list_windows(
        &self,
        pid: Option<u32>,
        on_screen_only: Option<bool>,
    ) -> HoneyResult<serde_json::Value> {
        let mut args = serde_json::Map::new();
        if let Some(pid) = pid {
            args.insert("pid".to_owned(), serde_json::json!(pid));
        }
        if let Some(on_screen_only) = on_screen_only {
            args.insert(
                "on_screen_only".to_owned(),
                serde_json::Value::Bool(on_screen_only),
            );
        }
        self.call_tool("list_windows", serde_json::Value::Object(args))
    }

    /// Lists running and installed desktop/UWP applications via `cua-driver` `list_apps`.
    pub fn list_apps(&self) -> HoneyResult<serde_json::Value> {
        self.call_tool("list_apps", serde_json::json!({}))
    }

    /// Captures window UIA/screenshot directly to disk via `include_screenshot: false` + `screenshot_out_file`.
    pub fn get_window_state(
        &self,
        session_id: &str,
        pid: u32,
        window_id: u64,
        max_elements: u32,
        screenshot_out_file: Option<&Path>,
    ) -> HoneyResult<serde_json::Value> {
        let mut args = serde_json::json!({
            "pid": pid,
            "window_id": window_id,
            "session": session_id,
            "include_accessibility_tree": true,
            "include_screenshot": false,
            "tree_format": "elements",
            "max_elements": max_elements
        });
        if let Some(out) = screenshot_out_file {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if let Some(obj) = args.as_object_mut() {
                obj.insert(
                    "screenshot_out_file".to_owned(),
                    serde_json::Value::String(out.to_string_lossy().into_owned()),
                );
            }
        }
        self.call_tool("get_window_state", args)
    }

    /// Captures the target window to disk and produces a region-cropped [`ObservationPack`] (no Base64).
    pub fn capture_region_observation(
        &self,
        session_id: &str,
        pid: u32,
        window_id: u64,
        window_bounds: CropRegion,
        allowed_rect: CropRegion,
        label: &str,
    ) -> HoneyResult<ObservationPack> {
        std::fs::create_dir_all(&self.captures_dir)?;
        let capture_id = format!("{label}-{}", uuid::Uuid::new_v4());
        let raw_path = self.captures_dir.join(format!("{capture_id}-raw.png"));
        let cropped_path = self.captures_dir.join(format!("{capture_id}.png"));

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(raw_path.clone());
        self.transport.bind_capture(window_bounds, allowed_rect)?;
        let state_output =
            self.get_window_state(session_id, pid, window_id, 250, Some(&raw_path))?;

        let disk_source = state_output
            .get("screenshot_file_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| raw_path.clone());

        if disk_source != raw_path || !disk_source.is_file() {
            return Err(HoneyError::SidecarUnavailable(format!(
                "cua-driver get_window_state did not materialize screenshot file at {}",
                disk_source.display()
            )));
        }

        crop_png_to_region(
            &disk_source,
            if state_output["honey_region_only"] == true {
                allowed_rect
            } else {
                window_bounds
            },
            allowed_rect,
            &cropped_path,
            &capture_id,
            session_id,
            self.clock.as_ref(),
        )
    }

    pub fn click(
        &self,
        session_id: &str,
        target: &CuaActionTarget,
        x: i32,
        y: i32,
        button: &str,
        count: u32,
    ) -> HoneyResult<serde_json::Value> {
        self.call_tool(
            "click",
            serde_json::json!({
                "target": target,
                "x": x,
                "y": y,
                "delivery_mode": "foreground",
                "session": session_id,
                "button": button,
                "count": count
            }),
        )
    }

    pub fn click_element(
        &self,
        session_id: &str,
        target: &CuaActionTarget,
        element_token: &str,
    ) -> HoneyResult<serde_json::Value> {
        self.call_tool(
            "click",
            serde_json::json!({
                "target": target,
                "element_token": element_token,
                "delivery_mode": "foreground",
                "session": session_id
            }),
        )
    }

    pub fn drag(
        &self,
        session_id: &str,
        target: &CuaActionTarget,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    ) -> HoneyResult<serde_json::Value> {
        self.call_tool(
            "drag",
            serde_json::json!({
                "target": target,
                "from_x": from_x,
                "from_y": from_y,
                "to_x": to_x,
                "to_y": to_y,
                "session": session_id
            }),
        )
    }

    pub fn scroll(
        &self,
        session_id: &str,
        target: &CuaActionTarget,
        x: i32,
        y: i32,
        direction: &str,
        amount: u32,
    ) -> HoneyResult<serde_json::Value> {
        self.call_tool(
            "scroll",
            serde_json::json!({
                "target": target,
                "x": x,
                "y": y,
                "direction": direction,
                "amount": amount,
                "delivery_mode": "foreground",
                "session": session_id
            }),
        )
    }

    pub fn type_text(
        &self,
        session_id: &str,
        target: &CuaActionTarget,
        text: &str,
    ) -> HoneyResult<serde_json::Value> {
        self.call_tool(
            "type_text",
            serde_json::json!({
                "target": target,
                "text": text,
                "session": session_id
            }),
        )
    }

    pub fn hotkey(
        &self,
        session_id: &str,
        target: &CuaActionTarget,
        keys: &[String],
    ) -> HoneyResult<serde_json::Value> {
        self.call_tool(
            "hotkey",
            serde_json::json!({
                "target": target,
                "keys": keys,
                "session": session_id
            }),
        )
    }

    /// Runs `verify_state` conservatively: `unknown` (especially `untrusted_source`) never counts
    /// as success and triggers a `window.bounds` fallback check with `tolerance_px >= 12.0`.
    pub fn verify_state_conservative(
        &self,
        session_id: &str,
        pid: u32,
        window_id: u64,
        expect: Vec<serde_json::Value>,
        expected_window_bounds: CropRegion,
        requested_tolerance_px: f64,
    ) -> HoneyResult<VerificationEvaluation> {
        let initial_raw = self.call_tool(
            "verify_state",
            serde_json::json!({
                "pid": pid,
                "window_id": window_id,
                "session": session_id,
                "expect": expect,
                "timeout_ms": 1500,
                "stable_samples": 1,
                "include_screenshot": false
            }),
        )?;
        let initial: VerifyStateOutput = serde_json::from_value(initial_raw).map_err(|err| {
            HoneyError::Internal(format!("invalid verify_state response payload: {err}"))
        })?;

        match initial.status {
            VerificationStatus::Satisfied => Ok(VerificationEvaluation {
                verified: true,
                used_bounds_fallback: false,
                untrusted_source_detected: false,
                summary: format!("verify_state satisfied in {} samples", initial.samples),
            }),
            VerificationStatus::Unsatisfied => Ok(VerificationEvaluation {
                verified: false,
                used_bounds_fallback: false,
                untrusted_source_detected: false,
                summary: "verify_state reported unsatisfied".to_owned(),
            }),
            VerificationStatus::Unknown => {
                let has_untrusted = initial
                    .predicates
                    .iter()
                    .any(|p| p.unknown_reason == Some(UnknownReason::UntrustedSource));
                if !has_untrusted {
                    return Ok(VerificationEvaluation {
                        verified: false,
                        used_bounds_fallback: false,
                        untrusted_source_detected: false,
                        summary: "verify_state returned unknown without untrusted_source; conservatively rejected".to_owned(),
                    });
                }

                let tolerance = requested_tolerance_px.max(MIN_UNTRUSTED_BOUNDS_TOLERANCE_PX);
                let fallback_expect = vec![serde_json::json!({
                    "window": {
                        "exists": true,
                        "bounds": {
                            "x": expected_window_bounds.x,
                            "y": expected_window_bounds.y,
                            "width": expected_window_bounds.width,
                            "height": expected_window_bounds.height,
                            "tolerance_px": tolerance
                        }
                    }
                })];
                let fallback_raw = self.call_tool(
                    "verify_state",
                    serde_json::json!({
                        "pid": pid,
                        "window_id": window_id,
                        "session": session_id,
                        "expect": fallback_expect,
                        "timeout_ms": 1000,
                        "stable_samples": 1,
                        "include_screenshot": false
                    }),
                )?;
                let fallback: VerifyStateOutput =
                    serde_json::from_value(fallback_raw).map_err(|err| {
                        HoneyError::Internal(format!(
                            "invalid verify_state fallback payload: {err}"
                        ))
                    })?;

                let fallback_ok = fallback.status == VerificationStatus::Satisfied;
                Ok(VerificationEvaluation {
                    verified: fallback_ok,
                    used_bounds_fallback: true,
                    untrusted_source_detected: true,
                    summary: if fallback_ok {
                        format!(
                            "element source untrusted; conservative window.bounds fallback (tolerance {tolerance}px) satisfied"
                        )
                    } else {
                        format!(
                            "element source untrusted and window.bounds fallback failed ({:?})",
                            fallback.status
                        )
                    },
                })
            }
        }
    }
}

pub(super) fn extract_mcp_tool_payload(
    tool_name: &str,
    result: serde_json::Value,
) -> HoneyResult<serde_json::Value> {
    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let payload = if let Some(structured) = result.get("structuredContent") {
        structured.clone()
    } else if let Some(text) = result
        .get("content")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(|v| v.as_str())
    {
        serde_json::from_str::<serde_json::Value>(text)
            .unwrap_or_else(|_| serde_json::Value::String(text.to_owned()))
    } else {
        result
    };

    if is_error {
        return Err(HoneyError::ToolFailed(format!(
            "cua-driver tool `{tool_name}` failed: {payload}"
        )));
    }
    Ok(payload)
}

/// Crops a disk window screenshot PNG strictly to the intersection with `allowed_rect`, writes
/// the cropped PNG to `out_png`, and emits an [`ObservationPack`] (file path + SHA-256).
pub fn crop_png_to_region(
    source_png: &Path,
    window_bounds: CropRegion,
    allowed_rect: CropRegion,
    out_png: &Path,
    capture_id: &str,
    session_id: &str,
    clock: &dyn Clock,
) -> HoneyResult<ObservationPack> {
    let img = image::open(source_png).map_err(|err| {
        HoneyError::Io(format!(
            "failed to decode screenshot PNG {}: {err}",
            source_png.display()
        ))
    })?;
    let (img_w, img_h) = img.dimensions();

    let win_right = window_bounds
        .x
        .saturating_add(i32::try_from(window_bounds.width).unwrap_or(i32::MAX));
    let win_bottom = window_bounds
        .y
        .saturating_add(i32::try_from(window_bounds.height).unwrap_or(i32::MAX));
    let rect_right = allowed_rect
        .x
        .saturating_add(i32::try_from(allowed_rect.width).unwrap_or(i32::MAX));
    let rect_bottom = allowed_rect
        .y
        .saturating_add(i32::try_from(allowed_rect.height).unwrap_or(i32::MAX));

    let ix1 = window_bounds.x.max(allowed_rect.x);
    let iy1 = window_bounds.y.max(allowed_rect.y);
    let ix2 = win_right.min(rect_right);
    let iy2 = win_bottom.min(rect_bottom);

    if ix2 <= ix1 || iy2 <= iy1 {
        return Err(HoneyError::OutOfRegion(
            "allowed_rect does not overlap captured window bounds".to_owned(),
        ));
    }

    let sx = f64::from(img_w) / f64::from(window_bounds.width);
    let sy = f64::from(img_h) / f64::from(window_bounds.height);
    let rel_x = (f64::from(ix1 - window_bounds.x) * sx).ceil() as u32;
    let rel_y = (f64::from(iy1 - window_bounds.y) * sy).ceil() as u32;
    let desired_w = ((f64::from(ix2 - window_bounds.x) * sx).floor() as u32).saturating_sub(rel_x);
    let desired_h = ((f64::from(iy2 - window_bounds.y) * sy).floor() as u32).saturating_sub(rel_y);
    if desired_w == 0 || desired_h == 0 {
        return Err(HoneyError::OutOfRegion("empty scaled crop".into()));
    }

    if rel_x >= img_w || rel_y >= img_h {
        return Err(HoneyError::OutOfRegion(
            "crop origin falls outside captured PNG dimensions".to_owned(),
        ));
    }
    let crop_w = desired_w.min(img_w - rel_x).max(1);
    let crop_h = desired_h.min(img_h - rel_y).max(1);

    if let Some(parent) = out_png.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let cropped = img.crop_imm(rel_x, rel_y, crop_w, crop_h);
    cropped.save(out_png).map_err(|err| {
        HoneyError::Io(format!(
            "failed to save cropped PNG {}: {err}",
            out_png.display()
        ))
    })?;

    let bytes = std::fs::read(out_png)?;
    let sha256 = sha256_hex(&bytes);

    Ok(ObservationPack {
        capture_id: capture_id.to_owned(),
        session_id: session_id.to_owned(),
        file_path: out_png.to_string_lossy().into_owned(),
        sha256,
        width: crop_w,
        height: crop_h,
        cropped_to_region: true,
        captured_at_ms: clock.now_unix_ms(),
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use image::{ImageBuffer, Rgba};

    use super::*;
    use crate::honey::error::FixedClock;

    #[derive(Clone)]
    struct RecordedCall {
        method: String,
        params: serde_json::Value,
    }

    type RpcHandler =
        Box<dyn Fn(&str, &serde_json::Value) -> HoneyResult<serde_json::Value> + Send + Sync>;

    struct ScriptedTransport {
        calls: Mutex<Vec<RecordedCall>>,
        handler: RpcHandler,
    }

    impl ScriptedTransport {
        fn new<F>(handler: F) -> Self
        where
            F: Fn(&str, &serde_json::Value) -> HoneyResult<serde_json::Value>
                + Send
                + Sync
                + 'static,
        {
            Self {
                calls: Mutex::new(Vec::new()),
                handler: Box::new(handler),
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().expect("lock calls").clone()
        }
    }

    impl CuaRpcTransport for ScriptedTransport {
        fn send_request(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> HoneyResult<serde_json::Value> {
            self.calls.lock().expect("lock calls").push(RecordedCall {
                method: method.to_owned(),
                params: params.clone(),
            });
            (self.handler)(method, &params)
        }
    }

    #[test]
    fn consistent_session_id_and_disk_observation_pack_never_emit_base64() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_555));

        let transport = Arc::new(ScriptedTransport::new(|method, params| {
            assert_eq!(method, "tools/call");
            let name = params["name"].as_str().expect("tool name");
            let args = &params["arguments"];
            match name {
                "get_window_state" => {
                    assert_eq!(args["include_screenshot"], serde_json::json!(false));
                    assert_eq!(args["tree_format"], serde_json::json!("elements"));
                    let out = args["screenshot_out_file"]
                        .as_str()
                        .expect("screenshot_out_file");
                    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
                        ImageBuffer::from_pixel(400, 300, Rgba([12, 34, 56, 255]));
                    img.save(out).expect("write mock raw png");
                    Ok(serde_json::json!({
                        "structuredContent": {
                            "screenshot_file_path": out,
                            "elements_complete": true
                        }
                    }))
                }
                "click" => Ok(serde_json::json!({
                    "structuredContent": { "clicked": true }
                })),
                other => panic!("unexpected tool call: {other}"),
            }
        }));

        let gateway = CuaGateway::new(
            Arc::clone(&transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            clock,
        );

        let pack = gateway
            .capture_region_observation(
                "sess-honey-42",
                1234,
                0xABCD,
                CropRegion {
                    x: 100,
                    y: 100,
                    width: 400,
                    height: 300,
                },
                CropRegion {
                    x: 150,
                    y: 140,
                    width: 120,
                    height: 80,
                },
                "pre",
            )
            .expect("capture observation");

        assert_eq!(pack.session_id, "sess-honey-42");
        assert_eq!(pack.width, 120);
        assert_eq!(pack.height, 80);
        assert!(pack.cropped_to_region);
        assert!(Path::new(&pack.file_path).is_file());
        assert_eq!(
            std::fs::read_dir(gateway.captures_dir())
                .expect("captures")
                .count(),
            1
        );
        assert_eq!(pack.sha256.len(), 64);

        let encoded = serde_json::to_string(&pack).expect("serialize pack");
        assert!(!encoded.contains("data:image") && !encoded.contains("base64"));

        let target = CuaActionTarget::window(1234, 0xABCD);
        gateway
            .click("sess-honey-42", &target, 180, 170, "left", 1)
            .expect("click");

        let calls = transport.calls();
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(call.method, "tools/call");
            assert_eq!(call.params["arguments"]["session"], "sess-honey-42");
        }
    }

    #[test]
    fn untrusted_source_triggers_conservative_bounds_fallback_with_at_least_12px_tolerance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_001_000));

        let call_index = Arc::new(AtomicU64::new(0));
        let idx_clone = Arc::clone(&call_index);
        let transport = Arc::new(ScriptedTransport::new(move |_method, params| {
            let n = idx_clone.fetch_add(1, Ordering::SeqCst);
            let args = &params["arguments"];
            assert_eq!(args["session"], "sess-verify");
            assert_eq!(args["include_screenshot"], serde_json::json!(false));

            if n == 0 {
                Ok(serde_json::json!({
                    "structuredContent": {
                        "status": "unknown",
                        "stable": false,
                        "elapsed_ms": 120,
                        "samples": 1,
                        "predicates": [{
                            "index": 0,
                            "status": "unknown",
                            "unknown_reason": "untrusted_source",
                            "observed_json": null
                        }]
                    }
                }))
            } else {
                let tol = args["expect"][0]["window"]["bounds"]["tolerance_px"]
                    .as_f64()
                    .expect("tolerance_px");
                assert!(tol >= MIN_UNTRUSTED_BOUNDS_TOLERANCE_PX);
                let win_ok = args["expect"][0]["window"]["exists"] == serde_json::json!(true);
                assert!(win_ok);
                Ok(serde_json::json!({
                    "structuredContent": {
                        "status": if n == 1 { "satisfied" } else { "unsatisfied" },
                        "stable": n == 1,
                        "elapsed_ms": 80,
                        "samples": 1,
                        "predicates": [{
                            "index": 0,
                            "status": if n == 1 { "satisfied" } else { "unsatisfied" },
                            "unknown_reason": null,
                            "observed_json": "{}"
                        }]
                    }
                }))
            }
        }));

        let gateway = CuaGateway::new(
            Arc::clone(&transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            clock,
        );

        let eval = gateway
            .verify_state_conservative(
                "sess-verify",
                4444,
                999,
                vec![serde_json::json!({
                    "element": { "selector": { "label_contains": "Save" }, "exists": true }
                })],
                CropRegion {
                    x: 10,
                    y: 20,
                    width: 800,
                    height: 600,
                },
                4.0,
            )
            .expect("verify fallback satisfied");

        assert!(eval.verified);
        assert!(eval.untrusted_source_detected);
        assert!(eval.used_bounds_fallback);

        // Even a non-untrusted Unknown must NOT falsely pass.
        let strict_reject = Arc::new(ScriptedTransport::new(|_, _| {
            Ok(serde_json::json!({
                "structuredContent": {
                    "status": "unknown",
                    "stable": false,
                    "elapsed_ms": 50,
                    "samples": 1,
                    "predicates": [{
                        "index": 0,
                        "status": "unknown",
                        "unknown_reason": "observation_unavailable",
                        "observed_json": null
                    }]
                }
            }))
        }));
        let strict_gw = CuaGateway::new(
            strict_reject,
            dir.path().join("captures2"),
            Arc::new(FixedClock::new(1)),
        );
        let rejected = strict_gw
            .verify_state_conservative(
                "sess-verify",
                4444,
                999,
                vec![serde_json::json!({ "window": { "exists": true } })],
                CropRegion {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                12.0,
            )
            .expect("unknown rejects cleanly");
        assert!(!rejected.verified);
        assert!(!rejected.used_bounds_fallback);
    }

    #[test]
    #[ignore = "requires live cua-driver binary; run with --ignored"]
    fn live_cua_driver_mcp_smoke_probe_and_list_windows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sidecar = SidecarManager::from_app_paths(None);
        let _resolution = sidecar
            .resolve_binary()
            .expect("resolve live cua-driver binary for ignored smoke test");

        let health = sidecar.probe_health().expect("probe live cua-driver");
        assert!(health.available && health.contract_matched);

        let transport = StdioCuaTransport::spawn(&sidecar).expect("spawn cua-driver mcp --direct");
        let gateway = CuaGateway::new(
            Arc::new(transport),
            dir.path().join("captures"),
            Arc::new(FixedClock::new(1_700_000_002_000)),
        );
        let result = gateway
            .call_tool("list_windows", serde_json::json!({}))
            .expect("live list_windows via stdio MCP");
        assert!(
            result.get("windows").is_some(),
            "expected windows array in list_windows output: {result:?}"
        );
        let terminated = sidecar.shutdown_all().expect("shutdown cua-driver sidecar");
        assert!(terminated >= 1);
    }
}
