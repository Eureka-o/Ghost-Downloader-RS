"""Check unified desktop reuse, idle exit, named instances and MCP on Windows CI."""

import argparse
from contextlib import ExitStack
import ctypes
from ctypes import wintypes
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from smoke_transfers import Origin, fileIdentity


CLI_WORKER = r"""
import json
import os
import subprocess
import sys

print("ready", flush=True)
for line in sys.stdin:
    args, overrides = json.loads(line)
    proc = subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True,
                          env=dict(os.environ, **overrides))
    print(json.dumps([proc.returncode, proc.stdout.decode("utf-8"),
                      proc.stderr.decode("utf-8", "replace")]), flush=True)
"""


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def remaining(deadline):
    seconds = deadline - time.monotonic()
    require(seconds > 0, "Smoke test deadline expired")
    return seconds


class JobAccounting(ctypes.Structure):
    _fields_ = [
        ("times", ctypes.c_longlong * 4),
        ("pageFaults", wintypes.DWORD),
        ("totalProcesses", wintypes.DWORD),
        ("activeProcesses", wintypes.DWORD),
        ("terminatedProcesses", wintypes.DWORD),
    ]


class Windows:
    def __init__(self, stack):
        import _winapi

        self.api = _winapi
        dll = ctypes.WinDLL("kernel32", use_last_error=True)

        def bind(name, result, *args):
            function = getattr(dll, name)
            function.restype = result
            function.argtypes = args
            return function

        handle = wintypes.HANDLE
        dword = wintypes.DWORD
        boolean = wintypes.BOOL
        createJob = bind("CreateJobObjectW", handle, ctypes.c_void_p, wintypes.LPCWSTR)
        self.assign = bind("AssignProcessToJobObject", boolean, handle, handle)
        self.inJob = bind("IsProcessInJob", boolean, handle, handle, ctypes.POINTER(boolean))
        self.terminate = bind("TerminateJobObject", boolean, handle, wintypes.UINT)
        self.account = bind("QueryInformationJobObject", boolean, handle, ctypes.c_int,
                            ctypes.c_void_p, dword, ctypes.c_void_p)
        self.serverPid = bind("GetNamedPipeServerProcessId", boolean, handle, ctypes.POINTER(dword))
        self.job = self.checked(createJob(None, None))
        stack.callback(self.api.CloseHandle, self.job)
        stack.callback(self.stopJob)

    @staticmethod
    def checked(result):
        if not result:
            raise ctypes.WinError(ctypes.get_last_error())
        return result

    def stopJob(self):
        self.checked(self.terminate(self.job, 1))
        deadline = time.monotonic() + 3
        info = JobAccounting()
        while True:
            self.checked(self.account(self.job, 1, ctypes.byref(info), ctypes.sizeof(info), None))
            if not info.activeProcesses:
                return
            remaining(deadline)
            time.sleep(0.025)

    def addProcess(self, process):
        try:
            self.checked(self.assign(self.job, int(process._handle)))
        except OSError:
            process.kill()
            process.wait(timeout=3)
            raise

    def pipePid(self, name):
        try:
            pipe = self.api.CreateFile(name, 0xC0000000, 0, self.api.NULL, 3, 0x110000, self.api.NULL)
        except OSError as error:
            if error.winerror in (2, 231):
                return None
            raise
        try:
            pid = wintypes.DWORD()
            self.checked(self.serverPid(pipe, ctypes.byref(pid)))
            return pid.value
        finally:
            self.api.CloseHandle(pipe)

    def openServer(self, name, deadline, stack):
        while (pid := self.pipePid(name)) is None:
            time.sleep(min(0.05, remaining(deadline)))
        process = self.api.OpenProcess(0x101000, False, pid)
        stack.callback(self.api.CloseHandle, process)
        member = wintypes.BOOL()
        self.checked(self.inJob(process, self.job, ctypes.byref(member)))
        require(member.value, f"Unexpected process {pid} serving {name}")
        return pid, process

    def hasExited(self, process, seconds=0):
        result = self.api.WaitForSingleObject(process, max(0, round(seconds * 1000)))
        require(result in (0, 258), f"Unexpected process wait result: {result}")
        return result == 0


