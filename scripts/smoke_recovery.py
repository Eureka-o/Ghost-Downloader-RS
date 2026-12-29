"""Exercise crash recovery of the packaged daemon on a Windows Actions runner."""

from __future__ import annotations

import argparse
import json
import os
import re
import struct
import subprocess
import tempfile
import threading
import uuid
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from benchmark_http import MIB, Daemon, payload
from smoke_transfers import addTask, call, connect, fileIdentity, waitTask


class Origin(ThreadingHTTPServer):
    def __init__(self):
        self.content = memoryview(payload(24 * MIB))
        self.release = threading.Event()
        self.lock = threading.Lock()
        self.savedOffset = None
        self.requests = []
        super().__init__(("127.0.0.1", 0), Handler)

    def allowResume(self, offset):
        with self.lock:
            self.savedOffset = offset
        self.release.set()

    def snapshot(self):
        with self.lock:
            return list(self.requests)


class Handler(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(5)
        super().setup()

    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != "/recovery.bin":
            self.send_error(404)
            return
        origin = self.server
        header = self.headers.get("Range")
        start, end = 0, len(origin.content) - 1
        if header is not None:
            match = re.fullmatch(r"bytes=(\d+)-(\d*)", header)
            if not match:
                self.send_error(416)
                return
            start, end = int(match[1]), min(end, int(match[2] or end))
            if start > end:
                self.send_error(416)
                return

        isProbe = header in ("bytes=1-1", "bytes=0-0")
        with origin.lock:
            savedOffset = origin.savedOffset
            if savedOffset is not None and not isProbe:
                origin.requests.append((header, start, end))
        try:
            if savedOffset is not None and not isProbe and (header is None or start < savedOffset):
                self.send_error(409, "Recovery requested checkpointed bytes")
                return
            self.send_response(206 if header else 200)
            self.send_header("Content-Length", str(end - start + 1))
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("ETag", '"recovery-smoke-v1"')
            self.send_header("Accept-Ranges", "bytes")
            if header:
                self.send_header("Content-Range", f"bytes {start}-{end}/{len(origin.content)}")
            self.end_headers()
            if savedOffset is None and not isProbe:
                # Stay below the byte threshold and withhold the tail until after the crash.
                self.wfile.write(origin.content[start:min(end + 1, 4 * MIB)])
                origin.release.wait(25)
                return
            self.wfile.write(origin.content[start:end + 1])
        except OSError:
            # The daemon may close the probe or disappear during the crash.
            pass


@contextmanager
def startDaemon(exe, pipeName, profile):
    process = subprocess.Popen(
        [str(exe), "--no-tray", "--silent", "--pipe", pipeName, "--data-dir", str(profile)],
        stdin=subprocess.DEVNULL,
    )
    pipe = None
    try:
        pipe = connect(pipeName, process)
        client = Daemon(pipe)
        call(client, "Hello", {"clientId": "recovery-smoke", "role": "launcher"})
        yield process, client
    finally:
        try:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)
        finally:
            if pipe is not None:
                pipe.close()


def loadOffset(checkpoint, size):
    import _winapi
    import msvcrt

    # Allow the daemon's atomic replacement while this snapshot is open.
    shareReadWriteDelete = 0x7
    try:
        handle = _winapi.CreateFile(
            str(checkpoint), _winapi.GENERIC_READ, shareReadWriteDelete, 0,
            _winapi.OPEN_EXISTING, 0, 0,
        )
    except FileNotFoundError:
        return 0
    try:
        fd = msvcrt.open_osfhandle(handle, os.O_RDONLY | os.O_BINARY)
    except OSError:
        _winapi.CloseHandle(handle)
        raise
    with os.fdopen(fd, "rb") as file:
        data = file.read()
    if len(data) != struct.calcsize("<QQQ"):
        raise RuntimeError(f"Expected one .ghd segment, got {len(data)} bytes")
    start, offset, end = struct.unpack("<QQQ", data)
    if start != 0 or end != size or not start <= offset < end:
        raise RuntimeError(f"Invalid incomplete .ghd segment: {(start, offset, end)}")
    return offset


