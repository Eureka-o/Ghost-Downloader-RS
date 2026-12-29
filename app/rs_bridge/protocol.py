from __future__ import annotations

import json
import os
import struct
from typing import Any

from qfluentwidgets import Theme

from app.config.constants import APP_NAME, VERSION as APP_VERSION
from app.models.task import TaskError, TaskStatus
from app.services.port_listener import ListenState, ListenStatus

IPC_PROTOCOL_VERSION = 2
BROWSER_PROTOCOL_VERSION = 2
BROWSER_CANDIDATE_PORTS = (14370, 24370, 34370, 44370, 38370)
MAX_IPC_FRAME_BYTES = 4 * 1024 * 1024
DAEMON_MUTEX_NAME = r"Local\GhostDownloaderRS.Daemon"
UI_MUTEX_NAME = r"Local\GhostDownloaderRS.UI"

_LEN_STRUCT = struct.Struct("<I")

TRANSITIONAL_STATUSES = frozenset({"pausing", "finalizing", "canceling"})

_RUST_TO_TASK_STATUS: dict[str, TaskStatus] = {
    "waiting": TaskStatus.WAITING,
    "probing": TaskStatus.RUNNING,
    "running": TaskStatus.RUNNING,
    "pausing": TaskStatus.RUNNING,
    "finalizing": TaskStatus.RUNNING,
    "canceling": TaskStatus.RUNNING,
    "paused": TaskStatus.PAUSED,
    "completed": TaskStatus.COMPLETED,
    "failed": TaskStatus.FAILED,
}

UI_CONFLICT_TO_RUST: dict[str, str] = {
    "keepBoth": "RENAME",
    "overwrite": "OVERWRITE",
    "ask": "ASK",
}

RUST_CONFLICT_TO_UI: dict[str, str] = {
    "RENAME": "keepBoth",
    "OVERWRITE": "overwrite",
    "ASK": "ask",
    "SKIP": "keepBoth",
}

_RUST_THEME_TO_QT: dict[str, Theme] = {
    "auto": Theme.AUTO,
    "dark": Theme.DARK,
    "light": Theme.LIGHT,
}

_QT_THEME_TO_RUST: dict[Theme, str] = {
    Theme.AUTO: "auto",
    Theme.DARK: "dark",
    Theme.LIGHT: "light",
}

_RUST_LISTEN_STATUS: dict[str, ListenStatus] = {
    "disabled": ListenStatus.OFF,
    "listening": ListenStatus.LISTENING,
    "error": ListenStatus.FAILED,
}


class ProtocolError(ValueError):
    """Raised when an IPC v2 frame violates framing or schema rules."""


def defaultPipeName(username: str | None = None) -> str:
    raw = username if username is not None else (os.environ.get("USERNAME") or os.environ.get("USER") or "user")
    tag = "".join(ch if (ch.isascii() and ch.isalnum()) else "_" for ch in raw)[:32]
    if not tag:
        tag = "user"
    return rf"\\.\pipe\GhostDownloaderRS.Ipc.{tag}"


