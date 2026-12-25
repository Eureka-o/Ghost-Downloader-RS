from __future__ import annotations

import asyncio
import concurrent.futures
import io
import struct
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from loguru import logger

from app.config.paths import EXTENSION_DIR
from app.models.task import TaskError, toTaskError
from app.platform.desktop import loadCrx
from app.rs_bridge.ipc import DaemonIpcClient, IpcCommandError
from app.rs_bridge.protocol import (
    cmdApprovePair,
    cmdRegenerateToken,
    cmdRejectPair,
    mapListenState,
)
from app.rs_bridge.task import RsTask
from app.services.port_listener import ListenState, ListenStatus
from app.signal import Signal


@dataclass(frozen=True)
class RsPairRequest:
    requestId: str
    handle: str
    peerAddress: str
    extensionVersion: str
    clientKind: str


@dataclass(frozen=True)
class RsBrowserSession:
    installType: str
    version: str
    clientKind: str


def _extractZipPayload(crxBytes: bytes) -> bytes:
    if crxBytes.startswith(b"PK\x03\x04"):
        return crxBytes
    if len(crxBytes) < 12 or crxBytes[:4] != b"Cr24":
        raise TaskError("{detail}", detail="无效的 CRX 扩展包格式")
    version = struct.unpack_from("<I", crxBytes, 4)[0]
    if version == 3:
        headerLen = struct.unpack_from("<I", crxBytes, 8)[0]
        offset = 12 + headerLen
    elif version == 2:
        if len(crxBytes) < 16:
            raise TaskError("{detail}", detail="CRX2 头部不完整")
        pubLen, sigLen = struct.unpack_from("<II", crxBytes, 8)
        offset = 16 + pubLen + sigLen
    else:
        raise TaskError("{detail}", detail=f"不支持的 CRX 版本: {version}")
    if offset >= len(crxBytes):
        raise TaskError("{detail}", detail="CRX 文件已损坏")
    return crxBytes[offset:]


def _extractCrxToDir(crxBytes: bytes, targetDir: Path) -> Path:
    zipBytes = _extractZipPayload(crxBytes)
    targetRoot = targetDir.resolve()
    targetRoot.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(io.BytesIO(zipBytes)) as zf:
        for member in zf.infolist():
            name = member.filename.replace("\\", "/")
            if name.startswith("/") or ".." in Path(name).parts:
                raise TaskError("压缩包包含不安全路径：{path}", path=member.filename)
            dest = (targetRoot / name).resolve()
            if not dest.is_relative_to(targetRoot):
                raise TaskError("压缩包包含不安全路径：{path}", path=member.filename)
            if member.is_dir():
                dest.mkdir(parents=True, exist_ok=True)
            else:
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(zf.read(member))
    return targetRoot


