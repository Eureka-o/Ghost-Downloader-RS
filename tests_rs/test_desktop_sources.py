from __future__ import annotations

import asyncio
from concurrent.futures import Future
from unittest.mock import Mock

import pytest

from app.config.cfg import cfg
from app.models.task import TaskError, TaskOptions
from app.rs_bridge import RsCategoryService, RsFeatureService, RsSpeedMeter, RsTaskService
from app.rs_bridge.feature_service import TorrentDraftCard
from app.rs_bridge.task import RsTask


class FakeIpc:
    def __init__(self):
        self.calls = []
        self.response = {}

    def request(self, command, data, *, timeoutMs):
        self.calls.append((command, data))
        response = Future()
        response.set_result(self.response)
        return response


@pytest.fixture
def desktop(qapp):
    items = (cfg.torrentEnabled, cfg.ed2kEnabled, cfg.ed2kAllowUpload, cfg.ed2kAllowIncoming)
    original = [item.value for item in items]
    for item in items:
        cfg.set(item, False, save=False)
    try:
        ipc = FakeIpc()
        bridge = Mock()
        bridge.isPeerAllowed.side_effect = lambda kind: (
            cfg.torrentEnabled.value if kind == "torrent" else all(i.value for i in items[1:])
        )
        tasks = RsTaskService(ipc, RsSpeedMeter(), Mock(), isPeerAllowed=bridge.isPeerAllowed)
        bridge.torrentOptions.return_value = {"dht": False, "connections": 9}
        features = RsFeatureService(ipc, tasks, RsCategoryService(), Mock(), bridge)
        yield ipc, features, tasks
    finally:
        for item, value in zip(items, original):
            cfg.set(item, value, save=False)


@pytest.mark.parametrize("scheme", ["ftp", "ftps"])
def test_manual_ftp_has_no_http_headers(desktop, tmp_path, scheme):
    ipc, features, tasks = desktop
    url = f"{scheme}://example.org/file.bin"
    ipc.response = {"type": "ProbeResult", "data": {"provider": "ftp", "fileSize": 37, "filename": "file.bin"}}
    assert features.match(url) and not features.matchPassive(url)
    task = asyncio.run(features.parse(TaskOptions(url=url, outputFolder=tmp_path, headers={"X-Private": "1"})))
    assert task.packId == "ftp_pack"
    assert ipc.calls == [("ProbeUrl", {"url": url, "headers": {}})]
    task.setOptions({"headers": {"X-Private": "2"}, "subworkerCount": 8})
    tasks.add(task)
    spec = ipc.calls[-1][1]["spec"]
    assert spec["headers"] == {} and spec["workers"] == 1
    for bad in (f"{scheme}://user@example.org/a", f"{scheme}://example.org/folder/"):
        assert not features.match(bad)
        with pytest.raises(TaskError):
            asyncio.run(features.parse(TaskOptions(url=bad)))
    assert len(ipc.calls) == 2


def test_torrent_requires_consent_and_uses_one_based_selection(desktop, tmp_path):
    ipc, features, tasks = desktop
    url = "file:///C:/fixtures/two%20files.torrent"
    options = TaskOptions(url=url, headers={"X-Private": "1"}, outputFolder=tmp_path)
    with pytest.raises(TaskError):
        asyncio.run(features.parse(options))
    assert not ipc.calls
    cfg.set(cfg.torrentEnabled, True, save=False)
    assert features.fileTypes()[0].extensions == (".torrent",)
    assert features.match(url) and not features.matchPassive(url)
    magnet = "magnet:?xt=urn:btih:" + "a" * 40
    assert features.match(magnet) and not features.matchPassive(magnet)
    ipc.response = {"type": "FileCatalog", "data": [
        {"relativePath": "folder/a.bin", "size": 61, "url": url},
        {"relativePath": "b.bin", "size": 18, "url": url},
    ]}
    task = asyncio.run(features.parse(options))
    assert ipc.calls == [("ListTorrent", {"url": url})]
    assert task.name == "two files" and task.packId == "bittorrent_pack"
    assert task.fileSize == 79 and task.isOutputFolder and not task.headers
    card = features.draftCard(task)
    assert isinstance(card, TorrentDraftCard)
    assert card._selectFilesButton is not None
    card.deleteLater()
    for invalid in (set(), {0}, {1, 3}):
        with pytest.raises(TaskError):
            task.setSelection(invalid)
    task.setSelection({2})
    assert task.fileSize == 18
    tasks.add(task, autoStart=False)
    command, data = ipc.calls[-1]
    assert command == "CreateTransfer"
    assert data["spec"]["headers"] == {} and not data["spec"]["autoStart"]
    assert data["options"]["torrent"] == {"connections": 9, "dht": False, "files": [2]}
    cfg.set(cfg.torrentEnabled, False, save=False)
    with pytest.raises(TaskError):
        tasks.add(task)
    assert len(ipc.calls) == 2


@pytest.mark.parametrize("infoHash", ["bA" * 20, "XY23" * 8])
def test_bare_torrent_hash_needs_manual_input_and_permission(desktop, tmp_path, infoHash):
    ipc, features, tasks = desktop
    options = TaskOptions(url=infoHash, outputFolder=tmp_path, headers={"X-Private": "1"})
    with pytest.raises(TaskError):
        asyncio.run(features.parse(options))
    assert not ipc.calls
    cfg.set(cfg.torrentEnabled, True, save=False)
    assert features.match(infoHash) and not features.matchPassive(infoHash)
    ipc.response = {"type": "FileCatalog", "data": [{"relativePath": "test.bin", "size": 10}]}
    task = asyncio.run(features.parse(options))
    assert ipc.calls == [("ListTorrent", {"url": infoHash})]
    tasks.add(task, autoStart=False)
    assert ipc.calls[-1][1]["spec"]["headers"] == {}


