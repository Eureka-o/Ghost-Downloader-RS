"""Check packaged Windows Agent routing, host reuse and idle exit on hosted CI."""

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


HOST_SOURCE = r"""
use std::{env, process::{self, Command}};

fn main() {
    // Let the parent attach this process to the test job before spawning a child.
    let mut ready = [0];
    std::io::Read::read_exact(&mut std::io::stdin(), &mut ready).unwrap();
    let mut args = env::args_os().skip(1);
    let code = Command::new(args.next().expect("missing program"))
        .args(args)
        .status()
        .expect("could not run child")
        .code()
        .unwrap_or(1);
    process::exit(code);
}
"""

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

IDLE_SECONDS = 60
LIVE_SECONDS = IDLE_SECONDS + 4
EXIT_LIMIT = IDLE_SECONDS + 8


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
        # The worker waits for stdin before starting any app process.
        try:
            self.checked(self.assign(self.job, int(process._handle)))
        except OSError:
            process.kill()
            process.wait(timeout=3)
            raise

    def pipePid(self, name):
        try:
            # GENERIC_READ | GENERIC_WRITE, OPEN_EXISTING, SECURITY_SQOS_PRESENT |
            # SECURITY_IDENTIFICATION. Close immediately without sending an IPC frame.
            pipe = self.api.CreateFile(name, 0xC0000000, 0, self.api.NULL, 3, 0x110000, self.api.NULL)
        except OSError as error:
            if error.winerror in (2, 231):  # Missing or all instances busy.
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
        # SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION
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
    def __init__(self, windows, stack, exe, env, root, host=None):
        command = [sys.executable, "-I", "-B", "-X", "utf8", "-c", CLI_WORKER]
        if host is not None:
            command.insert(0, host)
        self.process = subprocess.Popen(command, cwd=root, env=env, stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, text=True, encoding="utf-8")
        stack.callback(self.process.stdout.close)
        stack.callback(self.process.stdin.close)
        windows.addProcess(self.process)
        if host is not None:
            self.process.stdin.write("!")
            self.process.stdin.flush()
        self.exe = exe
        self.replies = queue.Queue()
        threading.Thread(target=self.readReplies, daemon=True).start()
        # Rust's buffered stdin can read ahead. Do not send the first JSON
        # command until the Python worker itself has taken over the pipe.
        require(self.replies.get(timeout=8) == "ready\n", "CLI worker did not start")

    def readReplies(self):
        with self.process.stdout as stream:
            for line in stream:
                self.replies.put(line)
        self.replies.put(None)

    def send(self, *args, env=None):
        self.process.stdin.write(json.dumps([[str(self.exe), *map(str, args)], env or {}]) + "\n")
        self.process.stdin.flush()

    def invoke(self, deadline, *args, env=None, usageError=False):
        self.send(*args, env=env)
        return self.receive(deadline, *args, usageError=usageError)

    def receive(self, deadline, *args, usageError=False):
        try:
            line = self.replies.get(timeout=remaining(deadline))
        except queue.Empty as error:
            raise RuntimeError(f"CLI timed out: {args}") from error
        require(line is not None, f"CLI worker exited while handling {args}")
        code, out, err = json.loads(line)
        require(code == (2 if usageError else 0) and len(out.splitlines()) == 1,
                f"{args}: exit {code}, stdout={out!r}, stderr={err!r}")
        reply = json.loads(out)
        if usageError:
            require(reply["error"]["code"] == "usage", f"{args}: {reply}")
            return
        return reply["result"]

    def close(self, deadline):
        self.process.stdin.close()
        require(self.process.wait(timeout=remaining(deadline)) == 0, "codex.exe failed to exit")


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


def checkAgentStatus(client, deadline, policy, idleSeconds):
    status = client.invoke(deadline, "agent-status")
    require(status["running"] is True and status["defaultMode"] == "agent" and status["policy"] == policy
            and status["idleSeconds"] == idleSeconds and status["busy"] is False
            and status["hostDetected"] is True, f"Unexpected Agent status: {status}")
    if idleSeconds is not None:
        seconds = status["remainingSeconds"]
        require(type(seconds) is int and 0 <= seconds <= idleSeconds,
                f"Unexpected Agent countdown: {status}")
    return status


