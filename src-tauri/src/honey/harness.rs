use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::honey::cua_gateway::{
    CuaActionTarget, CuaGateway, ObservationPack, VerificationEvaluation,
};
use crate::honey::ecosystem_bridge::{
    ChannelCoordinator, ChannelKind, CircuitBreaker, ModalCheckPort,
};
use crate::honey::error::{Clock, HoneyError, HoneyResult};
use crate::honey::region::{
    ActiveRegionLock, FocusedElementInfo, ScreenRect, UiaElementSummary, WindowInspectorPort,
    WindowSnapshot,
};
use crate::honey::region_picker::{inspect_region_uia_via_gateway, resolve_external_target_window};
use crate::honey::workflow_repo::{AuditEventRecord, WorkflowRepo};

/// Default TTL (120s) for single-use lockless Impulse Mode consent tokens (`SPEC-M2` / Item 6).
pub const IMPULSE_CONSENT_TTL_MS: i64 = 120_000;

/// Short-lived, single-use user consent grant authorizing lockless Impulse Mode execution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ImpulseConsentGrant {
    pub token: String,
    pub task_summary: String,
    pub target_hwnd: Option<u64>,
    pub target_pid: Option<u32>,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub uses_remaining: u32,
}

/// Thread-safe, bounded store issuing and atomically consuming 1-use Impulse consent grants.
#[derive(Clone, Default)]
pub struct ImpulseConsentStore {
    grants: Arc<Mutex<HashMap<String, ImpulseConsentGrant>>>,
}

impl ImpulseConsentStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues a 1-use consent grant with a 120s TTL; rejects blank `task_summary` or zero `target_hwnd`.
    pub fn issue_grant(
        &self,
        task_summary: &str,
        target_hwnd: Option<u64>,
        target_pid: Option<u32>,
        clock: &dyn Clock,
    ) -> HoneyResult<ImpulseConsentGrant> {
        let summary = task_summary.trim();
        if summary.is_empty() {
            return Err(HoneyError::InvalidInput(
                "taskSummary must not be blank when issuing Impulse consent".to_owned(),
            ));
        }
        if target_hwnd == Some(0) {
            return Err(HoneyError::InvalidInput(
                "targetHwnd must be non-zero when specified".to_owned(),
            ));
        }

        let issued_at_ms = clock.now_unix_ms();
        let expires_at_ms = issued_at_ms.saturating_add(IMPULSE_CONSENT_TTL_MS);
        let grant = ImpulseConsentGrant {
            token: uuid::Uuid::new_v4().to_string(),
            task_summary: summary.to_owned(),
            target_hwnd,
            target_pid,
            issued_at_ms,
            expires_at_ms,
            uses_remaining: 1,
        };

        let mut guard = self.grants.lock().map_err(|err| {
            HoneyError::Internal(format!("impulse consent store mutex poisoned: {err}"))
        })?;
        guard.retain(|_, existing| {
            existing.uses_remaining > 0 && issued_at_ms < existing.expires_at_ms
        });
        guard.insert(grant.token.clone(), grant.clone());
        Ok(grant)
    }

    /// Validates that a consent token exists, has remaining uses, and has not expired without consuming it.
    pub fn validate_grant_peek(
        &self,
        raw_token: &str,
        clock: &dyn Clock,
    ) -> HoneyResult<ImpulseConsentGrant> {
        let token = raw_token.trim();
        if token.is_empty() {
            return Err(HoneyError::ConsentRequired(
                "impulse consent token must not be blank".to_owned(),
            ));
        }
        let now_ms = clock.now_unix_ms();
        let guard = self.grants.lock().map_err(|err| {
            HoneyError::Internal(format!("impulse consent store mutex poisoned: {err}"))
        })?;
        let grant = guard.get(token).ok_or_else(|| {
            HoneyError::ConsentRequired(
                "impulse consent token is invalid or already consumed".to_owned(),
            )
        })?;
        if grant.uses_remaining == 0 {
            return Err(HoneyError::ConsentRequired(
                "impulse consent token has already been used".to_owned(),
            ));
        }
        if now_ms >= grant.expires_at_ms {
            return Err(HoneyError::ConsentRequired(
                "impulse consent token has expired".to_owned(),
            ));
        }
        Ok(grant.clone())
    }

    /// Atomically validates and consumes 1 use of `raw_token`.
    pub fn consume_grant(
        &self,
        raw_token: &str,
        clock: &dyn Clock,
    ) -> HoneyResult<ImpulseConsentGrant> {
        let token = raw_token.trim();
        if token.is_empty() {
            return Err(HoneyError::ConsentRequired(
                "impulse consent token must not be blank".to_owned(),
            ));
        }
        let now_ms = clock.now_unix_ms();
        let mut guard = self.grants.lock().map_err(|err| {
            HoneyError::Internal(format!("impulse consent store mutex poisoned: {err}"))
        })?;
        let Some(grant) = guard.get_mut(token) else {
            return Err(HoneyError::ConsentRequired(
                "impulse consent token is invalid or already consumed".to_owned(),
            ));
        };
        if grant.uses_remaining == 0 {
            guard.remove(token);
            return Err(HoneyError::ConsentRequired(
                "impulse consent token has already been used".to_owned(),
            ));
        }
        if now_ms >= grant.expires_at_ms {
            guard.remove(token);
            return Err(HoneyError::ConsentRequired(
                "impulse consent token has expired".to_owned(),
            ));
        }
        grant.uses_remaining = grant.uses_remaining.saturating_sub(1);
        let consumed = grant.clone();
        if consumed.uses_remaining == 0 {
            guard.remove(token);
        }
        Ok(consumed)
    }
}

/// Typestate marker: no target window region is locked yet (action execution methods do not exist).
#[derive(Debug, Default)]
pub struct Unlocked;

/// Typestate marker: bound to a validated external HWND, PID, and physical `allowed_rect`.
#[derive(Debug, Clone)]
pub struct Locked {
    pub lock: ActiveRegionLock,
}

/// Typestate marker: authorized by a consumed 1-use [`ImpulseConsentGrant`] and bound to a
/// verified non-self external target window (`pid != std::process::id()`).
#[derive(Debug, Clone)]
pub struct TokenizedImpulse {
    pub grant: ImpulseConsentGrant,
    pub target_window: WindowSnapshot,
}

/// Compile-time Typestate guard (`RegionSession<Unlocked>` -> `.lock(...)` -> `RegionSession<Locked>`).
#[derive(Debug)]
pub struct RegionSession<S> {
    state: S,
}

impl Default for RegionSession<Unlocked> {
    fn default() -> Self {
        Self::new()
    }
}

impl RegionSession<Unlocked> {
    pub fn new() -> Self {
        Self { state: Unlocked }
    }

    /// Validates an [`ActiveRegionLock`] and transitions into [`RegionSession<Locked>`].
    pub fn lock(self, lock: ActiveRegionLock) -> HoneyResult<RegionSession<Locked>> {
        if lock.lock_id.trim().is_empty() {
            return Err(HoneyError::InvalidInput(
                "region lock_id must not be blank".to_owned(),
            ));
        }
        if lock.target_hwnd == 0 || lock.target_pid == 0 {
            return Err(HoneyError::InvalidInput(
                "region lock requires non-zero target_hwnd and target_pid".to_owned(),
            ));
        }
        if !lock.allowed_rect.is_valid() || !lock.relative_rect.is_valid() {
            return Err(HoneyError::InvalidInput(
                "region lock requires positive allowed_rect and relative_rect dimensions"
                    .to_owned(),
            ));
        }
        Ok(RegionSession {
            state: Locked { lock },
        })
    }

    /// Validates a live [`ImpulseConsentGrant`], resolves a non-self external target window
    /// (`pid != std::process::id()`), atomically consumes 1 use of the token, and transitions into
    /// [`RegionSession<TokenizedImpulse>`].
    pub fn authorize_impulse(
        self,
        consent_store: &ImpulseConsentStore,
        consent_token: &str,
        clock: &dyn Clock,
        inspector: &dyn WindowInspectorPort,
        gateway: Option<&CuaGateway>,
        preferred_process_name: Option<&str>,
    ) -> HoneyResult<RegionSession<TokenizedImpulse>> {
        let peeked = consent_store.validate_grant_peek(consent_token, clock)?;
        let target_window = resolve_external_target_window(
            inspector,
            gateway,
            peeked.target_hwnd,
            preferred_process_name,
        )?;
        if target_window.pid == 0 || target_window.pid == std::process::id() {
            return Err(HoneyError::ConsentRequired(
                "refusing lockless impulse action targeting Honey's own process".to_owned(),
            ));
        }
        let consumed_grant = consent_store.consume_grant(consent_token, clock)?;
        Ok(RegionSession {
            state: TokenizedImpulse {
                grant: consumed_grant,
                target_window,
            },
        })
    }
}

/// Supported low-level desktop operations intercepted and verified by [`RegionSession<Locked>`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GuardedActionKind {
    Click {
        x: i32,
        y: i32,
        button: Option<String>,
        count: Option<u32>,
    },
    ClickAndType {
        x: i32,
        y: i32,
        text: String,
    },
    DoubleClick {
        x: i32,
        y: i32,
    },
    RightClick {
        x: i32,
        y: i32,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    },
    Scroll {
        x: i32,
        y: i32,
        direction: String,
        amount: u32,
    },
    TypeText {
        text: String,
    },
    Hotkey {
        keys: Vec<String>,
    },
    PressKey {
        key: String,
    },
    InvokeElement {
        element_token: String,
    },
}

/// Bound, single-use final approval verified in Rust before mutating execution (`M2-3`).
/// Ties approval to a task, canonical action SHA-256 digest, version/revision, target, and expiry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct BoundApproval {
    pub approval_id: String,
    pub task_id: String,
    pub action_digest: String,
    pub revision: u32,
    pub target: String,
    pub expires_at_ms: i64,
}

/// Thread-safe ledger preventing replay/reuse of consumed [`BoundApproval`] records.
#[derive(Clone, Default)]
pub struct BoundApprovalLedger {
    consumed: Arc<Mutex<HashMap<String, i64>>>,
}

