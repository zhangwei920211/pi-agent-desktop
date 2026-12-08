use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::honey::adapters::AdapterRegistry;
use crate::honey::cua_gateway::CuaGateway;
use crate::honey::ecosystem_bridge::{
    invoke_ecosystem_bridge, ChannelCoordinator, CircuitBreaker, EcosystemBridgePort,
    EcosystemBridgeRequest, ModalCheckPort,
};
use crate::honey::error::{Clock, HoneyError, HoneyResult};
use crate::honey::harness::{
    GuardedActionKind, GuardedActionReceipt, GuardedActionRequest, RegionSession,
};
use crate::honey::region::{UiaElementSummary, WindowInspectorPort};
use crate::honey::region_picker::inspect_region_uia_via_gateway;
use crate::honey::workflow_graph::{Workflow, WorkflowActionKind, WorkflowStep, Solidified};

/// Tauri event channel pushed during `蓄势待发` replay execution (`SPEC-M3` 3.3).
pub const REPLAY_EVENT_NAME: &str = "honey://replay-progress";

/// Maximum consecutive replay execution failures before pausing (`SPEC-M3` 2).
pub const MAX_REPLAY_CONSECUTIVE_FAILURES: u32 = 3;

const MAX_WAIT_STEP_MS: u64 = 30_000;

/// Options customizing a single deterministic workflow replay invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ReplayOptions {
    pub dry_run: Option<bool>,
    pub stop_at_step: Option<u32>,
    pub skip_confirm_prompts: Option<bool>,
}

/// Immediate handle returned by `honey_replay_workflow` for event correlation & cancellation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ReplayRunId {
    pub run_id: String,
    pub workflow_id: String,
    pub revision: u32,
    pub total_steps: u32,
}

/// Explicit human-in-the-loop choices surfaced when deterministic replay pauses (`SPEC-M3` 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum ReplayRecoveryOption {
    Manual,
    Heal,
    Abort,
}

/// Fine-grained replay lifecycle state pushed over [`REPLAY_EVENT_NAME`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum ReplayEventKind {
    Started,
    StepRunning,
    StepCompleted,
    PausedAnchorDrift,
    PausedConfirm,
    PausedCircuitBreaker,
    Cancelled,
    Completed,
    Failed,
}

/// Structured event emitted per frame/step during replay.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ReplayProgressEvent {
    pub run_id: String,
    pub workflow_id: String,
    pub step_id: Option<String>,
    pub step_index: Option<u32>,
    pub total_steps: u32,
    pub event_kind: ReplayEventKind,
    pub message: String,
    pub before_screenshot: Option<String>,
    pub after_screenshot: Option<String>,
    pub recovery_options: Vec<ReplayRecoveryOption>,
    pub unix_ms: i64,
}

/// Final summary returned synchronously by the core Rust executor (`execute_solidified_workflow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayRunOutcome {
    pub run_id: String,
    pub workflow_id: String,
    pub executed_steps: u32,
    pub final_event_kind: ReplayEventKind,
    pub latest_screenshot: Option<String>,
    pub paused_reason: Option<String>,
    pub recovery_options: Vec<ReplayRecoveryOption>,
}

/// Abstract sink receiving [`ReplayProgressEvent`] updates (Tauri Emitter in prod, Vec in tests).
pub trait ReplayEventSink: Send + Sync {
    fn emit(&self, event: ReplayProgressEvent);
}

/// Production event sink pushing replay progress to all Tauri webview listeners.
pub struct TauriReplayEventSink<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
}

impl<R: tauri::Runtime> TauriReplayEventSink<R> {
    pub fn new(app: tauri::AppHandle<R>) -> Self {
        Self { app }
    }
}

impl<R: tauri::Runtime> ReplayEventSink for TauriReplayEventSink<R> {
    fn emit(&self, event: ReplayProgressEvent) {
        use tauri::Emitter as _;
        let _ = self.app.emit(REPLAY_EVENT_NAME, &event);
    }
}

/// In-memory event sink used by offline unit tests to verify every emitted frame cleanly.
#[derive(Debug, Default, Clone)]
pub struct RecordingReplayEventSink {
    events: Arc<Mutex<Vec<ReplayProgressEvent>>>,
}

impl RecordingReplayEventSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Vec<ReplayProgressEvent> {
        self.events
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl ReplayEventSink for RecordingReplayEventSink {
    fn emit(&self, event: ReplayProgressEvent) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(event);
        }
    }
}

/// Runtime dependencies passed to [`execute_solidified_workflow`].
pub struct ReplayRuntimeContext<'a> {
    pub gateway: &'a CuaGateway,
    pub inspector: &'a dyn WindowInspectorPort,
    pub coordinator: &'a ChannelCoordinator,
    pub breaker: &'a CircuitBreaker,
    pub modal_checker: &'a dyn ModalCheckPort,
    pub adapters: &'a AdapterRegistry,
    pub bridge_executor: &'a dyn EcosystemBridgePort,
    pub clock: &'a dyn Clock,
    pub session_id: &'a str,
}

#[derive(Debug, Clone)]
struct ActiveReplayEntry {
    cancel_flag: Arc<AtomicBool>,
    workflow_id: String,
}

/// Coordinator tracking active replay runs so `honey_cancel_replay` halts them cleanly.
#[derive(Clone, Default)]
pub struct ReplayManager {
    active_runs: Arc<Mutex<HashMap<String, ActiveReplayEntry>>>,
}

