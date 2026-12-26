from __future__ import annotations

import asyncio
from dataclasses import replace
from threading import Event
from typing import TYPE_CHECKING

from loguru import logger

from app.config.cfg import cfg
from app.config.paths import FEATURES_DIR, SEED_FEATURES_DIR
from app.models.task import TaskError, TaskOptions, toHost, toScheme
from app.platform import file_association
from app.loader import findPacks
from app.services.pack_loader import PackLoader

if TYPE_CHECKING:
    from app.models.pack import (
        BinaryRuntime, FeaturePack, FileType, PackPage, PackServices, TaskParser, UriScheme,
    )
    from app.models.task import Task
    from app.services.category_service import CategoryService
    from app.services.coroutine_runner import CoroutineRunner
    from app.services.runtime_status import RuntimeStatusService
    from app.services.task_service import TaskService
    from PySide6.QtWidgets import QWidget
    from app.view.cards.draft_cards import DraftCard
    from app.view.cards.task_cards import TaskCard
    from app.view.components.option_cards import OptionCard
    from app.view.components.setting_card_group import CollapsibleSettingCardGroup
    from app.view.dialogs.edit_task import LiveEditDialog
    from app.view.dialogs.task_drawer import TaskDrawer

PARSE_LIMIT_PER_HOST = 5


