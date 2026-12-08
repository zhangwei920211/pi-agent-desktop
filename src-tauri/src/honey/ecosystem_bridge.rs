use std::collections::HashMap;
use std::io::Write;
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
#[derive(Clone, Default)]
pub struct CircuitBreaker {
    failures: Arc<Mutex<HashMap<(String, ChannelKind), u32>>>,
}

impl CircuitBreaker {
    pub fn new() -> Self {
        Self {
            failures: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn check_available(&self, target_key: &str, channel: ChannelKind) -> HoneyResult<()> {
        let guard = self.failures.lock().map_err(|err| {
            HoneyError::Internal(format!("circuit breaker mutex poisoned: {err}"))
        })?;
        let count = guard
            .get(&(target_key.trim().to_owned(), channel))
            .copied()
            .unwrap_or(0);
        if count >= MAX_CONSECUTIVE_FAILURES {
            return Err(HoneyError::CircuitOpen(format!(
                "channel `{channel}` tripped after {count} consecutive failures on `{target_key}`; stopping without further retries"
            )));
        }
        Ok(())
    }

    pub fn record_failure(&self, target_key: &str, channel: ChannelKind) -> u32 {
        match self.failures.lock() {
            Ok(mut guard) => {
                let entry = guard
                    .entry((target_key.trim().to_owned(), channel))
                    .or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            }
            Err(_) => MAX_CONSECUTIVE_FAILURES,
        }
    }

    pub fn record_success(&self, target_key: &str, channel: ChannelKind) {
        if let Ok(mut guard) = self.failures.lock() {
            guard.remove(&(target_key.trim().to_owned(), channel));
        }
    }

    pub fn consecutive_failures(&self, target_key: &str, channel: ChannelKind) -> u32 {
        self.failures
            .lock()
            .ok()
            .and_then(|guard| guard.get(&(target_key.trim().to_owned(), channel)).copied())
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
    fn execute(&self, adapter: &AdapterConfig, request: &EcosystemBridgeRequest)
        -> HoneyResult<String>;
}

/// Production bridge executor spawning registered `EcosystemBridge` processes safely without shells.
#[derive(Debug, Default)]
pub struct ProcessEcosystemBridgeExecutor;

impl ProcessEcosystemBridgeExecutor {
    pub fn arc() -> Arc<dyn EcosystemBridgePort> {
        Arc::new(Self)
    }
}

impl EcosystemBridgePort for ProcessEcosystemBridgeExecutor {
    fn execute(
        &self,
        adapter: &AdapterConfig,
        request: &EcosystemBridgeRequest,
    ) -> HoneyResult<String> {
        validate_adapter_config(adapter)?;
        let bin = resolve_executable_candidate(&adapter.executable).ok_or_else(|| {
            HoneyError::AdapterUnavailable(format!(
                "EcosystemBridge `{}` executable `{}` not found",
                adapter.id, adapter.executable
            ))
        })?;

        let mut cmd = Command::new(&bin);
        cmd.args(&adapter.args)
            .arg("--operation")
            .arg(request.operation.trim())
            .arg("--hwnd")
            .arg(request.target_hwnd.to_string())
            .envs(&adapter.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|err| {
            HoneyError::AdapterUnavailable(format!(
                "failed to launch EcosystemBridge `{}` ({}): {err}",
                adapter.id,
                bin.display()
            ))
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(request.params_json.as_bytes());
        }

        let output = child.wait_with_output().map_err(|err| {
            HoneyError::AdapterUnavailable(format!(
                "EcosystemBridge `{}` execution failed: {err}",
                adapter.id
            ))
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(HoneyError::AdapterUnavailable(format!(
                "EcosystemBridge `{}` exited with status {:?}: {}",
                adapter.id,
                output.status.code(),
                stderr.trim()
            )));
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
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
            matches!(lower.as_str(), "raw_script" | "eval" | "script_body" | "vbs")
                || contains_arbitrary_script_keys(v)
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
            Err(HoneyError::AdapterUnavailable("COM call timed out".to_owned()))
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
        let breaker = CircuitBreaker::new();
        let clock = FixedClock::new(1_700_000_000_000);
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
                &clock,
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
            &clock,
            &req,
        )
        .expect_err("4th attempt must be blocked by open circuit");
        assert!(matches!(fourth, HoneyError::CircuitOpen(_)));
        assert_eq!(failing.calls.load(Ordering::SeqCst), 3);
    }
}
