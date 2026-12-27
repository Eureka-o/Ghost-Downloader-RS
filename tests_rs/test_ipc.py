from __future__ import annotations

import json
import struct
import sys
import time

import pytest

from app.rs_bridge.ipc import DaemonIpcClient, IpcCommandError
from app.rs_bridge.protocol import (
    FrameDecoder,
    MAX_IPC_FRAME_BYTES,
    ProtocolError,
    cmdAssociations,
    cmdConfigureRpc,
    cmdRpcStatus,
    cmdStorageStatus,
    cmdSwitchStorage,
    defaultPipeName,
    encodeFrame,
)
from tests_rs.conftest import defaultAppState
from tests_rs.mock_pipe import MockPipeServer, encodeServerFrame


def test_default_pipe_name_sanitizes():
    assert defaultPipeName("Alice Bob!@#") == r"\\.\pipe\GhostDownloaderRS.Ipc.Alice_Bob___"
    assert defaultPipeName("a" * 50) == rf"\\.\pipe\GhostDownloaderRS.Ipc.{'a' * 32}"
    assert defaultPipeName("") == r"\\.\pipe\GhostDownloaderRS.Ipc.user"


def test_frame_decoder_partial_combined_and_errors():
    dec = FrameDecoder()
    f1 = encodeServerFrame("Ack", requestId=1, revision=1)
    f2 = encodeServerFrame("Toast", {"level": "info", "message": "hi"}, requestId=None, revision=2)
    combined = f1 + f2

    # Feed byte-by-byte / partial chunks
    out = []
    for i in range(0, len(combined), 3):
        out.extend(dec.feed(combined[i : i + 3]))
    assert len(out) == 2
    assert out[0]["requestId"] == 1 and out[0]["message"]["type"] == "Ack"
    assert out[1]["requestId"] is None and out[1]["message"]["data"]["message"] == "hi"

    # Zero-length frame rejected
    with pytest.raises(ProtocolError):
        dec.feed(struct.pack("<I", 0))

    # Oversized frame rejected
    with pytest.raises(ProtocolError):
        dec.feed(struct.pack("<I", MAX_IPC_FRAME_BYTES + 1))

    # Wrong version rejected
    badVer = encodeServerFrame("Ack", requestId=1, revision=1, version=1)
    with pytest.raises(ProtocolError):
        dec.feed(badVer)


def test_encode_frame_omits_data_for_unit_variants():
    raw = encodeFrame(7, "GetState")
    length = struct.unpack_from("<I", raw, 0)[0]
    assert length == len(raw) - 4
    assert b'"data"' not in raw


def test_new_parity_command_builders():
    def decode(cmd_tuple):
        cmd, data = cmd_tuple
        raw = encodeFrame(1, cmd, data)
        return json.loads(raw[4:].decode("utf-8"))["command"]

    assert decode(cmdAssociations()) == {"type": "Associations", "data": {"change": None}}
    assert decode(cmdAssociations(("app", True))) == {"type": "Associations", "data": {"change": ["app", True]}}
    assert decode(cmdStorageStatus()) == {"type": "StorageStatus"}
    assert decode(cmdSwitchStorage(True, False)) == {
        "type": "SwitchStorage",
        "data": {"portable": True, "migrate": False},
    }
    assert decode(cmdRpcStatus()) == {"type": "RpcStatus"}
    assert decode(cmdConfigureRpc(True, 16800, "sec")) == {
        "type": "ConfigureRpc",
        "data": {"enabled": True, "port": 16800, "secret": "sec"},
    }
    assert decode(cmdConfigureRpc(False, 16801, None)) == {
        "type": "ConfigureRpc",
        "data": {"enabled": False, "port": 16801, "secret": None},
    }


