from __future__ import annotations

import asyncio
import time
from concurrent.futures import Future
from pathlib import Path
from unittest.mock import Mock

from PySide6.QtCore import QCoreApplication, QEvent, QObject, QTimer, Signal

from app.config.cfg import cfg
from app.models.task import TaskStatus
from app.rs_bridge import (
    ConfigBridge,
    RsAppSession,
    RsBrowserService,
    RsCategoryService,
    RsFeatureService,
    RsPlanService,
    RsSegmentedProgressBar,
    RsSpeedMeter,
    RsTask,
    RsTaskCard,
    RsTaskService,
)
from app.rs_bridge.ipc import IpcCommandError
from app.services.category_service import Category
from app.services.coroutine_runner import CoroutineRunner
from app.services.plan import PlanAction
from app.view.cards.task_cards import TaskCard
from app.view.dialogs.edit_task import LiveEditDialog
from app.view.dialogs.task_drawer import InfoCard
from app.view.pages.task_page import TaskPage
from tests_rs.conftest import defaultAppConfig, defaultAppState


class _FakeIpc(QObject):
    stateReceived = Signal(object)
    eventReceived = Signal(str, object, object)
    shuttingDown = Signal()

    def __init__(self):
        super().__init__()
        self.calls: list[tuple[str, dict | None]] = []
        self.responses: dict[str, object] = {}

    def request(self, cmd: str, data=None, *, timeoutMs: int = 10000) -> Future:
        self.calls.append((cmd, data))
        f: Future = Future()
        resp = self.responses.get(cmd, {"type": "Ack", "data": None})
        if isinstance(resp, Exception):
            f.set_exception(resp)
        elif callable(resp):
            val = resp(data)
            if isinstance(val, Exception):
                f.set_exception(val)
            else:
                f.set_result(val)
        else:
            f.set_result(resp)
        return f

    def suppressReconnect(self):
        pass

    def stop(self):
        pass


def _summary(taskId="t1", status="running", categoryId=None, provider="direct", size=1000, supportsRange=True, segments=None, gen=1, name="clip.mp4"):
    return {
        "taskId": taskId,
        "name": name,
        "sourceUrl": f"https://example.com/{name}",
        "outputPath": rf"C:\Downloads\{name}",
        "outputFolder": r"C:\Downloads",
        "provider": provider,
        "status": status,
        "progress": 50.0,
        "receivedBytes": 500,
        "fileSize": size,
        "speedBps": 100,
        "etaSecs": 5,
        "activeWorkers": 2,
        "requestedWorkers": 8,
        "generation": gen,
        "supportsRange": supportsRange,
        "canPause": status == "running",
        "canOpenFile": status == "completed",
        "canOpenFolder": True,
        "createdAt": 1700000000,
        "completedAt": None,
        "activeRoute": "direct",
        "headers": {"referer": "https://example.com"},
        "segments": segments if segments is not None else [],
        "lastError": None,
        "categoryId": categoryId,
    }


def _pump(qapp, predicate, timeout=2.0):
    deadline = time.monotonic() + timeout
    while not predicate() and time.monotonic() < deadline:
        qapp.processEvents()
        time.sleep(0.01)
    qapp.processEvents()


