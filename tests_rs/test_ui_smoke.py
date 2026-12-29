from __future__ import annotations

import asyncio
import json
import os
import sys
import time
from concurrent.futures import Future
from pathlib import Path
from types import SimpleNamespace

from PySide6.QtCore import QCoreApplication, QEvent, QObject, QTimer, QTranslator, Qt, Signal
from PySide6.QtTest import QTest
from qfluentwidgets import InfoBar, SettingCard

from app.config.cfg import cfg
from app.rs_bridge import (
    ConfigBridge,
    RsAria2Stub,
    RsBrowserService,
    RsCategoryService,
    RsFeatureService,
    RsSpeedMeter,
    RsTaskService,
)
from app.rs_bridge.ipc import IpcCommandError
from app.services.coroutine_runner import CoroutineRunner
from app.startup import loadResources
from app.view.cards.draft_cards import DraftCard
from app.view.components.option_cards import SubworkerCountCard
from app.view.components.setting_cards import SpinBoxSettingCard
from app.view.pages.pack_page import PackPage
from app.view.pages.setting_page import SettingPage
from app.view.windows.main_window import MainWindow
from app.view.shell.clipboard_listener import ClipboardListener
from tests_rs.conftest import defaultAppConfig, defaultAppState

BANNED_MODULES = (
    "app.client",
    "app.engine",
    "app.services.task_service",
    "app.services.browser_service",
    "app.services.feature_service",
    "app.services.update_service",
    "wreq",
    "libtorrent",
    "aioftp",
    "websockets",
    "qrcode",
    "desktop_notifier",
    "winloop",
)


class FakeUiIpc(QObject):
    stateReceived = Signal(object)
    eventReceived = Signal(str, object, object)
    shuttingDown = Signal()

    def __init__(self):
        super().__init__()
        self.calls = []
        self.confirmError = None
        self.associations = {"available": True, "conflicted": False, "selected": []}
        self.storageStatus = {"portable": False, "switchable": True, "directory": r"C:\Users\Test\AppData\Local\GhostDownloaderRS"}
        self.rpcStatus = {"enabled": False, "port": 16800, "running": False}

    def request(self, cmd, data=None, *, timeoutMs=10000):
        self.calls.append((cmd, data))
        f = Future()
        if cmd == "ConfirmDraft" and self.confirmError is not None:
            f.set_exception(self.confirmError)
        elif cmd == "Associations":
            change = (data or {}).get("change")
            if change is not None:
                kind, enabled = change
                selected = set(self.associations["selected"])
                if enabled:
                    selected.add(kind)
                else:
                    selected.discard(kind)
                self.associations = {**self.associations, "selected": sorted(selected)}
            f.set_result({"type": "Associations", "data": dict(self.associations)})
        elif cmd == "StorageStatus":
            f.set_result({"type": "StorageStatus", "data": dict(self.storageStatus)})
        elif cmd == "SwitchStorage":
            self.storageStatus = {
                **self.storageStatus,
                "portable": bool((data or {}).get("portable", False)),
            }
            f.set_result({"type": "StorageStatus", "data": dict(self.storageStatus)})
        elif cmd == "RpcStatus":
            f.set_result({"type": "RpcStatus", "data": dict(self.rpcStatus)})
        elif cmd == "ConfigureRpc":
            enabled = bool((data or {}).get("enabled", False))
            port = int((data or {}).get("port") or 16800)
            self.rpcStatus = {"enabled": enabled, "port": port, "running": enabled}
            f.set_result({"type": "RpcStatus", "data": dict(self.rpcStatus)})
        else:
            f.set_result({"type": "Ack", "data": None})
        return f

    def suppressReconnect(self):
        pass

    def stop(self):
        pass


