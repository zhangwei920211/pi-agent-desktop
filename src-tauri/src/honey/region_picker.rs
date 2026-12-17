use tauri::{
    Manager, PhysicalPosition, PhysicalSize, Position, Size, WebviewUrl, WebviewWindowBuilder,
};

use crate::honey::cua_gateway::CuaGateway;
use crate::honey::error::{Clock, HoneyError, HoneyResult};
use crate::honey::region::{
    ActiveRegionLock, LogicalSelectionRect, ScreenRect, UiaElementSummary, WindowInspectorPort,
    WindowSnapshot,
};

/// Window label for Honey's transparent multi-screen region selector overlay.
pub const REGION_PICKER_WINDOW_LABEL: &str = "honey-region-picker";
/// Next.js App Router path rendered inside the region picker overlay window.
pub const REGION_PICKER_ROUTE: &str = "/region-picker";
/// Tauri event pushed whenever the active region lock or its snapshot changes.
pub const REGION_LOCK_EVENT_NAME: &str = "honey://region-lock-updated";

/// Intersects user selection against target window bounds and builds an [`ActiveRegionLock`].
pub fn compute_region_lock(
    selection: ScreenRect,
    window: &WindowSnapshot,
    clock: &dyn Clock,
) -> HoneyResult<ActiveRegionLock> {
    if !selection.is_valid() {
        return Err(HoneyError::InvalidInput(
            "selected screen region must have positive width and height".to_owned(),
        ));
    }
    if window.hwnd == 0 || window.pid == 0 || window.minimized || !window.bounds.is_valid() {
        return Err(HoneyError::WindowLost(
            "target window underneath selection is invalid or minimized".to_owned(),
        ));
    }

    let allowed_rect = selection.intersect(&window.bounds).ok_or_else(|| {
        HoneyError::OutOfRegion(format!(
            "selected rect {:?} does not overlap target window `{}` bounds {:?}",
            selection, window.window_title, window.bounds
        ))
    })?;

    let relative_rect = allowed_rect.compute_relative_to(&window.bounds)?;
    let scale = if window.dpi_scale.is_finite() && window.dpi_scale > 0.0 {
        window.dpi_scale
    } else {
        1.0
    };

    Ok(ActiveRegionLock {
        lock_id: uuid::Uuid::new_v4().to_string(),
        target_hwnd: window.hwnd,
        target_pid: window.pid,
        process_name: window.process_name.clone(),
        window_title: window.window_title.clone(),
        allowed_rect,
        relative_rect,
        dpi_scale: scale,
        locked_at: clock.now_unix_ms().to_string(),
        snapshot_file_path: None,
    })
}

/// Filters clickable UIA elements strictly to those whose click centers fall inside `allowed_rect`.
pub fn filter_uia_elements_in_region(
    elements: Vec<UiaElementSummary>,
    allowed_rect: &ScreenRect,
) -> Vec<UiaElementSummary> {
    elements
        .into_iter()
        .filter(|el| el.clickable && allowed_rect.contains_rect_center(&el.bounds))
        .collect()
}

