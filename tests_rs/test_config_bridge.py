from __future__ import annotations

import json
import time
from concurrent.futures import Future
from pathlib import Path

from PySide6.QtCore import QCoreApplication, QEvent
from qfluentwidgets import Theme
from shiboken6 import isValid

from app.config.cfg import CloseMode, NoticeStyle, cfg
from app.rs_bridge.config_bridge import ConfigBridge
from app.rs_bridge.ipc import IpcCommandError
from tests_rs.conftest import defaultAppConfig


class FakeConfigIpc:
    def __init__(self):
        self.calls: list[tuple[str, dict | None, Future]] = []

    def request(self, command: str, data=None, *, timeoutMs: int = 10000) -> Future:
        f: Future = Future()
        self.calls.append((command, data, f))
        return f


def test_global_settings_release_destroyed_bridge(qapp):
    bridge = ConfigBridge(FakeConfigIpc(), cfg)
    changes = []
    bridge.onLocalChanged = lambda key, value: changes.append((key, value))
    previous = cfg.autoSpeedUp.value
    try:
        cfg.set(cfg.autoSpeedUp, not previous, save=False)
        assert changes == [("autoSpeedUp", not previous)]
        bridge.deleteLater()
        QCoreApplication.sendPostedEvents(bridge, QEvent.Type.DeferredDelete)
        assert not isValid(bridge)
    finally:
        cfg.set(cfg.autoSpeedUp, previous, save=False)
    assert changes == [("autoSpeedUp", not previous)]


def test_config_bridge_mapping_debounce_and_no_secret_persistence(qapp, tmp_path: Path):
    ipc = FakeConfigIpc()
    tokens: list[str] = []
    bridge = ConfigBridge(ipc, cfg, onPairToken=tokens.append)

    remote = defaultAppConfig(
        maxActiveTasks=5,
        initialWorkers=12,
        maxWorkers=20,
        maxGlobalWorkers=40,
        minSegmentBytes=4 * 1024 * 1024,
        speedLimitEnabled=False,
        speedLimitBps=2048000,
        conflictPolicy="OVERWRITE",
        proxy={"mode": "custom", "customUrl": "http://127.0.0.1:7890", "bypassProxyForMirrors": True},
        theme="dark",
    )
    remote["browser"]["pairToken"] = "top_secret_pair_token"
    remote["huggingface"]["hasToken"] = True

    bridge.applyRemote(remote, 3)
    assert cfg.maxTaskNum.value == 5
    assert cfg.preBlockNum.value == 12
    assert cfg.maxWorkers.value == 20
    assert cfg.maxGlobalWorkers.value == 40
    assert cfg.autoSpeedUp.value is True
    assert cfg.maxReassignSize.value == 4096
    assert cfg.nameConflict.value == "overwrite"
    assert cfg.proxyServer.value == "http://127.0.0.1:7890"
    assert cfg.themeMode.value == Theme.DARK
    assert tokens == ["top_secret_pair_token"]
    assert bridge.hfHasToken is True
    # applyRemote must NOT trigger SaveConfig
    assert ipc.calls == []

    # Verify UserConfig.json allowlist strips daemon secrets and daemon-owned keys
    userConfig = tmp_path / "UserConfig.json"
    cfg.file = userConfig
    cfg.save()
    savedText = userConfig.read_text(encoding="utf-8")
    assert "top_secret_pair_token" not in savedText
    saved = json.loads(savedText)
    assert "Browser" not in saved
    assert "HuggingFace" not in saved
    assert "GitHub" not in saved
    assert "MaxWorkers" not in saved.get("GeneralDownload", {})
    assert "MaxGlobalWorkers" not in saved.get("GeneralDownload", {})

    # Multiple rapid local edits coalesce into a single SaveConfig preserving unexposed fields
    cfg.set(cfg.maxTaskNum, 7, save=False)
    cfg.set(cfg.proxyServer, "Auto", save=False)
    cfg.set(cfg.nameConflict, "ask", save=False)
    cfg.set(cfg.githubCustomSite, "", save=False)
    cfg.set(cfg.preBlockNum, 24, save=False)
    cfg.set(cfg.maxWorkers, 56, save=False)
    cfg.set(cfg.maxGlobalWorkers, 48, save=False)
    cfg.set(cfg.autoSpeedUp, False, save=False)

    f = bridge.flush()
    assert f is not None
    assert len(ipc.calls) == 1
    cmd, payload, fut = ipc.calls[0]
    assert cmd == "SaveConfig"
    assert payload["expectedRevision"] == 3
    sent = payload["config"]
    assert sent["maxActiveTasks"] == 7
    assert sent["conflictPolicy"] == "ASK"
    assert sent["proxy"] == {"mode": "system", "customUrl": None, "bypassProxyForMirrors": True}
    assert sent["initialWorkers"] == 24
    assert sent["maxWorkers"] == sent["maxGlobalWorkers"] == 56
    assert sent["autoSpeedup"] is False
    assert sent["efficiencyMode"] is True  # preserved unexposed field
    bridge.onConfigChanged(sent, 4)
    fut.set_result({"type": "Ack", "data": None})
    qapp.processEvents()
    assert cfg.maxWorkers.value == cfg.maxGlobalWorkers.value == 56
    assert cfg.autoSpeedUp.value is False
    assert len(ipc.calls) == 1


