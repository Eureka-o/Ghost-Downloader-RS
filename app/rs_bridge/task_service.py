from __future__ import annotations

import concurrent.futures
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from loguru import logger

from app.checksum import toChecksum
from app.config.constants import APP_NAME
from app.models.task import TaskError, TaskStatus, toTaskError
from app.platform.filesystem import isExisting
from app.rs_bridge.ipc import DaemonIpcClient, IpcCommandError
from app.rs_bridge.protocol import (
    cmdConfirmDraft,
    cmdCreateTransfer,
    cmdEditTransfer,
    cmdMoveToFront,
    cmdPauseAll,
    cmdResumeAll,
    cmdSetCategory,
    cmdTaskAction,
    conflictToRust,
)
from app.rs_bridge.speed_meter import RsSpeedMeter
from app.rs_bridge.sources import checkSource, sourceKind
from app.rs_bridge.task import HTTP_PROVIDERS, RsTask
from app.signal import Signal

_MANAGED_EDIT_HEADERS = frozenset({
    "host", "content-length", "transfer-encoding", "connection",
    "range", "if-range", "accept-encoding", "proxy-authorization",
})


def _originOf(url: str) -> tuple[str, str, int | None] | None:
    try:
        parsed = urlsplit(url.strip())
    except ValueError:
        return None
    scheme = parsed.scheme.lower()
    host = (parsed.hostname or "").lower()
    if not scheme or not host:
        return None
    port = parsed.port
    if port is None:
        port = 443 if scheme == "https" else (80 if scheme == "http" else None)
    return (scheme, host, port)