class FeatureService:
    def __init__(
        self,
        taskService: TaskService,
        categoryService: CategoryService,
        coroutineRunner: CoroutineRunner,
        runtimeStatusService: RuntimeStatusService,
    ):
        self._taskService = taskService
        self._categoryService = categoryService
        self._coroutineRunner = coroutineRunner
        self._runtimeStatusService = runtimeStatusService
        self._packs: list[FeaturePack] = []
        self._parsers: list[TaskParser] = []
        self._packByPackId: dict[str, FeaturePack] = {}
        self._pagePackMap: dict[type[PackPage], FeaturePack] = {}
        self._parseSlotsByHost: dict[str, asyncio.Semaphore] = {}
        self._loader: PackLoader | None = None
        self._order: dict[str, int] = {}
        self._started = False
        self._activations: dict[str, asyncio.Task] = {}
        self._active: set[str] = set()

    @property
    def packs(self) -> list[FeaturePack]:
        return self._packs

    def load(self, services: PackServices, featuresDir=FEATURES_DIR, seedDir=SEED_FEATURES_DIR) -> None:
        manifests = findPacks(featuresDir, seedDir)
        self._order = {m.name: i for i, m in enumerate(manifests)}
        self._loader = PackLoader(manifests, services, self.register)
        self._loader.loadStartup()

    def loadSettings(self) -> None:
        if self._loader:
            self._loader.load(m.name for m in self._loader.pending)

    def hasPendingPacks(self) -> bool:
        return bool(self._loader and self._loader.pending)

    def clipboardSources(self) -> dict[str, tuple[str, str]]:
        sources = {p.packId: (type(p).__name__, p.capturedLinks) for p in self._packs if p.capturedLinks}
        if self._loader:
            sources.update({m.route.packId: (m.className, m.route.capturedLinks)
                            for m in self._loader.pending if m.route.capturedLinks})
        return sources

    def incompatiblePacks(self, schemes: set[str]) -> list[str]:
        if not schemes:
            return []
        incompatible = [p.packId for p in self._packs
                        if p.proxySchemes is not None and schemes.isdisjoint(p.proxySchemes)]
        if self._loader:
            incompatible.extend(m.route.packId for m in self._loader.pending
                                if m.route.proxySchemes and schemes.isdisjoint(m.route.proxySchemes))
        return incompatible

    def loadAssociations(self) -> list[FeaturePack]:
        if self._loader:
            self._loader.load(m.name for m in self._loader.pending if m.route.fileImport or m.route.uriAssociation)
        return self._packs

    def prepareSaved(self, record: dict) -> bool:
        if self._loader is None:
            return True
        from app.models.serialization import canRestore
        return (self._loader.prepareSaved(record)
                and record.get("packId") in self._packByPackId and canRestore(record))

    def activate(self) -> None:
        self._started = True
        startup = tuple(self._packs)

        async def activateAll():
            for pack in startup:
                if self._loader:
                    await self._activate(pack)
                else:
                    await pack.activate()

        self._coroutineRunner.submit(activateAll())

    async def _activate(self, pack: FeaturePack) -> None:
        if not self._started or not self._loader or pack.packId in self._active:
            return

        async def activatePack():
            try:
                for dependency in self._loader.dependencies(pack):
                    await self._activate(dependency)
                await pack.activate()
                self._active.add(pack.packId)
            finally:
                self._activations.pop(pack.packId, None)

        activation = self._activations.get(pack.packId)
        if activation is None:
            activation = asyncio.create_task(activatePack())
            self._activations[pack.packId] = activation
        # 取消单个任务草稿不能同时取消其他解析请求正在等待的首次激活。
        await asyncio.shield(activation)

    def packById(self, packId: str) -> FeaturePack | None:
        return self._packByPackId.get(packId)

    def register(self, pack: FeaturePack) -> None:
        self._packs.append(pack)
        self._packByPackId[pack.packId] = pack

        pack.parse = self._parse
        pack.addTask = self._taskService.add
        pack.submit = self._coroutineRunner.submit

        for PageClass in pack.pages():
            self._pagePackMap[PageClass] = pack

        def parserOrder(parser: TaskParser):
            manifest = parser.pack.manifest
            return parser.priority, self._order.get(manifest.name, 0) if manifest else 0

        parsers = [ParserClass(pack) for ParserClass in pack.parsers]
        self._parsers = sorted(self._parsers + parsers, key=parserOrder)

        if pack.config:
            pack.config.createRuntimeCard = self._createRuntimeCard
            pack.config.submit = self._coroutineRunner.submit
            fileToggle = pack.config.fileAssociationToggle()
            if fileToggle:
                fileToggle.connect(self._registerAssociations)
            schemeToggle = pack.config.uriSchemeAssociationToggle()
            if schemeToggle:
                schemeToggle.connect(self._registerAssociations)

    async def parse(self, options: TaskOptions) -> Task:
        # 启动和后续解析共享激活任务与并发限制，必须使用同一个事件循环。
        if self._loader and self._started:
            return await self._coroutineRunner.run(self._parseLimited(options))
        return await self._parseLimited(options)

    async def _parseLimited(self, options: TaskOptions) -> Task:
        host = toHost(options.url)
        if not host:
            return await self._parse(options)

        async with self._parseSlotsByHost.setdefault(host, asyncio.Semaphore(PARSE_LIMIT_PER_HOST)):
            return await self._parse(options)

    async def _parse(self, options: TaskOptions) -> Task:
        options = toPresetOptions(options)
        if self._loader:
            await self._loader.prepare(options)
        matched = [parser for parser in self._parsers if matchParser(parser, options)]
        if not matched:
            raise TaskError("不支持该链接")
        if not options.isProbed:
            await self._activate(matched[0].pack)
            return await matched[0].parse(options)
        for parser in matched[:-1]:
            try:
                await self._activate(parser.pack)
                return await parser.parse(options)
            except Exception as e:
                logger.opt(exception=e).warning("无法按内容解析，按普通文件下载 {}", options.url)
        await self._activate(matched[-1].pack)
        return await matched[-1].parse(options)

    def match(self, url: str) -> bool:
        options = TaskOptions(url=url)
        if any(matchParser(parser, options) for parser in self._parsers):
            return True
        if self._loader:
            self._loader.load(self._loader.candidates(options))
        return any(matchParser(parser, options) for parser in self._parsers)

    def matchPassive(self, url: str) -> bool:
        if not toScheme(url):
            return False
        options = TaskOptions(url=url)
        if self._loader:
            names = self._loader.candidates(options)
            if names and self._loader.allIgnored(names, cfg.clipboardIgnoredPacks.value):
                # 如果普通文件也能接管，必须让包内解析器确认是否命中，才能决定是否回退。
                if not self._matchesPassive(options):
                    return False
            self._loader.load(names)
        return self._matchesPassive(options)

    def _matchesPassive(self, options: TaskOptions) -> bool:
        parser = next((parser for parser in self._parsers if matchParser(parser, options)), None)
        return (parser is not None
                and parser.pack.packId not in cfg.clipboardIgnoredPacks.value
                and parser.matchPassive(options))

    # ── Card construction (the seam) ──

    def taskCard(self, task: Task, parent: QWidget | None = None) -> TaskCard | None:
        from app.view.cards.task_cards import TaskCard
        pack = self._packByPackId.get(task.packId)
        if not pack:
            return None
        CardClass = pack.taskCardClass(task) or TaskCard
        return CardClass(task, self._taskService, self, self._categoryService, parent)

    def draftCard(self, task: Task, parent: QWidget | None = None) -> DraftCard | None:
        from app.view.cards.draft_cards import DraftCard
        pack = self._packByPackId.get(task.packId)
        if not pack:
            return None
        CardClass = pack.draftCardClass(task) or DraftCard
        return CardClass(task, self._categoryService, self._coroutineRunner, self._taskService.probeConflict, parent)

    def createEditDialog(self, task: Task, parent: QWidget | None = None) -> LiveEditDialog:
        from app.view.dialogs.edit_task import LiveEditDialog
        editCards = self.editCards(task, parent)
        return LiveEditDialog(task, editCards, self._coroutineRunner, self, self._taskService, parent)

    def optionCards(self, task: Task, parent: QWidget | None = None) -> list[OptionCard]:
        pack = self._packByPackId.get(task.packId)
        return pack.optionCards(task, parent) if pack else []

    def editCards(self, task: Task, parent: QWidget | None = None) -> list[OptionCard]:
        pack = self._packByPackId.get(task.packId)
        return pack.editCards(task, parent) if pack else []

    def createTaskDrawer(self, task: Task, parent: QWidget | None = None) -> TaskDrawer:
        from app.view.dialogs.task_drawer import TaskDrawer
        pack = self._packByPackId.get(task.packId)
        detailCards = pack.detailCards(task) if pack else []
        detailTabs = pack.detailTabs(task) if pack else []
        return TaskDrawer(task, self._taskService, self._categoryService, detailCards, detailTabs, parent)

    # ── RuntimeCard factory ──

    def _createRuntimeCard(self, runtime, parent):
        from app.view.components.setting_cards import RuntimeCard
        return RuntimeCard(self._runtimeStatusService, runtime, parent)

    # ── Aggregation ──

    def createPage(self, pageClass: type[PackPage], parent: QWidget | None = None) -> PackPage:
        pack = self._pagePackMap.get(pageClass)
        if pack:
            return pageClass(pack, parent)
        return pageClass(parent)

    def pages(self) -> list[type[PackPage]]:
        result: list[type[PackPage]] = []
        for pack in self._packs:
            result.extend(pack.pages())
        return result

    def settingGroups(self, parent: QWidget) -> list[CollapsibleSettingCardGroup]:
        groups: list[CollapsibleSettingCardGroup] = []
        for pack in self._packs:
            if pack.config:
                groups.extend(pack.config.settingGroups(parent))
        return groups

    def runtimes(self) -> list[BinaryRuntime]:
        if self._loader:
            self._loader.load(m.name for m in self._loader.pending if m.route.hasRuntimes)
        result: list[BinaryRuntime] = []
        for pack in self._packs:
            result.extend(pack.runtimes())
        return result

    def hasFileTypes(self) -> bool:
        if self._loader and any(m.route.fileImport for m in self._loader.pending):
            return True
        return any(p.fileTypes() for p in self._packs)

    def fileTypes(self) -> list[FileType]:
        if self._loader:
            self._loader.load(m.name for m in self._loader.pending if m.route.fileImport)
        types = []
        for pack in self._packs:
            types.extend(pack.fileTypes())
        return types

    def uriSchemes(self) -> list[UriScheme]:
        schemes = []
        for pack in self._packs:
            schemes.extend(pack.uriSchemes())
        return schemes

    def isFileAssociationEnabled(self) -> bool:
        return any(
            pack.config.associateFileTypes.value
            for pack in self._packs
            if pack.config and pack.config.associateFileTypes is not None
        )

    def isUriSchemeAssociationEnabled(self) -> bool:
        return any(
            pack.config.associateUriSchemes.value
            for pack in self._packs
            if pack.config and pack.config.associateUriSchemes is not None
        )

    def setFileAssociation(self, isEnabled: bool) -> None:
        for pack in self._packs:
            if pack.config and pack.config.associateFileTypes is not None:
                cfg.set(pack.config.associateFileTypes, isEnabled)

    def _registerAssociations(self) -> None:
        types = []
        enabledSchemes = []
        disabledSchemes = []
        for pack in self._packs:
            if not pack.config or pack.config.isFileAssociationEnabled():
                types.extend(pack.fileTypes())
            if not pack.config or pack.config.isUriSchemeAssociationEnabled():
                enabledSchemes.extend(pack.uriSchemes())
            elif pack.uriSchemes():
                disabledSchemes.extend(pack.uriSchemes())
        file_association.register(types)
        for s in disabledSchemes:
            file_association.unregisterUrlScheme(s.scheme)
        for s in enabledSchemes:
            file_association.registerUrlScheme(s.scheme)

    def deactivate(self) -> None:
        self._started = False
        if self._loader:
            self._loader.close()
        event = Event()

        async def deactivateAll():
            try:
                pending = list(self._activations.values())
                for activation in pending:
                    activation.cancel()
                await asyncio.gather(*pending, return_exceptions=True)
                for pack in reversed(self._packs):
                    try:
                        await pack.deactivate()
                    except Exception as e:
                        logger.opt(exception=e).error("停用功能包失败 {}", pack.packId)
            finally:
                event.set()

        self._coroutineRunner.submit(deactivateAll())
        event.wait()


def matchParser(parser: TaskParser, options: TaskOptions) -> bool:
    try:
        return parser.match(options)
    except ValueError:
        return False


def toPresetOptions(options: TaskOptions) -> TaskOptions:
    if options.clientProfile:
        return options
    from app.client import matchIdentityPreset
    preset = matchIdentityPreset(toHost(options.url))
    if preset is None:
        return options
    kwargs = {}
    if preset["clientProfile"]:
        kwargs["clientProfile"] = preset["clientProfile"]
    if preset["userAgent"]:
        kwargs["userAgent"] = preset["userAgent"]
    return replace(options, **kwargs) if kwargs else options
