from __future__ import annotations

import collections
import concurrent.futures
import gc
import time
from typing import Any

from PySide6.QtCore import QCoreApplication, QObject, QTimer, Qt
from PySide6.QtGui import QKeySequence, QPixmapCache, QShortcut
from PySide6.QtWidgets import QApplication, QWidget
from loguru import logger
from qfluentwidgets import Dialog, InfoBar, InfoBarPosition

from app.config.cfg import cfg
from app.config.constants import APP_NAME
from app.platform.desktop import raiseWindow
from app.rs_bridge.browser_service import RsBrowserService, RsPairRequest
from app.rs_bridge.config_bridge import ConfigBridge
from app.rs_bridge.feature_service import RsFeatureService
from app.rs_bridge.ipc import DaemonIpcClient
from app.rs_bridge.protocol import cmdRouteHandled, cmdShutdownDaemon, cmdUseClipboard
from app.rs_bridge.speed_meter import RsSpeedMeter
from app.rs_bridge.stubs import RsAria2Stub
from app.rs_bridge.category_service import RsCategoryService
from app.rs_bridge.task import RsTask
from app.rs_bridge.task_draft import RsTaskDraft, isAssociatedTorrent
from app.rs_bridge.task_service import RsTaskService


class RsAppSession(QObject):
    """Coordinates IPC lifecycle, hydration, non-activating browser routes, and exit."""

    def __init__(
        self,
        application: QApplication,
        ipc: DaemonIpcClient,
        taskService: RsTaskService,
        featureService: RsFeatureService,
        browserService: RsBrowserService,
        categoryService: RsCategoryService,
        speedMeter: RsSpeedMeter,
        configBridge: ConfigBridge,
        coroutineRunner,
        *,
        plan=None,
        windowFactory=None,
    ) -> None:
        super().__init__(application)
        self._app = application
        self._app.setApplicationDisplayName(APP_NAME)
        self._ipc = ipc
        self._taskService = taskService
        self._featureService = featureService
        self._browserService = browserService
        self._categoryService = categoryService
        self._speedMeter = speedMeter
        self._configBridge = configBridge
        self._runner = coroutineRunner
        self._plan = plan
        self._windowFactory = windowFactory

        self._window = None
        self._mainEverShown = False
        self._standaloneHost: QWidget | None = None
        self._standaloneDraftDialog = None
        self._standaloneDraft = None
        self._pairDialog = None
        self._queuedDraftIds: collections.deque[str] = collections.deque()
        self._draftQueueTimer = QTimer(self, singleShot=True)
        self._draftQueueTimer.timeout.connect(self._presentQueuedDrafts)
        self._routeReceipts: list[concurrent.futures.Future[Any]] = []
        self._exiting = False

        self._ipc.stateReceived.connect(self._onStateReceived)
        self._ipc.eventReceived.connect(self._onEventReceived)
        self._ipc.shuttingDown.connect(self._onDaemonShuttingDown)
        self._configBridge.saveFailed.connect(self._onSaveFailed, owner=self)

    @property
    def window(self):
        return self._window

    @property
    def isExiting(self) -> bool:
        return self._exiting

    def start(self) -> None:
        self._ipc.start()

    def _ensureWindow(self):
        if self._window is not None:
            return self._window
        if self._windowFactory is not None:
            win = self._windowFactory(self)
        else:
            from app.view.windows.main_window import MainWindow
            win = MainWindow(
                self._taskService,
                self._featureService,
                self._browserService,
                RsAria2Stub(),
                self._categoryService,
                self._speedMeter,
                self._runner,
                self._plan,
                None,
                session=self,
            )
            win.setupPacks()
            QShortcut(QKeySequence.StandardKey.New, win).activated.connect(lambda: win.addUrls([]))
        win._draft.itemsChanged.connect(self._scheduleQueuedDrafts, owner=win)
        win._draft.itemsCleared.connect(self._scheduleQueuedDrafts, owner=win)
        win.destroyed.connect(self._onWindowDestroyed)
        self._window = win
        return win

    def _onWindowDestroyed(self, *_args) -> None:
        self._window = None
        from app.view.components.labels import IconBodyLabel
        QPixmapCache.clear()
        IconBodyLabel.clearCache()
        gc.collect()

    def _showMainWindow(self, *, activate: bool = True):
        win = self._ensureWindow()
        self._mainEverShown = True
        win.show()
        if activate:
            raiseWindow(win)
        return win

    # ── Hydration & Push Dispatch ────────────────────────────────────────

    def _onStateReceived(self, state: dict[str, Any]) -> None:
        if not isinstance(state, dict):
            return
        githubSites = state.get("githubSites")
        if isinstance(githubSites, list):
            self._featureService.githubConfig.setSites(githubSites)

        config = state.get("config")
        configRev = int(state.get("configRevision") or 0)
        if isinstance(config, dict):
            self._configBridge.applyRemote(config, configRev)

        self._taskService.applySnapshot(
            list(state.get("tasks") or []),
            list(state.get("waitingOrder") or []),
            int(state.get("totalSpeedBps") or 0),
            state.get("activeCount"),
        )
        self._browserService.applyListenState(state.get("listenState"))
        self._applyPairRequest(state.get("pendingPair"))
        self._browserService.applyDrafts(list(state.get("drafts") or []), emitNew=False)
        if self._plan is not None:
            self._plan.syncFromDaemon()

        for pending in state.get("pendingRoutes") or []:
            if isinstance(pending, dict):
                routeId = pending.get("routeId")
                route = pending.get("route")
                if isinstance(route, dict):
                    self.handleRoute(route, routeId=routeId)

    def _onEventReceived(self, msgType: str, data: Any, _revision: Any) -> None:
        if msgType == "TaskSnapshot" and isinstance(data, dict):
            self._taskService.applySnapshot(
                list(data.get("tasks") or []),
                list(data.get("waitingOrder") or []),
                int(data.get("totalSpeedBps") or 0),
                data.get("activeCount"),
            )
        elif msgType == "PairRequestChanged":
            self._applyPairRequest(data if isinstance(data, dict) else None)
        elif msgType == "DraftsChanged" and isinstance(data, list):
            self._browserService.applyDrafts(data, emitNew=False)
        elif msgType == "ListenStateChanged" and isinstance(data, dict):
            self._browserService.applyListenState(data)
        elif msgType == "ConfigChanged" and isinstance(data, dict):
            config = data.get("config")
            revision = int(data.get("revision") or 0)
            if isinstance(config, dict):
                self._configBridge.onConfigChanged(config, revision)
        elif msgType == "ScheduleStatus" and isinstance(data, dict):
            if self._plan is not None:
                self._plan.applyStatus(data)
        elif msgType == "ShowOrFocusUi" and isinstance(data, dict):
            routeId = data.get("routeId")
            route = data.get("route")
            if isinstance(route, dict):
                self.handleRoute(route, routeId=routeId)
        elif msgType == "Toast" and isinstance(data, dict):
            self._showToast(str(data.get("level") or "info"), str(data.get("message") or ""))

    def _showToast(self, level: str, message: str) -> None:
        if not message or self._window is None or not self._window.isVisible():
            return
        factory = {
            "success": InfoBar.success,
            "warning": InfoBar.warning,
            "error": InfoBar.error,
        }.get(level, InfoBar.info)
        factory(APP_NAME, message, duration=3000, position=InfoBarPosition.BOTTOM_RIGHT, parent=self._window)

    def _onSaveFailed(self, _error) -> None:
        if not self._exiting:
            self._showToast("error", self.tr("设置未能保存，请检查下载服务的连接并确认当前设置。"))

    # ── Route Handling ───────────────────────────────────────────────────

    def handleRoute(self, route: dict[str, Any], *, routeId: int | None = None) -> None:
        if self._exiting:
            return
        kind = str(route.get("kind") or "main")
        targetId = route.get("id")
        if kind == "main":
            self._showMainWindow(activate=True)
        elif kind == "settings":
            win = self._showMainWindow(activate=True)
            win.showSettings()
        elif kind == "new_task":
            win = self._showMainWindow(activate=True)
            # The modal draft editor can run its own event loop.
            self._acknowledgeRoute(routeId)
            win.addUrls([])
            return
        elif kind == "draft" and targetId:
            if self._presentDraft(str(targetId)):
                # Keep the route recoverable until ConfirmDraft or DismissDraft removes it.
                return
        elif kind == "clipboard":
            self._useClipboardLink()
        elif kind == "pair" and targetId:
            self._presentPairRequest(str(targetId))
        else:
            self._showMainWindow(activate=True)

        self._acknowledgeRoute(routeId)

    def _acknowledgeRoute(self, routeId: int | None) -> None:
        if routeId is None:
            return
        cmd, data = cmdRouteHandled(int(routeId))
        self._routeReceipts = [receipt for receipt in self._routeReceipts if not receipt.done()]
        self._routeReceipts.append(self._ipc.request(cmd, data))

    def _useClipboardLink(self) -> None:
        cmd, data = cmdUseClipboard()
        future = self._ipc.request(cmd, data)

        def onDone(f: concurrent.futures.Future[Any]) -> None:
            QTimer.singleShot(0, self, lambda: self._onClipboardLinkReceived(f))

        future.add_done_callback(onDone)

    def _onClipboardLinkReceived(self, future: concurrent.futures.Future[Any]) -> None:
        exc = future.exception()
        if exc is not None:
            logger.warning("UseClipboard failed: {}", exc)
            self._maybeAutoExitTempUi()
            return
        result = future.result() or {}
        url = result.get("data")
        if not isinstance(url, str) or not url.strip():
            self._maybeAutoExitTempUi()
            return
        url = url.strip()
        if (self._window is not None and self._window.isVisible()) or not cfg.isClipboardRequestEnabled.value:
            win = self._showMainWindow(activate=True)
            win.addUrls([url])
        else:
            dialog = self._ensureStandaloneDraftDialog()
            dialog.addUrls([url])
            dialog.showStandalone(activate=True)

    def _ensureStandaloneDraftDialog(self):
        if self._standaloneDraftDialog is not None:
            return self._standaloneDraftDialog
        from app.view.dialogs.task_draft import TaskDraftDialog
        if self._standaloneHost is None:
            host = QWidget()
            host.resize(800, 600)
            self._standaloneHost = host
        draft = RsTaskDraft(self._runner, self._featureService, self._taskService.add, ipc=self._ipc)
        dialog = TaskDraftDialog(draft, self._featureService, self._categoryService,
                                 parent=self._standaloneHost, isRemote=True)
        dialog.finished.connect(lambda *_: QTimer.singleShot(0, self, self._onStandaloneDraftClosed))
        draft.itemsChanged.connect(self._scheduleQueuedDrafts, owner=dialog)
        draft.itemsCleared.connect(self._scheduleQueuedDrafts, owner=dialog)
        self._standaloneDraft = draft
        self._standaloneDraftDialog = dialog
        return dialog

    def _presentDraft(self, draftId: str) -> bool:
        rawDraft = self._browserService.draftById(draftId)
        if rawDraft is None:
            logger.debug("Draft {} not found in current state", draftId)
            return False

        win = self._window
        mainDraft = win._draft if win is not None else None
        for draft in (mainDraft, self._standaloneDraft):
            if draft is not None and draft.hasActiveDraftId(draftId):
                return True

        task = RsTask.fromDraft(rawDraft)
        # Association drafts keep their own dialog during metadata lookup.
        useMain = win is not None and win.isVisible() and not isAssociatedTorrent(task)
        if useMain:
            draft = mainDraft
        else:
            dialog = self._ensureStandaloneDraftDialog()
            draft = self._standaloneDraft

        if draft.isConfirming() or draft.hasDraftForUrl(task.url):
            if draftId not in self._queuedDraftIds:
                self._queuedDraftIds.append(draftId)
        elif useMain:
            win.addTasks([task], activate=False)
        else:
            dialog.addParsedTasks([task])
            dialog.showStandalone(activate=False)
        return True

    def _scheduleQueuedDrafts(self) -> None:
        if self._queuedDraftIds and not self._exiting:
            self._draftQueueTimer.start(0)

    def _presentQueuedDrafts(self) -> None:
        # A blocked URL stays queued while other URLs can make progress.
        for _ in range(len(self._queuedDraftIds)):
            if self._exiting or not self._queuedDraftIds:
                return
            self._presentDraft(self._queuedDraftIds.popleft())

    def _onStandaloneDraftClosed(self) -> None:
        if self._exiting:
            return
        if self._standaloneDraftDialog is not None and self._standaloneDraftDialog.isActive:
            return
        self._presentQueuedDrafts()
        self._maybeAutoExitTempUi()

    def _applyPairRequest(self, raw: dict[str, Any] | None) -> None:
        previous = self._browserService.pendingPair
        self._browserService.applyPairRequest(raw)
        req = self._browserService.pendingPair
        if self._pairDialog is not None and (req is None or previous is None or previous.handle != req.handle):
            self._pairDialog.reject()

    def _presentPairRequest(self, handle: str) -> None:
        req = self._browserService.pendingPair
        if req is None or req.handle != handle or self._pairDialog is not None:
            return
        self._showNonActivatingPairDialog(req)

    def _showNonActivatingPairDialog(self, req: RsPairRequest) -> None:
        content = QCoreApplication.translate(
            "MainWindow",
            "浏览器扩展正在请求连接到 Ghost Downloader。\n\n"
            "来源: {0}\n扩展版本: {1}\n\n"
            "仅在你刚刚点击扩展里的\"自动配对\"时允许。"
        ).replace("Ghost Downloader", APP_NAME)
        content = content.format(
            req.peerAddress, req.extensionVersion or QCoreApplication.translate("MainWindow", "未知"),
        )

        dialog = Dialog(QCoreApplication.translate("MainWindow", "浏览器扩展配对请求"), content, None)
        dialog.setTitleBarVisible(False)
        dialog.setAttribute(Qt.WidgetAttribute.WA_ShowWithoutActivating)
        dialog.yesButton.setText(QCoreApplication.translate("MainWindow", "允许配对"))
        dialog.cancelButton.setText(QCoreApplication.translate("MainWindow", "拒绝"))
        dialog.contentLabel.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)

        def onAccepted() -> None:
            self._browserService.approvePair(req.requestId)

        def onRejected() -> None:
            pending = self._browserService.pendingPair
            if pending is not None and pending.handle == req.handle:
                self._browserService.rejectPair(req.requestId)

        def onFinished(_code: int) -> None:
            if self._pairDialog is dialog:
                self._pairDialog = None
            dialog.deleteLater()
            QTimer.singleShot(0, self, self._maybeAutoExitTempUi)

        dialog.accepted.connect(onAccepted)
        dialog.rejected.connect(onRejected)
        dialog.finished.connect(onFinished)
        self._pairDialog = dialog
        showNoActivate(dialog)

    def _maybeAutoExitTempUi(self) -> None:
        if self._exiting or self._mainEverShown:
            return
        if self._window is not None and self._window.isVisible():
            return
        if self._pairDialog is not None and self._pairDialog.isVisible():
            return
        if self._standaloneDraftDialog is not None and self._standaloneDraftDialog.isActive:
            return
        if self._queuedDraftIds:
            return
        self.closeUiToBackground()

    # ── Shutdown & Background Close ──────────────────────────────────────

    def _onDaemonShuttingDown(self) -> None:
        if self._exiting:
            return
        self._exiting = True
        self._ipc.suppressReconnect()
        cfg.save()
        self._shutdownLocalAndQuit()

    def closeUiToBackground(self) -> None:
        self._beginExit(shutdownDaemon=False)

    def quitApplication(self) -> None:
        self._beginExit(shutdownDaemon=True)

    def _beginExit(self, *, shutdownDaemon: bool) -> None:
        if self._exiting:
            return
        self._exiting = True
        self._featureService.uiClosing.emit()
        self._ipc.suppressReconnect()
        cfg.save()
        receipts = self._routeReceipts.copy()
        mainDraft = self._window._draft if self._window is not None else None
        for draft in (mainDraft, self._standaloneDraft):
            if draft is not None:
                receipts.extend(draft.pendingDismissals())
        self._flushBeforeExit(shutdownDaemon, time.monotonic() + (0.8 if shutdownDaemon else 1.5), receipts)

    def _flushBeforeExit(
        self, shutdownDaemon: bool, deadline: float, receipts: list[concurrent.futures.Future[Any]],
    ) -> None:
        # Save callbacks run on Qt. Let them finish and flush any newer changes.
        isSaving = self._configBridge.flush() is not None
        if (isSaving or any(not receipt.done() for receipt in receipts)) and time.monotonic() < deadline:
            QTimer.singleShot(15, self, lambda: self._flushBeforeExit(shutdownDaemon, deadline, receipts))
            return
        if not shutdownDaemon:
            self._shutdownLocalAndQuit()
            return
        cmd, data = cmdShutdownDaemon()
        shutdownFuture = self._ipc.request(cmd, data, timeoutMs=2000)
        self._waitBrieflyAndQuit(shutdownFuture)

    def _waitBrieflyAndQuit(self, future: concurrent.futures.Future[Any] | None) -> None:
        if future is not None:
            try:
                future.result(timeout=1.5)
            except Exception:
                pass
        self._shutdownLocalAndQuit()

    def _shutdownLocalAndQuit(self) -> None:
        self._configBridge.close()
        if self._standaloneDraft is not None:
            self._standaloneDraft.clear(dismissRemote=False)
        if self._standaloneDraftDialog is not None:
            self._standaloneDraftDialog.deleteLater()
            self._standaloneDraftDialog = None
        if self._standaloneHost is not None:
            self._standaloneHost.deleteLater()
            self._standaloneHost = None
        self._ipc.stop()
        self._runner.stop()
        self._app.quit()


def showNoActivate(widget) -> None:
    """Show a top-level Qt widget on Windows without stealing foreground focus."""
    import sys
    from PySide6.QtGui import QGuiApplication

    widget.setAttribute(Qt.WidgetAttribute.WA_ShowWithoutActivating, True)
    widget.show()
    if sys.platform == "win32" and QGuiApplication.platformName() == "windows":
        import ctypes
        SW_SHOWNOACTIVATE = 4
        ctypes.windll.user32.ShowWindow(int(widget.winId()), SW_SHOWNOACTIVATE)
