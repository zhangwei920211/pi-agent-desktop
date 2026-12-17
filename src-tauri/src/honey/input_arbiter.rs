use super::{
    error::{HoneyError, HoneyResult},
    region_picker, HoneyState,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use tauri::Manager;

static STOPPED: AtomicBool = AtomicBool::new(false);
static EPOCH: AtomicU64 = AtomicU64::new(0);
static WRITING: AtomicBool = AtomicBool::new(false);

pub fn epoch() -> u64 {
    EPOCH.load(SeqCst)
}
pub fn status() -> &'static str {
    if STOPPED.load(SeqCst) {
        "EmergencyStopped"
    } else if region_picker::selecting() {
        "SelectingRegion"
    } else if WRITING.load(SeqCst) {
        "Executing"
    } else {
        "Idle"
    }
}
pub fn resume() {
    STOPPED.store(false, SeqCst);
}
pub fn check(generation: u64) -> HoneyResult<()> {
    if generation != epoch() || STOPPED.load(SeqCst) || region_picker::selecting() {
        return Err(HoneyError::ChannelConflict(status().into()));
    }
    Ok(())
}
/// A change between writes invalidates the previous input grant. No mouse hook.
pub fn input_tick() -> HoneyResult<u32> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: valid local buffer, only reads the last input timestamp.
        if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
            return Err(HoneyError::Internal("input activity unknown".into()));
        }
        Ok(info.dwTime)
    }
    #[cfg(not(windows))]
    {
        Ok(0)
    }
}

pub struct Lease;
impl Drop for Lease {
    fn drop(&mut self) {
        WRITING.store(false, SeqCst);
    }
}
pub fn acquire(generation: u64) -> HoneyResult<Lease> {
    WRITING
        .compare_exchange(false, true, SeqCst, SeqCst)
        .map_err(|_| HoneyError::ChannelConflict("desktop busy".into()))?;
    let lease = Lease;
    check(generation)?;
    Ok(lease)
}

pub fn stop<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    STOPPED.store(true, SeqCst);
    EPOCH.fetch_add(1, SeqCst);
    if let Some(honey) = app.try_state::<HoneyState>() {
        honey.replay().cancel_all();
        honey.engines.stop();
    }
    let app = app.clone();
    std::thread::spawn(move || region_picker::close_region_picker_window(&app));
}

#[cfg(windows)]
pub fn contain(child: &mut std::process::Child) -> HoneyResult<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::Win32::{Foundation::HANDLE, System::JobObjects::*};
    let setup = || -> windows_core::Result<OwnedHandle> {
        // SAFETY: new private job; the owned handle closes it on every failure and on drop.
        unsafe {
            let h = CreateJobObjectW(None, None)?;
            let job = OwnedHandle::from_raw_handle(h.0);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )?;
            AssignProcessToJobObject(h, HANDLE(child.as_raw_handle()))?;
            Ok(job)
        }
    };
    setup().map_err(|e| {
        let _ = child.kill();
        let _ = child.wait();
        HoneyError::Internal(format!("engine job: {e}"))
    })
}

#[cfg(windows)]
pub fn watch(app: tauri::AppHandle) {
    use windows::Win32::UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*};
    std::thread::spawn(move || {
        // SAFETY: thread-owned message queue, no foreign HWND or pointers.
        unsafe {
            let stop_registered = RegisterHotKey(
                None,
                1,
                MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                VK_F12.0.into(),
            )
            .is_ok();
            if !stop_registered {
                crate::logging::desktop_log(&app, "Hotkey unavailable; monitoring emergency chord");
                // Poll separately so the picker still has a working message loop.
                let app = app.clone();
                std::thread::spawn(move || {
                    let mut pressed = false;
                    loop {
                        let down = [VK_CONTROL, VK_MENU, VK_SHIFT, VK_F12]
                            .iter()
                            .all(|key| GetAsyncKeyState(i32::from(key.0)) < 0);
                        if down && !pressed {
                            stop(&app);
                        }
                        pressed = down;
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                });
            }
            let picker_hotkey_registered =
                RegisterHotKey(None, 2, MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'X'))
                    .is_ok();
            if !picker_hotkey_registered {
                crate::logging::desktop_log(
                    &app,
                    "Honey region picker hotkey Alt+Shift+X unavailable",
                );
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                if msg.message == WM_HOTKEY {
                    match msg.wParam.0 {
                        1 => stop(&app),
                        2 => {
                            let generation = epoch();
                            if let Ok(lease) = acquire(generation) {
                                let app = app.clone();
                                std::thread::spawn(move || {
                                    let _lease = lease;
                                    if check(generation).is_ok() {
                                        let _ = region_picker::open_region_picker_window(&app);
                                    }
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            if picker_hotkey_registered {
                let _ = UnregisterHotKey(None, 2);
            }
            if stop_registered {
                let _ = UnregisterHotKey(None, 1);
            }
        }
    });
}