impl BoundApprovalLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn verify_and_consume(
        &self,
        approval: &BoundApproval,
        expected_digest: &str,
        expected_revision: u32,
        expected_target: &str,
        clock: &dyn Clock,
    ) -> HoneyResult<()> {
        let approval_id = approval.approval_id.trim();
        let task_id = approval.task_id.trim();
        let action_digest = approval.action_digest.trim();
        let target = approval.target.trim();
        if approval_id.is_empty()
            || task_id.is_empty()
            || action_digest.is_empty()
            || target.is_empty()
        {
            return Err(HoneyError::ConsentRequired(
                "bound approval requires non-blank approvalId, taskId, actionDigest, and target"
                    .to_owned(),
            ));
        }
        let now_ms = clock.now_unix_ms();
        if now_ms >= approval.expires_at_ms {
            return Err(HoneyError::ConsentRequired(
                "bound approval has expired".to_owned(),
            ));
        }
        if action_digest != expected_digest {
            return Err(HoneyError::ConsentRequired(format!(
                "bound approval action digest mismatch (expected {expected_digest}, got {action_digest})"
            )));
        }
        if approval.revision != expected_revision {
            return Err(HoneyError::ConsentRequired(format!(
                "bound approval revision mismatch (expected {expected_revision}, got {})",
                approval.revision
            )));
        }
        if target != expected_target {
            return Err(HoneyError::ConsentRequired(format!(
                "bound approval target mismatch (expected `{expected_target}`, got `{target}`)"
            )));
        }
        let mut guard = self.consumed.lock().map_err(|err| {
            HoneyError::Internal(format!("bound approval ledger mutex poisoned: {err}"))
        })?;
        guard.retain(|_, exp| now_ms < *exp);
        if guard.contains_key(approval_id) {
            return Err(HoneyError::ConsentRequired(format!(
                "bound approval `{approval_id}` has already been consumed"
            )));
        }
        guard.insert(approval_id.to_owned(), approval.expires_at_ms);
        Ok(())
    }
}

/// Computes a canonical SHA-256 hex digest over `(kind, payload)` for final approval binding.
pub fn compute_action_digest(kind: &str, canonical_payload: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update(b":");
    hasher.update(canonical_payload.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Validates and consumes an optional [`BoundApproval`] against the expected target/digest/revision.
pub fn verify_bound_approval_for_action(
    ledger: &BoundApprovalLedger,
    approval: &BoundApproval,
    action: &GuardedActionKind,
    target: &str,
    clock: &dyn Clock,
) -> HoneyResult<()> {
    let canonical = serde_json::to_string(action)
        .map_err(|err| HoneyError::Internal(format!("serialize guarded action: {err}")))?;
    let expected_digest = compute_action_digest("guarded_action", &canonical);
    ledger.verify_and_consume(approval, &expected_digest, 0, target, clock)
}

/// Unified request payload accepted by `honey_execute_guarded_action` (`SPEC-M2` 3.3).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GuardedActionRequest {
    pub lock_id: String,
    pub action: GuardedActionKind,
    pub verify_bounds_tolerance_px: Option<f64>,
    #[serde(default)]
    pub consent_token: Option<String>,
    #[serde(default)]
    pub approval: Option<BoundApproval>,
}

/// Evidence-backed receipt produced after 4-step hard bounds validation + CUA execution.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GuardedActionReceipt {
    pub lock_id: String,
    pub session_id: String,
    pub allowed_rect: ScreenRect,
    pub pre_capture: ObservationPack,
    pub post_capture: ObservationPack,
    pub action_output_json: String,
    pub verification: Option<VerificationEvaluation>,
}

impl RegionSession<Locked> {
    pub fn lock_ref(&self) -> &ActiveRegionLock {
        &self.state.lock
    }

    pub fn set_snapshot_file_path(&mut self, path: Option<String>) {
        self.state.lock.snapshot_file_path = path;
    }

    pub fn unlock(self) -> RegionSession<Unlocked> {
        RegionSession::new()
    }

    /// Step 2 of `SPEC-M2` 3.2: verifies live HWND/PID validity and re-anchors `allowed_rect`
    /// deterministically from `relative_rect` if the target window moved.
    pub fn reanchor_and_validate_window(
        &mut self,
        inspector: &dyn WindowInspectorPort,
    ) -> HoneyResult<WindowSnapshot> {
        let Some(snapshot) = inspector.inspect_window(self.state.lock.target_hwnd)? else {
            return Err(HoneyError::WindowLost(format!(
                "bound window hwnd={} no longer exists",
                self.state.lock.target_hwnd
            )));
        };

        if snapshot.pid != self.state.lock.target_pid {
            return Err(HoneyError::WindowLost(format!(
                "bound window hwnd={} PID changed from {} to {}",
                self.state.lock.target_hwnd, self.state.lock.target_pid, snapshot.pid
            )));
        }

        if snapshot.minimized || !snapshot.bounds.is_valid() {
            return Err(HoneyError::WindowLost(format!(
                "bound window `{}` (hwnd={}) is minimized or has zero area",
                snapshot.window_title, snapshot.hwnd
            )));
        }

        let reanchored = self
            .state
            .lock
            .relative_rect
            .reanchor_from_relative(&snapshot.bounds);
        let clipped = reanchored.intersect(&snapshot.bounds).ok_or_else(|| {
            HoneyError::WindowLost(format!(
                "reanchored region {:?} fell outside resized window bounds {:?}",
                reanchored, snapshot.bounds
            ))
        })?;

        self.state.lock.allowed_rect = clipped;
        self.state.lock.dpi_scale = snapshot.dpi_scale;
        Ok(snapshot)
    }

    /// Rebinds a persisted [`ActiveRegionLock`] across process restarts (`C1`) by checking live
    /// HWND/PID first and falling back to `process_name` + `window_title` matching.
    pub fn rebind_region_lock(
        lock: &ActiveRegionLock,
        inspector: &dyn WindowInspectorPort,
    ) -> HoneyResult<ActiveRegionLock> {
        if let Some(win) = inspector.inspect_window(lock.target_hwnd)? {
            if win.pid == lock.target_pid && !win.minimized && win.bounds.is_valid() {
                let reanchored = lock.relative_rect.reanchor_from_relative(&win.bounds);
                let allowed_rect = reanchored.intersect(&win.bounds).ok_or_else(|| {
                    HoneyError::WindowLost(format!(
                        "reanchored region {:?} fell outside window bounds {:?}",
                        reanchored, win.bounds
                    ))
                })?;
                return Ok(ActiveRegionLock {
                    allowed_rect,
                    dpi_scale: win.dpi_scale,
                    window_title: win.window_title,
                    ..lock.clone()
                });
            }
        }

        let candidates = inspector.find_matching_windows(&lock.process_name, &lock.window_title)?;
        if candidates.is_empty() {
            return Err(HoneyError::WindowLost(format!(
                "no live window found for `{}` (`{}`); rebind region required",
                lock.process_name, lock.window_title
            )));
        }

        let selected = if candidates.len() == 1 {
            candidates.into_iter().next().ok_or_else(|| {
                HoneyError::Internal("unreachable empty candidate list".to_owned())
            })?
        } else {
            let exact: Vec<WindowSnapshot> = candidates
                .into_iter()
                .filter(|c| c.window_title.eq_ignore_ascii_case(&lock.window_title))
                .collect();
            if exact.len() == 1 {
                exact.into_iter().next().ok_or_else(|| {
                    HoneyError::Internal("unreachable empty exact match".to_owned())
                })?
            } else {
                return Err(HoneyError::WindowLost(format!(
                    "multiple candidate windows found for `{}` (`{}`); rebind region manually",
                    lock.process_name, lock.window_title
                )));
            }
        };

        let reanchored = lock.relative_rect.reanchor_from_relative(&selected.bounds);
        let allowed_rect = reanchored.intersect(&selected.bounds).ok_or_else(|| {
            HoneyError::WindowLost(format!(
                "reanchored region {:?} fell outside rebound window bounds {:?}",
                reanchored, selected.bounds
            ))
        })?;

        Ok(ActiveRegionLock {
            target_hwnd: selected.hwnd,
            target_pid: selected.pid,
            window_title: selected.window_title,
            allowed_rect,
            dpi_scale: selected.dpi_scale,
            ..lock.clone()
        })
    }

    /// Step 3 of `SPEC-M2` 3.2: unbypassable physical bounds verification before any CUA RPC.
    pub fn validate_action_bounds(
        &self,
        action: &GuardedActionKind,
        uia_element: Option<&UiaElementSummary>,
    ) -> HoneyResult<()> {
        self.validate_action_bounds_with_focus(action, uia_element, None)
    }

    /// Step 3 of `SPEC-M2` 3.2 with optional [`FocusedElementInfo`] for keyboard actions.
    pub fn validate_action_bounds_with_focus(
        &self,
        action: &GuardedActionKind,
        uia_element: Option<&UiaElementSummary>,
        focused: Option<&FocusedElementInfo>,
    ) -> HoneyResult<()> {
        self.validate_action_payload(action, uia_element)?;
        if matches!(
            action,
            GuardedActionKind::TypeText { .. }
                | GuardedActionKind::Hotkey { .. }
                | GuardedActionKind::PressKey { .. }
        ) {
            self.validate_keyboard_focus(focused)?;
        }
        Ok(())
    }

