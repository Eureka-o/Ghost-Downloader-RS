"""Exercise packaged Windows HTTP transfers through IPC v2 on loopback."""

from __future__ import annotations

import argparse
import io
import json
import os
import re
import subprocess
import tempfile
import threading
import time
import uuid
import zipfile
from concurrent.futures import Future
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from benchmark_http import MIB, Daemon, payload


class Origin(ThreadingHTTPServer):
    request_queue_size = 16

    def __init__(self):
        self.content = memoryview(payload(8 * MIB))
        self.zipFiles = {"nested/selected.txt": b"selected ZIP content\n" * 128,
                         "nested/unselected.txt": b"unselected ZIP content\n"}
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as zipped:
            for name, content in self.zipFiles.items():
                zipped.writestr(name, content)
        self.zipContent = memoryview(archive.getvalue())
        self.resume = threading.Event()
        self.requests = []
        self.lock = threading.Lock()
        super().__init__(("127.0.0.1", 0), Handler)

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
        if self.path not in ("/resume.bin", "/wrong.bin", "/fallback.bin", "/agent.bin", "/stream.bin",
                             "/agent.bin?case=cli&part=1", "/expired.bin", "/archive.zip"):
            self.send_error(404)
            return
        origin = self.server
        content = origin.zipContent if self.path == "/archive.zip" else origin.content
        header = self.headers.get("Range")
        if self.path == "/expired.bin" and header != "bytes=1-1":
            try:
                self.send_error(410)
            except ConnectionError:
                # Another segment already received 410 and canceled its peers.
                pass
            return
        start, end = 0, len(content) - 1
        if header:
            match = re.fullmatch(r"bytes=(\d+)-(\d*)", header)
            if not match:
                self.send_error(416)
                return
            start, end = int(match[1]), min(end, int(match[2] or end))
            if not 0 <= start <= end:
                self.send_error(416)
                return
        # Advertise ranges during the probe, then ignore the actual worker's Range.
        isRange = bool(header and self.path != "/stream.bin" and (self.path != "/fallback.bin" or start == end))
        with origin.lock:
            origin.requests.append((self.path, header, start, end, isRange))
        if not isRange:
            start, end = 0, len(content) - 1
        try:
            self.send_response(206 if isRange else 200)
            self.send_header("ETag", '"smoke-v1"')
            self.send_header("Content-Length", str(end - start + 1))
            self.send_header("Content-Type", "application/octet-stream")
            if isRange:
                self.send_header("Content-Range", f"bytes {start}-{end}/{len(content)}")
            self.end_headers()
            # Hold back the tail of each segment until the pause has committed.
            limit = min(start + 256 * 1024, end + 1)
            if self.path == "/resume.bin" and limit < end + 1:
                self.wfile.write(content[start:limit])
                if not origin.resume.wait(20):
                    return
                start = limit
            self.wfile.write(content[start:end + 1])
        except OSError:
            # Probes, pause and fallback can close the connection mid-response.
            pass


def call(client, command, data=None):
    reply = Future()

    def request():
        try:
            reply.set_result(client.call(command, data))
        except Exception as error:
            reply.set_exception(error)

    # Synchronous pipe reads have no deadline. Process cleanup breaks a stalled read.
    threading.Thread(target=request, daemon=True).start()
    try:
        return reply.result(timeout=5)
    except TimeoutError as error:
        raise TimeoutError(f"IPC timeout for {command}") from error


def connect(pipeName, process):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"Packaged daemon exited during startup ({process.returncode})")
        try:
            return open(pipeName, "r+b", buffering=0)
        except FileNotFoundError:
            time.sleep(0.05)
    raise TimeoutError("Packaged daemon pipe startup")


def addTask(client, origin, target, digest, workers=1):
    reply = call(client, "CreateTransfer", {
        "spec": {
            "url": f"http://127.0.0.1:{origin.server_port}/{target.name}",
            "filename": target.name,
            "folder": str(target.parent),
            "workers": workers,
        },
        "options": {"sha256": digest},
    })
    return reply["taskId"]


