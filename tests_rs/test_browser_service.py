from __future__ import annotations

import io
import struct
import zipfile
from concurrent.futures import Future
from pathlib import Path

import pytest

from app.models.task import TaskError
from app.rs_bridge.browser_service import RsBrowserService, _extractCrxToDir
from app.services.port_listener import ListenStatus


class FakeBrowserIpc:
    def __init__(self):
        self.calls: list[tuple[str, dict | None]] = []

    def request(self, cmd, data=None, *, timeoutMs=10000):
        self.calls.append((cmd, data))
        f = Future()
        if cmd == "RegenerateToken":
            f.set_result({"type": "TokenRegenerated", "data": {"token": "tok_new_123"}})
        else:
            f.set_result({"type": "Ack", "data": None})
        return f


def _makeCrx3(files: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        for name, data in files.items():
            zf.writestr(name, data)
    header = b"\x00" * 16
    return b"Cr24" + struct.pack("<II", 3, len(header)) + header + buf.getvalue()


def test_browser_service_pair_sessions_and_token():
    ipc = FakeBrowserIpc()
    svc = RsBrowserService(ipc)
    tokens = []
    pairs = []
    svc.tokenRegenerated.connect(tokens.append)
    svc.pairRequestChanged.connect(pairs.append)

    svc.applyListenState({
        "status": "listening",
        "port": 14370,
        "sessions": [{"installType": "development", "version": "3.0.2", "clientKind": "chromium"}],
    })
    assert svc.listenState.status == ListenStatus.LISTENING
    assert svc.listenState.port == 14370
    assert len(svc.sessions) == 1 and svc.sessions[0].version == "3.0.2"

    svc.applyPairRequest({
        "handle": "pair_99",
        "requestId": "req_abc",
        "peerAddress": "127.0.0.1:50000",
        "extensionVersion": "3.0.2",
        "clientKind": "chromium",
    })
    assert pairs[-1].handle == "pair_99"
    svc.approvePair("req_abc")
    assert ipc.calls[-1] == ("ApprovePair", {"handle": "pair_99"})
    svc.rejectPair("req_abc")
    assert ipc.calls[-1] == ("RejectPair", {"handle": "pair_99"})

    svc.regenerateToken()
    assert tokens == ["tok_new_123"]
    assert svc.pairToken == "tok_new_123"


def test_crx3_extract_and_path_traversal_guard(tmp_path: Path):
    crx = _makeCrx3({"manifest.json": b'{"version":"3.0.2"}', "sub/a.js": b"console.log(1)"})
    out = _extractCrxToDir(crx, tmp_path / "ext")
    assert (out / "manifest.json").read_bytes() == b'{"version":"3.0.2"}'
    assert (out / "sub" / "a.js").read_bytes() == b"console.log(1)"

    badCrx = _makeCrx3({"../escape.txt": b"nope"})
    with pytest.raises(TaskError):
        _extractCrxToDir(badCrx, tmp_path / "ext2")
