"""Check the public CLI of the extracted Windows installer, using a disposable profile."""

import argparse
import faulthandler
import json
import os
from pathlib import Path
from statistics import median
import subprocess
import tempfile
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256

from smoke_transfers import Origin, fileIdentity


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def readAfterExit(stream):
    # A background child can keep stdout/stderr open after its parent exits.
    # A regular communicate() would then wait for the child indefinitely.
    import _winapi
    import msvcrt

    data = bytearray()
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        try:
            available, _ = _winapi.PeekNamedPipe(msvcrt.get_osfhandle(stream.fileno()), 0)
        except BrokenPipeError:
            return bytes(data).decode("utf-8"), True
        if available:
            data.extend(os.read(stream.fileno(), available))
        else:
            time.sleep(0.02)
    return bytes(data).decode("utf-8"), False


def measureCli(invoke, origin, folder):
    """Separate submission, publication and the first successful wait response."""
    samples = []
    url = f"http://127.0.0.1:{origin.server_port}/agent.bin"
    with ThreadPoolExecutor(max_workers=1) as worker:
        for index in range(3):
            target = folder / f"timing-{index}.bin"
            before = len(origin.snapshot())
            start = time.perf_counter()
            item, = invoke("add", url, "-o", folder, "--name", target.name, "--no-start")
            submitted = time.perf_counter()
            waiter = worker.submit(invoke, "wait", item["taskId"], "--timeout", "15", "--no-start")
            while not target.exists() and not waiter.done():
                time.sleep(0.002)
            visible = time.perf_counter()
            done, = waiter.result()
            finished = time.perf_counter()
            require(done["status"] == "completed" and target.read_bytes() == origin.content,
                    "CLI timing sample did not produce the expected file")
            requests = origin.snapshot()[before:]
            probes = sum(startByte == endByte for _, _, startByte, endByte, _ in requests)
            require(probes == 1, f"Expected a single range probe for a plain CLI add: {requests}")
            samples.append(((submitted - start) * 1000, (visible - start) * 1000,
                            (finished - start) * 1000, (finished - visible) * 1000, probes))
    values = [median(column) for column in zip(*samples)]
    print("CLI timing (8 MiB loopback, warm, median of 3): add %.1f ms, file seen %.1f ms, "
          "wait returned %.1f ms, wait lag %.1f ms, %d single-byte probes" % tuple(values), flush=True)