def encodeFrame(requestId: int, command: str, data: dict[str, Any] | None = None) -> bytes:
    if isinstance(requestId, bool) or not isinstance(requestId, int) or requestId < 0:
        raise ProtocolError(f"Invalid requestId: {requestId!r}")
    if not command or not isinstance(command, str):
        raise ProtocolError(f"Invalid command: {command!r}")
    cmdObj: dict[str, Any] = {"type": command}
    if data is not None:
        cmdObj["data"] = data
    payload = json.dumps(
        {"version": IPC_PROTOCOL_VERSION, "requestId": requestId, "command": cmdObj},
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")
    size = len(payload)
    if size < 1 or size > MAX_IPC_FRAME_BYTES:
        raise ProtocolError(f"Frame payload size out of bounds: {size}")
    return _LEN_STRUCT.pack(size) + payload


def decodeFramePayload(payload: bytes) -> dict[str, Any]:
    size = len(payload)
    if size < 1 or size > MAX_IPC_FRAME_BYTES:
        raise ProtocolError(f"Frame payload size out of bounds: {size}")
    try:
        frame = json.loads(payload.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ProtocolError(f"Malformed IPC JSON frame: {exc}") from exc
    if not isinstance(frame, dict):
        raise ProtocolError("IPC frame must be a JSON object")
    if frame.get("version") != IPC_PROTOCOL_VERSION:
        raise ProtocolError(f"Unsupported IPC version: {frame.get('version')!r}")
    requestId = frame.get("requestId")
    if requestId is not None and (isinstance(requestId, bool) or not isinstance(requestId, int) or requestId < 0):
        raise ProtocolError(f"Invalid response requestId: {requestId!r}")
    revision = frame.get("revision")
    if isinstance(revision, bool) or not isinstance(revision, int) or revision < 0:
        raise ProtocolError(f"Invalid revision: {revision!r}")
    message = frame.get("message")
    if not isinstance(message, dict) or not isinstance(message.get("type"), str):
        raise ProtocolError("IPC frame missing valid message object")
    return frame


class FrameDecoder:
    """Incremental 4-byte LE length-prefixed JSON decoder."""

    def __init__(self, maxFrameBytes: int = MAX_IPC_FRAME_BYTES) -> None:
        self._buf = bytearray()
        self._maxFrameBytes = maxFrameBytes

    def feed(self, chunk: bytes) -> list[dict[str, Any]]:
        if chunk:
            self._buf.extend(chunk)
        frames: list[dict[str, Any]] = []
        while len(self._buf) >= 4:
            length = _LEN_STRUCT.unpack_from(self._buf, 0)[0]
            if length < 1 or length > self._maxFrameBytes:
                self._buf.clear()
                raise ProtocolError(f"Invalid IPC frame length: {length}")
            total = 4 + length
            if len(self._buf) < total:
                break
            payload = bytes(self._buf[4:total])
            del self._buf[:total]
            frames.append(decodeFramePayload(payload))
        return frames

    def clear(self) -> None:
        self._buf.clear()


# ── Status & Config Mapping ───────────────────────────────────────────────

def mapTaskStatus(rawStatus: str) -> tuple[TaskStatus, bool]:
    status = _RUST_TO_TASK_STATUS.get(rawStatus, TaskStatus.WAITING)
    return status, rawStatus in TRANSITIONAL_STATUSES


def toUiError(raw: dict[str, Any] | str | None) -> TaskError | None:
    if raw is None:
        return None
    if isinstance(raw, str):
        return TaskError("{detail}", detail=raw)
    message = str(raw.get("message") or raw.get("code") or "未知错误")
    error = TaskError("{detail}", detail=message)
    error.code = str(raw.get("code") or "")  # type: ignore[attr-defined]
    error.retryable = bool(raw.get("retryable", False))  # type: ignore[attr-defined]
    error.httpStatus = raw.get("httpStatus")  # type: ignore[attr-defined]
    return error


def conflictToRust(value: str | None) -> str | None:
    if value is None:
        return None
    if value in ("RENAME", "OVERWRITE", "ASK", "SKIP"):
        return value
    return UI_CONFLICT_TO_RUST.get(value, "RENAME")


def conflictToUi(value: str | None) -> str:
    return RUST_CONFLICT_TO_UI.get(str(value or "RENAME"), "keepBoth")


def proxyToRust(value: str) -> dict[str, Any]:
    if value == "Off" or not value:
        return {"mode": "direct", "customUrl": None}
    if value == "Auto":
        return {"mode": "system", "customUrl": None}
    return {"mode": "custom", "customUrl": value}


def proxyToUi(raw: dict[str, Any] | None) -> str:
    if not isinstance(raw, dict):
        return "Auto"
    mode = raw.get("mode", "system")
    if mode == "system":
        return "Auto"
    if mode == "custom":
        url = raw.get("customUrl") or ""
        return url if url else "Off"
    return "Off"


def themeToRust(value: Theme | str) -> str:
    if isinstance(value, Theme):
        return _QT_THEME_TO_RUST.get(value, "auto")
    lower = str(value).lower()
    return lower if lower in _RUST_THEME_TO_QT else "auto"


def themeToQt(value: str | None) -> Theme:
    return _RUST_THEME_TO_QT.get(str(value or "auto").lower(), Theme.AUTO)


def mapListenState(raw: dict[str, Any] | None) -> ListenState:
    if not isinstance(raw, dict):
        return ListenState(status=ListenStatus.OFF)
    status = _RUST_LISTEN_STATUS.get(str(raw.get("status", "disabled")), ListenStatus.OFF)
    port = int(raw.get("port") or 0)
    error = toUiError(raw.get("error")) if status == ListenStatus.FAILED else None
    return ListenState(status=status, port=port, error=error)


# ── Command Builders ──────────────────────────────────────────────────────

def cmdHello(clientId: str, role: str = "ui") -> tuple[str, dict[str, Any]]:
    return ("Hello", {"clientId": clientId, "role": role})


def cmdGetState() -> tuple[str, None]:
    return ("GetState", None)


def cmdCreateTask(
    url: str,
    *,
    filename: str | None = None,
    folder: str | None = None,
    headers: dict[str, str] | None = None,
    workers: int | None = None,
    conflictPolicy: str | None = None,
    draftId: str | None = None,
    autoStart: bool = True,
) -> tuple[str, dict[str, Any]]:
    return (
        "CreateTask",
        {
            "url": url,
            "filename": filename,
            "folder": folder,
            "headers": dict(headers or {}),
            "workers": workers,
            "conflictPolicy": conflictToRust(conflictPolicy),
            "draftId": draftId,
            "autoStart": bool(autoStart),
        },
    )


def cmdProbeUrl(url: str, headers: dict[str, str] | None = None) -> tuple[str, dict[str, Any]]:
    return ("ProbeUrl", {"url": url, "headers": dict(headers or {})})


def cmdConfirmDraft(
    draftId: str,
    filename: str,
    folder: str,
    workers: int,
    *,
    autoStart: bool = True,
    conflictPolicy: str | None = None,
    headers: dict[str, str] | None = None,
    categoryId: str | None = None,
    torrentFiles: list[int] | None = None,
) -> tuple[str, dict[str, Any]]:
    payload: dict[str, Any] = {
        "draftId": draftId,
        "filename": filename,
        "folder": folder,
        "workers": int(workers),
        "autoStart": bool(autoStart),
        "conflictPolicy": conflictToRust(conflictPolicy),
        "headers": dict(headers) if headers is not None else None,
    }
    if categoryId is not None:
        payload["categoryId"] = categoryId
    if torrentFiles is not None:
        payload["torrentFiles"] = list(torrentFiles)
    return ("ConfirmDraft", payload)


def cmdDismissDraft(draftId: str) -> tuple[str, dict[str, Any]]:
    return ("DismissDraft", {"draftId": draftId})


def cmdTaskAction(taskId: str, action: str) -> tuple[str, dict[str, Any]]:
    return ("TaskAction", {"taskId": taskId, "action": action})


def cmdMoveToFront(taskIds: list[str]) -> tuple[str, dict[str, Any]]:
    return ("MoveToFront", {"taskIds": list(taskIds)})


def cmdPauseAll() -> tuple[str, None]:
    return ("PauseAll", None)


def cmdResumeAll() -> tuple[str, None]:
    return ("ResumeAll", None)


def cmdApprovePair(handle: str) -> tuple[str, dict[str, Any]]:
    return ("ApprovePair", {"handle": handle})


def cmdRejectPair(handle: str) -> tuple[str, dict[str, Any]]:
    return ("RejectPair", {"handle": handle})


def cmdRegenerateToken() -> tuple[str, None]:
    return ("RegenerateToken", None)


def cmdSetHfToken(token: str | None) -> tuple[str, dict[str, Any]]:
    return ("SetHfToken", {"token": token})


def cmdSaveConfig(expectedRevision: int, config: dict[str, Any]) -> tuple[str, dict[str, Any]]:
    return ("SaveConfig", {"expectedRevision": int(expectedRevision), "config": config})


def cmdProbeMirrors(provider: str) -> tuple[str, dict[str, Any]]:
    return ("ProbeMirrors", {"provider": provider})


def cmdShowOrFocusUi(route: dict[str, Any]) -> tuple[str, dict[str, Any]]:
    return ("ShowOrFocusUi", {"route": route})


def cmdOpenUrls(urls: list[str]) -> tuple[str, dict[str, Any]]:
    return ("OpenUrls", {"urls": list(urls)})


def cmdRouteHandled(routeId: int) -> tuple[str, dict[str, Any]]:
    return ("RouteHandled", {"routeId": int(routeId)})


def cmdShutdownDaemon() -> tuple[str, None]:
    return ("ShutdownDaemon", None)


def cmdAssociations(change: tuple[str, bool] | None = None) -> tuple[str, dict[str, Any]]:
    payload = [str(change[0]), bool(change[1])] if change is not None else None
    return ("Associations", {"change": payload})


def cmdStorageStatus() -> tuple[str, None]:
    return ("StorageStatus", None)


def cmdSwitchStorage(portable: bool, migrate: bool) -> tuple[str, dict[str, Any]]:
    return ("SwitchStorage", {"portable": bool(portable), "migrate": bool(migrate)})


def cmdRpcStatus() -> tuple[str, None]:
    return ("RpcStatus", None)


def cmdConfigureRpc(enabled: bool, port: int, secret: str | None) -> tuple[str, dict[str, Any]]:
    return ("ConfigureRpc", {"enabled": bool(enabled), "port": int(port), "secret": secret})


def cmdSetCategory(taskIds: list[str], categoryId: str | None) -> tuple[str, dict[str, Any]]:
    return ("SetCategory", {"taskIds": list(taskIds), "categoryId": categoryId})


def cmdCreateTransfer(spec: dict[str, Any], options: dict[str, Any] | None = None) -> tuple[str, dict[str, Any]]:
    return ("CreateTransfer", {"spec": dict(spec), "options": dict(options or {})})


def cmdEditTransfer(
    taskId: str,
    expectedGeneration: int,
    edit: dict[str, Any],
) -> tuple[str, dict[str, Any]]:
    return (
        "EditTransfer",
        {
            "taskId": taskId,
            "expectedGeneration": int(expectedGeneration),
            "edit": dict(edit),
        },
    )


def cmdSchedule(
    action: str,
    path: str | None = None,
    delaySeconds: int = 60,
) -> tuple[str, dict[str, Any]]:
    return (
        "Schedule",
        {
            "action": str(action),
            "path": path,
            "delaySeconds": int(delaySeconds),
        },
    )


def cmdCancelSchedule() -> tuple[str, None]:
    return ("CancelSchedule", None)


def cmdScheduleStatus() -> tuple[str, None]:
    return ("ScheduleStatus", None)


def cmdUseClipboard() -> tuple[str, None]:
    return ("UseClipboard", None)


def cmdBatchAction(taskIds: list[str], action: str) -> tuple[str, dict[str, Any]]:
    return ("BatchAction", {"taskIds": list(taskIds), "action": str(action)})
