use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::honey::adapters::{
    resolve_executable_candidate, validate_adapter_config, AdapterConfig, AdapterKind,
    AdapterRegistry,
};
use crate::honey::error::{Clock, HoneyError, HoneyResult};

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum consecutive channel failures/timeouts permitted before tripping the circuit breaker.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Strictly audited whitelist of native plugin/COM bridge operations permitted through M2.
pub const ALLOWED_BRIDGE_OPERATIONS: &[&str] = &[
    "acad_export_layer_table",
    "acad_draw_polyline_batch",
    "office_export_pdf",
    "office_read_sheet_summary",
];

/// Exclusive execution channel operating on a target software window (`SPEC-M2` Section 2).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Cua,
    EcosystemBridge,
}

impl std::fmt::Display for ChannelKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cua => f.write_str("cua"),
            Self::EcosystemBridge => f.write_str("ecosystem_bridge"),
        }
    }
}

/// Shared Single-Writer Mutex coordinator preventing concurrent CUA and COM/AutoLISP mutation.
#[derive(Clone, Default)]
pub struct ChannelCoordinator {
    active: Arc<Mutex<HashMap<String, ChannelKind>>>,
}

impl ChannelCoordinator {
    pub fn new() -> Self {
        Self {
            active: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn try_acquire(&self, target_key: &str, channel: ChannelKind) -> HoneyResult<ChannelLease> {
        let key = target_key.trim().to_owned();
        if key.is_empty() {
            return Err(HoneyError::InvalidInput(
                "channel lock target_key must not be blank".to_owned(),
            ));
        }

        let mut guard = self.active.lock().map_err(|err| {
            HoneyError::Internal(format!("channel coordinator mutex poisoned: {err}"))
        })?;
        if let Some(holder) = guard.get(&key) {
            return Err(HoneyError::ChannelConflict(format!(
                "target `{key}` is currently locked by `{holder}`; concurrent `{channel}` access rejected"
            )));
        }
        guard.insert(key.clone(), channel);
        Ok(ChannelLease {
            active: Arc::clone(&self.active),
            target_key: key,
            channel,
        })
    }

    pub fn active_channel(&self, target_key: &str) -> HoneyResult<Option<ChannelKind>> {
        let guard = self.active.lock().map_err(|err| {
            HoneyError::Internal(format!("channel coordinator mutex poisoned: {err}"))
        })?;
        Ok(guard.get(target_key.trim()).copied())
    }
}

/// RAII lease releasing a per-target Single-Writer Lock on drop.
#[derive(Debug)]
pub struct ChannelLease {
    active: Arc<Mutex<HashMap<String, ChannelKind>>>,
    target_key: String,
    channel: ChannelKind,
}

impl ChannelLease {
    pub fn target_key(&self) -> &str {
        &self.target_key
    }

    pub fn channel(&self) -> ChannelKind {
        self.channel
    }
}

impl Drop for ChannelLease {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.active.lock() {
            guard.remove(&self.target_key);
        }
    }
}

/// Per-target consecutive-failure circuit breaker halting execution on the 3rd failure (`SPEC-M2` 2).
const DEFAULT_BREAKER_COOLDOWN_MS: i64 = 30_000;
const DEFAULT_BREAKER_PROBE_TIMEOUT_MS: i64 = 30_000;
const ECOSYSTEM_BRIDGE_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy)]
enum CircuitState {
    Closed {
        failures: u32,
    },
    Open {
        opened_at_ms: i64,
        failures: u32,
    },
    HalfOpen {
        probe_started_at_ms: i64,
        failures: u32,
    },
}

impl CircuitState {
    fn failures(self) -> u32 {
        match self {
            Self::Closed { failures }
            | Self::Open { failures, .. }
            | Self::HalfOpen { failures, .. } => failures,
        }
    }
}

/// Per-target consecutive-failure circuit breaker (`MAX_CONSECUTIVE_FAILURES = 3`) with cooldown,
/// single-flight half-open probe, and probe timeout returning to Open (`R11`).
#[derive(Clone)]
pub struct CircuitBreaker {
    failures: Arc<Mutex<HashMap<(String, ChannelKind), CircuitState>>>,
    clock: Arc<dyn Clock>,
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new()
    }
}