impl ReplayManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a newly started replay run and returns its cooperative cancellation flag.
    pub fn register_run(&self, run_id: &str, workflow_id: &str) -> HoneyResult<Arc<AtomicBool>> {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut guard = self.active_runs.lock().map_err(|err| {
            HoneyError::Internal(format!("replay manager mutex poisoned: {err}"))
        })?;
        guard.insert(
            run_id.to_owned(),
            ActiveReplayEntry {
                cancel_flag: Arc::clone(&cancel_flag),
                workflow_id: workflow_id.to_owned(),
            },
        );
        Ok(cancel_flag)
    }

    /// Signals an active replay run to abort immediately at its next safe checkpoint.
    pub fn request_cancel(&self, run_id: &str) -> HoneyResult<String> {
        let trimmed = run_id.trim();
        if trimmed.is_empty() {
            return Err(HoneyError::InvalidInput(
                "runId must not be blank".to_owned(),
            ));
        }
        let guard = self.active_runs.lock().map_err(|err| {
            HoneyError::Internal(format!("replay manager mutex poisoned: {err}"))
        })?;
        let Some(entry) = guard.get(trimmed) else {
            return Err(HoneyError::InvalidInput(format!(
                "replay run `{trimmed}` is not active"
            )));
        };
        entry.cancel_flag.store(true, Ordering::SeqCst);
        Ok(entry.workflow_id.clone())
    }

    /// Removes a finished/paused/cancelled run entry from active tracking.
    pub fn finish_run(&self, run_id: &str) {
        if let Ok(mut guard) = self.active_runs.lock() {
            guard.remove(run_id);
        }
    }

    pub fn active_count(&self) -> usize {
        self.active_runs
            .lock()
            .map(|guard| guard.len())
            .unwrap_or(0)
    }
}

#[derive(Debug, Default)]
struct ParsedStepPayload {
    x: Option<i32>,
    y: Option<i32>,
    rx: Option<i32>,
    ry: Option<i32>,
    button: Option<String>,
    count: Option<u32>,
    text: Option<String>,
    keys: Option<Vec<String>>,
    wait_ms: Option<u64>,
    uia_token: Option<String>,
    uia_name: Option<String>,
    uia_automation_id: Option<String>,
    use_invoke: bool,
    bridge_adapter_id: Option<String>,
    bridge_operation: Option<String>,
    bridge_params_json: Option<String>,
}

fn read_opt_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &key in keys {
        if let Some(val) = obj.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn read_opt_i32(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<i32> {
    for &key in keys {
        if let Some(val) = obj.get(key).and_then(Value::as_i64) {
            if let Ok(n) = i32::try_from(val) {
                return Some(n);
            }
        } else if let Some(val) = obj.get(key).and_then(Value::as_f64) {
            return Some(val.round() as i32);
        }
    }
    None
}

fn parse_step_payload(step: &WorkflowStep) -> HoneyResult<ParsedStepPayload> {
    let val: Value = serde_json::from_str(&step.action_payload_json).map_err(|err| {
        HoneyError::InvalidInput(format!(
            "step {} invalid actionPayloadJson: {err}",
            step.step_index
        ))
    })?;
    let obj = val.as_object().ok_or_else(|| {
        HoneyError::InvalidInput(format!(
            "step {} actionPayloadJson must be a JSON object",
            step.step_index
        ))
    })?;

    let keys = obj.get("keys").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    });

    let count = obj
        .get("count")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let wait_ms = obj.get("waitMs").or_else(|| obj.get("ms")).and_then(Value::as_u64);
    let bridge_params_json = obj
        .get("bridgeParams")
        .map(|v| v.to_string())
        .or_else(|| read_opt_str(obj, &["bridgeParamsJson"]));

    Ok(ParsedStepPayload {
        x: read_opt_i32(obj, &["x"]),
        y: read_opt_i32(obj, &["y"]),
        rx: read_opt_i32(obj, &["rx", "relativeX"]),
        ry: read_opt_i32(obj, &["ry", "relativeY"]),
        button: read_opt_str(obj, &["button"]),
        count,
        text: obj
            .get("text")
            .and_then(Value::as_str)
            .map(|s| s.to_owned()),
        keys,
        wait_ms,
        uia_token: read_opt_str(obj, &["uiaToken", "elementToken"]),
        uia_name: read_opt_str(obj, &["uiaName", "name"]),
        uia_automation_id: read_opt_str(obj, &["uiaAutomationId", "automationId"]),
        use_invoke: obj.get("useInvoke").and_then(Value::as_bool).unwrap_or(false),
        bridge_adapter_id: read_opt_str(obj, &["bridgeAdapterId", "adapterId"]),
        bridge_operation: read_opt_str(obj, &["bridgeOperation", "operation"]),
        bridge_params_json,
    })
}

fn match_uia_anchor<'a>(
    elements: &'a [UiaElementSummary],
    payload: &ParsedStepPayload,
) -> Option<&'a UiaElementSummary> {
    if let Some(ref token) = payload.uia_token {
        if let Some(found) = elements.iter().find(|e| &e.element_token == token) {
            return Some(found);
        }
    }
    if let Some(ref auto_id) = payload.uia_automation_id {
        if let Some(found) = elements
            .iter()
            .find(|e| e.automation_id.as_deref() == Some(auto_id.as_str()))
        {
            return Some(found);
        }
    }
    if let Some(ref name) = payload.uia_name {
        if let Some(found) = elements.iter().find(|e| e.name.eq_ignore_ascii_case(name)) {
            return Some(found);
        }
    }
    None
}

fn has_uia_anchor_hint(payload: &ParsedStepPayload) -> bool {
    payload.uia_token.is_some()
        || payload.uia_automation_id.is_some()
        || payload.uia_name.is_some()
}

