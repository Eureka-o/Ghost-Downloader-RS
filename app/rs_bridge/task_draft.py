from __future__ import annotations

import concurrent.futures
from collections.abc import Callable
from dataclasses import dataclass
from difflib import SequenceMatcher
from typing import Any

from loguru import logger

from app.config.cfg import saveLastOutputFolder
from app.models.task import TaskError, TaskOptions, toTaskError
from app.rs_bridge.ipc import IpcCommandError
from app.rs_bridge.protocol import cmdDismissDraft
from app.rs_bridge.sources import sourceKind
from app.rs_bridge.task import RsTask
from app.services.task_draft import DraftItem
from app.signal import Signal


def isAssociatedTorrent(task: RsTask) -> bool:
    if not task.draftId:
        return False
    if task.source == "resource":
        return task.url.lower().startswith("magnet:?")
    return task.source == "cli" and sourceKind(task.url) == "torrent"


@dataclass(kw_only=True)
class AssociatedTorrentItem(DraftItem):
    remoteTask: RsTask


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
        self._pendingConfirmations: dict[str, tuple[DraftItem, RsTask]] = {}
        self._pendingDismissals: list[concurrent.futures.Future[Any]] = []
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
        if self._confirming or self._isListingAssociatedTorrent():
            return False
        return any(item.parseId or item.task is not None for item in self._items)

    def isConfirming(self) -> bool:
        return self._confirming

    def hasActiveDraftId(self, draftId: str) -> bool:
        return any(self._draftId(item) == draftId for item in self._items)

    def hasDraftForUrl(self, url: str) -> bool:
        item = self.itemByUrl(url)
        return item is not None and bool(self._draftId(item))

    def pendingDismissals(self) -> list[concurrent.futures.Future[Any]]:
        return [receipt for receipt in self._pendingDismissals if not receipt.done()]

    def _draftId(self, item: DraftItem) -> str | None:
        task = item.remoteTask if isinstance(item, AssociatedTorrentItem) else item.task
        return getattr(task, "draftId", None)

    def update(self, url: str, mutate: Callable[[RsTask], None]) -> None:
        item = self.itemByUrl(url)
        if item is None or item.task is None:
            return
        mutate(item.task)  # type: ignore[arg-type]
        self.itemsChanged.emit()

    def setBaseOptions(self, options: dict, *, applyChanges: bool = True) -> None:
        changed = {key: value for key, value in options.items() if self._baseOptions.get(key) != value}
        self._baseOptions = dict(options)
        if not applyChanges or not changed:
            return
        for item in self._items:
            if isinstance(item, AssociatedTorrentItem):
                item.remoteTask.setOptions(changed)
            elif item.task is not None:
                item.task.setOptions(changed)
        self.itemsChanged.emit()

    def setUrlCategory(self, url: str, categoryId: str | None) -> None:
        item = self.itemByUrl(url)
        if item is None:
            return
        item.categoryOverride = categoryId
        if isinstance(item, AssociatedTorrentItem):
            item.remoteTask.category = categoryId
        elif item.task is not None:
            item.task.category = categoryId
        self.itemsChanged.emit()

    def setUrls(self, urls: list[str]) -> None:
        seen: set[str] = set()
        urls = [u for u in urls if u not in seen and not seen.add(u)]

        previous = self._items
        remoteItems = {item.url: item for item in previous if self._draftId(item)}
        previousUrls = [item.url for item in previous]
        nextItems: list[DraftItem] = []
        submitErrors: list[tuple[str, TaskError]] = []
        matcher = SequenceMatcher(a=previousUrls, b=urls, autojunk=False)

        for tag, oldStart, oldEnd, newStart, newEnd in matcher.get_opcodes():
            if tag == "equal":
                nextItems.extend(previous[oldStart:oldEnd])
                continue
            for item in previous[oldStart:oldEnd]:
                if item.url in remoteItems and item.url in seen:
                    continue
                if item.parseId:
                    self._coroutineRunner.cancel(item.parseId)
                    item.parseId = ""
                self._dismiss(item)
            for url in urls[newStart:newEnd]:
                if url in remoteItems:
                    nextItems.append(remoteItems[url])
                    continue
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
        if isinstance(item, AssociatedTorrentItem) and item.task is not None:
            return
        work = None
        try:
            if isinstance(item, AssociatedTorrentItem):
                options = TaskOptions(url=item.url, outputFolder=item.remoteTask.outputFolder, headers={})
            else:
                options = TaskOptions.fromOptions({**self._baseOptions, "url": item.url})
            work = self._featureService.parse(options)
            item.parseId = self._coroutineRunner.submit(
                work,
                done=self._onParsed,
                failed=self._onParseFailed,
                item=item,
            )
        except Exception as e:
            if work is not None:
                work.close()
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
            if isinstance(item, AssociatedTorrentItem):
                continue
            if isAssociatedTorrent(task):
                remoteItem = AssociatedTorrentItem(url=url, remoteTask=task)
                if item is None:
                    self._items.append(remoteItem)
                else:
                    if item.parseId:
                        self._coroutineRunner.cancel(item.parseId)
                        item.parseId = ""
                    self._items[self._items.index(item)] = remoteItem
                byUrl[url] = remoteItem
                self._submit(remoteItem)
                if remoteItem.error is not None:
                    self.parseFailed.emit(url, remoteItem.error)
                elif item is None:
                    newUrls.append(url)
                continue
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
        if self._confirming or self._isListingAssociatedTorrent():
            return
        ready: list[tuple[DraftItem, RsTask]] = []
        waitingParse = False
        for item in self._items:
            if item.task is not None:
                ready.append((item, item.task))  # type: ignore[arg-type]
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

        for item, task in ready:
            self._submitConfirmation(item, task, autoStart)

        if not self._pendingConfirmations and not waitingParse:
            self._finishConfirmation()

    def _submitConfirmation(
        self,
        item: DraftItem,
        task: RsTask,
        autoStart: bool,
    ) -> None:
        key = f"{item.url}::{id(item)}"
        self._pendingConfirmations[key] = (item, task)
        try:
            future = self._add(task, autoStart)
        except Exception as exc:
            self._onConfirmResult(key, None, exc)
            return

        def onDone(f: concurrent.futures.Future[Any]) -> None:
            try:
                res = f.result()
            except Exception as exc:
                self._coroutineRunner.post(self._onConfirmResult, key, None, exc)
            else:
                self._coroutineRunner.post(self._onConfirmResult, key, res, None)

        future.add_done_callback(onDone)

    def _onConfirmResult(self, key: str, result: Any, exc: BaseException | None) -> None:
        entry = self._pendingConfirmations.pop(key, None)
        if entry is None:
            return
        item, task = entry
        if exc is None and isinstance(item, AssociatedTorrentItem) and (result or {}).get("type") != "Created":
            exc = TaskError("{detail}", detail="后端未确认种子草稿已创建")
        if exc is None and ((result or {}).get("data") or {}).get("drafted"):
            # The daemon routes a replacement draft when the save name needs confirmation.
            self._confirmHadFailure = True
        elif exc is None:
            saveLastOutputFolder(task.outputFolder)
            if item.task is task and item in self._items:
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
            if dismissRemote:
                self._dismiss(item)
        self._items.clear()
        self._pendingConfirmations.clear()
        if self._confirming:
            self._confirming = False
            self.confirmingChanged.emit(False)
        self.itemsCleared.emit()
        self.parsingBusyChanged.emit(self._isParsing())

    def _dismiss(self, item: DraftItem) -> None:
        draftId = self._draftId(item)
        if draftId and self._ipc is not None:
            cmd, data = cmdDismissDraft(draftId)
            self._pendingDismissals = self.pendingDismissals()
            self._pendingDismissals.append(self._ipc.request(cmd, data))

    def _buildOptions(self, item: DraftItem) -> dict[str, Any]:
        options = self._baseOptions.copy()
        if item.categoryOverride is not None:
            options["category"] = item.categoryOverride
        return options

    def _isParsing(self) -> bool:
        return any(item.parseId for item in self._items)

    def _isListingAssociatedTorrent(self) -> bool:
        return any(isinstance(item, AssociatedTorrentItem) and item.parseId for item in self._items)

    def _onParsed(self, task: RsTask, item: DraftItem) -> None:
        # Ignore stale probe replies for removed or replaced items.
        if self.itemByUrl(item.url) is not item or not item.parseId:
            return
        if isinstance(item, AssociatedTorrentItem):
            if not task.files:
                self._onParseFailed(TaskError("{detail}", detail="种子未返回文件列表"), item)
                return
            remote = item.remoteTask
            remote.provider = task.provider
            remote.packId = task.packId
            remote.files = task.files
            remote.fileSize = task.fileSize
            remote.isOutputFolder = task.isOutputFolder
            remote.torrentOptions = task.torrentOptions
            task = remote
        item.parseId = ""

        if item.confirmedOptions is not None:
            autoStart = item.confirmedAutoStart
            task.setOptions(item.confirmedOptions)
            item.confirmedOptions = None
            item.task = task  # type: ignore[assignment]
            self._submitConfirmation(item, task, autoStart)
            return

        if not isinstance(item, AssociatedTorrentItem):
            task.setOptions(self._buildOptions(item))
        item.task = task  # type: ignore[assignment]
        self.parseSucceeded.emit(item.url, task)
        self.parsingBusyChanged.emit(self._isParsing())
        self.itemsChanged.emit()

    def _onParseFailed(self, error: BaseException, item: DraftItem) -> None:
        if self.itemByUrl(item.url) is not item or not item.parseId:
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