impl CircuitBreaker {
    pub fn new() -> Self {
        Self::with_clock(crate::honey::error::SystemClock::arc())
    }

    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            failures: Arc::new(Mutex::new(HashMap::new())),
            clock,
        }
    }

    pub fn check_available(&self, target_key: &str, channel: ChannelKind) -> HoneyResult<()> {
        let now_ms = self.clock.now_unix_ms();
        self.check_available_at(target_key, channel, now_ms)
    }

    pub fn check_available_at(
        &self,
        target_key: &str,
        channel: ChannelKind,
        now_ms: i64,
    ) -> HoneyResult<()> {
        let mut guard = self.failures.lock().map_err(|err| {
            HoneyError::Internal(format!("circuit breaker mutex poisoned: {err}"))
        })?;
        let key = (target_key.trim().to_owned(), channel);
        let Some(entry) = guard.get_mut(&key) else {
            return Ok(());
        };
        match *entry {
            CircuitState::Closed { .. } => Ok(()),
            CircuitState::Open {
                opened_at_ms,
                failures,
            } => {
                if now_ms.saturating_sub(opened_at_ms) >= DEFAULT_BREAKER_COOLDOWN_MS {
                    // Half-open: allow exactly one probe; timeout or failure re-opens immediately.
                    *entry = CircuitState::HalfOpen {
                        probe_started_at_ms: now_ms,
                        failures,
                    };
                    return Ok(());
                }
                Err(HoneyError::CircuitOpen(format!(
                    "channel `{channel}` tripped after {failures} consecutive failures on `{target_key}`; wait for cooldown or reset"
                )))
            }
            CircuitState::HalfOpen {
                probe_started_at_ms,
                failures,
            } => {
                if now_ms.saturating_sub(probe_started_at_ms) >= DEFAULT_BREAKER_PROBE_TIMEOUT_MS {
                    *entry = CircuitState::Open {
                        opened_at_ms: now_ms,
                        failures,
                    };
                    return Err(HoneyError::CircuitOpen(format!(
                        "channel `{channel}` half-open probe timed out on `{target_key}`; circuit re-opened"
                    )));
                }
                Err(HoneyError::CircuitOpen(format!(
                    "channel `{channel}` half-open probe already in progress on `{target_key}`"
                )))
            }
        }
    }

    pub fn record_failure(&self, target_key: &str, channel: ChannelKind) -> u32 {
        let now_ms = self.clock.now_unix_ms();
        self.record_failure_at(target_key, channel, now_ms)
    }

    pub fn record_failure_at(&self, target_key: &str, channel: ChannelKind, now_ms: i64) -> u32 {
        match self.failures.lock() {
            Ok(mut guard) => {
                let entry = guard
                    .entry((target_key.trim().to_owned(), channel))
                    .or_insert(CircuitState::Closed { failures: 0 });
                let next_failures = entry.failures().saturating_add(1);
                if matches!(*entry, CircuitState::Closed { .. })
                    && next_failures < MAX_CONSECUTIVE_FAILURES
                {
                    *entry = CircuitState::Closed {
                        failures: next_failures,
                    };
                } else {
                    *entry = CircuitState::Open {
                        opened_at_ms: now_ms,
                        failures: next_failures,
                    };
                }
                next_failures
            }
            Err(_) => MAX_CONSECUTIVE_FAILURES,
        }
    }

    pub fn record_success(&self, target_key: &str, channel: ChannelKind) {
        if let Ok(mut guard) = self.failures.lock() {
            guard.remove(&(target_key.trim().to_owned(), channel));
        }
    }

    pub fn reset(&self, target_key: &str, channel: Option<ChannelKind>) {
        if let Ok(mut guard) = self.failures.lock() {
            let trimmed = target_key.trim();
            match channel {
                Some(ch) => {
                    guard.remove(&(trimmed.to_owned(), ch));
                }
                None => {
                    guard.retain(|(k, _), _| k != trimmed);
                }
            }
        }
    }

    pub fn consecutive_failures(&self, target_key: &str, channel: ChannelKind) -> u32 {
        self.failures
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .get(&(target_key.trim().to_owned(), channel))
                    .map(|e| e.failures())
            })
            .unwrap_or(0)
    }
}

/// Pre-handoff check verifying no blocking modal popup obstructs the target window.
pub trait ModalCheckPort: Send + Sync {
    fn has_blocking_modal(&self, hwnd: u64) -> HoneyResult<bool>;
}

/// Production Win32 modal-popup detector (`GetWindow(GW_ENABLEDPOPUP)`).
#[derive(Debug, Default)]
pub struct Win32ModalCheck;

impl Win32ModalCheck {
    pub fn arc() -> Arc<dyn ModalCheckPort> {
        Arc::new(Self)
    }
}

impl ModalCheckPort for Win32ModalCheck {
    fn has_blocking_modal(&self, hwnd: u64) -> HoneyResult<bool> {
        #[cfg(windows)]
        {
            use std::ffi::c_void;
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{GetWindow, IsWindow, GW_ENABLEDPOPUP};

            if hwnd == 0 {
                return Ok(false);
            }
            let h = HWND(hwnd as usize as *mut c_void);
            // SAFETY: Validates `h` via `IsWindow` before querying `GetWindow(GW_ENABLEDPOPUP)`.
            unsafe {
                if !IsWindow(Some(h)).as_bool() {
                    return Err(HoneyError::WindowLost(format!(
                        "target window hwnd={hwnd} no longer exists"
                    )));
                }
                if let Ok(popup) = GetWindow(h, GW_ENABLEDPOPUP) {
                    return Ok(!popup.0.is_null() && popup != h);
                }
            }
            Ok(false)
        }
        #[cfg(not(windows))]
        {
            let _ = hwnd;
            Ok(false)
        }
    }
}

/// IPC payload for whitelisted closed-source native plugin/COM bridge invocation (`SPEC-M2` 3.3).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EcosystemBridgeRequest {
    pub adapter_id: String,
    pub target_hwnd: u64,
    pub operation: String,
    pub params_json: String,
    pub user_audited: bool,
}

/// Result receipt returned after audited `EcosystemBridge` execution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EcosystemBridgeReceipt {
    pub adapter_id: String,
    pub operation: String,
    pub target_hwnd: u64,
    pub output_json: String,
    pub completed_at_ms: i64,
}