def test_category_service_crud_matching_and_remote_apply(qapp, tmp_path: Path):
    prevEnabled = cfg.isCategoryEnabled.value
    prevFolder = cfg.downloadFolder.value
    prevRules = cfg.categoryRules.value
    try:
        cfg.set(cfg.downloadFolder, str(tmp_path), save=False)
        cfg.set(cfg.categoryRules, [], save=False)
        svc = RsCategoryService()
        assert len(svc.categories()) >= 8
        assert svc.matchByName("bundle.tar.gz") == "cat_archive"
        assert svc.matchByName("movie.MKV") == "cat_video"
        assert svc.matchByName(".env") == ""

        events = []
        svc.categoriesChanged.connect(lambda: events.append(True))

        custom = Category(categoryId="cat_custom", name="ISO", icon="DISC", extensions=["iso"], folder="{default}/ISO")
        svc.addCategory(custom)
        assert svc.categoryById("cat_custom") is not None
        assert Path(svc.folderOf("cat_custom")) == tmp_path / "ISO"

        svc.updateCategory(Category(categoryId="cat_custom", name="ImagesISO", icon="DISC", extensions=["iso2"], folder="{default}/ISO2"))
        assert svc.categoryById("cat_custom").name == "ImagesISO"
        svc.reorder(["cat_custom", *[c.categoryId for c in svc.categories() if c.categoryId != "cat_custom"]])
        assert svc.categories()[0].categoryId == "cat_custom"
        svc.removeCategory("cat_custom")
        assert svc.categoryById("cat_custom") is None

        # outputFolderOf respects isCategoryEnabled and explicit "" uncategorized override
        cfg.set(cfg.isCategoryEnabled, False, save=False)
        draft = RsTask("d1", name="clip.mp4", outputFolder=tmp_path, isDraft=True)
        assert draft.category is None
        assert svc.outputFolderOf(draft) == (None, tmp_path)

        cfg.set(cfg.isCategoryEnabled, True, save=False)
        assert svc.outputFolderOf(draft) == ("cat_video", tmp_path / "Video")
        draft.category = ""
        assert svc.outputFolderOf(draft) == ("", tmp_path)

        # Remote rule replacement updates without requiring manual save
        before = len(events)
        svc.applyRemoteRules([{"categoryId": "cat_r", "name": "Remote", "icon": "TAG", "extensions": ["xyz"], "folder": "{default}/R"}])
        assert len(events) == before + 1
        assert [c.categoryId for c in svc.categories()] == ["cat_r"]
        assert svc.matchByName("a.xyz") == "cat_r"

        svc.reset()
        assert svc.categoryById("cat_video") is not None
    finally:
        cfg.set(cfg.isCategoryEnabled, prevEnabled, save=False)
        cfg.set(cfg.downloadFolder, prevFolder, save=False)
        cfg.set(cfg.categoryRules, prevRules, save=False)


def test_config_bridge_extended_sync_language_and_header_sanitization(qapp):
    prevLang = cfg.language.value
    prevPresets = cfg.headersPresets.value
    prevCurPreset = cfg.currentHeadersPreset.value
    prevCatEnabled = cfg.isCategoryEnabled.value
    prevCatRules = cfg.categoryRules.value
    prevPreserve = cfg.shouldPreserveLastModified.value
    prevClean = cfg.shouldRemoveMissingTasks.value
    prevReuse = cfg.shouldUseLastFolder.value
    try:
        ipc = _FakeIpc()
        cat = RsCategoryService()
        bridge = ConfigBridge(ipc, cfg, onCategoriesRemote=cat.applyRemoteRules)

        remote = defaultAppConfig(
            preserveModified=True,
            cleanMissing=True,
            reuseFolder=True,
            language="en",
            categories={
                "enabled": True,
                "rules": [{"categoryId": "cat_docs", "name": "Docs", "icon": "DOCUMENT", "extensions": ["pdf"], "folder": "{default}/Docs"}],
            },
            network={
                "headerPresets": [{"name": "Clean", "headers": {"user-agent": "Ghost/1.0"}}],
                "activeHeaderPreset": "Clean",
                "sitePresets": [{"name": "S1", "enabled": True, "hosts": ["example.com"], "headerPreset": "KeepMe"}],
            },
        )
        remote["network"]["headerPresets"].append({"name": "KeepMe", "headers": {"accept": "*/*"}})

        cfg.set(cfg.language, "ja_JP", save=False)
        bridge.applyRemote(remote, 1)
        assert cfg.isCategoryEnabled.value is True
        assert [c.categoryId for c in cat.categories()] == ["cat_docs"]
        assert cfg.shouldPreserveLastModified.value is True
        assert cfg.shouldRemoveMissingTasks.value is True
        assert cfg.shouldUseLastFolder.value is True
        # Non-en/zh locale ("ja_JP") must NOT be clobbered by daemon "en"
        assert cfg.language.value == "ja_JP"
        assert cfg.headersPresets.value[0]["name"] == "Clean"
        assert cfg.currentHeadersPreset.value == 0
        assert ipc.calls == []

        # Daemon pushing "zh-CN" updates UI locale
        bridge.onConfigChanged({**remote, "language": "zh-CN"}, 2)
        assert cfg.language.value == "zh_CN"

        # Local edits map cleanly and sanitize unsupported/invalid headers
        cfg.set(cfg.isCategoryEnabled, False, save=False)
        cfg.set(cfg.shouldPreserveLastModified, False, save=False)
        cfg.set(cfg.shouldRemoveMissingTasks, False, save=False)
        cfg.set(cfg.shouldUseLastFolder, False, save=False)
        cfg.set(cfg.language, "zh_TW", save=False)
        dirtyPresets = [
            {
                "name": "  My\x00Preset " + "A" * 120,
                "headers": {
                    "accept": "*/*",
                    "cookie": "secret=1",
                    "accept-encoding": "gzip",
                    "user-agent": "x" * 600,
                    "pragma": "no-cache\n",
                    "dnt": "1",
                    "cache-control": "café",
                },
            },
            {"name": "my\x00preset " + "a" * 120, "headers": {"accept": "text/plain"}},
        ]
        cfg.set(cfg.headersPresets, dirtyPresets, save=False)
        cfg.set(cfg.currentHeadersPreset, 0, save=False)
        bridge.flush()

        assert len(ipc.calls) == 1
        cmd, payload = ipc.calls[0]
        assert cmd == "SaveConfig"
        sent = payload["config"]
        assert sent["categories"]["enabled"] is False
        assert sent["preserveModified"] is False
        assert sent["cleanMissing"] is False
        assert sent["reuseFolder"] is False
        assert sent["language"] == "zh-CN"
        presets = sent["network"]["headerPresets"]
        assert any(p["name"] == "KeepMe" for p in presets)
        first = presets[0]
        assert len(first["name"].encode("utf-8")) <= 96
        assert "\x00" not in first["name"]
        assert first["headers"] == {"accept": "*/*", "pragma": "no-cache", "dnt": "1"}
        assert sent["network"]["activeHeaderPreset"] == first["name"]
    finally:
        cfg.set(cfg.language, prevLang, save=False)
        cfg.set(cfg.headersPresets, prevPresets, save=False)
        cfg.set(cfg.currentHeadersPreset, prevCurPreset, save=False)
        cfg.set(cfg.isCategoryEnabled, prevCatEnabled, save=False)
        cfg.set(cfg.categoryRules, prevCatRules, save=False)
        cfg.set(cfg.shouldPreserveLastModified, prevPreserve, save=False)
        cfg.set(cfg.shouldRemoveMissingTasks, prevClean, save=False)
        cfg.set(cfg.shouldUseLastFolder, prevReuse, save=False)