def checkAgentStopped(client, deadline, windows, pipe):
    for command in ("agent-status", "agent-release", "agent-status"):
        result = client.invoke(deadline, command)
        require(result["running"] is False and windows.pipePid(pipe) is None,
                f"{command} found or started an Agent: {result}")


def checkPolicies(exe, root, env, host, windows, streams, processes, pipe, url, folder, origin,
                  deadline):
    content = origin.content
    first = Client(windows, streams, exe, env, root, host)
    second = Client(windows, streams, exe, dict(env, GHOSTDL_AGENT_KEEPALIVE="session"),
                    root, host)
    checkAgentStopped(first, deadline, windows, pipe)

    download(first, deadline, url, folder, "auto-one.bin", content, cold=True)
    pid, agent = windows.openServer(pipe, deadline, processes)
    checkAgentStatus(first, deadline, "auto", 15)
    taskId = download(first, deadline, url, folder, "auto-two.bin", content)
    before = checkAgentStatus(first, deadline, "auto", 120)
    sampledAt = time.monotonic()
    require(not windows.hasExited(agent, 2.5), "Agent exited during its second auto hold")
    first.invoke(deadline, "tasks", "--no-start")
    first.invoke(deadline, "task", taskId, "--no-start")
    first.invoke(deadline, "wait", taskId, "--timeout", "5", "--no-start")
    after = checkAgentStatus(first, deadline, "auto", 120)
    elapsed = time.monotonic() - sampledAt
    decrease = before["remainingSeconds"] - after["remainingSeconds"]
    require(decrease >= max(1, int(elapsed) - 1),
            f"Read commands refreshed the auto countdown: {before} -> {after}")
    print(f"PASS auto PID {pid}: 15s then 120s, reads left the countdown decreasing", flush=True)

    for index in range(3, 6):
        download(first, deadline, url, folder, f"auto-{index}.bin", content)
    checkAgentStatus(first, deadline, "auto", 300)
    thread = {"CODEX_THREAD_ID": "chat-2"}
    first.invoke(deadline, "tasks", "--agent-keepalive", "session", "--no-start", env=thread)
    own = first.invoke(deadline, "agent-status", env=thread)
    require(own["policy"] == "session" and own["otherHolds"] == 1, f"Thread not isolated: {own}")
    override = dict(thread, GHOSTDL_AGENT_SESSION="script")
    other = first.invoke(deadline, "agent-release", env=override)
    require(other["policy"] == "exit" and other["otherHolds"] == 2,
            f"Script released another conversation: {other}")
    first.invoke(deadline, "agent-release", env=thread)
    require(checkAgentStatus(first, deadline, "auto", 300)["otherHolds"] == 0,
            "Conversation release leaked a hold")
    print("PASS auto reached 300s and thread IDs isolated holds inside one host", flush=True)

    download(first, deadline, url, folder, "session-one.bin", content,
             "--agent-keepalive", "session")
    taskId = download(second, deadline, url, folder, "session-two.bin", content)
    checkAgentStatus(first, deadline, "session", None)
    checkAgentStatus(second, deadline, "session", None)
    first.invoke(deadline, "agent-release")
    first.invoke(deadline, "tasks", "--no-start")
    first.invoke(deadline, "task", taskId, "--no-start")
    first.invoke(deadline, "wait", taskId, "--timeout", "5", "--no-start")
    released = first.invoke(deadline, "agent-status")
    require(released["running"] is True and released["policy"] == "exit",
            f"First host still holds an Agent policy: {released}")
    checkAgentStatus(second, deadline, "session", None)
    require(not windows.hasExited(agent) and windows.pipePid(pipe) == pid,
            "Releasing the first host interrupted the second host's Agent")
    second.invoke(deadline, "agent-release")
    exitDeadline = min(deadline, time.monotonic() + 6)
    require(windows.hasExited(agent, remaining(exitDeadline))
            and windows.api.GetExitCodeProcess(agent) == 0,
            f"Agent PID {pid} did not exit cleanly after both hosts released")
    checkAgentStopped(second, deadline, windows, pipe)
    print(f"PASS releasing one session preserved the other; PID {pid} exited after both releases",
          flush=True)

    shortSeconds = 8
    download(second, deadline, url, folder, "timed.bin", content,
             "--agent-keepalive", str(shortSeconds), cold=True)
    checkedAt = time.monotonic()
    pid, agent = windows.openServer(pipe, deadline, processes)
    checkAgentStatus(second, deadline, str(shortSeconds), shortSeconds)
    # Sample late enough that renewal would outlast the original deadline,
    # then wait on the process to avoid an IPC call racing with shutdown.
    exitDeadline = min(deadline, checkedAt + shortSeconds + 3)
    for offset in (2.5, 5):
        wait = max(0, checkedAt + offset - time.monotonic())
        require(not windows.hasExited(agent, min(wait, remaining(exitDeadline))),
                f"Agent PID {pid} exited before its short hold elapsed")
        checkAgentStatus(second, exitDeadline, str(shortSeconds), shortSeconds)
    require(windows.hasExited(agent, remaining(exitDeadline))
            and windows.api.GetExitCodeProcess(agent) == 0,
            f"Agent PID {pid} did not exit cleanly after repeated status queries")
    checkAgentStopped(second, deadline, windows, pipe)
    print(f"PASS explicit {shortSeconds}s overrode session env; PID {pid} exited on schedule after status polls",
          flush=True)
    # An explicit release must neither cancel a running transfer nor re-arm
    # the timer on completion. Keep the verified host alive throughout.
    origin.resume.clear()
    target = folder / "after-release.bin"
    try:
        task, = first.invoke(deadline, "add", url.replace("agent.bin", "resume.bin"),
                             "-o", folder, "--name", target.name, "--agent-keepalive", "session")
        pid, agent = windows.openServer(pipe, deadline, processes)
        taskId = task["taskId"]
        while True:
            state = first.invoke(deadline, "task", taskId, "--no-start")
            if state["status"] == "running" and 0 < state["progress"] < 100:
                break
            time.sleep(min(0.05, remaining(deadline)))
        first.invoke(deadline, "pause", taskId, "--no-start")
        while first.invoke(deadline, "task", taskId, "--no-start")["status"] != "paused":
            time.sleep(min(0.05, remaining(deadline)))
        first.invoke(deadline, "start", *([taskId] * 5), "--agent-keepalive", "auto", "--no-start")
        status = first.invoke(deadline, "agent-status")
        require(status["policy"] == "auto" and status["idleSeconds"] == 15,
                f"Repeated IDs inflated successful resume count: {status}")
        status = first.invoke(deadline, "agent-release")
        require(status["busy"] and status["remainingSeconds"] is None and status["policy"] == "exit",
                f"Active task missing from release status: {status}")
        require(not windows.hasExited(agent, 1), "Agent release interrupted work")
    finally:
        origin.resume.set()
    require(windows.hasExited(agent, min(8, remaining(deadline)))
            and windows.api.GetExitCodeProcess(agent) == 0 and target.read_bytes() == content,
            "Agent failed to finish and exit after releasing active work")
    checkAgentStopped(first, deadline, windows, pipe)
    for _ in range(3):
        done, = first.invoke(deadline, "wait", taskId, "--timeout", "5", "--agent-keepalive", "exit")
        require(done["status"] == "completed", "A quick restart lost the completed task")
    print("PASS one actual resume, release during transfer and repeated final waits", flush=True)
    first.close(deadline)
    second.close(deadline)


