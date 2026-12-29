from __future__ import annotations

import argparse
import asyncio
import ctypes
from ctypes import wintypes
import hashlib
import os
import sys
import traceback


def _parseArgs(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(prog="Ghost-Downloader-UI")
    parser.add_argument("--pipe", default=None, help="Named Pipe path for the Rust daemon")
    parser.add_argument("--data-dir", default=None, help="Ghost-Downloader-RS data directory")
    parser.add_argument("--route", default=None, help="Optional initial UI route (dev convenience)")
    args, _unknown = parser.parse_known_args(argv)
    return args


def _acquireUiMutex(name: str):
    if sys.platform != "win32":
        return None
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.LPCWSTR]
    kernel32.CreateMutexW.restype = wintypes.HANDLE
    ERROR_ALREADY_EXISTS = 183
    handle = kernel32.CreateMutexW(None, True, name)
    if not handle:
        return None
    if ctypes.get_last_error() == ERROR_ALREADY_EXISTS:
        kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        kernel32.CloseHandle(handle)
        return False
    return handle


def _releaseUiMutex(handle) -> None:
    if sys.platform == "win32" and handle:
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.ReleaseMutex.argtypes = [wintypes.HANDLE]
        kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        kernel32.ReleaseMutex(handle)
        kernel32.CloseHandle(handle)


def _exceptionHook(exceptionType, value, tb) -> None:
    from loguru import logger
    info = (exceptionType, value, tb)
    logger.opt(exception=info).error("Unhandled UI exception")
    if "__compiled__" not in globals():
        sys.__excepthook__(*info)


def setupEnvironment() -> None:
    from loguru import logger
    from app.config.paths import APP_DATA_DIR, LOGS_DIR

    LOGS_DIR.mkdir(parents=True, exist_ok=True)
    APP_DATA_DIR.mkdir(parents=True, exist_ok=True)
    logger.add(str(LOGS_DIR / "ui.log"), rotation="512 KB", retention=5)
    sys.excepthook = _exceptionHook

    from app.config.cfg import cfg
    from app.config.constants import APP_NAME, VERSION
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

    qconfig.load(str(APP_DATA_DIR / "UserConfig.json"), cfg)

    if cfg.dpiScale.value != 0:
        os.environ["QT_ENABLE_HIGHDPI_SCALING"] = "0"
        os.environ["QT_SCALE_FACTOR"] = str(cfg.dpiScale.value)

    logger.info("{} UI v{} launched", APP_NAME, VERSION)


def startUi(application, pipeName: str, initialRoute: str | None = None):
    from PySide6.QtCore import QLocale, QTimer, Qt
    from qfluentwidgets import qconfig
    from shiboken6 import isValid

    from app.config.cfg import cfg
    from app.platform.desktop import buildFontFamilies
    from app.rs_bridge import (
        ConfigBridge,
        DaemonIpcClient,
        RsAppSession,
        RsBrowserService,
        RsCategoryService,
        RsFeatureService,
        RsPlanService,
        RsSpeedMeter,
        RsTaskService,
    )
    from app.services.coroutine_runner import CoroutineRunner
    from app.signal_bus import signalBus
    from app.startup import loadResources, setupThemeColor
    from app.view.components.labels import IconBodyLabel
    from app.view.shell.clipboard_listener import ClipboardListener

    def exceptionHook(exceptionType, value, tb) -> None:
        _exceptionHook(exceptionType, value, tb)
        message = "".join(traceback.format_exception(exceptionType, value, tb)).rstrip()
        signalBus.exceptionCaught.emit(message)

    sys.excepthook = exceptionHook

    localeName = cfg.language.value
    locale = QLocale() if localeName == "Auto" else QLocale(localeName)
    cfg.set(cfg.fontFamilies, buildFontFamilies(locale, application.font().defaultFamily()), save=False)
    application.setQuitOnLastWindowClosed(False)

    if sys.platform == "win32":
        from app.platform.windows import setAnimationFrameRate
        screen = application.primaryScreen()
        if screen is not None:
            setAnimationFrameRate(screen.refreshRate())

    loadResources(application)
    setupThemeColor(application)
    qconfig.themeChanged.connect(IconBodyLabel.clearCache)

    runner = CoroutineRunner(
        lambda fn: QTimer.singleShot(0, application, fn),
        isAlive=isValid,
        loop=asyncio.new_event_loop(),
    )
    runner.start()

    ipc = DaemonIpcClient(pipeName, parent=application)
    speedMeter = RsSpeedMeter()
    categoryService = RsCategoryService()
    planService = RsPlanService(ipc, runner)
    browserService = RsBrowserService(ipc, coroutineRunner=runner)
    configBridge = ConfigBridge(
        ipc,
        cfg,
        onPairToken=browserService.applyPairToken,
        onCategoriesRemote=categoryService.applyRemoteRules,
        parent=application,
    )
    ipc.disconnected.connect(configBridge.onDisconnected)
    taskService = RsTaskService(
        ipc, speedMeter, runner, categoryService=categoryService, isPeerAllowed=configBridge.isPeerAllowed,
    )
    featureService = RsFeatureService(ipc, taskService, categoryService, runner, configBridge)

    application.clipboardListener = ClipboardListener(featureService.matchPassive, parent=application)
    application.clipboardListener.setEnabled(False)

    session = RsAppSession(
        application,
        ipc,
        taskService,
        featureService,
        browserService,
        categoryService,
        speedMeter,
        configBridge,
        runner,
        plan=planService,
    )

    signalBus.exceptionCaught.connect(
        lambda msg: session.window.onExceptionCaught(msg) if session.window is not None else None,
        Qt.ConnectionType.QueuedConnection,
    )

    application.aboutToQuit.connect(ipc.stop)
    application.aboutToQuit.connect(runner.stop)

    session.start()
    if initialRoute:
        QTimer.singleShot(0, session, lambda: session.handleRoute({"kind": initialRoute}))
    return session


def main(argv: list[str] | None = None) -> int:
    args = _parseArgs(sys.argv[1:] if argv is None else argv)
    if args.data_dir:
        os.environ["GHOSTDL_DATA_DIR"] = args.data_dir

    from app.rs_bridge.protocol import UI_MUTEX_NAME, defaultPipeName

    pipeName = args.pipe or defaultPipeName()
    mutexName = UI_MUTEX_NAME
    if pipeName.casefold() != defaultPipeName().casefold():
        # An isolated daemon is a separate UI instance. Duplicate launches
        # for the same pipe must still focus the existing process.
        tag = hashlib.sha256(pipeName.casefold().encode("utf-8")).hexdigest()[:24]
        mutexName += "." + tag
    mutex = _acquireUiMutex(mutexName)
    if mutex is False:
        return 0

    try:
        from app.platform.application import Application

        setupEnvironment()
        app = Application(sys.argv)
        session = startUi(app, pipeName, initialRoute=args.route)
        app._rsSession = session  # keep alive for event loop lifetime
        return app.exec()
    finally:
        _releaseUiMutex(mutex)


if __name__ == "__main__":
    sys.exit(main())
