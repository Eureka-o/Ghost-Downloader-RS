from __future__ import annotations

import asyncio
from urllib.parse import urlsplit

from app.models.file_type import FileType
from app.models.task import TaskError, TaskOptions, TaskStatus
from app.rs_bridge.acceleration import RsGithubConfig, RsHuggingFaceConfig, RsVirtualPack
from app.rs_bridge.cards import RsTaskCard
from app.rs_bridge.ipc import DaemonIpcClient, IpcCommandError
from app.rs_bridge.protocol import cmdProbeUrl
from app.rs_bridge.sources import checkSource, sourceKind, torrentDraft
from app.rs_bridge.task import HTTP_PROVIDERS, PROVIDER_PACKS, RsTask
from app.signal import Signal
from app.view.cards.draft_cards import DraftCard, MultiFileDraftCard
from app.view.cards.task_cards import TaskCard
from app.view.components.option_cards import HeadersEditCard, OutputFolderCard, SubworkerCountCard, UrlEditCard
from app.view.dialogs.edit_task import LiveEditDialog
from app.view.dialogs.file_select import FileSelectDialog
from app.view.dialogs.task_drawer import TaskDrawer


class TorrentDraftCard(MultiFileDraftCard):
    fileSelectDialog = FileSelectDialog


class RsFeatureService:
    uiClosing = Signal()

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
        self._configBridge = configBridge
        self.githubConfig = RsGithubConfig(ipc, coroutineRunner)
        self.huggingFaceConfig = RsHuggingFaceConfig(ipc, coroutineRunner, configBridge)
        self._packs = [
            RsVirtualPack("http_pack", None),
            RsVirtualPack("github_pack", self.githubConfig),
            RsVirtualPack("huggingface_pack", self.huggingFaceConfig),
            *(RsVirtualPack(pack, None) for provider, pack in PROVIDER_PACKS.items()
              if provider not in HTTP_PROVIDERS),
        ]

    @property
    def packs(self) -> list[RsVirtualPack]:
        return list(self._packs)

    def packById(self, packId: str) -> RsVirtualPack | None:
        return next((p for p in self._packs if p.packId == packId), None)

    def match(self, url: str) -> bool:
        kind = sourceKind(url)
        if kind != "direct":
            try:
                checkSource(url.strip(), kind, self._configBridge.isPeerAllowed)
            except TaskError:
                return False
            return True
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
        # Clipboard suggestions must not read local files or contact peers.
        return sourceKind(url) == "direct" and self.match(url)

    async def parse(self, options: TaskOptions) -> RsTask:
        kind = sourceKind(options.url)
        checkSource(options.url, kind, self._configBridge.isPeerAllowed)
        if kind == "torrent":
            cmd, data = "ListTorrent", {"url": options.url}
        else:
            cmd, data = cmdProbeUrl(options.url, options.headers if kind == "direct" else {})
        future = self._ipc.request(cmd, data, timeoutMs=120000 if kind == "torrent" else 30000)
        try:
            response = await asyncio.wrap_future(future)
        except IpcCommandError as exc:
            raise exc.toTaskError() from exc
        if kind == "torrent":
            return torrentDraft(options, response, self._configBridge.torrentOptions())
        probe = (response or {}).get("data")
        if not isinstance(probe, dict):
            raise TaskError("{detail}", detail="后端未返回有效的探测结果")
        return RsTask.fromProbe(options.url, probe, options)

    def taskCard(self, task: RsTask, parent=None) -> TaskCard:
        if task.provider in HTTP_PROVIDERS and task.supportsRange and task.fileSize > 0:
            return RsTaskCard(task, self._taskService, self, self._categoryService, parent)
        return TaskCard(task, self._taskService, self, self._categoryService, parent)

    def draftCard(self, task: RsTask, parent=None) -> DraftCard:
        card = TorrentDraftCard if task.provider == "torrent" and task.files else DraftCard
        return card(
            task,
            self._categoryService,
            self._coroutineRunner,
            self._taskService.probeConflict,
            parent,
            reason=task.draftReason,
        )

    def optionCards(self, task: RsTask, parent=None) -> list:
        if task.provider not in HTTP_PROVIDERS:
            return [OutputFolderCard(parent, initial=task.outputFolder)]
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
        from app.rs_bridge.media_page import RsMediaPage
        from app.rs_bridge.tools_page import RsToolsPage
        return [RsCollectionPage, RsMediaPage, RsToolsPage]

    def createPage(self, cls, parent=None):
        from app.rs_bridge.collection_page import RsCollectionPage
        from app.rs_bridge.media_page import RsMediaPage
        from app.rs_bridge.tools_page import RsToolsPage
        if cls in (RsCollectionPage, RsMediaPage):
            page = cls(self._ipc, self._coroutineRunner, self._categoryService, parent)
            self.uiClosing.connect(page._onShuttingDown, owner=page)
            return page
        if cls is RsToolsPage:
            return cls(self._ipc, self._coroutineRunner, parent)
        raise ValueError(f"Unsupported RS page: {cls!r}")

    def fileTypes(self) -> list[FileType]:
        return [FileType((".torrent",), "BitTorrent 种子文件", "application/x-bittorrent", "torrent")]

    def uriSchemes(self) -> list:
        return []

    def settingGroups(self, parent) -> list:
        return []
