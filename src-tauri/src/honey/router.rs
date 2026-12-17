//! Translate the guarded Honey operation vocabulary into private engine contracts.
use super::{
    cua_gateway::{CropRegion, CuaActionTarget, CuaRpcTransport},
    engines::{Engines, AD, CUA, WIN},
    error::{HoneyError, HoneyResult},
    input_arbiter,
    region::WindowSnapshot,
    region_picker::platform,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn invalid(s: &str) -> HoneyError {
    HoneyError::AdapterUnavailable(s.into())
}
fn candidates(op: &str) -> Vec<&'static str> {
    match op {
        "list_apps" | "list_windows" | "get_window_state" => vec![AD, CUA],
        "screenshot" => vec![WIN, AD, CUA],
        "click" | "drag" | "scroll" => vec![CUA, WIN],
        "hotkey" => vec![AD, CUA, WIN],
        "type_text" => vec![CUA, WIN],
        "invoke_element" => vec![AD, CUA],
        "verify_state" => vec![CUA],
        _ => vec![],
    }
}
pub fn routes(pool: &Engines, op: &str) -> Vec<String> {
    let mut ids = candidates(op);
    if op != "screenshot" {
        pool.rank(op, &mut ids);
    }
    let info = pool.info();
    ids.into_iter()
        .filter(|id| info.iter().any(|e| e.id == *id && e.enabled && e.installed))
        .map(String::from)
        .collect()
}
pub struct Router {
    pool: Arc<Engines>,
    captures_dir: PathBuf,
    generation: u64,
    capture: Mutex<Option<(CropRegion, CropRegion)>>,
    approved: Mutex<Option<(u64, u32)>>,
    input_tick: Mutex<Option<u32>>,
    pinned: Mutex<Option<String>>,
}
impl Router {
    pub fn new(pool: Arc<Engines>, captures_dir: PathBuf) -> Self {
        Self {
            pool,
            captures_dir,
            generation: input_arbiter::epoch(),
            capture: Mutex::default(),
            approved: Mutex::default(),
            input_tick: Mutex::default(),
            pinned: Mutex::default(),
        }
    }
    fn call(&self, id: &str, tool: &str, args: Value, write: bool) -> HoneyResult<Value> {
        let result = self.pool.request(id, tool, args, self.generation, write)?;
        if id == AD {
            if result["ok"] != true {
                return Err(HoneyError::ToolFailed(format!(
                    "agent-desktop {tool}: {}",
                    result["error"]["code"]
                )));
            }
            Ok(result["data"].clone())
        } else {
            Ok(result)
        }
    }
    fn window(&self, a: &Value) -> HoneyResult<WindowSnapshot> {
        let hwnd = a["window_id"]
            .as_u64()
            .ok_or_else(|| invalid("missing window"))?;
        platform::Win32WindowInspector::arc()
            .inspect_window(hwnd)?
            .filter(|w| a["pid"] == w.pid && w.pid != std::process::id() && !w.minimized)
            .ok_or_else(|| HoneyError::WindowLost("target changed".into()))
    }
    fn checked_region(&self, win: &WindowSnapshot) -> HoneyResult<CropRegion> {
        let (window, region) = self
            .capture
            .lock()
            .map_err(|_| invalid("capture lock"))?
            .ok_or_else(|| invalid("missing observation"))?;
        if win.bounds.to_crop_region() != window {
            return Err(HoneyError::WindowMoved("capture geometry changed".into()));
        }
        Ok(region)
    }
    fn scope(&self, win: &WindowSnapshot) -> HoneyResult<Value> {
        let windows = self.call(AD, "desktop_list_windows", json!({}), false)?;
        let id = format!("w-{}", win.hwnd);
        let item = windows
            .as_array()
            .and_then(|list| list.iter().find(|v| v["id"] == id && v["pid"] == win.pid))
            .ok_or_else(|| invalid("window not found"))?;
        Ok(json!({"app":item["app_name"],"window_id":id}))
    }
    fn observe(&self, id: &str, op: &str, a: &Value) -> HoneyResult<Value> {
        if op == "verify_state" && a["expect"] == json!([{"window":{"exists":true}}]) {
            self.window(a)?;
            return Ok(
                json!({"status":"satisfied","stable":false,"elapsed_ms":0,"samples":1,"predicates":[]}),
            );
        }
        if id == CUA {
            return self.call(
                id,
                if op == "screenshot" {
                    "get_window_state"
                } else {
                    op
                },
                a.clone(),
                false,
            );
        }
        if op == "list_apps" {
            return self.call(AD, "desktop_list_apps", json!({}), false);
        }
        if op == "list_windows" {
            let list = self.call(AD, "desktop_list_windows", json!({}), false)?;
            let rows: Vec<_> = list
                .as_array()
                .ok_or_else(|| invalid("window list"))?
                .iter()
                .filter(|v| a["pid"].is_null() || a["pid"] == v["pid"])
                .map(|v| {
                    let mut row = v.clone();
                    row["window_id"] = json!(v["id"]
                        .as_str()
                        .and_then(|s| s.strip_prefix("w-"))
                        .and_then(|s| s.parse::<u64>().ok()));
                    row
                })
                .collect();
            return Ok(json!({"windows":rows}));
        }
        let win = self.window(a)?;
        if op == "screenshot" {
            let path = a["screenshot_out_file"]
                .as_str()
                .ok_or_else(|| invalid("missing capture path"))?;
            if id == AD {
                let mut scope = self.scope(&win)?;
                scope["output_path"] = json!(path);
                self.call(id, "desktop_screenshot", scope, false)?;
            } else {
                let b = self.checked_region(&win)?;
                foreground(&win)?;
                self.call(id,"Screenshot",json!({"region":[b.x,b.y,i64::from(b.x)+i64::from(b.width),i64::from(b.y)+i64::from(b.height)],"save_path":path,"use_annotation":false}),false)?;
                foreground(&win)?;
            }
            image::image_dimensions(path).map_err(|_| invalid("no screenshot"))?;
            return Ok(json!({"screenshot_file_path":path,"honey_region_only":id==WIN}));
        }
        let mut scope = self.scope(&win)?;
        scope["include_bounds"] = json!(true);
        let result = self.call(AD, "desktop_snapshot", scope.clone(), false)?;
        if result["window"]["id"] != scope["window_id"] {
            return Err(invalid("snapshot identity"));
        }
        let mut elements = Vec::new();
        flatten(
            &result["tree"],
            &mut elements,
            a["max_elements"].as_u64().unwrap_or(250).min(2000) as usize,
        );
        if elements.is_empty() {
            return Err(invalid("no accessible elements"));
        }
        Ok(json!({"elements":elements,"truncated":result["complete"]!=true,"engine":AD}))
    }
    // Only a newly dismissed consent dialog can explain a NULL foreground.
    fn authorize(&self, w: &WindowSnapshot) -> HoneyResult<bool> {
        let mut granted = self
            .approved
            .lock()
            .map_err(|_| invalid("authorization lock"))?;
        if *granted == Some((w.hwnd, w.pid)) {
            return Ok(false);
        }
        #[cfg(windows)]
        {
            use windows::{
                core::{w, HSTRING},
                Win32::UI::WindowsAndMessaging::*,
            };
            let prompt=HSTRING::from(format!("Allow desktop input for this task?\n{} · PID {} · HWND {}\nCtrl+Alt+Shift+F12 to stop.",w.process_name,w.pid,w.hwnd));
            // SAFETY: modal native question on the blocking worker, no shared GUI handles.
            let answer = unsafe {
                MessageBoxW(
                    None,
                    &prompt,
                    w!("Honey"),
                    MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION | MB_TOPMOST,
                )
            };
            if answer != IDYES {
                return Err(HoneyError::ConsentRequired("desktop input declined".into()));
            }
        }
        input_arbiter::check(self.generation)?;
        *granted = Some((w.hwnd, w.pid));
        Ok(cfg!(windows))
    }
    // Regional evidence may come from Windows-MCP or Agent Desktop. CUA still
    // needs its own window bitmap in the action's session before a pixel write.
    fn cua_frame(&self, win: &WindowSnapshot, session: &Value) -> HoneyResult<CropRegion> {
        let path = self
            .captures_dir
            .join(format!("frame-{}.png", uuid::Uuid::new_v4()));
        let result = self.call(
            CUA,
            "get_window_state",
            json!({
                "pid": win.pid, "window_id": win.hwnd, "session": session,
                "include_accessibility_tree": false, "include_screenshot": false,
                "max_image_dimension": 0, "screenshot_out_file": path
            }),
            false,
        );
        let cleanup = std::fs::remove_file(&path);
        let state = result?;
        cleanup?;
        if state["pid"] != win.pid || state["window_id"] != win.hwnd {
            return Err(HoneyError::WindowLost("CUA capture target changed".into()));
        }
        cua_bitmap_bounds(win.bounds.to_crop_region(), &state)
    }