    // Replay must reject invalid geometry and disallowed keys even before
    // requesting a focus transfer. Dispatch still requires the full check.
    pub(super) fn validate_action_payload(
        &self,
        action: &GuardedActionKind,
        uia_element: Option<&UiaElementSummary>,
    ) -> HoneyResult<()> {
        let allowed = &self.state.lock.allowed_rect;
        match action {
            GuardedActionKind::Click { x, y, .. }
            | GuardedActionKind::DoubleClick { x, y }
            | GuardedActionKind::RightClick { x, y }
            | GuardedActionKind::Scroll { x, y, .. } => {
                if !allowed.contains_point(*x, *y) {
                    return Err(HoneyError::OutOfRegion(format!(
                        "requested point ({x}, {y}) is outside allowed rect ({}, {}, {}x{})",
                        allowed.x, allowed.y, allowed.width, allowed.height
                    )));
                }
            }
            GuardedActionKind::ClickAndType { x, y, text } => {
                if text.is_empty() {
                    return Err(HoneyError::InvalidInput(
                        "click_and_type text must not be empty".to_owned(),
                    ));
                }
                if !allowed.contains_point(*x, *y) {
                    return Err(HoneyError::OutOfRegion(format!(
                        "requested point ({x}, {y}) is outside allowed rect ({}, {}, {}x{})",
                        allowed.x, allowed.y, allowed.width, allowed.height
                    )));
                }
            }
            GuardedActionKind::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => {
                if !allowed.contains_point(*from_x, *from_y)
                    || !allowed.contains_point(*to_x, *to_y)
                {
                    return Err(HoneyError::OutOfRegion(format!(
                        "drag ({from_x}, {from_y}) -> ({to_x}, {to_y}) crosses outside allowed rect ({}, {}, {}x{})",
                        allowed.x, allowed.y, allowed.width, allowed.height
                    )));
                }
            }
            GuardedActionKind::InvokeElement { element_token } => {
                let trimmed = element_token.trim();
                if trimmed.is_empty() {
                    return Err(HoneyError::InvalidInput(
                        "element_token must not be blank".to_owned(),
                    ));
                }
                let element = uia_element.ok_or_else(|| {
                    HoneyError::OutOfRegion(format!(
                        "element `{trimmed}` bounding box missing or outside allowed region"
                    ))
                })?;
                if element.element_token != trimmed {
                    return Err(HoneyError::InvalidInput(format!(
                        "provided UIA snapshot token `{}` does not match `{trimmed}`",
                        element.element_token
                    )));
                }
                if !element.clickable || !allowed.contains_rect_center(&element.bounds) {
                    return Err(HoneyError::OutOfRegion(format!(
                        "element `{trimmed}` bounds {:?} fall outside allowed rect ({}, {}, {}x{})",
                        element.bounds, allowed.x, allowed.y, allowed.width, allowed.height
                    )));
                }
            }
            GuardedActionKind::TypeText { text } => {
                if text.is_empty() {
                    return Err(HoneyError::InvalidInput(
                        "type_text payload must not be empty".to_owned(),
                    ));
                }
            }
            GuardedActionKind::Hotkey { keys } => {
                if keys.len() < 2 || keys.iter().any(|k| k.trim().is_empty()) {
                    return Err(HoneyError::InvalidInput(
                        "hotkey requires at least two non-blank key names".to_owned(),
                    ));
                }
                validate_hotkey_whitelist(keys)?;
            }
            GuardedActionKind::PressKey { key } => {
                let trimmed = key.trim();
                if trimmed.is_empty() {
                    return Err(HoneyError::InvalidInput(
                        "press_key requires a non-blank key name".to_owned(),
                    ));
                }
                validate_single_key_whitelist(trimmed)?;
            }
        }
        Ok(())
    }

    fn validate_keyboard_focus(&self, focused: Option<&FocusedElementInfo>) -> HoneyResult<()> {
        let focus = focused.ok_or_else(|| {
            HoneyError::OutOfRegion(
                "keyboard action rejected: unable to verify focused element inside locked region"
                    .to_owned(),
            )
        })?;
        if focus.hwnd != self.state.lock.target_hwnd {
            return Err(HoneyError::OutOfRegion(format!(
                "focused element belongs to hwnd={}, expected locked hwnd={}",
                focus.hwnd, self.state.lock.target_hwnd
            )));
        }
        if !self
            .state
            .lock
            .allowed_rect
            .contains_rect_center(&focus.bounds)
        {
            return Err(HoneyError::OutOfRegion(format!(
                "focused element bounds {:?} fall outside allowed rect {:?}",
                focus.bounds, self.state.lock.allowed_rect
            )));
        }
        Ok(())
    }

    /// Executes the 4-step hard interception pipeline (`SPEC-M2` 3.2):
    /// 1) Lock validation -> 2) Live window check + re-anchor ->
    /// 3) Coordinate/UIA bounds gate (0 RPC calls on reject) -> 4) Pre/post `ObservationPack` + execution.
    pub fn execute_guarded_action(
        &mut self,
        gateway: &CuaGateway,
        inspector: &dyn WindowInspectorPort,
        session_id: &str,
        request: &GuardedActionRequest,
        uia_element: Option<&UiaElementSummary>,
    ) -> HoneyResult<GuardedActionReceipt> {
        // Step 1: Lock identity & session validation.
        if request.lock_id.trim() != self.state.lock.lock_id {
            return Err(HoneyError::InvalidInput(format!(
                "lock_id `{}` does not match active lock `{}`",
                request.lock_id, self.state.lock.lock_id
            )));
        }
        let sid = session_id.trim();
        if sid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "session_id must not be blank".to_owned(),
            ));
        }

        // Step 2: Live HWND + PID verification and relative move re-anchoring.
        let win = self.reanchor_and_validate_window(inspector)?;
        let allowed = self.state.lock.allowed_rect;

        // Step 3: Hard bounds enforcement BEFORE touching any CUA driver RPC.
        let focused = match &request.action {
            GuardedActionKind::TypeText { .. }
            | GuardedActionKind::Hotkey { .. }
            | GuardedActionKind::PressKey { .. } => inspector.focused_element()?,
            _ => None,
        };
        self.validate_action_bounds_with_focus(&request.action, uia_element, focused.as_ref())?;

        // Step 4a: Pre-action ObservationPack cropped to `allowed_rect`.
        let win_crop = win.bounds.to_crop_region();
        let rect_crop = allowed.to_crop_region();
        let pre_capture = gateway
            .capture_region_observation(sid, win.pid, win.hwnd, win_crop, rect_crop, "pre")?;

        // Step 4b: Execute bounded action forwarding exact `session_id` + target HWND/PID.
        let target = CuaActionTarget::window(win.pid, win.hwnd);
        let action_output = match &request.action {
            GuardedActionKind::Click {
                x,
                y,
                button,
                count,
            } => gateway.click(
                sid,
                &target,
                *x,
                *y,
                button.as_deref().unwrap_or("left"),
                count.unwrap_or(1),
            )?,
            GuardedActionKind::ClickAndType { x, y, text } => {
                let click_out = gateway.click(sid, &target, *x, *y, "left", 1)?;
                #[cfg(all(windows, not(test)))]
                std::thread::sleep(std::time::Duration::from_millis(60));
                let focused = inspector.focused_element()?;
                self.validate_keyboard_focus(focused.as_ref())?;
                let type_out = gateway.type_text(sid, &target, text)?;
                let engine = type_out
                    .get("engine")
                    .or_else(|| click_out.get("engine"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                serde_json::json!({
                    "engine": engine,
                    "tool": "click_and_type",
                    "click": click_out,
                    "type_text": type_out,
                })
            }
            GuardedActionKind::DoubleClick { x, y } => {
                gateway.click(sid, &target, *x, *y, "left", 2)?
            }
            GuardedActionKind::RightClick { x, y } => {
                gateway.click(sid, &target, *x, *y, "right", 1)?
            }
            GuardedActionKind::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => gateway.drag(sid, &target, *from_x, *from_y, *to_x, *to_y)?,
            GuardedActionKind::Scroll {
                x,
                y,
                direction,
                amount,
            } => gateway.scroll(sid, &target, *x, *y, direction, *amount)?,
            GuardedActionKind::TypeText { text } => gateway.type_text(sid, &target, text)?,
            GuardedActionKind::Hotkey { keys } => gateway.hotkey(sid, &target, keys)?,
            GuardedActionKind::PressKey { key } => {
                gateway.hotkey(sid, &target, std::slice::from_ref(key))?
            }
            GuardedActionKind::InvokeElement { element_token } => {
                gateway.click_element(sid, &target, element_token)?
            }
        };

        // Step 4c: Post-action ObservationPack cropped to `allowed_rect`.
        let post_capture = gateway
            .capture_region_observation(sid, win.pid, win.hwnd, win_crop, rect_crop, "post")?;

        let verification = if let Some(tol) = request.verify_bounds_tolerance_px {
            Some(gateway.verify_state_conservative(
                sid,
                win.pid,
                win.hwnd,
                vec![serde_json::json!({ "window": { "exists": true } })],
                win_crop,
                tol,
            )?)
        } else {
            None
        };

        let action_output_json =
            serde_json::to_string(&action_output).unwrap_or_else(|_| "null".to_owned());

        self.set_snapshot_file_path(Some(post_capture.file_path.clone()));
        Ok(GuardedActionReceipt {
            lock_id: self.state.lock.lock_id.clone(),
            session_id: sid.to_owned(),
            allowed_rect: allowed,
            pre_capture,
            post_capture,
            action_output_json,
            verification,
        })
    }

    /// Executes `execute_guarded_action` under per-target Single-Writer Mutex, modal check,
    /// and 3-failure `CircuitBreaker` coordination with `EcosystemBridge`.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_coordinated_action(
        &mut self,
        coordinator: &ChannelCoordinator,
        breaker: &CircuitBreaker,
        modal_checker: &dyn ModalCheckPort,
        gateway: &CuaGateway,
        inspector: &dyn WindowInspectorPort,
        session_id: &str,
        request: &GuardedActionRequest,
        uia_element: Option<&UiaElementSummary>,
    ) -> HoneyResult<GuardedActionReceipt> {
        self.with_cua_lease(coordinator, breaker, modal_checker, |session| {
            session.execute_guarded_action(gateway, inspector, session_id, request, uia_element)
        })
    }

    pub(super) fn with_cua_lease(
        &mut self,
        coordinator: &ChannelCoordinator,
        breaker: &CircuitBreaker,
        modal_checker: &dyn ModalCheckPort,
        execute: impl FnOnce(&mut Self) -> HoneyResult<GuardedActionReceipt>,
    ) -> HoneyResult<GuardedActionReceipt> {
        let hwnd = self.state.lock.target_hwnd;
        let target_key = format!("hwnd:{hwnd}");
        breaker.check_available(&target_key, ChannelKind::Cua)?;

        if modal_checker.has_blocking_modal(hwnd)? {
            return Err(HoneyError::ChannelConflict(format!(
                "blocking modal dialog detected on hwnd={hwnd}; dismiss modal before CUA action"
            )));
        }

        let _lease = coordinator.try_acquire(&target_key, ChannelKind::Cua)?;
        match execute(self) {
            Ok(receipt) => {
                breaker.record_success(&target_key, ChannelKind::Cua);
                Ok(receipt)
            }
            Err(err) => {
                if matches!(
                    err,
                    HoneyError::SidecarUnavailable(_)
                        | HoneyError::WindowLost(_)
                        | HoneyError::Internal(_)
                ) {
                    breaker.record_failure(&target_key, ChannelKind::Cua);
                }
                Err(err)
            }
        }
    }
}