@pytest.mark.skipif(sys.platform != "win32", reason="Windows Named Pipe only")
def test_ipc_out_of_order_and_fragmented_frames(qapp):
    held = []

    def handler(srv: MockPipeServer, frame: dict):
        cmd = frame["command"]["type"]
        rid = frame["requestId"]
        if cmd == "Hello":
            srv.sendFragmented(encodeServerFrame("HelloAck", {"daemonId": "d1", "appVersion": "0.1.0"}, requestId=rid, revision=1), chunkSize=5)
            srv.sendFrame("State", defaultAppState(), requestId=None)
        elif cmd == "ProbeUrl":
            held.append(rid)
        elif cmd == "PauseAll":
            # Reply to PauseAll BEFORE held ProbeUrl
            srv.sendFrame("Ack", requestId=rid)
            for h in held:
                srv.sendFrame("ProbeResult", {"originalUrl": "u", "finalUrl": "u", "filename": "a.bin", "fileSize": 10, "supportsRange": True, "provider": "direct", "activeRoute": "direct"}, requestId=h)
            held.clear()

    with MockPipeServer(handler) as srv:
        client = DaemonIpcClient(srv.pipeName)
        events = []
        states = []
        client.connected.connect(lambda d, v: events.append(("connected", d, v)))
        client.stateReceived.connect(lambda s: states.append(s))
        client.start()
        try:
            deadline = time.monotonic() + 3.0
            while not states and time.monotonic() < deadline:
                qapp.processEvents()
                time.sleep(0.01)
            assert states and events[0] == ("connected", "d1", "0.1.0")

            f1 = client.request("ProbeUrl", {"url": "https://example.com/a.bin", "headers": {}})
            f2 = client.request("PauseAll")
            assert f2.result(timeout=3.0)["type"] == "Ack"
            assert f1.result(timeout=3.0)["data"]["filename"] == "a.bin"
        finally:
            client.stop()


@pytest.mark.skipif(sys.platform != "win32", reason="Windows Named Pipe only")
def test_ipc_reconnect_does_not_replay_mutations_and_shutdown_suppresses(qapp):
    mutating_count = 0
    seen_hello = 0

    def handler(srv: MockPipeServer, frame: dict):
        nonlocal mutating_count, seen_hello
        cmd = frame["command"]["type"]
        rid = frame["requestId"]
        if cmd == "Hello":
            seen_hello += 1
            srv.sendFrame("HelloAck", {"daemonId": "d1", "appVersion": "0.1.0"}, requestId=rid)
            srv.sendFrame("State", defaultAppState(), requestId=None)
        elif cmd == "CreateTask":
            mutating_count += 1
            srv.dropClient()  # simulate crash before reply
        elif cmd == "ShutdownDaemon":
            srv.sendFrame("ShuttingDown", requestId=None)
            srv.sendFrame("Ack", requestId=rid)

    with MockPipeServer(handler) as srv:
        client = DaemonIpcClient(srv.pipeName, reconnectDelaysMs=(50, 100))
        gotShutdown = []
        client.shuttingDown.connect(lambda: gotShutdown.append(True))
        client.start()
        try:
            deadline = time.monotonic() + 3.0
            while not client.isConnected and time.monotonic() < deadline:
                qapp.processEvents()
                time.sleep(0.01)
            assert client.isConnected

            f = client.request("CreateTask", {"url": "https://example.com/x", "autoStart": True})
            with pytest.raises(ConnectionError):
                f.result(timeout=3.0)

            deadline = time.monotonic() + 3.0
            while seen_hello < 2 and time.monotonic() < deadline:
                qapp.processEvents()
                time.sleep(0.01)
            assert seen_hello == 2
            assert mutating_count == 1  # NEVER replayed!

            fShut = client.request("ShutdownDaemon")
            assert fShut.result(timeout=3.0)["type"] == "Ack"
            deadline = time.monotonic() + 2.0
            while not gotShutdown and time.monotonic() < deadline:
                qapp.processEvents()
                time.sleep(0.01)
            assert gotShutdown
            time.sleep(0.25)
            assert seen_hello == 2  # reconnect suppressed after ShuttingDown
        finally:
            client.stop()