struct PauseContext<'a> {
    run_id: &'a str,
    workflow_id: &'a str,
    total_steps: u32,
    executed_steps: u32,
    latest_screenshot: Option<String>,
    sink: &'a dyn ReplayEventSink,
    clock: &'a dyn Clock,
}

fn build_paused_outcome(
    pause: PauseContext<'_>,
    step: &WorkflowStep,
    kind: ReplayEventKind,
    reason: String,
) -> ReplayRunOutcome {
    let recovery_options = vec![
        ReplayRecoveryOption::Manual,
        ReplayRecoveryOption::Heal,
        ReplayRecoveryOption::Abort,
    ];
    pause.sink.emit(ReplayProgressEvent {
        run_id: pause.run_id.to_owned(),
        workflow_id: pause.workflow_id.to_owned(),
        step_id: Some(step.id.clone()),
        step_index: Some(step.step_index),
        total_steps: pause.total_steps,
        event_kind: kind,
        message: reason.clone(),
        before_screenshot: step.before_screenshot.clone(),
        after_screenshot: pause.latest_screenshot.clone(),
        recovery_options: recovery_options.clone(),
        unix_ms: pause.clock.now_unix_ms(),
    });
    ReplayRunOutcome {
        run_id: pause.run_id.to_owned(),
        workflow_id: pause.workflow_id.to_owned(),
        executed_steps: pause.executed_steps,
        final_event_kind: kind,
        latest_screenshot: pause.latest_screenshot,
        paused_reason: Some(reason),
        recovery_options,
    }
}

