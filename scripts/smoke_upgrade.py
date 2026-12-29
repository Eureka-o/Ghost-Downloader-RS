"""Exercise a real per-user upgrade on a disposable GitHub-hosted Windows runner."""

import argparse
import ctypes
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


KEY = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\GhostDownloaderRS"
EXE = "Ghost-Downloader-RS.exe"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(path):
    sha = hashlib.sha256()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1024 * 1024), b""):
            sha.update(block)
    return sha.hexdigest()


def registration():
    import winreg

    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, KEY, 0,
                            winreg.KEY_READ | winreg.KEY_WOW64_64KEY) as key:
            values = {}
            for index in range(winreg.QueryInfoKey(key)[1]):
                name, value, kind = winreg.EnumValue(key, index)
                values[name] = (value, kind)
            return values
    except FileNotFoundError:
        return None


def value(record, name):
    require(record is not None and name in record, f"missing registry value: {name}")
    return record[name][0]


def waitFor(predicate, description, timeout=60):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.2)
    raise RuntimeError(f"timed out waiting for {description}")


def waitPipe(pipe, process):
    def ready():
        require(process.poll() is None, f"daemon exited early: {process.returncode}")
        return bool(ctypes.windll.kernel32.WaitNamedPipeW(pipe, 100))

    waitFor(ready, f"daemon pipe {pipe}")


def runInstaller(executable, *arguments, expected=0):
    print(f"Running {executable.name} {' '.join(arguments)}", flush=True)
    # NSIS consumes the unquoted remainder after /D=, even with spaces.
    command = subprocess.list2cmdline([str(executable)]) + " " + " ".join(arguments)
    result = subprocess.run(command, executable=str(executable), timeout=80, check=False)
    require(result.returncode == expected, f"{executable.name} returned {result.returncode}, expected {expected}")


def upgradeWithOpenWindow(setup, install, agent=None):
    # Keep a handle to the exact old UI process throughout the upgrade.
    import win32api
    import win32con
    import win32event
    import win32gui
    import win32process

    def findWindow():
        pids = set()

        def collect(hwnd, _):
            if win32gui.IsWindowVisible(hwnd) and win32gui.GetWindowText(hwnd) == "Ghost Downloader RS":
                pids.add(win32process.GetWindowThreadProcessId(hwnd)[1])
            return True

        win32gui.EnumWindows(collect, None)
        for pid in pids:
            handle = win32api.OpenProcess(win32con.PROCESS_QUERY_INFORMATION |
                                          win32con.PROCESS_VM_READ | win32con.SYNCHRONIZE, False, pid)
            if Path(win32process.GetModuleFileNameEx(handle, 0)).resolve() == install / "Ghost-Downloader-UI.exe":
                return handle
            handle.Close()
        return None

    handle = waitFor(findWindow, "installed UI window", timeout=40)
    try:
        if agent is not None:
            require(agent.poll() is None, "old Agent exited before upgrade")
        runInstaller(setup, "/S")
        require(win32event.WaitForSingleObject(handle, 0) == win32event.WAIT_OBJECT_0,
                "old UI process is still running")
    finally:
        handle.Close()
    print("PASS installer closed the open window of the previous installation", flush=True)


def checkPayload(stage, install):
    files = [path for path in stage.rglob("*") if path.is_file()]
    require(files, "stage contains no files")
    for source in files:
        target = install / source.relative_to(stage)
        require(target.is_file() and digest(source) == digest(target),
                f"payload mismatch: {source.relative_to(stage)}")
    print(f"Verified {len(files)} payload files", flush=True)


