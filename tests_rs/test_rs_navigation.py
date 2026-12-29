from __future__ import annotations

import asyncio
import os
import time
import warnings
from concurrent.futures import Future
from pathlib import Path

import pytest
from PySide6.QtCore import QCoreApplication, QEvent, QObject, Qt, QTimer, Signal
from PySide6.QtGui import QFontDatabase
from PySide6.QtTest import QTest
from qfluentwidgets import BreadcrumbBar, Theme, qconfig, setTheme

from app.config.cfg import cfg
from app.rs_bridge import (
    ConfigBridge, RsAria2Stub, RsBrowserService, RsCategoryService,
    RsFeatureService, RsSpeedMeter, RsTaskService,
)
from app.rs_bridge.collection_page import RsCollectionPage
from app.rs_bridge.media_page import RsMediaPage
from app.rs_bridge.tools_page import RsToolsPage
from app.services.coroutine_runner import CoroutineRunner
from app.startup import loadResources
from app.view.dialogs.task_drawer import RsTransferCard
from app.view.pages.pack_page import PackPage
from app.view.pages.task_page import TaskPage
from app.view.windows.main_window import MainWindow


class PreviewIpc(QObject):
    stateReceived = Signal(object)
    eventReceived = Signal(str, object, object)
    connected = Signal(str, str)
    disconnected = Signal(str)
    shuttingDown = Signal()

    def __init__(self):
        super().__init__()
        self.isConnected = True
        self.calls = []

    def request(self, command, data=None, *, timeoutMs=10000):
        self.calls.append((command, data))
        replies = {
            "ListArchive": {"type": "FileCatalog", "data": [
                {"relativePath": "docs/guide.pdf", "url": "", "size": 2097152, "sha256": None},
                {"relativePath": "images/cover.png", "url": "", "size": 524288, "sha256": None},
                {"relativePath": "readme.txt", "url": "", "size": 1024, "sha256": None},
            ]},
            "ToolsStatus": {"type": "ToolsStatus", "data": {"status": {
                "directory": "/preview/tools", "tools": [
                    {"tool": "ffmpeg", "state": "ready", "origin": "officialRelease", "version": "7.1"},
                    {"tool": "yt-dlp", "state": "missing", "origin": None, "version": None},
                    {"tool": "aria2c", "state": "unmanaged", "origin": None, "version": None},
                    {"tool": "kelpie", "state": "missing", "origin": None, "version": None},
                    {"tool": "deno", "state": "missing", "origin": None, "version": None},
                ]}, "latest": None}},
        }
        future = Future()
        if command in replies:
            future.set_result(replies[command])
        else:
            future.set_exception(AssertionError(f"Unexpected IPC request: {command} {data!r}"))
        return future


def waitFor(qapp, predicate):
    deadline = time.monotonic() + 5
    while not predicate() and time.monotonic() < deadline:
        qapp.processEvents()
        QTest.qWait(10)
    assert predicate(), "Timed out waiting for the UI"


def capture(widget, name):
    directory = os.environ.get("GHOST_UI_PREVIEW_DIR")
    if directory:
        # Wait for the Fluent page transition before checking the actual layout.
        QTest.qWait(450)
        folder = Path(directory)
        folder.mkdir(parents=True, exist_ok=True)
        assert widget.grab().save(str(folder / name), "PNG")