def test_config_bridge_conflict_reloads_and_reapplies_pending(qapp):
    ipc = FakeConfigIpc()
    bridge = ConfigBridge(ipc, cfg)
    bridge.applyRemote(defaultAppConfig(maxActiveTasks=3), 1)

    cfg.set(cfg.maxTaskNum, 6, save=False)
    bridge.flush()
    assert ipc.calls[0][0] == "SaveConfig"
    ipc.calls[0][2].set_exception(IpcCommandError("config_conflict", "revision mismatch"))

    deadline = time.monotonic() + 2.0
    while len(ipc.calls) < 2 and time.monotonic() < deadline:
        qapp.processEvents()
        time.sleep(0.01)
    assert ipc.calls[1][0] == "GetState"

    # Remote rev 2 arrives with another change; pending local maxActiveTasks=6 must be reapplied
    bridge.applyRemote(defaultAppConfig(maxActiveTasks=4, initialWorkers=10), 2)
    f = bridge.flush()
    assert f is not None
    assert ipc.calls[2][0] == "SaveConfig"
    assert ipc.calls[2][1]["expectedRevision"] == 2
    assert ipc.calls[2][1]["config"]["maxActiveTasks"] == 6
    assert ipc.calls[2][1]["config"]["initialWorkers"] == 10
    ipc.calls[2][2].set_result({"type": "Ack", "data": None})
    qapp.processEvents()


def test_desktop_idle_delay_round_trip_and_legacy_profile(qapp):
    ipc = FakeConfigIpc()
    bridge = ConfigBridge(ipc, cfg)
    remote = defaultAppConfig(autoExitIdle=False, closeAction="background")
    del remote["idleExitSecs"]
    remote["browser"]["shouldDraftTakenDownload"] = False
    bridge.applyRemote(remote, 4)
    assert cfg.shouldAutoExitIdle.value is False
    assert cfg.idleExitSecs.value == 15
    assert not cfg.shouldDraftTakenDownload.value
    assert ipc.calls == []
    cfg.set(cfg.shouldAutoExitIdle, True, save=False)
    cfg.set(cfg.idleExitSecs, 47, save=False)
    bridge.flush()
    assert len(ipc.calls) == 1
    cmd, payload, future = ipc.calls[0]
    assert cmd == "SaveConfig" and payload["expectedRevision"] == 4
    assert payload["config"] == dict(remote, autoExitIdle=True, idleExitSecs=47)
    future.set_result({"type": "Ack", "data": None})
    qapp.processEvents()
    bridge.close()


