from __future__ import annotations

import collections
import concurrent.futures
import ctypes
from ctypes import wintypes
import os
import sys
import threading
import time
from dataclasses import dataclass
from typing import Any

from PySide6.QtCore import QObject, Signal
from loguru import logger

from app.models.task import TaskError
from app.rs_bridge.protocol import FrameDecoder, ProtocolError, encodeFrame

RECONNECT_DELAYS_MS = (100, 250, 500, 1000, 2000)
MAX_OUTGOING_QUEUE = 256
READ_CHUNK_SIZE = 65536

# Win32 constants
_GENERIC_READ = 0x80000000
_GENERIC_WRITE = 0x40000000
_OPEN_EXISTING = 3
_FILE_FLAG_OVERLAPPED = 0x40000000
_INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
_INFINITE = 0xFFFFFFFF
_WAIT_OBJECT_0 = 0
_WAIT_TIMEOUT = 258
_WAIT_FAILED = 0xFFFFFFFF

_ERROR_IO_PENDING = 997
_ERROR_IO_INCOMPLETE = 996
_ERROR_BROKEN_PIPE = 109
_ERROR_PIPE_NOT_CONNECTED = 233
_ERROR_PIPE_BUSY = 231
_ERROR_MORE_DATA = 234
_ERROR_OPERATION_ABORTED = 995


class IpcCommandError(RuntimeError):
    def __init__(
        self,
        code: str,
        message: str,
        *,
        retryable: bool = False,
        httpStatus: int | None = None,
    ) -> None:
        super().__init__(message or code)
        self.code = code
        self.message = message or code
        self.retryable = retryable
        self.httpStatus = httpStatus

    def toTaskError(self) -> TaskError:
        err = TaskError("{detail}", detail=self.message)
        err.code = self.code  # type: ignore[attr-defined]
        err.retryable = self.retryable  # type: ignore[attr-defined]
        err.httpStatus = self.httpStatus  # type: ignore[attr-defined]
        return err


if sys.platform == "win32":
    class _OVERLAPPED(ctypes.Structure):
        _fields_ = [
            ("Internal", ctypes.c_size_t),
            ("InternalHigh", ctypes.c_size_t),
            ("Offset", wintypes.DWORD),
            ("OffsetHigh", wintypes.DWORD),
            ("hEvent", wintypes.HANDLE),
        ]

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _kernel32.CreateFileW.argtypes = [
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
        ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    ]
    _kernel32.CreateFileW.restype = wintypes.HANDLE
    _kernel32.CreateEventW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.BOOL, wintypes.LPCWSTR]
    _kernel32.CreateEventW.restype = wintypes.HANDLE
    _kernel32.SetEvent.argtypes = [wintypes.HANDLE]
    _kernel32.SetEvent.restype = wintypes.BOOL
    _kernel32.ResetEvent.argtypes = [wintypes.HANDLE]
    _kernel32.ResetEvent.restype = wintypes.BOOL
    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CloseHandle.restype = wintypes.BOOL
    _kernel32.ReadFile.argtypes = [
        wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(_OVERLAPPED),
    ]
    _kernel32.ReadFile.restype = wintypes.BOOL
    _kernel32.WriteFile.argtypes = [
        wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(_OVERLAPPED),
    ]
    _kernel32.WriteFile.restype = wintypes.BOOL
    _kernel32.GetOverlappedResult.argtypes = [
        wintypes.HANDLE, ctypes.POINTER(_OVERLAPPED),
        ctypes.POINTER(wintypes.DWORD), wintypes.BOOL,
    ]
    _kernel32.GetOverlappedResult.restype = wintypes.BOOL
    _kernel32.CancelIoEx.argtypes = [wintypes.HANDLE, ctypes.POINTER(_OVERLAPPED)]
    _kernel32.CancelIoEx.restype = wintypes.BOOL
    _kernel32.WaitForMultipleObjects.argtypes = [
        wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE), wintypes.BOOL, wintypes.DWORD,
    ]
    _kernel32.WaitForMultipleObjects.restype = wintypes.DWORD
    _kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    _kernel32.WaitForSingleObject.restype = wintypes.DWORD
    _kernel32.WaitNamedPipeW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
    _kernel32.WaitNamedPipeW.restype = wintypes.BOOL


