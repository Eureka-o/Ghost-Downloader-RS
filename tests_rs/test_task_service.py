from __future__ import annotations

import asyncio
import hashlib
import time
from concurrent.futures import Future
from pathlib import Path

from PySide6.QtCore import QTimer

from app.models.task import SpecialFileSize, TaskStatus
from app.rs_bridge.speed_meter import RsSpeedMeter
from app.rs_bridge.task_service import RsTaskService
from app.services.coroutine_runner import CoroutineRunner


class FakeIpc:
    def __init__(self) -> None:
        self.calls: list[tuple[str, dict | None]] = []

    def request(self, command: str, data=None, *, timeoutMs: int = 10000) -> Future:
        self.calls.append((command, data))
        f: Future = Future()
        f.set_result({"type": "Ack", "data": None})
        return f


def _summary(taskId="t1", status="running", progress=50.0, speed=100, received=500, size=1000, gen=1, name="a.bin"):
    return {
        "taskId": taskId,
        "name": name,
        "sourceUrl": f"https://example.com/{name}",
        "outputPath": rf"C:\Downloads\{name}",
        "outputFolder": r"C:\Downloads",
        "provider": "direct",
        "status": status,
        "progress": progress,
        "receivedBytes": received,
        "fileSize": size,
        "speedBps": speed,
        "etaSecs": 5,
        "activeWorkers": 4,
        "requestedWorkers": 8,
        "generation": gen,
        "supportsRange": True,
        "canPause": status == "running",
        "canOpenFile": status == "completed",
        "canOpenFolder": True,
        "createdAt": 1700000000,
        "completedAt": 1700000010 if status == "completed" else None,
        "activeRoute": "direct",
        "headers": {},
        "segments": [],
        "lastError": None,
    }


def test_task_service_identity_signals_and_actions(qapp):
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        ipc = FakeIpc()
        meter = RsSpeedMeter()
        svc = RsTaskService(ipc, meter, runner)

        events = []
        svc.taskAdded.connect(lambda t: events.append(("added", t.taskId)))
        svc.taskStarted.connect(lambda t: events.append(("started", t.taskId)))
        svc.taskPaused.connect(lambda t: events.append(("paused", t.taskId)))
        svc.taskCompleted.connect(lambda t: events.append(("completed", t.taskId)))
        svc.taskRemoved.connect(lambda tid: events.append(("removed", tid)))
        svc.tasksAllCompleted.connect(lambda: events.append(("allCompleted",)))
        svc.queueChanged.connect(lambda: events.append(("queue", svc.waitingOrder())))
        svc.commandFailed.connect(lambda e: events.append(("cmdFailed", str(e))))

        # Initial hydration
        svc.applySnapshot([_summary("t1", "running", 25, 200, 250, 1000), _summary("t2", "waiting", 0, 0, 0, 0)], ["t2"], 200, 1)
        t1 = svc.taskById("t1")
        assert t1 is not None
        assert svc.taskById("t2").fileSize == SpecialFileSize.UNKNOWN
        assert svc.overallProgress() == 25.0
        assert meter.currentSpeed == 200
        assert svc.waitingOrder() == ["t2"]

        # Fresh list returned
        lst = svc.tasks
        lst.clear()
        assert len(svc.tasks) == 2

        # Stable object identity on update + transitional state disables pause
        svc.applySnapshot([_summary("t1", "pausing", 40, 0, 400, 1000), _summary("t2", "waiting", 0, 0, 0, 0)], ["t2"], 0, 1)
        assert svc.taskById("t1") is t1
        assert t1.status == TaskStatus.RUNNING
        assert t1.isTransitioning and not t1.canPause
        svc.pause(t1)  # blocked while transitioning
        assert not ipc.calls

        # Explicit pause/resume/delete/moveToFront
        svc.applySnapshot([_summary("t1", "paused", 40, 0, 400, 1000), _summary("t2", "waiting", 0, 0, 0, 0)], ["t2"], 0, 0)
        assert ("paused", "t1") in events
        assert meter.currentSpeed == 0
        svc.start(t1)
        assert ipc.calls[-1] == ("TaskAction", {"taskId": "t1", "action": "resume"})
        svc.delete(t1, False)
        assert ipc.calls[-1] == ("TaskAction", {"taskId": "t1", "action": "remove"})
        assert svc.taskById("t1") is t1  # not optimistically removed
        svc.delete(t1, True)
        assert ipc.calls[-1] == ("TaskAction", {"taskId": "t1", "action": "cancel"})
        svc.moveToFront(["t2"])
        assert ipc.calls[-1] == ("MoveToFront", {"taskIds": ["t2"]})

        # Real category updates send SetCategory IPC command
        svc.setCategory(t1, "cat")
        assert ipc.calls[-1] == ("SetCategory", {"taskIds": ["t1"], "categoryId": "cat"})
        svc.setCategory(t1, "")
        assert ipc.calls[-1] == ("SetCategory", {"taskIds": ["t1"], "categoryId": None})
        svc.setCategoryBatch([t1, svc.taskById("t2")], "cat_video")
        assert ipc.calls[-1] == ("SetCategory", {"taskIds": ["t1", "t2"], "categoryId": "cat_video"})

        # Unsupported ops emit controlled error
        svc.updateSelection(t1, {0})
        assert any(e[0] == "cmdFailed" for e in events)

        # Complete -> tasksAllCompleted
        svc.applySnapshot([_summary("t1", "running", 90, 500, 900, 1000)], [], 500, 1)
        svc.applySnapshot([_summary("t1", "finalizing", 99.9, 0, 1000, 1000)], [], 0, 1)
        assert svc.overallProgress() == 99.9
        assert ("completed", "t1") not in events
        svc.applySnapshot([_summary("t1", "completed", 100, 0, 1000, 1000)], [], 0, 0)
        assert ("completed", "t1") in events
        assert ("allCompleted",) in events

        # Remove confirmed by snapshot
        svc.applySnapshot([], [], 0, 0)
        assert ("removed", "t1") in events
    finally:
        runner.stop()


def test_checksum_tied_to_generation(qapp, tmp_path: Path):
    f = tmp_path / "payload.bin"
    data = b"hello world" * 100
    f.write_bytes(data)
    expected = hashlib.sha256(data).hexdigest()

    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        svc = RsTaskService(FakeIpc(), RsSpeedMeter(), runner)
        summary = _summary("t1", "completed", 100, 0, len(data), len(data), gen=1, name="payload.bin")
        summary["outputPath"] = str(f)
        summary["outputFolder"] = str(tmp_path)
        svc.applySnapshot([summary], [], 0, 0)
        task = svc.taskById("t1")

        done = []
        svc.checksumCompleted.connect(lambda t, algo: done.append((t.taskId, algo, t.checksums.get(algo))))
        svc.startChecksum(task, "sha256")
        deadline = time.monotonic() + 3.0
        while not done and time.monotonic() < deadline:
            qapp.processEvents()
            time.sleep(0.01)
        assert done == [("t1", "sha256", expected)]

        # Generation bump clears checksums
        summary2 = dict(summary, generation=2)
        svc.applySnapshot([summary2], [], 0, 0)
        assert task.checksums == {}
    finally:
        runner.stop()