def checkInstances(first, second, deadline, windows, processes, agentPipe, agentData, folder, origin, exe, env):
    firstName = "A"
    secondName = "B" + "2" * 28 + "-Z_"
    firstEndpoint = ("--instance", firstName)
    secondEndpoint = ("--instance", secondName)
    firstPipe = agentPipe + ".Instance." + firstName.lower()
    secondPipe = agentPipe + ".Instance." + secondName.lower()

    for name in ("", "-leading", "_leading", "A" * 33, "é", "../escape", r"a\b", "a.b", "a b"):
        first.invoke(deadline, "agent-status", "--instance", name, usageError=True)
    for option, value in (("--pipe", firstPipe), ("--data-dir", agentData)):
        first.invoke(deadline, "tasks", "--no-start", *firstEndpoint, option, value, usageError=True)
    first.invoke(deadline, "wait", "unused", "--no-start", *firstEndpoint, "--no-proxy",
                 usageError=True)

    shared = folder / "instances"
    shared.mkdir()
    config = (agentData / "config.json").read_bytes()
    profiles = [agentData / "instances" / f"profile-{name.lower()}" for name in (firstName, secondName)]
    for profile in profiles:
        profile.mkdir(parents=True)
        (profile / "config.json").write_bytes(config)
    # Only the second add requests direct routing. Any accidental use of its
    # configured HTTP proxy during inspection or download will fail.
    blocked = {"mode": "custom", "customUrl": "http://127.0.0.1:1"}
    (profiles[1] / "config.json").write_text(json.dumps({**json.loads(config), "proxy": blocked}),
                                            encoding="utf-8")

    base = f"http://127.0.0.1:{origin.server_port}"
    add = ("-o", shared, "--name", "same.bin", "--conflict", "keep", "--agent-keepalive", "120")
    firstAdd = ("add", base + "/resume.bin", *add, *firstEndpoint)
    secondAdd = ("add", base + "/archive.zip", *add, *secondEndpoint, "--no-proxy")
    require(windows.pipePid(firstPipe) is None and windows.pipePid(secondPipe) is None,
            "Expected both named Agent pipes to be cold")
    origin.resume.clear()
    try:
        first.send(*firstAdd)
        second.send(*secondAdd)
        firstTask, = first.receive(deadline, *firstAdd)
        secondTask, = second.receive(deadline, *secondAdd)
    finally:
        origin.resume.set()
    firstId, secondId = firstTask["taskId"], secondTask["taskId"]
    require(firstId != secondId, f"Named Agents share task ID {firstId}")
    firstPid, firstAgent = windows.openServer(firstPipe, deadline, processes)
    secondPid, secondAgent = windows.openServer(secondPipe, deadline, processes)
    require(firstPid != secondPid and windows.pipePid(agentPipe) is None,
            f"Named Agents did not start independently: {firstPid}, {secondPid}")

    targets = []
    for client, name, pipe, pid, taskId, content in (
        (first, firstName, firstPipe, firstPid, firstId, origin.content),
        (second, secondName, secondPipe, secondPid, secondId, origin.zipContent),
    ):
        for spelling in (name, name.lower()):
            endpoint = ("--instance", spelling)
            status = client.invoke(deadline, "agent-status", *endpoint)
            require(status["running"] is True and status["instance"] == name.lower()
                    and status["defaultMode"] == "agent", f"Unexpected named Agent status: {status}")
            checkTasks(client, deadline, {taskId}, *endpoint)
            require(windows.pipePid(pipe) == pid, f"Instance {spelling} stopped using PID {pid}")
        done, = client.invoke(deadline, "wait", taskId, "--timeout", "12", "--no-start",
                              "--instance", name)
        target = Path(done["outputFolder"]) / done["name"]
        require(done["taskId"] == taskId and done["status"] == "completed" and not done["error"],
                f"Unexpected named Agent completion: {done}")
        targets.append((target, content))
    names = {target.name for target, _ in targets}
    actual = {path.name for path in shared.iterdir()}
    require(len(names) == 2 and "same.bin" in names and actual == names,
            f"Concurrent keep downloads did not leave two separate files: {actual}")
    for target, content in targets:
        require(target.parent.samefile(shared) and target.read_bytes() == content,
                f"Wrong output for named Agent: {target}")

    # Reuse the same task and processes to exercise the packaged MCP entry.
    calls = [
        ("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": {"name": "workflow", "version": "1"}}),
        ("notifications/initialized", {}), ("tools/list", {}),
        ("tools/call", {"name": "ghost_agent_status", "arguments": {}}),
        ("tools/call", {"name": "ghost_wait", "arguments": {"instance": firstName, "task_id": firstId}}),
    ]
    messages = [dict(jsonrpc="2.0", method=method, params=params, **({} if i == 1 else {"id": i}))
                for i, (method, params) in enumerate(calls)]
    reply = subprocess.run([exe, "mcp"], env=env, check=True, capture_output=True, encoding="utf-8",
                           input="".join(json.dumps(msg) + "\n" for msg in messages),
                           timeout=min(12, remaining(deadline)))
    hello, tools, cold, warm = [json.loads(line)["result"] for line in reply.stdout.splitlines()]
    require(hello["protocolVersion"] == "2025-06-18" and len(tools["tools"]) == 6
            and not cold["structuredContent"]["result"]["running"] and windows.pipePid(agentPipe) is None
            and warm["structuredContent"]["result"][0]["taskId"] == firstId
            and windows.pipePid(firstPipe) == firstPid, "MCP did not reuse the CLI queue")
    require(json.loads((profiles[1] / "config.json").read_bytes())["proxy"]["mode"] == "custom",
            "A per-transfer direct override changed the saved proxy")
    print("PASS MCP stdio discovery, cold status, CLI queue reuse and per-transfer direct routing", flush=True)

    done, = first.invoke(deadline, "wait", firstId, "--timeout", "5", "--no-start",
                         "--agent-keepalive", "exit", *firstEndpoint)
    require(done["taskId"] == firstId and done["status"] == "completed" and not done["error"],
            f"Unexpected final wait: {done}")
    require(windows.hasExited(firstAgent, min(6, remaining(deadline)))
            and windows.api.GetExitCodeProcess(firstAgent) == 0 and windows.pipePid(firstPipe) is None,
            f"Final wait did not stop named Agent PID {firstPid}")
    checkTasks(second, deadline, {secondId}, *secondEndpoint)
    require(not windows.hasExited(secondAgent) and windows.pipePid(secondPipe) == secondPid,
            f"Final wait interrupted the other named Agent PID {secondPid}")

    second.invoke(deadline, "agent-release", *secondEndpoint)
    require(windows.hasExited(secondAgent, min(6, remaining(deadline)))
            and windows.api.GetExitCodeProcess(secondAgent) == 0 and windows.pipePid(secondPipe) is None,
            f"Release did not stop named Agent PID {secondPid}")
    for profile, taskId in zip(profiles, (firstId, secondId)):
        records = {path.stem for path in (profile / "tasks").glob("*.json")}
        require(records == {taskId}, f"Unexpected persisted tasks in {profile}: {records}")
    print(f"PASS named Agent PIDs {firstPid} and {secondPid}: isolated queues, files and exit", flush=True)