/// Port decoupling native COM/AutoLISP bridge execution from OS binaries for deterministic tests.
pub trait EcosystemBridgePort: Send + Sync {
    fn execute(
        &self,
        adapter: &AdapterConfig,
        request: &EcosystemBridgeRequest,
    ) -> HoneyResult<String>;
}

/// Production bridge executor spawning registered `EcosystemBridge` processes safely without shells.
#[derive(Debug, Default, Clone)]
pub struct ProcessEcosystemBridgeExecutor {
    resource_dir: Option<PathBuf>,
}

impl ProcessEcosystemBridgeExecutor {
    pub fn arc() -> Arc<dyn EcosystemBridgePort> {
        Self::with_resource_dir(None)
    }

    pub fn with_resource_dir(resource_dir: Option<PathBuf>) -> Arc<dyn EcosystemBridgePort> {
        Arc::new(Self { resource_dir })
    }
}

fn is_wsh_or_cli_flag(arg: &str) -> bool {
    if let Some(rest) = arg.strip_prefix("//") {
        return !rest.is_empty() && !rest.contains('/') && !rest.contains('\\');
    }
    arg.starts_with('-') && !arg.contains('/') && !arg.contains('\\')
}

fn is_cscript_executable(executable: &str, resolved_bin: &Path) -> bool {
    let by_name = Path::new(executable)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cscript"));
    let by_bin = resolved_bin
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cscript"));
    by_name || by_bin
}

fn resolve_com_scripts_root(resource_dir: Option<&Path>, adapter_id: &str) -> HoneyResult<PathBuf> {
    let candidate = match resource_dir {
        Some(dir) => {
            let packaged_com = dir.join("resources").join("com");
            let direct_com = dir.join("com");
            if packaged_com.is_dir() {
                packaged_com
            } else if direct_com.is_dir() {
                direct_com
            } else if !cfg!(feature = "custom-protocol") {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("resources")
                    .join("com")
            } else {
                return Err(HoneyError::AdapterUnavailable(format!(
                    "EcosystemBridge `{adapter_id}` resource directory `{}` does not contain `resources/com`",
                    dir.display()
                )));
            }
        }
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("com"),
    };

    dunce::canonicalize(&candidate).map_err(|err| {
        HoneyError::AdapterUnavailable(format!(
            "EcosystemBridge `{adapter_id}` COM scripts root `{}` unavailable: {err}",
            candidate.display()
        ))
    })
}

/// Validates and resolves `resources/com/<script>.js` arguments deterministically against
/// `resource_dir` (packaged) or `CARGO_MANIFEST_DIR/resources/com` (dev), rejecting `..` traversal
/// and any path outside `resources/com`.
pub(crate) fn resolve_bridge_args(
    resource_dir: Option<&Path>,
    adapter_id: &str,
    args: &[String],
) -> HoneyResult<Vec<String>> {
    let mut resolved = Vec::with_capacity(args.len());
    let mut cached_root: Option<PathBuf> = None;

    for raw_arg in args {
        if raw_arg.contains('\0') {
            return Err(HoneyError::AdapterDenied(format!(
                "EcosystemBridge `{adapter_id}` arg contains NUL byte"
            )));
        }
        if raw_arg.split(['/', '\\']).any(|seg| seg == "..") {
            return Err(HoneyError::AdapterDenied(format!(
                "EcosystemBridge `{adapter_id}` arg `{raw_arg}` contains forbidden `..` traversal"
            )));
        }
        if is_wsh_or_cli_flag(raw_arg) {
            resolved.push(raw_arg.clone());
            continue;
        }

        let is_drive_prefixed = raw_arg.as_bytes().get(1) == Some(&b':');
        if Path::new(raw_arg).is_absolute()
            || raw_arg.starts_with('/')
            || raw_arg.starts_with('\\')
            || is_drive_prefixed
        {
            return Err(HoneyError::AdapterDenied(format!(
                "EcosystemBridge `{adapter_id}` script path `{raw_arg}` must be relative inside `resources/com/`"
            )));
        }

        let normalized = raw_arg.replace('\\', "/");
        let trimmed = normalized.strip_prefix("./").unwrap_or(&normalized);
        let Some(rel_subpath) = trimmed.strip_prefix("resources/com/") else {
            return Err(HoneyError::AdapterDenied(format!(
                "EcosystemBridge `{adapter_id}` arg `{raw_arg}` is outside `resources/com/`"
            )));
        };

        if rel_subpath.is_empty() || rel_subpath.contains(':') {
            return Err(HoneyError::AdapterDenied(format!(
                "EcosystemBridge `{adapter_id}` script path `{raw_arg}` is invalid"
            )));
        }
        let segments: Vec<&str> = rel_subpath.split('/').collect();
        if segments
            .iter()
            .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
        {
            return Err(HoneyError::AdapterDenied(format!(
                "EcosystemBridge `{adapter_id}` script path `{raw_arg}` contains invalid segment"
            )));
        }

        let com_root = match &cached_root {
            Some(root) => root.clone(),
            None => {
                let root = resolve_com_scripts_root(resource_dir, adapter_id)?;
                cached_root = Some(root.clone());
                root
            }
        };

        let mut candidate = com_root.clone();
        for seg in segments {
            candidate.push(seg);
        }
        let canonical_candidate = dunce::canonicalize(&candidate).map_err(|err| {
            HoneyError::AdapterUnavailable(format!(
                "EcosystemBridge `{adapter_id}` script `{raw_arg}` not found at `{}`: {err}",
                candidate.display()
            ))
        })?;
        if !canonical_candidate.starts_with(&com_root) {
            return Err(HoneyError::AdapterDenied(format!(
                "EcosystemBridge `{adapter_id}` script `{raw_arg}` resolves outside `resources/com/`"
            )));
        }
        if !canonical_candidate.is_file() {
            return Err(HoneyError::AdapterUnavailable(format!(
                "EcosystemBridge `{adapter_id}` script `{raw_arg}` is not a file"
            )));
        }

        resolved.push(canonical_candidate.to_string_lossy().into_owned());
    }

    Ok(resolved)
}

