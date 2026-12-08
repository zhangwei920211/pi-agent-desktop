use crate::honey::cua_gateway::{CuaActionTarget, CuaGateway, ObservationPack, VerificationEvaluation};
use crate::honey::ecosystem_bridge::{ChannelCoordinator, ChannelKind, CircuitBreaker, ModalCheckPort};
use crate::honey::error::{HoneyError, HoneyResult};
use crate::honey::region::{ActiveRegionLock, ScreenRect, UiaElementSummary, WindowInspectorPort, WindowSnapshot};

/// Typestate marker: no target window region is locked yet (action execution methods do not exist).
#[derive(Debug, Default)]
pub struct Unlocked;

/// Typestate marker: bound to a validated external HWND, PID, and physical `allowed_rect`.
#[derive(Debug, Clone)]
pub struct Locked {
    pub lock: ActiveRegionLock,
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
    InvokeElement {
        element_token: String,
    },
}

/// Unified request payload accepted by `honey_execute_guarded_action` (`SPEC-M2` 3.3).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GuardedActionRequest {
    pub lock_id: String,
    pub action: GuardedActionKind,
    pub verify_bounds_tolerance_px: Option<f64>,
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

    /// Step 3 of `SPEC-M2` 3.2: unbypassable physical bounds verification before any CUA RPC.
    pub fn validate_action_bounds(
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
            }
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
        self.validate_action_bounds(&request.action, uia_element)?;

        // Step 4a: Pre-action ObservationPack cropped to `allowed_rect`.
        let win_crop = win.bounds.to_crop_region();
        let rect_crop = allowed.to_crop_region();
        let pre_capture = gateway.capture_region_observation(
            sid, win.pid, win.hwnd, win_crop, rect_crop, "pre",
        )?;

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
            GuardedActionKind::InvokeElement { element_token } => {
                gateway.click_element(sid, &target, element_token)?
            }
        };

        // Step 4c: Post-action ObservationPack cropped to `allowed_rect`.
        let post_capture = gateway.capture_region_observation(
            sid, win.pid, win.hwnd, win_crop, rect_crop, "post",
        )?;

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

        let action_output_json = serde_json::to_string(&action_output)
            .unwrap_or_else(|_| "null".to_owned());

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
        let hwnd = self.state.lock.target_hwnd;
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
            self.tool_names.lock().expect("lock names").push(name.clone());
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
                    },
                    None,
                )
                .expect_err("out of region action must fail");
            assert!(matches!(err, HoneyError::OutOfRegion(_)), "got {err:?}");
            assert_eq!(transport.count(), 0, "rejected action must never invoke CUA");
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
                },
                None,
            )
            .expect("compliant click inside bounds must pass");

        assert_eq!(receipt.session_id, "sess-guard");
        assert_eq!(receipt.pre_capture.width, 300);
        assert_eq!(receipt.pre_capture.height, 200);
        assert_eq!(receipt.post_capture.width, 300);
        assert_eq!(receipt.post_capture.height, 200);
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
            Err(HoneyError::SidecarUnavailable("cua-driver timed out".to_owned()))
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
            clock,
        );
        let inspector = MockInspector::new(Some(base_window()));
        let coordinator = ChannelCoordinator::new();
        let breaker = CircuitBreaker::new();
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
}
