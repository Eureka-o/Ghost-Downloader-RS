from __future__ import annotations

import asyncio
import stat
from collections import deque
from concurrent.futures import Future
from pathlib import Path
from threading import Event
from types import SimpleNamespace

import pytest
from PySide6.QtCore import QObject, Qt, Signal

from app.rs_bridge.collection import (
    MAX_BATCH, MAX_CATALOG, CollectionEntry, CollectionJob, buildTransfer, checkOutput,
    parseCatalog, parseLogin, parsePath, parseSource, submitBatch,
)
from app.rs_bridge.collection_page import RsCollectionPage
from app.rs_bridge.ipc import IpcCommandError


def catalog(*entries):
    return {"type": "FileCatalog", "data": list(entries)}


def item(path, url="https://cdn.example.com/data", *, size=None, sha256=None):
    return {"relativePath": path, "url": url, "size": size, "sha256": sha256}


def created(taskId):
    return {"type": "Created", "data": {"taskId": taskId, "drafted": False}}


class FakeIpc(QObject):
    connected = Signal(str, str)
    disconnected = Signal(str)
    shuttingDown = Signal()
    stateReceived = Signal(object)
    eventReceived = Signal(str, object, object)

    def __init__(self, *replies):
        super().__init__()
        self.isConnected = True
        self.replies = deque(replies)
        self.calls = []

    def request(self, command, data, *, timeoutMs):
        self.calls.append((command, data))
        reply = self.replies.popleft()
        future = Future()
        if isinstance(reply, Exception):
            future.set_exception(reply)
        else:
            future.set_result(reply)
        return future


class FakeRunner:
    def __init__(self):
        self.pending = deque()

    def submit(self, work, done, failed, *, owner):
        self.pending.append((work, done, failed))

    def finish(self):
        work, done, failed = self.pending.popleft()
        try:
            result = asyncio.run(work)
        except Exception as error:
            failed(error)
        else:
            done(result)


@pytest.mark.parametrize("url", [
    "file:///tmp/archive.zip", "magnet:?xt=x", "https://name@example.com/a",
    "https://@example.com/a", "https://example.com\\@other.example/a",
    "https://example.com:65536/a", "ftp://name:@example.com/a",
])
def test_rejects_unsupported_sources_and_embedded_login(url):
    with pytest.raises(ValueError):
        parseSource(url, False)


@pytest.mark.parametrize("path", [
    "/x", "a//b", "a/../b", "a/./b", "a\\b", "C:/b", "file:stream",
    "a/CON.txt", "LPT².log", "a/trimmed. ", "a/\x7f", "😀" * 91,
])
def test_rejects_unsafe_relative_path(path):
    with pytest.raises(ValueError):
        parsePath(path)


def test_ftp_origin_and_web_children():
    source = parseSource("ftps://example.com/folder/", False)
    assert source.request() == ("ListFiles", {"url": source.url})
    assert parseCatalog(source, catalog(item("目录/a", "ftps://EXAMPLE.com:990/folder/a")))
    for url in ("ftps://example.com:21/a", "ftp://example.com/a", "ftps://other.example/a"):
        with pytest.raises(ValueError):
            parseCatalog(source, catalog(item("a", url)))
    source = parseSource("https://github.com/org/repo", False)
    assert parseCatalog(source, catalog(item("a", "https://cdn.example.com/a")))
    with pytest.raises(ValueError):
        parseCatalog(source, catalog(item("a", "ftp://example.com/a")))
    with pytest.raises(ValueError):
        parseSource("ftps://example.com/a.zip", True)


def test_uses_zip_source_safe_subdirectory_and_keep_both(tmp_path):
    source = parseSource("https://example.com/a.zip", True)
    assert source.request() == ("ListArchive", {"url": source.url, "headers": {}})
    entry, = parseCatalog(source, catalog(item("目录/a.bin", "", size=0, sha256="aB" * 32)))
    folder = tmp_path / "目录"
    folder.mkdir()
    existing = folder / "a.bin"
    existing.write_bytes(b"keep")
    command, data = buildTransfer(source, CollectionJob(0, entry, "cat_other", False), str(tmp_path))
    assert command == "CreateTransfer"
    assert data == {
        "spec": {
            "url": source.url, "filename": "a.bin", "folder": str(folder), "headers": {},
            "conflictPolicy": "RENAME", "autoStart": False,
        },
        "options": {"categoryId": "cat_other", "sha256": "aB" * 32, "zipEntry": "目录/a.bin"},
    }
    assert existing.read_bytes() == b"keep"


