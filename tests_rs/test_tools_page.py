from __future__ import annotations

import asyncio
from concurrent.futures import Future

from PySide6.QtCore import QCoreApplication, QEvent, QObject, Signal
from PySide6.QtWidgets import QWidget
from shiboken6 import isValid

from app.rs_bridge.tools_page import RsToolsPage
from app.rs_bridge.tool_import import ToolImportDialog


class FakeIpc(QObject):
    eventReceived = Signal(str, object, object)
    connected = Signal(str, str)
    disconnected = Signal(str)
    shuttingDown = Signal()

    def __init__(self):
        super().__init__()
        self.isConnected = True
        self.calls = []

    def request(self, command, data=None):
        future = Future()
        self.calls.append((command, data, future))
        return future


class FakeRunner:
    def __init__(self):
        self.pending = []

    def submit(self, work, done=None, failed=None, *, owner=None):
        self.pending.append((work, done, failed, owner))

    def finish(self, index=0):
        work, done, failed, owner = self.pending.pop(index)
        try:
            result = asyncio.run(work)
        except Exception as error:
            if isValid(owner) and failed:
                failed(error)
        else:
            if isValid(owner) and done:
                done(result)


def status(*tools, latest=None):
    return {"type": "ToolsStatus", "data": {"status": {"directory": "C:/tools", "tools": list(tools)}, "latest": latest}}


def info(tool, state, origin=None, version=None):
    return {"tool": tool, "state": state, "origin": origin, "version": version}


def operation(phase, operationId=7, tool="ffmpeg", **values):
    return {"operationId": operationId, "tool": tool, "phase": phase,
            "bytesDone": 0, "bytesTotal": None, "version": None,
            "changed": None, "error": None, **values}


def reply(ipc, runner, response, index=-1, pending=0):
    ipc.calls[index][2].set_result(response)
    runner.finish(pending)


def test_activation_and_protected_tools(qapp):
    ipc, runner = FakeIpc(), FakeRunner()
    page = RsToolsPage(ipc, runner)
    assert not ipc.calls
    page.show()
    assert [call[0] for call in ipc.calls] == ["ToolsStatus"]
    reply(ipc, runner, status(
        info("ffmpeg", "missing"), info("yt-dlp", "ready", "officialRelease", "2026.12.12"),
        info("aria2c", "unmanaged"), info("kelpie", "changed"),
        info("deno", "ready", "userImport"),
    ))
    assert page.cards["ffmpeg"].actionButton.isEnabled()
    assert page.cards["yt-dlp"].actionButton.isEnabled()
    assert "2026.12.12" in page.cards["yt-dlp"].statusLabel.text()
    for tool in ("aria2c", "kelpie", "deno"):
        assert not page.cards[tool].actionButton.isEnabled()
        page.start(tool)
    assert len(ipc.calls) == 1
    page.hide()
    assert len(ipc.calls) == 1
    page.show()
    assert ipc.calls[-1][0] == "ToolsStatus"
    ipc.calls[-1][2].set_result(status())
    runner.finish()
    page.close()


def test_start_progress_cancel_and_completion(qapp):
    ipc, runner = FakeIpc(), FakeRunner()
    page = RsToolsPage(ipc, runner)
    page.show()
    reply(ipc, runner, status(info("ffmpeg", "missing")))
    page.cards["ffmpeg"].actionButton.click()
    assert ipc.calls[-1][:2] == ("StartTool", {"tool": "ffmpeg", "action": {"type": "download"}})
    assert not page.cards["ffmpeg"].actionButton.isEnabled()
    ipc.eventReceived.emit("ToolOperation", operation("downloading", bytesDone=40, bytesTotal=100), 1)
    assert page.progressBar.value() == 40
    reply(ipc, runner, {"type": "ToolOperation", "data": operation("queued")})
    assert page._operation["phase"] == "downloading"
    page.cancelButton.click()
    assert ipc.calls[-1][:2] == ("CancelTool", {"operationId": 7})
    reply(ipc, runner, {"type": "ToolOperation", "data": operation("downloading")})
    assert page.progressBar.value() == 40
    assert not page.cancelButton.isEnabled()
    ipc.eventReceived.emit("ToolOperation", operation("cancelled"), 2)
    assert "取消" in page.operationLabel.text()
    assert ipc.calls[-1][0] == "ToolsStatus"
    reply(ipc, runner, status(info("ffmpeg", "missing"), latest=operation("cancelled")))
    assert page.cards["ffmpeg"].actionButton.isEnabled()
    assert len(ipc.calls) == 4
    page.close()


def test_update_failure_and_commit_boundary(qapp):
    ipc, runner = FakeIpc(), FakeRunner()
    page = RsToolsPage(ipc, runner)
    page.show()
    reply(ipc, runner, status(info("yt-dlp", "ready", "officialRelease", "1")))
    page.cards["yt-dlp"].actionButton.click()
    assert ipc.calls[-1][:2] == ("StartTool", {"tool": "yt-dlp", "action": {"type": "update"}})
    reply(ipc, runner, {"type": "ToolOperation", "data": operation("committing", tool="yt-dlp")})
    assert not page.cancelButton.isEnabled()
    page.cancel()
    assert len(ipc.calls) == 2
    ipc.eventReceived.emit("ToolOperation", operation("failed", tool="yt-dlp", error={"code": "tool_release_digest", "message": "缺少可信摘要"}), 1)
    assert "缺少可信摘要" in page.operationLabel.text()
    reply(ipc, runner, status(info("yt-dlp", "ready", "officialRelease", "1"), latest=operation("failed", tool="yt-dlp")))
    page.close()