// WSH stdin uses the Windows code page. JSON escapes preserve UTF-16 units
// including surrogate pairs without changing the JSON structure.
fn wsh_json(input: &str) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(input.len());
    for unit in input.encode_utf16() {
        if unit <= 127 {
            result.push(unit as u8 as char);
        } else {
            let _ = write!(result, "\\u{unit:04x}");
        }
    }
    result
}

fn drain_bridge_pipe(
    pipe: impl Read + Send + 'static,
) -> std::thread::JoinHandle<HoneyResult<Vec<u8>>> {
    std::thread::spawn(move || {
        const LIMIT: u64 = 16 * 1024 * 1024;
        let mut bytes = Vec::new();
        if pipe.take(LIMIT + 1).read_to_end(&mut bytes)? as u64 > LIMIT {
            return Err(HoneyError::AdapterUnavailable(
                "bridge output exceeds 16 MiB".into(),
            ));
        }
        Ok(bytes)
    })
}

impl EcosystemBridgePort for ProcessEcosystemBridgeExecutor {
    fn execute(
        &self,
        adapter: &AdapterConfig,
        request: &EcosystemBridgeRequest,
    ) -> HoneyResult<String> {
        validate_adapter_config(adapter)?;
        let mut resolved_args =
            resolve_bridge_args(self.resource_dir.as_deref(), &adapter.id, &adapter.args)?;

        let mut bin = resolve_executable_candidate(&adapter.executable).ok_or_else(|| {
            HoneyError::AdapterUnavailable(format!(
                "EcosystemBridge `{}` executable `{}` not found",
                adapter.id, adapter.executable
            ))
        })?;

        let mut wsh = is_cscript_executable(&adapter.executable, &bin);
        if wsh
            && adapter.id == "autocad-com"
            && request.operation.trim() == "acad_draw_polyline_batch"
            && resolved_args
                .last()
                .is_some_and(|arg| Path::new(arg).ends_with("autocad-com-bridge.js"))
        {
            wsh = false;
            let root = resolve_com_scripts_root(self.resource_dir.as_deref(), &adapter.id)?;
            let resources = root.parent().ok_or_else(|| {
                HoneyError::AdapterUnavailable("missing AutoCAD resources".into())
            })?;
            bin = dunce::canonicalize(resources.join("bin/windows-mcp/python.exe"))?;
            if !bin.starts_with(resources) || !bin.is_file() {
                return Err(HoneyError::AdapterDenied(
                    "invalid bundled Python path".into(),
                ));
            }
            resolved_args = resolve_bridge_args(
                self.resource_dir.as_deref(),
                &adapter.id,
                &[
                    "-I".into(),
                    "-B".into(),
                    "resources/com/autocad-polyline.py".into(),
                ],
            )?;
        }
        if wsh {
            let has_engine_flag = resolved_args
                .iter()
                .any(|arg| arg.to_ascii_lowercase().starts_with("//e:"));
            let first_js_idx = resolved_args
                .iter()
                .position(|arg| arg.to_ascii_lowercase().ends_with(".js"));
            if !has_engine_flag {
                if let Some(idx) = first_js_idx {
                    resolved_args.insert(idx, "//E:JScript".to_owned());
                }
            }
        }

        let is_self_test = resolved_args.iter().any(|arg| arg == "--self-test");

        let mut cmd = Command::new(&bin);
        cmd.args(&resolved_args);
        if !is_self_test {
            cmd.arg("--operation")
                .arg(request.operation.trim())
                .arg("--hwnd")
                .arg(request.target_hwnd.to_string())
                .arg("--payload-stdin");
        }
        cmd.envs(&adapter.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let generation = super::input_arbiter::epoch();
        super::input_arbiter::check(generation)?;
        let mut child = cmd.spawn().map_err(|err| {
            HoneyError::AdapterUnavailable(format!(
                "failed to launch EcosystemBridge `{}` ({}): {err}",
                adapter.id,
                bin.display()
            ))
        })?;

        #[cfg(windows)]
        let _job = super::input_arbiter::contain(&mut child)?;
        // Drain both pipes while polling. A large sheet can fill stdout before
        // cscript exits, and the timeout and emergency stop must remain live.
        let missing_pipe = || HoneyError::Internal("missing bridge pipe".into());
        let stdout = drain_bridge_pipe(child.stdout.take().ok_or_else(missing_pipe)?);
        let stderr = drain_bridge_pipe(child.stderr.take().ok_or_else(missing_pipe)?);
        let mut stdin = child.stdin.take().ok_or_else(missing_pipe)?;
        let payload = if is_self_test {
            String::new()
        } else if wsh {
            wsh_json(&request.params_json)
        } else {
            request.params_json.clone()
        };
        let writer = std::thread::spawn(move || stdin.write_all(payload.as_bytes()));

        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(ECOSYSTEM_BRIDGE_TIMEOUT_MS);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if let Err(e) = super::input_arbiter::check(generation) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(e);
                    }
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(HoneyError::AdapterUnavailable(format!(
                            "EcosystemBridge `{}` timed out after {}ms and was terminated",
                            adapter.id, ECOSYSTEM_BRIDGE_TIMEOUT_MS
                        )));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(err) => {
                    return Err(HoneyError::AdapterUnavailable(format!(
                        "EcosystemBridge `{}` wait failed: {err}",
                        adapter.id
                    )));
                }
            }
        };

        let pipe_error = |_| HoneyError::Internal("bridge pipe worker failed".into());
        let written = writer.join().map_err(pipe_error)?;
        let stdout_buf = stdout.join().map_err(pipe_error)??;
        let stderr_buf = stderr.join().map_err(pipe_error)??;

        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr_buf);
            let stdout = String::from_utf8_lossy(&stdout_buf);
            let detail = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            return Err(HoneyError::AdapterUnavailable(format!(
                "EcosystemBridge `{}` exited with status {:?}: {}",
                adapter.id,
                status.code(),
                detail
            )));
        }

        written?;
        Ok(String::from_utf8_lossy(&stdout_buf).trim().to_owned())
    }
}