def test_ui_smoke_and_no_banned_imports(qapp, qtTrap, tmp_path):
    loadResources(qapp)
    previousDisplayName = qapp.applicationDisplayName()
    previousMarketNav = cfg.showMarketInNav.value
    previousExpandedGroups = list(cfg.expandedSettingGroups.value)
    cfg.set(cfg.showMarketInNav, True, save=False)
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        ipc = FakeUiIpc()
        meter = RsSpeedMeter()
        cat = RsCategoryService()
        taskSvc = RsTaskService(ipc, meter, runner)
        browserSvc = RsBrowserService(ipc, coroutineRunner=runner)
        cfgBridge = ConfigBridge(ipc, cfg, onPairToken=browserSvc.applyPairToken)
        featSvc = RsFeatureService(ipc, taskSvc, cat, runner, cfgBridge)
        qapp.clipboardListener = ClipboardListener(featSvc.matchPassive, parent=qapp)

        state = defaultAppState(config=defaultAppConfig(
            downloadFolder=str(tmp_path), maxWorkers=48, maxGlobalWorkers=64,
        ), tasks=[{
            "taskId": "t_ui_1",
            "name": "sample.zip",
            "sourceUrl": "https://example.com/sample.zip",
            "outputPath": r"C:\Downloads\sample.zip",
            "outputFolder": r"C:\Downloads",
            "provider": "direct",
            "status": "running",
            "progress": 33.0,
            "receivedBytes": 330,
            "fileSize": 1000,
            "speedBps": 100,
            "etaSecs": 6,
            "activeWorkers": 4,
            "requestedWorkers": 8,
            "generation": 1,
            "supportsRange": True,
            "canPause": True,
            "canOpenFile": False,
            "canOpenFolder": True,
            "createdAt": 1700000000,
            "completedAt": None,
            "activeRoute": "direct",
            "headers": {},
            "segments": [],
            "lastError": None,
        }])
        featSvc.githubConfig.setSites(state["githubSites"])
        cfgBridge.applyRemote(state["config"], 1)
        taskSvc.applySnapshot(state["tasks"], [], 100, 1)

        win = MainWindow(taskSvc, featSvc, browserSvc, RsAria2Stub(), cat, meter, runner, None, None)
        win.setupPacks()
        assert win.windowTitle() == "Ghost Downloader RS"

        # Pump TaskPage refresh
        qapp.processEvents()
        time.sleep(0.05)
        qapp.processEvents()

        # Construct TaskCard & TaskDrawer directly against stable RsTask
        task = taskSvc.taskById("t_ui_1")
        card = featSvc.taskCard(task, win)
        card.refresh(force=True)
        drawer = featSvc.createTaskDrawer(task, win)
        drawer.close()

        # Deferred SettingPage construction including virtual GitHub/HF packs
        win.show()
        QTest.mouseClick(win.navigationInterface.widget("SettingPage"), Qt.MouseButton.LeftButton)
        settingWrapper = win._pages["SettingPage"]
        deadline = time.monotonic() + 5.0
        while getattr(settingWrapper, "_loadingView", None) is not None and time.monotonic() < deadline:
            qapp.processEvents()
            time.sleep(0.01)
        assert getattr(settingWrapper, "_loadingView", None) is None
        limits = {card.titleLabel.text(): card.spinBox for card in settingWrapper.findChildren(SpinBoxSettingCard)}
        assert limits[QCoreApplication.translate("SettingPage", "单任务连接上限")].value() == 48
        assert limits[QCoreApplication.translate("SettingPage", "全局连接预算")].value() == 64
        limits[QCoreApplication.translate("SettingPage", "全局连接预算")].setValue(80)
        limits[QCoreApplication.translate("SettingPage", "全局连接预算")].editingFinished.emit()
        cfgBridge.flush()
        savedConfig = next(data["config"] for cmd, data in ipc.calls if cmd == "SaveConfig")
        assert savedConfig["maxGlobalWorkers"] == 80

        settings = settingWrapper.findChild(SettingPage)
        nav = win.navigationInterface
        switch = settings.showMarketInNavCard.switchButton.indicator
        settings.personalGroup.setCollapsed(False, animate=False)
        qapp.processEvents()
        settings.scrollArea.ensureWidgetVisible(switch)
        qapp.processEvents()
        assert switch.isVisible() and switch.isChecked()
        QTest.mouseClick(switch, Qt.MouseButton.LeftButton)
        assert not cfg.showMarketInNav.value
        assert "PackPage" not in nav.items
        assert json.loads(Path(cfg.file).read_text(encoding="utf-8"))["Market"]["ShowInNav"] is False

        settings.aboutGroup.setCollapsed(False, animate=False)
        qapp.processEvents()
        packButton = settings.packInfoCard.button
        settings.scrollArea.ensureWidgetVisible(packButton)
        qapp.processEvents()
        assert packButton.isVisible()
        QTest.mouseClick(packButton, Qt.MouseButton.LeftButton)
        market = win.stackedWidget.currentWidget()
        assert isinstance(market, PackPage)
        assert market.contentStack.currentWidget() is market.installedStack
        assert set(market.installedCards) == set(featSvc.pages())
        assert "PackPage" not in nav.items

        QTest.mouseClick(nav.widget("SettingPage"), Qt.MouseButton.LeftButton)
        settings.scrollArea.ensureWidgetVisible(switch)
        qapp.processEvents()
        QTest.mouseClick(switch, Qt.MouseButton.LeftButton)
        assert cfg.showMarketInNav.value
        assert nav.topLayout.itemAt(2).widget() is nav.widget("PackPage")

        dialog = win._draftDialog
        connectionCard = dialog.findChild(SubworkerCountCard)
        assert connectionCard.titleLabel.text() == QCoreApplication.translate("SubworkerCountCard", "起始连接数参考上限")
        assert connectionCard.slider.value() == 8
        assert connectionCard.slider.maximum() == 48
        cfgBridge.onConfigChanged({**state["config"], "autoSpeedup": False}, 2)
        assert connectionCard.titleLabel.text() == QCoreApplication.translate("SubworkerCountCard", "固定连接数目标")

        # Route an extension draft with a warning and confirm its edited worker count.
        from app.rs_bridge.session import RsAppSession
        session = RsAppSession(qapp, ipc, taskSvc, featSvc, browserSvc, cat, meter, cfgBridge, runner)
        assert qapp.applicationDisplayName() == "Ghost Downloader RS"
        session._mainEverShown = True  # Prevent auto-quit during unit test
        url = "https://example.com/taken.zip"
        reason = "默认保存目录不可用，请重新选择"
        ipc.eventReceived.emit("DraftsChanged", [{
            "draftId": "drf_smoke", "url": url, "suggestedName": "taken.zip",
            "outputFolder": str(tmp_path), "workers": 5, "reason": reason,
        }], None)
        ipc.eventReceived.emit("ShowOrFocusUi", {
            "routeId": 11, "route": {"kind": "draft", "id": "drf_smoke"},
        }, None)
        qapp.processEvents()
        standalone = session._standaloneDraftDialog
        assert standalone.isActive
        reasonLabel = standalone.draftGroup.findChild(DraftCard).reasonLabel
        assert reasonLabel.isVisible() and reasonLabel.text() == reason
        standalone.optionGroup.findChild(SubworkerCountCard).slider.setValue(36)
        ipc.confirmError = IpcCommandError("invalid_folder", "保存目录不可写")
        standalone._accept()
        qapp.processEvents()
        confirmed = next(data for cmd, data in ipc.calls if cmd == "ConfirmDraft")
        assert confirmed["workers"] == 36
        assert standalone.isActive
        errorBar = standalone._standaloneWrapper.findChild(InfoBar)
        assert errorBar.isVisible() and "保存目录不可写" in errorBar.contentLabel.text()
        ipc.confirmError = None
        standalone._accept()
        qapp.processEvents()
        assert not standalone.isActive

        # The route id is the daemon handle, distinct from the extension request id.
        pair = {
            "requestId": "req_smoke", "handle": "h_smoke", "peerAddress": "127.0.0.1:12345",
            "extensionVersion": "3.0.2", "clientKind": "chromium",
        }
        route = {"routeId": 12, "route": {"kind": "pair", "id": "h_smoke"}}
        session._window = win
        ipc.eventReceived.emit("Toast", {"message": "test notice"}, None)
        assert any(
            bar.titleLabel.text() == "Ghost Downloader RS" and bar.contentLabel.text() == "test notice"
            for bar in win.findChildren(InfoBar)
        )
        ipc.eventReceived.emit("PairRequestChanged", pair, None)
        ipc.eventReceived.emit("ShowOrFocusUi", route, None)
        assert session._pairDialog.isVisible()
        assert "Ghost Downloader RS" in session._pairDialog.contentLabel.text()
        session._pairDialog.accept()
        assert ("ApprovePair", {"handle": "h_smoke"}) in ipc.calls
        ipc.eventReceived.emit("ShowOrFocusUi", route, None)
        ipc.eventReceived.emit("PairRequestChanged", None, None)
        assert session._pairDialog is None
        assert not any(cmd == "RejectPair" for cmd, _ in ipc.calls)
        qapp.processEvents()
        if session._standaloneHost is not None:
            session._standaloneHost.deleteLater()

        win.deleteLater()
        qapp.processEvents()
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)

        # Assert zero banned backend modules entered sys.modules
        loaded_banned = [m for m in BANNED_MODULES if m in sys.modules]
        assert not loaded_banned, f"Banned backend modules imported: {loaded_banned}"
    finally:
        runner.stop()
        qapp.setApplicationDisplayName(previousDisplayName)
        cfg.set(cfg.showMarketInNav, previousMarketNav, save=False)
        cfg.set(cfg.expandedSettingGroups, previousExpandedGroups, save=False)


