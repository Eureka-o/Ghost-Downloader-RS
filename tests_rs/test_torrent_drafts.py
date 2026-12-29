from __future__ import annotations

import asyncio
from concurrent.futures import Future
from unittest.mock import Mock

import pytest

from app.config.cfg import cfg
from app.rs_bridge.category_service import RsCategoryService
from app.rs_bridge.feature_service import RsFeatureService, TorrentDraftCard
from app.rs_bridge.session import RsAppSession
from app.rs_bridge.speed_meter import RsSpeedMeter
from app.rs_bridge.task import RsTask
from app.rs_bridge.task_draft import RsTaskDraft
from app.rs_bridge.task_service import RsTaskService

MAGNET = "magnet:?xt=urn:btih:" + "a" * 40


class DeferredRunner:
    def __init__(self):
        self.pending = {}
        self.post = Mock()
        self.lastId = 0

    def submit(self, work, *, done, failed, **kwargs):
        self.lastId += 1
        workId = str(self.lastId)
        self.pending[workId] = (work, done, failed, kwargs)
        return workId

    def cancel(self, workId):
        self.pending.pop(workId)[0].close()

    def finish(self, workId):
        work, done, failed, kwargs = self.pending.pop(workId)
        try:
            result = asyncio.run(work)
        except Exception as error:
            failed(error, **kwargs)
        else:
            done(result, **kwargs)


@pytest.fixture
def desktop(qapp):
    previous = cfg.torrentEnabled.value
    cfg.set(cfg.torrentEnabled, True, save=False)
    runner = DeferredRunner()
    ipc = Mock()
    ipc.catalog = {"type": "FileCatalog", "data": [
        {"relativePath": "first.bin", "size": 4},
        {"relativePath": "second.bin", "size": 5},
    ]}

    def request(command, data, **kwargs):
        future = Future()
        reply = {"type": "Ack"}
        if command == "ListTorrent":
            reply = ipc.catalog
        elif command == "ConfirmDraft":
            reply = {"type": "Created", "data": {"draftId": data["draftId"], "drafted": False}}
        if isinstance(reply, Exception):
            future.set_exception(reply)
        else:
            future.set_result(reply)
        return future

    ipc.request.side_effect = request
    config = Mock()
    config.isPeerAllowed.side_effect = lambda kind: kind == "torrent" and cfg.torrentEnabled.value
    tasks = RsTaskService(ipc, RsSpeedMeter(), runner, isPeerAllowed=config.isPeerAllowed)
    config.torrentOptions.return_value = {"dht": False}
    features = RsFeatureService(ipc, tasks, RsCategoryService(), runner, config)
    draft = RsTaskDraft(runner, features, tasks.add, ipc=ipc)
    try:
        yield draft, features, runner, ipc
    finally:
        draft.clear(dismissRemote=False)
        cfg.set(cfg.torrentEnabled, previous, save=False)


def rawDraft(url, folder, *, draftId="drf_original", source="cli"):
    return {
        "draftId": draftId,
        "taskId": "tsk_original",
        "source": source,
        "url": url,
        "suggestedName": "original",
        "outputFolder": str(folder),
        "supportsRange": False,
    }