def test_stale_status_disconnect_and_lifecycle(qapp):
    ipc, runner = FakeIpc(), FakeRunner()
    page = RsToolsPage(ipc, runner)
    page.show()
    ipc.eventReceived.emit("ToolOperation", operation("downloading"), 1)
    reply(ipc, runner, status(info("ffmpeg", "missing"), latest=operation("queued")))
    assert page._operation["phase"] == "downloading"
    assert not page.cards["ffmpeg"].actionButton.isEnabled()
    page.refresh()
    ipc.disconnected.emit("closed")
    reply(ipc, runner, status(info("ffmpeg", "missing")))
    assert not page.cards["ffmpeg"].actionButton.isEnabled()
    ipc.connected.emit("daemon", "version")
    assert ipc.calls[-1][0] == "ToolsStatus"
    page.deleteLater()
    QCoreApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    assert not isValid(page)
    reply(ipc, runner, status())


def test_status_failure_and_terminal_during_status(qapp):
    ipc, runner = FakeIpc(), FakeRunner()
    page = RsToolsPage(ipc, runner)
    page.show()
    ipc.calls[-1][2].set_exception(RuntimeError("status unavailable"))
    runner.finish()
    assert "status unavailable" in page.messageLabel.text()
    assert not page.cards["ffmpeg"].actionButton.isEnabled()
    page.refresh()
    ipc.eventReceived.emit("ToolOperation", operation("succeeded", changed=True), 1)
    reply(ipc, runner, status(info("ffmpeg", "missing")))
    assert ipc.calls[-1][0] == "ToolsStatus"
    assert not page.cards["ffmpeg"].actionButton.isEnabled()
    reply(ipc, runner, status(info("ffmpeg", "ready", "officialRelease", "1"), latest=operation("succeeded", changed=True)))
    assert page.cards["ffmpeg"].actionButton.isEnabled()
    assert page.cards["ffmpeg"].actionButton.text() == "更新"
    page.hide()
    count = len(ipc.calls)
    ipc.eventReceived.emit("ToolOperation", operation("failed", operationId=8, error={"message": "failed"}), 2)
    assert len(ipc.calls) == count
    page.show()
    assert len(ipc.calls) == count + 1
    reply(ipc, runner, status(info("ffmpeg", "ready", "officialRelease", "1"), latest=operation("failed", operationId=8)))
    page.close()


def test_import_requires_independent_hashes_and_confirmation(qapp):
    host = QWidget()
    dialog = ToolImportDialog("ffmpeg", host)
    assert set(dialog.hashEdits) == {"ffmpeg.exe", "ffprobe.exe"}
    assert all(not edit.text() for edit in dialog.hashEdits.values())
    dialog.folderEdit.setText("C:/local-tools")
    dialog.hashEdits["ffmpeg.exe"].setText("a" * 64)
    dialog.confirmBox.setChecked(True)
    assert not dialog.yesButton.isEnabled()
    dialog.hashEdits["ffprobe.exe"].setText("z" * 64)
    assert not dialog.yesButton.isEnabled()
    dialog.hashEdits["ffprobe.exe"].setText("B" * 64)
    assert not dialog.confirmBox.isChecked()
    dialog.confirmBox.setChecked(True)
    assert dialog.yesButton.isEnabled()
    assert dialog.action() == {"type": "import", "directory": "C:/local-tools",
                               "sha256": {"ffmpeg.exe": "a" * 64, "ffprobe.exe": "B" * 64}}
    dialog.confirmBox.setChecked(False)
    assert not dialog.yesButton.isEnabled()
    dialog.close()
    host.close()


def test_import_state_and_request(qapp):
    ipc, runner = FakeIpc(), FakeRunner()
    page = RsToolsPage(ipc, runner)
    page.show()
    reply(ipc, runner, status(info("ffmpeg", "missing"), info("yt-dlp", "unmanaged"),
                              info("aria2c", "changed"), info("kelpie", "recoveryRequired")))
    assert page.cards["ffmpeg"].importButton.isEnabled()
    for tool in ("yt-dlp", "aria2c", "kelpie"):
        assert not page.cards[tool].importButton.isEnabled()
        page.openImport(tool)
    dialog = ToolImportDialog("ffmpeg", page)
    dialog.folderEdit.setText("C:/local-tools")
    for edit in dialog.hashEdits.values():
        edit.setText("a" * 64)
    dialog.confirmBox.setChecked(True)
    page._onImportFinished("ffmpeg", dialog, 0)
    assert len(ipc.calls) == 1
    page._onImportFinished("ffmpeg", dialog, 1)
    assert ipc.calls[-1][:2] == ("StartTool", {"tool": "ffmpeg", "action": dialog.action()})
    assert not page.cards["ffmpeg"].importButton.isEnabled()
    reply(ipc, runner, {"type": "ToolOperation", "data": operation("queued")})
    page._onImportFinished("ffmpeg", dialog, 1)
    assert len(ipc.calls) == 2
    dialog.close()
    page.close()