def waitTask(client, taskId, status, ready=lambda task: True):
    deadline = time.monotonic() + 20
    task = None
    while time.monotonic() < deadline:
        state = call(client, "GetState")
        task = next((item for item in state["tasks"] if item["taskId"] == taskId), None)
        if task:
            if task["status"] == status and ready(task):
                return task
            if task["status"] in ("completed", "failed"):
                raise RuntimeError(f"Expected {status}, got {task}")
        time.sleep(0.05)
    raise TimeoutError(f"Waiting for {status}: {task}")


def verifyOutput(target, origin):
    if target.read_bytes() != origin.content:
        raise RuntimeError(f"Incorrect bytes in {target.name}")


def fileIdentity(path):
    # The final pathname must reference the very same NTFS file as the live
    # .part file. Checking content alone cannot distinguish a rename from a copy.
    info = path.stat()
    if not info.st_ino:
        raise RuntimeError(f"No file ID for {path.name}")
    return info.st_dev, info.st_ino


def smokeTransfers(client, origin, folder, digest):
    target = folder / "resume.bin"
    taskId = addTask(client, origin, target, digest, workers=2)
    waitTask(
        client, taskId, "running",
        lambda task: task["receivedBytes"] > 0 and task["activeWorkers"] >= 2,
    )
    call(client, "TaskAction", {"taskId": taskId, "action": "pause"})
    paused = waitTask(client, taskId, "paused")
    checkpoint = target.with_name(f"{target.name}.{taskId}.ghostdl.ghd")
    partial = checkpoint.with_suffix(".part")
    identity = fileIdentity(partial)
    offsets = {part["pos"] for part in paused["segments"]
               if part["start"] < part["pos"] < part["end"]}
    if (not 0 < paused["receivedBytes"] < len(origin.content)
            or not offsets or not checkpoint.is_file() or target.exists()):
        raise RuntimeError(f"Missing partial checkpoint: {paused}")
    beforeResume = origin.snapshot()
    if len({start for path, _, start, end, isRange in beforeResume
            if path == "/resume.bin" and isRange and end > start}) < 2:
        raise RuntimeError(f"Did not observe two segment requests before pause: {beforeResume}")
    origin.resume.set()
    call(client, "TaskAction", {"taskId": taskId, "action": "resume"})
    waitTask(client, taskId, "completed")
    resumed = origin.snapshot()[len(beforeResume):]
    if (not any(isRange and start in offsets and end > start
                for _, _, start, end, isRange in resumed)
            or any(not isRange for _, _, _, _, isRange in resumed)):
        raise RuntimeError(f"Expected range-only resume at offsets {offsets}, got {resumed}")
    verifyOutput(target, origin)
    if checkpoint.exists() or partial.exists() or fileIdentity(target) != identity:
        raise RuntimeError("Expected an in-place rename of the original partial file")
    print("PASS segmented pause/resume, matching SHA-256 and unchanged file ID", flush=True)

    target = folder / "wrong.bin"
    taskId = addTask(client, origin, target, "0" * 64)
    failed = waitTask(client, taskId, "failed")
    if (failed.get("lastError") or {}).get("code") != "sha256_mismatch" or target.exists():
        raise RuntimeError(f"Bad SHA-256 did not prevent publication: {failed}")
    print("PASS mismatched SHA-256 rejected before publication", flush=True)

    target = folder / "fallback.bin"
    taskId = addTask(client, origin, target, digest, workers=2)
    waitTask(client, taskId, "completed")
    requests = [item for item in origin.snapshot() if item[0] == "/fallback.bin"]
    if (not any(header and end > start and not isRange
                for _, header, start, end, isRange in requests)
            or not any(header is None for _, header, _, _, _ in requests)):
        raise RuntimeError(f"Did not observe ignored worker Range and stream fallback: {requests}")
    verifyOutput(target, origin)
    print("PASS ignored worker Range fell back to an intact stream", flush=True)