    fn checked_input_tick(&self) -> HoneyResult<std::sync::MutexGuard<'_, Option<u32>>> {
        let last = self
            .input_tick
            .lock()
            .map_err(|_| invalid("activity lock"))?;
        if last.is_some_and(|tick| Some(tick) != input_arbiter::input_tick().ok()) {
            return Err(HoneyError::WindowMoved(
                "input changed between steps; confirm before resuming".into(),
            ));
        }
        Ok(last)
    }

    fn execute(&self, op: &str, a: &Value) -> HoneyResult<Value> {
        let _lease = input_arbiter::acquire(self.generation)?;
        let win = self.window(&a["target"])?;
        let token = a["element_token"].as_str();
        let mut ids = if let Some(t) = token {
            vec![if t.starts_with("ad:") { AD } else { CUA }]
        } else {
            candidates(op)
        };
        let key = format!("{}/{op}", win.process_name);
        let pinned = self
            .pinned
            .lock()
            .map_err(|_| invalid("route lock"))?
            .clone();
        if let Some(id) = pinned.as_ref() {
            ids.retain(|candidate| *candidate == id);
        } else {
            self.pool.rank(&key, &mut ids);
        }
        if ids.is_empty() {
            return Err(invalid("recorded engine cannot perform this action"));
        }
        let mut last = self.checked_input_tick()?;
        let keyboard = matches!(op, "type_text" | "hotkey");
        let restore_focus =
            (op == "click" && a["x"].is_number()) || (keyboard && foreground(&win).is_ok());
        let consent = self.authorize(&win)?;
        // Replay already checked focus (and handed it off at most once).
        // A later foreground change must pause, never trigger another raise.
        if pinned.is_some() {
            foreground(&win)?;
        } else if !restore_focus {
            activate_target_window(&win, self.generation)?;
        }
        input_arbiter::check(self.generation)?;
        let mut tick = input_arbiter::input_tick()?;
        if restore_focus && pinned.is_none() {
            // CUA restores the previously active window after a foreground
            // click. Make that the approved target so a following text action
            // can verify its focused child instead of seeing Honey's editor.
            let live = self.window(&a["target"])?;
            self.checked_region(&live)?;
            if live.bounds != win.bounds {
                return Err(HoneyError::WindowMoved(
                    "target moved during approval".into(),
                ));
            }
            tick = self.hand_off_honey_focus(&live, tick, consent)?;
        }
        for id in ids {
            let Ok(tools) = self
                .pool
                .request(id, "", Value::Null, self.generation, false)
            else {
                continue;
            };
            let (tool, mut args) = match id {
                AD if token.is_some() => {
                    let mut spec = a["target"].clone();
                    spec["max_elements"] = json!(2000);
                    let snapshot = self.observe(AD, "get_window_state", &spec)?;
                    let mut items = snapshot["elements"]
                        .as_array()
                        .ok_or_else(|| invalid("no elements"))?
                        .iter()
                        .filter(|v| v["element_token"].as_str() == token && v["enabled"] == true);
                    let item = items.next().ok_or_else(|| invalid("stale element"))?;
                    if items.next().is_some() {
                        return Err(invalid("ambiguous element"));
                    }
                    ("desktop_click", json!({"ref_id":item["ref_id"]}))
                }
                AD => {
                    let Ok(mut scope) = self.scope(&win) else {
                        continue;
                    };
                    scope["combo"] = json!(combo(a)?);
                    ("desktop_press", scope)
                }
                WIN => windows_action(op, a)?,
                _ => (op, a.clone()),
            };
            if !tools
                .as_array()
                .is_some_and(|v| v.iter().any(|t| t == tool))
            {
                continue;
            }
            let frame = if id == CUA && (a["x"].is_number() || a["from_x"].is_number()) {
                Some(self.cua_frame(&win, &a["session"])?)
            } else {
                None
            };
            let live = self.window(&a["target"])?;
            let region = self.checked_region(&live)?;
            if keyboard {
                // Windows-MCP Type clicks before typing. Never substitute a window center.
                let needs_caret = id == WIN && op == "type_text";
                let focus = platform::Win32WindowInspector::foreground_focus(needs_caret)?
                    .ok_or_else(|| HoneyError::OutOfRegion("focus unavailable".into()))?;
                let bounds = super::region::ScreenRect {
                    x: region.x,
                    y: region.y,
                    width: region.width,
                    height: region.height,
                };
                if focus.hwnd != win.hwnd || !bounds.contains_rect_center(&focus.bounds) {
                    return Err(HoneyError::OutOfRegion("keyboard focus changed".into()));
                }
                if needs_caret {
                    let (x, y) = focus.bounds.center();
                    if platform::hit_test_target_window(x, y, std::process::id())?.hwnd != win.hwnd
                    {
                        return Err(HoneyError::OutOfRegion("caret is occluded".into()));
                    }
                    args["loc"] = json!([x, y]);
                }
            }
            if live.bounds != win.bounds {
                return Err(HoneyError::WindowMoved(
                    "target moved before dispatch".into(),
                ));
            }
            if id == WIN || keyboard || restore_focus || pinned.is_some() {
                foreground(&win)?;
            }
            for (kx, ky) in [("x", "y"), ("from_x", "from_y"), ("to_x", "to_y")] {
                if let (Some(x), Some(y)) = (a[kx].as_i64(), a[ky].as_i64()) {
                    if platform::hit_test_target_window(x as i32, y as i32, std::process::id())?
                        .hwnd
                        != win.hwnd
                    {
                        return Err(HoneyError::OutOfRegion("point is occluded".into()));
                    }
                    if let Some(frame) = frame {
                        let px = x - i64::from(frame.x);
                        let py = y - i64::from(frame.y);
                        if !(0..i64::from(frame.width)).contains(&px)
                            || !(0..i64::from(frame.height)).contains(&py)
                        {
                            return Err(HoneyError::OutOfRegion("point outside CUA bitmap".into()));
                        }
                        args[kx] = json!(px);
                        args[ky] = json!(py);
                    }
                }
            }
            if tick != input_arbiter::input_tick()? {
                return Err(HoneyError::WindowMoved(
                    "user input during preparation; paused".into(),
                ));
            }
            let start = Instant::now();
            let res = self.call(id, tool, args, true);
            *last = Some(input_arbiter::input_tick()?);
            self.pool.note(&key, id, res.is_ok(), start.elapsed());
            // No further candidate after dispatch, even on timeouts.
            return res.map(|v| json!({"engine":id,"tool":tool,"result":v}));
        }
        Err(invalid("no safe input engine available"))
    }
}
fn cua_bitmap_bounds(mut bounds: CropRegion, state: &Value) -> HoneyResult<CropRegion> {
    if state["window_bounds"] != json!(bounds) {
        return Err(HoneyError::WindowMoved(
            "CUA window geometry changed".into(),
        ));
    }
    // CUA Driver 0.73.3 crops one pixel from each DWM frame edge, or
    // returns the entire native window when DWM bounds are unavailable.
    if bounds.width > 2
        && bounds.height > 2
        && state["screenshot_width"] == bounds.width - 2
        && state["screenshot_height"] == bounds.height - 2
    {
        bounds.x += 1;
        bounds.y += 1;
        bounds.width -= 2;
        bounds.height -= 2;
    } else if state["screenshot_width"] != bounds.width
        || state["screenshot_height"] != bounds.height
    {
        return Err(HoneyError::WindowMoved(
            "unexpected CUA bitmap dimensions".into(),
        ));
    }
    Ok(bounds)
}

