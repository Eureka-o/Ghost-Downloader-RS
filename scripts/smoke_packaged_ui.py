"""Smoke-test the installed Windows UI on an interactive windows-2022 Actions runner."""

import argparse
from contextlib import ExitStack
import ctypes
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid

if (
    sys.platform != "win32"
    or os.environ.get("GITHUB_ACTIONS") != "true"
    or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted"
    or os.environ.get("RUNNER_OS") != "Windows"
    or os.environ.get("ImageOS", "").lower() != "win22"
):
    raise SystemExit("Requires a GitHub-hosted windows-2022 Actions runner.")

import win32api
import win32con
import win32event
import win32gui
import win32job
import win32process
import win32ui

from benchmark_http import Daemon


def listWindows(job):
    pids = win32job.QueryInformationJobObject(job, win32job.JobObjectBasicProcessIdList)
    windows = {}

    def addWindow(hwnd, _):
        pid = win32process.GetWindowThreadProcessId(hwnd)[1]
        if pid in pids and win32gui.IsWindowVisible(hwnd):
            windows[hwnd] = (pid, win32gui.GetClassName(hwnd), win32gui.GetWindowText(hwnd))
        return True

    win32gui.EnumWindows(addWindow, None)
    return windows


def isQtWindow(className):
    # Qt registers Windows classes by window type/style, not by Python widget class.
    return className.startswith("Qt") and "QWindow" in className


def saveScreenshot(folder, name):
    if folder is None:
        return
    try:
        folder.mkdir(parents=True, exist_ok=True)
        x, y, width, height = (win32api.GetSystemMetrics(index) for index in range(76, 80))
        desktop = win32gui.GetDC(0)
        source = None
        memory = None
        bitmap = None
        try:
            source = win32ui.CreateDCFromHandle(desktop)
            memory = source.CreateCompatibleDC()
            bitmap = win32ui.CreateBitmap()
            bitmap.CreateCompatibleBitmap(source, width, height)
            memory.SelectObject(bitmap)
            memory.BitBlt((0, 0), (width, height), source, (x, y), win32con.SRCCOPY | 0x40000000)
            path = folder / f"{name}.bmp"
            bitmap.SaveBitmapFile(memory, str(path))
            print(f"Screenshot: {path}", flush=True)
        finally:
            if memory is not None:
                memory.DeleteDC()
            if bitmap is not None:
                win32gui.DeleteObject(bitmap.GetHandle())
            win32gui.ReleaseDC(0, desktop)
    except Exception as error:
        print(f"Screenshot unavailable: {error}", file=sys.stderr)


def checkRunning(process, log):
    if win32event.WaitForSingleObject(process, 0) != win32event.WAIT_TIMEOUT:
        raise RuntimeError(f"Packaged daemon exited: {win32process.GetExitCodeProcess(process)}")
    if log.exists() and "Unhandled UI exception" in log.read_text(encoding="utf-8", errors="replace"):
        raise RuntimeError("Packaged UI logged an unhandled exception.")


def waitForMain(job, process, log, uiExe):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        checkRunning(process, log)
        windows = listWindows(job)
        for hwnd, (pid, className, title) in windows.items():
            if title != "Ghost Downloader RS" or not isQtWindow(className):
                raise RuntimeError(f"Unexpected window during startup: {windows}")
            uiProcess = win32api.OpenProcess(
                win32con.PROCESS_QUERY_INFORMATION | win32con.PROCESS_VM_READ, False, pid)
            try:
                image = Path(win32process.GetModuleFileNameEx(uiProcess, 0))
                if image.resolve() != uiExe:
                    raise RuntimeError(f"Main window belongs to {image}, expected {uiExe}")
            finally:
                uiProcess.Close()
            return hwnd, pid
        time.sleep(0.1)
    raise RuntimeError("The packaged launcher did not open the main window.")