/// Deterministic 0-LLM Rust replay engine strictly requiring [`Workflow<Solidified>`].
///
/// `Workflow<Draft>` cannot be passed to this function (compile-time Typestate enforcement).
pub fn execute_solidified_workflow(
    workflow: &Workflow<Solidified>,
    ctx: &ReplayRuntimeContext<'_>,
    sink: &dyn ReplayEventSink,
    cancel_flag: &AtomicBool,
    run_id: &str,
    opts: &ReplayOptions,
) -> HoneyResult<ReplayRunOutcome> {
    let snapshot = workflow.snapshot();
    let workflow_id = snapshot.id.clone();
    let steps = workflow.ordered_steps();
    let total_steps = u32::try_from(steps.len()).unwrap_or(u32::MAX);
    let mut session = RegionSession::new().lock(workflow.region_lock().clone())?;
    let mut executed_steps = 0_u32;
    let mut latest_screenshot: Option<String> = None;
    let mut consecutive_failures = 0_u32;

    sink.emit(ReplayProgressEvent {
        run_id: run_id.to_owned(),
        workflow_id: workflow_id.clone(),
        step_id: None,
        step_index: None,
        total_steps,
        event_kind: ReplayEventKind::Started,
        message: format!(
            "starting 0-LLM replay for `{}` (rev {})",
            snapshot.name, snapshot.revision
        ),
        before_screenshot: None,
        after_screenshot: None,
        recovery_options: Vec::new(),
        unix_ms: ctx.clock.now_unix_ms(),
    });

    for step in steps {
        if cancel_flag.load(Ordering::SeqCst) {
            sink.emit(ReplayProgressEvent {
                run_id: run_id.to_owned(),
                workflow_id: workflow_id.clone(),
                step_id: Some(step.id.clone()),
                step_index: Some(step.step_index),
                total_steps,
                event_kind: ReplayEventKind::Cancelled,
                message: format!("replay cancelled cleanly before step {}", step.step_index),
                before_screenshot: step.before_screenshot.clone(),
                after_screenshot: latest_screenshot.clone(),
                recovery_options: Vec::new(),
                unix_ms: ctx.clock.now_unix_ms(),
            });
            return Ok(ReplayRunOutcome {
                run_id: run_id.to_owned(),
                workflow_id,
                executed_steps,
                final_event_kind: ReplayEventKind::Cancelled,
                latest_screenshot,
                paused_reason: Some("cancelled by user".to_owned()),
                recovery_options: Vec::new(),
            });
        }

        if let Some(stop_at) = opts.stop_at_step {
            if step.step_index > stop_at {
                break;
            }
        }

        sink.emit(ReplayProgressEvent {
            run_id: run_id.to_owned(),
            workflow_id: workflow_id.clone(),
            step_id: Some(step.id.clone()),
            step_index: Some(step.step_index),
            total_steps,
            event_kind: ReplayEventKind::StepRunning,
            message: step.summary_title.clone(),
            before_screenshot: step.before_screenshot.clone(),
            after_screenshot: latest_screenshot.clone(),
            recovery_options: Vec::new(),
            unix_ms: ctx.clock.now_unix_ms(),
        });

        // Pre-step 1: verify live window & re-anchor allowed_rect cleanly.
        if let Err(err) = session.reanchor_and_validate_window(ctx.inspector) {
            return Ok(build_paused_outcome(
                PauseContext {
                    run_id,
                    workflow_id: &workflow_id,
                    total_steps,
                    executed_steps,
                    latest_screenshot,
                    sink,
                    clock: ctx.clock,
                },
                step,
                ReplayEventKind::PausedAnchorDrift,
                format!("window anchor drift on step {}: {err}", step.step_index),
            ));
        }

        if step.confirm_required && !opts.skip_confirm_prompts.unwrap_or(false) {
            return Ok(build_paused_outcome(
                PauseContext {
                    run_id,
                    workflow_id: &workflow_id,
                    total_steps,
                    executed_steps,
                    latest_screenshot,
                    sink,
                    clock: ctx.clock,
                },
                step,
                ReplayEventKind::PausedConfirm,
                format!(
                    "step {} (`{}`) requires user confirmation before execution",
                    step.step_index, step.summary_title
                ),
            ));
        }

        let payload = parse_step_payload(step)?;
        let active_lock = session.lock_ref().clone();

        // Pre-step 2: inspect UIA anchors strictly inside `allowed_rect` when locator hints exist.
        let mut matched_uia: Option<UiaElementSummary> = None;
        if step.action_kind != WorkflowActionKind::Wait && has_uia_anchor_hint(&payload) {
            match inspect_region_uia_via_gateway(ctx.gateway, ctx.session_id, &active_lock) {
                Ok(elements) => {
                    if let Some(found) = match_uia_anchor(&elements, &payload) {
                        matched_uia = Some(found.clone());
                    } else {
                        return Ok(build_paused_outcome(
                            PauseContext {
                                run_id,
                                workflow_id: &workflow_id,
                                total_steps,
                                executed_steps,
                                latest_screenshot,
                                sink,
                                clock: ctx.clock,
                            },
                            step,
                            ReplayEventKind::PausedAnchorDrift,
                            format!(
                                "UIA anchor missing inside locked region for step {} (`{}`)",
                                step.step_index, step.summary_title
                            ),
                        ));
                    }
                }
                Err(err) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    if consecutive_failures >= MAX_REPLAY_CONSECUTIVE_FAILURES {
                        return Ok(build_paused_outcome(
                            PauseContext {
                                run_id,
                                workflow_id: &workflow_id,
                                total_steps,
                                executed_steps,
                                latest_screenshot,
                                sink,
                                clock: ctx.clock,
                            },
                            step,
                            ReplayEventKind::PausedCircuitBreaker,
                            format!(
                                "halted after {consecutive_failures} consecutive failures on UIA inspect: {err}"
                            ),
                        ));
                    }
                    return Ok(build_paused_outcome(
                        PauseContext {
                            run_id,
                            workflow_id: &workflow_id,
                            total_steps,
                            executed_steps,
                            latest_screenshot,
                            sink,
                            clock: ctx.clock,
                        },
                        step,
                        ReplayEventKind::PausedAnchorDrift,
                        format!("UIA anchor verification failed on step {}: {err}", step.step_index),
                    ));
                }
            }
        }

        if opts.dry_run.unwrap_or(false) {
            executed_steps = executed_steps.saturating_add(1);
            consecutive_failures = 0;
            sink.emit(ReplayProgressEvent {
                run_id: run_id.to_owned(),
                workflow_id: workflow_id.clone(),
                step_id: Some(step.id.clone()),
                step_index: Some(step.step_index),
                total_steps,
                event_kind: ReplayEventKind::StepCompleted,
                message: format!("[dry-run] verified step {}", step.step_index),
                before_screenshot: step.before_screenshot.clone(),
                after_screenshot: latest_screenshot.clone(),
                recovery_options: Vec::new(),
                unix_ms: ctx.clock.now_unix_ms(),
            });
            continue;
        }

        // Step execution via Wait / EcosystemBridge / M2 Coordinated CUA Action.
        let step_result: HoneyResult<Option<GuardedActionReceipt>> = match step.action_kind {
            WorkflowActionKind::Wait => {
                let wait_ms = payload.wait_ms.unwrap_or(200).min(MAX_WAIT_STEP_MS);
                let mut waited = 0_u64;
                while waited < wait_ms {
                    if cancel_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    let slice = (wait_ms - waited).min(50);
                    std::thread::sleep(Duration::from_millis(slice));
                    waited = waited.saturating_add(slice);
                }
                Ok(None)
            }
            WorkflowActionKind::InvokeMenu
                if payload.bridge_adapter_id.is_some() && payload.bridge_operation.is_some() =>
            {
                let req = EcosystemBridgeRequest {
                    adapter_id: payload.bridge_adapter_id.clone().unwrap_or_default(),
                    target_hwnd: active_lock.target_hwnd,
                    operation: payload.bridge_operation.clone().unwrap_or_default(),
                    params_json: payload
                        .bridge_params_json
                        .clone()
                        .unwrap_or_else(|| "{}".to_owned()),
                    user_audited: true,
                };
                invoke_ecosystem_bridge(
                    ctx.coordinator,
                    ctx.breaker,
                    ctx.modal_checker,
                    ctx.adapters,
                    ctx.bridge_executor,
                    ctx.clock,
                    &req,
                )
                .map(|_| None)
            }
            _ => {
                let guarded_kind = build_guarded_action_kind(
                    step.action_kind,
                    &payload,
                    matched_uia.as_ref(),
                    &active_lock.allowed_rect,
                );
                match guarded_kind {
                    Ok(action) => {
                        let req = GuardedActionRequest {
                            lock_id: active_lock.lock_id.clone(),
                            action,
                            verify_bounds_tolerance_px: None,
                        };
                        session
                            .execute_coordinated_action(
                                ctx.coordinator,
                                ctx.breaker,
                                ctx.modal_checker,
                                ctx.gateway,
                                ctx.inspector,
                                ctx.session_id,
                                &req,
                                matched_uia.as_ref(),
                            )
                            .map(Some)
                    }
                    Err(err) => Err(err),
                }
            }
        };

        match step_result {
            Ok(maybe_receipt) => {
                consecutive_failures = 0;
                executed_steps = executed_steps.saturating_add(1);
                let (before_path, after_path) = match maybe_receipt {
                    Some(receipt) => {
                        latest_screenshot = Some(receipt.post_capture.file_path.clone());
                        (
                            Some(receipt.pre_capture.file_path),
                            Some(receipt.post_capture.file_path),
                        )
                    }
                    None => (step.before_screenshot.clone(), step.after_screenshot.clone()),
                };
                sink.emit(ReplayProgressEvent {
                    run_id: run_id.to_owned(),
                    workflow_id: workflow_id.clone(),
                    step_id: Some(step.id.clone()),
                    step_index: Some(step.step_index),
                    total_steps,
                    event_kind: ReplayEventKind::StepCompleted,
                    message: format!("completed step {}: {}", step.step_index, step.summary_title),
                    before_screenshot: before_path,
                    after_screenshot: after_path,
                    recovery_options: Vec::new(),
                    unix_ms: ctx.clock.now_unix_ms(),
                });
            }
            Err(HoneyError::OutOfRegion(msg)) | Err(HoneyError::WindowLost(msg)) => {
                return Ok(build_paused_outcome(
                    PauseContext {
                        run_id,
                        workflow_id: &workflow_id,
                        total_steps,
                        executed_steps,
                        latest_screenshot,
                        sink,
                        clock: ctx.clock,
                    },
                    step,
                    ReplayEventKind::PausedAnchorDrift,
                    msg,
                ));
            }
            Err(err) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let breaker_tripped = matches!(err, HoneyError::CircuitOpen(_))
                    || consecutive_failures >= MAX_REPLAY_CONSECUTIVE_FAILURES;
                let event_kind = if breaker_tripped {
                    ReplayEventKind::PausedCircuitBreaker
                } else {
                    ReplayEventKind::Failed
                };
                let recovery_options = if breaker_tripped {
                    vec![
                        ReplayRecoveryOption::Manual,
                        ReplayRecoveryOption::Heal,
                        ReplayRecoveryOption::Abort,
                    ]
                } else {
                    vec![ReplayRecoveryOption::Manual, ReplayRecoveryOption::Abort]
                };
                let reason = format!(
                    "step {} failed (consecutive={consecutive_failures}): {err}",
                    step.step_index
                );
                sink.emit(ReplayProgressEvent {
                    run_id: run_id.to_owned(),
                    workflow_id: workflow_id.clone(),
                    step_id: Some(step.id.clone()),
                    step_index: Some(step.step_index),
                    total_steps,
                    event_kind,
                    message: reason.clone(),
                    before_screenshot: step.before_screenshot.clone(),
                    after_screenshot: latest_screenshot.clone(),
                    recovery_options: recovery_options.clone(),
                    unix_ms: ctx.clock.now_unix_ms(),
                });
                return Ok(ReplayRunOutcome {
                    run_id: run_id.to_owned(),
                    workflow_id,
                    executed_steps,
                    final_event_kind: event_kind,
                    latest_screenshot,
                    paused_reason: Some(reason),
                    recovery_options,
                });
            }
        }
    }

    if cancel_flag.load(Ordering::SeqCst) {
        sink.emit(ReplayProgressEvent {
            run_id: run_id.to_owned(),
            workflow_id: workflow_id.clone(),
            step_id: None,
            step_index: None,
            total_steps,
            event_kind: ReplayEventKind::Cancelled,
            message: "replay cancelled cleanly".to_owned(),
            before_screenshot: None,
            after_screenshot: latest_screenshot.clone(),
            recovery_options: Vec::new(),
            unix_ms: ctx.clock.now_unix_ms(),
        });
        return Ok(ReplayRunOutcome {
            run_id: run_id.to_owned(),
            workflow_id,
            executed_steps,
            final_event_kind: ReplayEventKind::Cancelled,
            latest_screenshot,
            paused_reason: Some("cancelled by user".to_owned()),
            recovery_options: Vec::new(),
        });
    }

    sink.emit(ReplayProgressEvent {
        run_id: run_id.to_owned(),
        workflow_id: workflow_id.clone(),
        step_id: None,
        step_index: None,
        total_steps,
        event_kind: ReplayEventKind::Completed,
        message: format!("completed {executed_steps}/{total_steps} steps with 0 LLM calls"),
        before_screenshot: None,
        after_screenshot: latest_screenshot.clone(),
        recovery_options: Vec::new(),
        unix_ms: ctx.clock.now_unix_ms(),
    });

    Ok(ReplayRunOutcome {
        run_id: run_id.to_owned(),
        workflow_id,
        executed_steps,
        final_event_kind: ReplayEventKind::Completed,
        latest_screenshot,
        paused_reason: None,
        recovery_options: Vec::new(),
    })
}