def test_rs_setting_names_keep_existing_english_translations(qapp):
    translator = QTranslator()
    qm = Path(__file__).resolve().parents[1] / "app" / "assets" / "i18n" / "gd3.en_US.qm"
    assert translator.load(str(qm))
    assert qapp.installTranslator(translator)
    page = SettingPage(None, None, None, None, None, SimpleNamespace(isRemote=True), None)
    try:
        page._initSoftwareGroup()
        page._initAboutGroup()
        assert page.autoRunCard.contentLabel.text() == "Start Ghost Downloader RS minimized on system startup"
        assert page.feedbackCard.contentLabel.text().startswith("Help improve Ghost Downloader RS by providing feedback")
        assert any(
            card.contentLabel.text().startswith("Ghost Downloader RS v")
            and "(based on Ghost-Downloader-3 GPL-3.0)" in card.contentLabel.text()
            for card in page.aboutGroup.findChildren(SettingCard)
        )
    finally:
        page.deleteLater()
        qapp.removeTranslator(translator)


def test_remote_setting_page_under_en_us_locale(qapp, qtTrap):
    translator = QTranslator()
    qm = Path(__file__).resolve().parents[1] / "app" / "assets" / "i18n" / "gd3.en_US.qm"
    assert translator.load(str(qm))
    assert qapp.installTranslator(translator)
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        ipc = FakeUiIpc()
        meter = RsSpeedMeter()
        cat = RsCategoryService()
        taskSvc = RsTaskService(ipc, meter, runner, categoryService=cat)
        browserSvc = RsBrowserService(ipc, coroutineRunner=runner)
        cfgBridge = ConfigBridge(ipc, cfg, onPairToken=browserSvc.applyPairToken, onCategoriesRemote=cat.applyRemoteRules)
        featSvc = RsFeatureService(ipc, taskSvc, cat, runner, cfgBridge)
        page = SettingPage(featSvc, browserSvc, RsAria2Stub(), runner, cat, taskSvc, None)
        for step in page.buildSteps():
            step()
        qapp.processEvents()
        trSetting = lambda s: QCoreApplication.translate("SettingPage", s)
        titles = {card.titleLabel.text() for card in page.findChildren(SettingCard)}
        assert hasattr(page, "categoryRulesCard")
        for key in (
            "保留文件修改时间",
            "自动移除缺失的任务",
            "显示系统托盘图标",
            "允许浏览器扩展唤醒",
            "通知方式",
            "下载完成提示音",
            "数据存储模式",
            "启用 Aria2 RPC 兼容",
        ):
            assert trSetting(key) in titles
        assert trSetting("模拟浏览器指纹") not in titles
        page.deleteLater()
        qapp.processEvents()
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    finally:
        runner.stop()
        qapp.removeTranslator(translator)


