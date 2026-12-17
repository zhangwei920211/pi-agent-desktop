use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::honey::adapters::AdapterRegistry;
use crate::honey::cua_gateway::{CropRegion, CuaActionTarget, CuaGateway};
use crate::honey::ecosystem_bridge::{
    invoke_ecosystem_bridge, ChannelCoordinator, CircuitBreaker, EcosystemBridgePort,
    EcosystemBridgeRequest, ModalCheckPort,
};
use crate::honey::error::{Clock, HoneyError, HoneyResult};
use crate::honey::harness::{
    GuardedActionKind, GuardedActionReceipt, GuardedActionRequest, Locked, RegionSession,
};
use crate::honey::region::{UiaElementSummary, WindowInspectorPort};
use crate::honey::region_picker::inspect_region_uia_via_gateway;
use crate::honey::workflow_graph::{Solidified, Workflow, WorkflowActionKind, WorkflowStep};

/// Tauri event channel pushed during `蓄势待发` replay execution (`SPEC-M3` 3.3).
pub const REPLAY_EVENT_NAME: &str = "honey://replay-progress";

/// Maximum consecutive replay execution failures before pausing (`SPEC-M3` 2).
pub const MAX_REPLAY_CONSECUTIVE_FAILURES: u32 = 3;

const MAX_WAIT_STEP_MS: u64 = 30_000;

/// Options customizing a single deterministic workflow replay invocation.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "camelCase")]
pub struct ReplayOptions {
    pub dry_run: Option<bool>,
    pub stop_at_step: Option<u32>,
    // Legacy IPC fields remain decodable so the start command can reject
    // caller-provided resume state. Confirmation is internal and ID-based.
    pub skip_confirm_prompts: Option<bool>,
    #[serde(default)]
    pub start_at_step: Option<u32>,
    #[serde(default)]
    pub confirmed_step_index: Option<u32>,
    #[serde(default)]
    pub approval: Option<crate::honey::harness::BoundApproval>,
}

impl ReplayOptions {
    pub(super) fn validate_initial(&self) -> HoneyResult<()> {
        if self.skip_confirm_prompts == Some(true)
            || self.start_at_step.is_some()
            || self.confirmed_step_index.is_some()
        {
            return Err(HoneyError::InvalidInput(
                "a new replay must start at the beginning and honor step confirmations".to_owned(),
            ));
        }
        Ok(())
    }
}

/// User decision when resuming a paused `蓄势待发` replay run (`C2`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplayResumeDecision {
    Confirm,
    Skip,
    RetryFromStep { step_index: u32 },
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

impl ReplayEventKind {
    pub(super) fn is_pause(self) -> bool {
        matches!(
            self,
            Self::PausedConfirm | Self::PausedAnchorDrift | Self::PausedCircuitBreaker
        )
    }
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
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayRunOutcome {
    pub run_id: String,
    pub workflow_id: String,
    pub executed_steps: u32,
    pub final_event_kind: ReplayEventKind,
    pub latest_screenshot: Option<String>,
    pub paused_reason: Option<String>,
    pub paused_step_index: Option<u32>,
    pub rebound_lock: Option<crate::honey::region::ActiveRegionLock>,
    pub recovery_options: Vec<ReplayRecoveryOption>,
    pub verified_mutating_steps: u32,
    pub unverified_mutating_steps: u32,
    pub before_evidence: Option<String>,
    pub after_evidence: Option<String>,
    pub step_journal: Vec<crate::honey::workflow_repo::ReplayStepJournalEntry>,
}

/// Maps a replay outcome onto the 8 distinct M5 lifecycle states:
/// `validated_only`, `started`, `pending_approval`, `paused`, `verified_completed`,
/// `failed`, `unknown`, `cancelled`.
/// Legacy workflows lacking post-state verification never report `verified_completed`.
pub fn classify_replay_lifecycle(outcome: &ReplayRunOutcome, dry_run: bool) -> &'static str {
    match outcome.final_event_kind {
        ReplayEventKind::Completed if dry_run => "validated_only",
        ReplayEventKind::Completed if outcome.unverified_mutating_steps > 0 => "paused",
        ReplayEventKind::Completed => "verified_completed",
        ReplayEventKind::Cancelled => "cancelled",
        ReplayEventKind::PausedConfirm => "pending_approval",
        ReplayEventKind::PausedAnchorDrift | ReplayEventKind::PausedCircuitBreaker => "paused",
        ReplayEventKind::Failed => "failed",
        ReplayEventKind::Started
        | ReplayEventKind::StepRunning
        | ReplayEventKind::StepCompleted => "started",
    }
}

/// Decision produced when recovering an interrupted replay run from its persisted step journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotentRecoveryPlan {
    ResumeFromStep {
        step_index: u32,
        skipped_committed: Vec<String>,
        promoted_by_readback: Vec<String>,
    },
    AllCommitted {
        skipped_committed: Vec<String>,
        promoted_by_readback: Vec<String>,
    },
    PauseManualVerify {
        step_id: String,
        step_index: u32,
        reason: String,
    },
}

/// Idempotent crash-point recovery (`M5-2`): skips already-committed steps and
/// always runs readback verification on steps left in `dispatched` before retrying.
pub fn plan_idempotent_recovery<F>(
    journal: &[crate::honey::workflow_repo::ReplayStepJournalEntry],
    steps: &[WorkflowStep],
    mut readback: F,
) -> IdempotentRecoveryPlan
where
    F: FnMut(
        &WorkflowStep,
        &crate::honey::workflow_repo::ReplayStepJournalEntry,
    ) -> Result<bool, String>,
{
    let mut skipped_committed = Vec::new();
    let mut promoted_by_readback = Vec::new();
    for step in steps {
        let entry = journal.iter().rev().find(|e| e.step_id == step.id);
        match entry {
            Some(e) if e.phase == "committed" => {
                skipped_committed.push(step.id.clone());
            }
            Some(e) if e.phase == "dispatched" => match readback(step, e) {
                Ok(true) => {
                    promoted_by_readback.push(step.id.clone());
                }
                Ok(false) => {
                    return IdempotentRecoveryPlan::PauseManualVerify {
                        step_id: step.id.clone(),
                        step_index: step.step_index,
                        reason: format!(
                            "crash recovery readback did not verify step {}; manual check required",
                            step.step_index
                        ),
                    };
                }
                Err(err) => {
                    return IdempotentRecoveryPlan::PauseManualVerify {
                        step_id: step.id.clone(),
                        step_index: step.step_index,
                        reason: format!(
                            "crash recovery readback errored on step {}: {err}",
                            step.step_index
                        ),
                    };
                }
            },
            _ => {
                return IdempotentRecoveryPlan::ResumeFromStep {
                    step_index: step.step_index,
                    skipped_committed,
                    promoted_by_readback,
                };
            }
        }
    }
    IdempotentRecoveryPlan::AllCommitted {
        skipped_committed,
        promoted_by_readback,
    }
}