#[cfg(windows)]
#[derive(Clone, Copy)]
struct Foreground {
    hwnd: u64,
    pid: u32,
    tid: u32,
}

#[cfg(windows)]
impl Foreground {
    fn read() -> Self {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        let mut pid = 0;
        // SAFETY: query only, with a valid local PID buffer. An unknown owner fails closed.
        unsafe {
            let hwnd = GetForegroundWindow();
            let tid = if hwnd.0.is_null() {
                0
            } else {
                GetWindowThreadProcessId(hwnd, Some(&mut pid))
            };
            Self {
                hwnd: hwnd.0 as usize as u64,
                pid,
                tid,
            }
        }
    }

    fn lost(self, target: u64, set_fg_ok: Option<bool>, reason: &str) -> HoneyError {
        let status = set_fg_ok.map_or("skipped", |ok| if ok { "true" } else { "false" });
        HoneyError::WindowLost(format!(
            "{reason} (fg_hwnd={}, fg_pid={}, honey_pid={}, target_hwnd={target}, set_fg_ok={status})",
            self.hwnd, self.pid, std::process::id()
        ))
    }

    fn on_target(self, target: u64, consent: bool, set_fg_ok: Option<bool>) -> HoneyResult<bool> {
        if self.hwnd == target {
            return Ok(true);
        }
        if !(self.pid == std::process::id() || (self.hwnd == 0 && consent)) {
            return Err(self.lost(
                target,
                set_fg_ok,
                "refusing to take focus from another window",
            ));
        }
        Ok(false)
    }