def test_ftps_login_rejects_other_sources_and_unsafe_children(tmp_path):
    source = parseSource("ftps://example.com/root/", False)
    login = parseLogin(source, "account", "passphrase")
    assert "account" not in repr(login) and "passphrase" not in repr(login)
    with pytest.raises(ValueError):
        parseLogin(parseSource("ftp://example.com/root/", False), "account", "passphrase")
    with pytest.raises(ValueError):
        parseLogin(source, "account", "bad\nvalue")
    with pytest.raises(ValueError):
        parseSource("ftps://example.com/other/", False).request(login)
    for url in (
        "ftp://example.com/root/a", "ftps://elsewhere.example/root/a",
        "ftps://example.com:21/root/a", "ftps://account@example.com/root/a",
    ):
        with pytest.raises(ValueError):
            parseCatalog(source, catalog(item("a", url)))
        job = CollectionJob(0, CollectionEntry("a", ("a",), url, None, None), None, True)
        with pytest.raises(ValueError):
            buildTransfer(source, job, str(tmp_path), login)
    login.clear()
    with pytest.raises(ValueError):
        source.request(login)


def test_rejects_invalid_catalog_metadata():
    source = parseSource("https://example.com/a.zip", True)
    for response in (
        catalog(item("a", size=True)), catalog(item("a", sha256="unknown")),
        catalog(item("a"), item("a")), catalog(*([item("a")] * (MAX_CATALOG + 1))),
    ):
        with pytest.raises(ValueError):
            parseCatalog(source, response)


@pytest.mark.parametrize("isSymlink", [True, False])
def test_blocks_symlinks_and_reparse_points(tmp_path, monkeypatch, isSymlink):
    link = tmp_path / "link"
    realLstat = Path.lstat

    def lstat(path):
        if path == link:
            return SimpleNamespace(
                st_mode=stat.S_IFLNK if isSymlink else stat.S_IFDIR,
                st_file_attributes=0 if isSymlink else stat.FILE_ATTRIBUTE_REPARSE_POINT,
            )
        return realLstat(path)

    monkeypatch.setattr(Path, "lstat", lstat)
    with pytest.raises(ValueError):
        checkOutput(tmp_path, ("link", "file.bin"))
    with pytest.raises(ValueError):
        checkOutput(link, ("file.bin",))
    with pytest.raises(ValueError):
        checkOutput(tmp_path, ("link",))


def test_batch_mixes_known_failures_and_stops_after_unknown_result(tmp_path):
    source = parseSource("https://example.com/a.zip", True)
    entries = parseCatalog(source, catalog(*(item(str(i)) for i in range(4))))
    jobs = [CollectionJob(i, entry, None, True) for i, entry in enumerate(entries)]
    ipc = FakeIpc(IpcCommandError("invalid_folder", "无法创建目录"), created("tsk_ok"), TimeoutError())
    results = asyncio.run(submitBatch(ipc, source, jobs, str(tmp_path), Event()))
    assert [job.index for job in results] == [0, 1, 2]
    assert results[0].error == "无法创建目录"
    assert results[1].taskId == "tsk_ok"
    assert results[2].isUncertain
    assert [data["options"]["zipEntry"] for _, data in ipc.calls] == ["0", "1", "2"]

    stopped = Event()
    stopped.set()
    assert not asyncio.run(submitBatch(ipc, source, jobs, str(tmp_path), stopped))
    with pytest.raises(ValueError):
        asyncio.run(submitBatch(ipc, source, jobs[:1] * (MAX_BATCH + 1), str(tmp_path), Event()))
    assert len(ipc.calls) == 3