/// Abstract sink receiving [`ReplayProgressEvent`] updates (Tauri Emitter in prod, Vec in tests).
pub trait ReplayEventSink: Send + Sync {
    fn emit(&self, event: ReplayProgressEvent);
}

/// Production event sink pushing replay progress to all Tauri webview listeners.
pub struct TauriReplayEventSink<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    pending_terminal: Mutex<Option<ReplayProgressEvent>>,
}

impl<R: tauri::Runtime> TauriReplayEventSink<R> {
    pub fn new(app: tauri::AppHandle<R>) -> Self {
        Self {
            app,
            pending_terminal: Mutex::new(None),
        }
    }

    pub(super) fn take_pending_terminal(&self) -> Option<ReplayProgressEvent> {
        self.pending_terminal.lock().ok()?.take()
    }

    pub(super) fn publish(&self, event: ReplayProgressEvent) {
        use tauri::Emitter as _;
        let _ = self.app.emit(REPLAY_EVENT_NAME, &event);
    }
}

impl<R: tauri::Runtime> ReplayEventSink for TauriReplayEventSink<R> {
    fn emit(&self, event: ReplayProgressEvent) {
        if event.event_kind.is_pause()
            || matches!(
                event.event_kind,
                ReplayEventKind::Completed | ReplayEventKind::Cancelled | ReplayEventKind::Failed
            )
        {
            // Terminal progress releases the UI's navigation guard; publish only after cleanup.
            if let Ok(mut terminal) = self.pending_terminal.lock() {
                *terminal = Some(event);
            }
        } else {
            self.publish(event);
        }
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
        let mut guard = self
            .active_runs
            .lock()
            .map_err(|err| HoneyError::Internal(format!("replay manager mutex poisoned: {err}")))?;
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
        let guard = self
            .active_runs
            .lock()
            .map_err(|err| HoneyError::Internal(format!("replay manager mutex poisoned: {err}")))?;
        let Some(entry) = guard.get(trimmed) else {
            return Err(HoneyError::InvalidInput(format!(
                "replay run `{trimmed}` is not active"
            )));
        };
        entry.cancel_flag.store(true, Ordering::SeqCst);
        Ok(entry.workflow_id.clone())
    }

    /// Removes a finished/paused/cancelled run entry from active tracking.
    pub fn cancel_all(&self) {
        if let Ok(runs) = self.active_runs.lock() {
            for run in runs.values() {
                run.cancel_flag.store(true, Ordering::SeqCst);
            }
        }
    }

    pub fn finish_run(&self, run_id: &str) {
        if let Ok(mut guard) = self.active_runs.lock() {
            guard.remove(run_id);
        }
    }

    pub fn is_active(&self, run_id: &str) -> HoneyResult<bool> {
        self.active_runs
            .lock()
            .map(|runs| runs.contains_key(run_id))
            .map_err(|_| HoneyError::Internal("replay registry unavailable".into()))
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
    uia_role: Option<String>,
    uia_automation_id: Option<String>,
    use_invoke: bool,
    bridge_adapter_id: Option<String>,
    bridge_operation: Option<String>,
    bridge_params_json: Option<String>,
    preferred_engine: Option<String>,
    bridge_user_audited: bool,
    /// OSWorld-style post-state expectation. When present, replay runs
    /// `CuaGateway.verify_state_conservative` after the step executes and
    /// fails/pauses the run if the machine state does not satisfy it.
    post_state_expect: Option<Vec<Value>>,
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
    let wait_ms = obj
        .get("waitMs")
        .or_else(|| obj.get("ms"))
        .and_then(Value::as_u64);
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
        uia_role: read_opt_str(obj, &["uiaRole", "role"]),
        uia_automation_id: read_opt_str(obj, &["uiaAutomationId", "automationId"]),
        use_invoke: obj
            .get("useInvoke")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        bridge_adapter_id: read_opt_str(obj, &["bridgeAdapterId", "adapterId"]),
        bridge_operation: read_opt_str(obj, &["bridgeOperation", "operation"]),
        bridge_params_json,
        preferred_engine: match obj.get("preferredEngine") {
            None if !obj.contains_key("engineContractVersion") => None,
            Some(Value::String(id)) if super::engines::IDS.contains(&id.as_str()) => {
                Some(id.clone())
            }
            _ => {
                return Err(HoneyError::InvalidInput(format!(
                    "step {} missing or invalid preferredEngine",
                    step.step_index
                )))
            }
        },
        bridge_user_audited: obj
            .get("bridgeUserAudited")
            .or_else(|| obj.get("userAudited"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || read_opt_str(obj, &["auditedAt", "audited_at"]).is_some(),
        post_state_expect: obj
            .get("verifyState")
            .or_else(|| obj.get("expectPostState"))
            .and_then(Value::as_array)
            .cloned(),
    })
}

enum UiaAnchorMatch<'a> {
    Matched(&'a UiaElementSummary),
    Missing,
    Ambiguous(usize),
}

fn match_uia_anchor<'a>(
    elements: &'a [UiaElementSummary],
    payload: &ParsedStepPayload,
) -> UiaAnchorMatch<'a> {
    let mut best_score = 0_u32;
    let mut best: Vec<&'a UiaElementSummary> = Vec::new();

    for el in elements {
        let mut score = 0_u32;
        if let Some(ref auto_id) = payload.uia_automation_id {
            if el.automation_id.as_deref() != Some(auto_id.as_str()) {
                continue;
            }
            score = score.saturating_add(100);
        }
        if let Some(ref name) = payload.uia_name {
            if el.name == *name {
                score = score.saturating_add(40);
            } else if el.name.eq_ignore_ascii_case(name) {
                score = score.saturating_add(25);
            }
        }
        if let Some(ref role) = payload.uia_role {
            if el.role.eq_ignore_ascii_case(role) && score > 0 {
                score = score.saturating_add(20);
            }
        }
        if score == 0
            && payload.uia_automation_id.is_none()
            && payload.uia_name.is_none()
            && payload.uia_token.as_deref() == Some(el.element_token.as_str())
        {
            score = 10;
        }
        if score == 0 {
            continue;
        }
        if score > best_score {
            best_score = score;
            best.clear();
            best.push(el);
        } else if score == best_score {
            best.push(el);
        }
    }

    match best.len() {
        0 => UiaAnchorMatch::Missing,
        1 => UiaAnchorMatch::Matched(best[0]),
        n => UiaAnchorMatch::Ambiguous(n),
    }
}

fn has_uia_anchor_hint(payload: &ParsedStepPayload) -> bool {
    payload.uia_token.is_some() || payload.uia_automation_id.is_some() || payload.uia_name.is_some()
}