/// Parses clickable UIA elements returned by `cua-driver` `get_window_state` JSON output.
pub fn parse_uia_elements_from_window_state(
    state_json: &serde_json::Value,
) -> Vec<UiaElementSummary> {
    let Some(items) = state_json.get("elements").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Some(token) = item
            .get("element_token")
            .or_else(|| item.get("elementToken"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let Some(bounds) = parse_element_bounds(item) else {
            continue;
        };

        let name = item
            .get("name")
            .or_else(|| item.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        let role = item
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown")
            .trim()
            .to_owned();
        let automation_id = item
            .get("automation_id")
            .or_else(|| item.get("automationId"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let enabled = item
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        parsed.push(UiaElementSummary {
            element_token: token.to_owned(),
            name,
            role,
            automation_id,
            bounds,
            clickable: enabled,
        });
    }
    parsed
}

fn parse_element_bounds(item: &serde_json::Value) -> Option<ScreenRect> {
    let rect_obj = item
        .get("bounds")
        .or_else(|| item.get("frame"))
        .or_else(|| item.get("rect"))?;
    let x = rect_obj.get("x")?.as_f64()?.round() as i32;
    let y = rect_obj.get("y")?.as_f64()?.round() as i32;
    let width = rect_obj
        .get("width")
        .or_else(|| rect_obj.get("w"))?
        .as_f64()?
        .round()
        .max(0.0) as u32;
    let height = rect_obj
        .get("height")
        .or_else(|| rect_obj.get("h"))?
        .as_f64()?
        .round()
        .max(0.0) as u32;
    let rect = ScreenRect {
        x,
        y,
        width,
        height,
    };
    rect.is_valid().then_some(rect)
}

/// Fetches live window UIA tree via `CuaGateway`, escalating `max_elements` (`250 -> 750 -> 2000`)
/// when `degraded`, `elements_complete == false`, or `truncated == true`, and returns only
/// in-region clickable controls.
pub fn inspect_region_uia_via_gateway(
    gateway: &CuaGateway,
    session_id: &str,
    lock: &ActiveRegionLock,
) -> HoneyResult<Vec<UiaElementSummary>> {
    const BUDGETS: [u32; 3] = [250, 750, 2000];
    let mut final_parsed = Vec::new();
    let mut final_degraded = false;
    let mut final_degraded_reason: Option<String> = None;

    for &budget in &BUDGETS {
        let state_json = gateway.get_window_state(
            session_id,
            lock.target_pid,
            lock.target_hwnd,
            budget,
            None,
        )?;
        let degraded = state_json.get("degraded").and_then(|v| v.as_bool()) == Some(true);
        let elements_incomplete = state_json
            .get("elements_complete")
            .or_else(|| state_json.get("elementsComplete"))
            .and_then(|v| v.as_bool())
            == Some(false);
        let truncated = state_json.get("truncated").and_then(|v| v.as_bool()) == Some(true);

        final_parsed = parse_uia_elements_from_window_state(&state_json);
        final_degraded = degraded;
        final_degraded_reason = state_json
            .get("degraded_reason")
            .or_else(|| state_json.get("degradedReason"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        if !degraded && !elements_incomplete && !truncated {
            break;
        }
    }

    if final_degraded && final_parsed.is_empty() {
        let reason = final_degraded_reason
            .unwrap_or_else(|| "UIA tree remained degraded with zero parsed elements".to_owned());
        return Err(HoneyError::ToolFailed(format!(
            "inspect_region_uia failed at max_elements=2000: {reason}"
        )));
    }

    Ok(filter_uia_elements_in_region(
        final_parsed,
        &lock.allowed_rect,
    ))
}

/// Converts CSS/logical selection coordinates using caller-supplied overrides or resolved fallbacks.
pub fn convert_logical_selection_to_physical(
    selection: &LogicalSelectionRect,
    fallback_origin_x: i32,
    fallback_origin_y: i32,
    fallback_dpi_scale: f64,
) -> HoneyResult<ScreenRect> {
    selection.to_physical(fallback_origin_x, fallback_origin_y, fallback_dpi_scale)
}

/// Resolves the transparent Region Picker overlay's physical origin and DPI scale via Tauri + Win32
/// and converts `selection` into virtual desktop physical pixel coordinates.
pub fn resolve_logical_selection_for_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    selection: &LogicalSelectionRect,
) -> HoneyResult<ScreenRect> {
    let vb = platform::virtual_desktop_bounds();
    let picker = app.get_webview_window(REGION_PICKER_WINDOW_LABEL);

    let (origin_x, origin_y) = picker
        .as_ref()
        .and_then(|win| win.inner_position().ok())
        .map(|pos| (pos.x, pos.y))
        .unwrap_or((vb.x, vb.y));

    let fallback_dpi = {
        #[cfg(windows)]
        {
            picker
                .as_ref()
                .and_then(|win| win.hwnd().ok())
                .map(|hwnd| platform::dpi_scale_for_window(hwnd.0 as isize))
                .filter(|scale| scale.is_finite() && *scale > 0.0)
                .or_else(|| {
                    picker
                        .as_ref()
                        .and_then(|win| win.scale_factor().ok())
                        .filter(|scale| scale.is_finite() && *scale > 0.0)
                })
                .unwrap_or_else(|| {
                    let est_x = origin_x.saturating_add(selection.x.round() as i32);
                    let est_y = origin_y.saturating_add(selection.y.round() as i32);
                    platform::dpi_scale_for_point(est_x, est_y)
                })
        }
        #[cfg(not(windows))]
        {
            picker
                .as_ref()
                .and_then(|win| win.scale_factor().ok())
                .filter(|scale| scale.is_finite() && *scale > 0.0)
                .unwrap_or(1.0)
        }
    };

    convert_logical_selection_to_physical(selection, origin_x, origin_y, fallback_dpi)
}

/// Resolves a live, non-minimized, non-self (`pid != std::process::id()`) external target window
/// for lockless Impulse Mode execution.
pub fn resolve_external_target_window(
    inspector: &dyn WindowInspectorPort,
    gateway: Option<&CuaGateway>,
    requested_hwnd: Option<u64>,
    preferred_process_name: Option<&str>,
) -> HoneyResult<WindowSnapshot> {
    let self_pid = std::process::id();

    if let Some(hwnd) = requested_hwnd {
        if hwnd == 0 {
            return Err(HoneyError::WindowLost(
                "target_hwnd must be non-zero for lockless impulse execution".to_owned(),
            ));
        }
        let snap = inspector.inspect_window(hwnd)?.ok_or_else(|| {
            HoneyError::WindowLost(format!("target window hwnd={hwnd} does not exist"))
        })?;
        if snap.pid == 0 || snap.pid == self_pid {
            return Err(HoneyError::ConsentRequired(format!(
                "refusing lockless impulse action against Honey's own process (pid={})",
                snap.pid
            )));
        }
        if snap.minimized || !snap.bounds.is_valid() {
            return Err(HoneyError::WindowLost(format!(
                "target window `{}` (hwnd={hwnd}) is minimized or has invalid bounds",
                snap.window_title
            )));
        }
        return Ok(snap);
    }

    let preferred = preferred_process_name
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let visible: Vec<WindowSnapshot> = inspector
        .list_visible_windows()?
        .into_iter()
        .filter(|w| {
            w.hwnd != 0 && w.pid != 0 && w.pid != self_pid && !w.minimized && w.bounds.is_valid()
        })
        .collect();

    if let Some(proc_name) = preferred {
        if let Some(matched) = visible
            .iter()
            .find(|w| w.process_name.eq_ignore_ascii_case(proc_name))
        {
            return Ok(matched.clone());
        }
        let matching: Vec<WindowSnapshot> = inspector
            .find_matching_windows(proc_name, "")?
            .into_iter()
            .filter(|w| {
                w.hwnd != 0
                    && w.pid != 0
                    && w.pid != self_pid
                    && !w.minimized
                    && w.bounds.is_valid()
            })
            .collect();
        if let Some(first) = matching.into_iter().next() {
            return Ok(first);
        }
    }

    if let Some(top) = visible.into_iter().next() {
        return Ok(top);
    }

    if let Some(gw) = gateway {
        let list_payload = gw.list_windows(None, Some(true))?;
        if let Some(entries) = list_payload.get("windows").and_then(|v| v.as_array()) {
            let mut candidates: Vec<(i64, WindowSnapshot)> = Vec::new();
            for item in entries {
                let hwnd = item.get("window_id").and_then(|v| v.as_u64()).unwrap_or(0);
                let pid = item
                    .get("pid")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u32::try_from(p).ok())
                    .unwrap_or(0);
                let minimized = item
                    .get("minimized")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let on_screen = item
                    .get("is_on_screen")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if hwnd == 0 || pid == 0 || pid == self_pid || minimized || !on_screen {
                    continue;
                }
                let Some(bounds) = parse_element_bounds(item) else {
                    continue;
                };
                let process_name = item
                    .get("app_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let window_title = item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let z_index = item
                    .get("z_index")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(i64::MIN);
                candidates.push((
                    z_index,
                    WindowSnapshot {
                        hwnd,
                        pid,
                        process_name,
                        window_title,
                        bounds,
                        minimized: false,
                        dpi_scale: 1.0,
                    },
                ));
            }
            candidates.sort_by_key(|a| std::cmp::Reverse(a.0));

            let picked = if let Some(proc_name) = preferred {
                candidates
                    .iter()
                    .find(|(_, w)| w.process_name.eq_ignore_ascii_case(proc_name))
                    .map(|(_, w)| w.clone())
                    .or_else(|| candidates.first().map(|(_, w)| w.clone()))
            } else {
                candidates.first().map(|(_, w)| w.clone())
            };

            if let Some(gw_snap) = picked {
                if let Some(inspected) = inspector.inspect_window(gw_snap.hwnd)? {
                    if inspected.pid != 0
                        && inspected.pid != self_pid
                        && !inspected.minimized
                        && inspected.bounds.is_valid()
                    {
                        return Ok(inspected);
                    }
                } else {
                    return Ok(gw_snap);
                }
            }
        }
    }

    Err(HoneyError::WindowLost(
        "no visible non-self external target window could be resolved for lockless impulse"
            .to_owned(),
    ))
}

/// Opens or re-focuses Honey's transparent multi-screen Region Picker overlay window.
pub fn open_region_picker_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> HoneyResult<()> {
    let _guard = PICKER_LOCK
        .lock()
        .map_err(|_| HoneyError::Internal("picker mutex".into()))?;
    // Confirmation destroys the overlay before capturing the underlying window.
    // Do not let a second picker take ownership of the hidden main window then.
    if MAIN_HIDDEN_FOR_PICKER.load(Ordering::SeqCst)
        || app.get_webview_window(REGION_PICKER_WINDOW_LABEL).is_some()
    {
        return Err(HoneyError::ChannelConflict("picker already open".into()));
    }
    let vb = platform::virtual_desktop_bounds();
    let generation = NEXT.fetch_add(1, Ordering::SeqCst);
    let main_window = app.get_webview_window("main").ok_or_else(|| {
        HoneyError::Internal("main desktop window missing; cannot derive overlay URL".to_owned())
    })?;
    let base_url = main_window
        .url()
        .map_err(|err| HoneyError::Internal(format!("failed to read main window URL: {err}")))?;
    let mut picker_url = build_picker_url(&base_url)?;
    picker_url
        .query_pairs_mut()
        .append_pair("generation", &generation.to_string());

    hide_main_window_for_picker(&main_window);

    let window = WebviewWindowBuilder::new(
        app,
        REGION_PICKER_WINDOW_LABEL,
        WebviewUrl::External(picker_url),
    )
    .title("Honey Region Picker")
    .visible(false)
    .focused(false)
    .transparent(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .resizable(false)
    .position(f64::from(vb.x), f64::from(vb.y))
    .inner_size(f64::from(vb.width), f64::from(vb.height))
    .build()
    .map_err(|err| {
        restore_main_window_if_hidden(app);
        HoneyError::Internal(format!(
            "failed to create region picker overlay window: {err}"
        ))
    })?;

    let init = || -> HoneyResult<()> {
        window
            .set_ignore_cursor_events(true)
            .map_err(window_error)?;
        window
            .set_position(Position::Physical(PhysicalPosition::new(vb.x, vb.y)))
            .map_err(window_error)?;
        window
            .set_size(Size::Physical(PhysicalSize::new(vb.width, vb.height)))
            .map_err(window_error)?;
        // WebView pointer coordinates start at the client origin. Windows can
        // retain a non-client inset even on an undecorated transparent window.
        let origin = window.inner_position().map_err(window_error)?;
        if (origin.x, origin.y) != (vb.x, vb.y) {
            let outer = window.outer_position().map_err(window_error)?;
            window
                .set_position(Position::Physical(PhysicalPosition::new(
                    outer.x + (vb.x - origin.x),
                    outer.y + (vb.y - origin.y),
                )))
                .map_err(window_error)?;
        }
        #[cfg(windows)]
        platform::apply_capture_exclusion(window.hwnd().map_err(window_error)?.0 as isize)?;
        Ok(())
    };
    if let Err(e) = init() {
        let _ = window.destroy();
        restore_main_window_if_hidden(app);
        return Err(e);
    }
    HEARTBEAT.store(0, Ordering::SeqCst);
    ACTIVE.store(generation, Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        let mut previous = 0;
        let mut silent = 0;
        for tick in 1..=600 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if ACTIVE.load(Ordering::SeqCst) != generation {
                return;
            }
            #[cfg(windows)]
            // SAFETY: reads the Escape key state only while the picker is active.
            let escape =
                unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(27) < 0 };
            #[cfg(not(windows))]
            let escape = false;
            let current = HEARTBEAT.load(Ordering::SeqCst);
            silent = if current == previous { silent + 1 } else { 0 };
            previous = current;
            if escape || tick == 600 || silent >= 50 {
                if let Ok(_guard) = PICKER_LOCK.lock() {
                    if ACTIVE.load(Ordering::SeqCst) == generation {
                        dismiss(&app);
                    }
                }
                return;
            }
        }
    });
    Ok(())
}

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
static PICKER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static NEXT: AtomicU32 = AtomicU32::new(1);
static ACTIVE: AtomicU32 = AtomicU32::new(0);
static HEARTBEAT: AtomicU32 = AtomicU32::new(0);
static READY: AtomicU32 = AtomicU32::new(0);
static MAIN_HIDDEN_FOR_PICKER: AtomicBool = AtomicBool::new(false);
static MAIN_HIDE_STATE: MainWindowHideState = MainWindowHideState::new();

#[derive(Debug)]
struct HideCounters {
    count: usize,
    was_visible: bool,
}

/// Ref-counted state tracking whether Honey's `"main"` window was hidden for picker or action
/// execution so overlapping guards never restore early or leave the window hidden on errors.
#[derive(Debug)]
pub struct MainWindowHideState {
    inner: std::sync::Mutex<HideCounters>,
}

impl Default for MainWindowHideState {
    fn default() -> Self {
        Self::new()
    }
}

impl MainWindowHideState {
    pub const fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(HideCounters {
                count: 0,
                was_visible: false,
            }),
        }
    }

    /// Enters a hide scope. Returns `true` only when the caller should invoke `main_window.hide()`.
    pub fn begin_hide(&self, currently_visible: bool) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        let should_hide = guard.count == 0 && currently_visible;
        if guard.count == 0 {
            guard.was_visible = currently_visible;
        }
        guard.count = guard.count.saturating_add(1);
        should_hide
    }

    /// Leaves a hide scope. When the final holder exits, returns `true` if the window should be
    /// shown and focused (either because it was visible beforehand or `force_reveal` is set).
    pub fn end_hide(&self, force_reveal: bool) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        guard.count = guard.count.saturating_sub(1);
        if guard.count == 0 {
            let reveal = guard.was_visible || force_reveal;
            guard.was_visible = false;
            reveal
        } else {
            false
        }
    }

    pub fn is_hidden(&self) -> bool {
        self.inner.lock().map(|g| g.count > 0).unwrap_or(false)
    }
}