def test_remote_setting_page_parity_and_session_extra_fields(qapp, qtTrap, tmp_path, monkeypatch):
    loadResources(qapp)
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        ipc = FakeUiIpc()
        ipc.associations = {"available": True, "conflicted": False, "selected": ["app"]}
        ipc.rpcStatus = {"enabled": True, "port": 16801, "running": True}
        meter = RsSpeedMeter()
        cat = RsCategoryService()
        taskSvc = RsTaskService(ipc, meter, runner)
        browserSvc = RsBrowserService(ipc, coroutineRunner=runner)
        cfgBridge = ConfigBridge(ipc, cfg, onPairToken=browserSvc.applyPairToken)
        featSvc = RsFeatureService(ipc, taskSvc, cat, runner, cfgBridge)

        from app.rs_bridge.session import RsAppSession
        session = RsAppSession(qapp, ipc, taskSvc, featSvc, browserSvc, cat, meter, cfgBridge, runner)
        # Extra AppState fields (idleSecs, hideTrayIcon, autoExitIdle, etc.) must hydrate cleanly
        extraState = defaultAppState(
            idleSecs=42,
            autoExitIdle=True,
            config=defaultAppConfig(
                downloadFolder=str(tmp_path),
                hideTrayIcon=True,
                autoExitIdle=True,
                idleExitSecs=23,
                closeAction="background",
                noticeMode="system",
                notifyComplete=True,
                noticeSound=True,
                clipboardSuggestions=True,
                clipboardInspect=True,
            ),
        )
        session._onStateReceived(extraState)
        assert cfg.shouldShowTrayIcon.value is False
        assert cfg.isNoticeSoundEnabled.value is True

        page = SettingPage(featSvc, browserSvc, RsAria2Stub(), runner, cat, taskSvc, None)
        for step in page.buildSteps():
            step()
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and not (
            any(cmd == "Associations" for cmd, _ in ipc.calls)
            and any(cmd == "StorageStatus" for cmd, _ in ipc.calls)
            and any(cmd == "RpcStatus" for cmd, _ in ipc.calls)
        ):
            qapp.processEvents()
            time.sleep(0.01)
        qapp.processEvents()
        time.sleep(0.02)
        qapp.processEvents()

        # Verify all unhidden groups and cards exist (locale-independent)
        assert hasattr(page, "categoryRulesCard")
        assert hasattr(page, "urlSchemeCard")
        assert hasattr(page, "aria2RpcGroup")
        assert hasattr(page, "aria2EnableCard")
        assert hasattr(page, "aria2PortCard")
        assert hasattr(page, "aria2TokenCard")
        assert hasattr(page, "migrateCard")
        assert hasattr(page, "clipboardAskCard")
        assert page.idleExitSpin.value() == 23 and page.idleExitSpin.isEnabled()
        assert (page.idleExitSpin.minimum(), page.idleExitSpin.maximum()) == (1, 3600)
        page.idleExitSpin.setValue(cfg.idleExitSecs.defaultValue)
        assert cfg.idleExitSecs.value == 15
        page.autoExitCard.switchButton.setChecked(False)
        assert not cfg.shouldAutoExitIdle.value and not page.idleExitSpin.isEnabled()
        QTest.qWait(250)
        page.autoExitCard.switchButton.setChecked(True)
        assert cfg.shouldAutoExitIdle.value
        assert page.idleExitSpin.isEnabled() and page.idleExitSpin.value() == 15
        if directory := os.environ.get("GHOST_UI_PREVIEW_DIR"):
            page.resize(880, 500)
            page.show()
            collapsed = page.softwareGroup.isCollapsed
            page.softwareGroup.setCollapsed(False, animate=False)
            QTest.qWait(400)
            folder = Path(directory)
            folder.mkdir(parents=True, exist_ok=True)
            assert page.autoExitCard.grab().save(str(folder / "desktop-auto-exit.png"), "PNG")
            page.softwareGroup.setCollapsed(collapsed, animate=False)
            page.hide()
        page.idleExitSpin.setValue(31)
        assert cfg.idleExitSecs.value == 31
        trSetting = lambda s: QCoreApplication.translate("SettingPage", s)
        titles = {card.titleLabel.text() for card in page.findChildren(SettingCard)}
        assert trSetting("保留文件修改时间") in titles
        assert trSetting("自动移除缺失的任务") in titles
        assert trSetting("显示系统托盘图标") in titles
        assert trSetting("允许浏览器扩展唤醒") in titles
        assert trSetting("通知方式") in titles
        assert trSetting("下载完成提示音") in titles
        assert trSetting("数据存储模式") in titles
        assert trSetting("启用 Aria2 RPC 兼容") in titles
        assert trSetting("模拟浏览器指纹") not in titles

        # Hydration must NOT echo back mutating Associations or ConfigureRpc calls
        assert [data for cmd, data in ipc.calls if cmd == "Associations"] == [{"change": None}]
        assert not any(cmd == "ConfigureRpc" for cmd, _ in ipc.calls)
        assert cfg.isUrlSchemeRegistered.value is True
        assert cfg.isAria2RpcEnabled.value is True
        assert cfg.aria2RpcPort.value == 16801
        assert "16801" in page.aria2EnableCard.contentLabel.text()
        assert page.migrateCard.button.isEnabled()

        # Toggle URL scheme association in remote mode -> sends Associations(["app", False])
        page.urlSchemeCard.setValue(False)
        qapp.processEvents()
        assert ("Associations", {"change": ["app", False]}) in ipc.calls

        # Change Aria2 RPC port in remote mode -> sends ConfigureRpc
        page.aria2PortCard.spinBox.setValue(16899)
        page.aria2PortCard.spinBox.editingFinished.emit()
        qapp.processEvents()
        assert ("ConfigureRpc", {"enabled": True, "port": 16899, "secret": None}) in ipc.calls

        # Storage migration confirms and sends SwitchStorage(portable=True, migrate=True)
        class _AcceptBox:
            def __init__(self, *_a, **_kw):
                pass
            def exec(self):
                return True
            def deleteLater(self):
                pass
        monkeypatch.setattr("app.view.pages.setting_page.MessageBox", _AcceptBox)
        page.migrateCard.clicked.emit()
        qapp.processEvents()
        assert ("SwitchStorage", {"portable": True, "migrate": True}) in ipc.calls

        page.deleteLater()
        session.deleteLater()
        qapp.processEvents()
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    finally:
        runner.stop()