class Client:
    def __init__(self, windows, stack, exe, env, root):
        command = [sys.executable, "-I", "-B", "-X", "utf8", "-c", CLI_WORKER]
        self.process = subprocess.Popen(command, cwd=root, env=env, stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, text=True, encoding="utf-8")
        stack.callback(self.process.stdout.close)
        stack.callback(self.process.stdin.close)
        windows.addProcess(self.process)
        self.exe = exe
        self.replies = queue.Queue()
        threading.Thread(target=self.readReplies, daemon=True).start()
        require(self.replies.get(timeout=8) == "ready\n", "CLI worker did not start")

    def readReplies(self):
        with self.process.stdout as stream:
            for line in stream:
                self.replies.put(line)
        self.replies.put(None)

    def send(self, *args, env=None):
        self.process.stdin.write(json.dumps([[str(self.exe), *map(str, args)], env or {}]) + "\n")
        self.process.stdin.flush()

    def invoke(self, deadline, *args, env=None, code=0, error=None):
        self.send(*args, env=env)
        return self.receive(deadline, *args, code=code, error=error)

    def receive(self, deadline, *args, code=0, error=None):
        try:
            line = self.replies.get(timeout=remaining(deadline))
        except queue.Empty as exc:
            raise RuntimeError(f"CLI timed out: {args}") from exc
        require(line is not None, f"CLI worker exited while handling {args}")
        rc, out, err = json.loads(line)
        require(rc == code and len(out.splitlines()) == 1,
                f"{args}: exit {rc}, stdout={out!r}, stderr={err!r}")
        reply = json.loads(out)
        if error:
            require(reply["error"]["code"] == error, f"{args}: {reply}")
            return None
        return reply["result"]

    def close(self, deadline):
        self.process.stdin.close()
        require(self.process.wait(timeout=remaining(deadline)) == 0, "CLI worker failed to exit")


def download(client, deadline, url, folder, name, content, *options, cold=False):
    endpoint = () if cold else ("--no-start",)
    added, = client.invoke(deadline, "add", url, "-o", folder, "--name", name, *options, *endpoint)
    taskId = added["taskId"]
    done, = client.invoke(deadline, "wait", taskId, "--timeout", "12", "--no-start")
    target = Path(done["outputFolder"]) / done["name"]
    require(done["taskId"] == taskId and done["status"] == "completed" and not done["error"],
            f"Unexpected completion: {done}")
    require(target.samefile(folder / name) and target.read_bytes() == content, f"Wrong output: {target}")
    return taskId


def checkTasks(client, deadline, expected, *endpoint):
    actual = {task["taskId"] for task in client.invoke(deadline, "tasks", "--no-start", *endpoint)}
    require(actual == expected, f"Unexpected task IDs: {actual}, expected {expected}")


def checkStopped(client, deadline, windows, pipe, *endpoint):
    for command in ("agent-status", "agent-release", "agent-status"):
        result = client.invoke(deadline, command, *endpoint)
        require(result["running"] is False and result["remainingSeconds"] == 0
                and windows.pipePid(pipe) is None, f"{command} found or started a backend: {result}")
    client.invoke(deadline, "tasks", "--no-start", *endpoint, code=1, error="daemon_unavailable")


def mcpCall(exe, env, deadline, calls):
    messages = [
        dict(jsonrpc="2.0", method=method, params=params, **({} if method.startswith("notifications/") else {"id": i}))
        for i, (method, params) in enumerate(calls)
    ]
    reply = subprocess.run([exe, "mcp"], env=env, check=True, capture_output=True, encoding="utf-8",
                           input="".join(json.dumps(msg) + "\n" for msg in messages),
                           timeout=min(15, remaining(deadline)))
    return [json.loads(line)["result"] for line in reply.stdout.splitlines()]