fn reveal_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(main_window) = app.get_webview_window("main") {
        let _ = main_window.unminimize();
        let _ = main_window.show();
        let _ = main_window.set_focus();
    }
}

/// RAII guard that auto-hides Honey's `"main"` window while executing a desktop action and
/// unconditionally restores it on drop (success, error, or panic) if it was visible beforehand.
pub struct MainWindowHideGuard<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    active: bool,
    did_hide: bool,
}

impl<R: tauri::Runtime> MainWindowHideGuard<R> {
    pub fn acquire(app: &tauri::AppHandle<R>) -> Self {
        if selecting() {
            return Self {
                app: app.clone(),
                active: false,
                did_hide: false,
            };
        }
        let Some(main_window) = app.get_webview_window("main") else {
            return Self {
                app: app.clone(),
                active: false,
                did_hide: false,
            };
        };
        let visible = main_window.is_visible().unwrap_or(false);
        let should_hide = MAIN_HIDE_STATE.begin_hide(visible);
        if should_hide && main_window.hide().is_err() {
            let _ = MAIN_HIDE_STATE.end_hide(false);
            return Self {
                app: app.clone(),
                active: false,
                did_hide: false,
            };
        }
        Self {
            app: app.clone(),
            active: true,
            did_hide: should_hide,
        }
    }

