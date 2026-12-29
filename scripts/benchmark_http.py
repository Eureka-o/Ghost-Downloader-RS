"""Compare actual Windows HTTP engines using the same isolated, deterministic origin."""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import multiprocessing
import os
import random
import re
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from contextlib import contextmanager, nullcontext
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

MIB = 1024 * 1024
# File size, per-connection MiB/s (0 = unrestricted), support for byte ranges.
CASES = {
    "short": (8, 2, True),
    "capped": (32, 3, True),
    "broadband": (128, 12, True),
    "fast": (128, 0, True),
    "stream": (64, 0, False),
}


def payload(size: int) -> bytes:
    return random.Random(4281).randbytes(size)


def serve(control, case):
    size, cap, ranges = CASES[case]
    content = memoryview(payload(size * MIB))
    lock = threading.Condition()
    stats = {"first": None, "last": None, "active": 0, "peak": 0, "requests": 0}

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def do_GET(self):
            match = re.fullmatch(r"bytes=(\d+)-(\d*)", self.headers.get("Range", ""))
            start, end = 0, len(content) - 1
            if ranges and match:
                start = int(match[1])
                end = min(end, int(match[2] or end))
            if not 0 <= start <= end < len(content):
                self.send_error(416)
                return
            # Count complete 200 bodies even if the server ignored a one-byte
            # Range. Only an actual single-byte 206 is an excluded probe.
            counted = end > start
            if counted:
                with lock:
                    stats["first"] = stats["first"] or time.perf_counter()
                    stats["active"] += 1
                    stats["peak"] = max(stats["peak"], stats["active"])
                    stats["requests"] += 1
            try:
                if cap:
                    time.sleep(0.025)
                self.send_response(206 if ranges and match else 200)
                self.send_header("ETag", '"loopback-v1"')
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(end + 1 - start))
                if ranges:
                    self.send_header("Accept-Ranges", "bytes")
                    if match:
                        self.send_header("Content-Range", f"bytes {start}-{end}/{len(content)}")
                self.end_headers()
                begin = time.perf_counter()
                for offset in range(start, end + 1, 64 * 1024):
                    limit = min(offset + 64 * 1024, end + 1)
                    if cap:
                        due = begin + (limit - start) / (cap * MIB)
                        time.sleep(max(0, due - time.perf_counter()))
                    self.wfile.write(content[offset:limit])
            except (ConnectionError, OSError):
                self.close_connection = True
            finally:
                if counted:
                    with lock:
                        stats["last"] = time.perf_counter()
                        stats["active"] -= 1
                        if not stats["active"]:
                            lock.notify_all()

    class Origin(ThreadingHTTPServer):
        request_queue_size = 64

    with Origin(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        control.send((server.server_port, hashlib.sha256(content).hexdigest()))
        control.recv()
        with lock:
            if not lock.wait_for(lambda: not stats["active"], timeout=5):
                raise TimeoutError("Origin still serving payload requests")
            control.send(dict(stats))


@contextmanager
def origin(case):
    control, child = multiprocessing.Pipe()
    server = multiprocessing.Process(target=serve, args=(child, case), daemon=True)
    server.start()
    child.close()
    try:
        if not control.poll(30):
            raise TimeoutError("Origin startup")
        port, digest = control.recv()
        yield f"http://127.0.0.1:{port}/fixture.bin", digest, control
    finally:
        control.close()
        server.join(1)
        if server.is_alive():
            server.terminate()
            server.join(5)


def readExact(pipe, count):
    data = bytearray()
    while len(data) < count:
        piece = pipe.read(count - len(data))
        if not piece:
            raise EOFError("Daemon disconnected")
        data.extend(piece)
    return data


class Daemon:
    def __init__(self, pipe):
        self.pipe = pipe
        self.requestId = 0

    def call(self, command, data=None):
        self.requestId += 1
        message = {"type": command}
        if data is not None:
            message["data"] = data
        body = json.dumps({"version": 2, "requestId": self.requestId, "command": message}).encode()
        self.pipe.write(struct.pack("<I", len(body)) + body)
        while True:
            length, = struct.unpack("<I", readExact(self.pipe, 4))
            if not 0 < length <= 4 * MIB:
                raise ValueError("Invalid IPC length")
            reply = json.loads(readExact(self.pipe, length))
            if reply["requestId"] != self.requestId:
                continue
            payload = reply["message"]
            if payload["type"] == "Error":
                raise RuntimeError(payload)
            return payload.get("data")

    def download(self, url, target):
        created = self.call("CreateTransfer", {
            "spec": {"url": url, "filename": target.name, "folder": str(target.parent)},
            "options": {},
        })
        deadline = time.perf_counter() + 60
        while time.perf_counter() < deadline:
            for task in self.call("GetState")["tasks"]:
                if task["taskId"] != created["taskId"]:
                    continue
                if task["status"] == "completed":
                    return
                if task["status"] in ("failed", "paused"):
                    raise RuntimeError(task.get("lastError") or task["status"])
            time.sleep(0.01)
        raise TimeoutError("Transfer")


@contextmanager
def daemon(exe, folder, settings):
    profile = folder / "profile"
    profile.mkdir()
    config = {"schemaVersion": 2, "browser": {"enabled": False}, "notifyComplete": False,
              "notifyFailure": False, "updateChecks": False, "proxy": {"mode": "direct"},
              "downloadFolder": str(folder), **settings}
    (profile / "config.json").write_text(json.dumps(config), encoding="utf-8")
    name = rf"\\.\pipe\GhostDownloaderRS.Benchmark.{uuid.uuid4().hex}"
    args = ["--pipe", name, "--data-dir", str(profile)]
    proc = subprocess.Popen([exe, "--no-tray", "--silent", *args])
    try:
        for _ in range(160):
            if proc.poll() is not None:
                raise RuntimeError(f"Daemon exited ({proc.returncode})")
            try:
                pipe = open(name, "r+b", buffering=0)
                break
            except FileNotFoundError:
                time.sleep(0.05)
        else:
            raise TimeoutError("Pipe startup")
        with pipe:
            client = Daemon(pipe)
            client.version = client.call("Hello", {"clientId": "benchmark", "role": "launcher"})["appVersion"]
            cfg = client.call("GetState")["config"]
            # The defaults run uses no tuning overrides. Check the values the
            # packaged daemon actually loaded before comparing its results.
            expected_config = settings or {
                "initialWorkers": 8, "maxWorkers": 16, "minSegmentBytes": 512 * 1024,
                "autoSpeedup": True, "sparseFiles": True, "speedLimitEnabled": False,
            }
            for key, expected in expected_config.items():
                if cfg[key] != expected:
                    raise RuntimeError(f"Unexpected {key} = {cfg[key]}")
            yield client
    finally:
        if proc.poll() is None:
            subprocess.run([exe, "--shutdown", *args], timeout=8, check=True)
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


async def upstreamDownload(url, target, size, ranges):
    from app.config.cfg import cfg
    from app.models.task import TaskStatus
    from features.http_pack.task import HttpTask, HttpTaskStep

    step = HttpTaskStep(stepIndex=0, url=url, fileSize=size, subworkerCount=cfg.preBlockNum.value,
                        canUseRangeRequests=ranges, clientProfile="raw")
    task = HttpTask(name=target.name, url=url, outputFolder=target.parent, fileSize=size, steps=[step])
    task.setStatus(TaskStatus.RUNNING)

    async def unlimited():
        pass

    async with asyncio.timeout(60):
        await task.run(lambda count: None, unlimited)


def measure(case, engine, runner, executables, settings):
    size, _, ranges = CASES[case]
    with tempfile.TemporaryDirectory() as temp, origin(case) as (url, digest, control):
        folder = Path(temp)
        target = folder / "fixture.bin"
        service = (nullcontext() if engine == "upstream"
                   else daemon(executables[engine], folder, settings[engine]))
        with service as client:
            version = "4.7.3" if client is None else client.version
            if engine.startswith("previous") and version != "0.2.5":
                raise RuntimeError(f"Wrong RS baseline version {version}")
            started = time.perf_counter()
            if client is None:
                runner.run(upstreamDownload(url, target, size * MIB, ranges))
            else:
                client.download(url, target)
            end = time.perf_counter()
            # Keep the engine's own finish time. A second timing includes a common
            # OS flush. Windows requires write access to flush, no data is rewritten.
            with target.open("r+b", buffering=0) as stream:
                os.fsync(stream.fileno())
            synced = time.perf_counter()
        control.send("stats")
        stats = control.recv()
        with target.open("rb") as stream:
            actual = hashlib.file_digest(stream, "sha256").hexdigest()
        if target.stat().st_size != size * MIB or actual != digest:
            raise RuntimeError(f"Payload mismatch {case}/{engine}")
        if case == "stream" and engine in ("candidate", "defaults") and stats["requests"] != 1:
            raise RuntimeError(f"Expected to reuse the ignored Range response, got {stats['requests']} requests")
        duration = end - stats["first"]
        # Signed difference. The final handler may finish after the client returns.
        return dict(case=case, engine=engine, version=version, seconds=end - started, transferSeconds=duration,
                    setupSeconds=stats["first"] - started, tailSeconds=end - stats["last"],
                    syncSeconds=synced - end, syncedMibPerSecond=size / (synced - stats["first"]),
                    mibPerSecond=size / duration, peak=stats["peak"], requests=stats["requests"],
                    sha256=actual)


def diskReference():
    # This is a storage reference only, separate from all HTTP measurements.
    data = memoryview(payload(128 * MIB))
    with tempfile.TemporaryDirectory() as temp:
        with (Path(temp) / "storage.bin").open("wb", buffering=0) as stream:
            start = time.perf_counter()
            for offset in range(0, len(data), MIB):
                if stream.write(data[offset:offset + MIB]) != MIB:
                    raise IOError("Short reference write")
            cached = time.perf_counter()
            os.fsync(stream.fileno())
            synced = time.perf_counter()
    return 128 / (cached - start), 128 / (synced - start)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, required=True)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    sys.path.insert(0, str(args.upstream.resolve()))
    from PySide6.QtWidgets import QApplication
    from winloop import new_event_loop
    app = QApplication([])
    from app.config.cfg import cfg
    from features.http_pack.task import HttpTaskStep

    cfg.set(cfg.proxyServer, "Off", save=False)
    print("Official HTTP engine", HttpTaskStep.__module__, cfg.preBlockNum.value,
          cfg.maxReassignSize.value, "KiB, auto speedup", cfg.autoSpeedUp.value, flush=True)
    common = {"initialWorkers": 8, "minSegmentBytes": 2 * MIB}
    settings = {"previous": {}, "candidate": common, "defaults": {},
                "previous8": {**common, "autoSpeedup": False},
                **{f"candidate{n}": {**common, "initialWorkers": n, "autoSpeedup": False}
                   for n in (1, 2, 4, 8)},
                "dense": {**common, "sparseFiles": False}}
    executables = {name: args.baseline.resolve() if name.startswith("previous") else args.candidate.resolve()
                   for name in settings}
    results = []
    summary = ["### HTTP loopback (median, SHA-256 verified)",
               "Previous (RS 0.2.5) and defaults (current RS) use shipped settings. Candidate uses 2 MiB segments.",
               "Both rates start at the first payload request. The second includes a final OS flush.",
               "Wall time includes setup and stops at engine completion, before the extra flush.",
               "Both use direct connections. Upstream receives known size and range support with its raw client.",
               "Ignored Range requests count as payload requests from the first 200, even for a discarded body.",
               "The JSON tailSeconds is client completion minus the last server handler finish and can be negative.",
               "", "| Case | Engine | MiB/s | With fsync (MiB/s) | Peak requests | Wall seconds |",
               "| --- | --- | ---: | ---: | ---: | ---: |"]
    with asyncio.Runner(loop_factory=new_event_loop) as runner:
        for case in CASES:
            engines = ["upstream", "previous", "candidate", "defaults"]
            if case == "fast":
                engines += ["previous8", "candidate1", "candidate2", "candidate4", "candidate8", "dense"]
            for i in range(args.rounds):
                for name in engines[i:] + engines[:i]:
                    entry = measure(case, name, runner, executables, settings)
                    results.append(entry)
                    print(json.dumps(entry), flush=True)
                    Path("http-benchmark.json").write_text(json.dumps(results, indent=2), encoding="utf-8")
            for name in engines:
                rows = [r for r in results if r["engine"] == name and r["case"] == case]
                mb, flushed, peak, secs = (statistics.median(r[k] for r in rows)
                                          for k in ("mibPerSecond", "syncedMibPerSecond", "peak", "seconds"))
                summary.append(f"| {case} | {name} | {mb:.2f} | {flushed:.2f} | {peak} | {secs:.3f} |")
    disk = [diskReference() for _ in range(args.rounds)]
    cached, synced = (statistics.median(values) for values in zip(*disk))
    summary += ["", f"128 MiB local sequential write: {cached:.1f} MiB/s buffered, "
                f"{synced:.1f} MiB/s including fsync."]
    print("\n".join(summary), flush=True)
    if path := os.getenv("GITHUB_STEP_SUMMARY"):
        with open(path, "a", encoding="utf-8") as stream:
            print("\n".join(summary), file=stream)
    app.quit()


if __name__ == "__main__":
    main()
