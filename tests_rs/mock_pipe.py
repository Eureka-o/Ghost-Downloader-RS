from __future__ import annotations

import collections
import ctypes
from ctypes import wintypes
import json
import struct
import sys
import threading
from typing import Any, Callable
from uuid import uuid4

from app.rs_bridge.protocol import IPC_PROTOCOL_VERSION, MAX_IPC_FRAME_BYTES

_LEN = struct.Struct("<I")

if sys.platform == "win32":
    _PIPE_ACCESS_DUPLEX = 0x00000003
    _PIPE_TYPE_BYTE = 0x00000000
    _PIPE_READMODE_BYTE = 0x00000000
    _PIPE_WAIT = 0x00000000
    _GENERIC_READ = 0x80000000
    _GENERIC_WRITE = 0x40000000
    _OPEN_EXISTING = 3
    _INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
    _ERROR_PIPE_CONNECTED = 535

    _k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _k32.CreateNamedPipeW.argtypes = [
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.DWORD,
        wintypes.DWORD, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p,
    ]
    _k32.CreateNamedPipeW.restype = wintypes.HANDLE
    _k32.ConnectNamedPipe.argtypes = [wintypes.HANDLE, ctypes.c_void_p]
    _k32.ConnectNamedPipe.restype = wintypes.BOOL
    _k32.DisconnectNamedPipe.argtypes = [wintypes.HANDLE]
    _k32.DisconnectNamedPipe.restype = wintypes.BOOL
    _k32.ReadFile.argtypes = [
        wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p,
    ]
    _k32.ReadFile.restype = wintypes.BOOL
    _k32.WriteFile.argtypes = [
        wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p,
    ]
    _k32.WriteFile.restype = wintypes.BOOL
    _k32.FlushFileBuffers.argtypes = [wintypes.HANDLE]
    _k32.FlushFileBuffers.restype = wintypes.BOOL
    _k32.CloseHandle.argtypes = [wintypes.HANDLE]
    _k32.CloseHandle.restype = wintypes.BOOL
    _k32.CreateFileW.argtypes = [
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
        ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    ]
    _k32.CreateFileW.restype = wintypes.HANDLE


def encodeServerFrame(
    msgType: str,
    data: Any = None,
    *,
    requestId: int | None = None,
    revision: int = 1,
    version: int = IPC_PROTOCOL_VERSION,
) -> bytes:
    msg: dict[str, Any] = {"type": msgType}
    if data is not None:
        msg["data"] = data
    payload = json.dumps(
        {
            "version": version,
            "requestId": requestId,
            "revision": revision,
            "message": msg,
        },
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")
    return _LEN.pack(len(payload)) + payload


class MockPipeServer:
    """Real Win32 Named Pipe server speaking IPC v2 framing for tests."""

    def __init__(
        self,
        handler: Callable[[MockPipeServer, dict[str, Any]], None] | None = None,
        *,
        pipeName: str | None = None,
    ) -> None:
        self.pipeName = pipeName or rf"\\.\pipe\GhostDownloaderRS.Test.{uuid4().hex}"
        self._handler = handler
        self._stop = threading.Event()
        self._ready = threading.Event()
        self._thread: threading.Thread | None = None
        self._handle: int | None = None
        self._writeLock = threading.Lock()
        self._revision = 0
        self.receivedCommands: list[dict[str, Any]] = []
        self.connections = 0
        self.connectedEvent = threading.Event()

    def nextRevision(self) -> int:
        self._revision += 1
        return self._revision

    def start(self) -> MockPipeServer:
        self._thread = threading.Thread(target=self._run, name="mock-pipe", daemon=True)
        self._thread.start()
        assert self._ready.wait(timeout=3.0), "Mock pipe server failed to start"
        return self

    def stop(self) -> None:
        self._stop.set()
        self.dropClient()
        # Unblock ConnectNamedPipe if waiting for a client
        try:
            h = _k32.CreateFileW(self.pipeName, _GENERIC_READ | _GENERIC_WRITE, 0, None, _OPEN_EXISTING, 0, None)
            if h and h != _INVALID_HANDLE_VALUE:
                _k32.CloseHandle(h)
        except Exception:
            pass
        if self._thread is not None:
            self._thread.join(timeout=3.0)

    def sendRaw(self, raw: bytes) -> bool:
        with self._writeLock:
            h = self._handle
            if not h:
                return False
            buf = ctypes.create_string_buffer(raw, len(raw))
            total = 0
            while total < len(raw):
                written = wintypes.DWORD(0)
                ptr = ctypes.c_void_p(ctypes.addressof(buf) + total)
                ok = _k32.WriteFile(h, ptr, len(raw) - total, ctypes.byref(written), None)
                if not ok:
                    return False
                total += written.value
            return True

    def sendFrame(
        self,
        msgType: str,
        data: Any = None,
        *,
        requestId: int | None = None,
        version: int = IPC_PROTOCOL_VERSION,
    ) -> bool:
        return self.sendRaw(encodeServerFrame(msgType, data, requestId=requestId, revision=self.nextRevision(), version=version))

    def sendFragmented(self, raw: bytes, chunkSize: int = 3) -> bool:
        for i in range(0, len(raw), chunkSize):
            if not self.sendRaw(raw[i : i + chunkSize]):
                return False
        return True

    def dropClient(self) -> None:
        with self._writeLock:
            h = self._handle
            self._handle = None
        if h:
            _k32.DisconnectNamedPipe(h)
            _k32.CloseHandle(h)

    def _run(self) -> None:
        while not self._stop.is_set():
            handle = _k32.CreateNamedPipeW(
                self.pipeName,
                _PIPE_ACCESS_DUPLEX,
                _PIPE_TYPE_BYTE | _PIPE_READMODE_BYTE | _PIPE_WAIT,
                4,
                65536,
                65536,
                0,
                None,
            )
            if not handle or handle == _INVALID_HANDLE_VALUE:
                self._ready.set()
                return
            self._ready.set()
            connected = _k32.ConnectNamedPipe(handle, None)
            if not connected and ctypes.get_last_error() != _ERROR_PIPE_CONNECTED:
                _k32.CloseHandle(handle)
                continue
            if self._stop.is_set():
                _k32.DisconnectNamedPipe(handle)
                _k32.CloseHandle(handle)
                break
            with self._writeLock:
                self._handle = handle
                self.connections += 1
            self.connectedEvent.set()
            try:
                self._serve(handle)
            finally:
                with self._writeLock:
                    if self._handle == handle:
                        self._handle = None
                        _k32.DisconnectNamedPipe(handle)
                        _k32.CloseHandle(handle)

    def _serve(self, handle: int) -> None:
        buf = bytearray()
        readBuf = ctypes.create_string_buffer(65536)
        while not self._stop.is_set():
            nRead = wintypes.DWORD(0)
            ok = _k32.ReadFile(handle, readBuf, 65536, ctypes.byref(nRead), None)
            if not ok or nRead.value == 0:
                return
            buf.extend(readBuf.raw[: nRead.value])
            while len(buf) >= 4:
                length = _LEN.unpack_from(buf, 0)[0]
                if length == 0 or length > MAX_IPC_FRAME_BYTES:
                    return
                if len(buf) < 4 + length:
                    break
                payload = bytes(buf[4 : 4 + length])
                del buf[: 4 + length]
                frame = json.loads(payload.decode("utf-8"))
                self.receivedCommands.append(frame)
                if self._handler is not None:
                    self._handler(self, frame)

    def __enter__(self) -> MockPipeServer:
        return self.start()

    def __exit__(self, *_exc) -> None:
        self.stop()