    pub fn did_hide(&self) -> bool {
        self.did_hide
    }
}

impl<R: tauri::Runtime> Drop for MainWindowHideGuard<R> {
    fn drop(&mut self) {
        if self.active && MAIN_HIDE_STATE.end_hide(false) {
            reveal_main_window(&self.app);
        }
    }
}

fn hide_main_window_for_picker<R: tauri::Runtime>(main_window: &tauri::WebviewWindow<R>) {
    let visible = main_window.is_visible().unwrap_or(true);
    let should_hide = MAIN_HIDE_STATE.begin_hide(visible);
    if should_hide && main_window.hide().is_err() {
        let _ = MAIN_HIDE_STATE.end_hide(false);
        return;
    }
    MAIN_HIDDEN_FOR_PICKER.store(true, Ordering::SeqCst);
}

/// Restores and focuses the main desktop window if it was auto-hidden when entering region selection.
pub fn restore_main_window_if_hidden<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if MAIN_HIDDEN_FOR_PICKER.swap(false, Ordering::SeqCst) && MAIN_HIDE_STATE.end_hide(false) {
        reveal_main_window(app);
    }
}

/// Restores and focuses the main desktop window after confirming a region selection, including
/// selections initiated via the global hotkey while Honey was hidden to the tray.
pub fn restore_main_window_after_confirm<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let was_picker = MAIN_HIDDEN_FOR_PICKER.swap(false, Ordering::SeqCst);
    let should_reveal = if was_picker {
        MAIN_HIDE_STATE.end_hide(true)
    } else {
        !MAIN_HIDE_STATE.is_hidden()
    };
    if should_reveal {
        reveal_main_window(app);
    }
}

pub fn selecting() -> bool {
    ACTIVE.load(Ordering::SeqCst) != 0
}

fn window_error(e: tauri::Error) -> HoneyError {
    HoneyError::Internal(e.to_string())
}

pub fn reveal<R: tauri::Runtime>(app: &tauri::AppHandle<R>, generation: u32) -> HoneyResult<()> {
    let _guard = PICKER_LOCK
        .lock()
        .map_err(|_| HoneyError::Internal("picker mutex".into()))?;
    if generation == 0 || generation != ACTIVE.load(Ordering::SeqCst) {
        return Err(HoneyError::WindowLost("stale picker".into()));
    }
    HEARTBEAT.fetch_add(1, Ordering::SeqCst);
    if READY.load(Ordering::SeqCst) == generation {
        return Ok(());
    }
    let w = app
        .get_webview_window(REGION_PICKER_WINDOW_LABEL)
        .ok_or_else(|| HoneyError::WindowLost("picker".into()))?;
    if let Err(e) = w
        .show()
        .and_then(|_| w.set_focus())
        .and_then(|_| w.set_ignore_cursor_events(false))
    {
        dismiss(app);
        return Err(window_error(e));
    }
    READY.store(generation, Ordering::SeqCst);
    Ok(())
}

fn dismiss_overlay_only<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(w) = app.get_webview_window(REGION_PICKER_WINDOW_LABEL) {
        for result in [w.set_ignore_cursor_events(true), w.hide(), w.destroy()] {
            if let Err(e) = result {
                if let Ok(dir) = app.path().app_log_dir() {
                    crate::logging::append_desktop_log(
                        &dir,
                        &format!("Honey picker teardown: {e}"),
                    );
                }
            }
        }
    }
    READY.store(0, Ordering::SeqCst);
    ACTIVE.store(0, Ordering::SeqCst);
}

fn dismiss<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    dismiss_overlay_only(app);
    restore_main_window_if_hidden(app);
}

/// Closes only the transparent overlay without restoring the main window yet,
/// allowing callers to hit-test and capture the underlying target window cleanly.
pub fn close_region_picker_overlay_only<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Ok(_guard) = PICKER_LOCK.lock() {
        dismiss_overlay_only(app);
    }
}

pub fn close_region_picker_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Ok(_guard) = PICKER_LOCK.lock() {
        dismiss(app);
    }
}