def test_config_bridge_parity_fields_and_preserves_unknown_keys(qapp):
    ipc = FakeConfigIpc()
    bridge = ConfigBridge(ipc, cfg)
    remote = defaultAppConfig(
        hideTrayIcon=True,
        closeAction="quit",
        noticeMode="popup",
        notifyComplete=True,
        noticeSound=True,
        clipboardSuggestions=False,
        clipboardInspect=True,
        autoExitIdle=True,
        categories={"rules": [{"name": "Docs"}]},
        network={"timeout": 30},
        linkPacks={"wrappedLinksEnabled": True},
        ed2k={"enabled": False},
        torrent={"enabled": False},
        updateChecks=False,
    )

    bridge.applyRemote(remote, 5)
    assert cfg.shouldShowTrayIcon.value is False
    assert cfg.closeMode.value == CloseMode.QUIT
    assert cfg.noticeStyle.value == NoticeStyle.POPUP
    assert cfg.isNoticeSoundEnabled.value is True
    assert cfg.isClipboardListenerEnabled.value is False
    assert cfg.isClipboardRequestEnabled.value is True
    assert ipc.calls == []

    # Mutate all new parity fields locally and ensure SaveConfig maps and preserves extras
    cfg.set(cfg.shouldShowTrayIcon, True, save=False)
    cfg.set(cfg.closeMode, CloseMode.BACKGROUND, save=False)
    cfg.set(cfg.noticeStyle, NoticeStyle.OFF, save=False)
    cfg.set(cfg.isNoticeSoundEnabled, False, save=False)
    cfg.set(cfg.isClipboardListenerEnabled, True, save=False)
    cfg.set(cfg.isClipboardRequestEnabled, False, save=False)

    bridge.flush()
    assert len(ipc.calls) == 1
    cmd, payload, fut = ipc.calls[0]
    assert cmd == "SaveConfig"
    assert payload["expectedRevision"] == 5
    sent = payload["config"]
    assert sent["hideTrayIcon"] is False
    assert sent["closeAction"] == "background"
    assert sent["noticeMode"] == "off"
    assert sent["notifyComplete"] is False
    assert sent["noticeSound"] is False
    assert sent["clipboardSuggestions"] is True
    assert sent["clipboardInspect"] is False
    # Extra daemon keys preserved untouched
    assert sent["autoExitIdle"] is True
    assert sent["categories"] == {"rules": [{"name": "Docs"}]}
    assert sent["network"] == {"timeout": 30}
    assert sent["linkPacks"] == {"wrappedLinksEnabled": True}
    assert sent["ed2k"] == {"enabled": False}
    assert sent["torrent"] == {"enabled": False}
    assert sent["updateChecks"] is False
    fut.set_result({"type": "Ack", "data": None})
    qapp.processEvents()

    # Switching back to SYSTEM sets notifyComplete=True
    cfg.set(cfg.noticeStyle, NoticeStyle.SYSTEM, save=False)
    bridge.flush()
    sent2 = ipc.calls[1][1]["config"]
    assert sent2["noticeMode"] == "system"
    assert sent2["notifyComplete"] is True
    ipc.calls[1][2].set_result({"type": "Ack", "data": None})
    qapp.processEvents()

    # Setting hideTrayIcon=False hydrates shouldShowTrayIcon=True
    bridge.onConfigChanged({**sent2, "hideTrayIcon": False, "closeAction": "ask"}, 6)
    assert cfg.shouldShowTrayIcon.value is True
    assert cfg.closeMode.value == CloseMode.ASK


def test_config_bridge_lowering_max_workers_clamps_initial_workers(qapp):
    assert cfg.preBlockNum.defaultValue == 8
    assert cfg.maxReassignSize.defaultValue == 512
    ipc = FakeConfigIpc()
    bridge = ConfigBridge(ipc, cfg)
    bridge.applyRemote(defaultAppConfig(initialWorkers=8, maxWorkers=16, maxGlobalWorkers=32), 1)
    assert cfg.preBlockNum.value == 8
    assert cfg.maxWorkers.value == 16

    cfg.set(cfg.maxWorkers, 4, save=False)
    bridge.flush()
    assert len(ipc.calls) == 1
    sent = ipc.calls[0][1]["config"]
    assert sent["maxWorkers"] == 4
    assert sent["initialWorkers"] == 4
    assert sent["maxGlobalWorkers"] == 32
    ipc.calls[0][2].set_result({"type": "Ack", "data": None})
    qapp.processEvents()

    bridge.onConfigChanged(defaultAppConfig(initialWorkers=10, maxWorkers=3, maxGlobalWorkers=2), 2)
    assert cfg.maxWorkers.value == 3
    assert cfg.preBlockNum.value == 3
    assert cfg.maxGlobalWorkers.value == 3
