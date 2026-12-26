from __future__ import annotations

import gc
import os
import sys
import traceback
from contextlib import suppress
from typing import TYPE_CHECKING

from app.config.paths import APP_DATA_DIR

if TYPE_CHECKING:
    from app.platform.application import Application
    from app.platform.instance import PrimaryInstance
    from app.view.windows.main_window import MainWindow


def _exceptionHook(exceptionType, value, tb):
    from loguru import logger
    info = (exceptionType, value, tb)
    logger.opt(exception=info).error("Unhandled application exception")
    if "__compiled__" not in globals():
        sys.__excepthook__(*info)


def setupEnvironment() -> None:
    from loguru import logger
    logger.add(f"{APP_DATA_DIR}/GhostDownloader.log", rotation="512 KB", retention=5)
    sys.excepthook = _exceptionHook

    from app.config.cfg import cfg
    from app.config.constants import VERSION
    from app.platform.hidden_subprocess import setupHiddenSubprocess
    from qfluentwidgets import qconfig

    if sys.platform == "win32":
        setupHiddenSubprocess()

    from app.view.qfw_patch import (
        patchLinuxFrameless, patchMacFrameless, patchWindowsFrameless,
    )
    if sys.platform == "linux":
        patchLinuxFrameless()
    elif sys.platform == "win32":
        patchWindowsFrameless()
    elif sys.platform == "darwin":
        patchMacFrameless()
    qconfig.load(f"{APP_DATA_DIR}/UserConfig.json", cfg)
    # 初始化分类和浏览器配对时就可能保存设置，此时尚未加载任何功能包。
    cfg.retainSettings()

    if cfg.dpiScale.value != 0:
        os.environ["QT_ENABLE_HIGHDPI_SCALING"] = "0"
        os.environ["QT_SCALE_FACTOR"] = str(cfg.dpiScale.value)

    logger.info("Ghost Downloader v{} launched", VERSION)