def test_ed2k_requires_each_permission_and_remote_torrents_remain_http(desktop, tmp_path):
    ipc, features, tasks = desktop
    url = "ed2k://|file|sample.bin|3|" + "a" * 32 + "|/"
    options = TaskOptions(url=url, outputFolder=tmp_path)
    for item in (cfg.ed2kEnabled, cfg.ed2kAllowUpload, cfg.ed2kAllowIncoming):
        assert not features.match(url)
        with pytest.raises(TaskError):
            asyncio.run(features.parse(options))
        cfg.set(item, True, save=False)
    assert not ipc.calls
    assert features.match(url) and not features.matchPassive(url)
    ipc.response = {"type": "ProbeResult", "data": {"provider": "ed2k", "fileSize": 3, "filename": "sample.bin"}}
    task = asyncio.run(features.parse(options))
    tasks.add(task)
    assert task.packId == "ed2k_pack" and not ipc.calls[-1][1]["spec"]["headers"]
    remote = "https://example.org/a.torrent"
    ipc.response = {"type": "ProbeResult", "data": {"provider": "direct", "filename": "a.torrent"}}
    http = asyncio.run(features.parse(TaskOptions(url=remote, headers={})))
    assert http.packId == "http_pack" and ipc.calls[-1][0] == "ProbeUrl"


@pytest.mark.parametrize("provider,pack", [("zip", "zip_pack"), ("media", "ffmpeg_pack"), ("torrent", "bittorrent_pack")])
def test_non_http_projection(provider, pack):
    task = RsTask.fromSummary({"taskId": "123", "provider": provider, "status": "paused"})
    assert task.packId == pack and not task.canEdit


def test_torrent_padding_keeps_gui_selection_indices(desktop, tmp_path):
    from PySide6.QtCore import Qt
    from PySide6.QtWidgets import QWidget

    ipc, features, tasks = desktop
    cfg.set(cfg.torrentEnabled, True, save=False)
    options = TaskOptions(url="file:///C:/fixtures/preview.torrent", outputFolder=tmp_path)
    ipc.response = {"type": "FileCatalog", "data": [
        {"relativePath": "a.bin", "size": 61, "torrentRoot": "Actual root"},
        {"relativePath": ".pad/7", "size": 7, "padding": True},
        {"relativePath": "b.bin", "size": 18},
    ]}
    task = asyncio.run(features.parse(options))
    assert task.name == "Actual root" and task.isOutputFolder
    assert [(file.index, file.relativePath) for file in task.files] == [(1, "a.bin"), (3, "b.bin")]
    assert task.fileSize == 79

    tasks.add(task, autoStart=False)
    assert ipc.calls[-1][1]["options"]["torrent"]["files"] == []
    with pytest.raises(TaskError):
        task.setSelection({2})

    parent = QWidget()
    dialog = TorrentDraftCard.fileSelectDialog(task, RsCategoryService(), parent)
    try:
        assert dialog.treeModel.rowCount() == 2
        dialog.clearButton.click()
        dialog.treeModel.item(1).setCheckState(Qt.CheckState.Checked)
        task.setSelection(dialog.selectedIndexes())
    finally:
        dialog.deleteLater()
        parent.deleteLater()

    assert task.fileSize == 18
    tasks.add(task, autoStart=False)
    command, data = ipc.calls[-1]
    assert command == "CreateTransfer"
    assert data["options"]["torrent"]["files"] == [3]


def test_torrent_rejects_catalog_with_only_padding(desktop):
    ipc, features, _ = desktop
    cfg.set(cfg.torrentEnabled, True, save=False)
    ipc.response = {"type": "FileCatalog", "data": [
        {"relativePath": ".pad/7", "size": 7, "padding": True, "torrentRoot": "Actual root"},
    ]}
    options = TaskOptions(url="file:///C:/fixtures/preview.torrent")
    with pytest.raises(TaskError, match="种子没有可下载的文件"):
        asyncio.run(features.parse(options))
    assert [command for command, _ in ipc.calls] == ["ListTorrent"]


@pytest.mark.parametrize(("items", "name", "isFolder"), [
    ([{"relativePath": "a.bin", "size": 61}], "a.bin", False),
    ([{"relativePath": "sub/a.bin", "size": 61}], "preview", True),
    ([{"relativePath": "a.bin", "size": 61, "torrentRoot": "Actual root"}], "Actual root", True),
    ([
        {"relativePath": ".pad/7", "size": 7, "padding": True, "torrentRoot": "Actual root"},
        {"relativePath": "sub/a.bin", "size": 61},
    ], "Actual root", True),
])
def test_torrent_draft_uses_catalog_output_shape(desktop, items, name, isFolder):
    ipc, features, _ = desktop
    cfg.set(cfg.torrentEnabled, True, save=False)
    ipc.response = {"type": "FileCatalog", "data": items}
    options = TaskOptions(url="file:///C:/fixtures/preview.torrent")
    task = asyncio.run(features.parse(options))
    assert task.name == name and task.isOutputFolder is isFolder