impl RegionSession<TokenizedImpulse> {
    pub fn grant_ref(&self) -> &ImpulseConsentGrant {
        &self.state.grant
    }

    pub fn target_window_ref(&self) -> &WindowSnapshot {
        &self.state.target_window
    }

    /// Validates action geometry against the resolved external target window bounds and enforces
    /// the audited keyboard/hotkey whitelists before any CUA RPC is sent.
    pub fn validate_action_bounds(
        &self,
        action: &GuardedActionKind,
        uia_element: Option<&UiaElementSummary>,
    ) -> HoneyResult<()> {
        if self.state.target_window.pid == 0 || self.state.target_window.pid == std::process::id() {
            return Err(HoneyError::ConsentRequired(
                "lockless impulse target must not be Honey's own process".to_owned(),
            ));
        }
        let allowed = &self.state.target_window.bounds;
        match action {
            GuardedActionKind::Click { x, y, .. }
            | GuardedActionKind::DoubleClick { x, y }
            | GuardedActionKind::RightClick { x, y }
            | GuardedActionKind::Scroll { x, y, .. } => {
                if !allowed.contains_point(*x, *y) {
                    return Err(HoneyError::OutOfRegion(format!(
                        "impulse point ({x}, {y}) is outside external target window bounds ({}, {}, {}x{})",
                        allowed.x, allowed.y, allowed.width, allowed.height
                    )));
                }
            }
            GuardedActionKind::ClickAndType { x, y, text } => {
                if text.is_empty() {
                    return Err(HoneyError::InvalidInput(
                        "click_and_type text must not be empty".to_owned(),
                    ));
                }
                if !allowed.contains_point(*x, *y) {
                    return Err(HoneyError::OutOfRegion(format!(
                        "impulse point ({x}, {y}) is outside external target window bounds ({}, {}, {}x{})",
                        allowed.x, allowed.y, allowed.width, allowed.height
                    )));
                }
            }
            GuardedActionKind::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => {
                if !allowed.contains_point(*from_x, *from_y)
                    || !allowed.contains_point(*to_x, *to_y)
                {
                    return Err(HoneyError::OutOfRegion(format!(
                        "impulse drag ({from_x}, {from_y}) -> ({to_x}, {to_y}) crosses outside external target window bounds"
                    )));
                }
            }
            GuardedActionKind::InvokeElement { element_token } => {
                let trimmed = element_token.trim();
                if trimmed.is_empty() {
                    return Err(HoneyError::InvalidInput(
                        "element_token must not be blank".to_owned(),
                    ));
                }
                if let Some(element) = uia_element {
                    if element.element_token != trimmed {
                        return Err(HoneyError::InvalidInput(format!(
                            "provided UIA snapshot token `{}` does not match `{trimmed}`",
                            element.element_token
                        )));
                    }
                    if !element.clickable || !allowed.contains_rect_center(&element.bounds) {
                        return Err(HoneyError::OutOfRegion(format!(
                            "element `{trimmed}` bounds {:?} fall outside external target window bounds",
                            element.bounds
                        )));
                    }
                }
            }
            GuardedActionKind::TypeText { text } => {
                if text.is_empty() {
                    return Err(HoneyError::InvalidInput(
                        "type_text payload must not be empty".to_owned(),
                    ));
                }
            }
            GuardedActionKind::Hotkey { keys } => {
                if keys.len() < 2 || keys.iter().any(|k| k.trim().is_empty()) {
                    return Err(HoneyError::InvalidInput(
                        "hotkey requires at least two non-blank key names".to_owned(),
                    ));
                }
                validate_hotkey_whitelist(keys)?;
            }
            GuardedActionKind::PressKey { key } => {
                let trimmed = key.trim();
                if trimmed.is_empty() {
                    return Err(HoneyError::InvalidInput(
                        "press_key requires a non-blank key name".to_owned(),
                    ));
                }
                validate_single_key_whitelist(trimmed)?;
            }
        }
        Ok(())
    }

    /// Executes a lockless Impulse Mode action bounded to the verified external target window,
    /// capturing pre/post `ObservationPack` evidence.
    pub fn execute_guarded_action(
        &mut self,
        gateway: &CuaGateway,
        inspector: &dyn WindowInspectorPort,
        session_id: &str,
        request: &GuardedActionRequest,
        uia_element: Option<&UiaElementSummary>,
    ) -> HoneyResult<GuardedActionReceipt> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "session_id must not be blank".to_owned(),
            ));
        }

        let live_win = inspector
            .inspect_window(self.state.target_window.hwnd)?
            .ok_or_else(|| {
                HoneyError::WindowLost(format!(
                    "impulse target window hwnd={} no longer exists",
                    self.state.target_window.hwnd
                ))
            })?;
        if live_win.pid == 0
            || live_win.pid == std::process::id()
            || live_win.pid != self.state.target_window.pid
            || live_win.minimized
            || !live_win.bounds.is_valid()
        {
            return Err(HoneyError::WindowLost(format!(
                "impulse target window hwnd={} is invalid, minimized, or owned by self",
                self.state.target_window.hwnd
            )));
        }
        self.state.target_window = live_win.clone();

        self.validate_action_bounds(&request.action, uia_element)?;

        let win_crop = live_win.bounds.to_crop_region();
        let pre_capture = gateway.capture_region_observation(
            sid,
            live_win.pid,
            live_win.hwnd,
            win_crop,
            win_crop,
            "impulse-pre",
        )?;

        let target = CuaActionTarget::window(live_win.pid, live_win.hwnd);
        let action_output = match &request.action {
            GuardedActionKind::Click {
                x,
                y,
                button,
                count,
            } => gateway.click(
                sid,
                &target,
                *x,
                *y,
                button.as_deref().unwrap_or("left"),
                count.unwrap_or(1),
            )?,
            GuardedActionKind::ClickAndType { x, y, text } => {
                let click_out = gateway.click(sid, &target, *x, *y, "left", 1)?;
                #[cfg(all(windows, not(test)))]
                std::thread::sleep(std::time::Duration::from_millis(60));
                let type_out = gateway.type_text(sid, &target, text)?;
                let engine = type_out
                    .get("engine")
                    .or_else(|| click_out.get("engine"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                serde_json::json!({
                    "engine": engine,
                    "tool": "click_and_type",
                    "click": click_out,
                    "type_text": type_out,
                })
            }
            GuardedActionKind::DoubleClick { x, y } => {
                gateway.click(sid, &target, *x, *y, "left", 2)?
            }
            GuardedActionKind::RightClick { x, y } => {
                gateway.click(sid, &target, *x, *y, "right", 1)?
            }
            GuardedActionKind::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => gateway.drag(sid, &target, *from_x, *from_y, *to_x, *to_y)?,
            GuardedActionKind::Scroll {
                x,
                y,
                direction,
                amount,
            } => gateway.scroll(sid, &target, *x, *y, direction, *amount)?,
            GuardedActionKind::TypeText { text } => gateway.type_text(sid, &target, text)?,
            GuardedActionKind::Hotkey { keys } => gateway.hotkey(sid, &target, keys)?,
            GuardedActionKind::PressKey { key } => {
                gateway.hotkey(sid, &target, std::slice::from_ref(key))?
            }
            GuardedActionKind::InvokeElement { element_token } => {
                gateway.click_element(sid, &target, element_token)?
            }
        };

        let post_capture = gateway.capture_region_observation(
            sid,
            live_win.pid,
            live_win.hwnd,
            win_crop,
            win_crop,
            "impulse-post",
        )?;

        let verification = if let Some(tol) = request.verify_bounds_tolerance_px {
            Some(gateway.verify_state_conservative(
                sid,
                live_win.pid,
                live_win.hwnd,
                vec![serde_json::json!({ "window": { "exists": true } })],
                win_crop,
                tol,
            )?)
        } else {
            None
        };

        let action_output_json =
            serde_json::to_string(&action_output).unwrap_or_else(|_| "null".to_owned());

        Ok(GuardedActionReceipt {
            lock_id: format!("impulse:{}", self.state.grant.token),
            session_id: sid.to_owned(),
            allowed_rect: live_win.bounds,
            pre_capture,
            post_capture,
            action_output_json,
            verification,
        })
    }

    /// Executes lockless Impulse action under per-target Single-Writer Mutex, modal check, and
    /// 3-failure `CircuitBreaker`.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_coordinated_action(
        &mut self,
        coordinator: &ChannelCoordinator,
        breaker: &CircuitBreaker,
        modal_checker: &dyn ModalCheckPort,
        gateway: &CuaGateway,
        inspector: &dyn WindowInspectorPort,
        session_id: &str,
        request: &GuardedActionRequest,
        uia_element: Option<&UiaElementSummary>,
    ) -> HoneyResult<GuardedActionReceipt> {
        let hwnd = self.state.target_window.hwnd;
        let target_key = format!("hwnd:{hwnd}");
        breaker.check_available(&target_key, ChannelKind::Cua)?;

        if modal_checker.has_blocking_modal(hwnd)? {
            return Err(HoneyError::ChannelConflict(format!(
                "blocking modal dialog detected on hwnd={hwnd}; dismiss modal before CUA action"
            )));
        }

        let _lease = coordinator.try_acquire(&target_key, ChannelKind::Cua)?;
        match self.execute_guarded_action(gateway, inspector, session_id, request, uia_element) {
            Ok(receipt) => {
                breaker.record_success(&target_key, ChannelKind::Cua);
                Ok(receipt)
            }
            Err(err) => {
                if matches!(
                    err,
                    HoneyError::SidecarUnavailable(_)
                        | HoneyError::WindowLost(_)
                        | HoneyError::Internal(_)
                ) {
                    breaker.record_failure(&target_key, ChannelKind::Cua);
                }
                Err(err)
            }
        }
    }
}