def checkInstances(first, second, deadline, windows, processes, agentPipe, agentData, folder, origin, exe, env):
    firstName = "A"
    secondName = "B" + "2" * 28 + "-Z_"
    firstEndpoint = ("--instance", firstName)
    secondEndpoint = ("--instance", secondName)
    firstPipe = agentPipe + ".Instance." + firstName.lower()
    secondPipe = agentPipe + ".Instance." + secondName.lower()

    for name in ("", "-leading", "_leading", "A" * 33, "é", "../escape", r"a\b", "a.b", "a b"):
        first.invoke(deadline, "agent-status", "--instance", name, code=2, error="usage")
    for option, value in (("--pipe", firstPipe), ("--data-dir", agentData)):
        first.invoke(deadline, "tasks", "--no-start", *firstEndpoint, option, value, code=2, error="usage")
    first.invoke(deadline, "wait", "unused", "--no-start", *firstEndpoint, "--no-proxy", code=2, error="usage")

    shared = folder / "instances"
    shared.mkdir()
    baseConfig = {
        "schemaVersion": 2, "browser": {"enabled": False}, "autoExitIdle": False,
        "clipboardSuggestions": False, "notifyComplete": False, "notifyFailure": False,
        "updateChecks": False, "proxy": {"mode": "direct"}, "downloadFolder": str(folder),
    }
    profiles = [agentData / "instances" / f"profile-{name.lower()}" for name in (firstName, secondName)]
    for profile in profiles:
        profile.mkdir(parents=True)
        (profile / "config.json").write_text(json.dumps(baseConfig), encoding="utf-8")
    blocked = {"mode": "custom", "customUrl": "http://127.0.0.1:1"}
    (profiles[1] / "config.json").write_text(json.dumps({**baseConfig, "proxy": blocked}), encoding="utf-8")

    base = f"http://127.0.0.1:{origin.server_port}"
    add = ("-o", shared, "--name", "same.bin", "--conflict", "keep", "--agent-keepalive", "120")
    firstAdd = ("add", base + "/resume.bin", *add, *firstEndpoint)
    secondAdd = ("add", base + "/archive.zip", *add, *secondEndpoint, "--no-proxy")
    require(windows.pipePid(firstPipe) is None and windows.pipePid(secondPipe) is None,
            "Expected both named instance pipes to be cold")
    origin.resume.clear()
    try:
        first.send(*firstAdd)
        second.send(*secondAdd)
        firstTask, = first.receive(deadline, *firstAdd)
        secondTask, = second.receive(deadline, *secondAdd)
    finally:
        origin.resume.set()
    firstId, secondId = firstTask["taskId"], secondTask["taskId"]
    require(firstId != secondId, f"Named instances share task ID {firstId}")
    firstPid, firstAgent = windows.openServer(firstPipe, deadline, processes)
    secondPid, secondAgent = windows.openServer(secondPipe, deadline, processes)
    require(firstPid != secondPid and windows.pipePid(agentPipe) is None,
            f"Named instances did not start independently: {firstPid}, {secondPid}")

    targets = []
    for client, name, pipe, pid, taskId, content in (
        (first, firstName, firstPipe, firstPid, firstId, origin.content),
        (second, secondName, secondPipe, secondPid, secondId, origin.zipContent),
    ):
        for spelling in (name, name.lower()):
            endpoint = ("--instance", spelling)
            status = client.invoke(deadline, "agent-status", *endpoint)
            require(status["running"] is True and status["instance"] == name.lower()
                    and status["mode"] == "instance" and status["autoExitIdle"] is True,
                    f"Unexpected named instance status: {status}")
            checkTasks(client, deadline, {taskId}, *endpoint)
            require(windows.pipePid(pipe) == pid, f"Instance {spelling} stopped using PID {pid}")
        done, = client.invoke(deadline, "wait", taskId, "--timeout", "12", "--no-start",
                              "--instance", name)
        target = Path(done["outputFolder"]) / done["name"]
        require(done["taskId"] == taskId and done["status"] == "completed" and not done["error"],
                f"Unexpected named instance completion: {done}")
        targets.append((target, content))
    names = {target.name for target, _ in targets}
    actual = {path.name for path in shared.iterdir()}
    require(len(names) == 2 and "same.bin" in names and actual == names,
            f"Concurrent keep downloads did not leave two separate files: {actual}")
    for target, content in targets:
        require(target.parent.samefile(shared) and target.read_bytes() == content,
                f"Wrong output for named instance: {target}")

    # MCP reuses the running named instance and leaves saved proxy untouched.
    hello, tools, warm = mcpCall(exe, env, deadline, [
        ("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": {"name": "workflow", "version": "1"}}),
        ("notifications/initialized", {}),
        ("tools/list", {}),
        ("tools/call", {"name": "ghost_wait", "arguments": {"instance": firstName, "task_id": firstId}}),
    ])
    require(hello["protocolVersion"] == "2025-06-18" and len(tools["tools"]) == 6
            and warm["structuredContent"]["result"][0]["taskId"] == firstId
            and windows.pipePid(firstPipe) == firstPid and windows.pipePid(agentPipe) is None,
            "MCP did not reuse the named instance")
    require(json.loads((profiles[1] / "config.json").read_bytes())["proxy"]["mode"] == "custom",
            "A per-transfer direct override changed the saved proxy")

    done, = first.invoke(deadline, "wait", firstId, "--timeout", "5", "--no-start",
                         "--agent-keepalive", "exit", *firstEndpoint)
    require(done["taskId"] == firstId and done["status"] == "completed", f"Unexpected final wait: {done}")
    require(windows.hasExited(firstAgent, min(6, remaining(deadline)))
            and windows.api.GetExitCodeProcess(firstAgent) == 0 and windows.pipePid(firstPipe) is None,
            f"Final wait did not stop named instance PID {firstPid}")
    checkTasks(second, deadline, {secondId}, *secondEndpoint)
    require(not windows.hasExited(secondAgent) and windows.pipePid(secondPipe) == secondPid,
            f"Final wait interrupted the other named instance PID {secondPid}")

    second.invoke(deadline, "agent-release", *secondEndpoint)
    require(windows.hasExited(secondAgent, min(6, remaining(deadline)))
            and windows.api.GetExitCodeProcess(secondAgent) == 0 and windows.pipePid(secondPipe) is None,
            f"Release did not stop named instance PID {secondPid}")
    for profile, taskId in zip(profiles, (firstId, secondId)):
        records = {path.stem for path in (profile / "tasks").glob("*.json")}
        require(records == {taskId}, f"Unexpected persisted tasks in {profile}: {records}")
    print(f"PASS named instance PIDs {firstPid} and {secondPid}: isolated queues, proxy, MCP reuse and exit", flush=True)