/// Executes a whitelisted, user-audited EcosystemBridge command under Single-Writer Mutex +
/// modal check + 3-failure circuit breaker (`SPEC-M2` Sections 2 & 3.3).
pub fn invoke_ecosystem_bridge(
    coordinator: &ChannelCoordinator,
    breaker: &CircuitBreaker,
    modal_checker: &dyn ModalCheckPort,
    adapters: &AdapterRegistry,
    executor: &dyn EcosystemBridgePort,
    clock: &dyn Clock,
    request: &EcosystemBridgeRequest,
) -> HoneyResult<EcosystemBridgeReceipt> {
    let adapter_id = request.adapter_id.trim();
    if adapter_id.is_empty() {
        return Err(HoneyError::InvalidInput(
            "adapter_id must not be blank".to_owned(),
        ));
    }
    if request.target_hwnd == 0 {
        return Err(HoneyError::InvalidInput(
            "target_hwnd must be non-zero".to_owned(),
        ));
    }

    let op = request.operation.trim();
    if !ALLOWED_BRIDGE_OPERATIONS.contains(&op) {
        return Err(HoneyError::AdapterDenied(format!(
            "operation `{op}` is not in the audited EcosystemBridge whitelist"
        )));
    }

    let parsed_params: serde_json::Value =
        serde_json::from_str(&request.params_json).map_err(|err| {
            HoneyError::InvalidInput(format!("params_json must be valid JSON: {err}"))
        })?;
    if contains_arbitrary_script_keys(&parsed_params) {
        return Err(HoneyError::AdapterDenied(
            "raw inline script evaluation payloads are forbidden in EcosystemBridge".to_owned(),
        ));
    }

    let policy = adapters.list_adapters()?;
    let adapter = policy
        .adapters
        .into_iter()
        .find(|entry| entry.id == adapter_id)
        .ok_or_else(|| {
            HoneyError::InvalidInput(format!("unknown EcosystemBridge adapter `{adapter_id}`"))
        })?;

    if adapter.kind != AdapterKind::EcosystemBridge {
        return Err(HoneyError::AdapterDenied(format!(
            "adapter `{adapter_id}` has kind {:?}, expected EcosystemBridge",
            adapter.kind
        )));
    }
    validate_adapter_config(&adapter)?;
    if !adapter.enabled {
        return Err(HoneyError::AdapterDenied(format!(
            "EcosystemBridge `{adapter_id}` is disabled in adapters.toml"
        )));
    }
    if adapter.require_user_audit && !request.user_audited {
        return Err(HoneyError::ConsentRequired(format!(
            "EcosystemBridge `{adapter_id}` operation `{op}` requires explicit user audit confirmation"
        )));
    }

    let target_key = format!("hwnd:{}", request.target_hwnd);
    breaker.check_available(&target_key, ChannelKind::EcosystemBridge)?;

    if modal_checker.has_blocking_modal(request.target_hwnd)? {
        return Err(HoneyError::ChannelConflict(format!(
            "blocking modal dialog detected on hwnd={}; resolve modal before handing off to `{adapter_id}`",
            request.target_hwnd
        )));
    }

    let _lease = coordinator.try_acquire(&target_key, ChannelKind::EcosystemBridge)?;

    match executor.execute(&adapter, request) {
        Ok(output_json) => {
            breaker.record_success(&target_key, ChannelKind::EcosystemBridge);
            Ok(EcosystemBridgeReceipt {
                adapter_id: adapter.id,
                operation: op.to_owned(),
                target_hwnd: request.target_hwnd,
                output_json,
                completed_at_ms: clock.now_unix_ms(),
            })
        }
        Err(err) => {
            breaker.record_failure(&target_key, ChannelKind::EcosystemBridge);
            Err(err)
        }
    }
}