def test_task_category_tristate_add_conflict_and_edit_transfer(qapp, tmp_path: Path):
    prevEnabled = cfg.isCategoryEnabled.value
    prevFolder = cfg.downloadFolder.value
    prevRules = cfg.categoryRules.value
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        cfg.set(cfg.downloadFolder, str(tmp_path), save=False)
        cfg.set(cfg.categoryRules, [], save=False)
        cat = RsCategoryService()
        ipc = _FakeIpc()
        svc = RsTaskService(ipc, RsSpeedMeter(), runner, categoryService=cat)

        # applySummary populates categoryId & canEdit and emits taskChanged on category update
        changed = []
        svc.taskChanged.connect(lambda t: changed.append((t.taskId, t.category, t.canEdit)))
        svc.applySnapshot([
            _summary("t1", "running", categoryId="cat_video", provider="direct"),
            _summary("t2", "completed", categoryId="cat_archive", provider="direct"),
            _summary("t3", "running", categoryId=None, provider="ftp"),
            _summary("t4", "pausing", categoryId=None, provider="direct"),
        ], [], 0, 1)
        t1 = svc.taskById("t1")
        assert t1.category == "cat_video" and t1.canEdit is True
        assert svc.taskById("t2").canEdit is False
        assert svc.taskById("t3").canEdit is False
        assert svc.taskById("t4").canEdit is False

        svc.applySnapshot([_summary("t1", "running", categoryId="cat_audio", provider="direct")], [], 0, 1)
        assert ("t1", "cat_audio", True) in changed

        # Tri-state CreateTransfer and ConfirmDraft
        cfg.set(cfg.isCategoryEnabled, True, save=False)
        videoDir = tmp_path / "Video"
        videoDir.mkdir()
        (videoDir / "movie.mp4").write_bytes(b"123")

        autoDraft = RsTask("p1", name="movie.mp4", url="https://example.com/movie.mp4", outputFolder=tmp_path, isDraft=True)
        assert svc.probeConflict(autoDraft) == videoDir / "movie.mp4"
        svc.add(autoDraft)
        assert ipc.calls[-1][0] == "CreateTransfer"
        assert ipc.calls[-1][1]["spec"]["folder"] == str(videoDir)
        assert ipc.calls[-1][1]["options"] == {"categoryId": "cat_video"}

        explicitEmpty = RsTask("p2", name="movie.mp4", url="https://example.com/movie.mp4", outputFolder=tmp_path, isDraft=True)
        explicitEmpty.category = ""
        assert svc.probeConflict(explicitEmpty) is None
        svc.add(explicitEmpty)
        assert ipc.calls[-1][1]["spec"]["folder"] == str(tmp_path)
        assert ipc.calls[-1][1]["options"] == {"categoryId": ""}

        cfg.set(cfg.isCategoryEnabled, False, save=False)
        noCat = RsTask("p3", name="movie.mp4", url="https://example.com/movie.mp4", outputFolder=tmp_path, isDraft=True)
        svc.add(noCat)
        assert "categoryId" not in ipc.calls[-1][1]["options"]

        cfg.set(cfg.isCategoryEnabled, True, save=False)
        remoteDraft = RsTask.fromDraft({"draftId": "drf_1", "taskId": "tsk_d", "url": "https://example.com/a.mp4", "suggestedName": "a.mp4", "outputFolder": str(tmp_path), "workers": 4})
        assert remoteDraft.category is None
        svc.add(remoteDraft)
        assert ipc.calls[-1][0] == "ConfirmDraft"
        assert ipc.calls[-1][1]["folder"] == str(videoDir)
        assert ipc.calls[-1][1]["categoryId"] == "cat_video"

        # EditTransfer filters managed headers & clears headers on cross-origin change
        svc.edit(t1, {"subworkerCount": 12, "headers": {"accept-encoding": "gzip", "referer": "https://example.com"}})
        cmd, payload = ipc.calls[-1]
        assert cmd == "EditTransfer"
        assert payload["taskId"] == "t1"
        assert payload["expectedGeneration"] == 1
        assert payload["edit"] == {
            "url": "https://example.com/clip.mp4",
            "workers": 12,
            "resume": True,
            "headers": {"referer": "https://example.com"},
        }

        svc.edit(t1, {"url": "https://cdn.other.org/clip.mp4", "subworkerCount": 6, "headers": {"authorization": "Bearer x"}})
        assert ipc.calls[-1][1]["edit"]["headers"] == {}

        # Edit IPC error emits editFailed + commandFailed
        editErrors = []
        cmdErrors = []
        svc.editFailed.connect(lambda t, e: editErrors.append((t.taskId, str(e))))
        svc.commandFailed.connect(lambda e: cmdErrors.append(str(e)))
        ipc.responses["EditTransfer"] = IpcCommandError("edit_failed", "bad url")
        svc.edit(t1, {"subworkerCount": 4})
        _pump(qapp, lambda: len(editErrors) == 1 and len(cmdErrors) == 1)
        assert "bad url" in editErrors[0][1]
    finally:
        cfg.set(cfg.isCategoryEnabled, prevEnabled, save=False)
        cfg.set(cfg.downloadFolder, prevFolder, save=False)
        cfg.set(cfg.categoryRules, prevRules, save=False)
        runner.stop()