class RsTaskService:
    isRemote: bool = True
    taskAdded = Signal(object)
    taskRemoved = Signal(str)
    taskStarted = Signal(object)
    taskPaused = Signal(object)
    taskCompleted = Signal(object)
    taskFailed = Signal(object)

    tasksAllCompleted = Signal()
    runningChanged = Signal(bool)
    queueChanged = Signal()

    checksumStarted = Signal(object)
    checksumCompleted = Signal(object, str)
    checksumStopped = Signal(object, object)

    seedingStarted = Signal(object)
    seedingStopped = Signal(object)

    fileDisappeared = Signal(object)
    fileDeleteDenied = Signal()
    diskSpaceInsufficient = Signal(int, int)
    nameConflicted = Signal(object)
    overwriteFailed = Signal(object)
    editFailed = Signal(object, object)

    taskChanged = Signal(object)
    commandFailed = Signal(object)

    def __init__(
        self,
        ipc: DaemonIpcClient,
        speedMeter: RsSpeedMeter,
        coroutineRunner,
        *,
        categoryService=None,
        isPeerAllowed=None,
    ) -> None:
        self._ipc = ipc
        self._speedMeter = speedMeter
        self._coroutineRunner = coroutineRunner
        self._categoryService = categoryService
        self._isPeerAllowed = isPeerAllowed
        self._tasks: dict[str, RsTask] = {}
        self._waitingOrder: list[str] = []
        self._hydrated = False
        self._prevRunningCount = 0
        self._checksumWork: dict[str, tuple[str, int, int]] = {}  # taskId -> (workId, generation, progress)

    @property
    def tasks(self) -> list[RsTask]:
        return list(self._tasks.values())

    def taskById(self, taskId: str) -> RsTask | None:
        return self._tasks.get(taskId)

    def runningCount(self) -> int:
        return sum(1 for task in self._tasks.values() if task.status == TaskStatus.RUNNING)

    def overallProgress(self) -> float | None:
        running = [t for t in self._tasks.values() if t.status == TaskStatus.RUNNING]
        if not running:
            return None
        total = 0
        received = 0
        for task in running:
            if task.fileSize <= 0:
                return None
            total += task.fileSize
            received += task.currentSnapshot()[2]
        if total <= 0:
            return None
        return max(0.0, min(100.0, received * 100.0 / total))

    def waitingOrder(self) -> list[str]:
        return list(self._waitingOrder)

    def applySnapshot(
        self,
        rawTasks: list[dict[str, Any]],
        waitingOrder: list[str] | None = None,
        totalSpeedBps: int = 0,
        activeCount: int | None = None,
    ) -> None:
        isInitial = not self._hydrated
        self._hydrated = True

        incomingIds: set[str] = set()
        added: list[RsTask] = []
        started: list[RsTask] = []
        paused: list[RsTask] = []
        completed: list[RsTask] = []
        failed: list[RsTask] = []
        changed: list[RsTask] = []
        removedIds: list[str] = []

        for summary in rawTasks:
            taskId = str(summary.get("taskId") or "")
            if not taskId:
                continue
            incomingIds.add(taskId)
            existing = self._tasks.get(taskId)
            if existing is None:
                task = RsTask.fromSummary(summary)
                self._tasks[taskId] = task
                added.append(task)
                continue

            prevStatus = existing.status
            prevGen = existing.generation
            metaChanged = existing.applySummary(summary)
            if existing.generation != prevGen:
                self._cancelChecksumInternal(taskId, emitStop=False)

            if existing.status != prevStatus:
                if existing.status == TaskStatus.RUNNING:
                    started.append(existing)
                elif existing.status == TaskStatus.PAUSED:
                    paused.append(existing)
                elif existing.status == TaskStatus.COMPLETED:
                    completed.append(existing)
                elif existing.status == TaskStatus.FAILED:
                    failed.append(existing)
                else:
                    changed.append(existing)
            elif metaChanged:
                changed.append(existing)

        for taskId in list(self._tasks.keys()):
            if taskId not in incomingIds:
                self._cancelChecksumInternal(taskId, emitStop=False)
                self._tasks.pop(taskId, None)
                removedIds.append(taskId)

        newWaiting = [str(tid) for tid in (waitingOrder or [])]
        queueDidChange = newWaiting != self._waitingOrder
        self._waitingOrder = newWaiting

        for taskId in removedIds:
            self.taskRemoved.emit(taskId)
        for task in added:
            self.taskAdded.emit(task)
        if not isInitial:
            for task in started:
                self.taskStarted.emit(task)
            for task in paused:
                self.taskPaused.emit(task)
            for task in completed:
                self.taskCompleted.emit(task)
            for task in failed:
                self.taskFailed.emit(task)
            for task in changed:
                self.taskChanged.emit(task)
        if queueDidChange:
            self.queueChanged.emit()

        curRunning = self.runningCount()
        if activeCount is not None and activeCount == 0:
            self._speedMeter.applySpeed(0)
        elif curRunning == 0 and int(totalSpeedBps or 0) == 0:
            self._speedMeter.applySpeed(0)
        else:
            self._speedMeter.applySpeed(int(totalSpeedBps or 0))

        prevRunning = self._prevRunningCount
        self._prevRunningCount = curRunning
        if (prevRunning > 0) != (curRunning > 0):
            self.runningChanged.emit(curRunning > 0)
        if not isInitial and prevRunning > 0 and curRunning == 0 and completed:
            if not any(t.status in (TaskStatus.RUNNING, TaskStatus.WAITING) for t in self._tasks.values()):
                self.tasksAllCompleted.emit()

    def add(
        self,
        task: RsTask,
        autoStart: bool = True,
        choice: str | None = None,
    ) -> concurrent.futures.Future[Any]:
        policy = conflictToRust(choice if choice is not None else getattr(task, "conflictPolicy", None))
        if self._categoryService is not None:
            categoryId, targetFolder = self._categoryService.outputFolderOf(task)
        else:
            categoryId, targetFolder = task.category, task.outputFolder

        if task.category == "":
            wireCategoryId: str | None = ""
        elif categoryId:
            wireCategoryId = str(categoryId)
        else:
            wireCategoryId = None

        kind = sourceKind(task.url)
        checkSource(task.url, kind, self._isPeerAllowed)
        useHeaders = kind == "direct" and task.provider in HTTP_PROVIDERS
        headers = dict(task.headers or {}) if useHeaders else {}
        draftId = getattr(task, "draftId", None)
        if draftId:
            torrentFiles = None
            if kind == "torrent":
                torrentFiles = [file.index for file in task.files or [] if file.selected]
                if not torrentFiles:
                    raise TaskError("{detail}", detail="请至少选择一个种子文件")
            cmd, data = cmdConfirmDraft(
                draftId=draftId,
                filename=task.name,
                folder=str(targetFolder),
                workers=task.subworkerCount,
                autoStart=autoStart,
                conflictPolicy=policy,
                headers=headers,
                categoryId=wireCategoryId,
                torrentFiles=torrentFiles,
            )
        else:
            spec = {
                "url": task.url,
                "filename": task.name,
                "folder": str(targetFolder),
                "headers": headers,
                "workers": task.subworkerCount,
                "conflictPolicy": policy,
                "draftId": None,
                "autoStart": bool(autoStart),
            }
            options: dict[str, Any] = {}
            if wireCategoryId is not None:
                options["categoryId"] = wireCategoryId
            if task.torrentOptions is not None:
                selected = [file.index for file in task.files or [] if file.selected]
                if not selected:
                    raise TaskError("{detail}", detail="请至少选择一个文件")
                # An empty selection on the wire means all non-padding files.
                files = [] if len(selected) == len(task.files) else selected
                options["torrent"] = {**task.torrentOptions, "files": files}
            cmd, data = cmdCreateTransfer(spec, options)
        return self._ipc.request(cmd, data, timeoutMs=15000)

    def probeConflict(self, task: RsTask) -> Path | None:
        if self._categoryService is not None:
            _cid, targetFolder = self._categoryService.outputFolderOf(task)
        else:
            targetFolder = task.outputFolder
        candidate = Path(targetFolder) / task.name
        return candidate if isExisting(candidate) else None

    def start(self, task: RsTask) -> None:
        if task.isTransitioning:
            return
        cmd, data = cmdTaskAction(task.taskId, "resume")
        self._sendAction(cmd, data)

    def pause(self, task: RsTask) -> None:
        if task.isTransitioning or not task.canPause:
            return
        cmd, data = cmdTaskAction(task.taskId, "pause")
        self._sendAction(cmd, data)

    def startAll(self) -> None:
        cmd, data = cmdResumeAll()
        self._sendAction(cmd, data)

    def pauseAll(self) -> None:
        cmd, data = cmdPauseAll()
        self._sendAction(cmd, data)

    def delete(self, task: RsTask, shouldDeleteFiles: bool) -> None:
        action = "cancel" if shouldDeleteFiles else "remove"
        cmd, data = cmdTaskAction(task.taskId, action)
        self._sendAction(cmd, data)

    def redownload(self, task: RsTask) -> None:
        self._cancelChecksumInternal(task.taskId, emitStop=False)
        task.checksums.clear()
        cmd, data = cmdTaskAction(task.taskId, "redownload")
        self._sendAction(cmd, data)

    def moveToFront(self, taskIds: list[str]) -> None:
        if not taskIds:
            return
        cmd, data = cmdMoveToFront(taskIds)
        self._sendAction(cmd, data)

    def setCategory(self, task: RsTask, categoryId: str) -> None:
        cmd, data = cmdSetCategory([task.taskId], categoryId or None)
        self._sendAction(cmd, data, editTask=task)

    def setCategoryBatch(self, tasks: list[RsTask], categoryId: str) -> None:
        taskIds = [t.taskId for t in tasks if t is not None]
        if not taskIds:
            return
        cmd, data = cmdSetCategory(taskIds, categoryId or None)
        self._sendAction(cmd, data)

    def edit(self, task: RsTask, options: dict[str, Any], newTask: RsTask | None = None) -> concurrent.futures.Future[Any]:
        self._cancelChecksumInternal(task.taskId, emitStop=False)
        newUrl = str((newTask.url if newTask is not None else options.get("url")) or task.url).strip()
        oldOrigin = _originOf(task.url)
        newOrigin = _originOf(newUrl)
        crossOrigin = oldOrigin is None or newOrigin is None or oldOrigin != newOrigin
        rawHeaders = {} if crossOrigin else (options["headers"] if "headers" in options else task.headers)
        headers = {
            str(k): str(v)
            for k, v in (rawHeaders or {}).items()
            if str(k).lower() not in _MANAGED_EDIT_HEADERS
        }
        workers = int(options.get("subworkerCount") or task.subworkerCount)
        editPayload: dict[str, Any] = {
            "url": newUrl,
            "workers": workers,
            "resume": task.status in (TaskStatus.RUNNING, TaskStatus.WAITING),
            "headers": headers,
        }
        cmd, data = cmdEditTransfer(task.taskId, task.generation, editPayload)
        return self._sendAction(cmd, data, editTask=task)

    def _sendAction(
        self,
        command: str,
        data: dict[str, Any] | None,
        *,
        editTask: RsTask | None = None,
    ) -> concurrent.futures.Future[Any]:
        future = self._ipc.request(command, data)

        def onDone(f: concurrent.futures.Future[Any]) -> None:
            exc = f.exception()
            if exc is None:
                return
            err = exc.toTaskError() if isinstance(exc, IpcCommandError) else toTaskError(exc)
            logger.warning("Task command {} failed: {}", command, err)
            if editTask is not None:
                self._coroutineRunner.post(self.editFailed.emit, editTask, err)
            self._coroutineRunner.post(self.commandFailed.emit, err)

        future.add_done_callback(onDone)
        return future

    # ── Checksum (local on UI side, tied to task.generation) ─────────────

    def checksumProgress(self, task: RsTask) -> int | None:
        entry = self._checksumWork.get(task.taskId)
        if entry is None or entry[1] != task.generation:
            return None
        return entry[2]

    def startChecksum(self, task: RsTask, algorithm: str) -> None:
        if task.taskId in self._checksumWork:
            self.cancelChecksum(task)
        path = Path(task.outputPath)
        if not isExisting(path):
            self.checksumStopped.emit(task, TaskError("下载的文件未找到：{path}", path=str(path)))
            return
        generation = task.generation

        def onProgress(pct: int) -> None:
            def update() -> None:
                entry = self._checksumWork.get(task.taskId)
                if entry is not None and entry[1] == generation:
                    self._checksumWork[task.taskId] = (entry[0], generation, int(pct))
            self._coroutineRunner.post(update)

        def onDone(digest: str) -> None:
            entry = self._checksumWork.get(task.taskId)
            current = self._tasks.get(task.taskId)
            if entry is None or entry[1] != generation or current is None or current.generation != generation:
                return
            self._checksumWork.pop(task.taskId, None)
            current.checksums[algorithm] = digest
            self.checksumCompleted.emit(current, algorithm)

        def onFailed(error: BaseException) -> None:
            entry = self._checksumWork.get(task.taskId)
            current = self._tasks.get(task.taskId)
            if entry is None or entry[1] != generation:
                return
            self._checksumWork.pop(task.taskId, None)
            self.checksumStopped.emit(current or task, toTaskError(error))

        workId = self._coroutineRunner.submit(
            toChecksum(path, algorithm, onProgress),
            done=onDone,
            failed=onFailed,
        )
        self._checksumWork[task.taskId] = (workId, generation, 0)
        self.checksumStarted.emit(task)

    def cancelChecksum(self, task: RsTask) -> None:
        self._cancelChecksumInternal(task.taskId, emitStop=True)

    def _cancelChecksumInternal(self, taskId: str, *, emitStop: bool) -> None:
        entry = self._checksumWork.pop(taskId, None)
        if entry is None:
            return
        workId = entry[0]
        self._coroutineRunner.cancel(workId)
        if emitStop:
            task = self._tasks.get(taskId)
            if task is not None:
                self.checksumStopped.emit(task, None)

    # ── Unsupported upstream operations (controlled error) ───────────────

    def updateSelection(self, task: RsTask, selectedIndexes: set[int]) -> None:
        err = TaskError("{detail}", detail=f"{APP_NAME} 暂不支持多文件选择")
        self.editFailed.emit(task, err)
        self.commandFailed.emit(err)

    def startSeeding(self, task: RsTask) -> None:
        self.commandFailed.emit(TaskError("{detail}", detail=f"{APP_NAME} 暂不支持做种"))

    def stopSeeding(self, task: RsTask) -> None:
        self.commandFailed.emit(TaskError("{detail}", detail=f"{APP_NAME} 暂不支持做种"))
