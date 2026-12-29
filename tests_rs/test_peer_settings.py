from __future__ import annotations

import copy
from concurrent.futures import Future

from PySide6.QtCore import QCoreApplication, QEvent

from app.config.cfg import cfg
from app.rs_bridge.config_bridge import ConfigBridge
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
        assert bridge._buildMergedConfig(bridge._pendingPatch)["ed2k"]["allowIncoming"] is True
    finally:
        bridge.deleteLater()
        QCoreApplication.sendPostedEvents(bridge, QEvent.Type.DeferredDelete)
        cfg.set(cfg.ed2kAllowIncoming, previous, save=False)