def test_recommended_subworker_count_and_compact_browser_draft(qapp, qtTrap, tmp_path):
    from app.view.components.option_cards import recommendedSubworkerCount
    from app.rs_bridge.task import RsTask
    from app.rs_bridge.session import RsAppSession

    mib = 1024 * 1024
    # Smart auto mode scales from 1 up based on fileSize // minSegmentBytes
    assert recommendedSubworkerCount(0, 2 * mib, 16, 4, True) == 4
    assert recommendedSubworkerCount(0, 2 * mib, 3, 4, True) == 3
    assert recommendedSubworkerCount(0, 2 * mib, 16, 8, False) == 8
    assert recommendedSubworkerCount(851 * 1024, 2 * mib, 16, 4, True) == 1
    assert recommendedSubworkerCount(4 * mib, 2 * mib, 16, 4, True) == 2
    assert recommendedSubworkerCount(10 * mib, 2 * mib, 16, 4, True) == 4
    assert recommendedSubworkerCount(10 * mib, 2 * mib, 16, 1, True) == 1
    assert recommendedSubworkerCount(20 * mib, 2 * mib, 16, 4, True) == 4
    assert recommendedSubworkerCount(20 * mib, 2 * mib, 16, 8, True) == 8
    assert recommendedSubworkerCount(20 * mib, 2 * mib, 6, 8, True) == 6
    assert recommendedSubworkerCount(0, 2 * mib, 16, 2, True) == 2
    assert recommendedSubworkerCount(20 * mib, 2 * mib, 16, 2, True) == 2
    # Manual mode still caps at min(maxWorkers, slots)
    assert recommendedSubworkerCount(851 * 1024, 2 * mib, 16, 8, False) == 1
    assert recommendedSubworkerCount(12 * mib, 2 * mib, 16, 8, False) == 6
    assert recommendedSubworkerCount(40 * mib, 2 * mib, 5, 8, False) == 5

    loadResources(qapp)
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    try:
        ipc = FakeUiIpc()
        meter = RsSpeedMeter()
        cat = RsCategoryService()
        taskSvc = RsTaskService(ipc, meter, runner)
        browserSvc = RsBrowserService(ipc, coroutineRunner=runner)
        cfgBridge = ConfigBridge(ipc, cfg, onPairToken=browserSvc.applyPairToken)
        featSvc = RsFeatureService(ipc, taskSvc, cat, runner, cfgBridge)
        cfgBridge.applyRemote(defaultAppConfig(
            downloadFolder=str(tmp_path), initialWorkers=4, maxWorkers=16,
            maxGlobalWorkers=32, minSegmentBytes=2 * mib, autoSpeedup=True,
        ), 1)

        session = RsAppSession(qapp, ipc, taskSvc, featSvc, browserSvc, cat, meter, cfgBridge, runner)
        session._mainEverShown = True
        longUrl = "https://example.com/file.bin?a=1&b=2&token=" + "x" * 180 + "&buvid=abc&orderid=0,3"
        task = RsTask.fromDraft({
            "draftId": "drf_small",
            "url": longUrl,
            "suggestedName": "small.bin",
            "outputFolder": str(tmp_path),
            "fileSize": 851 * 1024,
            "workers": 4,
        })
        dialog = session._ensureStandaloneDraftDialog()
        dialog.addParsedTasks([task])
        dialog.showStandalone(activate=False)
        qapp.processEvents()

        # Wrapper hides duplicate title text, keeps icon visible, tightens width to 560
        wrapper = dialog._standaloneWrapper
        assert wrapper.titleBar.titleLabel.isHidden()
        assert not wrapper.titleBar.iconLabel.isHidden()
        assert dialog.widget.width() == 560
        assert wrapper.width() == 560

        # Pre-parsed browser draft collapses raw URL editor and batch button
        assert dialog.urlEdit.isHidden()
        assert dialog.batchButton.isHidden()
        assert not dialog.toggleUrlsButton.isHidden()
        assert dialog.toggleUrlsButton.text() == QCoreApplication.translate("TaskDraftDialog", "编辑链接")
        assert dialog.urlEdit.textCursor().position() == 0
        assert dialog.urlEdit.horizontalScrollBar().value() == 0

        # Smart chunk-aware recommendation survives showStandalone -> _resetOptions
        subCard = dialog.optionGroup.findChild(SubworkerCountCard)
        assert subCard.slider.value() == 1
        expectedMode = QCoreApplication.translate(
            "SubworkerCountCard", "按最小分块智能调用（预计 {0} 线程，上限 {1}）"
        ).format(1, 16)
        assert subCard.modeLabel.text() == expectedMode

        # Manual slider override is preserved across hint updates until reset
        subCard.slider.setValue(6)
        subCard.setFileSizeHint(851 * 1024)
        assert subCard.slider.value() == 6

        # Expand / collapse URL editor manually
        dialog.toggleUrlsButton.click()
        assert not dialog.urlEdit.isHidden()
        assert not dialog.batchButton.isHidden()
        assert dialog.toggleUrlsButton.text() == QCoreApplication.translate("TaskDraftDialog", "收起链接")
        assert dialog.urlEdit.horizontalScrollBar().value() == 0
        dialog.toggleUrlsButton.click()
        assert dialog.urlEdit.isHidden()

        # Closing resets compact state and manual showStandalone keeps URL editor visible
        dialog._finishClose(0)
        assert dialog.toggleUrlsButton.isHidden()
        assert not dialog.urlEdit.isHidden()
        dialog.showStandalone(activate=True)
        assert dialog.toggleUrlsButton.isHidden()
        assert not dialog.urlEdit.isHidden()

        # Switching to mask mode restores 700px width
        dialog._toMask()
        assert dialog.widget.width() == 700

        # Unavailable URL scheme disables switch
        page = SettingPage(featSvc, browserSvc, RsAria2Stub(), runner, cat, taskSvc, None)
        page._initBrowserGroup()
        page._applyRemoteAssociations({"available": False, "conflicted": False, "selected": []})
        assert not page.urlSchemeCard.isEnabled()
        assert not page.urlSchemeCard.isChecked()
        page._applyRemoteAssociations({"available": True, "conflicted": False, "selected": ["app"]})
        assert page.urlSchemeCard.isEnabled()
        assert page.urlSchemeCard.isChecked()

        page.deleteLater()
        session._standaloneDraftDialog.deleteLater()
        session._standaloneHost.deleteLater()
        session.deleteLater()
        qapp.processEvents()
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    finally:
        runner.stop()