    // CUA can advance GetLastInputInfo via VK_NONAME. Only sample the new
    // baseline once the approved HWND is foreground, regardless of RPC status.
    fn confirmed_cua_tick(
        self,
        target: u64,
        set_fg_ok: Option<bool>,
        read_tick: impl FnOnce() -> HoneyResult<u32>,
    ) -> HoneyResult<Option<u32>> {
        // A transient NULL here only permits waiting, never another activation.
        if self.on_target(target, true, set_fg_ok)? {
            return read_tick().map(Some);
        }
        Ok(None)
    }

    fn activate(self, win: &WindowSnapshot) -> bool {
        use windows::Win32::{
            Foundation::HWND,
            System::Threading::{AttachThreadInput, GetCurrentThreadId},
            UI::WindowsAndMessaging::{
                AllowSetForegroundWindow, PeekMessageW, SetForegroundWindow, MSG, PM_NOREMOVE,
            },
        };
        // SAFETY: the caller validated both owners. Ensure the worker has a message
        // queue and detach any successful attachment before waiting or calling MCP.
        unsafe {
            let tid = GetCurrentThreadId();
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            let _ = AllowSetForegroundWindow(win.pid);
            let attached = self.tid != 0
                && self.tid != tid
                && AttachThreadInput(tid, self.tid, true).as_bool();
            // PeekMessageW and attaching can process pending activation. Do
            // not raise over a new foreground that appeared in the meantime.
            let ok = Self::read().hwnd == self.hwnd
                && SetForegroundWindow(HWND(win.hwnd as usize as *mut _)).as_bool();
            if attached {
                let _ = AttachThreadInput(tid, self.tid, false);
            }
            ok
        }
    }
}