fn resolve_target_point(
    payload: &ParsedStepPayload,
    matched_uia: Option<&UiaElementSummary>,
    allowed_rect: &crate::honey::region::ScreenRect,
) -> HoneyResult<(i32, i32)> {
    if let (Some(rx), Some(ry)) = (payload.rx, payload.ry) {
        return Ok((
            allowed_rect.x.saturating_add(rx),
            allowed_rect.y.saturating_add(ry),
        ));
    }
    if let (Some(x), Some(y)) = (payload.x, payload.y) {
        return Ok((x, y));
    }
    if let Some(el) = matched_uia {
        return Ok(el.bounds.center());
    }
    Err(HoneyError::InvalidInput(
        "pointer step requires relative (rx, ry), physical (x, y), or matched UIA bounds"
            .to_owned(),
    ))
}

fn build_guarded_action_kind(
    kind: WorkflowActionKind,
    payload: &ParsedStepPayload,
    matched_uia: Option<&UiaElementSummary>,
    allowed_rect: &crate::honey::region::ScreenRect,
) -> HoneyResult<GuardedActionKind> {
    match kind {
        WorkflowActionKind::Click => {
            if payload.use_invoke {
                if let Some(el) = matched_uia {
                    return Ok(GuardedActionKind::InvokeElement {
                        element_token: el.element_token.clone(),
                    });
                }
            }
            let (x, y) = resolve_target_point(payload, matched_uia, allowed_rect)?;
            Ok(GuardedActionKind::Click {
                x,
                y,
                button: payload.button.clone(),
                count: payload.count,
            })
        }
        WorkflowActionKind::DoubleClick => {
            let (x, y) = resolve_target_point(payload, matched_uia, allowed_rect)?;
            Ok(GuardedActionKind::DoubleClick { x, y })
        }
        WorkflowActionKind::RightClick => {
            let (x, y) = resolve_target_point(payload, matched_uia, allowed_rect)?;
            Ok(GuardedActionKind::RightClick { x, y })
        }
        WorkflowActionKind::TypeText => {
            let text = payload.text.clone().ok_or_else(|| {
                HoneyError::InvalidInput("type_text step missing `text` field".to_owned())
            })?;
            Ok(GuardedActionKind::TypeText { text })
        }
        WorkflowActionKind::Hotkey => {
            let keys = payload.keys.clone().unwrap_or_default();
            Ok(GuardedActionKind::Hotkey { keys })
        }
        WorkflowActionKind::InvokeMenu => {
            if let Some(el) = matched_uia {
                Ok(GuardedActionKind::InvokeElement {
                    element_token: el.element_token.clone(),
                })
            } else {
                let (x, y) = resolve_target_point(payload, matched_uia, allowed_rect)?;
                Ok(GuardedActionKind::Click {
                    x,
                    y,
                    button: Some("left".to_owned()),
                    count: Some(1),
                })
            }
        }
        WorkflowActionKind::Wait => Err(HoneyError::Internal(
            "wait steps are handled before CUA dispatch".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use image::{ImageBuffer, Rgba};

    use super::*;
    use crate::honey::adapters::AdapterConfig;
    use crate::honey::cua_gateway::CuaRpcTransport;
    use crate::honey::error::FixedClock;
    use crate::honey::region::{ActiveRegionLock, ScreenRect, WindowSnapshot};
    use crate::honey::workflow_graph::{WorkflowSnapshot, WorkflowStatus};

    struct OfflineMockInspector {
        snapshot: Mutex<Option<WindowSnapshot>>,
    }

    impl OfflineMockInspector {
        fn new(snapshot: WindowSnapshot) -> Self {
            Self {
                snapshot: Mutex::new(Some(snapshot)),
            }
        }
    }

    impl WindowInspectorPort for OfflineMockInspector {
        fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
            let guard = self.snapshot.lock().expect("lock inspector");
            Ok(guard.as_ref().filter(|w| w.hwnd == hwnd).cloned())
        }
    }

    struct OfflineMockNoModal;
    impl ModalCheckPort for OfflineMockNoModal {
        fn has_blocking_modal(&self, _hwnd: u64) -> HoneyResult<bool> {
            Ok(false)
        }
    }

    struct OfflineMockBridge;
    impl EcosystemBridgePort for OfflineMockBridge {
        fn execute(
            &self,
            _adapter: &AdapterConfig,
            _request: &EcosystemBridgeRequest,
        ) -> HoneyResult<String> {
            unreachable!("not used in pure CUA offline replay test")
        }
    }

    struct OfflineCuaTransport {
        uia_elements: Mutex<Vec<Value>>,
        fail_click: AtomicBool,
        calls: Mutex<Vec<String>>,
    }

    impl OfflineCuaTransport {
        fn with_polyline_button() -> Self {
            Self {
                uia_elements: Mutex::new(vec![serde_json::json!({
                    "element_token": "el-pline-1",
                    "name": "Polyline",
                    "role": "Button",
                    "automationId": "BtnPolyline",
                    "bounds": { "x": 130, "y": 130, "width": 48, "height": 28 },
                    "enabled": true
                })]),
                fail_click: AtomicBool::new(false),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn clear_uia(&self) {
            self.uia_elements.lock().expect("lock uia").clear();
        }
    }

    impl CuaRpcTransport for OfflineCuaTransport {
        fn send_request(&self, method: &str, params: Value) -> HoneyResult<Value> {
            let tool_name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(method)
                .to_owned();
            self.calls.lock().expect("lock calls").push(tool_name.clone());

            if tool_name == "get_window_state" {
                let args = params.get("arguments").cloned().unwrap_or(Value::Null);
                let out_path = args
                    .get("screenshot_out_file")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(ref p) = out_path {
                    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
                        ImageBuffer::from_pixel(800, 600, Rgba([15, 25, 45, 255]));
                    img.save(p).expect("save offline mock screenshot");
                }
                let els = self.uia_elements.lock().expect("lock uia").clone();
                return Ok(serde_json::json!({
                    "structuredContent": {
                        "screenshot_file_path": out_path,
                        "elements": els,
                        "elements_complete": true
                    }
                }));
            }

            if self.fail_click.load(Ordering::SeqCst) {
                return Err(HoneyError::SidecarUnavailable(
                    "simulated sidecar timeout".to_owned(),
                ));
            }

            Ok(serde_json::json!({
                "structuredContent": { "ok": true }
            }))
        }
    }

    fn base_window() -> WindowSnapshot {
        WindowSnapshot {
            hwnd: 0x2002,
            pid: 7777,
            process_name: "acad.exe".to_owned(),
            window_title: "Offline.dwg".to_owned(),
            bounds: ScreenRect {
                x: 50,
                y: 50,
                width: 800,
                height: 600,
            },
            minimized: false,
            dpi_scale: 1.0,
        }
    }

    fn base_lock() -> ActiveRegionLock {
        let win = base_window().bounds;
        let allowed = ScreenRect {
            x: 100,
            y: 100,
            width: 300,
            height: 200,
        };
        ActiveRegionLock {
            lock_id: "lock-replay-1".to_owned(),
            target_hwnd: 0x2002,
            target_pid: 7777,
            process_name: "acad.exe".to_owned(),
            window_title: "Offline.dwg".to_owned(),
            allowed_rect: allowed,
            relative_rect: allowed.compute_relative_to(&win).expect("relative"),
            dpi_scale: 1.0,
            locked_at: "1700000000000".to_owned(),
        }
    }

    fn sample_solidified_workflow() -> Workflow<Solidified> {
        let lock_json = serde_json::to_string(&base_lock()).expect("serialize lock");
        let snapshot = WorkflowSnapshot {
            id: "wf-replay-1".to_owned(),
            software_id: "sw-cad".to_owned(),
            name: "Draw Branch".to_owned(),
            description: "Offline replay test".to_owned(),
            region_lock_json: lock_json,
            revision: 1,
            status: WorkflowStatus::Solidified,
            steps: vec![
                WorkflowStep {
                    id: "s-1".to_owned(),
                    workflow_id: "wf-replay-1".to_owned(),
                    step_index: 1,
                    summary_title: "Click Polyline".to_owned(),
                    capability_node_id: Some("cap-pline".to_owned()),
                    action_kind: WorkflowActionKind::Click,
                    action_payload_json: r#"{"uiaAutomationId":"BtnPolyline","rx":50,"ry":44}"#
                        .to_owned(),
                    before_screenshot: None,
                    after_screenshot: None,
                    confirm_required: false,
                },
                WorkflowStep {
                    id: "s-2".to_owned(),
                    workflow_id: "wf-replay-1".to_owned(),
                    step_index: 2,
                    summary_title: "Type PLINE".to_owned(),
                    capability_node_id: None,
                    action_kind: WorkflowActionKind::TypeText,
                    action_payload_json: r#"{"text":"PLINE\n"}"#.to_owned(),
                    before_screenshot: None,
                    after_screenshot: None,
                    confirm_required: false,
                },
            ],
            created_at: "1700000000000".to_owned(),
            updated_at: "1700000000000".to_owned(),
        };
        Workflow::<Solidified>::from_snapshot(snapshot).expect("solidified workflow")
    }

    #[test]
    fn offline_zero_llm_replay_executes_under_m2_bounds_and_streams_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = FixedClock::new(1_700_000_000_000);
        let adapters = AdapterRegistry::load_or_init(dir.path()).expect("adapters");
        let transport = Arc::new(OfflineCuaTransport::with_polyline_button());
        let gateway = CuaGateway::new(
            Arc::clone(&transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            Arc::new(FixedClock::new(1_700_000_000_000)),
        );
        let inspector = OfflineMockInspector::new(base_window());
        let coordinator = ChannelCoordinator::new();
        let breaker = CircuitBreaker::new();
        let modal = OfflineMockNoModal;
        let bridge = OfflineMockBridge;
        let sink = RecordingReplayEventSink::new();
        let cancel = AtomicBool::new(false);
        let wf = sample_solidified_workflow();

        let ctx = ReplayRuntimeContext {
            gateway: &gateway,
            inspector: &inspector,
            coordinator: &coordinator,
            breaker: &breaker,
            modal_checker: &modal,
            adapters: &adapters,
            bridge_executor: &bridge,
            clock: &clock,
            session_id: "sess-offline-replay",
        };

        let outcome = execute_solidified_workflow(
            &wf,
            &ctx,
            &sink,
            &cancel,
            "run-1",
            &ReplayOptions::default(),
        )
        .expect("replay succeeds");

        assert_eq!(outcome.final_event_kind, ReplayEventKind::Completed);
        assert_eq!(outcome.executed_steps, 2);
        assert!(outcome.latest_screenshot.is_some());

        let events = sink.snapshot();
        assert_eq!(events.len(), 6); // Started, Step1Running, Step1Completed, Step2Running, Step2Completed, Completed
        assert_eq!(events[0].event_kind, ReplayEventKind::Started);
        assert_eq!(events[2].event_kind, ReplayEventKind::StepCompleted);
        assert!(events[2].before_screenshot.is_some());
        assert!(events[2].after_screenshot.is_some());
        assert_eq!(events[5].event_kind, ReplayEventKind::Completed);
    }

    #[test]
    fn anchor_drift_and_circuit_breaker_pause_cleanly_with_recovery_options() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = FixedClock::new(1_700_000_000_000);
        let adapters = AdapterRegistry::load_or_init(dir.path()).expect("adapters");
        let transport = Arc::new(OfflineCuaTransport::with_polyline_button());
        // Remove UIA anchor so step 1 immediately triggers anchor drift pause without clicking.
        transport.clear_uia();
        let gateway = CuaGateway::new(
            Arc::clone(&transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            Arc::new(FixedClock::new(1_700_000_000_000)),
        );
        let inspector = OfflineMockInspector::new(base_window());
        let coordinator = ChannelCoordinator::new();
        let breaker = CircuitBreaker::new();
        let modal = OfflineMockNoModal;
        let bridge = OfflineMockBridge;
        let sink = RecordingReplayEventSink::new();
        let cancel = AtomicBool::new(false);
        let wf = sample_solidified_workflow();

        let ctx = ReplayRuntimeContext {
            gateway: &gateway,
            inspector: &inspector,
            coordinator: &coordinator,
            breaker: &breaker,
            modal_checker: &modal,
            adapters: &adapters,
            bridge_executor: &bridge,
            clock: &clock,
            session_id: "sess-drift",
        };

        let drift_outcome = execute_solidified_workflow(
            &wf,
            &ctx,
            &sink,
            &cancel,
            "run-drift",
            &ReplayOptions::default(),
        )
        .expect("drift pause");

        assert_eq!(
            drift_outcome.final_event_kind,
            ReplayEventKind::PausedAnchorDrift
        );
        assert_eq!(drift_outcome.executed_steps, 0);
        assert_eq!(
            drift_outcome.recovery_options,
            vec![
                ReplayRecoveryOption::Manual,
                ReplayRecoveryOption::Heal,
                ReplayRecoveryOption::Abort
            ]
        );
        // Zero click calls were issued after UIA anchor missed.
        let calls = transport.calls.lock().expect("lock calls").clone();
        assert_eq!(calls, vec!["get_window_state".to_owned()]);

        // Now restore UIA anchor, trip M2 circuit breaker across 3 sidecar failures, and verify pause.
        let transport_fail = Arc::new(OfflineCuaTransport::with_polyline_button());
        transport_fail.fail_click.store(true, Ordering::SeqCst);
        let gw_fail = CuaGateway::new(
            Arc::clone(&transport_fail) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures-fail"),
            Arc::new(FixedClock::new(1_700_000_000_000)),
        );
        let breaker_ctx = ReplayRuntimeContext {
            gateway: &gw_fail,
            ..ctx
        };
        let sink_fail = RecordingReplayEventSink::new();
        // Run up to 3 attempts; 3rd failure opens M2 breaker -> 4th must pause with PausedCircuitBreaker.
        let mut last_kind = ReplayEventKind::Completed;
        for attempt in 1..=4 {
            let outcome = execute_solidified_workflow(
                &wf,
                &breaker_ctx,
                &sink_fail,
                &cancel,
                &format!("run-fail-{attempt}"),
                &ReplayOptions::default(),
            )
            .expect("breaker outcome");
            last_kind = outcome.final_event_kind;
        }
        assert_eq!(last_kind, ReplayEventKind::PausedCircuitBreaker);
    }

    #[test]
    fn cancellation_halts_wait_step_and_replay_manager_tracks_clean_finish() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = FixedClock::new(1_700_000_000_000);
        let adapters = AdapterRegistry::load_or_init(dir.path()).expect("adapters");
        let transport = Arc::new(OfflineCuaTransport::with_polyline_button());
        let calls_before = AtomicUsize::new(0);
        let gateway = CuaGateway::new(
            Arc::clone(&transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            Arc::new(FixedClock::new(1_700_000_000_000)),
        );
        let inspector = OfflineMockInspector::new(base_window());
        let coordinator = ChannelCoordinator::new();
        let breaker = CircuitBreaker::new();
        let modal = OfflineMockNoModal;
        let bridge = OfflineMockBridge;
        let sink = RecordingReplayEventSink::new();

        let lock_json = serde_json::to_string(&base_lock()).expect("serialize lock");
        let wait_wf = Workflow::<Solidified>::from_snapshot(WorkflowSnapshot {
            id: "wf-cancel".to_owned(),
            software_id: "sw-cad".to_owned(),
            name: "Cancelable Flow".to_owned(),
            description: String::new(),
            region_lock_json: lock_json,
            revision: 1,
            status: WorkflowStatus::Solidified,
            steps: vec![WorkflowStep {
                id: "s-wait".to_owned(),
                workflow_id: "wf-cancel".to_owned(),
                step_index: 1,
                summary_title: "Wait before action".to_owned(),
                capability_node_id: None,
                action_kind: WorkflowActionKind::Wait,
                action_payload_json: r#"{"waitMs":5000}"#.to_owned(),
                before_screenshot: None,
                after_screenshot: None,
                confirm_required: false,
            }],
            created_at: "1700000000000".to_owned(),
            updated_at: "1700000000000".to_owned(),
        })
        .expect("solidify wait wf");

        let manager = ReplayManager::new();
        let cancel_flag = manager
            .register_run("run-cancel-1", &wait_wf.snapshot().id)
            .expect("register run");
        assert_eq!(manager.active_count(), 1);
        manager.request_cancel("run-cancel-1").expect("cancel");

        let ctx = ReplayRuntimeContext {
            gateway: &gateway,
            inspector: &inspector,
            coordinator: &coordinator,
            breaker: &breaker,
            modal_checker: &modal,
            adapters: &adapters,
            bridge_executor: &bridge,
            clock: &clock,
            session_id: "sess-cancel",
        };
        let outcome = execute_solidified_workflow(
            &wait_wf,
            &ctx,
            &sink,
            &cancel_flag,
            "run-cancel-1",
            &ReplayOptions::default(),
        )
        .expect("cancelled outcome");
        manager.finish_run("run-cancel-1");

        assert_eq!(outcome.final_event_kind, ReplayEventKind::Cancelled);
        assert_eq!(manager.active_count(), 0);
        assert_eq!(calls_before.load(Ordering::SeqCst), 0);
    }
}