def test_filesystem_proxy_and_checksum_without_urllib_request_or_openssl(tmp_path, monkeypatch):
    import importlib
    import subprocess
    import sys
    from app.platform.filesystem import localFilePath
    from app.platform.proxy import loadSystemProxies

    sample = tmp_path / "hello world.txt"
    sample.write_text("ok", encoding="utf-8")
    assert localFilePath(sample.as_uri()) == sample

    monkeypatch.setenv("HTTP_PROXY", "http://127.0.0.1:8080")
    monkeypatch.setenv("http_proxy", "http://127.0.0.1:9090")
    monkeypatch.setenv("NO_PROXY", "localhost")
    proxies = loadSystemProxies()
    assert "http://127.0.0.1:9090" in proxies

    # Verify fresh Python process imports both helpers without urllib.request, and checksum without _hashlib
    code = (
        "import sys; sys.modules['_hashlib'] = None; "
        "import app.platform.filesystem, app.platform.proxy, app.checksum as c; "
        "assert 'urllib.request' not in sys.modules, 'urllib.request leaked'; "
        "assert 'sha256' in c.ALGORITHMS and 'md5' in c.ALGORITHMS; "
        "import asyncio; from pathlib import Path; "
        f"digest = asyncio.run(c.toChecksum(Path({str(sample)!r}), 'sha256', lambda _: None)); "
        "assert len(digest) == 64"
    )
    res = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    assert res.returncode == 0, res.stderr + res.stdout
    # Also ensure importlib reference stays clean
    assert importlib.import_module("app.platform.proxy") is not None