struct PauseContext<'a> {
    run_id: &'a str,
    workflow_id: &'a str,
    total_steps: u32,
    executed_steps: u32,
    latest_screenshot: Option<String>,
    rebound_lock: Option<crate::honey::region::ActiveRegionLock>,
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
        paused_step_index: Some(step.step_index),
        rebound_lock: pause.rebound_lock,
        recovery_options,
        verified_mutating_steps: 0,
        unverified_mutating_steps: 0,
        before_evidence: None,
        after_evidence: None,
        step_journal: Vec::new(),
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
    confirmed_step_id: Option<&str>,
) -> HoneyResult<ReplayRunOutcome> {
    let snapshot = workflow.snapshot();
    let workflow_id = snapshot.id.clone();
    let steps = workflow.ordered_steps();
    let total_steps = u32::try_from(steps.len()).unwrap_or(u32::MAX);
    let start_at = opts.start_at_step.unwrap_or(1).max(1);
    let mut executed_steps = 0_u32;
    let mut verified_mutating_steps = 0_u32;
    let mut unverified_mutating_steps = 0_u32;
    let mut before_evidence: Option<String> = None;
    let mut after_evidence: Option<String> = None;
    let mut step_journal: Vec<crate::honey::workflow_repo::ReplayStepJournalEntry> = Vec::new();
    let mut latest_screenshot: Option<String> = None;

    sink.emit(ReplayProgressEvent {
        run_id: run_id.to_owned(),
        workflow_id: workflow_id.clone(),
        step_id: None,
        step_index: None,
        total_steps,
        event_kind: ReplayEventKind::Started,
        message: format!(
            "starting 0-LLM replay for `{}` (rev {}, start_at={start_at})",
            snapshot.name, snapshot.revision
        ),
        before_screenshot: None,
        after_screenshot: None,
        recovery_options: Vec::new(),
        unix_ms: ctx.clock.now_unix_ms(),
    });

    let rebound_lock =
        match RegionSession::rebind_region_lock(workflow.region_lock(), ctx.inspector) {
            Ok(lock) => lock,
            Err(err) => {
                if let Some(first_step) = steps.iter().find(|s| {
                    s.step_index >= start_at
                        && opts.stop_at_step.is_none_or(|stop| s.step_index <= stop)
                }) {
                    return Ok(build_paused_outcome(
                        PauseContext {
                            run_id,
                            workflow_id: &workflow_id,
                            total_steps,
                            executed_steps,
                            latest_screenshot,
                            rebound_lock: None,
                            sink,
                            clock: ctx.clock,
                        },
                        first_step,
                        ReplayEventKind::PausedAnchorDrift,
                        format!("cross-session window rebind failed: {err}"),
                    ));
                }
                return Err(err);
            }
        };
    let mut session = RegionSession::new().lock(rebound_lock.clone())?;

    let mut previous_steps = 0_u32;
    for step in steps {
        if step.step_index < start_at {
            previous_steps = previous_steps.saturating_add(1);
            continue;
        }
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
                paused_step_index: Some(step.step_index),
                rebound_lock: Some(rebound_lock),
                recovery_options: Vec::new(),
                verified_mutating_steps,
                unverified_mutating_steps,
                before_evidence,
                after_evidence,
                step_journal,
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
                    rebound_lock: Some(session.lock_ref().clone()),
                    sink,
                    clock: ctx.clock,
                },
                step,
                ReplayEventKind::PausedAnchorDrift,
                format!("window anchor drift on step {}: {err}", step.step_index),
            ));
        }

        if step.confirm_required && confirmed_step_id != Some(step.id.as_str()) {
            return Ok(build_paused_outcome(
                PauseContext {
                    run_id,
                    workflow_id: &workflow_id,
                    total_steps,
                    executed_steps,
                    latest_screenshot,
                    rebound_lock: Some(session.lock_ref().clone()),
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
        // Existing workflows were authored against CUA. Never switch a replay write by scoring.
        ctx.gateway
            .pin_engine(payload.preferred_engine.as_deref().unwrap_or("cua"))?;

        // Pre-step 2: inspect UIA anchors strictly inside `allowed_rect` when locator hints exist.
        let mut matched_uia: Option<UiaElementSummary> = None;
        if step.action_kind != WorkflowActionKind::Wait && has_uia_anchor_hint(&payload) {
            match inspect_region_uia_via_gateway(ctx.gateway, ctx.session_id, &active_lock) {
                Ok(elements) => match match_uia_anchor(&elements, &payload) {
                    UiaAnchorMatch::Matched(found) => {
                        matched_uia = Some(found.clone());
                    }
                    UiaAnchorMatch::Missing => {
                        return Ok(build_paused_outcome(
                            PauseContext {
                                run_id,
                                workflow_id: &workflow_id,
                                total_steps,
                                executed_steps,
                                latest_screenshot,
                                rebound_lock: Some(active_lock.clone()),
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
                    UiaAnchorMatch::Ambiguous(count) => {
                        return Ok(build_paused_outcome(
                            PauseContext {
                                run_id,
                                workflow_id: &workflow_id,
                                total_steps,
                                executed_steps,
                                latest_screenshot,
                                rebound_lock: Some(active_lock.clone()),
                                sink,
                                clock: ctx.clock,
                            },
                            step,
                            ReplayEventKind::PausedAnchorDrift,
                            format!(
                                "ambiguous UIA anchor ({count} equal-score candidates) for step {} (`{}`)",
                                step.step_index, step.summary_title
                            ),
                        ));
                    }
                },
                Err(err) => {
                    return Ok(build_paused_outcome(
                        PauseContext {
                            run_id,
                            workflow_id: &workflow_id,
                            total_steps,
                            executed_steps,
                            latest_screenshot,
                            rebound_lock: Some(active_lock.clone()),
                            sink,
                            clock: ctx.clock,
                        },
                        step,
                        ReplayEventKind::PausedAnchorDrift,
                        format!(
                            "UIA anchor verification failed on step {}: {err}",
                            step.step_index
                        ),
                    ));
                }
            }
        }

        if opts.dry_run.unwrap_or(false) {
            executed_steps = executed_steps.saturating_add(1);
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
                    user_audited: payload.bridge_user_audited,
                };
                let _lease = super::input_arbiter::acquire(super::input_arbiter::epoch())?;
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
                            consent_token: None,
                            approval: None,
                        };
                        session
                            .with_cua_lease(
                                ctx.coordinator,
                                ctx.breaker,
                                ctx.modal_checker,
                                |session| {
                                    ensure_replay_focus(
                                        session,
                                        ctx,
                                        &req.action,
                                        matched_uia.as_ref(),
                                    )?;
                                    session.execute_guarded_action(
                                        ctx.gateway,
                                        ctx.inspector,
                                        ctx.session_id,
                                        &req,
                                        matched_uia.as_ref(),
                                    )
                                },
                            )
                            .map(Some)
                    }
                    Err(err) => Err(err),
                }
            }
        };

        match step_result {
            Ok(maybe_receipt) => {
                executed_steps = executed_steps.saturating_add(1);
                let (before_path, after_path) = match maybe_receipt {
                    Some(receipt) => {
                        latest_screenshot = Some(receipt.post_capture.file_path.clone());
                        (
                            Some(receipt.pre_capture.file_path),
                            Some(receipt.post_capture.file_path),
                        )
                    }
                    None => (
                        step.before_screenshot.clone(),
                        step.after_screenshot.clone(),
                    ),
                };

                // OSWorld-style post-state assertion: when the step declares a
                // `verifyState`/`expectPostState` expectation, run the conservative
                // verifier against the machine state after execution. An
                // unsatisfied (or untrusted) post-state pauses the run instead of
                // silently treating the step as a success.
                let post_state_note = match payload.post_state_expect.clone() {
                    Some(expect) if !expect.is_empty() => {
                        let expected_bounds = CropRegion {
                            x: active_lock.allowed_rect.x,
                            y: active_lock.allowed_rect.y,
                            width: active_lock.allowed_rect.width,
                            height: active_lock.allowed_rect.height,
                        };
                        match ctx.gateway.verify_state_conservative(
                            ctx.session_id,
                            active_lock.target_pid,
                            active_lock.target_hwnd,
                            expect,
                            expected_bounds,
                            12.0,
                        ) {
                            Ok(evaluation) if evaluation.verified => {
                                Some(format!("post-state verified: {}", evaluation.summary))
                            }
                            Ok(evaluation) => {
                                return Ok(build_paused_outcome(
                                    PauseContext {
                                        run_id,
                                        workflow_id: &workflow_id,
                                        total_steps,
                                        executed_steps,
                                        latest_screenshot,
                                        rebound_lock: Some(active_lock.clone()),
                                        sink,
                                        clock: ctx.clock,
                                    },
                                    step,
                                    ReplayEventKind::PausedAnchorDrift,
                                    format!(
                                        "post-state verification failed on step {}: {}",
                                        step.step_index, evaluation.summary
                                    ),
                                ));
                            }
                            Err(err) => {
                                return Ok(build_paused_outcome(
                                    PauseContext {
                                        run_id,
                                        workflow_id: &workflow_id,
                                        total_steps,
                                        executed_steps,
                                        latest_screenshot,
                                        rebound_lock: Some(active_lock.clone()),
                                        sink,
                                        clock: ctx.clock,
                                    },
                                    step,
                                    ReplayEventKind::PausedAnchorDrift,
                                    format!(
                                        "post-state verification errored on step {}: {err}",
                                        step.step_index
                                    ),
                                ));
                            }
                        }
                    }
                    _ => None,
                };

                let post_verified = post_state_note.is_some();
                let is_mutating_step = step.action_kind != WorkflowActionKind::Wait;
                if is_mutating_step && !opts.dry_run.unwrap_or(false) {
                    if post_verified {
                        verified_mutating_steps = verified_mutating_steps.saturating_add(1);
                    } else {
                        unverified_mutating_steps = unverified_mutating_steps.saturating_add(1);
                    }
                }
                if before_evidence.is_none() {
                    before_evidence = before_path.clone();
                }
                if after_path.is_some() {
                    after_evidence = after_path.clone();
                }
                step_journal.push(crate::honey::workflow_repo::ReplayStepJournalEntry {
                    step_id: step.id.clone(),
                    step_index: step.step_index,
                    idempotency_key: format!("{run_id}:{}:{}", step.id, step.step_index),
                    phase: "committed".to_owned(),
                    before_evidence: before_path.clone(),
                    after_evidence: after_path.clone(),
                    verified: post_verified,
                    updated_at_ms: ctx.clock.now_unix_ms(),
                });

                sink.emit(ReplayProgressEvent {
                    run_id: run_id.to_owned(),
                    workflow_id: workflow_id.clone(),
                    step_id: Some(step.id.clone()),
                    step_index: Some(step.step_index),
                    total_steps,
                    event_kind: ReplayEventKind::StepCompleted,
                    message: match post_state_note {
                        Some(note) => {
                            format!(
                                "completed step {}: {} ({note})",
                                step.step_index, step.summary_title
                            )
                        }
                        None => {
                            format!("completed step {}: {}", step.step_index, step.summary_title)
                        }
                    },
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
                        rebound_lock: Some(session.lock_ref().clone()),
                        sink,
                        clock: ctx.clock,
                    },
                    step,
                    ReplayEventKind::PausedAnchorDrift,
                    msg,
                ));
            }
            Err(err) => {
                let breaker_tripped = matches!(err, HoneyError::CircuitOpen(_));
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
                let reason = format!("step {} failed: {err}", step.step_index);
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
                    paused_step_index: Some(step.step_index),
                    rebound_lock: Some(session.lock_ref().clone()),
                    recovery_options,
                    verified_mutating_steps,
                    unverified_mutating_steps,
                    before_evidence,
                    after_evidence,
                    step_journal,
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
            paused_step_index: None,
            rebound_lock: Some(session.lock_ref().clone()),
            recovery_options: Vec::new(),
            verified_mutating_steps,
            unverified_mutating_steps,
            before_evidence,
            after_evidence,
            step_journal,
        });
    }

    // The progress message spans resumes, while the outcome counts this invocation only.
    let completed = previous_steps.saturating_add(executed_steps);
    sink.emit(ReplayProgressEvent {
        run_id: run_id.to_owned(),
        workflow_id: workflow_id.clone(),
        step_id: None,
        step_index: None,
        total_steps,
        event_kind: ReplayEventKind::Completed,
        message: format!("completed {completed}/{total_steps} steps with 0 LLM calls"),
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
        paused_reason: if !opts.dry_run.unwrap_or(false) && unverified_mutating_steps > 0 {
            Some(
                "manual_verification_required: workflow steps lack post-state verification"
                    .to_owned(),
            )
        } else {
            None
        },
        paused_step_index: None,
        rebound_lock: Some(session.lock_ref().clone()),
        recovery_options: if !opts.dry_run.unwrap_or(false) && unverified_mutating_steps > 0 {
            vec![ReplayRecoveryOption::Manual]
        } else {
            Vec::new()
        },
        verified_mutating_steps,
        unverified_mutating_steps,
        before_evidence,
        after_evidence,
        step_journal,
    })
}