def smokeRecovery(exe, origin, profile, output, pipeName, upgrade):
    target = output / "recovery.bin"
    size = len(origin.content)
    digest = sha256(origin.content).hexdigest()
    with startDaemon(exe, pipeName, profile) as (process, client):
        taskId = addTask(client, origin, target, digest)
        checkpoint = target.with_name(f"{target.name}.{taskId}.ghostdl.ghd")
        partial = checkpoint.with_suffix(".part")
        waitTask(client, taskId, "running", lambda task: loadOffset(checkpoint, size) == 4 * MIB)
        if target.exists() or not partial.is_file():
            raise RuntimeError("Expected an unpublished partial file before restart")
        identity = fileIdentity(partial)
        if process.poll() is not None:
            raise RuntimeError(f"Daemon exited before restart ({process.returncode})")
        if upgrade is None:
            process.terminate()
            if process.wait(timeout=5) == 0:
                raise RuntimeError("Expected abnormal daemon exit")
        else:
            upgrade()
            if process.wait(timeout=5) != 0:
                raise RuntimeError("Installer did not gracefully stop the downloading daemon")

    offset = loadOffset(checkpoint, size)
    if offset != 4 * MIB or not partial.is_file() or target.exists():
        raise RuntimeError(f"Partial checkpoint did not survive restart (offset {offset})")
    origin.allowResume(offset)
    with startDaemon(exe, pipeName, profile) as (process, client):
        restored = waitTask(client, taskId, "paused")
        if restored["receivedBytes"] != offset:
            raise RuntimeError(f"Expected restored offset {offset}: {restored}")
        try:
            if upgrade is None:
                call(client, "TaskAction", {"taskId": taskId, "action": "resume"})
            else:
                # The same task ID must still be usable by an unattended caller.
                for command in (["start", taskId], ["wait", taskId, "--timeout", "15"]):
                    result = subprocess.run([exe, *command, "--no-start", "--pipe", pipeName],
                                            capture_output=True, encoding="utf-8", timeout=25, check=True)
                    task, = json.loads(result.stdout)["result"]
                    if task["taskId"] != taskId:
                        raise RuntimeError(f"CLI returned a different task: {task}")
                if task["status"] != "completed" or Path(task["outputFolder"]) / task["name"] != target:
                    raise RuntimeError(f"CLI could not finish the restored download: {task}")
                print("PASS CLI resumed the original task ID after an in-place upgrade", flush=True)
            waitTask(client, taskId, "completed")
        finally:
            requests = origin.snapshot()
            if any(header is None or start < offset for header, start, _ in requests):
                raise RuntimeError(f"Recovery attempted to re-download saved bytes: {requests}")
        if not requests or requests[0][1] != offset:
            raise RuntimeError(f"Expected first recovery Range at {offset}, got {requests}")
        if not target.is_file() or sha256(target.read_bytes()).hexdigest() != digest:
            raise RuntimeError("Recovered file failed SHA-256 verification")
        if fileIdentity(target) != identity:
            raise RuntimeError("Recovery copied the payload into another file")
        if checkpoint.exists() or partial.exists():
            raise RuntimeError("Completed recovery left a checkpoint or partial file behind")
        call(client, "ShutdownDaemon")
        code = process.wait(timeout=10)
        if code != 0:
            raise RuntimeError(f"Recovered daemon shutdown returned {code}")
    return offset


def runRecovery(exe, pipeName, *, upgrade=None):
    with tempfile.TemporaryDirectory(prefix="ghost-recovery-") as temp, Origin() as origin:
        profile = Path(temp) / "profile"
        output = Path(temp) / "downloads"
        profile.mkdir()
        output.mkdir()
        config = {
            "schemaVersion": 2,
            "browser": {"enabled": False},
            "notifyComplete": False,
            "notifyFailure": False,
            "updateChecks": False,
            "proxy": {"mode": "direct"},
            "downloadFolder": str(output),
            "initialWorkers": 1,
            "maxWorkers": 1,
            "minSegmentBytes": MIB,
            "autoSpeedup": False,
        }
        (profile / "config.json").write_text(json.dumps(config), encoding="utf-8")
        serverThread = threading.Thread(target=origin.serve_forever, daemon=True)
        serverThread.start()
        try:
            offset = smokeRecovery(exe, origin, profile, output, pipeName, upgrade)
        finally:
            origin.release.set()
            origin.shutdown()
            serverThread.join(timeout=2)
    mode = "crash" if upgrade is None else "in-place upgrade"
    print(f"PASS {mode} recovery skipped {offset} checkpointed bytes, verified SHA-256, NTFS file ID and cleanup")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, type=Path, help="Path to packaged daemon .exe")
    exe = parser.parse_args().exe.resolve()
    if (os.name != "nt" or os.environ.get("GITHUB_ACTIONS") != "true"
            or os.environ.get("RUNNER_OS") != "Windows"):
        parser.error("This smoke test requires a Windows GitHub Actions runner")
    if exe.suffix.lower() != ".exe" or not exe.is_file():
        parser.error(f"Missing packaged daemon .exe: {exe}")
    runRecovery(exe, rf"\\.\pipe\GhostDownloaderRS.RecoverySmoke.{uuid.uuid4().hex}")


if __name__ == "__main__":
    main()