def startApp(application: Application, primaryInstance: PrimaryInstance, isSilent: bool = False) -> None:
    from PySide6.QtCore import QLocale, QTimer, Qt
    from PySide6.QtGui import QIcon, QPixmapCache
    from app.config.cfg import cfg
    from app.view.shell.clipboard_listener import ClipboardListener
    from app.signal_bus import signalBus
    from app.services.port_listener import ListenStatus
    from app.services.update_service import UpdateService
    from app.startup import loadResources, setupThemeColor, createEngine, deleteBackupDir, loadPacks, checkUpdateAtStartup

    def exceptionHook(exceptionType, value, tb):
        _exceptionHook(exceptionType, value, tb)
        message = "".join(traceback.format_exception(exceptionType, value, tb)).rstrip()
        signalBus.exceptionCaught.emit(message)

    sys.excepthook = exceptionHook

    from app.platform.desktop import buildFontFamilies
    localeName = cfg.language.value
    locale = QLocale() if localeName == "Auto" else QLocale(localeName)
    cfg.set(cfg.fontFamilies, buildFontFamilies(locale, application.font().defaultFamily()), save=False)
    application.setQuitOnLastWindowClosed(False)

    if sys.platform == "win32":
        from app.platform.windows import setAnimationFrameRate
        setAnimationFrameRate(application.primaryScreen().refreshRate())

    if sys.platform == "darwin":
        from app.view.shell.dock import setDockIconVisible
        setDockIconVisible(cfg.shouldShowDockIcon.value, activate=False)

    loadResources(application)
    engine = createEngine(application)
    coroutineRunner, taskService, featureService = engine.coroutineRunner, engine.taskService, engine.featureService
    browserService, speedMeter = engine.browserService, engine.speedMeter

    setupThemeColor(application)

    updateService = UpdateService(coroutineRunner)

    from app.services.plan import Plan
    plan = Plan(allCompleted=lambda: taskService.runningCount() == 0)
    taskService.tasksAllCompleted.connect(plan.trigger)

    from app.platform.desktop_keepalive import buildSleepInhibitor
    taskService.runningChanged.connect(buildSleepInhibitor())

    application.clipboardListener = ClipboardListener(featureService.matchPassive, parent=application)
    cfg.isClipboardListenerEnabled.valueChanged.connect(application.clipboardListener.setEnabled)
    application.clipboardListener.setEnabled(cfg.isClipboardListenerEnabled.value)

    def onFirstNameConflict(conflict):
        if conflict is None:
            return
        from app.view.dialogs.name_conflict import NameConflictPrompt
        queue = engine.nameConflictQueue
        application.nameConflictPrompt = NameConflictPrompt(queue)
        queue.conflictChanged.disconnect(onFirstNameConflict)
        # This emission started before the new listener was connected.
        application.nameConflictPrompt._onConflictChanged(conflict)

    engine.nameConflictQueue.conflictChanged.connect(onFirstNameConflict)

    from app.platform.windows import emptyWorkingSet

    window: MainWindow | None = None

    def emptyWorkingSetIfIdle():
        if window is None and taskService.runningCount() == 0:
            emptyWorkingSet()

    def clearIconCache(*_):
        labels = sys.modules.get("app.view.components.labels")
        if labels is not None:
            labels.IconBodyLabel.clearCache()

    def collectWindowUi():
        if window is None:
            QPixmapCache.clear()
            clearIconCache()
        gc.collect()
        emptyWorkingSetIfIdle()

    def scheduleWindowCollection():
        # A draft's standalone wrapper is itself deleted via deleteLater().
        QTimer.singleShot(0, application, collectWindowUi)

    def onWindowDestroyed(windowId):
        nonlocal window
        if id(window) == windowId:
            window = None
        QTimer.singleShot(0, application, scheduleWindowCollection)

    def onDraftDismissed(windowId):
        nonlocal window
        if id(window) == windowId and window.releaseDraftHost():
            window = None

    def createWindow() -> MainWindow:
        nonlocal window
        from app.view.windows.main_window import MainWindow
        window = MainWindow(taskService, featureService, browserService, engine.aria2RpcService,
                            engine.categoryService, speedMeter, coroutineRunner, plan, updateService)
        windowId = id(window)
        window.destroyed.connect(lambda: onWindowDestroyed(windowId))
        window.draftDismissed.connect(lambda: onDraftDismissed(windowId), Qt.ConnectionType.QueuedConnection)
        return window

    def show() -> MainWindow:
        w = window if window is not None else createWindow()
        w.setupPacks()
        w.show()
        from app.platform.desktop import raiseWindow
        raiseWindow(w)
        return w

    def onTaskDraftRequested(tasks, error):
        w = window if window is not None else createWindow()
        w.addTasks(tasks, error)

    def onExtensionUpdated(version):
        from qfluentwidgets import InfoBar, InfoBarPosition
        w = show()
        InfoBar.success(application.translate("MainWindow", "浏览器扩展已更新"), f"v{version}",
                        duration=3000, position=InfoBarPosition.BOTTOM_RIGHT, parent=w)

    browserService.taskDraftRequested.connect(onTaskDraftRequested)
    browserService.extensionUpdated.connect(onExtensionUpdated)
    engine.aria2RpcService.taskDraftRequested.connect(onTaskDraftRequested)

    shouldRunOobe = not cfg.hasCompletedOobe.value and not isSilent

    if shouldRunOobe:
        # 首次启动：服务先就绪，主窗口等 OOBE 结束后按最终配置创建
        from PySide6.QtCore import QEventLoop
        from app.view.windows.oobe_window import OobeWindow

        loadPacks(featureService, coroutineRunner, speedMeter)
        engine.start()
        deleteBackupDir()

        oobe = OobeWindow(browserService, coroutineRunner, featureService, engine.runtimeStatusService)
        def onOobePairRequestChanged(request):
            if request is not None:
                oobe.onPairRequested(request)

        browserService.pairRequestChanged.connect(onOobePairRequestChanged)
        oobe.show()

        loop = QEventLoop()
        oobe.finished.connect(loop.quit)
        oobe.destroyed.connect(loop.quit)
        loop.exec()

        browserService.pairRequestChanged.disconnect(onOobePairRequestChanged)
        # 必须在主线程显式销毁：闭包连接使窗口陷入循环引用，若留给
        # Python GC 会在任意工作线程 delete，主线程定时器表悬空 → 闪退
        oobe.deleteLater()

        show()
    elif isSilent:
        loadPacks(featureService, coroutineRunner, speedMeter)
        engine.start()
        deleteBackupDir()
    elif sys.platform == "darwin":
        loadPacks(featureService, coroutineRunner, speedMeter)
        show()
        engine.start()
        deleteBackupDir()
    else:
        from qfluentwidgets import SplashScreen
        createWindow()
        splash = SplashScreen(window.windowIcon(), window, enableShadow=False)
        splash.raise_()
        window.show()
        application.processEvents()

        loadPacks(featureService, coroutineRunner, speedMeter)
        window.setupPacks()
        engine.start()
        deleteBackupDir()

        splash.finish()

    from qfluentwidgets import qconfig
    qconfig.themeChanged.connect(clearIconCache)

    if sys.platform != "darwin":
        signalBus.activationRequested.connect(show)
    signalBus.exceptionCaught.connect(
        lambda msg: show().onExceptionCaught(msg),
        Qt.ConnectionType.QueuedConnection,
    )
    browserService.listenStateChanged.connect(
        lambda state: state.status == ListenStatus.FAILED and show().onBrowserListenFailed(state.error))
    engine.aria2RpcService.listenStateChanged.connect(
        lambda state: state.status == ListenStatus.FAILED and show().onAria2ListenFailed(state.error))

    if sys.platform == "darwin":
        from app.view.shell.mac_status_item import MacStatusItem
        from app.view.shell.dock import setupDock
        statusItem = MacStatusItem(taskService, show)
        statusItem.show()
        speedMeter.speedChanged.connect(statusItem.setSpeed)
        application.statusItem = statusItem
        setupDock(speedMeter, taskService)
    else:
        from app.view.shell.tray import SystemTrayIcon
        tray = SystemTrayIcon(taskService, speedMeter, show, QIcon(":/image/logo.png"), parent=application)
        tray.setVisible(cfg.shouldShowTrayIcon.value)
        cfg.shouldShowTrayIcon.valueChanged.connect(tray.setVisible)
    if sys.platform == "linux":
        from app.platform.taskbar import setLauncherProgress
        speedMeter.speedChanged.connect(lambda _: setLauncherProgress(taskService.overallProgress()))

    from app.view.shell.notifier import Notifier

    activate = signalBus.activationRequested.emit
    notifier = Notifier(
        taskService, speedMeter.speedChanged, coroutineRunner.submit, activate,
        isWindowAway=lambda: window is None or not window.isVisible() or window.isMinimized(),
    )
    signalBus.taskPopupRequested.connect(notifier.openTaskPopup)
    def onRpcParseFailed(url, error):
        from app.platform.desktop_notification import buildParseFailed
        notifier.send(buildParseFailed(url, error, activate))

    def onClipboardUrlsDetected(urls):
        def addUrls():
            show().addUrls(urls)

        def buildRequest():
            from app.platform.desktop_notification import buildClipboardRequest
            return buildClipboardRequest(urls, addUrls)

        notifier.request("clipboard", buildRequest if cfg.isClipboardRequestEnabled.value else None, addUrls)

    def onPairRequestChanged(request):
        if request is None:
            notifier.request("pair", None)
            return

        def buildRequest():
            from app.platform.desktop_notification import buildPairRequest
            return buildPairRequest(request, lambda: browserService.approvePair(request.requestId),
                                    lambda: browserService.rejectPair(request.requestId))

        notifier.request("pair", buildRequest, lambda: show().onPairRequested(request))

    engine.aria2RpcService.parseFailed.connect(onRpcParseFailed)
    application.clipboardListener.urlsDetected.connect(onClipboardUrlsDetected)
    browserService.pairRequestChanged.connect(onPairRequestChanged)

    taskService.tasksAllCompleted.connect(emptyWorkingSetIfIdle)

    if isSilent:
        emptyWorkingSetIfIdle()

    if sys.platform == "darwin":
        signalBus.activationRequested.connect(show)

    from app.services.update_service import UpdateState
    def onUpdateChanged(info):
        if info.targetId == "app" and info.state == UpdateState.AVAILABLE:
            show().onUpdateAvailable(info)
        elif info.targetId != "app" and info.state == UpdateState.AVAILABLE:
            updateService.download(info.targetId)
        elif info.targetId != "app" and info.state == UpdateState.READY:
            if window is not None:
                window.showPackUpdateReady(info.label)
    updateService.changed.connect(onUpdateChanged)
    checkUpdateAtStartup(updateService)

    def onTerminated() -> None:
        with suppress(RuntimeError):
            application.aboutToQuit.disconnect(updateService.apply)

    application.aboutToQuit.connect(notifier.close)
    application.aboutToQuit.connect(engine.stop)
    application.aboutToQuit.connect(updateService.apply)
    application.aboutToQuit.connect(coroutineRunner.stop)
    application.terminated.connect(onTerminated)
    if sys.platform == "win32":
        from app.platform.windows import ShutdownListener
        shutdownListener = ShutdownListener(
            application.translate("Shutdown", "正在保存任务进度"),
            icon=QIcon(":/image/logo.png"),
        )
        application.shutdownListener = shutdownListener
        shutdownListener.triggered.connect(onTerminated)
        application.aboutToQuit.connect(shutdownListener.close)

    from app.cli import Cli
    cli = Cli(taskService, featureService.parse, coroutineRunner.submit,
              open=lambda uris: show().addUrls(uris), activate=show)
    primaryInstance.start(cli.run)


if __name__ == "__main__":
    from app.platform import instance

    # 打包版的 argv[0] 被 Nuitka 换成真实路径，只有 original_argv0 还保留 ghd
    argv = [__compiled__.original_argv0, *sys.argv[1:]] if "__compiled__" in globals() else sys.argv
    if (exitCode := instance.request(argv, os.getcwd())) is not None:
        sys.exit(exitCode)

    from app.cli import isSilent
    from app.platform.application import Application

    setupEnvironment()
    app = Application(sys.argv)
    primaryInstance = instance.open(app, argv, os.getcwd())
    if primaryInstance is None:
        sys.exit(0)
    startApp(app, primaryInstance, isSilent=isSilent(argv[1:]))
    exitCode = app.exec()
    primaryInstance.close()
    sys.exit(exitCode)
