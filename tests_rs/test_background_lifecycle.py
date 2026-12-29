from __future__ import annotations

from concurrent.futures import Future
from unittest.mock import Mock

import pytest
from PySide6.QtCore import QCoreApplication, QEvent, QObject, QResource, QTimer, Signal
from PySide6.QtWidgets import QWidget
from shiboken6 import isValid

from app.config.cfg import CloseMode, cfg
from app.config.paths import RESOURCES_RCC
from app.rs_bridge import (
    ConfigBridge,
    RsAppSession,
    RsBrowserService,
    RsCategoryService,
    RsFeatureService,
    RsSpeedMeter,
    RsTaskService,
)


class FakeLifecycleIpc(QObject):
    stateReceived = Signal(object)
    eventReceived = Signal(str, object, object)
    shuttingDown = Signal()

    def __init__(self):
        super().__init__()
        self.calls = []
        self.suppressReconnect = Mock()
        self.stop = Mock()
        self.dismissReceipt = None

    def request(self, cmd, data=None, *, timeoutMs=10000):
        self.calls.append((cmd, data))
        if cmd == "DismissDraft" and self.dismissReceipt is not None:
            return self.dismissReceipt
        result = Future()
        reply = {"type": "Ack", "data": None}
        if cmd == "ConfirmDraft":
            reply = {"type": "Created", "data": {"draftId": data["draftId"], "drafted": False}}
        result.set_result(reply)
        return result


@pytest.fixture
def lifecycle(qapp, qtTrap, tmp_path, monkeypatch):
    QResource.registerResource(str(RESOURCES_RCC))
    previousQuitPolicy = qapp.quitOnLastWindowClosed()
    qapp.setQuitOnLastWindowClosed(False)
    monkeypatch.setattr(cfg.closeMode, "value", CloseMode.BACKGROUND)
    monkeypatch.setattr(cfg.geometry, "value", (0, 0, 0, 0))
    monkeypatch.setattr(cfg.downloadFolder, "value", str(tmp_path))
    monkeypatch.setattr(cfg.shouldUseLastFolder, "value", False)
    monkeypatch.setattr(cfg.isDraftPinned, "value", False)
    monkeypatch.setattr("app.rs_bridge.session.raiseWindow", QWidget.show)
    monkeypatch.setattr(
        "app.view.windows.main_window.MessageBox",
        Mock(side_effect=AssertionError("Closing to the background must not open a prompt")),
    )

    ipc = FakeLifecycleIpc()
    runner = Mock(spec_set=["post", "stop"])
    runner.post.side_effect = lambda fn, *args: QTimer.singleShot(0, qapp, lambda: fn(*args))
    meter = RsSpeedMeter()
    categories = RsCategoryService()
    tasks = RsTaskService(ipc, meter, runner)
    browser = RsBrowserService(ipc)
    config = Mock(spec_set=ConfigBridge)
    config.flush.return_value = None
    features = RsFeatureService(ipc, tasks, categories, runner, config)
    session = RsAppSession(qapp, ipc, tasks, features, browser, categories, meter, config, runner)
    try:
        yield session, ipc, runner, config
    finally:
        for window in (session.window, session._pairDialog, session._standaloneHost):
            if window is not None and isValid(window):
                window.deleteLater()
        session.deleteLater()
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
        QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
        qapp.setQuitOnLastWindowClosed(previousQuitPolicy)
        QResource.unregisterResource(str(RESOURCES_RCC))


def closeWindowAndWaitForQuit(qapp, window):
    # Automatic last-window quit is disabled as in the production Qt entry point.
    watchdog = QTimer(singleShot=True)
    watchdog.timeout.connect(lambda: qapp.exit(1))
    watchdog.start(3000)
    QTimer.singleShot(0, window, window.close)
    try:
        assert qapp.exec() == 0, "Closing the window did not release the Qt event loop"
    finally:
        watchdog.stop()
    # Deleting the draft dialog schedules a second deferred delete for its wrapper.
    QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def test_exit_stops_batch_before_draining_queued_settings(lifecycle, qapp):
    session, ipc, runner, config = lifecycle
    pending = Future()
    events = []
    session._featureService.uiClosing.connect(lambda: events.append("stop"))

    def flush():
        events.append("flush")
        return None if pending.done() else pending

    config.flush.side_effect = flush
    QTimer.singleShot(0, session, session.closeUiToBackground)
    QTimer.singleShot(5, session, lambda: pending.set_result({"type": "Ack"}))
    watchdog = QTimer(singleShot=True)
    watchdog.timeout.connect(lambda: qapp.exit(1))
    watchdog.start(3000)
    try:
        assert qapp.exec() == 0
    finally:
        watchdog.stop()
    assert events[:2] == ["stop", "flush"] and events.count("flush") >= 2
    config.close.assert_called_once_with()
    ipc.stop.assert_called_once_with()
    runner.stop.assert_called_once_with()


def test_close_main_window_to_tray(qapp, lifecycle, isolate_cfg_file):
    session, ipc, runner, config = lifecycle
    ipc.eventReceived.emit("ShowOrFocusUi", {"routeId": 1, "route": {"kind": "main"}}, None)
    window = session.window
    assert window is not None and window.isVisible()
    geometry = window.geometry().getRect()

    closeWindowAndWaitForQuit(qapp, window)

    assert session.isExiting
    assert session.window is None
    assert not isValid(window)
    assert cfg.geometry.value == geometry
    assert isolate_cfg_file.is_file()
    config.flush.assert_called_once_with()
    ipc.suppressReconnect.assert_called_once_with()
    ipc.stop.assert_called_once_with()
    runner.stop.assert_called_once_with()
    assert ipc.calls == [("RouteHandled", {"routeId": 1})]