def test_page_switch_retry_and_never_resubmit_success(qapp, qtTrap, tmp_path):
    response = catalog(item("a.bin"), item("sub/b.bin"))
    ipc = FakeIpc(
        response, response,
        created("tsk_a"), IpcCommandError("invalid_folder", "目录不可用"),
        created("tsk_b"), {"type": "Ack"},
        response,
    )
    runner = FakeRunner()
    page = RsCollectionPage(ipc, runner, SimpleNamespace(matchByName=lambda name: ""))
    page.folderEdit.setText(str(tmp_path))
    page.urlEdit.setText("https://example.com/old.zip")
    page.modeBox.setCurrentIndex(1)
    page.fetch()
    page.urlEdit.setText("https://example.com/new.zip")
    runner.finish()
    assert page.model.rowCount() == 0
    page.fetch()
    runner.finish()
    assert page.proxy.rowCount() == 2
    page.selectButton.click()
    page.laterButton.click()
    runner.finish()
    assert page.model.item(0, 2).text() == "已创建任务"
    assert "目录不可用" in page.model.item(1, 2).text()
    page.retryButton.click()
    runner.finish()
    assert ipc.calls[-1][0] == "CreateTransfer"
    assert ipc.calls[-1][1]["options"]["zipEntry"] == "sub/b.bin"
    assert ipc.calls[-1][1]["spec"]["autoStart"] is False

    ipc.eventReceived.emit("TaskSnapshot", {"tasks": [
        {"taskId": "tsk_a", "status": "completed"},
        {"taskId": "tsk_b", "status": "failed", "outputPath": str(tmp_path / "sub" / "b.bin"),
         "lastError": {"message": "SHA-256 校验失败"}},
    ]}, 1)
    assert "SHA-256" in page.model.item(1, 2).text()
    page.model.item(1, 0).setCheckState(Qt.CheckState.Checked)
    page.retryButton.click()
    runner.finish()
    assert ipc.calls[-1] == ("TaskAction", {"taskId": "tsk_b", "action": "resume"})

    ipc.stateReceived.emit({"tasks": [{"taskId": "tsk_a", "status": "completed"},
                                     {"taskId": "tsk_b", "status": "completed"}]})
    page.fetch()
    runner.finish()
    page.selectButton.click()
    assert not page.downloadButton.isEnabled()
    assert not page.retryButton.isEnabled()
    assert [command for command, _ in ipc.calls].count("CreateTransfer") == 3
    ipc.shuttingDown.emit()
    assert not page.fetchButton.isEnabled()


def test_page_ftps_login_is_scoped_to_source_and_cleared_on_exit(qapp, qtTrap, tmp_path):
    source = "ftps://example.com/root/"
    child = "ftps://EXAMPLE.com:990/root/a.bin"
    response = catalog(item("a.bin", child))
    ipc = FakeIpc(
        response, IpcCommandError("denied", "account: passphrase"),
        catalog(), IpcCommandError("denied", "account: passphrase"),
    )
    runner = FakeRunner()
    page = RsCollectionPage(ipc, runner, SimpleNamespace(matchByName=lambda name: ""))
    page.folderEdit.setText(str(tmp_path))
    page.urlEdit.setText("ftp://example.com/root/")
    assert page.loginButton.isHidden()
    page.urlEdit.setText(source)
    assert not page.loginButton.isHidden()
    page.loginButton.click()
    dialog = page._loginDialog
    dialog.usernameEdit.setText("account")
    dialog.passwordEdit.setText("passphrase")
    dialog.accept()
    assert not dialog.usernameEdit.text() and not dialog.passwordEdit.text()
    runner.finish()
    login = {"username": "account", "password": "passphrase"}
    assert ipc.calls[0] == ("ListFiles", {"url": source, "ftpLogin": login})
    page.selectButton.click()
    page.laterButton.click()
    runner.finish()
    command, data = ipc.calls[1]
    assert command == "CreateTransfer"
    assert data["spec"]["url"] == child
    assert data["options"]["ftpLogin"] == login
    assert "passphrase" not in page.model.item(0, 2).text()
    assert not page._results

    newSource = "ftps://example.com/other/"
    page.urlEdit.setText(newSource)
    assert page._login is None and not page._loginResults
    page.fetch()
    runner.finish()
    assert ipc.calls[2] == ("ListFiles", {"url": newSource})
    page.loginButton.click()
    dialog = page._loginDialog
    dialog.usernameEdit.setText("account")
    dialog.passwordEdit.setText("passphrase")
    dialog.accept()
    runner.finish()
    assert "passphrase" not in page.messageLabel.text()
    ipc.shuttingDown.emit()
    assert page._login is None and not page.loginButton.isEnabled()