@pytest.mark.parametrize(("source", "url"), [
    ("cli", MAGNET), ("cli", r"C:\Downloads\demo.torrent"), ("resource", MAGNET),
])
def test_associated_draft_lists_files_and_confirms_original_id(desktop, tmp_path, source, url):
    draft, features, runner, ipc = desktop
    task = RsTask.fromDraft(rawDraft(url, tmp_path, source=source))
    task.category = ""
    draft.setBaseOptions({"outputFolder": tmp_path / "other", "category": "cat_other"})
    assert draft.addParsedTasks([task, task]) == [url]
    assert list(runner.pending) == ["1"]
    assert not draft.canConfirm()
    draft.confirm()
    ipc.request.assert_not_called()

    runner.finish("1")
    ipc.request.assert_called_once_with("ListTorrent", {"url": url}, timeoutMs=120000)
    assert draft.taskByUrl(url) is task and task.taskId == "tsk_original"
    assert task.outputFolder == tmp_path and task.category == ""
    card = features.draftCard(task)
    assert isinstance(card, TorrentDraftCard)
    card.deleteLater()
    task.setSelection({2})
    draft.confirm(autoStart=False)
    command, payload = ipc.request.call_args.args
    assert command == "ConfirmDraft"
    assert payload["draftId"] == "drf_original" and payload["torrentFiles"] == [2]
    assert payload["folder"] == str(tmp_path) and payload["categoryId"] == ""
    assert not payload["autoStart"]


@pytest.mark.parametrize("source", ["cli", "resource"])
@pytest.mark.parametrize("failure", [TimeoutError("metadata timed out"), {"type": "FileCatalog", "data": []}])
def test_associated_draft_requires_consent_and_can_dismiss_failed_lookup(desktop, tmp_path, failure, source):
    draft, _, runner, ipc = desktop
    cfg.set(cfg.torrentEnabled, False, save=False)
    draft.addParsedTasks([RsTask.fromDraft(rawDraft(MAGNET, tmp_path, source=source))])
    runner.finish("1")
    assert draft.failCount() == 1 and not draft.canConfirm()
    ipc.request.assert_not_called()

    cfg.set(cfg.torrentEnabled, True, save=False)
    ipc.catalog = failure
    draft.refreshFailed()
    runner.finish("2")
    assert draft.failCount() == 1 and not draft.canConfirm()
    draft.confirm()
    draft.clear()
    assert [call.args[0] for call in ipc.request.call_args_list] == ["ListTorrent", "DismissDraft"]
    assert ipc.request.call_args.args[1] == {"draftId": "drf_original"}


def test_route_queues_duplicate_url_and_ignores_late_reply(desktop, qapp, monkeypatch, tmp_path):
    draft, features, runner, ipc = desktop
    dialog = Mock(isActive=False)
    dialog.addParsedTasks.side_effect = draft.addParsedTasks
    drafts = {key: rawDraft(MAGNET, tmp_path, draftId=key) for key in ("first", "second")}
    browser = Mock()
    browser.draftById.side_effect = drafts.get
    displayName = qapp.applicationDisplayName()
    session = RsAppSession(qapp, ipc, Mock(), features, browser, Mock(), Mock(), Mock(), runner)
    session._standaloneDraft = draft
    monkeypatch.setattr(session, "_ensureStandaloneDraftDialog", lambda: dialog)
    try:
        for routeId, draftId in enumerate(("first", "first", "second"), start=1):
            session.handleRoute({"kind": "draft", "id": draftId}, routeId=routeId)
        assert list(runner.pending) == ["1"]
        ipc.request.assert_not_called()
        work, done, _, kwargs = runner.pending["1"]
        draft.clear()
        session._onStandaloneDraftClosed()
        assert work.cr_frame is None
        done(RsTask.fromDraft(drafts["first"]), **kwargs)
        assert draft.hasActiveDraftId("second") and not draft.canConfirm()
        runner.finish("2")
        assert draft.taskByUrl(MAGNET).draftId == "second"
    finally:
        session.deleteLater()
        qapp.setApplicationDisplayName(displayName)


def test_browser_draft_can_confirm_without_probing(desktop, tmp_path):
    draft, _, runner, ipc = desktop
    url = "https://example.org/ordinary.torrent"
    draft.addParsedTasks([RsTask.fromDraft(rawDraft(url, tmp_path, source="browser"))])
    assert draft.canConfirm() and not runner.pending
    ipc.request.assert_not_called()
    draft.confirm(autoStart=False)
    command, payload = ipc.request.call_args.args
    assert command == "ConfirmDraft" and "torrentFiles" not in payload
