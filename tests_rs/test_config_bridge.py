from __future__ import annotations

import json
import time
from concurrent.futures import Future
from pathlib import Path

from qfluentwidgets import Theme

from app.config.cfg import cfg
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


def test_config_bridge_mapping_debounce_and_no_secret_persistence(qapp, tmp_path: Path):
    ipc = FakeConfigIpc()
    tokens: list[str] = []
    bridge = ConfigBridge(ipc, cfg, onPairToken=tokens.append)

    remote = defaultAppConfig(
        maxActiveTasks=5,
        initialWorkers=12,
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

    # Multiple rapid local edits coalesce into a single SaveConfig preserving unexposed fields
    cfg.set(cfg.maxTaskNum, 7, save=False)
    cfg.set(cfg.proxyServer, "Auto", save=False)
    cfg.set(cfg.nameConflict, "ask", save=False)
    cfg.set(cfg.githubCustomSite, "", save=False)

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
    assert sent["maxWorkers"] == 16  # preserved unexposed field
    assert sent["efficiencyMode"] is True  # preserved unexposed field
    fut.set_result({"type": "Ack", "data": None})
    qapp.processEvents()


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