impl Router {
    fn check_handoff(&self, tick: u32) -> HoneyResult<()> {
        input_arbiter::check(self.generation)?;
        if input_arbiter::input_tick()? != tick {
            return Err(HoneyError::WindowMoved(
                "input changed during focus handoff".into(),
            ));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn hand_off_honey_focus(
        &self,
        win: &WindowSnapshot,
        tick: u32,
        _consent: bool,
    ) -> HoneyResult<u32> {
        self.check_handoff(tick)?;
        foreground(win)?;
        Ok(tick)
    }

    #[cfg(windows)]
    fn hand_off_honey_focus(
        &self,
        win: &WindowSnapshot,
        tick: u32,
        consent: bool,
    ) -> HoneyResult<u32> {
        use std::time::Duration;
        let poll = Duration::from_millis(10);
        let start = Instant::now();
        let settle = start + Duration::from_millis(80);
        let allow_null = || consent && start.elapsed() < Duration::from_millis(500);
        let fg = loop {
            input_arbiter::check(self.generation)?;
            let fg = Foreground::read();
            if fg.hwnd != 0 || Instant::now() >= settle {
                break fg;
            }
            std::thread::sleep(poll);
        };
        let on_target = fg.on_target(win.hwnd, allow_null(), None)?;
        self.check_handoff(tick)?;
        if on_target {
            return Ok(tick);
        }
        // SetForegroundWindow's return value is diagnostic. Only a live HWND
        // check proves that the asynchronous activation actually landed.
        let set_fg_ok = Some(fg.activate(win));
        let focused = || {
            let on_target = Foreground::read().on_target(win.hwnd, allow_null(), set_fg_ok)?;
            self.check_handoff(tick)?;
            Ok::<_, HoneyError>(on_target)
        };
        if focused()? {
            return Ok(tick);
        }

        let args = json!({"pid": win.pid, "window_id": win.hwnd});
        // Starting a cold driver can take time. Revalidate after startup, just
        // before the single focus request, while still holding the input lease.
        let ready = self
            .pool
            .request(CUA, "", Value::Null, self.generation, false);
        self.checked_region(&self.window(&args)?)?;
        if focused()? {
            return Ok(tick);
        }
        if let Err(err) = ready {
            return Err(Foreground::read().lost(
                win.hwnd,
                set_fg_ok,
                &format!("cannot prepare CUA focus fallback: {err}"),
            ));
        }
        let result = self
            .pool
            .request(CUA, "bring_to_front", args, self.generation, false);

        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            input_arbiter::check(self.generation)?;
            let fg = Foreground::read();
            if let Some(after) =
                fg.confirmed_cua_tick(win.hwnd, set_fg_ok, input_arbiter::input_tick)?
            {
                return Ok(after);
            }
            if Instant::now() >= deadline {
                let mut reason =
                    String::from("cannot focus the approved target after CUA fallback");
                if let Err(err) = result {
                    reason.push_str(&format!(": {err}"));
                }
                return Err(fg.lost(win.hwnd, set_fg_ok, &reason));
            }
            std::thread::sleep(poll);
        }
    }
}

fn activate_target_window(win: &WindowSnapshot, generation: u64) -> HoneyResult<()> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, IsIconic, IsWindow, SetForegroundWindow,
        };
        // SAFETY: reads the foreground HWND and asks Windows to focus the validated target HWND.
        unsafe {
            if GetForegroundWindow().0 as usize as u64 == win.hwnd {
                return Ok(());
            }
            let hwnd = HWND(win.hwnd as usize as *mut c_void);
            if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
                return Err(HoneyError::WindowLost("target window unavailable".into()));
            }
            let _ = SetForegroundWindow(hwnd);
            for _ in 0..8 {
                input_arbiter::check(generation)?;
                if GetForegroundWindow().0 as usize as u64 == win.hwnd {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (win, generation);
    }
    Ok(())
}

