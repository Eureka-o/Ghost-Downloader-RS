from __future__ import annotations

import copy
from concurrent.futures import Future

import pytest
from PySide6.QtCore import QCoreApplication, QEvent

from app.config.cfg import cfg
from app.rs_bridge.config_bridge import ConfigBridge
from app.rs_bridge.ipc import IpcCommandError
from tests_rs.conftest import defaultAppConfig


class FakeIpc:
    def __init__(self):
        self.calls = []

    def request(self, command, data=None, **kwargs):
        future = Future()
        self.calls.append((command, data, future))
        return future


def test_peer_settings_sync_and_preserve_backend_options(qapp):
    ipc = FakeIpc()
    bridge = ConfigBridge(ipc, cfg)
    items = (cfg.torrentEnabled, cfg.ed2kEnabled, cfg.ed2kAllowUpload, cfg.ed2kAllowIncoming)
    previous = [item.value for item in items]
    remote = defaultAppConfig()
    remote.update(torrentEnabled=False, torrent={"files": [1], "trackers": ["https://example.invalid"], "dht": True},
                  ed2k={"enabled": False, "allowUpload": False, "allowIncoming": False,
                        "listenPort": 4662, "serverLists": ["local-list"]})
    original = copy.deepcopy(remote)
    try:
        bridge.applyRemote(remote, 1)
        assert [item.value for item in items] == [False] * 4
        options = bridge.torrentOptions()
        assert options == {"trackers": ["https://example.invalid"], "dht": True}
        options["trackers"].clear()
        assert bridge.torrentOptions()["trackers"] == ["https://example.invalid"]
        cfg.set(cfg.torrentEnabled, True, save=False)
        cfg.set(cfg.ed2kEnabled, True, save=False)
        cfg.set(cfg.ed2kAllowUpload, True, save=False)
        merged = bridge._buildMergedConfig(bridge._pendingPatch)
        assert merged["torrentEnabled"] is True
        assert merged["torrent"] == original["torrent"]
        assert merged["ed2k"] == {**original["ed2k"], "enabled": True, "allowUpload": True}
        assert remote == original
        assert ipc.calls == []
    finally:
        bridge.deleteLater()
        QCoreApplication.sendPostedEvents(bridge, QEvent.Type.DeferredDelete)
        for item, value in zip(items, previous):
            cfg.set(item, value, save=False)


def test_peer_remote_updates_keep_pending_consent(qapp):
    bridge = ConfigBridge(FakeIpc(), cfg)
    previous = cfg.ed2kAllowIncoming.value
    try:
        remote = defaultAppConfig(ed2k={"enabled": False, "allowUpload": False, "allowIncoming": False})
        bridge.applyRemote(remote, 1)
        cfg.set(cfg.ed2kAllowIncoming, True, save=False)
        bridge.applyRemote(remote, 2)
        assert cfg.ed2kAllowIncoming.value is True
        assert not bridge.isPeerAllowed("ed2k")
        assert bridge._buildMergedConfig(bridge._pendingPatch)["ed2k"]["allowIncoming"] is True
    finally:
        bridge.deleteLater()
        QCoreApplication.sendPostedEvents(bridge, QEvent.Type.DeferredDelete)
        cfg.set(cfg.ed2kAllowIncoming, previous, save=False)


@pytest.fixture
def peerBridge(qapp):
    ipc = FakeIpc()
    bridge = ConfigBridge(ipc, cfg)
    items = (cfg.torrentEnabled, cfg.ed2kEnabled, cfg.ed2kAllowUpload, cfg.ed2kAllowIncoming)
    previous = [item.value for item in items]
    yield bridge, ipc
    bridge.close()
    bridge.deleteLater()
    QCoreApplication.sendPostedEvents(bridge, QEvent.Type.DeferredDelete)
    for item, value in zip(items, previous):
        cfg.set(item, value, save=False)


def test_peer_consent_waits_for_ack_and_disable_blocks_immediately(qapp, peerBridge):
    bridge, ipc = peerBridge
    bridge.applyRemote(defaultAppConfig(torrentEnabled=False), 5)
    cfg.set(cfg.torrentEnabled, True, save=False)
    assert cfg.torrentEnabled.value is True
    assert not bridge.isPeerAllowed("torrent")
    future = bridge.flush()
    assert future is ipc.calls[-1][2]
    assert not bridge.isPeerAllowed("torrent")
    future.set_result({"type": "Ack", "data": None})
    qapp.processEvents()
    assert bridge.isPeerAllowed("torrent")
    bridge.applyRemote(defaultAppConfig(torrentEnabled=False), 5)
    assert bridge.isPeerAllowed("torrent")
    cfg.set(cfg.torrentEnabled, False, save=False)
    assert not bridge.isPeerAllowed("torrent")