def checkLifetime(exe, root, origin, started):
    url = f"http://127.0.0.1:{origin.server_port}/agent.bin"
    content = origin.content
    tag = "AgentSmoke" + uuid.uuid4().hex[:20]
    desktopPipe = rf"\\.\pipe\GhostDownloaderRS.Ipc.{tag}"
    agentPipe = desktopPipe + ".Agent"
    env = dict(os.environ, USERNAME=tag, LOCALAPPDATA=str(root / "local"),
               APPDATA=str(root / "roaming"), TEMP=str(root), TMP=str(root), TMPDIR=str(root))
    env.pop("GHOSTDL_MODE", None)
    env.pop("GHOSTDL_AGENT_KEEPALIVE", None)
    env.pop("GHOSTDL_AGENT_SESSION", None)
    env.pop("CODEX_THREAD_ID", None)
    desktopData = Path(env["LOCALAPPDATA"]) / "GhostDownloaderRS"
    agentData = desktopData / "Agent"
    folder = root / "downloads"
    for path in (agentData, Path(env["APPDATA"]), folder):
        path.mkdir(parents=True)
    config = {
        "schemaVersion": 2, "browser": {"enabled": False}, "autoExitIdle": False,
        "clipboardSuggestions": False, "notifyComplete": False, "notifyFailure": False,
        "updateChecks": False, "proxy": {"mode": "direct"}, "downloadFolder": str(folder),
    }
    # Agent policy is independent of desktop preferences. Use the new-install
    # idle default on desktop and a legacy opt-out on the headless instance.
    (agentData / "config.json").write_text(json.dumps(config), encoding="utf-8")
    del config["autoExitIdle"]
    (desktopData / "config.json").write_text(json.dumps(config), encoding="utf-8")

    setupDeadline = started + 50
    source = root / "host.rs"
    host = root / "codex.exe"
    source.write_text(HOST_SOURCE, encoding="utf-8")
    subprocess.run(["rustc", source, "-o", host], cwd=root, env=env, check=True,
                   stdin=subprocess.DEVNULL, timeout=remaining(setupDeadline))

    with ExitStack() as streams, ExitStack() as processes:
        windows = Windows(processes)
        ordinary = Client(windows, streams, exe, env, root)
        status = ordinary.invoke(setupDeadline, "agent-status")
        require(status["defaultMode"] == "desktop" and not status["hostDetected"]
                and not status["running"] and windows.pipePid(desktopPipe) is None,
                f"Ordinary script route or startup changed: {status}")
        desktopId = download(ordinary, setupDeadline, url, folder, "desktop.bin", content, cold=True)
        _, idleDesktop = windows.openServer(desktopPipe, setupDeadline, processes)
        idleStart = time.monotonic()
        require(not windows.hasExited(idleDesktop, 13), "Desktop cold start exited early")
        require(windows.hasExited(idleDesktop, 8) and windows.api.GetExitCodeProcess(idleDesktop) == 0,
                "Desktop cold start did not exit cleanly after the download")
        print(f"PASS ordinary CLI backend exited after {time.monotonic() - idleStart:.1f}s", flush=True)

        launcher = Client(windows, streams, exe, env, root)
        launcher.send("--silent", "--no-auto-exit", "--no-tray")
        desktopPid, desktop = windows.openServer(desktopPipe, setupDeadline, processes)
        checkTasks(ordinary, setupDeadline, {desktopId})
        require(windows.pipePid(agentPipe) is None, "Ordinary CLI unexpectedly started Agent")

        sessionEnv = dict(env, GHOSTDL_AGENT_KEEPALIVE="session")
        first = Client(windows, streams, exe, sessionEnv, root, host)
        second = Client(windows, streams, exe, sessionEnv, root, host)
        desktopRpc = ordinary.invoke(setupDeadline, "rpc-status", "--no-start")
        require(first.invoke(setupDeadline, "rpc-status", "--no-start") == desktopRpc
                and windows.pipePid(agentPipe) is None, "RPC status used the wrong service")
        print("Both host workers ready, submitting Agent cold download", flush=True)
        firstId = download(first, setupDeadline, url, folder, "host-one.bin", content, cold=True)
        agentPid, agent = windows.openServer(agentPipe, setupDeadline, processes)
        require(agentPid != desktopPid, "Agent and desktop share a process")
        checkTasks(first, setupDeadline, {firstId})
        checkTasks(second, setupDeadline, {firstId})
        secondId = download(second, setupDeadline, url, folder, "host-two.bin", content)
        require(firstId != secondId, "Agent downloads share a task ID")
        agentIds = {firstId, secondId}
        checkTasks(first, setupDeadline, agentIds)
        checkTasks(second, setupDeadline, agentIds)
        checkTasks(ordinary, setupDeadline, {desktopId})
        checkTasks(first, setupDeadline, {desktopId}, "--pipe", desktopPipe)
        script = Client(windows, streams, exe, dict(env, GHOSTDL_MODE="agent"), root)
        checkTasks(script, setupDeadline, agentIds)
        status = script.invoke(setupDeadline, "agent-status")
        require(status["defaultMode"] == "agent" and not status["hostDetected"],
                f"Script override confused with a verified host: {status}")
        script.close(setupDeadline)
        manual = Client(windows, streams, exe, dict(env, GHOSTDL_MODE="desktop"), root, host)
        checkTasks(manual, setupDeadline, {desktopId})
        manual.close(setupDeadline)
        print("PASS explicit pipe, script mode overrides and desktop RPC status", flush=True)
        require(windows.pipePid(agentPipe) == agentPid and windows.pipePid(desktopPipe) == desktopPid,
                "A backend changed process during CLI reuse")
        require((desktopData / "tasks" / f"{desktopId}.json").is_file(), "Desktop task was not persisted")
        require(first.process.poll() is None and second.process.poll() is None,
                "Both codex.exe hosts must still be alive")
        print(f"PASS desktop PID {desktopPid}, Agent PID {agentPid}, two hosts and separate queues",
              flush=True)

        first.close(setupDeadline)
        require(not windows.hasExited(agent, LIVE_SECONDS),
                "Agent exited while the second codex.exe host was still alive")
        require(second.process.poll() is None, "Second codex.exe died during the 64-second barrier")
        print("PASS Agent survived 64 idle seconds with one registered host", flush=True)

        # Disconnect the final host while the server holds back the tail of the
        # file. No subsequent CLI call should be needed to finish or exit.
        deadline = time.monotonic() + 10
        item, = second.invoke(deadline, "add", url.replace("agent.bin", "resume.bin"),
                              "-o", folder, "--no-start")
        agentIds.add(item["taskId"])
        while True:
            task = second.invoke(deadline, "task", item["taskId"], "--no-start")
            if task["status"] == "running" and 0 < task["progress"] < 100:
                break
            time.sleep(min(0.1, remaining(deadline)))
        part = folder / f"resume.bin.{item['taskId']}.ghostdl.part"
        identity = fileIdentity(part)
        second.close(deadline)
        require(not windows.hasExited(agent, 6), "Last host exit interrupted an active transfer")
        origin.resume.set()
        target = folder / "resume.bin"
        deadline = time.monotonic() + 10
        while not target.exists():
            time.sleep(min(0.05, remaining(deadline)))
        closing = time.monotonic()
        require(fileIdentity(target) == identity and not part.exists() and target.read_bytes() == content,
                "Transfer did not finish in place after host exit")
        print("PASS Agent finished an in-flight download after its final host exited", flush=True)
        require(not windows.hasExited(agent, max(0, closing + IDLE_SECONDS - 1 - time.monotonic())),
                "Agent exit deadline started before transfer completion")
        require(windows.hasExited(agent, remaining(closing + EXIT_LIMIT)),
                "Agent did not exit within 68 seconds of transfer completion")
        elapsed = time.monotonic() - closing
        require(windows.api.GetExitCodeProcess(agent) == 0, "Agent did not exit normally")
        require(windows.pipePid(agentPipe) is None, "Agent pipe is still accepting connections")
        require(all((agentData / "tasks" / f"{taskId}.json").is_file() for taskId in agentIds),
                "Agent tasks were not persisted under GhostDownloaderRS/Agent")
        require(not windows.hasExited(desktop) and windows.pipePid(desktopPipe) == desktopPid,
                "Desktop backend did not survive Agent exit")
        checkTasks(ordinary, time.monotonic() + 8, {desktopId})
        print(f"PASS Agent exited normally after {elapsed:.1f}s; desktop still serves tasks",
              flush=True)

        deadline = started + 235
        checkPolicies(exe, root, env, host, windows, streams, processes, agentPipe, url,
                      folder, origin, deadline)
        peer = Client(windows, streams, exe, env, root)
        checkInstances(ordinary, peer, deadline, windows, processes, agentPipe, agentData, folder, origin, exe, env)
        peer.close(deadline)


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
