from __future__ import annotations

import asyncio
import time
from concurrent.futures import Future
from pathlib import Path

from PySide6.QtCore import QTimer

from app.rs_bridge.ipc import IpcCommandError
from app.rs_bridge.task import RsTask
from app.rs_bridge.task_draft import RsTaskDraft
from app.services.coroutine_runner import CoroutineRunner


class FakeFeatureService:
    async def parse(self, options):
        return RsTask.fromProbe(
            options.url,
            {"filename": "probed.zip", "fileSize": 100, "supportsRange": True, "provider": "direct"},
            options,
        )


class FakeIpc:
    def __init__(self):
        self.dismissed: list[str] = []

    def request(self, cmd, data=None, *, timeoutMs=10000):
        if cmd == "DismissDraft":
            self.dismissed.append(data["draftId"])
        f = Future()
        f.set_result({"type": "Ack", "data": None})
        return f


def test_task_draft_partial_failure_and_browser_draft_preserved(qapp, tmp_path: Path):
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        ipc = FakeIpc()
        added: list[tuple[RsTask, bool]] = []

        def addFn(task: RsTask, autoStart: bool):
            added.append((task, autoStart))
            f: Future = Future()
            if "fail" in task.url:
                f.set_exception(IpcCommandError("disk_full", "No space left"))
            else:
                f.set_result({"type": "Created", "data": {"taskId": task.taskId, "drafted": False, "draftId": task.draftId}})
            return f

        draft = RsTaskDraft(runner, FakeFeatureService(), addFn, ipc=ipc)
        draft.setBaseOptions({"outputFolder": tmp_path / "default", "subworkerCount": 8}, applyChanges=False)
        results = []
        draft.confirmationFinished.connect(lambda ok: results.append(ok))

        okTask = RsTask.fromDraft({
            "draftId": "drf_1",
            "taskId": "tsk_1",
            "url": "https://example.com/ok.zip",
            "suggestedName": "ok.zip",
            "outputFolder": str(tmp_path),
            "fileSize": 123,
            "workers": 6,
            "headers": {"referer": "https://example.com"},
        })
        failTask = RsTask.fromDraft({
            "draftId": "drf_2",
            "taskId": "tsk_2",
            "url": "https://example.com/fail.zip",
            "suggestedName": "fail.zip",
            "outputFolder": str(tmp_path),
            "fileSize": 456,
            "workers": 4,
            "headers": {"cookie": "a=b"},
        })
        draft.addParsedTasks([okTask, failTask])
        okTask.setOptions({"subworkerCount": 21})
        draft.setBaseOptions({"outputFolder": tmp_path / "default", "subworkerCount": 8})
        draft.confirm(autoStart=True)
        # Duplicate confirm ignored while confirming
        draft.confirm(autoStart=True)

        deadline = time.monotonic() + 3.0
        while not results and time.monotonic() < deadline:
            qapp.processEvents()
            time.sleep(0.01)

        assert results == [False]
        assert len(added) == 2
        assert added[0][0].draftId == "drf_1" and added[0][0].headers == {"referer": "https://example.com"}
        assert added[0][0].subworkerCount == 21
        assert added[1][0].subworkerCount == 4
        assert added[0][0].outputFolder == tmp_path
        # Failed item preserved, successful item removed
        assert draft.urls() == ["https://example.com/fail.zip"]
        assert draft.failCount() == 1

        # Canceling remaining failed browser draft dismisses it remotely
        draft.clear()
        assert ipc.dismissed == ["drf_2"]
    finally:
        runner.stop()


def test_task_draft_ignores_stale_probe(qapp):
    gate = {}

    class SlowFeature:
        async def parse(self, options):
            ev = asyncio.Event()
            gate[options.url] = ev
            await ev.wait()
            return RsTask.fromProbe(options.url, {"filename": "stale.bin", "fileSize": 10}, options)

    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        draft = RsTaskDraft(runner, SlowFeature(), lambda *_: Future())
        succeeded = []
        draft.parseSucceeded.connect(lambda u, t: succeeded.append(u))
        draft.setUrls(["https://example.com/old"])
        time.sleep(0.05)
        draft.setUrls([])  # removes item and cancels parse
        if "https://example.com/old" in gate:
            runner._loop.call_soon_threadsafe(gate["https://example.com/old"].set)
        time.sleep(0.05)
        qapp.processEvents()
        assert succeeded == []
    finally:
        runner.stop()


def test_reorder_preserves_remote_draft_ids_and_removal_dismisses_only_removed_id(tmp_path):
    ipc = FakeIpc()
    draft = RsTaskDraft(None, FakeFeatureService(), lambda *_: Future(), ipc=ipc)
    first, second = [
        RsTask.fromDraft({
            "draftId": draftId,
            "url": f"https://example.com/{draftId}.zip",
            "suggestedName": f"{draftId}.zip",
            "outputFolder": str(tmp_path),
        })
        for draftId in ("first", "second")
    ]
    draft.addParsedTasks([first, second])

    draft.setUrls([second.url, first.url])
    assert [draft.taskByUrl(url) for url in draft.urls()] == [second, first]
    assert not ipc.dismissed

    draft.setUrls([second.url])
    assert draft.taskByUrl(second.url) is second
    assert ipc.dismissed == ["first"]
