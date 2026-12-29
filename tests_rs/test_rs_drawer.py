from __future__ import annotations

from unittest.mock import Mock

import pytest
from PySide6.QtCore import QCoreApplication, QEvent
from PySide6.QtTest import QTest
from PySide6.QtWidgets import QWidget

from app.models.task import Task
from app.rs_bridge.task import RsTask
from app.signal import Signal
from app.view.dialogs import task_drawer
from app.view.dialogs.task_drawer import InfoCard, RsTransferCard, TaskDrawer


class TaskService:
    taskRemoved = Signal(str)
    checksumCompleted = Signal(object, str)
    taskStarted = Signal(object)
    taskPaused = Signal(object)
    taskCompleted = Signal(object)
    taskFailed = Signal(object)
    seedingStarted = Signal(object)
    seedingStopped = Signal(object)
    taskChanged = Signal(object)


def summary(**overrides):
    data = {
        "taskId": "task1", "name": "file.zip",
        "sourceUrl": "https://user:password@example.com/file.zip?token=secret#fragment",
        "provider": "github", "status": "running", "fileSize": 1000,
        "activeWorkers": 2, "requestedWorkers": 8, "supportsRange": True,
        "activeRoute": "GitHub 加速 (mirror.example.com)",
        "headers": {"Authorization": "secret-header"},
        "segments": [{"start": 0, "pos": 50, "end": 99, "active": True},
                     {"start": 100, "pos": 120, "end": 199, "active": False}],
    }
    data.update(overrides)
    return data


def test_rs_details_refresh_on_timer_and_close(qapp, qtTrap, tmp_path):
    service = TaskService()
    task = RsTask.fromSummary(summary(outputFolder=str(tmp_path)))
    host = QWidget()
    host.resize(900, 700)
    host.show()
    drawer = TaskDrawer(task, service, Mock(), [], [], host)
    drawer.show()
    qapp.processEvents()
    card = drawer.detailCards[0]
    assert isinstance(card, RsTransferCard)
    assert card.providerRow.valueText.text() == "GitHub"
    assert card.routeRow.valueText.text() == "GitHub 加速 (mirror.example.com)"
    assert card.workersRow.valueText.text() == "活动 2 / 请求 8"
    assert card.segmentsRow.valueText.text() == "活动 1 / 共 2"
    assert card.rangeRow.valueText.text() == "可用"
    assert drawer.infoCard.urlRow.valueText.text() == "https://example.com/file.zip"
    assert drawer.refreshTimer.isActive()

    task.applySummary(summary(outputFolder=str(tmp_path), activeRoute="GitHub 直连",
                              activeWorkers=1, requestedWorkers=4, supportsRange=False,
                              segments=[{"start": 0, "pos": 10, "end": 99, "active": True}]))
    QTest.qWait(1500)
    assert card.routeRow.valueText.text() == "GitHub 直连"
    assert card.workersRow.valueText.text() == "活动 1 / 请求 4"
    assert card.segmentsRow.valueText.text() == "活动 1 / 共 1"
    assert "不可用" in card.rangeRow.valueText.text()

    task.applySummary(summary(outputFolder=str(tmp_path), status="paused", activeWorkers=0,
                              segments=[]))
    service.taskPaused.emit(task)
    assert card.workersRow.valueText.text() == "活动 0 / 请求 8"
    assert card.segmentsRow.valueText.text() == "未知"
    assert card.rangeRow.valueText.text() == "未知"
    task.applySummary(summary(status="paused", activeWorkers=0))
    card.refresh()
    assert card.segmentsRow.valueText.text() == "共 2"
    assert not drawer.refreshTimer.isActive()
    drawer.close()
    assert not drawer.refreshTimer.isActive()
    host.close()
    QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def test_unknown_non_http_and_private_values(qapp, tmp_path):
    task = RsTask.fromSummary(summary(status="probing", activeRoute="direct", segments=[],
                                      outputFolder=str(tmp_path)))
    card = RsTransferCard(task)
    card.refresh()
    assert card.routeRow.valueText.text() == "未知"
    assert card.rangeRow.valueText.text() == "未知"
    assert card.segmentsRow.valueText.text() == "未知"

    task.applySummary(summary(status="running", activeRoute="GitHub 加速 (https://x/?token=secret)"))
    card.refresh()
    assert card.routeRow.valueText.text() == "未知"
    assert card.rangeRow.valueText.text() == "未知"
    task.applySummary(summary(provider="torrent", activeRoute="直连"))
    card.refresh()
    assert card.providerRow.valueText.text() == "BitTorrent"
    assert card.routeRow.isHidden() and card.rangeRow.isHidden()
    assert card.workersRow.isHidden() and card.segmentsRow.isHidden()
    card.deleteLater()


@pytest.mark.parametrize("dark", [False, True])
def test_theme_url_privacy_copy_and_legacy(qapp, monkeypatch, tmp_path, dark):
    monkeypatch.setattr(task_drawer, "isDarkTheme", lambda: dark)
    task = RsTask.fromSummary(summary(outputFolder=str(tmp_path)))
    card = InfoCard(task, Mock())
    card.refresh()
    assert ("white" if dark else "black") in card.urlRow.valueText.styleSheet()
    assert card.urlRow.valueText.text() == "https://example.com/file.zip"
    clipboard = Mock()
    monkeypatch.setattr(qapp, "clipboardListener", clipboard, raising=False)
    card.urlRow.buttonLayout.itemAt(0).widget().click()
    clipboard.setText.assert_called_once_with(task.url)
    assert task.headers["Authorization"] == "secret-header"

    legacy = Task(name="file.zip", url="https://example.com/file.zip?token=old", packId="http",
                  outputFolder=tmp_path)
    legacyCard = InfoCard(legacy, Mock())
    legacyCard.refresh()
    assert legacyCard.urlRow.valueText.text() == legacy.url
    host = QWidget()
    drawer = TaskDrawer(legacy, TaskService(), Mock(), [], [], host)
    assert not drawer.detailCards
    drawer.close()
    host.close()
    card.deleteLater()
    legacyCard.deleteLater()