@pytest.mark.parametrize("theme", [Theme.LIGHT, Theme.DARK], ids=["light", "dark"])
def test_navigation_and_preview(qapp, qtTrap, theme, monkeypatch):
    font = os.environ.get("GHOST_UI_PREVIEW_FONT")
    if font:
        assert QFontDatabase.addApplicationFont(font) >= 0
    previousTheme = qconfig.theme
    previousThemeMode = cfg.themeMode.value
    previousLanguage = cfg.language.value
    previousMarketNav = cfg.showMarketInNav.value
    assert cfg.showMarketInNav.defaultValue is True
    cfg.set(cfg.showMarketInNav, True, save=False)
    cfg.set(cfg.language, "zh_CN", save=False)
    loadResources(qapp)
    runner = CoroutineRunner(lambda fn: QTimer.singleShot(0, qapp, fn), loop=asyncio.new_event_loop())
    runner.start()
    win = drawer = config = None
    try:
        setTheme(theme, save=False)
        ipc = PreviewIpc()
        meter = RsSpeedMeter()
        categories = RsCategoryService()
        tasks = RsTaskService(ipc, meter, runner)
        browser = RsBrowserService(ipc, coroutineRunner=runner)
        config = ConfigBridge(ipc, cfg, onPairToken=browser.applyPairToken)
        features = RsFeatureService(ipc, tasks, categories, runner, config)
        tasks.applySnapshot([{
            "taskId": "preview-task", "name": "sample-archive.zip",
            "sourceUrl": "https://example.com/sample-archive.zip",
            "outputPath": "/preview/downloads/sample-archive.zip", "outputFolder": "/preview/downloads",
            "provider": "github", "status": "running", "progress": 33.0,
            "receivedBytes": 3300000, "fileSize": 10000000, "speedBps": 500000,
            "etaSecs": 13, "activeWorkers": 2, "requestedWorkers": 8,
            "generation": 1, "supportsRange": True, "canPause": True,
            "canOpenFile": False, "canOpenFolder": True, "createdAt": 1700000000,
            "completedAt": None, "activeRoute": "GitHub 直连", "headers": {},
            "segments": [{"start": 0, "pos": 100, "end": 999, "active": True}],
            "lastError": None,
        }], [], 500000, 1)

        assert RsCollectionPage in features.pages()
        assert RsMediaPage in features.pages()
        assert RsToolsPage in features.pages()
        win = MainWindow(tasks, features, browser, RsAria2Stub(), categories, meter, runner, None, None)
        win.setupPacks()
        win.show()
        win.resize(960, 540)
        qapp.processEvents()

        nav = win.navigationInterface
        topRoutes = ("TaskPage", "addTaskButton", "PackPage")
        assert set(nav.items) == {*topRoutes, "SettingPage"}
        assert [nav.topLayout.itemAt(i).widget() for i in range(nav.topLayout.count())] == [
            nav.widget(route) for route in topRoutes
        ]
        assert nav.bottomLayout.count() == 1
        assert nav.bottomLayout.itemAt(0).widget() is nav.widget("SettingPage")
        assert [nav.widget(route).text() for route in (*topRoutes, "SettingPage")] == [
            "下载任务", "新建任务", "功能市场", "设置",
        ]
        assert isinstance(win.stackedWidget.currentWidget(), TaskPage)
        assert nav.currentItem() is nav.widget("TaskPage")
        capture(win, f"task-home-{theme.value.lower()}.png")

        dialog = win._draftDialog
        monkeypatch.setattr(dialog, "_clipboardUrls", lambda: [])
        draftOpened = []

        draftTimer = QTimer(win)

        def captureDraft():
            if not dialog.isActive:
                return
            draftTimer.stop()
            try:
                draftOpened.append(dialog.urlEdit.isVisible())
                capture(dialog.widget if dialog.isWindow() else win, f"new-task-{theme.value.lower()}.png")
            finally:
                dialog.reject()

        # 新建任务进入模态事件循环，截图后从该循环关闭。
        draftTimer.timeout.connect(captureDraft)
        draftTimer.start(10)
        try:
            QTest.mouseClick(nav.widget("addTaskButton"), Qt.MouseButton.LeftButton)
        finally:
            draftTimer.stop()
        assert draftOpened == [True]
        assert isinstance(win.stackedWidget.currentWidget(), TaskPage)

        QTest.mouseClick(nav.widget("PackPage"), Qt.MouseButton.LeftButton)
        waitFor(qapp, lambda: isinstance(win.stackedWidget.currentWidget(), PackPage))
        market = win.stackedWidget.currentWidget()
        assert list(market.marketCards) == features.pages()
        waitFor(qapp, lambda: all(card.isVisible() for card in market.marketCards.values()))
        capture(win, f"feature-market-{theme.value.lower()}.png")

        win.searchEdit.setText("媒体下载")
        assert not market.marketCards[RsCollectionPage].isVisible()
        assert market.marketCards[RsMediaPage].isVisible()
        assert not market.marketCards[RsToolsPage].isVisible()
        win.searchEdit.clear()

        def navigate(cls, *, tab="market"):
            if market.stack.currentWidget() is not market.listView:
                breadcrumb = market.stack.currentWidget().findChild(BreadcrumbBar)
                QTest.mouseClick(breadcrumb.item("root"), Qt.MouseButton.LeftButton)
                waitFor(qapp, lambda: market.stack.currentWidget() is market.listView)
            QTest.mouseClick(market.tabSegment.widget(tab), Qt.MouseButton.LeftButton)
            cards = market.installedCards if tab == "installed" else market.marketCards
            button = cards[cls].actionButton
            assert button.isVisible()
            QTest.mouseClick(button, Qt.MouseButton.LeftButton)
            waitFor(qapp, lambda: market.stack.currentWidget().findChild(cls) is not None)
            return market.stack.currentWidget().findChild(cls)

        collection = navigate(RsCollectionPage)
        collection.folderEdit.setText("/preview/downloads")
        collection.modeBox.setCurrentIndex(1)
        collection.urlEdit.setText("https://example.com/sample-archive.zip")
        collection.fetchButton.click()
        waitFor(qapp, lambda: collection.model.rowCount() == 3)
        assert ("ListArchive", {"url": "https://example.com/sample-archive.zip", "headers": {}}) in ipc.calls
        collection.selectButton.click()
        assert collection.model.item(0, 2).text() == "已勾选"
        rect = collection.table.visualRect(collection.proxy.index(1, 0))
        location = rect.center()
        location.setX(rect.left() + 18)
        # Fluent Widgets 1.11.3.6 calls Qt 6's deprecated event.pos() on release.
        with warnings.catch_warnings():
            warnings.filterwarnings("ignore", r".*QMouseEvent\.pos\(\)", DeprecationWarning,
                                    r"qfluentwidgets\.components\.widgets\.table_view")
            QTest.mouseClick(collection.table.viewport(), Qt.MouseButton.LeftButton, pos=location)
        assert collection.model.item(1, 2).text() == "未勾选"
        qapp.processEvents()
        capture(win, f"collection-{theme.value.lower()}.png")
        assert collection.rect().contains(collection.downloadButton.geometry())

        media = navigate(RsMediaPage)
        media.urlEdit.setText("https://example.org/training.m3u8")
        media.nameEdit.setText("training")
        media.folderEdit.setText("/preview/downloads")
        assert media.downloadButton.isEnabled()
        capture(win, f"media-{theme.value.lower()}.png")
        assert media.rect().contains(media.downloadButton.geometry())

        tools = navigate(RsToolsPage)
        waitFor(qapp, lambda: tools.cards["ffmpeg"].actionButton.isEnabled())
        assert ("ToolsStatus", None) in ipc.calls
        assert "7.1" in tools.cards["ffmpeg"].statusLabel.text()
        qapp.processEvents()
        capture(win, f"tools-{theme.value.lower()}.png")
        assert navigate(RsCollectionPage) is collection
        assert navigate(RsToolsPage, tab="installed") is tools

        QTest.mouseClick(nav.widget("TaskPage"), Qt.MouseButton.LeftButton)
        waitFor(qapp, lambda: isinstance(win.stackedWidget.currentWidget(), TaskPage))
        win.resize(1200, 800)
        task = tasks.taskById("preview-task")
        drawer = features.createTaskDrawer(task, win)
        drawer.show()
        waitFor(qapp, lambda: drawer.isVisible() and drawer.refreshTimer.isActive())
        transfer = drawer.detailCards[0]
        assert isinstance(transfer, RsTransferCard)
        assert "2" in transfer.workersRow.valueText.text()
        assert "1" in transfer.segmentsRow.valueText.text()
        QTest.qWait(350)
        capture(win, f"task-detail-{theme.value.lower()}.png")
        drawer.close()
        assert not drawer.refreshTimer.isActive()
        features.uiClosing.emit()
        assert not collection.downloadButton.isEnabled()
        assert not media.downloadButton.isEnabled()
    finally:
        if drawer is not None:
            drawer.close()
        if win is not None:
            win.deleteLater()
        if config is not None:
            config.deleteLater()
        qapp.processEvents()
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
        runner.stop()
        setTheme(previousTheme, save=False)
        cfg.set(cfg.themeMode, previousThemeMode, save=False)
        cfg.set(cfg.language, previousLanguage, save=False)
        cfg.set(cfg.showMarketInNav, previousMarketNav, save=False)