@dataclass
class _PendingRequest:
    requestId: int
    command: str
    frame: bytes
    future: concurrent.futures.Future[Any]
    deadline: float
    cancelled: bool = False


class DaemonIpcClient(QObject):
    """Overlapped Win32 Named Pipe IPC v2 client with Qt signal marshaling."""

    connected = Signal(str, str)
    disconnected = Signal(str)
    stateReceived = Signal(object)
    eventReceived = Signal(str, object, object)
    requestFailed = Signal(object, object)
    shuttingDown = Signal()

    def __init__(
        self,
        pipeName: str,
        parent: QObject | None = None,
        *,
        clientId: str | None = None,
        role: str = "ui",
        reconnectDelaysMs: tuple[int, ...] = RECONNECT_DELAYS_MS,
    ) -> None:
        super().__init__(parent)
        self._pipeName = pipeName
        self._clientId = clientId or f"ui-{os.getpid()}"
        self._role = role
        self._reconnectDelaysMs = reconnectDelaysMs

        self._lock = threading.Lock()
        self._nextId = 1
        self._outgoing: collections.deque[_PendingRequest] = collections.deque()
        self._pending: dict[int, _PendingRequest] = {}
        self._stopped = False
        self._suppressReconnect = False
        self._isConnected = False
        self._started = False
        self._thread: threading.Thread | None = None

        self._stopEvent: int | None = None
        self._wakeEvent: int | None = None
        if sys.platform == "win32":
            self._stopEvent = _kernel32.CreateEventW(None, True, False, None)
            self._wakeEvent = _kernel32.CreateEventW(None, False, False, None)

    @property
    def pipeName(self) -> str:
        return self._pipeName

    @property
    def isConnected(self) -> bool:
        with self._lock:
            return self._isConnected

    def suppressReconnect(self) -> None:
        with self._lock:
            self._suppressReconnect = True

    def start(self) -> None:
        if sys.platform != "win32":
            raise NotImplementedError("Named Pipe IPC is only supported on Windows")
        with self._lock:
            if self._started:
                return
            self._started = True
            self._stopped = False
            self._suppressReconnect = False
            _kernel32.ResetEvent(self._stopEvent)
            self._thread = threading.Thread(target=self._ioMain, name="ghostdl-ipc", daemon=True)
            self._thread.start()

    def stop(self) -> None:
        with self._lock:
            self._stopped = True
            self._suppressReconnect = True
            thread = self._thread
        if self._stopEvent:
            _kernel32.SetEvent(self._stopEvent)
        if thread is not None and thread is not threading.current_thread():
            thread.join(timeout=3.0)
        with self._lock:
            self._thread = None
            self._started = False
        self._failAllPending(ConnectionError("IPC client stopped"))

    def request(
        self,
        command: str,
        data: dict[str, Any] | None = None,
        *,
        timeoutMs: int = 10000,
    ) -> concurrent.futures.Future[Any]:
        future: concurrent.futures.Future[Any] = concurrent.futures.Future()
        with self._lock:
            if self._stopped:
                future.set_exception(ConnectionError("IPC client stopped"))
                return future
            if len(self._outgoing) >= MAX_OUTGOING_QUEUE:
                future.set_exception(RuntimeError("IPC outgoing queue full"))
                return future
            requestId = self._nextId
            self._nextId += 1
            try:
                frame = encodeFrame(requestId, command, data)
            except ProtocolError as exc:
                future.set_exception(exc)
                return future
            req = _PendingRequest(
                requestId=requestId,
                command=command,
                frame=frame,
                future=future,
                deadline=time.monotonic() + max(0.05, timeoutMs / 1000.0),
            )
            future._requestId = requestId  # type: ignore[attr-defined]
            self._outgoing.append(req)
            self._pending[requestId] = req
        if self._wakeEvent:
            _kernel32.SetEvent(self._wakeEvent)
        return future

    def cancel(self, requestId: int) -> None:
        with self._lock:
            req = self._pending.pop(requestId, None)
            if req is None:
                return
            req.cancelled = True
        if not req.future.done():
            req.future.cancel()

    def _failAllPending(self, exc: BaseException) -> None:
        with self._lock:
            pending = list(self._pending.values())
            self._pending.clear()
            self._outgoing.clear()
            self._isConnected = False
        for req in pending:
            if not req.future.done():
                req.future.set_exception(exc)
                self.requestFailed.emit(req.requestId, exc)

    def _sweepTimeouts(self) -> float:
        now = time.monotonic()
        expired: list[_PendingRequest] = []
        nextDeadline: float | None = None
        with self._lock:
            for reqId, req in list(self._pending.items()):
                if req.future.done() or req.cancelled:
                    self._pending.pop(reqId, None)
                    continue
                if now >= req.deadline:
                    self._pending.pop(reqId, None)
                    expired.append(req)
                elif nextDeadline is None or req.deadline < nextDeadline:
                    nextDeadline = req.deadline
        for req in expired:
            err = TimeoutError(f"IPC command {req.command} timed out")
            if not req.future.done():
                req.future.set_exception(err)
            self.requestFailed.emit(req.requestId, err)
        if nextDeadline is None:
            return 1.0
        return max(0.01, min(1.0, nextDeadline - now))

    def _openPipe(self) -> int | None:
        handle = _kernel32.CreateFileW(
            self._pipeName,
            _GENERIC_READ | _GENERIC_WRITE,
            0,
            None,
            _OPEN_EXISTING,
            _FILE_FLAG_OVERLAPPED,
            None,
        )
        if handle and handle != _INVALID_HANDLE_VALUE:
            return handle
        err = ctypes.get_last_error()
        if err == _ERROR_PIPE_BUSY:
            if _kernel32.WaitNamedPipeW(self._pipeName, 50):
                handle = _kernel32.CreateFileW(
                    self._pipeName,
                    _GENERIC_READ | _GENERIC_WRITE,
                    0,
                    None,
                    _OPEN_EXISTING,
                    _FILE_FLAG_OVERLAPPED,
                    None,
                )
                if handle and handle != _INVALID_HANDLE_VALUE:
                    return handle
        return None

    def _queueHelloFront(self) -> _PendingRequest:
        future: concurrent.futures.Future[Any] = concurrent.futures.Future()
        with self._lock:
            requestId = self._nextId
            self._nextId += 1
            frame = encodeFrame(requestId, "Hello", {"clientId": self._clientId, "role": self._role})
            req = _PendingRequest(
                requestId=requestId,
                command="Hello",
                frame=frame,
                future=future,
                deadline=time.monotonic() + 10.0,
            )
            self._pending[requestId] = req
        return req

    def _ioMain(self) -> None:
        attempt = 0
        while True:
            with self._lock:
                if self._stopped or self._suppressReconnect:
                    break

            handle = self._openPipe()
            if handle is None:
                delayMs = self._reconnectDelaysMs[min(attempt, len(self._reconnectDelaysMs) - 1)]
                attempt += 1
                waitRes = _kernel32.WaitForSingleObject(self._stopEvent, delayMs)
                if waitRes == _WAIT_OBJECT_0:
                    break
                continue

            attempt = 0
            reason = self._serveHandle(handle)
            self._failAllPending(ConnectionError(reason))
            self.disconnected.emit(reason)

            with self._lock:
                if self._stopped or self._suppressReconnect:
                    break
            delayMs = self._reconnectDelaysMs[min(attempt, len(self._reconnectDelaysMs) - 1)]
            attempt += 1
            if _kernel32.WaitForSingleObject(self._stopEvent, delayMs) == _WAIT_OBJECT_0:
                break

    def _serveHandle(self, handle: int) -> str:
        readEvent = _kernel32.CreateEventW(None, True, False, None)
        writeEvent = _kernel32.CreateEventW(None, True, False, None)
        readOverlapped = _OVERLAPPED()
        writeOverlapped = _OVERLAPPED()
        readOverlapped.hEvent = readEvent
        writeOverlapped.hEvent = writeEvent

        readBuf = ctypes.create_string_buffer(READ_CHUNK_SIZE)
        writeBuf: Any = None
        writeOffset = 0
        writeTotal = 0
        readPending = False
        writePending = False
        decoder = FrameDecoder()
        helloReq = self._queueHelloFront()
        helloSent = False

        reason = "disconnected"
        try:
            # Flush Hello immediately before user commands
            pendingWriteFrames: collections.deque[bytes] = collections.deque([helloReq.frame])
            helloSent = True

            while True:
                if not readPending:
                    _kernel32.ResetEvent(readEvent)
                    readOverlapped.Offset = 0
                    readOverlapped.OffsetHigh = 0
                    nRead = wintypes.DWORD(0)
                    ok = _kernel32.ReadFile(
                        handle, readBuf, READ_CHUNK_SIZE, ctypes.byref(nRead), ctypes.byref(readOverlapped)
                    )
                    if ok:
                        if nRead.value == 0:
                            reason = "pipe EOF"
                            break
                        self._handleBytes(readBuf.raw[: nRead.value], decoder, helloReq.requestId)
                        continue
                    err = ctypes.get_last_error()
                    if err == _ERROR_MORE_DATA and nRead.value > 0:
                        self._handleBytes(readBuf.raw[: nRead.value], decoder, helloReq.requestId)
                        continue
                    if err == _ERROR_IO_PENDING:
                        readPending = True
                    elif err in (_ERROR_BROKEN_PIPE, _ERROR_PIPE_NOT_CONNECTED):
                        reason = "pipe closed"
                        break
                    else:
                        reason = f"read failed ({err})"
                        break

                if not writePending:
                    if writeBuf is not None and writeOffset >= writeTotal:
                        writeBuf = None
                        writeOffset = 0
                        writeTotal = 0
                    if writeBuf is None:
                        if pendingWriteFrames:
                            data = pendingWriteFrames.popleft()
                            writeBuf = ctypes.create_string_buffer(data, len(data))
                            writeOffset = 0
                            writeTotal = len(data)
                        elif helloSent:
                            nextReq = self._popNextOutgoing()
                            if nextReq is not None:
                                data = nextReq.frame
                                writeBuf = ctypes.create_string_buffer(data, len(data))
                                writeOffset = 0
                                writeTotal = len(data)
                    if writeBuf is not None:
                        _kernel32.ResetEvent(writeEvent)
                        writeOverlapped.Offset = 0
                        writeOverlapped.OffsetHigh = 0
                        nWritten = wintypes.DWORD(0)
                        remaining = writeTotal - writeOffset
                        ptr = ctypes.c_void_p(ctypes.addressof(writeBuf) + writeOffset)
                        ok = _kernel32.WriteFile(
                            handle, ptr, remaining, ctypes.byref(nWritten), ctypes.byref(writeOverlapped)
                        )
                        if ok:
                            writeOffset += nWritten.value
                            continue
                        err = ctypes.get_last_error()
                        if err == _ERROR_IO_PENDING:
                            writePending = True
                        elif err in (_ERROR_BROKEN_PIPE, _ERROR_PIPE_NOT_CONNECTED):
                            reason = "pipe closed on write"
                            break
                        else:
                            reason = f"write failed ({err})"
                            break

                timeoutMs = int(self._sweepTimeouts() * 1000)
                if writePending:
                    handles = (wintypes.HANDLE * 4)(self._stopEvent, self._wakeEvent, readEvent, writeEvent)
                    count = 4
                else:
                    handles = (wintypes.HANDLE * 3)(self._stopEvent, self._wakeEvent, readEvent)
                    count = 3
                waitRes = _kernel32.WaitForMultipleObjects(count, handles, False, timeoutMs)

                if waitRes == _WAIT_TIMEOUT:
                    continue
                if waitRes == _WAIT_FAILED:
                    reason = f"wait failed ({ctypes.get_last_error()})"
                    break
                idx = waitRes - _WAIT_OBJECT_0
                if idx == 0:
                    reason = "stopped"
                    break
                if idx == 1:
                    continue
                if idx == 2:
                    nRead = wintypes.DWORD(0)
                    ok = _kernel32.GetOverlappedResult(handle, ctypes.byref(readOverlapped), ctypes.byref(nRead), False)
                    readPending = False
                    if not ok:
                        err = ctypes.get_last_error()
                        if err == _ERROR_MORE_DATA and nRead.value > 0:
                            self._handleBytes(readBuf.raw[: nRead.value], decoder, helloReq.requestId)
                            continue
                        if err in (_ERROR_BROKEN_PIPE, _ERROR_PIPE_NOT_CONNECTED, _ERROR_OPERATION_ABORTED):
                            reason = "pipe closed"
                            break
                        reason = f"read completion failed ({err})"
                        break
                    if nRead.value == 0:
                        reason = "pipe EOF"
                        break
                    self._handleBytes(readBuf.raw[: nRead.value], decoder, helloReq.requestId)
                elif idx == 3 and writePending:
                    nWritten = wintypes.DWORD(0)
                    ok = _kernel32.GetOverlappedResult(handle, ctypes.byref(writeOverlapped), ctypes.byref(nWritten), False)
                    writePending = False
                    if not ok:
                        err = ctypes.get_last_error()
                        if err in (_ERROR_BROKEN_PIPE, _ERROR_PIPE_NOT_CONNECTED, _ERROR_OPERATION_ABORTED):
                            reason = "pipe closed on write"
                            break
                        reason = f"write completion failed ({err})"
                        break
                    writeOffset += nWritten.value
        except ProtocolError as exc:
            logger.error("IPC protocol error: {}", exc)
            reason = f"protocol error: {exc}"
        except Exception as exc:
            logger.opt(exception=exc).error("IPC I/O loop failed")
            reason = str(exc) or type(exc).__name__
        finally:
            # Must cancel and wait for any pending overlapped I/O before buffers/events go out of scope.
            if readPending or writePending:
                _kernel32.CancelIoEx(handle, None)
                dummy = wintypes.DWORD(0)
                if readPending:
                    _kernel32.GetOverlappedResult(handle, ctypes.byref(readOverlapped), ctypes.byref(dummy), True)
                if writePending:
                    _kernel32.GetOverlappedResult(handle, ctypes.byref(writeOverlapped), ctypes.byref(dummy), True)
            _kernel32.CloseHandle(handle)
            _kernel32.CloseHandle(readEvent)
            _kernel32.CloseHandle(writeEvent)
            with self._lock:
                self._isConnected = False
        return reason

    def _popNextOutgoing(self) -> _PendingRequest | None:
        with self._lock:
            while self._outgoing:
                req = self._outgoing.popleft()
                if req.cancelled or req.future.done():
                    self._pending.pop(req.requestId, None)
                    continue
                return req
        return None

    def _handleBytes(self, chunk: bytes, decoder: FrameDecoder, helloRequestId: int) -> None:
        for frame in decoder.feed(chunk):
            self._dispatchFrame(frame, helloRequestId)

    def _dispatchFrame(self, frame: dict[str, Any], helloRequestId: int) -> None:
        requestId = frame.get("requestId")
        revision = frame.get("revision")
        message = frame["message"]
        msgType = message["type"]
        data = message.get("data")

        if msgType == "ShuttingDown":
            self.suppressReconnect()
            if requestId is not None:
                self._resolvePending(requestId, msgType, data)
            self.shuttingDown.emit()
            return

        if requestId is None:
            if msgType == "State":
                self.stateReceived.emit(data)
            else:
                self.eventReceived.emit(msgType, data, revision)
            return

        if requestId == helloRequestId and msgType == "HelloAck":
            with self._lock:
                self._pending.pop(requestId, None)
                self._isConnected = True
            daemonId = str((data or {}).get("daemonId", ""))
            appVersion = str((data or {}).get("appVersion", ""))
            self.connected.emit(daemonId, appVersion)
            return

        self._resolvePending(requestId, msgType, data)

    def _resolvePending(self, requestId: int, msgType: str, data: Any) -> None:
        with self._lock:
            req = self._pending.pop(requestId, None)
        if req is None or req.cancelled or req.future.done():
            return
        if msgType == "Error":
            raw = data if isinstance(data, dict) else {}
            err = IpcCommandError(
                str(raw.get("code") or "error"),
                str(raw.get("message") or "Unknown daemon error"),
                retryable=bool(raw.get("retryable", False)),
                httpStatus=raw.get("httpStatus"),
            )
            req.future.set_exception(err)
            self.requestFailed.emit(requestId, err)
            return
        req.future.set_result({"type": msgType, "data": data})

    def __del__(self) -> None:
        if sys.platform == "win32":
            for attr in ("_stopEvent", "_wakeEvent"):
                handle = getattr(self, attr, None)
                if handle:
                    _kernel32.CloseHandle(handle)
                    setattr(self, attr, None)