fn replay_foreground_hwnd() -> Option<u64> {
    #[cfg(windows)]
    {
        // SAFETY: GetForegroundWindow takes no pointers and only reads the current HWND.
        let hwnd = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        Some(hwnd.0 as usize as u64)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn can_handoff_replay_focus(
    inspector: &dyn WindowInspectorPort,
    focused: Option<u64>,
    foreground: impl FnOnce() -> Option<u64>,
) -> HoneyResult<bool> {
    let hwnd = match focused {
        Some(hwnd) => hwnd,
        None => match foreground() {
            Some(0) => return Ok(true),
            Some(hwnd) => hwnd,
            None => return Ok(false),
        },
    };
    Ok(inspector
        .inspect_window(hwnd)
        .map_err(|err| HoneyError::OutOfRegion(format!("cannot verify focus owner: {err}")))?
        .is_some_and(|window| window.hwnd == hwnd && window.pid == std::process::id()))
}

fn ensure_replay_focus(
    session: &mut RegionSession<Locked>,
    ctx: &ReplayRuntimeContext<'_>,
    action: &GuardedActionKind,
    uia: Option<&UiaElementSummary>,
) -> HoneyResult<()> {
    let focused_hwnd = || {
        ctx.inspector
            .focused_element()
            .map(|focus| focus.map(|element| element.hwnd))
            .map_err(|err| HoneyError::OutOfRegion(format!("cannot inspect replay focus: {err}")))
    };
    let focused = focused_hwnd()?;
    let lock = session.lock_ref();
    if focused == Some(lock.target_hwnd) {
        return Ok(());
    }
    if lock.target_pid == std::process::id()
        || !can_handoff_replay_focus(ctx.inspector, focused, replay_foreground_hwnd)?
    {
        return Err(HoneyError::OutOfRegion(format!(
            "cannot hand off replay focus from hwnd={focused:?}, expected locked hwnd={}",
            lock.target_hwnd
        )));
    }

    let win = session.reanchor_and_validate_window(ctx.inspector)?;
    session.validate_action_payload(action, uia)?;
    let lock = session.lock_ref();
    ctx.gateway
        .bring_to_front(
            &CuaActionTarget::window(lock.target_pid, lock.target_hwnd),
            win.bounds.to_crop_region(),
            lock.allowed_rect.to_crop_region(),
        )
        .map_err(|err| HoneyError::OutOfRegion(format!("replay focus handoff failed: {err}")))?;
    let deadline = std::time::Instant::now() + Duration::from_millis(100);
    loop {
        match focused_hwnd()? {
            Some(hwnd) if hwnd == lock.target_hwnd => return Ok(()),
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                return Err(HoneyError::OutOfRegion(
                    "locked window did not regain focus".into(),
                ))
            }
        }
    }
}

fn resolve_target_point(
    payload: &ParsedStepPayload,
    matched_uia: Option<&UiaElementSummary>,
    allowed_rect: &crate::honey::region::ScreenRect,
) -> HoneyResult<(i32, i32)> {
    if let Some(el) = matched_uia {
        return Ok(el.bounds.center());
    }
    if has_uia_anchor_hint(payload) {
        return Err(HoneyError::InvalidInput(
            "pointer step requires its live UIA anchor".to_owned(),
        ));
    }
    if let (Some(rx), Some(ry)) = (payload.rx, payload.ry) {
        return Ok((
            allowed_rect.x.saturating_add(rx),
            allowed_rect.y.saturating_add(ry),
        ));
    }
    if let (Some(x), Some(y)) = (payload.x, payload.y) {
        return Ok((x, y));
    }
    Err(HoneyError::InvalidInput(
        "coordinate-only pointer step requires relative (rx, ry) or physical (x, y)".to_owned(),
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
            if keys.len() == 1 {
                Ok(GuardedActionKind::PressKey {
                    key: keys[0].clone(),
                })
            } else {
                Ok(GuardedActionKind::Hotkey { keys })
            }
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
    use crate::honey::region::{ActiveRegionLock, FocusedElementInfo, ScreenRect, WindowSnapshot};
    use crate::honey::workflow_graph::{WorkflowSnapshot, WorkflowStatus};

    struct OfflineMockInspector {
        snapshot: Mutex<Option<WindowSnapshot>>,
        other_foreground: Mutex<Option<WindowSnapshot>>,
    }

    impl OfflineMockInspector {
        fn new(snapshot: WindowSnapshot) -> Self {
            Self {
                snapshot: Mutex::new(Some(snapshot)),
                other_foreground: Mutex::default(),
            }
        }
    }

    impl WindowInspectorPort for OfflineMockInspector {
        fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
            if let Some(other) = self.other_foreground.lock().expect("foreground").as_ref() {
                if hwnd == other.hwnd {
                    return Ok(Some(other.clone()));
                }
            }
            let guard = self.snapshot.lock().expect("lock inspector");
            Ok(guard.as_ref().filter(|w| w.hwnd == hwnd).cloned())
        }

        fn focused_element(&self) -> HoneyResult<Option<FocusedElementInfo>> {
            let other = self.other_foreground.lock().expect("foreground");
            let guard = self.snapshot.lock().expect("lock inspector");
            Ok(other
                .as_ref()
                .or(guard.as_ref())
                .map(|w| FocusedElementInfo {
                    hwnd: w.hwnd,
                    bounds: ScreenRect {
                        x: w.bounds.x + 120,
                        y: w.bounds.y + 120,
                        width: 40,
                        height: 20,
                    },
                }))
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

    enum Handoff {
        Restore(Arc<OfflineMockInspector>),
        Fail,
        NoChange,
    }

    struct OfflineCuaTransport {
        handoff: Handoff,
        pins: Mutex<Vec<String>>,
        writes: Mutex<Vec<(String, Value)>>,
        uia_elements: Mutex<Vec<Value>>,
        fail_click: AtomicBool,
        /// Verdict returned for `verify_state` calls: `0` = off (default passthrough),
        /// `1` = Satisfied, `2` = Unsatisfied.
        verify_outcome: AtomicUsize,
        calls: Mutex<Vec<String>>,
    }

    impl OfflineCuaTransport {
        fn with_polyline_button() -> Self {
            Self {
                handoff: Handoff::Fail,
                pins: Mutex::default(),
                writes: Mutex::default(),
                uia_elements: Mutex::new(vec![serde_json::json!({
                    "element_token": "el-pline-1",
                    "name": "Polyline",
                    "role": "Button",
                    "automationId": "BtnPolyline",
                    "bounds": { "x": 130, "y": 130, "width": 48, "height": 28 },
                    "enabled": true
                })]),
                fail_click: AtomicBool::new(false),
                verify_outcome: AtomicUsize::new(0),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl CuaRpcTransport for OfflineCuaTransport {
        fn bring_to_front(&self, target: &CuaActionTarget) -> HoneyResult<()> {
            let lock = base_lock();
            assert_eq!(
                target,
                &CuaActionTarget::window(lock.target_pid, lock.target_hwnd)
            );
            self.calls
                .lock()
                .expect("calls")
                .push("bring_to_front".into());
            match &self.handoff {
                Handoff::Restore(inspector) => {
                    *inspector.other_foreground.lock().expect("foreground") = None;
                    Ok(())
                }
                Handoff::Fail => Err(HoneyError::ToolFailed("activation failed".into())),
                Handoff::NoChange => Ok(()),
            }
        }

        fn pin_engine(&self, engine: &str) -> HoneyResult<()> {
            self.pins.lock().expect("pins").push(engine.to_owned());
            Ok(())
        }

        fn send_request(&self, method: &str, params: Value) -> HoneyResult<Value> {
            let tool_name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(method)
                .to_owned();
            self.calls
                .lock()
                .expect("lock calls")
                .push(tool_name.clone());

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

            if tool_name == "verify_state" {
                return match self.verify_outcome.load(Ordering::SeqCst) {
                    1 => Ok(serde_json::json!({
                        "structuredContent": {
                            "status": "satisfied",
                            "stable": true,
                            "elapsed_ms": 1,
                            "samples": 1,
                            "predicates": []
                        }
                    })),
                    2 => Ok(serde_json::json!({
                        "structuredContent": {
                            "status": "unsatisfied",
                            "stable": true,
                            "elapsed_ms": 1,
                            "samples": 1,
                            "predicates": []
                        }
                    })),
                    _ => Ok(serde_json::json!({
                        "structuredContent": { "ok": true }
                    })),
                };
            }

            if matches!(tool_name.as_str(), "click" | "type_text") {
                let engine = self
                    .pins
                    .lock()
                    .expect("pins")
                    .last()
                    .cloned()
                    .expect("engine");
                self.writes.lock().expect("writes").push((engine, params));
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
            snapshot_file_path: None,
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
                    action_payload_json: r#"{"uiaAutomationId":"BtnPolyline","uiaName":"Polyline","uiaRole":"Button","rx":50,"ry":44}"#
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
    fn only_legacy_payloads_can_default_to_cua() {
        let mut step = sample_solidified_workflow().snapshot().steps[0].clone();
        assert!(parse_step_payload(&step)
            .expect("legacy step")
            .preferred_engine
            .is_none());
        for bad in ["null", "1", r#""""#, r#"" ""#, r#""unknown""#] {
            step.action_payload_json = format!(r#"{{"preferredEngine":{bad}}}"#);
            assert!(parse_step_payload(&step).is_err());
        }
        step.action_payload_json = r#"{"engineContractVersion":1}"#.into();
        assert!(parse_step_payload(&step).is_err());
        for id in crate::honey::engines::IDS {
            step.action_payload_json = format!(r#"{{"preferredEngine":"{id}"}}"#);
            assert_eq!(
                parse_step_payload(&step)
                    .expect("recorded step")
                    .preferred_engine
                    .as_deref(),
                Some(id)
            );
        }
    }

    #[test]
    fn replay_pointer_uses_live_anchor_or_explicit_coordinates() {
        let rect = base_lock().allowed_rect;
        let coordinates = ParsedStepPayload {
            rx: Some(50),
            ry: Some(44),
            ..Default::default()
        };
        assert_eq!(
            resolve_target_point(&coordinates, None, &rect).expect("resolve explicit coordinates"),
            (150, 144)
        );

        let anchored = ParsedStepPayload {
            uia_name: Some("Apply".to_owned()),
            ..coordinates
        };
        let live = UiaElementSummary {
            element_token: "live".to_owned(),
            name: "Apply".to_owned(),
            role: "Button".to_owned(),
            automation_id: None,
            bounds: ScreenRect {
                x: 200,
                y: 180,
                width: 24,
                height: 12,
            },
            clickable: true,
        };
        assert_eq!(
            build_guarded_action_kind(
                WorkflowActionKind::DoubleClick,
                &anchored,
                Some(&live),
                &rect
            )
            .expect("build double click action"),
            GuardedActionKind::DoubleClick { x: 212, y: 186 },
        );
        let invoke = ParsedStepPayload {
            use_invoke: true,
            ..anchored
        };
        assert_eq!(
            build_guarded_action_kind(WorkflowActionKind::Click, &invoke, Some(&live), &rect)
                .expect("build invoke element action"),
            GuardedActionKind::InvokeElement {
                element_token: "live".to_owned()
            },
        );
        assert!(
            build_guarded_action_kind(WorkflowActionKind::Click, &invoke, None, &rect).is_err()
        );
    }

    #[test]
    fn initial_replay_options_honor_confirmations_from_the_first_step() {
        assert!(ReplayOptions::default().validate_initial().is_ok());
        for opts in [
            ReplayOptions {
                skip_confirm_prompts: Some(true),
                ..Default::default()
            },
            ReplayOptions {
                start_at_step: Some(2),
                ..Default::default()
            },
            ReplayOptions {
                confirmed_step_index: Some(1),
                ..Default::default()
            },
        ] {
            assert!(opts.validate_initial().is_err());
        }
    }

    fn replay_confirmed_step(
        owner: u32,
        handoff: impl FnOnce(Arc<OfflineMockInspector>) -> Handoff,
        click_at: Option<(i32, i32)>,
    ) -> (ReplayEventKind, Vec<String>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let inspector = Arc::new(OfflineMockInspector::new(base_window()));
        *inspector.other_foreground.lock().expect("foreground") = Some(WindowSnapshot {
            hwnd: 0x3030,
            pid: owner,
            ..base_window()
        });
        let transport = Arc::new(OfflineCuaTransport {
            handoff: handoff(inspector.clone()),
            ..OfflineCuaTransport::with_polyline_button()
        });
        let gateway = CuaGateway::new(
            transport.clone(),
            dir.path().join("captures"),
            clock.clone(),
        );
        let ctx = ReplayRuntimeContext {
            gateway: &gateway,
            inspector: inspector.as_ref(),
            coordinator: &ChannelCoordinator::new(),
            breaker: &CircuitBreaker::with_clock(clock.clone()),
            modal_checker: &OfflineMockNoModal,
            adapters: &AdapterRegistry::load_or_init(dir.path()).expect("adapters"),
            bridge_executor: &OfflineMockBridge,
            clock: clock.as_ref(),
            session_id: "confirmed-replay",
        };
        let mut snapshot = sample_solidified_workflow().snapshot().clone();
        snapshot.steps[1].confirm_required = true;
        if let Some((rx, ry)) = click_at {
            snapshot.steps[1].action_kind = WorkflowActionKind::Click;
            snapshot.steps[1].action_payload_json =
                serde_json::json!({"rx":rx,"ry":ry}).to_string();
        }
        let workflow = Workflow::<Solidified>::from_snapshot(snapshot).expect("workflow");
        let options = ReplayOptions {
            start_at_step: Some(2),
            ..Default::default()
        };
        let run = |confirmed| {
            execute_solidified_workflow(
                &workflow,
                &ctx,
                &RecordingReplayEventSink::new(),
                &AtomicBool::new(false),
                "resume",
                &options,
                confirmed,
            )
            .expect("replay")
        };
        assert_eq!(run(None).final_event_kind, ReplayEventKind::PausedConfirm);
        assert!(transport.calls.lock().expect("calls").is_empty());
        let result = run(Some("s-2"));
        let calls = transport.calls.lock().expect("calls").clone();
        (result.final_event_kind, calls)
    }

    #[test]
    fn missing_replay_focus_requires_null_or_verified_honey_foreground() {
        let inspector = OfflineMockInspector::new(base_window());
        let allowed = |foreground| {
            can_handoff_replay_focus(&inspector, None, || foreground).expect("focus owner")
        };
        assert!(!allowed(None));
        assert!(allowed(Some(0)));
        assert!(!allowed(Some(0x3030)));
        for owner in [0, std::process::id().wrapping_add(1), std::process::id()] {
            *inspector.other_foreground.lock().expect("foreground") = Some(WindowSnapshot {
                hwnd: 0x3030,
                pid: owner,
                ..base_window()
            });
            assert_eq!(allowed(Some(0x3030)), owner == std::process::id());
        }
    }

    #[test]
    fn confirmed_replay_restores_honey_focus_once_before_typing() {
        let (event, calls) = replay_confirmed_step(std::process::id(), Handoff::Restore, None);
        assert_eq!(event, ReplayEventKind::Completed);
        assert_eq!(
            calls,
            [
                "bring_to_front",
                "get_window_state",
                "type_text",
                "get_window_state"
            ]
        );
    }

    #[test]
    fn replay_only_hands_off_for_a_click_inside_the_lock() {
        let run = |point| replay_confirmed_step(std::process::id(), Handoff::Restore, Some(point));
        let (event, calls) = run((350, 10));
        assert_eq!(event, ReplayEventKind::PausedAnchorDrift);
        assert!(calls.is_empty());
        let (event, calls) = run((150, 145));
        assert_eq!(event, ReplayEventKind::Completed);
        assert_eq!(
            calls,
            [
                "bring_to_front",
                "get_window_state",
                "click",
                "get_window_state"
            ]
        );
    }

    #[test]
    fn confirmed_replay_never_takes_third_party_focus() {
        let (event, calls) =
            replay_confirmed_step(std::process::id().wrapping_add(1), Handoff::Restore, None);
        assert_eq!(event, ReplayEventKind::PausedAnchorDrift);
        assert!(calls.is_empty());
    }

    #[test]
    fn confirmed_replay_pauses_on_failed_or_ineffective_handoff() {
        for handoff in [Handoff::Fail, Handoff::NoChange] {
            let (event, calls) = replay_confirmed_step(std::process::id(), |_| handoff, None);
            assert_eq!(event, ReplayEventKind::PausedAnchorDrift);
            assert_eq!(calls, ["bring_to_front"]);
        }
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
        let breaker = CircuitBreaker::with_clock(Arc::new(FixedClock::new(1_700_000_000_000)));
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
            None,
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

        // Compare the guarded operations before translation to engine-specific MCP calls.
        let legacy = std::mem::take(&mut *transport.writes.lock().expect("writes"));
        assert_eq!(legacy.len(), 2);
        assert!(legacy.iter().all(|(id, _)| id == "cua"));
        let mut recorded = wf.snapshot().clone();
        for step in &mut recorded.steps {
            let mut payload: Value =
                serde_json::from_str(&step.action_payload_json).expect("payload");
            payload["preferredEngine"] = Value::from("windows-mcp");
            step.action_payload_json = payload.to_string();
        }
        let recorded = Workflow::<Solidified>::from_snapshot(recorded).expect("recorded workflow");
        let replay = execute_solidified_workflow(
            &recorded,
            &ctx,
            &sink,
            &cancel,
            "run-2",
            &ReplayOptions::default(),
            None,
        )
        .expect("recorded replay");
        assert_eq!(replay.final_event_kind, ReplayEventKind::Completed);
        let writes = transport.writes.lock().expect("writes");
        assert_eq!(writes.len(), legacy.len());
        for ((id, actual), (_, expected)) in writes.iter().zip(&legacy) {
            assert_eq!(id, "windows-mcp");
            assert_eq!(actual, expected);
        }
        drop(writes);

        let mut gated = wf.snapshot().clone();
        gated.steps[1].confirm_required = true;
        for index in 3..=4 {
            let mut step = gated.steps[1].clone();
            step.id = format!("s-{index}");
            step.step_index = index;
            gated.steps.push(step);
        }
        let gated = Workflow::<Solidified>::from_snapshot(gated).expect("gated workflow");
        for index in 1..=4 {
            let id = format!("s-{index}");
            let result = execute_solidified_workflow(
                &gated,
                &ctx,
                &sink,
                &cancel,
                "run-gated",
                &ReplayOptions {
                    start_at_step: Some(index),
                    ..Default::default()
                },
                (index > 1).then_some(id.as_str()),
            )
            .expect("replay with confirmations");
            assert_eq!(result.executed_steps, 1);
            if index < 4 {
                assert_eq!(result.final_event_kind, ReplayEventKind::PausedConfirm);
                assert_eq!(result.paused_step_index, Some(index + 1));
            } else {
                assert_eq!(result.final_event_kind, ReplayEventKind::Completed);
                assert_eq!(
                    sink.snapshot().last().expect("completed").message,
                    "completed 4/4 steps with 0 LLM calls"
                );
            }
        }
    }

    #[test]
    fn anchor_drift_and_circuit_breaker_pause_cleanly_with_recovery_options() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = FixedClock::new(1_700_000_000_000);
        let adapters = AdapterRegistry::load_or_init(dir.path()).expect("adapters");
        let transport = Arc::new(OfflineCuaTransport::with_polyline_button());
        // A same-name, same-role control cannot replace a missing explicit AutomationId.
        transport.uia_elements.lock().expect("lock uia elements")[0]["automationId"] =
            serde_json::json!("OtherPolyline");
        let gateway = CuaGateway::new(
            Arc::clone(&transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            Arc::new(FixedClock::new(1_700_000_000_000)),
        );
        let inspector = OfflineMockInspector::new(base_window());
        let coordinator = ChannelCoordinator::new();
        let breaker = CircuitBreaker::with_clock(Arc::new(FixedClock::new(1_700_000_000_000)));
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
            None,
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
        assert_eq!(
            *transport.calls.lock().expect("lock recorded calls"),
            ["get_window_state"]
        );
        transport.uia_elements.lock().expect("lock uia elements")[0]["automationId"] = Value::Null;
        transport.calls.lock().expect("lock recorded calls").clear();
        let without_id = execute_solidified_workflow(
            &wf,
            &ctx,
            &sink,
            &cancel,
            "run-missing-id",
            &ReplayOptions::default(),
            None,
        )
        .expect("missing automation id triggers drift pause");
        assert_eq!(
            without_id.final_event_kind,
            ReplayEventKind::PausedAnchorDrift
        );
        assert_eq!(
            *transport.calls.lock().expect("lock recorded calls"),
            ["get_window_state"]
        );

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
                None,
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
        let breaker = CircuitBreaker::with_clock(Arc::new(FixedClock::new(1_700_000_000_000)));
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
            None,
        )
        .expect("cancelled outcome");
        manager.finish_run("run-cancel-1");

        assert_eq!(outcome.final_event_kind, ReplayEventKind::Cancelled);
        assert_eq!(manager.active_count(), 0);
        assert_eq!(calls_before.load(Ordering::SeqCst), 0);
    }

    /// When a step declares `verifyState`, replay must call the conservative
    /// post-state verifier after execution. A *satisfied* verdict lets the run
    /// complete; an *unsatisfied* verdict pauses with `PausedAnchorDrift`.
    #[test]
    fn post_state_verification_satisfied_completes_and_unsatisfied_pauses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = FixedClock::new(1_700_000_000_000);
        let adapters = AdapterRegistry::load_or_init(dir.path()).expect("adapters");

        // Build a workflow whose single click step declares a post-state expectation.
        let lock_json = serde_json::to_string(&base_lock()).expect("serialize lock");
        let expect_payload = r#"{"uiaAutomationId":"BtnPolyline","uiaName":"Polyline","uiaRole":"Button","rx":50,"ry":44,"verifyState":[{"window":{"exists":true}}]}"#;
        let wf = Workflow::<Solidified>::from_snapshot(WorkflowSnapshot {
            id: "wf-post".to_owned(),
            software_id: "sw-cad".to_owned(),
            name: "Post-state Flow".to_owned(),
            description: String::new(),
            region_lock_json: lock_json,
            revision: 1,
            status: WorkflowStatus::Solidified,
            steps: vec![WorkflowStep {
                id: "s-p".to_owned(),
                workflow_id: "wf-post".to_owned(),
                step_index: 1,
                summary_title: "Click Polyline".to_owned(),
                capability_node_id: None,
                action_kind: WorkflowActionKind::Click,
                action_payload_json: expect_payload.to_owned(),
                before_screenshot: None,
                after_screenshot: None,
                confirm_required: false,
            }],
            created_at: "1700000000000".to_owned(),
            updated_at: "1700000000000".to_owned(),
        })
        .expect("solidify post wf");

        let run = |transport: Arc<OfflineCuaTransport>, run_id: &str, captures: &str| {
            let gateway = CuaGateway::new(
                transport as Arc<dyn CuaRpcTransport>,
                dir.path().join(captures),
                Arc::new(FixedClock::new(1_700_000_000_000)),
            );
            let inspector = OfflineMockInspector::new(base_window());
            let coordinator = ChannelCoordinator::new();
            let breaker = CircuitBreaker::with_clock(Arc::new(FixedClock::new(1_700_000_000_000)));
            let modal = OfflineMockNoModal;
            let bridge = OfflineMockBridge;
            let sink = RecordingReplayEventSink::new();
            let cancel = AtomicBool::new(false);
            let ctx = ReplayRuntimeContext {
                gateway: &gateway,
                inspector: &inspector,
                coordinator: &coordinator,
                breaker: &breaker,
                modal_checker: &modal,
                adapters: &adapters,
                bridge_executor: &bridge,
                clock: &clock,
                session_id: "sess-post-state",
            };
            execute_solidified_workflow(
                &wf,
                &ctx,
                &sink,
                &cancel,
                run_id,
                &ReplayOptions::default(),
                None,
            )
            .expect("replay outcome")
        };

        // --- Path A: verifier reports Satisfied -> run completes. ---
        let transport_ok = Arc::new(OfflineCuaTransport::with_polyline_button());
        transport_ok.verify_outcome.store(1, Ordering::SeqCst);
        let outcome_ok = run(Arc::clone(&transport_ok), "run-post-ok", "captures-ok");
        assert_eq!(outcome_ok.final_event_kind, ReplayEventKind::Completed);
        assert_eq!(outcome_ok.executed_steps, 1);
        // The verify_state call must actually have been issued to the transport.
        assert!(transport_ok
            .calls
            .lock()
            .expect("calls ok")
            .iter()
            .any(|c| c == "verify_state"));

        // --- Path B: verifier reports Unsatisfied -> run pauses. ---
        let transport_bad = Arc::new(OfflineCuaTransport::with_polyline_button());
        transport_bad.verify_outcome.store(2, Ordering::SeqCst);
        let outcome_bad = run(Arc::clone(&transport_bad), "run-post-bad", "captures-bad");
        assert_eq!(
            outcome_bad.final_event_kind,
            ReplayEventKind::PausedAnchorDrift
        );
        assert!(outcome_bad
            .paused_reason
            .as_deref()
            .unwrap_or("")
            .contains("post-state verification failed"));

        // M5-1: Verified workflow -> verified_completed; legacy unverified workflow -> paused (manual verify).
        assert_eq!(
            classify_replay_lifecycle(&outcome_ok, false),
            "verified_completed"
        );
        assert_eq!(
            classify_replay_lifecycle(&outcome_ok, true),
            "validated_only"
        );
        let legacy_unverified = ReplayRunOutcome {
            unverified_mutating_steps: 1,
            verified_mutating_steps: 0,
            ..outcome_ok.clone()
        };
        assert_eq!(
            classify_replay_lifecycle(&legacy_unverified, false),
            "paused"
        );
    }

    #[test]
    fn idempotent_crash_recovery_skips_committed_and_reads_back_dispatched() {
        let step1 = WorkflowStep {
            id: "s1".to_owned(),
            workflow_id: "wf-1".to_owned(),
            step_index: 1,
            summary_title: "First".to_owned(),
            capability_node_id: None,
            action_kind: WorkflowActionKind::Click,
            action_payload_json: "{}".to_owned(),
            before_screenshot: None,
            after_screenshot: None,
            confirm_required: false,
        };
        let step2 = WorkflowStep {
            id: "s2".to_owned(),
            step_index: 2,
            summary_title: "Second".to_owned(),
            ..step1.clone()
        };
        let step3 = WorkflowStep {
            id: "s3".to_owned(),
            step_index: 3,
            summary_title: "Third".to_owned(),
            ..step1.clone()
        };
        let steps = vec![step1, step2, step3];
        let journal = vec![
            crate::honey::workflow_repo::ReplayStepJournalEntry {
                step_id: "s1".to_owned(),
                step_index: 1,
                idempotency_key: "r:s1:1".to_owned(),
                phase: "committed".to_owned(),
                before_evidence: None,
                after_evidence: Some("after1.png".to_owned()),
                verified: true,
                updated_at_ms: 1,
            },
            crate::honey::workflow_repo::ReplayStepJournalEntry {
                step_id: "s2".to_owned(),
                step_index: 2,
                idempotency_key: "r:s2:2".to_owned(),
                phase: "dispatched".to_owned(),
                before_evidence: Some("before2.png".to_owned()),
                after_evidence: None,
                verified: false,
                updated_at_ms: 2,
            },
        ];

        // Crash-after-commit on s2: readback confirms committed -> advance to s3 (0 duplicate writes).
        let plan_ok = plan_idempotent_recovery(&journal, &steps, |s, _| Ok(s.id == "s2"));
        assert_eq!(
            plan_ok,
            IdempotentRecoveryPlan::ResumeFromStep {
                step_index: 3,
                skipped_committed: vec!["s1".to_owned()],
                promoted_by_readback: vec!["s2".to_owned()],
            }
        );

        // Readback unverified on s2 -> pause for manual verification instead of blind resend.
        let plan_pause = plan_idempotent_recovery(&journal, &steps, |_, _| Ok(false));
        assert!(matches!(
            plan_pause,
            IdempotentRecoveryPlan::PauseManualVerify { step_index: 2, .. }
        ));
    }
}