fn build_picker_url(base_url: &tauri::Url) -> HoneyResult<tauri::Url> {
    let mut url = base_url.clone();
    url.set_path(REGION_PICKER_ROUTE);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn resolve_effective_dpi_scale(monitor_dpi: Option<u32>, window_dpi: u32) -> f64 {
    if let Some(dpi) = monitor_dpi.filter(|&d| d > 0) {
        f64::from(dpi) / 96.0
    } else if window_dpi > 0 {
        f64::from(window_dpi) / 96.0
    } else {
        1.0
    }
}

#[cfg(windows)]
pub mod platform {
    use std::ffi::c_void;
    use std::sync::Arc;

    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    };
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, MonitorFromPoint, MonitorFromWindow, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetAncestor, GetGUIThreadInfo, GetSystemMetrics, GetWindowRect,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
        SetWindowDisplayAffinity, WindowFromPoint, GA_ROOT, GUITHREADINFO, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WDA_EXCLUDEFROMCAPTURE,
    };
    use windows_core::BOOL;
    use windows_core::PWSTR;

    use crate::honey::error::{HoneyError, HoneyResult};
    use crate::honey::region::{
        FocusedElementInfo, ScreenRect, WindowInspectorPort, WindowSnapshot,
    };

    /// Production Win32 window inspector verifying HWND liveness, PID ownership, DPI, and bounds.
    #[derive(Debug, Default)]
    pub struct Win32WindowInspector;

    impl Win32WindowInspector {
        pub fn arc() -> Arc<dyn WindowInspectorPort> {
            Arc::new(Self)
        }

        pub fn foreground_focus(require_caret: bool) -> HoneyResult<Option<FocusedElementInfo>> {
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: `GetGUIThreadInfo(0, &mut info)` queries the foreground GUI thread using a
            // properly sized `GUITHREADINFO` struct.
            let ok = unsafe { GetGUIThreadInfo(0, &mut info) }.is_ok();
            if !ok || info.hwndFocus.0.is_null() {
                return Ok(None);
            }

            // SAFETY: `info.hwndFocus` is non-null from `GetGUIThreadInfo`.
            let root = unsafe { GetAncestor(info.hwndFocus, GA_ROOT) };
            let root_hwnd = if root.0.is_null() {
                info.hwndFocus.0 as u64
            } else {
                root.0 as u64
            };

            let caret_w = info.rcCaret.right.saturating_sub(info.rcCaret.left);
            let caret_h = info.rcCaret.bottom.saturating_sub(info.rcCaret.top);
            if !info.hwndCaret.0.is_null()
                && caret_w > 0
                && caret_h > 0
                && (!require_caret || info.hwndCaret == info.hwndFocus)
            {
                let mut tl = POINT {
                    x: info.rcCaret.left,
                    y: info.rcCaret.top,
                };
                let mut br = POINT {
                    x: info.rcCaret.right,
                    y: info.rcCaret.bottom,
                };
                // SAFETY: `info.hwndCaret` is non-null and points to valid `POINT` structs.
                let converted = unsafe {
                    ClientToScreen(info.hwndCaret, &mut tl).as_bool()
                        && ClientToScreen(info.hwndCaret, &mut br).as_bool()
                };
                if converted {
                    if let (Ok(w), Ok(h)) = (
                        u32::try_from(br.x.saturating_sub(tl.x).max(1)),
                        u32::try_from(br.y.saturating_sub(tl.y).max(1)),
                    ) {
                        return Ok(Some(FocusedElementInfo {
                            hwnd: root_hwnd,
                            bounds: ScreenRect {
                                x: tl.x,
                                y: tl.y,
                                width: w,
                                height: h,
                            },
                        }));
                    }
                }
            }

            if require_caret {
                return Ok(None);
            }
            let mut rect = RECT::default();
            // SAFETY: `info.hwndFocus` is non-null and `rect` is stack-allocated.
            if unsafe { GetWindowRect(info.hwndFocus, &mut rect) }.is_err() {
                return Ok(None);
            }
            let Ok(width) = u32::try_from(rect.right.saturating_sub(rect.left)) else {
                return Ok(None);
            };
            let Ok(height) = u32::try_from(rect.bottom.saturating_sub(rect.top)) else {
                return Ok(None);
            };
            if width == 0 || height == 0 {
                return Ok(None);
            }
            Ok(Some(FocusedElementInfo {
                hwnd: root_hwnd,
                bounds: ScreenRect {
                    x: rect.left,
                    y: rect.top,
                    width,
                    height,
                },
            }))
        }
    }

    impl WindowInspectorPort for Win32WindowInspector {
        fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
            inspect_hwnd(hwnd)
        }

        fn focused_element(&self) -> HoneyResult<Option<FocusedElementInfo>> {
            Self::foreground_focus(false)
        }

        fn find_matching_windows(
            &self,
            process_name: &str,
            title_hint: &str,
        ) -> HoneyResult<Vec<WindowSnapshot>> {
            let target_proc = process_name.trim().to_ascii_lowercase();
            if target_proc.is_empty() {
                return Ok(Vec::new());
            }
            let self_pid = std::process::id();
            let mut hwnds: Vec<u64> = Vec::new();
            unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
                if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
                    // SAFETY: `EnumWindows` invokes `enum_cb` synchronously with `lparam` pointing to `hwnds`.
                    let list = &mut *(lparam.0 as *mut Vec<u64>);
                    list.push(hwnd.0 as u64);
                }
                BOOL(1)
            }
            // SAFETY: `hwnds` outlives the synchronous `EnumWindows` call.
            unsafe {
                let _ = EnumWindows(
                    Some(enum_cb),
                    LPARAM((&mut hwnds as *mut Vec<u64>) as isize),
                );
            }

            let hint_lower = title_hint.trim().to_ascii_lowercase();
            let mut exact = Vec::new();
            let mut partial = Vec::new();
            for hwnd in hwnds {
                if let Ok(Some(snap)) = inspect_hwnd(hwnd) {
                    if snap.pid == self_pid || snap.minimized || !snap.bounds.is_valid() {
                        continue;
                    }
                    if snap.process_name.to_ascii_lowercase() != target_proc {
                        continue;
                    }
                    let title_lower = snap.window_title.to_ascii_lowercase();
                    if !hint_lower.is_empty() && title_lower == hint_lower {
                        exact.push(snap);
                    } else if hint_lower.is_empty()
                        || title_lower.contains(&hint_lower)
                        || hint_lower.contains(&title_lower)
                        || title_lower
                            .split(" - ")
                            .next()
                            .is_some_and(|prefix| hint_lower.starts_with(prefix))
                    {
                        partial.push(snap);
                    }
                }
            }
            if !exact.is_empty() {
                return Ok(exact);
            }
            Ok(partial)
        }

        fn list_visible_windows(&self) -> HoneyResult<Vec<WindowSnapshot>> {
            let self_pid = std::process::id();
            let mut hwnds: Vec<u64> = Vec::new();
            unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
                if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
                    // SAFETY: `EnumWindows` invokes `enum_cb` synchronously with `lparam` pointing to `hwnds`.
                    let list = &mut *(lparam.0 as *mut Vec<u64>);
                    list.push(hwnd.0 as u64);
                }
                BOOL(1)
            }
            // SAFETY: `hwnds` lives on the stack across the synchronous `EnumWindows` invocation.
            unsafe {
                let _ = EnumWindows(
                    Some(enum_cb),
                    LPARAM((&mut hwnds as *mut Vec<u64>) as isize),
                );
            }

            let mut out = Vec::new();
            for hwnd_val in hwnds {
                let raw_hwnd = HWND(hwnd_val as usize as *mut c_void);
                let mut cloaked: u32 = 0;
                // SAFETY: `cloaked` is a stack `u32` matching `size_of::<u32>()` for `DWMWA_CLOAKED`.
                let is_cloaked = unsafe {
                    DwmGetWindowAttribute(
                        raw_hwnd,
                        DWMWA_CLOAKED,
                        (&mut cloaked as *mut u32).cast::<c_void>(),
                        u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4),
                    )
                    .is_ok()
                        && cloaked != 0
                };
                if is_cloaked {
                    continue;
                }
                if let Ok(Some(snap)) = inspect_hwnd(hwnd_val) {
                    if snap.pid != 0
                        && snap.pid != self_pid
                        && !snap.minimized
                        && snap.bounds.is_valid()
                    {
                        out.push(snap);
                    }
                }
            }
            Ok(out)
        }
    }

    /// Queries the effective DPI scale factor (`dpi / 96.0`) for an existing Win32 HWND.
    pub fn dpi_scale_for_window(hwnd_raw: isize) -> f64 {
        if hwnd_raw == 0 {
            return 1.0;
        }
        let hwnd = HWND(hwnd_raw as *mut c_void);
        // SAFETY: `IsWindow` verifies `hwnd` before `GetDpiForWindow` reads its per-monitor DPI.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return 1.0;
            }
            let dpi = GetDpiForWindow(hwnd);
            if dpi > 0 {
                f64::from(dpi) / 96.0
            } else {
                1.0
            }
        }
    }

    /// Queries the effective DPI scale factor (`dpi / 96.0`) for the monitor containing `(screen_x, screen_y)`.
    pub fn dpi_scale_for_point(screen_x: i32, screen_y: i32) -> f64 {
        let pt = POINT {
            x: screen_x,
            y: screen_y,
        };
        // SAFETY: `MonitorFromPoint` accepts a value `POINT`, and `GetDpiForMonitor` writes into
        // initialized stack `u32` pointers when the returned `HMONITOR` is non-null.
        unsafe {
            let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            if monitor.0.is_null() {
                return 1.0;
            }
            let mut dpi_x = 96_u32;
            let mut dpi_y = 96_u32;
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
                && dpi_x > 0
            {
                f64::from(dpi_x) / 96.0
            } else {
                1.0
            }
        }
    }

    /// Excludes Honey's transparent picker window from Desktop/WGC screenshots (`WDA_EXCLUDEFROMCAPTURE`).
    pub fn apply_capture_exclusion(hwnd_raw: isize) -> HoneyResult<()> {
        if hwnd_raw == 0 {
            return Err(HoneyError::InvalidInput(
                "cannot set capture exclusion on null HWND".to_owned(),
            ));
        }
        let hwnd = HWND(hwnd_raw as *mut c_void);
        // SAFETY: `hwnd` comes from an existing Tauri WebviewWindow owned by this process and
        // `WDA_EXCLUDEFROMCAPTURE` is a documented Win32 display affinity flag on Windows 10+.
        unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }.map_err(|err| {
            HoneyError::Internal(format!(
                "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {err}"
            ))
        })
    }

    /// Returns the combined Virtual Desktop physical pixel bounds across all connected monitors.
    pub fn virtual_desktop_bounds() -> ScreenRect {
        // SAFETY: `GetSystemMetrics` with virtual-screen metric constants reads system-wide display
        // geometry safely without preconditions.
        unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if w > 0 && h > 0 {
                ScreenRect {
                    x,
                    y,
                    width: w as u32,
                    height: h as u32,
                }
            } else {
                ScreenRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                }
            }
        }
    }

    /// Resolves the root external desktop window at physical `(screen_x, screen_y)`.
    pub fn hit_test_target_window(
        screen_x: i32,
        screen_y: i32,
        exclude_pid: u32,
    ) -> HoneyResult<WindowSnapshot> {
        let pt = POINT {
            x: screen_x,
            y: screen_y,
        };
        // SAFETY: `WindowFromPoint` and `GetAncestor(..., GA_ROOT)` accept a plain value `POINT`
        // and return a handle to the top-level window at that point (or null).
        let root_hwnd = unsafe {
            let hit = WindowFromPoint(pt);
            if hit.0.is_null() {
                return Err(HoneyError::WindowLost(format!(
                    "no desktop window found at ({screen_x}, {screen_y})"
                )));
            }
            let root = GetAncestor(hit, GA_ROOT);
            if root.0.is_null() {
                hit
            } else {
                root
            }
        };

        let snapshot = inspect_hwnd(root_hwnd.0 as usize as u64)?.ok_or_else(|| {
            HoneyError::WindowLost(format!(
                "window under point ({screen_x}, {screen_y}) disappeared before lock"
            ))
        })?;

        if exclude_pid != 0 && snapshot.pid == exclude_pid {
            return Err(HoneyError::OutOfRegion(
                "selected region still targeted Honey's own overlay instead of an external window"
                    .to_owned(),
            ));
        }

        Ok(snapshot)
    }

    /// Reads live Win32 liveness, extended frame bounds, DPI scale, PID, process name, and title.
    pub fn inspect_hwnd(hwnd_val: u64) -> HoneyResult<Option<WindowSnapshot>> {
        if hwnd_val == 0 {
            return Ok(None);
        }
        let hwnd = HWND(hwnd_val as usize as *mut c_void);

        // SAFETY: `IsWindow`, `IsIconic`, and `GetWindowThreadProcessId` validate HWND validity
        // prior to querying window metrics.
        let is_valid = unsafe { IsWindow(Some(hwnd)).as_bool() };
        if !is_valid {
            return Ok(None);
        }

        // SAFETY: `hwnd` was verified valid by `IsWindow`; output pointers point to stack variables.
        // Prefer the hosting monitor's effective DPI because `GetDpiForWindow` returns 96 for
        // DPI-unaware windows even when rendered on scaled monitors.
        let (minimized, pid, dpi) = unsafe {
            let iconic = IsIconic(hwnd).as_bool();
            let mut proc_id = 0_u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut proc_id));
            let dpi_raw = GetDpiForWindow(hwnd);
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let monitor_dpi = if !monitor.0.is_null() {
                let mut dpi_x = 0_u32;
                let mut dpi_y = 0_u32;
                if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
                    && dpi_x > 0
                {
                    Some(dpi_x)
                } else {
                    None
                }
            } else {
                None
            };
            let scale = super::resolve_effective_dpi_scale(monitor_dpi, dpi_raw);
            (iconic, proc_id, scale)
        };

        let bounds = read_window_bounds(hwnd)?;
        let window_title = read_window_title(hwnd);
        let process_name = read_process_name(pid).unwrap_or_else(|| format!("pid-{pid}"));

        Ok(Some(WindowSnapshot {
            hwnd: hwnd_val,
            pid,
            process_name,
            window_title,
            bounds,
            minimized,
            dpi_scale: dpi,
        }))
    }

    fn read_window_bounds(hwnd: HWND) -> HoneyResult<ScreenRect> {
        let mut rect = RECT::default();
        let rect_ptr: *mut c_void = (&mut rect as *mut RECT).cast::<c_void>();
        // SAFETY: `rect` is an initialized stack `RECT` and `cbSize` matches `size_of::<RECT>()`.
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                rect_ptr,
                u32::try_from(std::mem::size_of::<RECT>()).unwrap_or(16),
            )
            .is_ok()
        };

        if !dwm_ok {
            // SAFETY: `hwnd` is a verified window handle and `rect` is valid writable memory.
            unsafe { GetWindowRect(hwnd, &mut rect) }.map_err(|err| {
                HoneyError::WindowLost(format!("GetWindowRect failed for hwnd: {err}"))
            })?;
        }

        let width = u32::try_from((rect.right - rect.left).max(0)).unwrap_or(0);
        let height = u32::try_from((rect.bottom - rect.top).max(0)).unwrap_or(0);
        Ok(ScreenRect {
            x: rect.left,
            y: rect.top,
            width,
            height,
        })
    }

    fn read_window_title(hwnd: HWND) -> String {
        let mut buf = vec![0_u16; 512];
        // SAFETY: `buf` is a live mutable UTF-16 slice passed to `GetWindowTextW`.
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if len > 0 {
            let slice = &buf[..usize::try_from(len).unwrap_or(0).min(buf.len())];
            String::from_utf16_lossy(slice)
        } else {
            String::new()
        }
    }

    fn read_process_name(pid: u32) -> Option<String> {
        let full = process_path(pid)?;
        std::path::Path::new(&full)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .or(Some(full))
    }

    pub(crate) fn process_path(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        // SAFETY: Opens limited query-only handle to `pid` and closes it before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = vec![0_u16; 520];
            let mut size = u32::try_from(buf.len()).unwrap_or(520);
            let res = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR::from_raw(buf.as_mut_ptr()),
                &mut size,
            );
            let _ = CloseHandle(handle);
            if res.is_err() || size == 0 {
                return None;
            }
            Some(String::from_utf16_lossy(&buf[..size as usize]))
        }
    }
}