/// Unified guarded action dispatcher supporting both [`RegionSession<Locked>`] and lockless
/// [`RegionSession<TokenizedImpulse>`] (`consent_token` + external non-self target window).
#[allow(clippy::too_many_arguments)]
pub fn execute_guarded_action_with_ports<F>(
    active_region_slot: &Mutex<Option<RegionSession<Locked>>>,
    consent_store: &ImpulseConsentStore,
    clock: &dyn Clock,
    coordinator: &ChannelCoordinator,
    breaker: &CircuitBreaker,
    modal_checker: &dyn ModalCheckPort,
    inspector: &dyn WindowInspectorPort,
    mut ensure_gateway: F,
    reset_gateway: &dyn Fn(),
    workflows: Option<&WorkflowRepo>,
    session_id: &str,
    preferred_process_name: Option<&str>,
    request: GuardedActionRequest,
) -> HoneyResult<GuardedActionReceipt>
where
    F: FnMut() -> HoneyResult<CuaGateway>,
{
    let action_label = format!("{:?}", request.action);
    let trimmed_lock_id = request.lock_id.trim().to_owned();

    if !trimmed_lock_id.is_empty() {
        let lock_snapshot = {
            let guard = active_region_slot.lock().map_err(|err| {
                HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
            })?;
            let active = guard.as_ref().ok_or_else(|| {
                HoneyError::OutOfRegion("no active region lock is currently bound".to_owned())
            })?;
            active.lock_ref().clone()
        };

        if trimmed_lock_id != lock_snapshot.lock_id {
            return Err(HoneyError::InvalidInput(format!(
                "lock_id `{}` does not match active region lock `{}`",
                request.lock_id, lock_snapshot.lock_id
            )));
        }

        if let Some(ref approval) = request.approval {
            verify_bound_approval_for_action(
                &BoundApprovalLedger::new(),
                approval,
                &request.action,
                &lock_snapshot.lock_id,
                clock,
            )?;
        }

        let mut session = RegionSession::new().lock(lock_snapshot.clone())?;
        let gateway = ensure_gateway()?;

        let matched_res = match &request.action {
            GuardedActionKind::InvokeElement { element_token } => {
                let trimmed = element_token.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    inspect_region_uia_via_gateway(&gateway, session_id, &lock_snapshot).map(
                        |in_region| in_region.into_iter().find(|el| el.element_token == trimmed),
                    )
                }
            }
            _ => Ok(None),
        };

        let receipt_res = match matched_res {
            Ok(ref matched_uia) => session.execute_coordinated_action(
                coordinator,
                breaker,
                modal_checker,
                &gateway,
                inspector,
                session_id,
                &request,
                matched_uia.as_ref(),
            ),
            Err(err) => Err(err),
        };

        if matches!(receipt_res, Err(HoneyError::SidecarUnavailable(_))) {
            reset_gateway();
        }

        if let Some(repo) = workflows {
            record_action_audit(
                repo,
                "guarded_action",
                Some(lock_snapshot.lock_id.clone()),
                Some(lock_snapshot.target_hwnd),
                &action_label,
                &receipt_res,
                clock,
            );
        }

        let receipt = receipt_res?;
        if let Ok(mut guard) = active_region_slot.lock() {
            if guard
                .as_ref()
                .is_some_and(|current| current.lock_ref().lock_id == session.lock_ref().lock_id)
            {
                *guard = Some(session);
            }
        }
        return Ok(receipt);
    }

    let Some(raw_token) = request
        .consent_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return Err(HoneyError::ConsentRequired(
            "either an active region lockId or an explicit Impulse consentToken is required"
                .to_owned(),
        ));
    };

    // Validate token BEFORE touching any CUA RPC or inspector window enumeration.
    let peeked = consent_store.validate_grant_peek(&raw_token, clock)?;
    if let Some(ref approval) = request.approval {
        let expected_target = peeked
            .target_hwnd
            .map(|hwnd| format!("hwnd:{hwnd}"))
            .unwrap_or_else(|| "impulse".to_owned());
        verify_bound_approval_for_action(
            &BoundApprovalLedger::new(),
            approval,
            &request.action,
            &expected_target,
            clock,
        )?;
    }
    let mut cached_gateway: Option<CuaGateway> = None;

    let mut session = match RegionSession::new().authorize_impulse(
        consent_store,
        &raw_token,
        clock,
        inspector,
        None,
        preferred_process_name,
    ) {
        Ok(sess) => sess,
        Err(HoneyError::WindowLost(_)) if peeked.target_hwnd.is_none() => {
            let gw = ensure_gateway()?;
            let sess = RegionSession::new().authorize_impulse(
                consent_store,
                &raw_token,
                clock,
                inspector,
                Some(&gw),
                preferred_process_name,
            )?;
            cached_gateway = Some(gw);
            sess
        }
        Err(err) => return Err(err),
    };

    // Enforce whitelist & bounds BEFORE spawning/calling CUA if not already spawned.
    if let Err(err) = session.validate_action_bounds(&request.action, None) {
        if let Some(repo) = workflows {
            let err_res: HoneyResult<GuardedActionReceipt> = Err(err.clone());
            record_action_audit(
                repo,
                "impulse_lockless_action",
                None,
                Some(session.target_window_ref().hwnd),
                &action_label,
                &err_res,
                clock,
            );
        }
        return Err(err);
    }

    let gateway = match cached_gateway {
        Some(gw) => gw,
        None => ensure_gateway()?,
    };

    let target_hwnd = session.target_window_ref().hwnd;
    let receipt_res = session.execute_coordinated_action(
        coordinator,
        breaker,
        modal_checker,
        &gateway,
        inspector,
        session_id,
        &request,
        None,
    );

    if matches!(receipt_res, Err(HoneyError::SidecarUnavailable(_))) {
        reset_gateway();
    }

    if let Some(repo) = workflows {
        record_action_audit(
            repo,
            "impulse_lockless_action",
            None,
            Some(target_hwnd),
            &action_label,
            &receipt_res,
            clock,
        );
    }

    receipt_res
}

fn record_action_audit(
    workflows: &WorkflowRepo,
    event_kind: &str,
    lock_id: Option<String>,
    target_hwnd: Option<u64>,
    action_label: &str,
    receipt_res: &HoneyResult<GuardedActionReceipt>,
    clock: &dyn Clock,
) {
    match receipt_res {
        Ok(receipt) => {
            let _ = workflows.record_audit_event(&AuditEventRecord {
                id: uuid::Uuid::new_v4().to_string(),
                event_kind: event_kind.to_owned(),
                lock_id,
                target_hwnd,
                action_kind: action_label.to_owned(),
                outcome: "allowed".to_owned(),
                reason: None,
                pre_sha256: Some(receipt.pre_capture.sha256.clone()),
                post_sha256: Some(receipt.post_capture.sha256.clone()),
                created_at_ms: clock.now_unix_ms(),
            });
        }
        Err(err) => {
            let outcome = if matches!(err, HoneyError::OutOfRegion(_)) {
                "denied_out_of_region"
            } else {
                "failed"
            };
            let _ = workflows.record_audit_event(&AuditEventRecord {
                id: uuid::Uuid::new_v4().to_string(),
                event_kind: event_kind.to_owned(),
                lock_id,
                target_hwnd,
                action_kind: action_label.to_owned(),
                outcome: outcome.to_owned(),
                reason: Some(err.to_string()),
                pre_sha256: None,
                post_sha256: None,
                created_at_ms: clock.now_unix_ms(),
            });
        }
    }
}

fn normalize_key_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn validate_single_key_whitelist(raw: &str) -> HoneyResult<()> {
    const ALLOWED_SINGLE_KEYS: &[&str] = &[
        "enter",
        "return",
        "esc",
        "escape",
        "tab",
        "space",
        "backspace",
        "delete",
        "del",
        "up",
        "down",
        "left",
        "right",
        "home",
        "end",
        "pageup",
        "pagedown",
        "f1",
        "f2",
        "f3",
        "f4",
        "f5",
        "f6",
        "f7",
        "f8",
        "f9",
        "f10",
        "f11",
        "f12",
    ];
    let norm = normalize_key_name(raw);
    if ALLOWED_SINGLE_KEYS.contains(&norm.as_str()) {
        return Ok(());
    }
    Err(HoneyError::AdapterDenied(format!(
        "single key `{raw}` is not in the audited PressKey whitelist"
    )))
}