def clickNewTask(hwnd):
    # MSFluentWindow / NavigationBar: 48-DIP header, 5-DIP top margin,
    # then 58-DIP rows with 4-DIP spacing. The second row is New Task.
    dpi = ctypes.windll.user32.GetDpiForWindow(hwnd)
    if not dpi:
        raise RuntimeError("Cannot determine main window DPI.")
    point = (round(36 * dpi / 96), round(144 * dpi / 96))
    pos = win32api.MAKELONG(*point)
    win32gui.PostMessage(hwnd, win32con.WM_MOUSEMOVE, 0, pos)
    win32gui.PostMessage(hwnd, win32con.WM_LBUTTONDOWN, win32con.MK_LBUTTON, pos)
    win32gui.PostMessage(hwnd, win32con.WM_LBUTTONUP, 0, pos)
    print(f"Clicked the second navigation item at {point}.", flush=True)


def waitForDraft(mainWindow):
    # The sidebar opens an in-window mask. A new top-level HWND could be the
    # exception dialog instead. Verify both controls below the failing import.
    script = r"""
    $ErrorActionPreference = 'Stop'
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    $root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]__HANDLE__)
    $until = [DateTime]::UtcNow.AddSeconds(12)
    do {
        $items = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants,
                                [System.Windows.Automation.Condition]::TrueCondition)
        $names = @($items | Where-Object { !$_.Current.IsOffscreen } | ForEach-Object { $_.Current.Name })
        if (($names -contains "Batch Add" -or $names -contains "批量添加") -and
            ($names -contains "Import File(s)" -or $names -contains "导入文件")) { exit 0 }
        Start-Sleep -Milliseconds 300
    } while ([DateTime]::UtcNow -lt $until)
    throw "New Task form not visible. Controls: $($names -join ', ')"
    """
    subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                    script.replace("__HANDLE__", str(mainWindow))], timeout=25, check=True)


def checkDesktopExit(job, process, log, hwnd, pipe, uiExe):
    # The first close dismisses the mask opened by clickNewTask.
    win32gui.PostMessage(hwnd, win32con.WM_CLOSE, 0, 0)
    time.sleep(1)
    if hwnd not in listWindows(job):
        raise RuntimeError("Dismissing New Task closed the main window.")
    win32gui.ShowWindow(hwnd, win32con.SW_MINIMIZE)
    if win32event.WaitForSingleObject(process, 16000) != win32event.WAIT_TIMEOUT:
        raise RuntimeError("Desktop exited with the main window minimized.")
    checkRunning(process, log)
    if not win32gui.IsIconic(hwnd):
        raise RuntimeError("Could not verify the minimized window.")
    win32gui.ShowWindow(hwnd, win32con.SW_RESTORE)
    win32gui.PostMessage(hwnd, win32con.WM_CLOSE, 0, 0)
    deadline = time.monotonic() + 6
    while hwnd in listWindows(job):
        if time.monotonic() >= deadline:
            raise RuntimeError("Main window did not close before the reopen check.")
        time.sleep(0.05)
    # Model a closing frontend that is still connected for its settings flush.
    # It receives a new foreground request but exits without sending RouteHandled.
    with open(pipe, "r+b", buffering=0) as channel:
        closing = Daemon(channel)
        closing.call("Hello", {"clientId": "closing-ui", "role": "ui"})
        closing.call("ShowOrFocusUi", {"route": {"kind": "main"}})
    hwnd, _ = waitForMain(job, process, log, uiExe)
    time.sleep(1)
    checkRunning(process, log)
    if hwnd not in listWindows(job):
        raise RuntimeError("The reopened UI disappeared.")
    print("PASS packaged desktop reopened after an unhandled foreground request", flush=True)
    started = time.monotonic()
    win32gui.PostMessage(hwnd, win32con.WM_CLOSE, 0, 0)
    if win32event.WaitForSingleObject(process, 14000) != win32event.WAIT_TIMEOUT:
        raise RuntimeError("Desktop did not restart its full idle delay after close.")
    if hwnd in listWindows(job):
        raise RuntimeError("Closing the window did not release the frontend.")
    if (win32event.WaitForSingleObject(process, 10000) != win32event.WAIT_OBJECT_0
            or win32process.GetExitCodeProcess(process) != 0):
        raise RuntimeError("Idle desktop did not exit cleanly after the window closed.")
    print(f"PASS packaged desktop stayed alive minimized and exited {time.monotonic() - started:.1f}s after close",
          flush=True)