def test_plan_service_and_session_clipboard_route(qapp, monkeypatch):
    monkeypatch.setattr("app.rs_bridge.session.raiseWindow", lambda _w: None)
    prevAsk = cfg.isClipboardRequestEnabled.value
    prevPresets = cfg.headersPresets.value
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        cfg.set(cfg.headersPresets, [{"name": "Default", "headers": {"user-agent": "Test"}}], save=False)
        ipc = _FakeIpc()
        ipc.responses["Schedule"] = lambda d: {"type": "ScheduleStatus", "data": {"action": d["action"], "path": d["path"], "remaining": None}}
        ipc.responses["CancelSchedule"] = {"type": "ScheduleStatus", "data": {"action": "", "path": None, "remaining": None}}
        ipc.responses["ScheduleStatus"] = {"type": "ScheduleStatus", "data": {"action": "sleep", "path": None, "remaining": 45}}

        plan = RsPlanService(ipc, runner)
        changes = []
        plan.changed.connect(lambda: changes.append((plan.action, plan.filePath, plan.remaining)))

        plan.set(PlanAction.SHUTDOWN)
        assert ipc.calls[-1] == ("Schedule", {"action": "shutdown", "path": None, "delaySeconds": 60})
        assert plan.action == PlanAction.SHUTDOWN
        plan.clear()
        assert ipc.calls[-1] == ("CancelSchedule", None)
        assert plan.action is None

        plan.syncFromDaemon()
        _pump(qapp, lambda: plan.action == PlanAction.SLEEP and plan.remaining == 45)

        # Error rolls back plan state
        ipc.responses["Schedule"] = IpcCommandError("schedule_action", "denied")
        errs = []
        plan.commandFailed.connect(lambda e: errs.append(str(e)))
        plan.set(PlanAction.OPEN_FILE, r"C:\a.exe")
        _pump(qapp, lambda: bool(errs))
        assert plan.action == PlanAction.SLEEP

        # Session wires plan sync & ScheduleStatus events & UiRoute::Clipboard
        cat = RsCategoryService()
        meter = RsSpeedMeter()
        taskSvc = RsTaskService(ipc, meter, runner, categoryService=cat)
        browserSvc = RsBrowserService(ipc, coroutineRunner=runner)
        cfgBridge = ConfigBridge(ipc, cfg, onCategoriesRemote=cat.applyRemoteRules)
        featSvc = RsFeatureService(ipc, taskSvc, cat, runner, cfgBridge)
        session = RsAppSession(qapp, ipc, taskSvc, featSvc, browserSvc, cat, meter, cfgBridge, runner, plan=plan)
        session._mainEverShown = True

        fakeWin = Mock()
        fakeWin.isVisible.return_value = True
        fakeWin.isMinimized.return_value = False
        session._window = fakeWin
        ipc.responses["ScheduleStatus"] = {"type": "ScheduleStatus", "data": {"action": "quit", "path": None, "remaining": 30}}
        session._onStateReceived(defaultAppState())
        _pump(qapp, lambda: plan.action == PlanAction.QUIT and plan.remaining == 30)

        ipc.eventReceived.emit("ScheduleStatus", {"action": "restart", "path": None, "remaining": 12}, None)
        assert plan.action == PlanAction.RESTART and plan.remaining == 12

        # Clipboard route when main window visible
        ipc.responses["UseClipboard"] = {"type": "ClipboardLink", "data": "https://example.com/clip.zip"}
        cfg.set(cfg.isClipboardRequestEnabled, False, save=False)
        session.handleRoute({"kind": "clipboard"}, routeId=9)
        _pump(qapp, lambda: fakeWin.addUrls.called)
        fakeWin.addUrls.assert_called_once_with(["https://example.com/clip.zip"])
        assert ("RouteHandled", {"routeId": 9}) in ipc.calls

        # Clipboard route when hidden + ask enabled -> standalone draft dialog
        session._window = None
        cfg.set(cfg.isClipboardRequestEnabled, True, save=False)
        ipc.responses["UseClipboard"] = {"type": "ClipboardLink", "data": "https://example.com/ask.zip"}
        session.handleRoute({"kind": "clipboard"})
        _pump(qapp, lambda: session._standaloneDraftDialog is not None and session._standaloneDraftDialog.isActive)
        assert "https://example.com/ask.zip" in session._standaloneDraft.urls()

        session._standaloneDraftDialog.deleteLater()
        session._standaloneHost.deleteLater()
        session.deleteLater()
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    finally:
        cfg.set(cfg.isClipboardRequestEnabled, prevAsk, save=False)
        cfg.set(cfg.headersPresets, prevPresets, save=False)
        runner.stop()