@pytest.mark.parametrize("confirmed", [False, True])
def test_peer_save_failure_rolls_back_and_reports(qapp, peerBridge, confirmed):
    bridge, _ = peerBridge
    errors = []
    bridge.saveFailed.connect(errors.append)
    bridge.applyRemote(defaultAppConfig(torrentEnabled=confirmed), 1)
    cfg.set(cfg.torrentEnabled, not confirmed, save=False)
    future = bridge.flush()
    error = IpcCommandError("storage_error", "write failed")
    future.set_exception(error)
    qapp.processEvents()
    assert cfg.torrentEnabled.value is confirmed
    assert bridge.isPeerAllowed("torrent") is confirmed
    assert errors == [error]


def test_peer_newer_edit_survives_failed_save_and_late_remote_updates(qapp, peerBridge):
    bridge, ipc = peerBridge
    bridge.applyRemote(defaultAppConfig(torrentEnabled=False), 4)
    cfg.set(cfg.torrentEnabled, True, save=False)
    future = bridge.flush()
    cfg.set(cfg.torrentEnabled, False, save=False)
    bridge.onConfigChanged(defaultAppConfig(torrentEnabled=True), 6)
    future.set_exception(IpcCommandError("invalid_network", "invalid options"))
    qapp.processEvents()
    bridge.onConfigChanged(defaultAppConfig(torrentEnabled=True), 5)
    assert cfg.torrentEnabled.value is False
    assert not bridge.isPeerAllowed("torrent")
    bridge.flush()
    assert ipc.calls[-1][1]["expectedRevision"] == 6
    assert ipc.calls[-1][1]["config"]["torrentEnabled"] is False


def test_peer_save_conflict_uses_get_state_reply(qapp, peerBridge):
    bridge, ipc = peerBridge
    bridge.applyRemote(defaultAppConfig(torrentEnabled=False), 2)
    cfg.set(cfg.torrentEnabled, True, save=False)
    bridge.flush().set_exception(IpcCommandError("config_conflict", "stale revision"))
    qapp.processEvents()
    assert ipc.calls[-1][0] == "GetState"
    assert not bridge.isPeerAllowed("torrent")
    ipc.calls[-1][2].set_result({
        "type": "State",
        "data": {"config": defaultAppConfig(torrentEnabled=False), "configRevision": 3},
    })
    qapp.processEvents()
    assert cfg.torrentEnabled.value is True
    bridge.flush()
    assert ipc.calls[-1][1]["expectedRevision"] == 3
    assert ipc.calls[-1][1]["config"]["torrentEnabled"] is True


def test_peer_timeout_keeps_ed2k_blocked_until_snapshot(qapp, peerBridge):
    bridge, ipc = peerBridge
    remote = defaultAppConfig(ed2k={"enabled": True, "allowUpload": True, "allowIncoming": True})
    bridge.applyRemote(remote, 1)
    assert bridge.isPeerAllowed("ed2k")
    cfg.set(cfg.ed2kAllowIncoming, False, save=False)
    assert not bridge.isPeerAllowed("ed2k")
    bridge.flush().set_exception(TimeoutError("save timed out"))
    qapp.processEvents()
    assert cfg.ed2kAllowIncoming.value is True
    assert not bridge.isPeerAllowed("ed2k")
    assert ipc.calls[-1][0] == "GetState"
    updated = {**remote, "ed2k": {**remote["ed2k"], "allowIncoming": False}}
    ipc.calls[-1][2].set_result({
        "type": "State",
        "data": {"config": updated, "configRevision": 2},
    })
    qapp.processEvents()
    assert cfg.ed2kAllowIncoming.value is False
    assert not bridge.isPeerAllowed("ed2k")


def test_peer_disconnect_and_close_discard_late_replies(qapp, peerBridge):
    bridge, _ = peerBridge
    bridge.applyRemote(defaultAppConfig(torrentEnabled=False), 9)
    cfg.set(cfg.torrentEnabled, True, save=False)
    oldSave = bridge.flush()
    bridge.onDisconnected("pipe closed")
    bridge.onConfigChanged(defaultAppConfig(torrentEnabled=True), 10)
    assert not bridge.isPeerAllowed("torrent")
    bridge.applyRemote(defaultAppConfig(torrentEnabled=False), 1)
    cfg.set(cfg.torrentEnabled, True, save=False)
    newSave = bridge.flush()
    oldSave.set_result({"type": "Ack", "data": None})
    qapp.processEvents()
    assert not bridge.isPeerAllowed("torrent")
    assert bridge.flush() is newSave
    bridge.close()
    newSave.set_result({"type": "Ack", "data": None})
    bridge.applyRemote(defaultAppConfig(torrentEnabled=True), 2)
    qapp.processEvents()
    assert not bridge.isPeerAllowed("torrent")