fn contains_arbitrary_script_keys(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "raw_script" | "eval" | "script_body" | "vbs"
            ) || contains_arbitrary_script_keys(v)
        }),
        serde_json::Value::Array(items) => items.iter().any(contains_arbitrary_script_keys),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::honey::error::FixedClock;

    #[test]
    fn wsh_preserves_unicode_and_existing_escapes() {
        let input = r#"{"路径":"E:\\项目\\📄.pdf","sheet":"\u8868一"}"#;
        let encoded = wsh_json(input);
        assert!(encoded.is_ascii());
        let parse = |s: &str| serde_json::from_str::<serde_json::Value>(s).expect("json");
        assert_eq!(parse(&encoded), parse(input));
    }

    struct NoBlockingModal;
    impl ModalCheckPort for NoBlockingModal {
        fn has_blocking_modal(&self, _hwnd: u64) -> HoneyResult<bool> {
            Ok(false)
        }
    }

    struct BlockingModal;
    impl ModalCheckPort for BlockingModal {
        fn has_blocking_modal(&self, _hwnd: u64) -> HoneyResult<bool> {
            Ok(true)
        }
    }

    struct FailingBridgeExecutor {
        calls: AtomicUsize,
    }

    impl EcosystemBridgePort for FailingBridgeExecutor {
        fn execute(
            &self,
            _adapter: &AdapterConfig,
            _request: &EcosystemBridgeRequest,
        ) -> HoneyResult<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(HoneyError::AdapterUnavailable(
                "COM call timed out".to_owned(),
            ))
        }
    }

    struct SuccessBridgeExecutor;
    impl EcosystemBridgePort for SuccessBridgeExecutor {
        fn execute(
            &self,
            adapter: &AdapterConfig,
            request: &EcosystemBridgeRequest,
        ) -> HoneyResult<String> {
            Ok(format!(
                "{{\"adapter\":\"{}\",\"op\":\"{}\"}}",
                adapter.id, request.operation
            ))
        }
    }

    fn setup_enabled_bridge(dir: &tempfile::TempDir) -> AdapterRegistry {
        let registry = AdapterRegistry::load_or_init(dir.path()).expect("init adapters");
        registry
            .update_adapter_config(AdapterConfig {
                id: "autocad-com".to_owned(),
                kind: AdapterKind::EcosystemBridge,
                enabled: true,
                executable: "cscript".to_owned(),
                args: vec!["//Nologo".to_owned()],
                env: BTreeMap::new(),
                require_user_audit: true,
                notes: "Enabled for test".to_owned(),
            })
            .expect("enable autocad-com");
        registry
    }

    #[test]
    fn enforces_single_writer_exclusion_modal_gate_whitelist_and_audit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = setup_enabled_bridge(&dir);
        let coordinator = ChannelCoordinator::new();
        let breaker = CircuitBreaker::new();
        let clock = FixedClock::new(1_700_000_000_000);

        let valid_req = EcosystemBridgeRequest {
            adapter_id: "autocad-com".to_owned(),
            target_hwnd: 0x3001,
            operation: "acad_export_layer_table".to_owned(),
            params_json: "{}".to_owned(),
            user_audited: true,
        };

        // 1. Concurrent lock held by CUA rejects EcosystemBridge immediately.
        let cua_lease = coordinator
            .try_acquire("hwnd:12289", ChannelKind::Cua)
            .expect("acquire cua lease");
        let conflict = invoke_ecosystem_bridge(
            &coordinator,
            &breaker,
            &NoBlockingModal,
            &registry,
            &SuccessBridgeExecutor,
            &clock,
            &valid_req,
        )
        .expect_err("must reject concurrent access");
        assert!(matches!(conflict, HoneyError::ChannelConflict(_)));
        drop(cua_lease);

        // 2. Reverse direction: while EcosystemBridge holds lease, CUA cannot acquire it.
        let bridge_lease = coordinator
            .try_acquire("hwnd:12289", ChannelKind::EcosystemBridge)
            .expect("acquire bridge lease");
        let cua_conflict = coordinator
            .try_acquire("hwnd:12289", ChannelKind::Cua)
            .expect_err("cua must be blocked");
        assert!(matches!(cua_conflict, HoneyError::ChannelConflict(_)));
        drop(bridge_lease);

        // 3. Blocking modal prevents channel handoff.
        let modal_err = invoke_ecosystem_bridge(
            &coordinator,
            &breaker,
            &BlockingModal,
            &registry,
            &SuccessBridgeExecutor,
            &clock,
            &valid_req,
        )
        .expect_err("modal must block handoff");
        assert!(matches!(modal_err, HoneyError::ChannelConflict(_)));

        // 4. Unlisted operation / raw script / missing user audit rejected.
        let mut bad_op = valid_req.clone();
        bad_op.operation = "arbitrary_eval_command".to_owned();
        assert!(matches!(
            invoke_ecosystem_bridge(
                &coordinator,
                &breaker,
                &NoBlockingModal,
                &registry,
                &SuccessBridgeExecutor,
                &clock,
                &bad_op
            ),
            Err(HoneyError::AdapterDenied(_))
        ));

        let mut raw_script = valid_req.clone();
        raw_script.params_json = r#"{"raw_script":"CreateObject(\"WScript.Shell\")"}"#.to_owned();
        assert!(matches!(
            invoke_ecosystem_bridge(
                &coordinator,
                &breaker,
                &NoBlockingModal,
                &registry,
                &SuccessBridgeExecutor,
                &clock,
                &raw_script
            ),
            Err(HoneyError::AdapterDenied(_))
        ));

        let mut unaudited = valid_req.clone();
        unaudited.user_audited = false;
        assert!(matches!(
            invoke_ecosystem_bridge(
                &coordinator,
                &breaker,
                &NoBlockingModal,
                &registry,
                &SuccessBridgeExecutor,
                &clock,
                &unaudited
            ),
            Err(HoneyError::ConsentRequired(_))
        ));

        // 5. Compliant audited whitelisted invocation succeeds.
        let ok = invoke_ecosystem_bridge(
            &coordinator,
            &breaker,
            &NoBlockingModal,
            &registry,
            &SuccessBridgeExecutor,
            &clock,
            &valid_req,
        )
        .expect("valid bridge call");
        assert_eq!(ok.operation, "acad_export_layer_table");
    }

    #[test]
    fn three_consecutive_failures_trip_circuit_breaker_with_zero_4th_retry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = setup_enabled_bridge(&dir);
        let coordinator = ChannelCoordinator::new();
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let breaker = CircuitBreaker::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let failing = FailingBridgeExecutor {
            calls: AtomicUsize::new(0),
        };

        let req = EcosystemBridgeRequest {
            adapter_id: "autocad-com".to_owned(),
            target_hwnd: 0x4004,
            operation: "acad_draw_polyline_batch".to_owned(),
            params_json: "{\"points\":[[0,0],[10,10]]}".to_owned(),
            user_audited: true,
        };

        for attempt in 1..=MAX_CONSECUTIVE_FAILURES {
            let err = invoke_ecosystem_bridge(
                &coordinator,
                &breaker,
                &NoBlockingModal,
                &registry,
                &failing,
                clock.as_ref(),
                &req,
            )
            .expect_err("expected failure");
            assert!(matches!(err, HoneyError::AdapterUnavailable(_)));
            assert_eq!(failing.calls.load(Ordering::SeqCst), attempt as usize);
        }

        // 4th attempt MUST trip CircuitOpen BEFORE invoking executor (still 3 calls total).
        let fourth = invoke_ecosystem_bridge(
            &coordinator,
            &breaker,
            &NoBlockingModal,
            &registry,
            &failing,
            clock.as_ref(),
            &req,
        )
        .expect_err("4th attempt must be blocked by open circuit");
        assert!(matches!(fourth, HoneyError::CircuitOpen(_)));
        assert_eq!(failing.calls.load(Ordering::SeqCst), 3);

        // Advancing injected FixedClock past cooldown allows half-open probe cleanly.
        clock.advance_ms(DEFAULT_BREAKER_COOLDOWN_MS);
        assert!(breaker
            .check_available("hwnd:16388", ChannelKind::EcosystemBridge)
            .is_ok());
    }

    #[test]
    fn half_open_probe_blocks_concurrent_and_reopens_on_timeout() {
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let breaker = CircuitBreaker::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let key = "hwnd:9999";

        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            breaker.record_failure(key, ChannelKind::Cua);
        }
        assert!(matches!(
            breaker.check_available(key, ChannelKind::Cua),
            Err(HoneyError::CircuitOpen(_))
        ));

        // After cooldown, exactly one half-open probe is admitted.
        clock.advance_ms(DEFAULT_BREAKER_COOLDOWN_MS);
        assert!(breaker.check_available(key, ChannelKind::Cua).is_ok());
        assert!(matches!(
            breaker.check_available(key, ChannelKind::Cua),
            Err(HoneyError::CircuitOpen(_))
        ));

        // An inconclusive probe that never records success/failure times out back to Open.
        clock.advance_ms(DEFAULT_BREAKER_PROBE_TIMEOUT_MS);
        assert!(matches!(
            breaker.check_available(key, ChannelKind::Cua),
            Err(HoneyError::CircuitOpen(_))
        ));
        clock.advance_ms(DEFAULT_BREAKER_COOLDOWN_MS - 1);
        assert!(matches!(
            breaker.check_available(key, ChannelKind::Cua),
            Err(HoneyError::CircuitOpen(_))
        ));

        // Next cooldown allows a probe; failure immediately re-opens, then success closes.
        clock.advance_ms(1);
        assert!(breaker.check_available(key, ChannelKind::Cua).is_ok());
        breaker.record_failure(key, ChannelKind::Cua);
        assert!(matches!(
            breaker.check_available(key, ChannelKind::Cua),
            Err(HoneyError::CircuitOpen(_))
        ));

        clock.advance_ms(DEFAULT_BREAKER_COOLDOWN_MS);
        assert!(breaker.check_available(key, ChannelKind::Cua).is_ok());
        breaker.record_success(key, ChannelKind::Cua);
        assert_eq!(breaker.consecutive_failures(key, ChannelKind::Cua), 0);
        assert!(breaker.check_available(key, ChannelKind::Cua).is_ok());
    }

    #[test]
    fn resolves_com_scripts_deterministically_and_rejects_traversal() {
        // 1. Dev resolution (resource_dir = None) resolves against CARGO_MANIFEST_DIR/resources/com.
        let dev_args = vec![
            "//Nologo".to_owned(),
            "resources/com/autocad-com-bridge.js".to_owned(),
        ];
        let resolved_dev = resolve_bridge_args(None, "autocad-com", &dev_args)
            .expect("dev autocad bridge script should resolve");
        assert_eq!(resolved_dev[0], "//Nologo");
        assert!(Path::new(&resolved_dev[1]).is_file());
        assert!(resolved_dev[1].ends_with("autocad-com-bridge.js"));

        // 2. Packaged resolution (resource_dir = Some) resolves against <resource_dir>/resources/com.
        let pkg_dir = tempfile::tempdir().expect("tempdir for packaged resources");
        let pkg_com_dir = pkg_dir.path().join("resources").join("com");
        std::fs::create_dir_all(&pkg_com_dir).expect("create packaged resources/com");
        let custom_script = pkg_com_dir.join("office-com-bridge.js");
        std::fs::write(&custom_script, "WScript.Echo(\"{}\");").expect("write packaged script");

        let pkg_args = vec![
            "//Nologo".to_owned(),
            r"resources\com\office-com-bridge.js".to_owned(),
        ];
        let resolved_pkg = resolve_bridge_args(Some(pkg_dir.path()), "office-com", &pkg_args)
            .expect("packaged office bridge script should resolve");
        let expected_canonical =
            dunce::canonicalize(&custom_script).expect("canonical packaged script");
        assert_eq!(PathBuf::from(&resolved_pkg[1]), expected_canonical);

        // 3. Rejects `..` traversal, absolute paths, and paths outside resources/com.
        for bad_arg in [
            "resources/com/../../secret.js",
            "../evil.js",
            r"resources\com\..\server\desktop-server.cjs",
            "scripts/prepare-desktop.mjs",
            r"C:\Windows\System32\calc.exe",
            "/etc/passwd",
        ] {
            let err = resolve_bridge_args(
                Some(pkg_dir.path()),
                "autocad-com",
                &["//Nologo".to_owned(), bad_arg.to_owned()],
            )
            .expect_err("must reject traversal or outside-resources/com path");
            assert!(
                matches!(err, HoneyError::AdapterDenied(_)),
                "expected AdapterDenied for `{bad_arg}`, got {err:?}"
            );
        }

        // 4. Missing file inside packaged resources/com returns AdapterUnavailable.
        let missing_err = resolve_bridge_args(
            Some(pkg_dir.path()),
            "autocad-com",
            &[
                "//Nologo".to_owned(),
                "resources/com/nonexistent-bridge.js".to_owned(),
            ],
        )
        .expect_err("missing script in packaged com dir must fail");
        assert!(matches!(missing_err, HoneyError::AdapterUnavailable(_)));
    }

    #[cfg(windows)]
    #[test]
    fn cscript_self_test_and_missing_com_target_emit_structured_json() {
        let executor = ProcessEcosystemBridgeExecutor::with_resource_dir(None);

        for (adapter_id, script_rel, op) in [
            (
                "autocad-com",
                "resources/com/autocad-com-bridge.js",
                "acad_export_layer_table",
            ),
            (
                "office-com",
                "resources/com/office-com-bridge.js",
                "office_read_sheet_summary",
            ),
        ] {
            let self_test_adapter = AdapterConfig {
                id: adapter_id.to_owned(),
                kind: AdapterKind::EcosystemBridge,
                enabled: true,
                executable: "cscript".to_owned(),
                args: vec![
                    "//Nologo".to_owned(),
                    script_rel.to_owned(),
                    "--self-test".to_owned(),
                ],
                env: BTreeMap::new(),
                require_user_audit: true,
                notes: "self-test".to_owned(),
            };
            let req = EcosystemBridgeRequest {
                adapter_id: adapter_id.to_owned(),
                target_hwnd: 1,
                operation: op.to_owned(),
                params_json: "{}".to_owned(),
                user_audited: true,
            };
            let out = executor
                .execute(&self_test_adapter, &req)
                .expect("cscript --self-test should exit 0 with JSON");
            let parsed: serde_json::Value =
                serde_json::from_str(&out).expect("--self-test stdout must be valid JSON");
            assert_eq!(parsed.get("ok").and_then(|v| v.as_bool()), Some(true));
            assert_eq!(
                parsed.get("mode").and_then(|v| v.as_str()),
                Some("self-test")
            );

            if adapter_id == "autocad-com"
                && Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("resources/bin/windows-mcp/python.exe")
                    .is_file()
            {
                let mut draw = req.clone();
                draw.operation = "acad_draw_polyline_batch".into();
                draw.params_json =
                    r#"{"polylines":[{"points":[[0,0],[1,2]]},{"points":[]}]}"#.into();
                let mut adapter = self_test_adapter.clone();
                adapter.args.pop();
                let error = executor
                    .execute(&adapter, &draw)
                    .expect_err("invalid batch must fail before attaching to AutoCAD");
                assert!(error.to_string().contains("invalid_payload"), "{error}");
            }

            // Running actual COM operation when AutoCAD/Office is not running returns structured JSON error.
            let live_adapter = AdapterConfig {
                args: vec!["//Nologo".to_owned(), script_rel.to_owned()],
                ..self_test_adapter
            };
            let err = executor
                .execute(&live_adapter, &req)
                .expect_err("missing COM target must fail cleanly");
            let err_msg = err.to_string();
            assert!(
                matches!(err, HoneyError::AdapterUnavailable(_)),
                "expected AdapterUnavailable, got {err:?}"
            );
            assert!(
                err_msg.contains("\"ok\":false") && err_msg.contains("\"code\":\"com_"),
                "expected structured JSON COM error in stderr, got: {err_msg}"
            );
        }
    }
}