def test_close_temporary_pair_window_releases_qt(qapp, lifecycle):
    session, ipc, runner, config = lifecycle
    ipc.eventReceived.emit("PairRequestChanged", {
        "requestId": "pair-request",
        "handle": "pair-handle",
        "peerAddress": "127.0.0.1:12345",
        "extensionVersion": "3.0.2",
        "clientKind": "chromium",
    }, None)
    ipc.eventReceived.emit("ShowOrFocusUi", {
        "routeId": 2, "route": {"kind": "pair", "id": "pair-handle"},
    }, None)
    window = session._pairDialog
    assert window is not None and window.isVisible()
    assert session.window is None

    closeWindowAndWaitForQuit(qapp, window)

    assert session.isExiting
    assert session._pairDialog is None
    assert not isValid(window)
    config.flush.assert_called_once_with()
    ipc.suppressReconnect.assert_called_once_with()
    ipc.stop.assert_called_once_with()
    runner.stop.assert_called_once_with()
    assert ipc.calls == [
        ("RouteHandled", {"routeId": 2}),
        ("RejectPair", {"handle": "pair-handle"}),
    ]


def test_close_temporary_draft_window_releases_qt(qapp, lifecycle, tmp_path):
    session, ipc, runner, config = lifecycle
    ipc.eventReceived.emit("DraftsChanged", [{
        "draftId": "browser-draft",
        "url": "https://example.com/sample.zip",
        "suggestedName": "sample.zip",
        "outputFolder": str(tmp_path),
    }], None)
    ipc.eventReceived.emit("ShowOrFocusUi", {
        "routeId": 3, "route": {"kind": "draft", "id": "browser-draft"},
    }, None)
    dialog = session._standaloneDraftDialog
    host = session._standaloneHost
    assert dialog is not None and host is not None
    window = dialog._standaloneWrapper
    assert window.isVisible()
    assert session.window is None

    ipc.dismissReceipt = Future()

    def acknowledgeDismissal():
        assert session.isExiting
        ipc.stop.assert_not_called()
        ipc.dismissReceipt.set_result({"type": "Ack", "data": None})

    def flush():
        if not ipc.dismissReceipt.done():
            QTimer.singleShot(0, session, acknowledgeDismissal)

    config.flush.side_effect = flush
    closeWindowAndWaitForQuit(qapp, window)

    assert session.isExiting
    assert ipc.dismissReceipt.done()
    assert session._standaloneDraftDialog is None
    assert session._standaloneHost is None
    assert not any(isValid(widget) for widget in (dialog, host, window))
    assert config.flush.call_count >= 2
    ipc.suppressReconnect.assert_called_once_with()
    ipc.stop.assert_called_once_with()
    runner.stop.assert_called_once_with()
    assert ipc.calls == [
        ("DismissDraft", {"draftId": "browser-draft"}),
    ]


def test_foreground_queues_same_url_drafts_until_first_is_confirmed(lifecycle, tmp_path, qtbot):
    session, ipc, _, _ = lifecycle
    session.handleRoute({"kind": "main"}, routeId=1)
    window = session.window
    url = "https://example.com/sample.zip"
    otherUrl = "https://example.com/other.zip"
    ipc.eventReceived.emit("DraftsChanged", [
        {"draftId": draftId, "url": draftUrl, "suggestedName": f"{draftId}.zip", "outputFolder": str(tmp_path)}
        for draftId, draftUrl in (("first", url), ("second", url), ("other", otherUrl))
    ], None)

    for routeId, draftId in enumerate(("first", "second", "first", "second", "other"), start=2):
        session.handleRoute({"kind": "draft", "id": draftId}, routeId=routeId)

    draft = window._draft
    dialog = window._draftDialog
    assert window.isVisible() and dialog.isActive
    assert session._standaloneDraftDialog is None
    assert draft.taskByUrl(url).draftId == "first"
    assert draft.taskByUrl(otherUrl).draftId == "other"
    assert list(session._queuedDraftIds) == ["second"]
    assert ipc.calls == [("RouteHandled", {"routeId": 1})]

    draft.confirm(autoStart=False)
    qtbot.waitUntil(lambda: draft.hasActiveDraftId("second") and not draft.isConfirming())
    assert dialog.isActive and draft.urls() == [url]
    assert [data["draftId"] for cmd, data in ipc.calls if cmd == "ConfirmDraft"] == ["first", "other"]

    dialog.reject()
    assert ipc.calls[-1] == ("DismissDraft", {"draftId": "second"})
    assert not session._queuedDraftIds and not session.isExiting


def test_acknowledge_new_task_before_opening_modal(lifecycle, monkeypatch):
    session, ipc, _, _ = lifecycle
    session.handleRoute({"kind": "main"}, routeId=1)

    def assertRouteAcknowledged(urls):
        assert urls == []
        assert ipc.calls == [("RouteHandled", {"routeId": 1}), ("RouteHandled", {"routeId": 2})]

    openDraft = Mock(side_effect=assertRouteAcknowledged)
    monkeypatch.setattr(session.window, "addUrls", openDraft)
    session.handleRoute({"kind": "new_task"}, routeId=2)
    openDraft.assert_called_once_with([])
