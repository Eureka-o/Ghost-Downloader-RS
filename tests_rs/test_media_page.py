from __future__ import annotations

import asyncio
from concurrent.futures import Future
from types import SimpleNamespace

import pytest
from PySide6.QtCore import QObject, Signal

from app.config.cfg import cfg
from app.rs_bridge.ipc import IpcCommandError
from app.rs_bridge.media_page import RsMediaPage
from app.rs_bridge.protocol import conflictToRust


class FakeIpc(QObject):
    connected = Signal(str, str)
    disconnected = Signal(str)
    shuttingDown = Signal()

    def __init__(self):
        super().__init__()
        self.isConnected = True
        self.requests = []

    def request(self, command, data, *, timeoutMs):
        future = Future()
        self.requests.append((command, data, future))
        return future


class FakeRunner:
    def __init__(self):
        self.pending = []

    def submit(self, work, *, done, failed, owner):
        assert isinstance(owner, RsMediaPage)
        self.pending.append((work, done, failed))

    def finish(self):
        work, done, failed = self.pending.pop(0)
        try:
            result = asyncio.run(work)
        except IpcCommandError as error:
            failed(error)
        else:
            done(result)


@pytest.fixture
def mediaPage(qapp, tmp_path, monkeypatch):
    monkeypatch.setattr(cfg.isCategoryEnabled, "value", True)
    ipc, runner = FakeIpc(), FakeRunner()
    categoryService = SimpleNamespace(matchByName=lambda name: f"category-{name}")
    page = RsMediaPage(ipc, runner, categoryService)
    page.resize(960, 540)
    page.folderEdit.setText(str(tmp_path))
    yield page, ipc, runner
    page.close()


def test_manifest_inspection_and_manual_download(mediaPage, tmp_path):
    page, ipc, runner = mediaPage
    url = "https://example.com/live.M3U8?quality=high"
    page.urlEdit.setText(url)
    page.nameEdit.setText("recording")
    page.liveBox.setValue(45)
    page.formatBox.setCurrentIndex(1)
    assert ipc.requests == []

    page.inspectButton.click()
    options = {"format": "mkv", "page": False, "liveSecs": 45}
    assert ipc.requests[-1][:2] == ("InspectMedia", {"url": url, "options": options})
    assert not page.downloadButton.isEnabled()
    ipc.requests[-1][2].set_result({
        "type": "MediaInfo", "data": {"durationMillis": 2500, "tracks": ["#0 video <literal>"]},
    })
    runner.finish()
    assert "2.5" in page.infoEdit.toPlainText()
    assert "<literal>" in page.infoEdit.toPlainText()
    assert len(ipc.requests) == 1

    page.downloadButton.click()
    assert ipc.requests[-1][:2] == ("CreateTransfer", {
        "spec": {
            "url": url, "filename": "recording.mkv", "folder": str(tmp_path),
            "headers": {}, "conflictPolicy": conflictToRust("keepBoth"), "autoStart": True,
        },
        "options": {"media": options, "categoryId": "category-recording.mkv"},
    })
    ipc.requests[-1][2].set_result({"type": "Created", "data": {"taskId": "tsk_1", "drafted": False}})
    runner.finish()
    assert "已创建" in page.messageLabel.text()


def test_extensionless_playlist_reaches_the_media_gateway(mediaPage):
    page, ipc, _ = mediaPage
    url = "https://example.com/api.v1/playlist?format=hls&quality=high"
    page.urlEdit.setText(url)
    page.inspectButton.click()
    assert ipc.requests[-1][:2] == ("InspectMedia", {
        "url": url, "options": {"format": "mp4", "page": False},
    })


def test_page_omits_live_duration_and_points_to_tools(mediaPage):
    page, ipc, runner = mediaPage
    page.liveBox.setValue(90)
    page.modeBox.setCurrentIndex(1)
    page.urlEdit.setText("https://www.bilibili.com/video/BV1xx411c7mD")
    assert not page.liveBox.isEnabled()
    page.inspectButton.click()
    assert ipc.requests[-1][1]["options"] == {"format": "mp4", "page": True}
    ipc.requests[-1][2].set_exception(IpcCommandError("tool_not_verified", "工具缺失"))
    runner.finish()
    assert "yt-dlp" in page.messageLabel.text()


def test_invalid_source_or_path_never_submits(mediaPage):
    page, ipc, _ = mediaPage
    for source in ("https://example.com/file.zip", "http://example.com/master",
                   "https://user@example.com/master", "https://example.com/master#fragment"):
        page.urlEdit.setText(source)
        page.inspectButton.click()
    page.urlEdit.setText("https://example.com/video.mpd")
    page.folderEdit.setText("relative")
    page.downloadButton.click()
    assert ipc.requests == []


def test_disconnect_and_shutdown_ignore_late_replies(mediaPage):
    page, ipc, runner = mediaPage
    page.urlEdit.setText("https://example.com/video.mpd")
    page.inspectButton.click()
    ipc.isConnected = False
    ipc.disconnected.emit("offline")
    ipc.isConnected = True
    ipc.connected.emit("daemon", "version")
    page.inspectButton.click()

    response = {"type": "MediaInfo", "data": {"tracks": ["stale"]}}
    ipc.requests[0][2].set_result(response)
    runner.finish()
    assert page.infoEdit.toPlainText() == ""
    assert not page.downloadButton.isEnabled()

    ipc.shuttingDown.emit()
    ipc.requests[1][2].set_result(response)
    runner.finish()
    assert page.infoEdit.toPlainText() == ""
    assert not page.downloadButton.isEnabled()
