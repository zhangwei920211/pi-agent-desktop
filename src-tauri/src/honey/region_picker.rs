use tauri::{Manager, PhysicalPosition, PhysicalSize, Position, Size, WebviewUrl, WebviewWindowBuilder};

use crate::honey::cua_gateway::CuaGateway;
use crate::honey::error::{Clock, HoneyError, HoneyResult};
use crate::honey::region::{ActiveRegionLock, ScreenRect, UiaElementSummary, WindowSnapshot};

/// Window label for Honey's transparent multi-screen region selector overlay.
pub const REGION_PICKER_WINDOW_LABEL: &str = "honey-region-picker";
/// Next.js App Router path rendered inside the region picker overlay window.
pub const REGION_PICKER_ROUTE: &str = "/region-picker";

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
pub fn parse_uia_elements_from_window_state(state_json: &serde_json::Value) -> Vec<UiaElementSummary> {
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
        let enabled = item.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);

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
    let width = rect_obj.get("width")?.as_f64()?.round().max(0.0) as u32;
    let height = rect_obj.get("height")?.as_f64()?.round().max(0.0) as u32;
    let rect = ScreenRect {
        x,
        y,
        width,
        height,
    };
    rect.is_valid().then_some(rect)
}

/// Fetches live window UIA tree via `CuaGateway` and returns only in-region clickable controls.
pub fn inspect_region_uia_via_gateway(
    gateway: &CuaGateway,
    session_id: &str,
    lock: &ActiveRegionLock,
) -> HoneyResult<Vec<UiaElementSummary>> {
    let state_json =
        gateway.get_window_state(session_id, lock.target_pid, lock.target_hwnd, 750, None)?;
    let parsed = parse_uia_elements_from_window_state(&state_json);
    Ok(filter_uia_elements_in_region(parsed, &lock.allowed_rect))
}

/// Opens or re-focuses Honey's transparent multi-screen Region Picker overlay window.
pub fn open_region_picker_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> HoneyResult<()> {
    let vb = platform::virtual_desktop_bounds();

    if let Some(existing) = app.get_webview_window(REGION_PICKER_WINDOW_LABEL) {
        let _ = existing.set_position(Position::Physical(PhysicalPosition::new(vb.x, vb.y)));
        let _ = existing.set_size(Size::Physical(PhysicalSize::new(vb.width, vb.height)));
        let _ = existing.set_ignore_cursor_events(false);
        let _ = existing.show();
        let _ = existing.set_focus();
        #[cfg(windows)]
        if let Ok(hwnd) = existing.hwnd() {
            let _ = platform::apply_capture_exclusion(hwnd.0 as isize);
        }
        return Ok(());
    }

    let main_window = app.get_webview_window("main").ok_or_else(|| {
        HoneyError::Internal("main desktop window missing; cannot derive overlay URL".to_owned())
    })?;
    let base_url = main_window.url().map_err(|err| {
        HoneyError::Internal(format!("failed to read main window URL: {err}"))
    })?;
    let picker_url = build_picker_url(&base_url)?;

    let window = WebviewWindowBuilder::new(
        app,
        REGION_PICKER_WINDOW_LABEL,
        WebviewUrl::External(picker_url),
    )
    .title("Honey Region Picker")
    .transparent(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .resizable(false)
    .position(f64::from(vb.x), f64::from(vb.y))
    .inner_size(f64::from(vb.width), f64::from(vb.height))
    .build()
    .map_err(|err| {
        HoneyError::Internal(format!("failed to create region picker overlay window: {err}"))
    })?;

    let _ = window.set_position(Position::Physical(PhysicalPosition::new(vb.x, vb.y)));
    let _ = window.set_size(Size::Physical(PhysicalSize::new(vb.width, vb.height)));
    let _ = window.set_ignore_cursor_events(false);

    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        platform::apply_capture_exclusion(hwnd.0 as isize)?;
    }

    let _ = window.show();
    let _ = window.set_focus();
    Ok(())
}

/// Closes Honey's transparent Region Picker overlay window if open.
pub fn close_region_picker_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window(REGION_PICKER_WINDOW_LABEL) {
        let _ = window.close();
    }
}

fn build_picker_url(base_url: &tauri::Url) -> HoneyResult<tauri::Url> {
    let mut url = base_url.clone();
    url.set_path(REGION_PICKER_ROUTE);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

#[cfg(windows)]
pub mod platform {
    use std::ffi::c_void;
    use std::sync::Arc;

    use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetSystemMetrics, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
        IsIconic, IsWindow, SetWindowDisplayAffinity, WindowFromPoint, GA_ROOT,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        WDA_EXCLUDEFROMCAPTURE,
    };
    use windows_core::PWSTR;

    use crate::honey::error::{HoneyError, HoneyResult};
    use crate::honey::region::{ScreenRect, WindowInspectorPort, WindowSnapshot};

    /// Production Win32 window inspector verifying HWND liveness, PID ownership, DPI, and bounds.
    #[derive(Debug, Default)]
    pub struct Win32WindowInspector;

    impl Win32WindowInspector {
        pub fn arc() -> Arc<dyn WindowInspectorPort> {
            Arc::new(Self)
        }
    }

    impl WindowInspectorPort for Win32WindowInspector {
        fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>> {
            inspect_hwnd(hwnd)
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
        let (minimized, pid, dpi) = unsafe {
            let iconic = IsIconic(hwnd).as_bool();
            let mut proc_id = 0_u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut proc_id));
            let dpi_raw = GetDpiForWindow(hwnd);
            let scale = if dpi_raw > 0 {
                f64::from(dpi_raw) / 96.0
            } else {
                1.0
            };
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
            let full = String::from_utf16_lossy(&buf[..size as usize]);
            std::path::Path::new(&full)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .or(Some(full))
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
}