def test_feature_service_match_cards_and_live_edit_dialog(qapp):
    prevPresets = cfg.headersPresets.value
    prevCatEnabled = cfg.isCategoryEnabled.value
    prevCatRules = cfg.categoryRules.value
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        cfg.set(cfg.headersPresets, [{"name": "Default", "headers": {"user-agent": "Test"}}], save=False)
        cfg.set(cfg.isCategoryEnabled, True, save=False)
        cfg.set(cfg.categoryRules, [], save=False)
        ipc = _FakeIpc()
        cat = RsCategoryService()
        taskSvc = RsTaskService(ipc, RsSpeedMeter(), runner, categoryService=cat)
        cfgBridge = ConfigBridge(ipc, cfg, onCategoriesRemote=cat.applyRemoteRules)
        featSvc = RsFeatureService(ipc, taskSvc, cat, runner, cfgBridge)

        for ok in (
            "ftp://example.com/a",
            "ftps://example.com/a",
            "http://example.com/a",
            "https://example.com/a",
            "thunder://QUFodHRwOi8vZXhhbXBsZS5jb20vYVpaw==",
            "flashget://W0ZMQVNIR0VUXWh0dHA6Ly9leGFtcGxlLmNvbS9hW0ZMQVNIR0VUXQ==",
            "qqdl://aHR0cDovL2V4YW1wbGUuY29tL2E=",
            "arxiv:2301.00001",
        ):
            assert featSvc.match(ok), ok
        for bad in ("ftp://example.com/", "mailto:a@b.com", "arxiv:", "not-a-url"):
            assert not featSvc.match(bad), bad

        taskSvc.applySnapshot([
            _summary("r1", "running", categoryId="cat_video", size=1000, supportsRange=True, segments=[
                {"start": 0, "pos": 250, "end": 500, "active": True},
                {"start": 200, "pos": 400, "end": 600, "active": False},
            ]),
            _summary("r2", "completed", categoryId="cat_video", size=0, supportsRange=False),
        ], [], 0, 1)
        r1 = taskSvc.taskById("r1")
        r2 = taskSvc.taskById("r2")

        card1 = featSvc.taskCard(r1)
        assert isinstance(card1, RsTaskCard)
        assert isinstance(card1.progressBar, RsSegmentedProgressBar)
        card1.refresh(force=True)
        assert card1.progressBar._spans == [(0.0, 400.0)]
        card1.progressBar.pause()
        assert card1.progressBar.barColor() is not None
        card1.progressBar.setError(True)

        # Remote context menu exposes Edit action for editable tasks
        menu = card1.createContextMenu()
        editText = QCoreApplication.translate("TaskCard", "编辑任务参数...")
        assert any(a.text() == editText for a in menu.actions())

        # editCards + createEditDialog (MaskDialogBase expects a parent widget)
        from PySide6.QtWidgets import QWidget
        host = QWidget()
        host.resize(800, 600)
        assert len(featSvc.editCards(r1, host)) == 3
        dlg = featSvc.createEditDialog(r1, host)
        assert isinstance(dlg, LiveEditDialog)
        dlg.deleteLater()
        assert featSvc.createEditDialog(r2, host) is None

        card2 = featSvc.taskCard(r2)
        assert type(card2) is TaskCard

        # TaskCard refreshes category icon when category changes
        r1.category = "cat_video"
        card1.refresh()
        assert card1._lastCategory == "cat_video"
        assert card1.nameLabel.icon is not None
        r1.category = ""
        card1.refresh()
        assert card1._lastCategory == ""
        assert card1.nameLabel.icon is None
        r1.category = "cat_video"

        # TaskDrawer InfoCard refreshes category text & visibility
        info = InfoCard(r1, cat, host)
        info.refresh()
        assert info.categoryRow.valueText.text() != ""
        r1.category = ""
        info.refresh()
        assert info.categoryRow.valueText.text() == QCoreApplication.translate("InfoCard", "未分类")

        # TaskPage category filter triggers live refresh on taskChanged
        r1.category = "cat_video"
        page = TaskPage(taskSvc, featSvc, cat, RsSpeedMeter())
        page.setCategoryFilter("cat_video")
        assert page._displayOrder == ["r1", "r2"]
        r1.category = "cat_audio"
        taskSvc.taskChanged.emit(r1)
        qapp.processEvents()
        assert page._displayOrder == ["r2"]

        for w in (card1, card2, info, page, menu, host):
            w.deleteLater()
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    finally:
        cfg.set(cfg.headersPresets, prevPresets, save=False)
        cfg.set(cfg.isCategoryEnabled, prevCatEnabled, save=False)
        cfg.set(cfg.categoryRules, prevCatRules, save=False)
        runner.stop()