def checkLifetime(exe, root, origin, started):
    url = f"http://127.0.0.1:{origin.server_port}/agent.bin"
    content = origin.content
    tag = "AgentSmoke" + uuid.uuid4().hex[:20]
    desktopPipe = rf"\\.\pipe\GhostDownloaderRS.Ipc.{tag}"
    agentPipe = desktopPipe + ".Agent"
    env = dict(os.environ, USERNAME=tag, LOCALAPPDATA=str(root / "local"),
               APPDATA=str(root / "roaming"), TEMP=str(root), TMP=str(root), TMPDIR=str(root))
    desktopData = Path(env["LOCALAPPDATA"]) / "GhostDownloaderRS"
    agentData = desktopData / "Agent"
    folder = root / "downloads"
    for path in (desktopData, agentData, Path(env["APPDATA"]), folder):
        path.mkdir(parents=True)
    desktopConfig = {
        "schemaVersion": 2, "browser": {"enabled": False}, "autoExitIdle": True,
        "idleExitSecs": 15, "clipboardSuggestions": False, "notifyComplete": False,
        "notifyFailure": False, "updateChecks": False, "proxy": {"mode": "direct"},
        "downloadFolder": str(folder),
    }
    (desktopData / "config.json").write_text(json.dumps(desktopConfig), encoding="utf-8")

    deadline = started + 120
    with ExitStack() as streams, ExitStack() as processes:
        windows = Windows(processes)
        cli = Client(windows, streams, exe, env, root)

        # 1. Cold status / release / --no-start never start a backend.
        checkStopped(cli, deadline, windows, desktopPipe)
        hello, tools, cold = mcpCall(exe, env, deadline, [
            ("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                            "clientInfo": {"name": "workflow", "version": "1"}}),
            ("notifications/initialized", {}),
            ("tools/list", {}),
            ("tools/call", {"name": "ghost_agent_status", "arguments": {}}),
        ])
        require(hello["protocolVersion"] == "2025-06-18" and len(tools["tools"]) == 6
                and not cold["structuredContent"]["result"]["running"]
                and windows.pipePid(desktopPipe) is None, "Cold MCP status started a backend")

        # 2. Cold CLI / MCP add starts desktop backend once, reuses PID, never spawns .Agent.
        desktopId = download(cli, deadline, url, folder, "desktop.bin", content, cold=True)
        desktopPid, desktop = windows.openServer(desktopPipe, deadline, processes)
        require(windows.pipePid(agentPipe) is None, "CLI spawned a legacy .Agent daemon")
        status = cli.invoke(deadline, "agent-status")
        require(status["running"] is True and status["mode"] == "desktop"
                and status["autoExitIdle"] is True and status["idleSeconds"] == 15
                and status["policy"] == "auto" and status["busy"] is False,
                f"Unexpected desktop status: {status}")

        _, mcpAdd, mcpStatus = mcpCall(exe, env, deadline, [
            ("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                            "clientInfo": {"name": "workflow", "version": "1"}}),
            ("notifications/initialized", {}),
            ("tools/call", {"name": "ghost_add", "arguments": {
                "url": url, "folder": str(folder), "name": "mcp.bin", "no_proxy": True,
            }}),
            ("tools/call", {"name": "ghost_agent_status", "arguments": {}}),
        ])
        mcpId = mcpAdd["structuredContent"]["result"][0]["taskId"]
        require(windows.pipePid(desktopPipe) == desktopPid and windows.pipePid(agentPipe) is None,
                "MCP did not reuse the running desktop backend")
        require(mcpStatus["structuredContent"]["result"]["running"] is True, f"Unexpected MCP status: {mcpStatus}")
        done, = cli.invoke(deadline, "wait", mcpId, "--timeout", "12", "--no-start")
        require(done["status"] == "completed" and (folder / "mcp.bin").read_bytes() == content,
                f"MCP download failed: {done}")
        checkTasks(cli, deadline, {desktopId, mcpId})
        print(f"PASS CLI & MCP reused desktop PID {desktopPid} with zero .Agent daemon", flush=True)

        # 3. agent-release during active transfer finishes the file and exits promptly.
        origin.resume.clear()
        try:
            task, = cli.invoke(deadline, "add", url.replace("agent.bin", "resume.bin"),
                               "-o", folder, "--name", "after-release.bin", "--no-start")
            activeId = task["taskId"]
            while True:
                state = cli.invoke(deadline, "task", activeId, "--no-start")
                if state["status"] == "running" and 0 < state["progress"] < 100:
                    break
                time.sleep(min(0.05, remaining(deadline)))
            partial = folder / f"after-release.bin.{activeId}.ghostdl.part"
            identity = fileIdentity(partial)
            released = cli.invoke(deadline, "agent-release")
            require(released["running"] is True and released["busy"] is True
                    and released["remainingSeconds"] is None and released["policy"] == "exit",
                    f"Unexpected busy release status: {released}")
            require(not windows.hasExited(desktop, 1), "agent-release interrupted an active transfer")
        finally:
            origin.resume.set()
        require(windows.hasExited(desktop, min(8, remaining(deadline)))
                and windows.api.GetExitCodeProcess(desktop) == 0
                and windows.pipePid(desktopPipe) is None,
                "Desktop daemon did not exit promptly after active transfer finished")
        target = folder / "after-release.bin"
        require(fileIdentity(target) == identity and target.read_bytes() == content,
                "Transfer did not finish in place after release")
        checkStopped(cli, deadline, windows, desktopPipe)
        print("PASS agent-release waited for active transfer then exited promptly", flush=True)

        # 4. autoExitIdle=false stays alive even after agent-release / --agent-keepalive exit.
        (desktopData / "config.json").write_text(
            json.dumps({**desktopConfig, "autoExitIdle": False, "idleExitSecs": 1}),
            encoding="utf-8",
        )
        launcher = Client(windows, streams, exe, env, root)
        launcher.send("--silent", "--no-tray")
        desktopPid, desktop = windows.openServer(desktopPipe, deadline, processes)
        status = cli.invoke(deadline, "agent-status")
        require(status["autoExitIdle"] is False and status["remainingSeconds"] is None
                and status["policy"] == "off", f"Unexpected opt-out status: {status}")
        cli.invoke(deadline, "agent-release")
        cli.invoke(deadline, "tasks", "--no-start", "--agent-keepalive", "exit")
        require(not windows.hasExited(desktop, 2) and windows.pipePid(desktopPipe) == desktopPid,
                "Release stopped a desktop daemon with autoExitIdle=false")
        print(f"PASS desktop PID {desktopPid} stayed alive with autoExitIdle=false", flush=True)

        # 5. Named instances stay isolated from desktop and exit on release.
        peer = Client(windows, streams, exe, env, root)
        checkInstances(cli, peer, deadline, windows, processes, agentPipe, agentData, folder, origin, exe, env)
        peer.close(deadline)
        require(not windows.hasExited(desktop) and windows.pipePid(desktopPipe) == desktopPid,
                "Named instance exit disturbed desktop daemon")
        cli.close(deadline)
        subprocess.run([exe, "--shutdown"], env=env, stdin=subprocess.DEVNULL, timeout=10, check=True)
        require(windows.hasExited(desktop, min(8, remaining(deadline)))
                and windows.api.GetExitCodeProcess(desktop) == 0,
                "Desktop daemon did not shut down cleanly")
        launcher.close(deadline)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    args = parser.parse_args()
    require(os.name == "nt" and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_OS") == "Windows"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
            and bool(os.environ.get("RUNNER_TEMP")),
            "Run only on a hosted Windows GitHub Actions runner")
    temp = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    expected = temp / "rs-portable-check" / "Ghost-Downloader-RS.exe"
    exe = args.exe.resolve(strict=True)
    require(exe == expected and exe.is_file(), f"Expected the extracted executable at {expected}")
    require(not (exe.parent / ".ghostdl-storage.json").exists(),
            "Expected an extraction without an activated storage profile")

    started = time.monotonic()
    with tempfile.TemporaryDirectory(dir=temp, prefix="ghost-agent-") as directory, Origin() as origin:
        server = threading.Thread(target=origin.serve_forever, daemon=True)
        server.start()
        try:
            checkLifetime(exe, Path(directory), origin, started)
        finally:
            origin.resume.set()
            origin.shutdown()
            server.join(timeout=1)


if __name__ == "__main__":
    main()
