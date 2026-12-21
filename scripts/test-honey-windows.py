"""Exercise a staged Honey app on an invisible Windows desktop. No system input.

Run with src-tauri/resources/bin/windows-mcp/python.exe -B scripts/test-honey-windows.py
--exe path/to/pi-agent-desktop.exe --starts 30 --cancels 100 --faults
The executable must have its packaged resources beside it. No global MCP required.
"""

import argparse
import ctypes
import json
import os
import pathlib
import tempfile
import threading
import time
import urllib.request
import uuid
from concurrent.futures import Future
from contextlib import ExitStack, contextmanager

import psutil
import win32api
import win32con as con
import win32gui as gui
import win32job as jobs
import win32process as proc
import win32service as svc
from websockets.sync.client import connect


def wait(fn, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        val = fn()
        if val:
            return val
        time.sleep(0.08)
    raise TimeoutError(fn.__name__)


@contextmanager
def native_target(desk):
    """Create only test-owned Win32 controls, confined to the private desktop."""
    ready = Future()
    stop = threading.Event()

    def serve():
        try:
            desk.SetThreadDesktop()
            window = gui.CreateWindowEx(
                con.WS_EX_TOPMOST,
                "Static",
                "Honey QA Target",
                con.WS_OVERLAPPEDWINDOW | con.WS_VISIBLE,
                40,
                40,
                540,
                280,
                0,
                0,
                0,
                None,
            )
            try:
                for index, title in enumerate(("InsideQA", "OutsideQA")):
                    button = gui.CreateWindow(
                        "Button",
                        title,
                        con.WS_CHILD | con.WS_VISIBLE,
                        30 + index * 240,
                        60,
                        160,
                        54,
                        window,
                        101 + index,
                        0,
                        None,
                    )
                    if not index:
                        first = button
                # GetWindowRect virtualizes coordinates for a DPI-unaware caller.
                # Honey and UI Automation both operate in physical screen pixels.
                awareness = ctypes.windll.user32.SetThreadDpiAwarenessContext
                awareness.argtypes = [ctypes.c_void_p]
                awareness.restype = ctypes.c_void_p
                previous = awareness(-4)  # DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
                if not previous:
                    raise ctypes.WinError()
                try:
                    ready.set_result((window, gui.GetWindowRect(first)))
                finally:
                    awareness(previous)
                while not stop.wait(0.01):
                    gui.PumpWaitingMessages()
            finally:
                gui.DestroyWindow(window)
        except Exception as error:
            if not ready.done():
                ready.set_exception(error)
            else:
                raise

    thread = threading.Thread(target=serve, daemon=True)
    thread.start()
    try:
        yield ready.result(timeout=5)
    finally:
        stop.set()
        thread.join(timeout=5)
        assert not thread.is_alive()


def drag_selection(ipc, targets, rect, windows):
    """Exercise the actual WebView pointer handlers without moving the system cursor."""
    ipc("open_region_picker")
    wait(lambda: windows().get("Honey Region Picker"), 9)
    page = wait(
        lambda: next((p for p in targets() if "/region-picker?" in p["url"]), None), 6
    )
    with connect(page["webSocketDebuggerUrl"], proxy=None, close_timeout=1) as stream:

        def command(method, params, expect_reply=True):
            stream.send(json.dumps({"id": 1, "method": method, "params": params}))
            if expect_reply:
                while True:
                    msg = json.loads(stream.recv(timeout=5))
                    if msg.get("id") == 1:
                        return msg["result"]

        def scale():
            result = command(
                "Runtime.evaluate",
                {
                    "expression": "document.querySelector('.honey-region-picker') && window.devicePixelRatio"
                },
            )
            return result["result"].get("value")

        dpi = wait(scale, 5)
        print("Picker scale", dpi, flush=True)
        x, y = rect["x"] / dpi, rect["y"] / dpi
        end_x, end_y = x + rect["width"] / dpi, y + rect["height"] / dpi
        for kind, px, py in [
            ("mousePressed", x, y),
            ("mouseMoved", end_x, end_y),
            ("mouseReleased", end_x, end_y),
        ]:
            released = kind == "mouseReleased"
            command(
                "Input.dispatchMouseEvent",
                {
                    "type": kind,
                    "x": px,
                    "y": py,
                    "button": "none" if kind == "mouseMoved" else "left",
                    "buttons": 0 if released else 1,
                    "clickCount": 1,
                },
                not released,
            )
            if kind == "mouseMoved":
                wait(
                    lambda: command(
                        "Runtime.evaluate",
                        {
                            "expression": "document.querySelector('.honey-region-picker-selection')?.offsetWidth > 8"
                        },
                    )["result"]["value"],
                    3,
                )
        lock = wait(lambda: ipc("get_active_region_lock"), 5)
    actual = lock["allowedRect"]
    assert all(abs(actual[k] - v) <= 2 for k, v in rect.items()), (actual, rect, dpi)
    print("WebView drag scale", dpi, "physical selection", actual, flush=True)
    return lock


def check_bridge(ipc, home):
    policy = ipc("list_adapters")
    assert pathlib.Path(policy["configPath"]).resolve().is_relative_to(home.resolve())
    adapter = next(item for item in policy["adapters"] if item["id"] == "autocad-com")
    assert not adapter["enabled"] and adapter["requireUserAudit"]
    ipc("update_adapter_config", config={**adapter, "enabled": True})
    try:
        for audited, expected in [
            (False, "ConsentRequired"),
            (True, "invalid_payload"),
        ]:
            try:
                ipc(
                    "invoke_ecosystem_bridge",
                    request={
                        "adapterId": "autocad-com",
                        "targetHwnd": 0,
                        "operation": "acad_draw_polyline_batch",
                        "paramsJson": '{"points":[]}',
                        "userAudited": audited,
                    },
                )
            except RuntimeError as error:
                assert expected in str(error), error
            else:
                raise AssertionError("invalid bridge call accepted")
    finally:
        ipc("update_adapter_config", config=adapter)
    print("COM audit and invalid batch rejected", flush=True)


def check_region(desk, ipc, targets, windows, home):
    with native_target(desk) as (hwnd, (left, top, right, bottom)):
        assert hwnd in desk.EnumDesktopWindows()
        rect = {
            "x": left - 4,
            "y": top - 4,
            "width": right - left + 8,
            "height": bottom - top + 8,
        }
        lock = drag_selection(ipc, targets, rect, windows)
        assert lock["targetHwnd"] == hwnd and lock["targetPid"] == os.getpid()
        elements = ipc("inspect_region_uia", lockId=lock["lockId"])
        assert any(
            e["name"] == "InsideQA" and e["elementToken"].startswith("ad:")
            for e in elements
        ), elements
        assert not any(e["name"] == "OutsideQA" for e in elements)
        inside = next(e for e in elements if e["name"] == "InsideQA")
        assert inside["bounds"] == {
            "x": left,
            "y": top,
            "width": right - left,
            "height": bottom - top,
        }, inside
        print("Win32 and UIA bounds agree", inside["bounds"], flush=True)
        try:
            ipc(
                "execute_guarded_action",
                request={
                    "lockId": lock["lockId"],
                    "action": {
                        "kind": "click",
                        "x": right + 20,
                        "y": top + 10,
                        "button": "left",
                        "count": 1,
                    },
                    "verifyBoundsTolerancePx": None,
                },
            )
        except RuntimeError as error:
            assert "OutOfRegion" in str(error), error
        else:
            raise AssertionError("out-of-region action accepted")
        print("Out-of-region action rejected", flush=True)
        check_bridge(ipc, home)
    try:
        ipc("inspect_region_uia", lockId=lock["lockId"])
    except RuntimeError as error:
        assert "WindowLost" in str(error), error
    else:
        raise AssertionError("stale target accepted")
    ipc("clear_region_lock")
    print("Agent Desktop UIA bounds and lost target verified", flush=True)


def run(exe, home, n, faults, connections):
    if any(
        p.info["name"] in ("pi-agent-desktop.exe", "Honey.exe")
        for p in psutil.process_iter(["name"])
    ):
        raise RuntimeError("another Honey instance exists")
    name = "HoneyQA" + uuid.uuid4().hex
    for subdir in (
        "AppData/Local",
        "AppData/Roaming",
        "AppData/LocalLow",
        "Desktop",
        "Documents",
        "Downloads",
    ):
        (home / subdir).mkdir(parents=True, exist_ok=True)
    desk = svc.CreateDesktop(name, 0, con.GENERIC_ALL, None)
    job = jobs.CreateJobObject(None, name + "Job")
    lim = jobs.QueryInformationJobObject(job, jobs.JobObjectExtendedLimitInformation)
    lim["BasicLimitInformation"]["LimitFlags"] |= (
        jobs.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    )
    jobs.SetInformationJobObject(job, jobs.JobObjectExtendedLimitInformation, lim)
    startup = proc.STARTUPINFO()
    startup.lpDesktop = name
    env = dict(
        os.environ,
        LOCALAPPDATA=str(home / "AppData/Local"),
        APPDATA=str(home / "AppData/Roaming"),
        HONEY_APP_DATA_DIR=str(home / "data"),
        PI_AGENT_HOME=str(home),
        HOME=str(home),
        USERPROFILE=str(home),
        WEBVIEW2_USER_DATA_FOLDER=str(home / "webview"),
        WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-port=0 --no-first-run",
    )
    start = time.monotonic()
    h, t, pid, _ = proc.CreateProcess(
        str(exe),
        None,
        None,
        None,
        False,
        con.CREATE_SUSPENDED | con.CREATE_NO_WINDOW,
        env,
        str(exe.parent),
        startup,
    )
    try:
        try:
            jobs.AssignProcessToJobObject(job, h)
        except Exception:
            win32api.TerminateProcess(h, 1)
            raise
        proc.ResumeThread(t)

        def windows():
            if proc.GetExitCodeProcess(h) != 259:
                raise RuntimeError("Honey exit " + str(proc.GetExitCodeProcess(h)))
            try:
                return {
                    gui.GetWindowText(w): w
                    for w in desk.EnumDesktopWindows()
                    if proc.GetWindowThreadProcessId(w)[1] == pid
                    and gui.IsWindowVisible(w)
                }
            except Exception as e:
                if e.args[0] == 0:
                    return {}
                raise

        def main():
            wins = windows()
            assert "Honey Region Picker" not in wins
            # AppShell keeps document.title in sync with the active surface, so the
            # native window reads "Honey" on a bare shell but "New chat - Honey" or
            # "<project> - Honey" once a workspace is restored. Match the suffix.
            for title, hwnd in wins.items():
                if title == "Honey" or title.endswith(" - Honey"):
                    return hwnd
            return None

        try:
            w = wait(main, 45)
        except TimeoutError:
            code = proc.GetExitCodeProcess(h)
            try:
                every = [
                    (gui.GetWindowText(x), gui.GetClassName(x), bool(gui.IsWindowVisible(x)))
                    for x in desk.EnumDesktopWindows()
                    if proc.GetWindowThreadProcessId(x)[1] == pid
                ]
            except Exception as error:  # process already exited
                every = [f"<enum failed: {error}>"]
            try:
                kids = [
                    (p.pid, p.name())
                    for p in psutil.Process(pid).children(recursive=True)
                ]
            except Exception as error:
                kids = [f"<children failed: {error}>"]
            print("startup timeout: exit", code, flush=True)
            print("  windows(title,class,visible):", every, flush=True)
            print("  children:", kids, flush=True)
            raise
        if gui.GetClassName(w) != "Tauri Window":
            raise RuntimeError("startup dialog")
        assert gui.IsWindowEnabled(w)
        print("main ready", pid, round(time.monotonic() - start, 2), flush=True)
        portfile = home / "webview/EBWebView/DevToolsActivePort"
        wait(portfile.exists, 8)
        port = int(portfile.read_text().splitlines()[0])

        def targets():
            with urllib.request.urlopen(
                f"http://127.0.0.1:{port}/json/list", timeout=3
            ) as r:
                return [
                    i
                    for i in json.load(r)
                    if i["type"] == "page" and i["url"].startswith("http://127.0.0.1:")
                ]

        pages = wait(targets, 8)
        assert len(pages) == 1
        ws = connections.enter_context(
            connect(
                pages[0]["webSocketDebuggerUrl"],
                proxy=None,
                open_timeout=10,
                close_timeout=1,
            )
        )

        def evaluate(expr):
            ws.send(
                json.dumps(
                    {
                        "id": 1,
                        "method": "Runtime.evaluate",
                        "params": {
                            "expression": expr,
                            "awaitPromise": True,
                            "returnByValue": True,
                        },
                    }
                )
            )
            while True:
                msg = json.loads(ws.recv(timeout=15))
                if msg.get("id") == 1:
                    if "exceptionDetails" in msg["result"]:
                        raise RuntimeError(
                            str(
                                msg["result"]["exceptionDetails"]
                                .get("exception", {})
                                .get("description", "exception")
                            )[:512]
                        )
                    return msg["result"]["result"].get("value")

        def ipc(cmd, **args):
            return evaluate(
                f"window.__TAURI_INTERNALS__.invoke('honey_{cmd}',{json.dumps(args)})"
                ".catch(error => {throw Error(JSON.stringify(error))})"
            )

        assert ipc("get_input_status") == "Idle"
        engines = ipc("list_engines")
        assert {e["id"] for e in engines} == {"cua", "windows-mcp", "agent-desktop"}
        assert all(e["installed"] and not e["ready"] for e in engines), engines
        print("IPC idle", flush=True)
        for i in range(n):
            ipc("open_region_picker")
            picker = wait(lambda: windows().get("Honey Region Picker"), 9)
            assert ipc("get_input_status") == "SelectingRegion"
            start_close = time.monotonic()
            ipc("close_region_picker")
            wait(lambda picker=picker: not gui.IsWindow(picker), 3)
            assert ipc("get_input_status") == "Idle"
            print(
                "cancel",
                i + 1,
                round((time.monotonic() - start_close) * 1000),
                flush=True,
            )
        if n:
            for engine in engines:
                status = ipc("check_engine_health", engineId=engine["id"])
                assert any(e["id"] == engine["id"] and e["ready"] for e in status)
            ipc("update_routing_settings", engineId="cua", enabled=False)
            for op, expected in {
                "click": ["windows-mcp"],
                "type_text": ["windows-mcp"],
                "get_window_state": ["agent-desktop"],
                "hotkey": ["agent-desktop", "windows-mcp"],
                "screenshot": ["windows-mcp", "agent-desktop"],
            }.items():
                assert ipc("explain_route", operation=op) == expected, op
            print("MCP ready, CUA disabled routes verified", flush=True)
            check_region(desk, ipc, targets, windows, home)
            ipc("open_region_picker")
            picker = wait(lambda: windows().get("Honey Region Picker"), 9)
            ts = time.monotonic()
            ipc("emergency_stop")
            wait(lambda picker=picker: not gui.IsWindow(picker), 3)
            assert ipc("get_input_status") == "EmergencyStopped"
            assert not any(e["ready"] for e in ipc("list_engines"))
            print("stop ms", round((time.monotonic() - ts) * 1000), flush=True)
            ipc("resume_input")
            assert ipc("get_input_status") == "Idle"
        if faults:
            for mode in ("escape", "hang", "crash", "deadline", "close"):
                ipc("open_region_picker")
                picker = wait(lambda: windows().get("Honey Region Picker"), 9)
                page = wait(
                    lambda: next(
                        (p for p in targets() if "/region-picker?" in p["url"]), None
                    ),
                    5,
                )
                assert page["id"] != pages[0]["id"]
                start_close = time.monotonic()
                if mode == "deadline":
                    wait(lambda picker=picker: not gui.IsWindow(picker), 70)
                    assert time.monotonic() - start_close >= 55, "premature timeout"
                elif mode == "close":
                    evaluate(
                        "window.__TAURI_INTERNALS__.invoke('set_close_quits',{quit:false})"
                    )
                    gui.PostMessage(w, con.WM_CLOSE, 0, 0)
                    wait(lambda: not gui.IsWindowVisible(w), 3)
                else:
                    # Target only our isolated picker renderer. The native watchdog must
                    # dismiss it even when its JS event loop cannot send a heartbeat.
                    with connect(
                        page["webSocketDebuggerUrl"], proxy=None, close_timeout=1
                    ) as picker_ws:
                        cmd = (
                            {"method": "Page.crash"}
                            if mode == "crash"
                            else {
                                "method": "Runtime.evaluate",
                                "params": {
                                    "expression": "const until=Date.now()+12000;while(Date.now()<until){}"
                                },
                            }
                        )
                        if mode == "escape":
                            # WebView event only. Never send physical input to the user's desktop.
                            cmd = {
                                "method": "Input.dispatchKeyEvent",
                                "params": {
                                    "type": "keyDown",
                                    "key": "Escape",
                                    "code": "Escape",
                                    "windowsVirtualKeyCode": 27,
                                },
                            }
                        picker_ws.send(json.dumps(dict(cmd, id=2)))
                        wait(
                            lambda picker=picker: not gui.IsWindow(picker),
                            3 if mode == "escape" else 8,
                        )
                wait(lambda picker=picker: not gui.IsWindow(picker), 3)
                assert ipc("get_input_status") == "Idle"
                print(
                    mode,
                    "dismissed ms",
                    round((time.monotonic() - start_close) * 1000),
                    flush=True,
                )
        evaluate(
            "setTimeout(()=>window.__TAURI_INTERNALS__.invoke('quit_app'),100);true"
        )
        ws.close()
        wait(
            lambda: (
                jobs.QueryInformationJobObject(
                    job, jobs.JobObjectBasicAccountingInformation
                )["ActiveProcesses"]
                == 0
            ),
            15,
        )
        assert proc.GetExitCodeProcess(h) == 0
        print("clean exit", flush=True)
    finally:
        jobs.TerminateJobObject(job, 0)
        wait(
            lambda: (
                jobs.QueryInformationJobObject(
                    job, jobs.JobObjectBasicAccountingInformation
                )["ActiveProcesses"]
                == 0
            ),
            10,
        )
        job.Close()
        t.Close()
        h.Close()
        desk.CloseDesktop()
        print("job empty", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, type=pathlib.Path)
    parser.add_argument("--starts", type=int, default=1)
    parser.add_argument("--cancels", type=int, default=1)
    parser.add_argument("--faults", action="store_true")
    args = parser.parse_args()
    if args.starts < 1 or args.cancels < 0:
        parser.error("Invalid counts")
    exe = args.exe.resolve(strict=True)
    if not (exe.parent / "resources/server/desktop-server.cjs").is_file():
        parser.error("Missing packaged server")
    for index in range(args.starts):
        with (
            tempfile.TemporaryDirectory(prefix="HoneyQA-") as folder,
            ExitStack() as connections,
        ):
            run(
                exe,
                pathlib.Path(folder),
                args.cancels if index == 0 else 0,
                args.faults and index == 0,
                connections,
            )
