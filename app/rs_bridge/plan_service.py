from __future__ import annotations

import concurrent.futures
from typing import Any

from loguru import logger

from app.models.task import toTaskError
from app.rs_bridge.ipc import DaemonIpcClient, IpcCommandError
from app.rs_bridge.protocol import cmdCancelSchedule, cmdSchedule, cmdScheduleStatus
from app.services.plan import PlanAction
from app.signal import Signal

_ACTION_TO_RUST: dict[PlanAction, str] = {
    PlanAction.SHUTDOWN: "shutdown",
    PlanAction.RESTART: "restart",
    PlanAction.SLEEP: "sleep",
    PlanAction.QUIT: "quit",
    PlanAction.OPEN_FILE: "open_file",
}
_RUST_TO_ACTION: dict[str, PlanAction] = {v: k for k, v in _ACTION_TO_RUST.items()}


class RsPlanService:
    """Daemon-backed post-queue plan matching app.services.plan.Plan API."""

    changed = Signal()
    commandFailed = Signal(object)

    def __init__(self, ipc: DaemonIpcClient, coroutineRunner=None) -> None:
        self._ipc = ipc
        self._coroutineRunner = coroutineRunner
        self.action: PlanAction | None = None
        self.filePath: str = ""
        self.remaining: int | None = None

    def set(self, action: PlanAction, filePath: str = "", *, delaySeconds: int = 60) -> concurrent.futures.Future[Any]:
        rustAction = _ACTION_TO_RUST[action]
        path = filePath.strip() if action == PlanAction.OPEN_FILE else None
        prev = (self.action, self.filePath, self.remaining)
        self.action = action
        self.filePath = path or ""
        self.remaining = None
        self.changed.emit()

        cmd, data = cmdSchedule(rustAction, path, delaySeconds=delaySeconds)
        future = self._ipc.request(cmd, data)
        self._attachStatusCallback(future, rollback=prev)
        return future

    def clear(self) -> concurrent.futures.Future[Any]:
        prev = (self.action, self.filePath, self.remaining)
        self.action = None
        self.filePath = ""
        self.remaining = None
        self.changed.emit()

        cmd, data = cmdCancelSchedule()
        future = self._ipc.request(cmd, data)
        self._attachStatusCallback(future, rollback=prev)
        return future

    def syncFromDaemon(self) -> concurrent.futures.Future[Any]:
        cmd, data = cmdScheduleStatus()
        future = self._ipc.request(cmd, data)
        self._attachStatusCallback(future, rollback=None)
        return future

    def applyStatus(self, raw: dict[str, Any] | None) -> None:
        if not isinstance(raw, dict):
            return
        rawAction = str(raw.get("action") or "").strip().lower()
        newAction = _RUST_TO_ACTION.get(rawAction) if rawAction else None
        newPath = str(raw.get("path") or "") if newAction == PlanAction.OPEN_FILE else ""
        rawRemaining = raw.get("remaining")
        newRemaining = int(rawRemaining) if isinstance(rawRemaining, int) and not isinstance(rawRemaining, bool) else None
        if (newAction, newPath, newRemaining) == (self.action, self.filePath, self.remaining):
            return
        self.action = newAction
        self.filePath = newPath
        self.remaining = newRemaining
        self.changed.emit()

    def _attachStatusCallback(
        self,
        future: concurrent.futures.Future[Any],
        rollback: tuple[PlanAction | None, str, int | None] | None,
    ) -> None:
        def onDone(f: concurrent.futures.Future[Any]) -> None:
            exc = f.exception()
            if exc is not None:
                err = exc.toTaskError() if isinstance(exc, IpcCommandError) else toTaskError(exc)
                logger.warning("Plan command failed: {}", err)
                self._post(self._onCommandError, rollback, err)
                return
            result = f.result() or {}
            payload = result.get("data")
            if isinstance(payload, dict):
                self._post(self.applyStatus, payload)

        future.add_done_callback(onDone)

    def _onCommandError(
        self,
        rollback: tuple[PlanAction | None, str, int | None] | None,
        err,
    ) -> None:
        if rollback is not None:
            self.action, self.filePath, self.remaining = rollback
            self.changed.emit()
        self.commandFailed.emit(err)

    def _post(self, fn, *args: Any) -> None:
        if self._coroutineRunner is not None:
            self._coroutineRunner.post(fn, *args)
        else:
            fn(*args)