#[cfg(not(windows))]
pub mod platform {
    use std::sync::Arc;

    use crate::honey::error::{HoneyError, HoneyResult};
    use crate::honey::region::{ScreenRect, WindowInspectorPort, WindowSnapshot};

    #[derive(Debug, Default)]
    pub struct Win32WindowInspector;

    impl Win32WindowInspector {
        pub fn foreground_focus(
            _: bool,
        ) -> HoneyResult<Option<crate::honey::region::FocusedElementInfo>> {
            Ok(None)
        }

        pub fn arc() -> Arc<dyn WindowInspectorPort> {
            Arc::new(Self)
        }
    }

    impl WindowInspectorPort for Win32WindowInspector {
        fn inspect_window(&self, _hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
            Ok(None)
        }
    }

    pub fn virtual_desktop_bounds() -> ScreenRect {
        ScreenRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }
    }

    pub fn dpi_scale_for_window(_hwnd_raw: isize) -> f64 {
        1.0
    }

    pub fn dpi_scale_for_point(_screen_x: i32, _screen_y: i32) -> f64 {
        1.0
    }

    pub fn hit_test_target_window(
        _screen_x: i32,
        _screen_y: i32,
        _exclude_pid: u32,
    ) -> HoneyResult<WindowSnapshot> {
        Err(HoneyError::WindowLost(
            "Win32 hit_test_target_window is only supported on Windows".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::error::FixedClock;

    #[test]
    fn computes_clipped_region_lock_relative_rect_and_dpi_alignment() {
        let clock = FixedClock::new(1_700_000_000_000);
        let window = WindowSnapshot {
            hwnd: 0x2001,
            pid: 5500,
            process_name: "calc.exe".to_owned(),
            window_title: "Calculator".to_owned(),
            bounds: ScreenRect {
                x: 100,
                y: 50,
                width: 500,
                height: 400,
            },
            minimized: false,
            dpi_scale: 1.5,
        };

        // Simulates a 150% DPI logical drag rect partially overhanging window bounds on left.
        let phys_drag =
            ScreenRect::logical_to_physical(40.0, 60.0, 200.0, 120.0, 0, 0, window.dpi_scale)
                .expect("logical to physical");
        assert_eq!(phys_drag.x, 60);
        assert_eq!(phys_drag.y, 90);
        assert_eq!(phys_drag.width, 300);
        assert_eq!(phys_drag.height, 180);

        let lock = compute_region_lock(phys_drag, &window, &clock).expect("region lock");
        assert_eq!(
            lock.allowed_rect,
            ScreenRect {
                x: 100,
                y: 90,
                width: 260,
                height: 180,
            }
        );
        assert_eq!(
            lock.relative_rect,
            ScreenRect {
                x: 0,
                y: 40,
                width: 260,
                height: 180,
            }
        );

        // Selection completely outside window bounds fails with OutOfRegion.
        let outside = ScreenRect {
            x: 900,
            y: 900,
            width: 100,
            height: 100,
        };
        let err = compute_region_lock(outside, &window, &clock).expect_err("must reject disjoint");
        assert!(matches!(err, HoneyError::OutOfRegion(_)));
    }

    #[test]
    fn filters_uia_elements_strictly_to_allowed_rect_and_clickable_controls() {
        let state_json = serde_json::json!({
            "elements": [
                {
                    "element_token": "tok-inside",
                    "name": "Seven",
                    "role": "Button",
                    "automation_id": "num7Button",
                    "bounds": { "x": 140.0, "y": 130.0, "width": 50.0, "height": 40.0 },
                    "enabled": true
                },
                {
                    "element_token": "tok-disabled",
                    "name": "Locked",
                    "role": "Button",
                    "bounds": { "x": 150.0, "y": 140.0, "width": 30.0, "height": 20.0 },
                    "enabled": false
                },
                {
                    "element_token": "tok-outside",
                    "name": "Close",
                    "role": "Button",
                    "bounds": { "x": 550.0, "y": 60.0, "width": 40.0, "height": 30.0 },
                    "enabled": true
                }
            ]
        });

        let allowed = ScreenRect {
            x: 100,
            y: 100,
            width: 200,
            height: 200,
        };
        let parsed = parse_uia_elements_from_window_state(&state_json);
        let filtered = filter_uia_elements_in_region(parsed, &allowed);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].element_token, "tok-inside");
        assert_eq!(filtered[0].automation_id.as_deref(), Some("num7Button"));
    }

    #[cfg(windows)]
    #[test]
    fn win32_virtual_desktop_bounds_reports_positive_dimensions() {
        let vb = platform::virtual_desktop_bounds();
        assert!(vb.width > 0 && vb.height > 0);
    }

    #[test]
    fn parse_element_bounds_accepts_cua_frame_w_h_and_label() {
        let state_json = serde_json::json!({
            "elements": [
                {
                    "element_index": 7,
                    "element_token": "snap42:7",
                    "label": "Save Drawing",
                    "role": "Button",
                    "frame": { "x": 120.0, "y": 140.0, "w": 64.0, "h": 32.0 },
                    "enabled": true
                }
            ]
        });
        let parsed = parse_uia_elements_from_window_state(&state_json);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "Save Drawing");
        assert_eq!(
            parsed[0].bounds,
            ScreenRect {
                x: 120,
                y: 140,
                width: 64,
                height: 32
            }
        );
    }

    #[test]
    fn inspect_region_uia_escalates_250_750_2000_and_errors_when_degraded_empty_at_2000() {
        use std::sync::{Arc, Mutex};

        use crate::honey::cua_gateway::CuaRpcTransport;

        struct EscalatingTransport {
            budgets: Mutex<Vec<u32>>,
            always_degraded_empty: bool,
        }
        impl CuaRpcTransport for EscalatingTransport {
            fn send_request(
                &self,
                _method: &str,
                params: serde_json::Value,
            ) -> HoneyResult<serde_json::Value> {
                let max_el = params["arguments"]["max_elements"]
                    .as_u64()
                    .expect("max_elements") as u32;
                self.budgets.lock().expect("lock budgets").push(max_el);
                if !self.always_degraded_empty && max_el >= 2000 {
                    Ok(serde_json::json!({
                        "structuredContent": {
                            "elements_complete": true,
                            "degraded": false,
                            "truncated": false,
                            "elements": [{
                                "element_token": "snap99:1",
                                "label": "Line",
                                "role": "Button",
                                "frame": { "x": 120.0, "y": 120.0, "w": 40.0, "h": 24.0 },
                                "enabled": true
                            }]
                        }
                    }))
                } else {
                    Ok(serde_json::json!({
                        "structuredContent": {
                            "elements_complete": false,
                            "degraded": true,
                            "degraded_reason": "ax_tree_empty",
                            "truncated": false,
                            "elements": []
                        }
                    }))
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let lock = ActiveRegionLock {
            lock_id: "lock-esc".to_owned(),
            target_hwnd: 0x1010,
            target_pid: 4242,
            process_name: "acad.exe".to_owned(),
            window_title: "Drawing1".to_owned(),
            allowed_rect: ScreenRect {
                x: 100,
                y: 100,
                width: 300,
                height: 200,
            },
            relative_rect: ScreenRect {
                x: 10,
                y: 10,
                width: 300,
                height: 200,
            },
            dpi_scale: 1.0,
            locked_at: "100".to_owned(),
            snapshot_file_path: None,
        };

        let ok_transport = Arc::new(EscalatingTransport {
            budgets: Mutex::new(Vec::new()),
            always_degraded_empty: false,
        });
        let ok_gw = CuaGateway::new(
            ok_transport.clone(),
            dir.path().to_path_buf(),
            Arc::new(FixedClock::new(100)),
        );
        let found =
            inspect_region_uia_via_gateway(&ok_gw, "sess-1", &lock).expect("recovered at 2000");
        assert_eq!(
            *ok_transport.budgets.lock().expect("lock"),
            vec![250, 750, 2000]
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Line");

        let fail_transport = Arc::new(EscalatingTransport {
            budgets: Mutex::new(Vec::new()),
            always_degraded_empty: true,
        });
        let fail_gw = CuaGateway::new(
            fail_transport.clone(),
            dir.path().to_path_buf(),
            Arc::new(FixedClock::new(100)),
        );
        let err = inspect_region_uia_via_gateway(&fail_gw, "sess-1", &lock)
            .expect_err("degraded empty at 2000 must fail");
        assert_eq!(
            *fail_transport.budgets.lock().expect("lock"),
            vec![250, 750, 2000]
        );
        assert!(matches!(err, HoneyError::ToolFailed(_)));
    }

    #[test]
    fn logical_selection_conversion_and_external_target_resolution_never_pick_self() {
        let sel = LogicalSelectionRect {
            x: 100.0,
            y: 50.0,
            width: 200.0,
            height: 100.0,
            origin_physical_x: None,
            origin_physical_y: None,
            dpi_scale: None,
        };
        let phys = convert_logical_selection_to_physical(&sel, -1920, 0, 1.5).expect("convert");
        assert_eq!(
            phys,
            ScreenRect {
                x: -1770,
                y: 75,
                width: 300,
                height: 150
            }
        );

        struct SelfAndExtInspector {
            self_win: WindowSnapshot,
            ext_win: WindowSnapshot,
        }
        impl WindowInspectorPort for SelfAndExtInspector {
            fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
                if hwnd == self.self_win.hwnd {
                    Ok(Some(self.self_win.clone()))
                } else if hwnd == self.ext_win.hwnd {
                    Ok(Some(self.ext_win.clone()))
                } else {
                    Ok(None)
                }
            }
            fn list_visible_windows(&self) -> HoneyResult<Vec<WindowSnapshot>> {
                Ok(vec![self.self_win.clone(), self.ext_win.clone()])
            }
        }

        let inspector = SelfAndExtInspector {
            self_win: WindowSnapshot {
                hwnd: 0x1111,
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
            },
            ext_win: WindowSnapshot {
                hwnd: 0x2222,
                pid: std::process::id().wrapping_add(100),
                process_name: "acad.exe".to_owned(),
                window_title: "Drawing1.dwg".to_owned(),
                bounds: ScreenRect {
                    x: 100,
                    y: 100,
                    width: 1000,
                    height: 700,
                },
                minimized: false,
                dpi_scale: 1.0,
            },
        };

        let self_rejected = resolve_external_target_window(&inspector, None, Some(0x1111), None)
            .expect_err("self HWND must be rejected");
        assert!(matches!(self_rejected, HoneyError::ConsentRequired(_)));

        let resolved = resolve_external_target_window(&inspector, None, None, None)
            .expect("must pick non-self window");
        assert_eq!(resolved.hwnd, 0x2222);
    }

    #[test]
    fn main_window_hide_state_handles_visible_hidden_and_overlapping_scopes() {
        let state = MainWindowHideState::new();
        assert!(!state.is_hidden());

        // 1. Visible window hides once on acquire and restores once on release.
        assert!(state.begin_hide(true));
        assert!(state.is_hidden());
        assert!(state.end_hide(false));
        assert!(!state.is_hidden());

        // 2. Tray-hidden window does not hide or restore on cancel, but reveals on confirm.
        assert!(!state.begin_hide(false));
        assert!(state.is_hidden());
        assert!(!state.end_hide(false));
        assert!(!state.is_hidden());

        assert!(!state.begin_hide(false));
        assert!(state.end_hide(true));
        assert!(!state.is_hidden());

        // 3. Overlapping hide scopes only restore when the final holder releases.
        assert!(state.begin_hide(true));
        assert!(!state.begin_hide(false));
        assert!(state.is_hidden());
        assert!(!state.end_hide(false));
        assert!(state.is_hidden());
        assert!(state.end_hide(false));
        assert!(!state.is_hidden());
    }

    #[test]
    fn effective_dpi_prefers_monitor_dpi_for_unaware_windows() {
        assert_eq!(resolve_effective_dpi_scale(Some(120), 96), 1.25);
        assert_eq!(resolve_effective_dpi_scale(None, 144), 1.5);
        assert_eq!(resolve_effective_dpi_scale(Some(0), 0), 1.0);
    }
}
