from __future__ import annotations

import os
import sys
from pathlib import Path

import pytest

os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))


def defaultAppConfig(**overrides) -> dict:
    cfg = {
        "schemaVersion": 2,
        "downloadFolder": str(Path.home() / "Downloads"),
        "conflictPolicy": "RENAME",
        "maxActiveTasks": 3,
        "initialWorkers": 8,
        "maxWorkers": 16,
        "maxGlobalWorkers": 32,
        "minSegmentBytes": 2097152,
        "autoSpeedup": True,
        "speedLimitEnabled": False,
        "speedLimitBps": 4194304,
        "sparseFiles": True,
        "proxy": {"mode": "direct", "customUrl": None, "bypassProxyForMirrors": True},
        "browser": {
            "enabled": True,
            "port": 14370,
            "autoSelectPort": True,
            "shouldDraftTakenDownload": True,
            "pairToken": "tok_secret_test",
        },
        "github": {"enabled": True, "selectedSite": "__auto__", "customSite": None},
        "huggingface": {
            "enabled": True,
            "mirror": "https://hf-mirror.com",
            "customMirror": None,
            "hasToken": False,
            "allowTokenOnMirror": False,
        },
        "startInTray": True,
        "autoStart": False,
        "autoExitIdle": True,
        "idleExitSecs": 15,
        "efficiencyMode": True,
        "trimIdleWorkingSet": True,
        "theme": "auto",
    }
    cfg.update(overrides)
    return cfg


def defaultAppState(**overrides) -> dict:
    state = {
        "daemonId": "daemon-test-1",
        "appVersion": "0.1.0",
        "config": defaultAppConfig(),
        "configRevision": 1,
        "tasks": [],
        "waitingOrder": [],
        "pendingPair": None,
        "drafts": [],
        "listenState": {
            "status": "listening",
            "port": 14370,
            "ipv6Enabled": True,
            "connectedClients": 0,
            "sessions": [],
            "error": None,
        },
        "pendingRoutes": [],
        "totalSpeedBps": 0,
        "activeCount": 0,
        "githubSites": [f"https://gh{i}.example.com" for i in range(21)],
    }
    state.update(overrides)
    return state


@pytest.fixture(autouse=True)
def isolate_cfg_file(tmp_path):
    """Prevent qfluentwidgets QConfig.save() from writing config/config.json into the repo root."""
    from app.config.cfg import cfg
    prev = getattr(cfg, "file", None)
    cfg.file = tmp_path / "UserConfig.json"
    try:
        yield cfg.file
    finally:
        if prev is not None:
            cfg.file = prev


@pytest.fixture
def qapp():
    from PySide6.QtWidgets import QApplication
    app = QApplication.instance()
    if app is None:
        app = QApplication(["pytest"])
    return app


@pytest.fixture
def qtTrap():
    """Fail test immediately if any unhandled Qt slot exception hits sys.excepthook."""
    errors: list[BaseException] = []
    prev = sys.excepthook

    def hook(excType, value, tb):
        errors.append(value)

    sys.excepthook = hook
    try:
        yield errors
    finally:
        sys.excepthook = prev
    assert not errors, f"Unhandled Qt exceptions: {errors!r}"
