from __future__ import annotations

import asyncio
from urllib.parse import urlsplit

from app.models.task import TaskError, TaskOptions, TaskStatus
from app.rs_bridge.acceleration import RsGithubConfig, RsHuggingFaceConfig, RsVirtualPack
from app.rs_bridge.cards import RsTaskCard
from app.rs_bridge.ipc import DaemonIpcClient, IpcCommandError
from app.rs_bridge.protocol import cmdProbeUrl
from app.rs_bridge.task import RsTask
from app.view.cards.draft_cards import DraftCard
from app.view.cards.task_cards import TaskCard
from app.view.components.option_cards import HeadersEditCard, OutputFolderCard, SubworkerCountCard, UrlEditCard
from app.view.dialogs.edit_task import LiveEditDialog
from app.view.dialogs.task_drawer import TaskDrawer


class RsFeatureService:
    def __init__(
        self,
        ipc: DaemonIpcClient,
        taskService,
        categoryService,
        coroutineRunner,
        configBridge,
    ) -> None:
        self._ipc = ipc
        self._taskService = taskService
        self._categoryService = categoryService
        self._coroutineRunner = coroutineRunner
        self.githubConfig = RsGithubConfig(ipc, coroutineRunner)
        self.huggingFaceConfig = RsHuggingFaceConfig(ipc, coroutineRunner, configBridge)
        self._packs = [
            RsVirtualPack("http_pack", None),
            RsVirtualPack("github_pack", self.githubConfig),
            RsVirtualPack("huggingface_pack", self.huggingFaceConfig),
        ]

    @property
    def packs(self) -> list[RsVirtualPack]:
        return list(self._packs)

    def packById(self, packId: str) -> RsVirtualPack | None:
        return next((p for p in self._packs if p.packId == packId), None)

    def match(self, url: str) -> bool:
        try:
            parsed = urlsplit(url.strip())
        except ValueError:
            return False
        scheme = parsed.scheme.lower()
        if scheme in {"http", "https", "thunder", "flashget", "qqdl"}:
            return bool(parsed.netloc)
        if scheme == "arxiv":
            return bool(parsed.path.strip())
        return False

    def matchPassive(self, url: str) -> bool:
        return self.match(url)

    async def parse(self, options: TaskOptions) -> RsTask:
        cmd, data = cmdProbeUrl(options.url, dict(options.headers or {}))
        future = self._ipc.request(cmd, data, timeoutMs=30000)
        try:
            response = await asyncio.wrap_future(future)
        except IpcCommandError as exc:
            raise exc.toTaskError() from exc
        probe = (response or {}).get("data")
        if not isinstance(probe, dict):
            raise TaskError("{detail}", detail="后端未返回有效的探测结果")
        return RsTask.fromProbe(options.url, probe, options)

    def taskCard(self, task: RsTask, parent=None) -> TaskCard:
        if task.supportsRange and task.fileSize > 0:
            return RsTaskCard(task, self._taskService, self, self._categoryService, parent)
        return TaskCard(task, self._taskService, self, self._categoryService, parent)

    def draftCard(self, task: RsTask, parent=None) -> DraftCard:
        return DraftCard(
            task,
            self._categoryService,
            self._coroutineRunner,
            self._taskService.probeConflict,
            parent,
            reason=task.draftReason,
        )

    def optionCards(self, task: RsTask, parent=None) -> list:
        return [
            OutputFolderCard(parent, initial=task.outputFolder),
            SubworkerCountCard(parent, initial=task.subworkerCount, isRemote=True),
            HeadersEditCard(parent, initial=task.headers),
        ]

    def editCards(self, task: RsTask, parent=None) -> list:
        return [
            UrlEditCard(parent, initial=task.url),
            SubworkerCountCard(parent, initial=task.subworkerCount, isRemote=True),
            HeadersEditCard(parent, initial=task.headers),
        ]

    def createTaskDrawer(self, task: RsTask, parent=None) -> TaskDrawer:
        return TaskDrawer(task, self._taskService, self._categoryService, [], [], parent)

    def createEditDialog(self, task: RsTask, parent=None):
        if not task.canEdit or task.status == TaskStatus.COMPLETED:
            return None
        return LiveEditDialog(
            task,
            self.editCards(task, parent),
            self._coroutineRunner,
            self,
            self._taskService,
            parent,
        )

    def pages(self) -> list:
        from app.rs_bridge.collection_page import RsCollectionPage
        from app.rs_bridge.tools_page import RsToolsPage
        return [RsCollectionPage, RsToolsPage]

    def createPage(self, cls, parent=None):
        from app.rs_bridge.collection_page import RsCollectionPage
        from app.rs_bridge.tools_page import RsToolsPage
        if cls is RsCollectionPage:
            return cls(self._ipc, self._coroutineRunner, self._categoryService, parent)
        if cls is RsToolsPage:
            return cls(self._ipc, self._coroutineRunner, parent)
        raise ValueError(f"Unsupported RS page: {cls!r}")

    def fileTypes(self) -> list:
        return []

    def uriSchemes(self) -> list:
        return []

    def settingGroups(self, parent) -> list:
        return []