fn foreground(win: &WindowSnapshot) -> HoneyResult<()> {
    #[cfg(windows)]
    // SAFETY: reads the current foreground HWND without activating another process.
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as usize as u64
        != win.hwnd
    {
        return Err(HoneyError::WindowLost("target is not foreground".into()));
    }
    Ok(())
}
fn combo(a: &Value) -> HoneyResult<String> {
    let keys = a["keys"].as_array().ok_or_else(|| invalid("keys"))?;
    Ok(keys
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("+"))
}
fn windows_action<'a>(op: &'a str, a: &Value) -> HoneyResult<(&'a str, Value)> {
    let loc = json!([a["x"], a["y"]]);
    Ok(match op {
        "click" => (
            "Click",
            json!({"loc":loc,"button":a["button"],"clicks":a["count"]}),
        ),
        "scroll" => {
            let axis = match a["direction"].as_str() {
                Some("left" | "right") => "horizontal",
                Some("up" | "down") => "vertical",
                _ => return Err(invalid("invalid scroll direction")),
            };
            (
                "Scroll",
                json!({"loc":loc,"type":axis,"direction":a["direction"],"wheel_times":a["amount"]}),
            )
        }
        "type_text" => (
            "Type",
            json!({"text":a["text"],"clear":false,"press_enter":false}),
        ),
        "hotkey" => ("Shortcut", json!({"shortcut":combo(a)?})),
        "drag" => (
            "Move",
            json!({"from_loc":[a["from_x"],a["from_y"]],"loc":[a["to_x"],a["to_y"]],"drag":true}),
        ),
        _ => return Err(invalid("unsupported Windows action")),
    })
}
fn flatten(node: &Value, out: &mut Vec<Value>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    if let Some(reference) = node["ref_id"]
        .as_str()
        .filter(|_| node["bounds"].is_object())
    {
        use sha2::{Digest, Sha256};
        let signature = json!([node["role"], node["name"], node["bounds"]]);
        let token = format!("ad:{:x}", Sha256::digest(signature.to_string().as_bytes()));
        out.push(json!({"element_token":token,"ref_id":reference,"role":node["role"],"name":node["name"],"bounds":node["bounds"],"enabled":!node["states"].as_array().is_some_and(|s|s.iter().any(|v|v=="disabled"))}));
    }
    if let Some(children) = node["children"].as_array() {
        for child in children {
            flatten(child, out, limit);
        }
    }
}
impl CuaRpcTransport for Router {
    fn bring_to_front(&self, target: &CuaActionTarget) -> HoneyResult<()> {
        let _lease = input_arbiter::acquire(self.generation)?;
        let target = json!(target);
        let win = self.window(&target)?;
        self.checked_region(&win)?;
        let mut last = self.checked_input_tick()?;
        let consent = self.authorize(&win)?;
        // Only the initial grant may account for input from the consent dialog.
        // Keep this baseline through native activation and CUA preparation.
        let tick = match *last {
            Some(previous) => previous,
            None => input_arbiter::input_tick()?,
        };
        // The native consent prompt can outlive the original window.
        let live = self.window(&target)?;
        self.checked_region(&live)?;
        *last = Some(self.hand_off_honey_focus(&live, tick, consent)?);
        Ok(())
    }

