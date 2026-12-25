from __future__ import annotations

import concurrent.futures
from collections.abc import Callable
from difflib import SequenceMatcher
from typing import Any

from loguru import logger

from app.config.cfg import saveLastOutputFolder
from app.models.task import TaskError, TaskOptions, toTaskError
from app.rs_bridge.ipc import IpcCommandError
from app.rs_bridge.protocol import cmdDismissDraft
from app.rs_bridge.task import RsTask
from app.services.task_draft import DraftItem
from app.signal import Signal


class RsTaskDraft:
    parsingBusyChanged = Signal(bool)
    parseSucceeded = Signal(str, object)
    parseFailed = Signal(str, object)
    itemsChanged = Signal()
    itemsCleared = Signal()
    addFailed = Signal(list, object)

    confirmingChanged = Signal(bool)
    confirmationFinished = Signal(bool)

    def __init__(
        self,
        coroutineRunner,
        featureService,
        add: Callable[[RsTask, bool], concurrent.futures.Future[Any]],
        ipc=None,
    ) -> None:
        self._coroutineRunner = coroutineRunner
        self._featureService = featureService
        self._add = add
        self._ipc = ipc
        self._items: list[DraftItem] = []
        self._baseOptions: dict[str, Any] = {}
        self._confirming = False
        self._pendingConfirmations: dict[str, tuple[DraftItem, RsTask, dict[str, Any]]] = {}
        self._confirmHadFailure = False

    def urls(self) -> list[str]:
        return [item.url for item in self._items]

    def items(self) -> list[DraftItem]:
        return list(self._items)

    def itemByUrl(self, url: str) -> DraftItem | None:
        for item in self._items:
            if item.url == url:
                return item
        return None

    def taskByUrl(self, url: str) -> RsTask | None:
        item = self.itemByUrl(url)
        return item.task if item else None  # type: ignore[return-value]

    def failCount(self) -> int:
        return sum(1 for item in self._items if item.error is not None)

    def canConfirm(self) -> bool:
        if self._confirming:
            return False
        return any(item.parseId or item.task is not None for item in self._items)

    def isConfirming(self) -> bool:
        return self._confirming

    def hasActiveDraftId(self, draftId: str) -> bool:
        return any(
            item.task is not None and getattr(item.task, "draftId", None) == draftId
            for item in self._items
        )

    def update(self, url: str, mutate: Callable[[RsTask], None]) -> None:
        item = self.itemByUrl(url)
        if item is None or item.task is None:
            return
        mutate(item.task)  # type: ignore[arg-type]
        self.itemsChanged.emit()

    def setBaseOptions(self, options: dict) -> None:
        self._baseOptions = dict(options)
        for item in self._items:
            if item.task is not None:
                # Preserve browser-draft-supplied destination/workers/headers unless explicitly overridden
                opts = self._buildOptions(item)
                if getattr(item.task, "draftId", None):
                    opts = {k: v for k, v in opts.items() if k in {"outputFolder", "subworkerCount", "category"}}
                item.task.setOptions(opts)
        self.itemsChanged.emit()

    def setUrlCategory(self, url: str, categoryId: str | None) -> None:
        item = self.itemByUrl(url)
        if item is None:
            return
        item.categoryOverride = categoryId
        if item.task is not None:
            item.task.category = categoryId
        self.itemsChanged.emit()

    def setUrls(self, urls: list[str]) -> None:
        seen: set[str] = set()
        urls = [u for u in urls if u not in seen and not seen.add(u)]

        previous = self._items
        previousUrls = [item.url for item in previous]
        nextItems: list[DraftItem] = []
        submitErrors: list[tuple[str, TaskError]] = []
        matcher = SequenceMatcher(a=previousUrls, b=urls, autojunk=False)

        for tag, oldStart, oldEnd, newStart, newEnd in matcher.get_opcodes():
            if tag == "equal":
                nextItems.extend(previous[oldStart:oldEnd])
                continue
            for item in previous[oldStart:oldEnd]:
                if item.parseId:
                    self._coroutineRunner.cancel(item.parseId)
                    item.parseId = ""
            for url in urls[newStart:newEnd]:
                item = DraftItem(url=url)
                self._submit(item)
                if item.error is not None:
                    submitErrors.append((url, item.error))
                nextItems.append(item)

        self._items = nextItems
        self.parsingBusyChanged.emit(self._isParsing())
        for url, error in submitErrors:
            self.parseFailed.emit(url, error)
        self.itemsChanged.emit()

    def refresh(self, url: str) -> None:
        item = self.itemByUrl(url)
        if item is not None and item.error is not None:
            self._resubmit([item])

    def refreshFailed(self) -> None:
        self._resubmit([item for item in self._items if item.error is not None])

    def _resubmit(self, items: list[DraftItem]) -> None:
        for item in items:
            self._submit(item)
        self.parsingBusyChanged.emit(self._isParsing())
        for item in items:
            if item.error is not None:
                self.parseFailed.emit(item.url, item.error)
        self.itemsChanged.emit()

    def _submit(self, item: DraftItem) -> None:
        item.error = None
        try:
            item.parseId = self._coroutineRunner.submit(
                self._featureService.parse(
                    TaskOptions.fromOptions({**self._baseOptions, "url": item.url})
                ),
                done=self._onParsed,
                failed=self._onParseFailed,
                item=item,
            )
        except Exception as e:
            logger.opt(exception=e).error("提交解析请求失败 {}", item.url)
            item.error = toTaskError(e)

    def addParsedTasks(self, tasks: list[RsTask]) -> list[str]:
        if not tasks:
            return []

        byUrl = {item.url: item for item in self._items}
        newUrls: list[str] = []

        for task in tasks:
            url = task.url
            item = byUrl.get(url)
            if item is not None:
                if item.parseId:
                    self._coroutineRunner.cancel(item.parseId)
                    item.parseId = ""
            else:
                newUrls.append(url)
                item = DraftItem(url=url)
                self._items.append(item)
                byUrl[url] = item

            if not getattr(task, "draftId", None):
                task.setOptions(self._buildOptions(item))
            item.error = None
            item.task = task  # type: ignore[assignment]
            self.parseSucceeded.emit(url, task)

        self.parsingBusyChanged.emit(self._isParsing())
        self.itemsChanged.emit()
        return newUrls

    def confirm(self, autoStart: bool = True) -> None:
        if self._confirming:
            return
        ready: list[tuple[DraftItem, RsTask, dict[str, Any]]] = []
        waitingParse = False
        for item in self._items:
            if item.task is not None:
                opts = self._buildOptions(item)
                if getattr(item.task, "draftId", None):
                    opts = {k: v for k, v in opts.items() if k in {"outputFolder", "subworkerCount", "category"}}
                ready.append((item, item.task, opts))  # type: ignore[arg-type]
            elif item.parseId:
                item.confirmedOptions = self._buildOptions(item)
                item.confirmedAutoStart = autoStart
                waitingParse = True

        if not ready and not waitingParse:
            self.confirmationFinished.emit(self.failCount() == 0)
            return

        self._confirming = True
        self._confirmHadFailure = False
        self._pendingConfirmations.clear()
        self.confirmingChanged.emit(True)

        for item, task, opts in ready:
            self._submitConfirmation(item, task, opts, autoStart)

        if not self._pendingConfirmations and not waitingParse:
            self._finishConfirmation()

    def _submitConfirmation(
        self,
        item: DraftItem,
        task: RsTask,
        options: dict[str, Any],
        autoStart: bool,
    ) -> None:
        task.setOptions(options)
        key = f"{item.url}::{id(item)}"
        self._pendingConfirmations[key] = (item, task, options)
        try:
            future = self._add(task, autoStart)
        except Exception as exc:
            self._onConfirmResult(key, None, exc)
            return

        def onDone(f: concurrent.futures.Future[Any]) -> None:
            exc = f.exception()
            res = None if exc is not None else f.result()
            self._coroutineRunner.post(self._onConfirmResult, key, res, exc)

        future.add_done_callback(onDone)

    def _onConfirmResult(self, key: str, _result: Any, exc: BaseException | None) -> None:
        entry = self._pendingConfirmations.pop(key, None)
        if entry is None:
            return
        item, task, _options = entry
        if exc is None:
            saveLastOutputFolder(task.outputFolder)
            if item in self._items:
                self._items.remove(item)
        else:
            self._confirmHadFailure = True
            err = exc.toTaskError() if isinstance(exc, IpcCommandError) else toTaskError(exc)
            item.error = err
            logger.warning("确认下载任务失败 {}: {}", task.url, err)
            self.addFailed.emit([task], err)

        self.itemsChanged.emit()
        if not self._pendingConfirmations and not self._hasPendingConfirmedParses():
            self._finishConfirmation()

    def _hasPendingConfirmedParses(self) -> bool:
        return any(item.confirmedOptions is not None for item in self._items)

    def _finishConfirmation(self) -> None:
        allSucceeded = not self._confirmHadFailure and not self._items
        self._confirming = False
        self.parsingBusyChanged.emit(self._isParsing())
        self.itemsChanged.emit()
        self.confirmingChanged.emit(False)
        self.confirmationFinished.emit(allSucceeded)

    def clear(self, *, dismissRemote: bool = True) -> None:
        for item in self._items:
            if item.parseId:
                self._coroutineRunner.cancel(item.parseId)
                item.parseId = ""
            draftId = getattr(item.task, "draftId", None) if item.task is not None else None
            if dismissRemote and draftId and self._ipc is not None:
                cmd, data = cmdDismissDraft(draftId)
                self._ipc.request(cmd, data)
        self._items.clear()
        self._pendingConfirmations.clear()
        if self._confirming:
            self._confirming = False
            self.confirmingChanged.emit(False)
        self.itemsCleared.emit()
        self.parsingBusyChanged.emit(self._isParsing())

    def _buildOptions(self, item: DraftItem) -> dict[str, Any]:
        options = self._baseOptions.copy()
        if item.categoryOverride is not None:
            options["category"] = item.categoryOverride
        return options

    def _isParsing(self) -> bool:
        return any(item.parseId for item in self._items)

    def _onParsed(self, task: RsTask, item: DraftItem) -> None:
        # Ignore stale probe replies for removed or replaced items.
        if item not in self._items or not item.parseId:
            return
        item.parseId = ""

        if item.confirmedOptions is not None:
            options = item.confirmedOptions
            autoStart = item.confirmedAutoStart
            item.confirmedOptions = None
            item.task = task  # type: ignore[assignment]
            self._submitConfirmation(item, task, options, autoStart)
            return

        task.setOptions(self._buildOptions(item))
        item.task = task  # type: ignore[assignment]
        self.parseSucceeded.emit(item.url, task)
        self.parsingBusyChanged.emit(self._isParsing())
        self.itemsChanged.emit()

    def _onParseFailed(self, error: BaseException, item: DraftItem) -> None:
        if item not in self._items or not item.parseId:
            return
        item.parseId = ""
        taskErr = toTaskError(error)
        item.error = taskErr
        if item.confirmedOptions is not None:
            item.confirmedOptions = None
            self._confirmHadFailure = True
            self.parseFailed.emit(item.url, taskErr)
            self.itemsChanged.emit()
            if not self._pendingConfirmations and not self._hasPendingConfirmedParses():
                self._finishConfirmation()
            return

        self.parseFailed.emit(item.url, taskErr)
        logger.warning("解析任务失败 {}: {}", item.url, taskErr)
        self.parsingBusyChanged.emit(self._isParsing())
        self.itemsChanged.emit()