def checkRegistration(install, version):
    record = registration()
    require(Path(value(record, "InstallLocation")).resolve() == install.resolve(),
            "registered installation directory changed")
    require(value(record, "DisplayVersion") == version, "registered version mismatch")
    require(digest(install / "Uninstall.exe").lower() ==
            str(value(record, "UninstallerSHA256")).lower(), "uninstaller hash mismatch")
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--previous", type=Path, required=True)
    parser.add_argument("--old-version", required=True)
    parser.add_argument("--setup", type=Path, required=True)
    parser.add_argument("--stage", type=Path, required=True)
    parser.add_argument("--version", required=True)
    args = parser.parse_args()

    require(os.name == "nt" and os.environ.get("GITHUB_ACTIONS") == "true" and
            os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted" and
            os.environ.get("RUNNER_OS") == "Windows", "requires a GitHub-hosted Windows runner")
    runnerTemp = Path(os.environ.get("RUNNER_TEMP", "")).resolve()
    require(os.environ.get("RUNNER_TEMP") and runnerTemp.is_dir() and
            runnerTemp != Path(runnerTemp.anchor), "RUNNER_TEMP must be an existing non-root directory")
    previous, setup, stage = (args.previous.resolve(), args.setup.resolve(), args.stage.resolve())
    require(previous.is_file() and setup.is_file() and stage.is_dir(), "invalid installer or stage path")
    require((stage / EXE).is_file(), "stage daemon missing")
    require(registration() is None, "existing HKCU installation record; refusing to run")

    root = Path(tempfile.mkdtemp(prefix="ghost-upgrade-", dir=runnerTemp))
    install = root / "Install With Spaces"
    oldData = root / "old data"
    otherData = root / "other data"
    agentLocal = root / "agent-local"
    agentData = agentLocal / "GhostDownloaderRS" / "Agent"
    repairAgentData = agentData / "instances" / "profile-repair"
    oldData.mkdir()
    otherData.mkdir()
    old = other = agent = repairAgent = None
    otherPipe = rf"\\.\pipe\GhostDownloaderRS.UpgradeSmoke.{uuid.uuid4().hex}"
    user = os.environ.get("USERNAME", os.environ.get("USER", "user"))
    tag = "".join(c if c.isascii() and c.isalnum() else "_" for c in user)[:32] or "user"
    defaultPipe = rf"\\.\pipe\GhostDownloaderRS.Ipc.{tag}"
    agentPipe = defaultPipe + ".Agent"
    repairAgentPipe = agentPipe + ".Instance.repair"
    try:
        runInstaller(previous, "/S", f"/D={install}")
        record = registration()
        require(Path(value(record, "InstallLocation")).resolve() == install.resolve(),
                "previous installer did not register requested path")
        require(str(value(record, "DisplayVersion")).lstrip("v") == args.old_version,
                "unexpected previous installer version")
        require((install / EXE).is_file(), "previous daemon missing")
        markers = {"user download.part": b"partial download\x00data",
                   "user download.ghd": b"saved progress\x00data",
                   "user-config-marker.json": b'{"userOwned":true}\n'}
        for name, content in markers.items():
            (install / name).write_bytes(content)

        # The installer must leave an unrelated or modified file alone.
        notice = install / "THIRD-PARTY-NOTICES.txt"
        original = notice.read_bytes()
        notice.write_bytes(b"not part of the original payload")
        runInstaller(setup, "/S", expected=2)
        require(notice.read_bytes() == b"not part of the original payload" and registration() == record,
                "upgrade overwrote an unverified file or damaged registration")
        notice.write_bytes(original)
        print("PASS changed payload rejected without overwriting user data", flush=True)

        other = subprocess.Popen([str(stage / EXE), "--silent", "--no-tray", "--pipe", otherPipe,
                                  "--data-dir", str(otherData)])
        waitPipe(otherPipe, other)

        if args.old_version == "0.2.3":
            from smoke_recovery import runRecovery
            runRecovery(install / EXE, defaultPipe, upgrade=lambda: runInstaller(setup, "/S"))
        else:
            if args.old_version in {"0.2.4", "0.2.5"}:
                agentData.mkdir(parents=True)
                (agentData / "config.json").write_text('{"autoExitIdle":false}', encoding="utf-8")
                for folder in (oldData, agentData):
                    for name, content in markers.items():
                        (folder / name).write_bytes(content)
                agent = subprocess.Popen([str(install / EXE), "--agent-daemon"],
                                         env=dict(os.environ, LOCALAPPDATA=str(agentLocal)))
                waitPipe(agentPipe, agent)
            old = subprocess.Popen([str(install / EXE), "--data-dir", str(oldData)])
            waitPipe(defaultPipe, old)
            upgradeWithOpenWindow(setup, install, agent)
            require(old.wait(timeout=60) == 0, "old daemon did not exit normally")
            if agent is not None:
                require(agent.wait(timeout=60) == 0, "old Agent did not exit normally")
                for folder in (oldData, agentData):
                    for name, content in markers.items():
                        require((folder / name).read_bytes() == content,
                                f"upgrade changed user file: {folder / name}")
                agent = None
                print("PASS upgrade gracefully closed old desktop and Agent; data retained", flush=True)
        require(other.poll() is None, "upgrade stopped the unrelated daemon")
        waitPipe(otherPipe, other)
        checkPayload(stage, install)
        checkRegistration(install, args.version)
        require(not list(install.glob("*.tmp")), "upgrade staging folder left behind")
        if args.old_version == "0.2.1":
            require(not (install / "ffi.dll").exists(), "obsolete DLL left behind")
        for name, content in markers.items():
            require((install / name).read_bytes() == content, f"user file changed: {name}")

        (install / "app" / "assets" / "logo.ico").unlink()
        if args.old_version == "0.2.3":
            repairAgentData.mkdir(parents=True, exist_ok=True)
            repairFolders = (oldData, agentData, repairAgentData, otherData)
            for folder in repairFolders:
                for name, content in markers.items():
                    (folder / name).write_bytes(content)

            old = subprocess.Popen([str(install / EXE), "--silent", "--no-tray", "--no-auto-exit",
                                    "--data-dir", str(oldData)])
            waitPipe(defaultPipe, old)
            agentEnv = dict(os.environ, LOCALAPPDATA=str(agentLocal))
            agent = subprocess.Popen([str(install / EXE), "--agent-daemon"], env=agentEnv)
            waitPipe(agentPipe, agent)
            repairAgent = subprocess.Popen([str(install / EXE), "--agent-daemon", "--instance", "repair"],
                                           env=agentEnv)
            waitPipe(repairAgentPipe, repairAgent)
            # Keep both Agents alive beyond the installer timeout so an idle exit cannot pass the repair check.
            for instanceArgs in ((), ("--instance", "repair")):
                subprocess.run([str(install / EXE), "tasks", "--no-start",
                                "--agent-keepalive", "300", *instanceArgs],
                               env=dict(agentEnv, GHOSTDL_MODE="agent"), timeout=15, check=True)
            repairProcesses = (("desktop daemon", old), ("default Agent", agent),
                               ("named Agent repair", repairAgent))
            for label, process in repairProcesses:
                require(process.poll() is None, f"{label} exited before repair")
        runInstaller(setup, "/S")
        if repairAgent is not None:
            for label, process in repairProcesses:
                require(process.wait(timeout=10) == 0, f"{label} did not exit normally during repair")
            for folder in repairFolders:
                for name, content in markers.items():
                    require((folder / name).read_bytes() == content,
                            f"repair changed user file: {folder / name}")
            print("PASS repair gracefully closed desktop and both Agents; data retained", flush=True)
        require(other.poll() is None, "reinstall stopped the unrelated daemon")
        waitPipe(otherPipe, other)
        checkPayload(stage, install)
        checkRegistration(install, args.version)
        for name, content in markers.items():
            require((install / name).read_bytes() == content, f"user file changed: {name}")

        runInstaller(install / "Uninstall.exe", "/S")
        waitFor(lambda: registration() is None, "uninstall registration removal")
        for name, content in markers.items():
            require((install / name).read_bytes() == content, f"uninstall changed user file: {name}")
        require(other.poll() is None, "uninstall stopped the unrelated daemon")
        print(f"PASS upgrade {args.old_version} -> {args.version}, graceful exit, second copy unaffected, "
              "repair and uninstall retained user files", flush=True)
    finally:
        for process, executable, pipe, data in ((old, install / EXE, defaultPipe, oldData),
                                                 (agent, install / EXE, agentPipe, agentData),
                                                 (repairAgent, install / EXE, repairAgentPipe, repairAgentData),
                                                 (other, stage / EXE, otherPipe, otherData)):
            if process is not None and process.poll() is None:
                try:
                    subprocess.run([str(executable), "--shutdown", "--pipe", pipe, "--data-dir", str(data)],
                                   timeout=15, check=False)
                    process.wait(timeout=15)
                except (OSError, subprocess.TimeoutExpired):
                    process.kill()
                    process.wait(timeout=15)
        print(f"Runner test files: {root}", flush=True)


if __name__ == "__main__":
    main()