fn validate_hotkey_whitelist(keys: &[String]) -> HoneyResult<()> {
    let norm: Vec<String> = keys.iter().map(|k| normalize_key_name(k)).collect();
    let has_win = norm.iter().any(|k| {
        matches!(
            k.as_str(),
            "win" | "lwin" | "rwin" | "meta" | "super" | "cmd"
        )
    });
    if has_win {
        return Err(HoneyError::AdapterDenied(
            "system Win/Meta hotkey combinations are forbidden".to_owned(),
        ));
    }
    let has_alt = norm
        .iter()
        .any(|k| matches!(k.as_str(), "alt" | "lalt" | "ralt"));
    let has_ctrl = norm
        .iter()
        .any(|k| matches!(k.as_str(), "ctrl" | "control" | "lctrl" | "rctrl"));
    let has_shift = norm
        .iter()
        .any(|k| matches!(k.as_str(), "shift" | "lshift" | "rshift"));
    let has_f4 = norm.iter().any(|k| k == "f4");
    let has_esc = norm.iter().any(|k| matches!(k.as_str(), "esc" | "escape"));
    let has_del = norm.iter().any(|k| matches!(k.as_str(), "del" | "delete"));

    if (has_alt && has_f4) || (has_ctrl && has_shift && has_esc) || (has_ctrl && has_alt && has_del)
    {
        return Err(HoneyError::AdapterDenied(format!(
            "dangerous system hotkey {:?} is forbidden",
            keys
        )));
    }

    let non_modifiers: Vec<&str> = norm
        .iter()
        .map(String::as_str)
        .filter(|k| {
            !matches!(
                *k,
                "ctrl"
                    | "control"
                    | "lctrl"
                    | "rctrl"
                    | "shift"
                    | "lshift"
                    | "rshift"
                    | "alt"
                    | "lalt"
                    | "ralt"
            )
        })
        .collect();
    if non_modifiers.len() != 1 || !(has_ctrl || has_shift || has_alt) {
        return Err(HoneyError::AdapterDenied(format!(
            "hotkey {:?} must combine a modifier with a single whitelisted key",
            keys
        )));
    }

    let key = non_modifiers[0];
    let is_alnum = key.len() == 1 && key.bytes().all(|b| b.is_ascii_alphanumeric());
    if is_alnum || validate_single_key_whitelist(key).is_ok() {
        return Ok(());
    }
    Err(HoneyError::AdapterDenied(format!(
        "hotkey {:?} is not in the audited whitelist",
        keys
    )))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use image::{ImageBuffer, Rgba};

    use super::*;
    use crate::honey::cua_gateway::CuaRpcTransport;
    use crate::honey::error::FixedClock;

    struct MockInspector {
        snapshot: Mutex<Option<WindowSnapshot>>,
    }

    impl MockInspector {
        fn new(snapshot: Option<WindowSnapshot>) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
            }
        }

        fn set_snapshot(&self, snapshot: Option<WindowSnapshot>) {
            *self.snapshot.lock().expect("lock snapshot") = snapshot;
        }
    }

    impl WindowInspectorPort for MockInspector {
        fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
            let guard = self.snapshot.lock().expect("lock snapshot");
            Ok(guard.as_ref().filter(|w| w.hwnd == hwnd).cloned())
        }
    }

    struct CountingTransport {
        call_count: AtomicUsize,
        tool_names: Mutex<Vec<String>>,
    }

    impl CountingTransport {
        fn new() -> Self {
            Self {
                call_count: AtomicUsize::new(0),
                tool_names: Mutex::new(Vec::new()),
            }
        }

        fn count(&self) -> usize {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    impl CuaRpcTransport for CountingTransport {
        fn send_request(
            &self,
            _method: &str,
            params: serde_json::Value,
        ) -> HoneyResult<serde_json::Value> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            let name = params["name"].as_str().unwrap_or("").to_owned();
            self.tool_names
                .lock()
                .expect("lock names")
                .push(name.clone());
            let args = &params["arguments"];
            if name == "get_window_state" {
                let out = args["screenshot_out_file"]
                    .as_str()
                    .expect("screenshot_out_file");
                let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
                    ImageBuffer::from_pixel(800, 600, Rgba([20, 40, 60, 255]));
                img.save(out).expect("save png");
                Ok(serde_json::json!({
                    "structuredContent": {
                        "screenshot_file_path": out,
                        "elements_complete": true
                    }
                }))
            } else {
                Ok(serde_json::json!({
                    "structuredContent": { "ok": true }
                }))
            }
        }
    }

    fn base_lock() -> ActiveRegionLock {
        let win = ScreenRect {
            x: 50,
            y: 50,
            width: 800,
            height: 600,
        };
        let allowed = ScreenRect {
            x: 100,
            y: 100,
            width: 300,
            height: 200,
        };
        ActiveRegionLock {
            lock_id: "lock-1".to_owned(),
            target_hwnd: 0x1001,
            target_pid: 9001,
            process_name: "notepad.exe".to_owned(),
            window_title: "Untitled - Notepad".to_owned(),
            allowed_rect: allowed,
            relative_rect: allowed.compute_relative_to(&win).expect("relative"),
            dpi_scale: 1.0,
            locked_at: "1700000000000".to_owned(),
            snapshot_file_path: None,
        }
    }

    fn base_window() -> WindowSnapshot {
        WindowSnapshot {
            hwnd: 0x1001,
            pid: 9001,
            process_name: "notepad.exe".to_owned(),
            window_title: "Untitled - Notepad".to_owned(),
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

    #[test]
    fn out_of_bounds_rejections_make_zero_driver_calls_and_compliant_control_succeeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let transport = Arc::new(CountingTransport::new());
        let gateway = CuaGateway::new(
            Arc::clone(&transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            clock,
        );
        let inspector = MockInspector::new(Some(base_window()));
        let mut session = RegionSession::new().lock(base_lock()).expect("lock");

        // Positive rejection cases from SPEC-M2 Section 4.1 -> 0 underlying RPC calls.
        let rejected_actions = [
            GuardedActionKind::Click {
                x: 99,
                y: 150,
                button: None,
                count: None,
            },
            GuardedActionKind::Click {
                x: 401,
                y: 150,
                button: None,
                count: None,
            },
            GuardedActionKind::Drag {
                from_x: 150,
                from_y: 150,
                to_x: 500,
                to_y: 150,
            },
        ];

        for action in rejected_actions {
            let err = session
                .execute_guarded_action(
                    &gateway,
                    &inspector,
                    "sess-guard",
                    &GuardedActionRequest {
                        lock_id: "lock-1".to_owned(),
                        action,
                        verify_bounds_tolerance_px: None,
                        consent_token: None,
                        approval: None,
                    },
                    None,
                )
                .expect_err("out of region action must fail");
            assert!(matches!(err, HoneyError::OutOfRegion(_)), "got {err:?}");
            assert_eq!(
                transport.count(),
                0,
                "rejected action must never invoke CUA"
            );
        }

        // Element outside allowed region must also fail with 0 CUA invocations.
        let outside_elem = UiaElementSummary {
            element_token: "el-far".to_owned(),
            name: "Far Button".to_owned(),
            role: "Button".to_owned(),
            automation_id: None,
            bounds: ScreenRect {
                x: 450,
                y: 120,
                width: 40,
                height: 24,
            },
            clickable: true,
        };
        let elem_err = session
            .execute_guarded_action(
                &gateway,
                &inspector,
                "sess-guard",
                &GuardedActionRequest {
                    lock_id: "lock-1".to_owned(),
                    action: GuardedActionKind::InvokeElement {
                        element_token: "el-far".to_owned(),
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                Some(&outside_elem),
            )
            .expect_err("outside UIA element must fail");
        assert!(matches!(elem_err, HoneyError::OutOfRegion(_)));
        assert_eq!(transport.count(), 0);

        // Negative control: compliant point (200, 180) inside allowed_rect (100,100,300x200).
        let receipt = session
            .execute_guarded_action(
                &gateway,
                &inspector,
                "sess-guard",
                &GuardedActionRequest {
                    lock_id: "lock-1".to_owned(),
                    action: GuardedActionKind::Click {
                        x: 200,
                        y: 180,
                        button: None,
                        count: None,
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                None,
            )
            .expect("compliant click inside bounds must pass");

        assert_eq!(receipt.session_id, "sess-guard");
        assert_eq!(receipt.pre_capture.width, 300);
        assert_eq!(receipt.pre_capture.height, 200);
        assert_eq!(receipt.post_capture.width, 300);
        assert_eq!(receipt.post_capture.height, 200);
        assert_eq!(
            session.lock_ref().snapshot_file_path.as_deref(),
            Some(receipt.post_capture.file_path.as_str())
        );
        assert_eq!(transport.count(), 3); // pre get_window_state + click + post get_window_state
    }

    #[test]
    fn window_move_reanchors_allowed_rect_and_minimized_window_returns_window_lost() {
        let mut moved = base_window();
        moved.bounds.x += 80;
        moved.bounds.y += 45;
        let inspector = MockInspector::new(Some(moved));

        let mut session = RegionSession::new().lock(base_lock()).expect("lock");
        session
            .reanchor_and_validate_window(&inspector)
            .expect("reanchor after move");
        assert_eq!(
            session.lock_ref().allowed_rect,
            ScreenRect {
                x: 180,
                y: 145,
                width: 300,
                height: 200,
            }
        );

        let mut minimized = base_window();
        minimized.minimized = true;
        inspector.set_snapshot(Some(minimized));
        let err = session
            .reanchor_and_validate_window(&inspector)
            .expect_err("minimized window must fail");
        assert!(matches!(err, HoneyError::WindowLost(_)));

        inspector.set_snapshot(None);
        let closed_err = session
            .reanchor_and_validate_window(&inspector)
            .expect_err("closed window must fail");
        assert!(matches!(closed_err, HoneyError::WindowLost(_)));
    }

    struct MockNoModal;
    impl ModalCheckPort for MockNoModal {
        fn has_blocking_modal(&self, _hwnd: u64) -> HoneyResult<bool> {
            Ok(false)
        }
    }

    struct FailingSidecarTransport {
        calls: AtomicUsize,
    }

    impl CuaRpcTransport for FailingSidecarTransport {
        fn send_request(
            &self,
            _method: &str,
            _params: serde_json::Value,
        ) -> HoneyResult<serde_json::Value> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(HoneyError::SidecarUnavailable(
                "cua-driver timed out".to_owned(),
            ))
        }
    }

    #[test]
    fn coordinated_cua_respects_single_writer_lock_and_3_failure_circuit_breaker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let failing_transport = Arc::new(FailingSidecarTransport {
            calls: AtomicUsize::new(0),
        });
        let gateway = CuaGateway::new(
            Arc::clone(&failing_transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            Arc::clone(&clock) as Arc<dyn Clock>,
        );
        let inspector = MockInspector::new(Some(base_window()));
        let coordinator = ChannelCoordinator::new();
        let breaker = CircuitBreaker::with_clock(clock);
        let mut session = RegionSession::new().lock(base_lock()).expect("lock");

        let req = GuardedActionRequest {
            lock_id: "lock-1".to_owned(),
            action: GuardedActionKind::Click {
                x: 200,
                y: 180,
                button: None,
                count: None,
            },
            verify_bounds_tolerance_px: None,
            consent_token: None,
            approval: None,
        };

        // Holding EcosystemBridge lease conflicts with CUA immediately with 0 CUA calls.
        let bridge_lease = coordinator
            .try_acquire("hwnd:4097", ChannelKind::EcosystemBridge)
            .expect("bridge lock");
        let conflict = session
            .execute_coordinated_action(
                &coordinator,
                &breaker,
                &MockNoModal,
                &gateway,
                &inspector,
                "sess-coord",
                &req,
                None,
            )
            .expect_err("must reject concurrent CUA");
        assert!(matches!(conflict, HoneyError::ChannelConflict(_)));
        assert_eq!(failing_transport.calls.load(Ordering::SeqCst), 0);
        drop(bridge_lease);

        // 3 consecutive driver timeouts trip the circuit breaker.
        for attempt in 1..=3 {
            let err = session
                .execute_coordinated_action(
                    &coordinator,
                    &breaker,
                    &MockNoModal,
                    &gateway,
                    &inspector,
                    "sess-coord",
                    &req,
                    None,
                )
                .expect_err("expected sidecar failure");
            assert!(matches!(err, HoneyError::SidecarUnavailable(_)));
            assert_eq!(failing_transport.calls.load(Ordering::SeqCst), attempt);
        }

        // 4th attempt returns CircuitOpen without invoking CUA transport.
        let fourth = session
            .execute_coordinated_action(
                &coordinator,
                &breaker,
                &MockNoModal,
                &gateway,
                &inspector,
                "sess-coord",
                &req,
                None,
            )
            .expect_err("4th attempt must be blocked");
        assert!(matches!(fourth, HoneyError::CircuitOpen(_)));
        assert_eq!(failing_transport.calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn keyboard_actions_enforce_focus_bounds_and_hotkey_whitelist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let transport = Arc::new(CountingTransport::new());
        let gateway = CuaGateway::new(
            transport.clone(),
            dir.path().to_path_buf(),
            Arc::new(FixedClock::new(100)),
        );
        let win = WindowSnapshot {
            hwnd: 0x2001,
            pid: 99,
            process_name: "acad.exe".to_owned(),
            window_title: "AutoCAD".to_owned(),
            bounds: ScreenRect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            minimized: false,
            dpi_scale: 1.0,
        };
        let lock = ActiveRegionLock {
            lock_id: "lock-kbd".to_owned(),
            target_hwnd: 0x2001,
            target_pid: 99,
            process_name: "acad.exe".to_owned(),
            window_title: "AutoCAD".to_owned(),
            allowed_rect: ScreenRect {
                x: 100,
                y: 100,
                width: 300,
                height: 200,
            },
            relative_rect: ScreenRect {
                x: 100,
                y: 100,
                width: 300,
                height: 200,
            },
            dpi_scale: 1.0,
            locked_at: "100".to_owned(),
            snapshot_file_path: None,
        };
        let mut session = RegionSession::new().lock(lock).expect("lock");

        struct FocusMockInspector {
            win: WindowSnapshot,
            focus: Option<FocusedElementInfo>,
        }
        impl WindowInspectorPort for FocusMockInspector {
            fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
                Ok(if hwnd == self.win.hwnd {
                    Some(self.win.clone())
                } else {
                    None
                })
            }
            fn focused_element(&self) -> HoneyResult<Option<FocusedElementInfo>> {
                Ok(self.focus.clone())
            }
        }

        // 1. Focus outside allowed_rect -> OutOfRegion, 0 RPC calls.
        let outside_inspector = FocusMockInspector {
            win: win.clone(),
            focus: Some(FocusedElementInfo {
                hwnd: 0x2001,
                bounds: ScreenRect {
                    x: 500,
                    y: 450,
                    width: 40,
                    height: 20,
                },
            }),
        };
        let err = session
            .execute_guarded_action(
                &gateway,
                &outside_inspector,
                "sess-kbd",
                &GuardedActionRequest {
                    lock_id: "lock-kbd".to_owned(),
                    action: GuardedActionKind::TypeText {
                        text: "PLINE".to_owned(),
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                None,
            )
            .expect_err("out-of-region focus must reject");
        assert!(matches!(err, HoneyError::OutOfRegion(_)));
        assert_eq!(transport.count(), 0);

        // 2. Dangerous hotkey Alt+F4 -> AdapterDenied even when focus is inside.
        let inside_inspector = FocusMockInspector {
            win,
            focus: Some(FocusedElementInfo {
                hwnd: 0x2001,
                bounds: ScreenRect {
                    x: 150,
                    y: 150,
                    width: 80,
                    height: 24,
                },
            }),
        };
        let dangerous = session
            .execute_guarded_action(
                &gateway,
                &inside_inspector,
                "sess-kbd",
                &GuardedActionRequest {
                    lock_id: "lock-kbd".to_owned(),
                    action: GuardedActionKind::Hotkey {
                        keys: vec!["Alt".to_owned(), "F4".to_owned()],
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                None,
            )
            .expect_err("Alt+F4 must be denied");
        assert!(matches!(dangerous, HoneyError::AdapterDenied(_)));
        assert_eq!(transport.count(), 0);

        // 3. Allowed PressKey(Enter) with focus inside -> succeeds.
        session
            .execute_guarded_action(
                &gateway,
                &inside_inspector,
                "sess-kbd",
                &GuardedActionRequest {
                    lock_id: "lock-kbd".to_owned(),
                    action: GuardedActionKind::PressKey {
                        key: "Enter".to_owned(),
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                None,
            )
            .expect("PressKey Enter inside region should pass");
        assert!(transport.count() > 0);
    }

    #[test]
    fn lockless_impulse_consent_enforces_ttl_single_use_non_self_target_and_whitelist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let store = ImpulseConsentStore::new();
        let transport = Arc::new(CountingTransport::new());
        let gateway = CuaGateway::new(
            transport.clone(),
            dir.path().join("captures"),
            clock.clone(),
        );
        let coordinator = ChannelCoordinator::new();
        let breaker = CircuitBreaker::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let active_slot: Mutex<Option<RegionSession<Locked>>> = Mutex::new(None);

        let self_win = WindowSnapshot {
            hwnd: 0x9999,
            pid: std::process::id(),
            process_name: "honey.exe".to_owned(),
            window_title: "Honey".to_owned(),
            bounds: ScreenRect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            minimized: false,
            dpi_scale: 1.0,
        };
        let ext_win = WindowSnapshot {
            hwnd: 0x1001,
            pid: std::process::id().wrapping_add(42),
            process_name: "notepad.exe".to_owned(),
            window_title: "Untitled - Notepad".to_owned(),
            bounds: ScreenRect {
                x: 50,
                y: 50,
                width: 800,
                height: 600,
            },
            minimized: false,
            dpi_scale: 1.0,
        };

        struct MultiWindowInspector {
            wins: Vec<WindowSnapshot>,
        }
        impl WindowInspectorPort for MultiWindowInspector {
            fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
                Ok(self.wins.iter().find(|w| w.hwnd == hwnd).cloned())
            }
            fn list_visible_windows(&self) -> HoneyResult<Vec<WindowSnapshot>> {
                Ok(self.wins.clone())
            }
        }
        let inspector = MultiWindowInspector {
            wins: vec![self_win.clone(), ext_win.clone()],
        };

        // 1. Blank task summary rejected.
        let blank_err = store
            .issue_grant("   ", None, None, clock.as_ref())
            .expect_err("blank task_summary must fail");
        assert!(matches!(blank_err, HoneyError::InvalidInput(_)));

        // 2. Missing token + no lock -> ConsentRequired with 0 CUA calls.
        let no_token = execute_guarded_action_with_ports(
            &active_slot,
            &store,
            clock.as_ref(),
            &coordinator,
            &breaker,
            &MockNoModal,
            &inspector,
            || Ok(gateway.clone()),
            &|| {},
            None,
            "sess-imp",
            None,
            GuardedActionRequest {
                lock_id: String::new(),
                action: GuardedActionKind::TypeText {
                    text: "hello".to_owned(),
                },
                verify_bounds_tolerance_px: None,
                consent_token: None,
                approval: None,
            },
        )
        .expect_err("missing token must fail");
        assert!(matches!(no_token, HoneyError::ConsentRequired(_)));
        assert_eq!(transport.count(), 0);

        // 3. Expired token -> ConsentRequired with 0 CUA calls.
        let exp_grant = store
            .issue_grant(
                "Type note",
                Some(ext_win.hwnd),
                Some(ext_win.pid),
                clock.as_ref(),
            )
            .expect("issue grant");
        clock.advance_ms(IMPULSE_CONSENT_TTL_MS);
        let expired_err = execute_guarded_action_with_ports(
            &active_slot,
            &store,
            clock.as_ref(),
            &coordinator,
            &breaker,
            &MockNoModal,
            &inspector,
            || Ok(gateway.clone()),
            &|| {},
            None,
            "sess-imp",
            None,
            GuardedActionRequest {
                lock_id: String::new(),
                action: GuardedActionKind::TypeText {
                    text: "hello".to_owned(),
                },
                verify_bounds_tolerance_px: None,
                consent_token: Some(exp_grant.token),
                approval: None,
            },
        )
        .expect_err("expired grant must fail");
        assert!(matches!(expired_err, HoneyError::ConsentRequired(_)));
        assert_eq!(transport.count(), 0);

        // 4. Targeting Honey's own PID -> ConsentRequired with 0 CUA calls.
        let self_grant = store
            .issue_grant(
                "Self click",
                Some(self_win.hwnd),
                Some(self_win.pid),
                clock.as_ref(),
            )
            .expect("issue self grant");
        let self_err = execute_guarded_action_with_ports(
            &active_slot,
            &store,
            clock.as_ref(),
            &coordinator,
            &breaker,
            &MockNoModal,
            &inspector,
            || Ok(gateway.clone()),
            &|| {},
            None,
            "sess-imp",
            None,
            GuardedActionRequest {
                lock_id: String::new(),
                action: GuardedActionKind::Click {
                    x: 100,
                    y: 100,
                    button: None,
                    count: None,
                },
                verify_bounds_tolerance_px: None,
                consent_token: Some(self_grant.token),
                approval: None,
            },
        )
        .expect_err("self target must fail");
        assert!(matches!(self_err, HoneyError::ConsentRequired(_)));
        assert_eq!(transport.count(), 0);

        // 5. Valid grant with target_hwnd=None resolves external non-self window and executes once;
        //    reusing the same token fails closed with 0 CUA calls.
        let valid_grant = store
            .issue_grant("Type PLINE into Notepad", None, None, clock.as_ref())
            .expect("issue valid grant");
        let receipt = execute_guarded_action_with_ports(
            &active_slot,
            &store,
            clock.as_ref(),
            &coordinator,
            &breaker,
            &MockNoModal,
            &inspector,
            || Ok(gateway.clone()),
            &|| {},
            None,
            "sess-imp",
            Some("notepad.exe"),
            GuardedActionRequest {
                lock_id: String::new(),
                action: GuardedActionKind::TypeText {
                    text: "PLINE".to_owned(),
                },
                verify_bounds_tolerance_px: None,
                consent_token: Some(valid_grant.token.clone()),
                approval: None,
            },
        )
        .expect("lockless impulse should succeed against external window");
        assert_eq!(receipt.allowed_rect, ext_win.bounds);
        assert_eq!(transport.count(), 3);

        let reuse_err = execute_guarded_action_with_ports(
            &active_slot,
            &store,
            clock.as_ref(),
            &coordinator,
            &breaker,
            &MockNoModal,
            &inspector,
            || Ok(gateway.clone()),
            &|| {},
            None,
            "sess-imp",
            None,
            GuardedActionRequest {
                lock_id: String::new(),
                action: GuardedActionKind::TypeText {
                    text: "PLINE".to_owned(),
                },
                verify_bounds_tolerance_px: None,
                consent_token: Some(valid_grant.token),
                approval: None,
            },
        )
        .expect_err("single-use token must not work twice");
        assert!(matches!(reuse_err, HoneyError::ConsentRequired(_)));
        assert_eq!(transport.count(), 3);

        // 6. Dangerous hotkey Alt+F4 rejected even with valid token and 0 CUA calls.
        let hotkey_grant = store
            .issue_grant("Bad hotkey", None, None, clock.as_ref())
            .expect("issue hotkey grant");
        let hotkey_err = execute_guarded_action_with_ports(
            &active_slot,
            &store,
            clock.as_ref(),
            &coordinator,
            &breaker,
            &MockNoModal,
            &inspector,
            || Ok(gateway.clone()),
            &|| {},
            None,
            "sess-imp",
            None,
            GuardedActionRequest {
                lock_id: String::new(),
                action: GuardedActionKind::Hotkey {
                    keys: vec!["Alt".to_owned(), "F4".to_owned()],
                },
                verify_bounds_tolerance_px: None,
                consent_token: Some(hotkey_grant.token),
                approval: None,
            },
        )
        .expect_err("Alt+F4 must be denied in lockless impulse");
        assert!(matches!(hotkey_err, HoneyError::AdapterDenied(_)));
        assert_eq!(transport.count(), 3);
    }

    #[test]
    fn click_and_type_enforces_bounds_atomicity_and_post_click_focus() {
        struct FocusInspector {
            win: WindowSnapshot,
            focus: Option<FocusedElementInfo>,
        }
        impl WindowInspectorPort for FocusInspector {
            fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
                Ok((hwnd == self.win.hwnd).then(|| self.win.clone()))
            }
            fn focused_element(&self) -> HoneyResult<Option<FocusedElementInfo>> {
                Ok(self.focus.clone())
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let transport = Arc::new(CountingTransport::new());
        let gateway = CuaGateway::new(
            Arc::clone(&transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            clock,
        );
        let ok_inspector = FocusInspector {
            win: base_window(),
            focus: Some(FocusedElementInfo {
                hwnd: 0x1001,
                bounds: ScreenRect {
                    x: 150,
                    y: 140,
                    width: 80,
                    height: 24,
                },
            }),
        };

        let mut session = RegionSession::new().lock(base_lock()).expect("lock");

        // 1. Positive rejections make 0 driver calls.
        let bad_coords = session
            .execute_guarded_action(
                &gateway,
                &ok_inspector,
                "sess-cat",
                &GuardedActionRequest {
                    lock_id: "lock-1".to_owned(),
                    action: GuardedActionKind::ClickAndType {
                        x: 99,
                        y: 150,
                        text: "hello".to_owned(),
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                None,
            )
            .expect_err("out-of-bounds ClickAndType must fail");
        assert!(matches!(bad_coords, HoneyError::OutOfRegion(_)));

        let empty_text = session
            .execute_guarded_action(
                &gateway,
                &ok_inspector,
                "sess-cat",
                &GuardedActionRequest {
                    lock_id: "lock-1".to_owned(),
                    action: GuardedActionKind::ClickAndType {
                        x: 160,
                        y: 150,
                        text: String::new(),
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                None,
            )
            .expect_err("empty text ClickAndType must fail");
        assert!(matches!(empty_text, HoneyError::InvalidInput(_)));
        assert_eq!(transport.count(), 0);

        // 2. Compliant negative control executes pre -> click -> type_text -> post atomically.
        let receipt = session
            .execute_guarded_action(
                &gateway,
                &ok_inspector,
                "sess-cat",
                &GuardedActionRequest {
                    lock_id: "lock-1".to_owned(),
                    action: GuardedActionKind::ClickAndType {
                        x: 160,
                        y: 150,
                        text: "PLINE".to_owned(),
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                None,
            )
            .expect("compliant ClickAndType should succeed");
        let tools = transport
            .tool_names
            .lock()
            .expect("lock tool names")
            .clone();
        assert_eq!(
            tools,
            vec!["get_window_state", "click", "type_text", "get_window_state"]
        );
        assert_eq!(
            session.lock_ref().snapshot_file_path.as_deref(),
            Some(receipt.post_capture.file_path.as_str())
        );
        let output: serde_json::Value =
            serde_json::from_str(&receipt.action_output_json).expect("valid combined json");
        assert_eq!(output["tool"], "click_and_type");

        // 3. Post-click focus outside locked region blocks type_text with 0 type_text calls.
        let bad_focus_transport = Arc::new(CountingTransport::new());
        let bad_focus_gw = CuaGateway::new(
            Arc::clone(&bad_focus_transport) as Arc<dyn CuaRpcTransport>,
            dir.path().join("captures"),
            Arc::new(FixedClock::new(1_700_000_000_001)),
        );
        let bad_focus_inspector = FocusInspector {
            win: base_window(),
            focus: Some(FocusedElementInfo {
                hwnd: 0x1001,
                bounds: ScreenRect {
                    x: 500,
                    y: 400,
                    width: 80,
                    height: 24,
                },
            }),
        };
        let err = session
            .execute_guarded_action(
                &bad_focus_gw,
                &bad_focus_inspector,
                "sess-cat",
                &GuardedActionRequest {
                    lock_id: "lock-1".to_owned(),
                    action: GuardedActionKind::ClickAndType {
                        x: 160,
                        y: 150,
                        text: "PLINE".to_owned(),
                    },
                    verify_bounds_tolerance_px: None,
                    consent_token: None,
                    approval: None,
                },
                None,
            )
            .expect_err("out-of-region post-click focus must reject type_text");
        assert!(matches!(err, HoneyError::OutOfRegion(_)));
        let bad_tools = bad_focus_transport
            .tool_names
            .lock()
            .expect("lock tool names")
            .clone();
        assert_eq!(bad_tools, vec!["get_window_state", "click"]);
    }

    #[test]
    fn bound_approval_verifies_digest_revision_target_expiry_and_single_use() {
        let clock = crate::honey::error::FixedClock::new(1_000_000);
        let ledger = BoundApprovalLedger::new();
        let action = GuardedActionKind::Click {
            x: 10,
            y: 20,
            button: Some("left".to_owned()),
            count: Some(1),
        };
        let canonical = serde_json::to_string(&action).expect("serialize action");
        let digest = compute_action_digest("guarded_action", &canonical);
        let valid = BoundApproval {
            approval_id: "appr-1".to_owned(),
            task_id: "task-1".to_owned(),
            action_digest: digest.clone(),
            revision: 3,
            target: "lock-1".to_owned(),
            expires_at_ms: 1_060_000,
        };

        assert!(ledger
            .verify_and_consume(&valid, &digest, 3, "lock-1", &clock)
            .is_ok());
        assert!(ledger
            .verify_and_consume(&valid, &digest, 3, "lock-1", &clock)
            .is_err());

        let wrong_digest = BoundApproval {
            approval_id: "appr-2".to_owned(),
            action_digest: "deadbeef".to_owned(),
            ..valid.clone()
        };
        assert!(ledger
            .verify_and_consume(&wrong_digest, &digest, 3, "lock-1", &clock)
            .is_err());

        let wrong_rev = BoundApproval {
            approval_id: "appr-3".to_owned(),
            revision: 2,
            ..valid.clone()
        };
        assert!(ledger
            .verify_and_consume(&wrong_rev, &digest, 3, "lock-1", &clock)
            .is_err());

        let wrong_target = BoundApproval {
            approval_id: "appr-4".to_owned(),
            target: "lock-other".to_owned(),
            ..valid.clone()
        };
        assert!(ledger
            .verify_and_consume(&wrong_target, &digest, 3, "lock-1", &clock)
            .is_err());

        let expired = BoundApproval {
            approval_id: "appr-5".to_owned(),
            expires_at_ms: 999_999,
            ..valid
        };
        assert!(ledger
            .verify_and_consume(&expired, &digest, 3, "lock-1", &clock)
            .is_err());
    }
}