class RsBrowserService:
    pairRequestChanged = Signal(object)
    connectionChanged = Signal()
    listenStateChanged = Signal(object)
    protocolMismatched = Signal()
    taskDraftRequested = Signal(list, object)
    tokenRegenerated = Signal(str)
    operationFailed = Signal(object)

    def __init__(self, ipc: DaemonIpcClient, coroutineRunner=None) -> None:
        self._ipc = ipc
        self._coroutineRunner = coroutineRunner
        self._listenState = ListenState(status=ListenStatus.OFF)
        self._sessions: tuple[RsBrowserSession, ...] = ()
        self._pendingPair: RsPairRequest | None = None
        self._handlesByRequestId: dict[str, str] = {}
        self._pairToken: str = ""
        self._drafts: dict[str, dict[str, Any]] = {}

    @property
    def listenState(self) -> ListenState:
        return self._listenState

    @property
    def sessions(self) -> tuple[RsBrowserSession, ...]:
        return self._sessions

    @property
    def pairToken(self) -> str:
        return self._pairToken

    @property
    def pendingPair(self) -> RsPairRequest | None:
        return self._pendingPair

    @property
    def drafts(self) -> list[dict[str, Any]]:
        return list(self._drafts.values())

    def draftById(self, draftId: str) -> dict[str, Any] | None:
        return self._drafts.get(draftId)

    def applyPairToken(self, token: str) -> None:
        self._pairToken = str(token or "")

    def applyListenState(self, raw: dict[str, Any] | None) -> None:
        newState = mapListenState(raw)
        rawSessions = (raw or {}).get("sessions") if isinstance(raw, dict) else None
        newSessions = tuple(
            RsBrowserSession(
                installType=str(s.get("installType") or ""),
                version=str(s.get("version") or ""),
                clientKind=str(s.get("clientKind") or ""),
            )
            for s in (rawSessions or [])
            if isinstance(s, dict)
        )
        stateChanged = newState != self._listenState
        connChanged = newSessions != self._sessions
        self._listenState = newState
        self._sessions = newSessions
        if stateChanged:
            self.listenStateChanged.emit(newState)
        if connChanged:
            self.connectionChanged.emit()

    def applyPairRequest(self, raw: dict[str, Any] | None) -> None:
        if not raw:
            if self._pendingPair is not None:
                self._pendingPair = None
                self.pairRequestChanged.emit(None)
            return
        req = RsPairRequest(
            requestId=str(raw.get("requestId") or ""),
            handle=str(raw.get("handle") or ""),
            peerAddress=str(raw.get("peerAddress") or ""),
            extensionVersion=str(raw.get("extensionVersion") or ""),
            clientKind=str(raw.get("clientKind") or ""),
        )
        self._handlesByRequestId[req.requestId] = req.handle
        changed = req != self._pendingPair
        self._pendingPair = req
        if changed:
            self.pairRequestChanged.emit(req)

    def applyDrafts(self, rawDrafts: list[dict[str, Any]], *, emitNew: bool = False) -> list[RsTask]:
        prevIds = set(self._drafts.keys())
        nextDrafts: dict[str, dict[str, Any]] = {}
        newTasks: list[RsTask] = []
        for entry in rawDrafts or []:
            if not isinstance(entry, dict):
                continue
            draftId = str(entry.get("draftId") or "")
            if not draftId:
                continue
            nextDrafts[draftId] = entry
            if draftId not in prevIds:
                newTasks.append(RsTask.fromDraft(entry))
        self._drafts = nextDrafts
        if emitNew and newTasks:
            self.taskDraftRequested.emit(newTasks, None)
        return newTasks

    def approvePair(self, requestId: str) -> None:
        handle = self._handlesByRequestId.get(requestId)
        if not handle:
            err = TaskError("{detail}", detail="配对请求已失效")
            self.operationFailed.emit(err)
            return
        cmd, data = cmdApprovePair(handle)
        self._postResult(self._ipc.request(cmd, data))

    def rejectPair(self, requestId: str) -> None:
        handle = self._handlesByRequestId.get(requestId)
        if not handle:
            err = TaskError("{detail}", detail="配对请求已失效")
            self.operationFailed.emit(err)
            return
        cmd, data = cmdRejectPair(handle)
        self._postResult(self._ipc.request(cmd, data))

    def regenerateToken(self) -> concurrent.futures.Future[Any]:
        cmd, data = cmdRegenerateToken()
        future = self._ipc.request(cmd, data)

        def onDone(f: concurrent.futures.Future[Any]) -> None:
            exc = f.exception()
            if exc is not None:
                err = exc.toTaskError() if isinstance(exc, IpcCommandError) else toTaskError(exc)
                self._emit(self.operationFailed.emit, err)
                return
            result = f.result() or {}
            token = str((result.get("data") or {}).get("token") or "")
            self._emit(self._onTokenRegenerated, token)

        future.add_done_callback(onDone)
        return future

    def _onTokenRegenerated(self, token: str) -> None:
        self._pairToken = token
        self.tokenRegenerated.emit(token)

    def _postResult(self, future: concurrent.futures.Future[Any]) -> None:
        def onDone(f: concurrent.futures.Future[Any]) -> None:
            exc = f.exception()
            if exc is None:
                return
            err = exc.toTaskError() if isinstance(exc, IpcCommandError) else toTaskError(exc)
            logger.warning("Browser service IPC failed: {}", err)
            self._emit(self.operationFailed.emit, err)

        future.add_done_callback(onDone)

    def _emit(self, fn, *args: Any) -> None:
        if self._coroutineRunner is not None:
            self._coroutineRunner.post(fn, *args)
        else:
            fn(*args)

    async def install(self) -> Path:
        crxBytes = loadCrx()
        if not crxBytes:
            raise TaskError("{detail}", detail="未找到内置浏览器扩展文件")
        return await asyncio.to_thread(_extractCrxToDir, crxBytes, EXTENSION_DIR)