def checkCli(exe, root, origin):
    # Use the default CLI path, including its auto-start logic, with a unique
    # per-test pipe name and no access to any existing download history.
    env = dict(os.environ, USERNAME="CliTest" + uuid.uuid4().hex[:20],
               LOCALAPPDATA=str(root / "local"), APPDATA=str(root / "roaming"))
    profile = Path(env["LOCALAPPDATA"]) / "GhostDownloaderRS"
    folder = root / "Agent 下载 01"
    for path in (profile, Path(env["APPDATA"]), folder):
        path.mkdir(parents=True)
    config = {
        "schemaVersion": 2, "browser": {"enabled": False}, "notifyComplete": False,
        "notifyFailure": False, "updateChecks": False, "proxy": {"mode": "direct"},
        "downloadFolder": str(folder),
    }
    (profile / "config.json").write_text(json.dumps(config), encoding="utf-8")
    base = f"http://127.0.0.1:{origin.server_port}"
    url = base + "/agent.bin?case=cli&part=1"
    expected = sha256(origin.content).digest()

    def invoke(*args, code=0, error=None):
        proc = subprocess.run([exe, *args], env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, encoding="utf-8", timeout=30)
        require(proc.returncode == code and len(proc.stdout.splitlines()) == 1,
                f"{args[0]}: expected exit {code}, received {proc.returncode}: {proc.stdout!r} {proc.stderr!r}")
        reply = json.loads(proc.stdout)
        if error:
            require(reply["error"]["code"] == error, f"{args[0]}: {reply}")
            return None
        return reply["result"]

    def completed(taskId, *endpoint):
        task, = invoke("wait", taskId, "--timeout", "15", "--no-start", *endpoint)
        require(task["taskId"] == taskId and task["status"] == "completed" and not task["error"],
                f"Unexpected completion: {task}")
        target = Path(task["outputFolder"]) / task["name"]
        require(target.parent == folder and sha256(target.read_bytes()).digest() == expected,
                f"Wrong path or bytes: {target}")
        return target

    def shutdown(*endpoint):
        subprocess.run([exe, "--shutdown", *endpoint], env=env, stdin=subprocess.DEVNULL, timeout=10, check=True)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            proc = subprocess.run([exe, "tasks", "--no-start", *endpoint], env=env, capture_output=True, timeout=12)
            if proc.returncode == 1 and json.loads(proc.stdout)["error"]["code"] == "daemon_unavailable":
                return
            time.sleep(0.1)
        raise RuntimeError("CLI daemon did not shut down")

    for flag, expectedText in (("--version", "Ghost Downloader RS "), ("--help", "agent-status"), ("-h", "add")):
        probe = subprocess.run([exe, flag], env=env, stdin=subprocess.DEVNULL, capture_output=True,
                               encoding="utf-8", timeout=6, check=True)
        require(expectedText in probe.stdout, f"Missing CLI discovery output for {flag}")
    invoke("tasks", "--no-start", code=1, error="daemon_unavailable")
    print("PASS CLI --version, --help and -h exit without launching the desktop", flush=True)
    invoke("wait", "missing", "--timeout", "0", code=2, error="usage")
    invoke("add", url, "--name", "../unsafe.bin", code=2, error="usage")
    invoke("tasks", "--no-start", code=1, error="daemon_unavailable")
    print("PASS CLI missing daemon, invalid input and no-start exit codes", flush=True)
    openPipes = []
    try:
        # Two clients race to launch the default daemon. Both must see the same queue.
        def submit(index):
            args = [exe, "add", url, "--folder", folder, "--name", f"文件 {index}.bin",
                    "--conflict", "keep"]
            with subprocess.Popen(args, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, bufsize=0) as proc:
                try:
                    code = proc.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    raise
                print(f"Cold client {index} exited with {code}", flush=True)
                stdout, closedOut = readAfterExit(proc.stdout)
                stderr, closedErr = readAfterExit(proc.stderr)
                print(f"Cold client {index}: stdout EOF={closedOut}, stderr EOF={closedErr}, "
                      f"JSON={stdout.strip()!r}, stderr={stderr.strip()!r}", flush=True)
                if not (closedOut and closedErr):
                    openPipes.append(index)
                require(code == 0, f"Cold start failed: {stdout} {stderr}")
            item, = json.loads(stdout)["result"]
            return item["taskId"]

        with ThreadPoolExecutor(max_workers=2) as workers:
            ids = list(workers.map(submit, [1, 2]))
        results = invoke("wait", *ids, "--timeout", "15", "--no-start")
        require(len(set(ids)) == 2 and [t["taskId"] for t in results] == ids,
                f"Missing or reordered tasks: {results}")
        for index, taskId in enumerate(ids, start=1):
            require(completed(taskId) == folder / f"文件 {index}.bin", "Unexpected target name")
        require({t["taskId"] for t in invoke("tasks", "-s", "completed", "--no-start")} == set(ids),
                "Clients do not share one queue")
        print("PASS CLI concurrent cold start, multi-task wait, Unicode, query string and SHA-256", flush=True)
        measureCli(invoke, origin, folder)
        before = len(origin.snapshot())
        item, = invoke("add", base + "/stream.bin", "-o", folder, "--no-start")
        require(completed(item["taskId"]).name == "stream.bin", "Wrong sequential filename")
        plain = origin.snapshot()[before:]
        require(len(plain) == 1 and not plain[0][-1], f"Repeated a full 200 response: {plain}")
        before = len(origin.snapshot())
        item, = invoke("add", base + "/agent.bin", "-o", folder, "--name", "custom-headers.bin",
                       "-H", "X-Fixture: explicit", "--no-start")
        completed(item["taskId"])
        custom = origin.snapshot()[before:]
        require(sum(start == end for _, _, start, end, _ in custom) == 2,
                f"Unexpected probe reuse with custom headers: {custom}")
        print("PASS CLI direct probe reuse, a single full 200 and separate custom-header inspection", flush=True)
        longName = "资料🎉" * 100 + ".tar.gz"
        item, = invoke("add", url, "--folder", folder, "--name", longName, "--conflict", "keep")
        shortened = completed(item["taskId"])
        require(shortened.name.endswith(".tar.gz") and len(shortened.name.encode("utf-16-le")) <= 360,
                f"Invalid long download name: {shortened.name}")
        print("PASS CLI long Unicode filename preserved .tar.gz and file bytes", flush=True)

        # Check the same PowerShell piping pattern that a Windows agent uses.
        script = r"""
        $ErrorActionPreference = 'Stop'
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        $added = & $env:TEST_EXE add $env:TEST_URL --folder $env:TEST_DIR --name '保留 原件.bin' --conflict keep | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0 -or !$added.result[0].taskId) { throw 'Could not add download' }
        $done = & $env:TEST_EXE wait $added.result[0].taskId --timeout 15 --no-start | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0 -or $done.result[0].status -ne 'completed') { throw 'Download incomplete' }
        $file = Join-Path $done.result[0].outputFolder $done.result[0].name
        (Get-Item -LiteralPath $file -ErrorAction Stop).FullName
        """
        previous = folder / "保留 原件.bin"
        previous.write_bytes(b"existing data")
        ps = subprocess.run(["pwsh", "-NoProfile", "-NonInteractive", "-Command", script],
                            env=dict(env, TEST_EXE=str(exe), TEST_DIR=str(folder), TEST_URL=url),
                            stdin=subprocess.DEVNULL, capture_output=True, timeout=30, encoding="utf-8")
        require(ps.returncode == 0, f"PowerShell CLI failed: {ps.stdout} {ps.stderr}")
        renamed = Path(ps.stdout.strip())
        print(f"PowerShell target: {renamed!r}, requested folder: {folder!r}, "
              f"files: {[(p.name, p.stat().st_size) for p in folder.glob('*.bin')]}", flush=True)
        require(previous.read_bytes() == b"existing data", "Original file was changed")
        require(renamed.is_file() and renamed.parent.samefile(folder), "Wrong PowerShell output path")
        require(not renamed.samefile(previous), "Existing path returned instead of a new file")
        require(sha256(renamed.read_bytes()).digest() == expected, "Wrong content in the new file")
        print("PASS CLI PowerShell JSON, keep both files and resolve the final path", flush=True)

        item, = invoke("add", base + "/resume.bin", "-o", folder, "--no-start")
        taskId = item["taskId"]
        invoke("wait", taskId, "--timeout", "1", "--no-start", code=1, error="waitTimeout")
        status = invoke("task", taskId, "--no-start")
        require(status["status"] == "running" and 0 < status["progress"] < 100,
                f"Wait timeout did not leave a live transfer: {status}")
        invoke("pause", taskId, "--no-start")
        paused, = invoke("wait", taskId, "--timeout", "10", "--no-start", code=1)
        require(paused["status"] == "paused", f"Expected paused: {paused}")
        partial = folder / f"resume.bin.{taskId}.ghostdl.part"
        identity = fileIdentity(partial)
        origin.resume.set()
        invoke("start", taskId, "--no-start")
        target = completed(taskId)
        require(fileIdentity(target) == identity and not partial.exists(), "Expected in-place rename")
        invoke("remove", taskId, "--no-start")
        invoke("task", taskId, "--no-start", code=1, error="taskNotFound")
        require(target.is_file(), "Removing the task record removed the download")
        print("PASS CLI timeout, pause, resume, same NTFS file and record-only removal", flush=True)

        good, bad = invoke("add", base + "/fallback.bin", base + "/missing.bin",
                           "-o", folder, "--no-start", code=1)
        require(good["inputIndex"] == 0 and bad["inputIndex"] == 1
                and bad["error"]["code"] == "parseFailed", f"Wrong partial result: {good}, {bad}")
        completed(good["taskId"])
        require(not (folder / "missing.bin").exists(), "404 published a file")
        print("PASS CLI mixed batch returns exit 1 with usable task ID and separate HTTP 404 error", flush=True)

        item, = invoke("add", base + "/expired.bin", "-o", folder, "--no-start")
        failed, = invoke("wait", item["taskId"], "--timeout", "15", "--no-start", code=1)
        require(failed["status"] == "failed" and failed["error"]["code"] == "downloadFailed"
                and not (folder / "expired.bin").exists(), f"Bad transfer reported success: {failed}")
        print("PASS CLI link expires after submission, wait returns failure without publishing", flush=True)

        archive = base + "/archive.zip"
        info = invoke("probe", archive, "--archive", "--no-start")
        name = "nested/selected.txt"
        index = next(entry["index"] for entry in info["files"] if entry["path"] == name)
        item, = invoke("add", archive, "--archive", "--select", str(index), "-o", folder, "--no-start")
        done, = invoke("wait", item["taskId"], "--timeout", "15", "--no-start")
        require(Path(done["outputFolder"]) / done["name"] == folder / name
                and (folder / name).read_bytes() == origin.zipFiles[name]
                and not (folder / "nested/unselected.txt").exists(), "Incorrect ZIP output")
        print("PASS CLI probe and selective ZIP download", flush=True)
        require(not openPipes, f"Cold CLI process exited but its pipes are still open: {openPipes}")

        # Repeat with ordinary subprocess.run(capture_output=True), this time
        # letting the CLI start a separate service with no tray or existing queue.
        isolated = root / "isolated"
        isolated.mkdir()
        (isolated / "config.json").write_text(json.dumps(config), encoding="utf-8")
        endpoint = ["--pipe", rf"\\.\pipe\GhostCli.{uuid.uuid4().hex}", "--data-dir", isolated]
        try:
            item, = invoke("add", url, "-o", folder, "--name", "isolated.bin", *endpoint)
            require(completed(item["taskId"], *endpoint) == folder / "isolated.bin",
                    "Cold service returned the wrong target")
            invoke("task", item["taskId"], "--no-start", code=1, error="taskNotFound")
            print("PASS CLI cold subprocess.run capture returns with the isolated service running", flush=True)
        finally:
            shutdown(*endpoint)
    finally:
        origin.resume.set()
        shutdown()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    exe = parser.parse_args().exe.resolve()
    require(os.name == "nt" and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
            and exe.is_file() and exe.parent == Path(os.environ["RUNNER_TEMP"]).resolve() / "rs-portable-check",
            "Run only against the extracted installer on a hosted Windows Actions runner")
    faulthandler.dump_traceback_later(45)
    with tempfile.TemporaryDirectory(prefix="ghost-cli-") as temp, Origin() as origin:
        server = threading.Thread(target=origin.serve_forever, daemon=True)
        server.start()
        try:
            checkCli(exe, Path(temp), origin)
        finally:
            origin.shutdown()
            server.join(timeout=3)
            faulthandler.cancel_dump_traceback_later()


if __name__ == "__main__":
    main()