def assessCli(exe, pipeName, origin, folder):
    """Evaluate the existing command interface without starting another daemon."""
    def invoke(*args):
        proc = subprocess.run([exe, *args], capture_output=True, stdin=subprocess.DEVNULL,
                              encoding="utf-8", timeout=25, check=True)
        return proc.stdout.rstrip()

    version = invoke("version")
    expected = os.getenv("GHOST_EXPECTED_VERSION")
    if expected and version != f"Ghost Downloader RS {expected}":
        raise RuntimeError(f"Packaged daemon reports {version!r}, expected {expected}")
    endpoint = ["--no-start", "--pipe", pipeName]
    url = f"http://127.0.0.1:{origin.server_port}/agent.bin"
    added = json.loads(invoke("add", url, "--folder", str(folder), "--conflict", "keep", *endpoint))
    taskId = added["result"][0]["taskId"]
    completed = json.loads(invoke("wait", taskId, "--timeout", "15", *endpoint))["result"][0]
    if completed["taskId"] != taskId or completed["status"] != "completed":
        raise RuntimeError(f"Unexpected CLI result: {completed}")
    target = Path(completed["outputFolder"]) / completed["name"]
    if target != folder / "agent.bin":
        raise RuntimeError("Unexpected CLI target")
    verifyOutput(target, origin)
    print(f"PASS {version} CLI subprocess add/wait, JSON, exit 0 and exact output", flush=True)


def smokeArchive(client, origin, folder):
    url = f"http://127.0.0.1:{origin.server_port}/archive.zip"
    entries = call(client, "ListArchive", {"url": url, "headers": {}})
    paths = {item["relativePath"]: item for item in entries}
    if set(paths) != set(origin.zipFiles) or any(
        paths[name]["url"] != url or paths[name]["size"] != len(content)
        for name, content in origin.zipFiles.items()
    ):
        raise RuntimeError(f"Unexpected ZIP catalog: {entries}")
    selected = "nested/selected.txt"
    target = folder.joinpath(*selected.split("/"))
    reply = call(client, "CreateTransfer", {
        "spec": {"url": paths[selected]["url"], "filename": target.name,
                 "folder": str(target.parent), "headers": {},
                 "conflictPolicy": "RENAME", "autoStart": True},
        "options": {"zipEntry": selected},
    })
    completed = waitTask(client, reply["taskId"], "completed")
    if (Path(completed["outputFolder"]) / completed["name"] != target
            or not target.is_file() or target.read_bytes() != origin.zipFiles[selected]
            or folder.joinpath("nested", "unselected.txt").exists()):
        raise RuntimeError(f"Unexpected ZIP selection output: {completed}")
    requests = [item for item in origin.snapshot() if item[0] == "/archive.zip"]
    if not requests or any(not item[4] for item in requests):
        raise RuntimeError(f"ZIP requests were not range-only: {requests}")
    print("PASS loopback ZIP catalog and selected file exact output", flush=True)


def smokeToolsStatus(client, origin):
    beforeTasks = call(client, "GetState")["tasks"]
    beforeRequests = origin.snapshot()
    status = call(client, "ToolsStatus")
    if (not isinstance(status, dict) or not isinstance(status.get("status"), dict)
            or not isinstance(status["status"].get("directory"), str)
            or {item.get("tool") for item in status["status"].get("tools", [])}
            != {"ffmpeg", "yt-dlp", "aria2c", "kelpie", "deno"}
            or status.get("latest") is not None):
        raise RuntimeError(f"Unexpected tools status: {status}")
    if call(client, "GetState")["tasks"] != beforeTasks or origin.snapshot() != beforeRequests:
        raise RuntimeError("ToolsStatus changed tasks or made a loopback request")
    print("PASS UI ToolsStatus reports tools without starting a download", flush=True)


