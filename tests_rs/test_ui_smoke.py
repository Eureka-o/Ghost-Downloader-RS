from __future__ import annotations

import asyncio
import sys
import time
from concurrent.futures import Future

from PySide6.QtCore import QObject, QTimer, Signal
from qfluentwidgets import qconfig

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
from app.services.coroutine_runner import CoroutineRunner
from app.startup import loadResources
from app.view.windows.main_window import MainWindow
from app.view.shell.clipboard_listener import ClipboardListener
from tests_rs.conftest import defaultAppState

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

    def request(self, cmd, data=None, *, timeoutMs=10000):
        f = Future()
        f.set_result({"type": "Ack", "data": None})
        return f

    def suppressReconnect(self):
        pass

    def stop(self):
        pass


def test_ui_smoke_and_no_banned_imports(qapp, qtTrap):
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
        qapp.clipboardListener = ClipboardListener(featSvc.matchPassive, parent=qapp)

        state = defaultAppState(tasks=[{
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
        assert win.windowTitle() == "Ghost-Downloader-RS"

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
        win.showSettings()
        settingWrapper = win._pages["SettingPage"]
        deadline = time.monotonic() + 5.0
        while getattr(settingWrapper, "_loadingView", None) is not None and time.monotonic() < deadline:
            qapp.processEvents()
            time.sleep(0.01)
        assert getattr(settingWrapper, "_loadingView", None) is None

        # Verify draft dialog opens cleanly
        dialog = win._draftDialog
        assert dialog is not None

        # Verify standalone non-activating browser draft & pair dialogs construct cleanly without MainWindow
        from app.rs_bridge.browser_service import RsPairRequest
        from app.rs_bridge.session import RsAppSession
        session = RsAppSession(qapp, ipc, taskSvc, featSvc, browserSvc, cat, meter, cfgBridge, runner)
        session._mainEverShown = True  # Prevent auto-quit during unit test
        standalone = session._ensureStandaloneDraftDialog()
        standalone.showStandalone(activate=False)
        qapp.processEvents()
        standalone.reject()
        qapp.processEvents()
        session._showNonActivatingPairDialog(RsPairRequest(
            requestId="req_smoke",
            handle="h_smoke",
            peerAddress="127.0.0.1:12345",
            extensionVersion="3.0.2",
            clientKind="chromium",
        ))
        qapp.processEvents()
        assert session._pairDialog is not None
        session._pairDialog.reject()
        qapp.processEvents()
        if session._standaloneHost is not None:
            session._standaloneHost.deleteLater()

        win.deleteLater()
        qapp.processEvents()

        # Assert zero banned backend modules entered sys.modules
        loaded_banned = [m for m in BANNED_MODULES if m in sys.modules]
        assert not loaded_banned, f"Banned backend modules imported: {loaded_banned}"
    finally:
        runner.stop()