    fn bind_capture(&self, window: CropRegion, allowed: CropRegion) -> HoneyResult<()> {
        *self.capture.lock().map_err(|_| invalid("capture lock"))? = Some((window, allowed));
        Ok(())
    }
    fn pin_engine(&self, engine: &str) -> HoneyResult<()> {
        if !super::engines::IDS.contains(&engine) {
            return Err(invalid("unknown recorded engine"));
        }
        *self.pinned.lock().map_err(|_| invalid("route lock"))? = Some(engine.into());
        Ok(())
    }
    fn send_request(&self, method: &str, params: Value) -> HoneyResult<Value> {
        if method != "tools/call" {
            return Err(invalid("private tool calls only"));
        }
        let a = &params["arguments"];
        let op = if a["screenshot_out_file"].is_string() {
            "screenshot"
        } else {
            params["name"]
                .as_str()
                .ok_or_else(|| invalid("operation"))?
        };
        if matches!(op, "click" | "drag" | "scroll" | "hotkey" | "type_text") {
            return self.execute(op, a).map(|v| json!({"structuredContent":v}));
        }
        if op == "screenshot" {
            self.checked_region(&self.window(a)?)?;
        }
        let mut ids = candidates(op);
        let pin = self
            .pinned
            .lock()
            .map_err(|_| invalid("route lock"))?
            .clone();
        if let Some(id) = pin {
            if op == "get_window_state" && id != WIN {
                ids.retain(|v| *v == id);
            }
        } else if op != "screenshot" {
            self.pool.rank(op, &mut ids);
        }
        let mut err = invalid("no compatible engine");
        for id in ids {
            let start = Instant::now();
            let result = self.observe(id, op, a);
            self.pool.note(op, id, result.is_ok(), start.elapsed());
            match result {
                Ok(data) => return Ok(json!({"structuredContent":data})),
                Err(e) => {
                    if op == "screenshot" {
                        if let Some(path) = a["screenshot_out_file"].as_str() {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                    err = e;
                }
            }
        }
        Err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::sidecar::{SidecarManager, SidecarResolveInput};

    #[cfg(windows)]
    #[test]
    fn cua_focus_refreshes_input_only_for_the_confirmed_target() {
        let target = Foreground {
            hwnd: 30,
            pid: std::process::id().wrapping_add(1),
            tid: 1,
        };
        for (hwnd, pid) in [(0, 0), (10, std::process::id()), (20, target.pid)] {
            let fg = Foreground {
                hwnd,
                pid,
                ..target
            };
            let result = fg.confirmed_cua_tick(target.hwnd, Some(false), || {
                panic!("do not sample input before target confirmation")
            });
            if hwnd == 20 {
                assert!(matches!(result, Err(HoneyError::WindowLost(_))));
            } else {
                assert_eq!(result.expect("still waiting"), None);
            }
        }
        let after = target
            .confirmed_cua_tick(target.hwnd, Some(false), || Ok(26_460_984))
            .expect("CUA activated target");
        assert_eq!(after, Some(26_460_984));
    }

    #[cfg(windows)]
    #[test]
    fn focus_fallback_requires_honey_or_fresh_consent_and_reports_foreign_owner() {
        let honey = Foreground {
            hwnd: 10,
            pid: std::process::id(),
            tid: 1,
        };
        let none = Foreground {
            hwnd: 0,
            pid: 0,
            tid: 0,
        };
        let other = Foreground {
            hwnd: 20,
            pid: honey.pid + 1,
            tid: 2,
        };
        assert!(other
            .on_target(20, false, None)
            .expect("already foreground"));
        assert!(!honey
            .on_target(30, false, Some(false))
            .expect("allow fallback"));
        assert!(!none.on_target(30, true, None).expect("modal dismissed"));
        assert!(none.on_target(30, false, None).is_err());
        for attempt in [None, Some(false), Some(true)] {
            let err = other
                .on_target(30, true, attempt)
                .expect_err("never raise over another app");
            let HoneyError::WindowLost(details) = err else {
                panic!("unexpected focus error")
            };
            assert!(details.contains(&format!(
                "fg_hwnd=20, fg_pid={}, honey_pid={}, target_hwnd=30",
                other.pid, honey.pid
            )));
            assert!(details.contains("set_fg_ok="));
        }
    }

    #[test]
    fn cua_coordinates_follow_native_bitmap_origin_and_reject_stale_frames() {
        let win = CropRegion {
            x: -610,
            y: 115,
            width: 564,
            height: 337,
        };
        let mut state = json!({
            "window_bounds": win, "screenshot_width": 562, "screenshot_height": 335
        });
        let frame = cua_bitmap_bounds(win, &state).expect("DWM inset");
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (-609, 116, 562, 335)
        );
        state["screenshot_width"] = json!(564);
        assert!(cua_bitmap_bounds(win, &state).is_err());
        state["screenshot_height"] = json!(337);
        assert_eq!(cua_bitmap_bounds(win, &state).expect("native frame"), win);
        state["window_bounds"]["x"] = json!(-600);
        assert!(cua_bitmap_bounds(win, &state).is_err());
    }

    #[test]
    fn only_bound_operations_are_candidates() {
        for forbidden in [
            "PowerShell",
            "Registry",
            "Process",
            "batch",
            "Clipboard",
            "unknown",
        ] {
            assert!(candidates(forbidden).is_empty());
        }
        assert_eq!(candidates("get_window_state"), [AD, CUA]);
        assert_eq!(candidates("drag"), [CUA, WIN]);
    }
    #[test]
    fn windows_scroll_uses_the_matching_axis() {
        for (direction, axis) in [
            ("left", "horizontal"),
            ("right", "horizontal"),
            ("up", "vertical"),
            ("down", "vertical"),
        ] {
            let (_, args) = windows_action("scroll", &json!({"direction":direction,"amount":2}))
                .expect("valid scroll");
            assert_eq!(args["type"], axis);
            assert_eq!(args["wheel_times"], 2);
        }
        assert!(windows_action("scroll", &json!({"direction":"unknown"})).is_err());
    }
    #[test]
    fn windows_moves_keep_virtual_screen_coordinates() {
        let (name, args) = windows_action(
            "drag",
            &json!({"from_x":-950,"from_y":82,"to_x":-420,"to_y":107}),
        )
        .expect("move");
        assert_eq!(name, "Move");
        assert_eq!(
            args,
            json!({"drag":true,"from_loc":[-950,82],"loc":[-420,107]})
        );
    }
    #[test]
    fn ad_tokens_are_stable_across_snapshot_ids() {
        let mut tree = json!({"children":[{"name":"Save","role":"Button","ref_id":"r1","bounds":{"x":3,"y":4,"width":9,"height":8}}]});
        let mut items = vec![];
        flatten(&tree, &mut items, 2);
        tree["children"][0]["ref_id"] = json!("r2");
        flatten(&tree, &mut items, 2);
        assert_eq!(items[0]["element_token"], items[1]["element_token"]);
        assert_ne!(items[0]["ref_id"], items[1]["ref_id"]);
    }
    #[test]
    fn routing_settings_survive_restart() {
        let d = tempfile::tempdir().expect("dir");
        let pool = || {
            Engines::new(
                None,
                d.path().into(),
                SidecarManager::new(SidecarResolveInput::default()),
            )
        };
        pool().enable(CUA, false).expect("persist");
        assert_eq!(pool().disabled(), [CUA]);
        assert!(pool().enable("arbitrary", true).is_err());
        let router = Router::new(pool(), d.path().into());
        assert!(router.pin_engine("missing").is_err());
        assert!(router.pin_engine(AD).is_ok());
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "requires staged Windows x64 engines"]
    fn staged_engines_without_cua() {
        let d = tempfile::tempdir().expect("dir");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("resources");
        let pool = Engines::new(
            Some(root),
            d.path().into(),
            SidecarManager::new(SidecarResolveInput::default()),
        );
        pool.enable(CUA, false).expect("disable");
        let router = Router::new(pool.clone(), d.path().into());
        let result = router
            .send_request("tools/call", json!({"name":"list_apps","arguments":{}}))
            .expect("agent-desktop");
        assert!(result["structuredContent"]["apps"].is_array());
        let status = router
            .call(WIN, "ControlStatus", json!({}), false)
            .expect("windows-mcp");
        assert_eq!(status["enabled"], false);
        assert_eq!(status["state"], "disabled");
        pool.stop();
        assert!(pool.info().iter().all(|e| !e.ready));
    }
}