def smokePreviewGuards(client, origin):
    """Use the UI request shapes with an empty tool directory and peer access off."""
    tasks = call(client, "GetState")["tasks"]
    requests = origin.snapshot()
    cases = [
        ("ListTorrent", {"url": f"http://127.0.0.1:{origin.server_port}/sample.torrent"},
         "torrent_disabled"),
        ("InspectMedia", {"url": "https://media.example.com/fixture.m3u8",
                          "options": {"format": "mp4", "page": False}}, "tool_not_verified"),
    ]
    for command, data, expected in cases:
        try:
            call(client, command, data)
        except RuntimeError as error:
            reply = error.args[0]
            if not isinstance(reply, dict) or reply.get("data", {}).get("code") != expected:
                raise
        else:
            raise RuntimeError(f"{command} should have failed with {expected}")
    if call(client, "GetState")["tasks"] != tasks or origin.snapshot() != requests:
        raise RuntimeError("A rejected preview created a task or requested the torrent")
    print("PASS UI peer permission and missing media tool checks before transfer", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, type=Path, help="Path to packaged daemon .exe")
    exe = parser.parse_args().exe.resolve()
    if os.name != "nt":
        parser.error("Windows named pipes are required")
    if exe.suffix.lower() != ".exe" or not exe.is_file():
        parser.error(f"Missing packaged daemon .exe: {exe}")

    with tempfile.TemporaryDirectory(prefix="ghost-transfers-") as temp, Origin() as origin:
        folder = Path(temp)
        profile = folder / "profile"
        profile.mkdir()
        output = folder / "downloads"
        output.mkdir()
        config = {
            "schemaVersion": 2,
            "browser": {"enabled": False},
            "notifyComplete": False,
            "notifyFailure": False,
            "updateChecks": False,
            "proxy": {"mode": "direct"},
            "downloadFolder": str(output),
            "initialWorkers": 2,
            "maxWorkers": 2,
            "minSegmentBytes": 256 * 1024,
            "autoSpeedup": False,
        }
        (profile / "config.json").write_text(json.dumps(config), encoding="utf-8")
        pipeName = rf"\\.\pipe\GhostDownloaderRS.TransferSmoke.{uuid.uuid4().hex}"
        serverThread = threading.Thread(target=origin.serve_forever, daemon=True)
        serverThread.start()
        process = None
        pipe = None
        uiPipe = None
        try:
            process = subprocess.Popen([str(exe), "--no-tray", "--silent", "--pipe", pipeName,
                                        "--data-dir", str(profile)], stdin=subprocess.DEVNULL)
            pipe = connect(pipeName, process)
            client = Daemon(pipe)
            call(client, "Hello", {"clientId": "transfer-smoke", "role": "launcher"})
            uiPipe = connect(pipeName, process)
            uiClient = Daemon(uiPipe)
            call(uiClient, "Hello", {"clientId": "transfer-smoke-ui", "role": "ui"})
            smokeToolsStatus(uiClient, origin)
            smokePreviewGuards(uiClient, origin)
            smokeArchive(uiClient, origin, output)
            smokeTransfers(client, origin, output, sha256(origin.content).hexdigest())
            assessCli(exe, pipeName, origin, output)
            call(client, "ShutdownDaemon")
            code = process.wait(timeout=10)
            if code:
                raise RuntimeError(f"Packaged daemon exited with code {code}")
            print("PASS packaged daemon IPC shutdown (exit 0)", flush=True)
        finally:
            origin.resume.set()
            try:
                if process is not None and process.poll() is None:
                    process.kill()
                    process.wait(timeout=5)
            finally:
                if pipe is not None:
                    pipe.close()
                if uiPipe is not None:
                    uiPipe.close()
                origin.shutdown()
                serverThread.join(timeout=2)


if __name__ == "__main__":
    main()