def runSmoke(stage, profile, screenshots):
    daemon = stage / "Ghost-Downloader-RS.exe"
    uiExe = stage / "Ghost-Downloader-UI.exe"
    for exe in (daemon, uiExe):
        if not exe.is_file():
            raise FileNotFoundError(exe)

    pipe = rf"\\.\pipe\GhostDL-PackagedUI-{uuid.uuid4().hex}"
    data = profile / "data"
    endpoint = ["--pipe", pipe, "--data-dir", str(data)]
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.upper().startswith(("GHOSTDL_", "PYTHON", "QT_", "QML", "NUITKA_"))
    }
    for key in ("APPDATA", "LOCALAPPDATA", "TEMP", "TMP"):
        folder = profile / key
        folder.mkdir()
        env[key] = str(folder)

    # Start suspended so the packaged UI and all other descendants inherit the job.
    with ExitStack() as handles:
        job = win32job.CreateJobObject(None, f"GhostRS-UI-{uuid.uuid4().hex}")
        handles.callback(job.Close)
        limits = win32job.QueryInformationJobObject(job, win32job.JobObjectExtendedLimitInformation)
        limits["BasicLimitInformation"]["LimitFlags"] |= win32job.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        win32job.SetInformationJobObject(job, win32job.JobObjectExtendedLimitInformation, limits)
        process, thread, _, _ = win32process.CreateProcess(
            # Isolated pipes disable auto-exit unless explicitly enabled.
            str(daemon), subprocess.list2cmdline([str(daemon), "--auto-exit", *endpoint]),
            None, None, False, win32con.CREATE_SUSPENDED, env, str(stage),
            win32process.STARTUPINFO(),
        )
        log = data / "logs" / "ui.log"
        with ExitStack() as processHandles:
            processHandles.callback(process.Close)
            processHandles.callback(thread.Close)
            try:
                win32job.AssignProcessToJobObject(job, process)
            except Exception:
                win32api.TerminateProcess(process, 1)
                win32event.WaitForSingleObject(process, 5000)
                raise
            try:
                win32process.ResumeThread(thread)
                hwnd, _ = waitForMain(job, process, log, uiExe)
                time.sleep(1)
                saveScreenshot(screenshots, "01-main")
                baseline = listWindows(job)
                if set(baseline) != {hwnd} or not win32gui.IsWindowEnabled(hwnd):
                    raise RuntimeError(f"Unexpected windows before New Task: {baseline}")
                clickNewTask(hwnd)
                waitForDraft(hwnd)
                checkRunning(process, log)
                saveScreenshot(screenshots, "02-task-draft")
                print("PASS packaged New Task opens with Batch Add and Import File controls", flush=True)
                checkDesktopExit(job, process, log, hwnd, pipe, uiExe)
            except Exception:
                saveScreenshot(screenshots, "failure")
                if log.exists():
                    print(log.read_text(encoding="utf-8", errors="replace")[-6000:], file=sys.stderr)
                raise
            finally:
                try:
                    if win32event.WaitForSingleObject(process, 0) == win32event.WAIT_TIMEOUT:
                        subprocess.run([str(daemon), "--shutdown", *endpoint], cwd=stage, env=env,
                                       timeout=5, check=True)
                        win32event.WaitForSingleObject(process, 5000)
                except (OSError, subprocess.SubprocessError) as error:
                    print(f"Graceful daemon shutdown unavailable: {error}", file=sys.stderr)
                finally:
                    win32job.TerminateJobObject(job, 1)
                    deadline = time.monotonic() + 5
                    while win32job.QueryInformationJobObject(job, win32job.JobObjectBasicProcessIdList):
                        if time.monotonic() >= deadline:
                            raise RuntimeError("Packaged process tree did not exit after cleanup.")
                        time.sleep(0.05)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", type=Path, required=True, help="Extracted Setup directory")
    args = parser.parse_args()
    screenshots = os.environ.get("GHOST_UI_SCREENSHOTS")
    output = Path(screenshots).resolve() if screenshots else None
    if not ctypes.windll.user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4)):
        raise RuntimeError("Cannot enable per-monitor DPI awareness.")
    with tempfile.TemporaryDirectory(prefix="ghost-packaged-ui-") as profile:
        runSmoke(args.stage.resolve(), Path(profile), output)


if __name__ == "__main__":
    main()
