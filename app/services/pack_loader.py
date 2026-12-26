from __future__ import annotations

import asyncio
from collections.abc import Callable, Iterable
from concurrent.futures import Future
from threading import get_ident
from typing import TYPE_CHECKING

from loguru import logger

from app.loader import loadManifest
from app.models.pack import PackConfig
from app.models.task import toHost

if TYPE_CHECKING:
    from app.models.pack import FeaturePack, PackManifest, PackServices
    from app.models.task import TaskOptions


class PackLoader:
    def __init__(self, manifests: list[PackManifest], services: PackServices,
                 register: Callable[[FeaturePack], None]):
        self._owner = get_ident()
        self._services = services
        self._register = register
        self._manifests = {m.name: m for m in manifests}
        self._loaded: dict[str, FeaturePack] = {}
        self._failed: set[str] = set()
        self._pending = tuple(m for m in manifests if m.route)
        self._byId = {m.route.packId: m.name for m in self._pending}
        self._legacy = {t: m.name for m in self._pending for t in m.route.legacyTypes}
        self._closed = False

    def loadStartup(self) -> None:
        self.load(m.name for m in self._manifests.values() if not m.route)

    def load(self, names: Iterable[str]) -> None:
        for name in names:
            self._load(name)

    @property
    def pending(self) -> tuple[PackManifest, ...]:
        return self._pending

    def _load(self, name: str) -> bool:
        if name in self._loaded:
            return True
        if self._closed or name in self._failed:
            return False
        manifest = self._manifests[name]
        ok = self._registerManifest(manifest)
        if not ok:
            self._failed.add(name)
        # 后台解析仍需等待注册完成，不能在导入期间提前移除候选项。
        self._pending = tuple(m for m in self._pending if m.name != name)
        return ok

    def _registerManifest(self, manifest: PackManifest) -> bool:
        if not all(self._load(dep) for dep in manifest.dependencies):
            logger.warning("跳过依赖加载失败的功能包 {}", manifest.name)
            return False
        pack = loadManifest(manifest, self._services)
        if pack is None:
            return False
        # 配置项和关联开关属于桌面线程，读完本包配置再连接信号。
        if pack.config:
            PackConfig.load(pack.config)
        self._register(pack)
        self._loaded[manifest.name] = pack
        return True

    def dependencies(self, pack: FeaturePack) -> list[FeaturePack]:
        if not pack.manifest:
            return []
        return [self._loaded[name] for name in pack.manifest.dependencies]

    def candidates(self, options: TaskOptions) -> list[str]:
        if not self._pending:
            return []
        host = toHost(options.url)
        try:
            return [m.name for m in self._pending if m.route.matches(options, host)]
        except ValueError:
            return []

    def preparePassive(self, options: TaskOptions, ignored: list[str]) -> bool:
        names = self.candidates(options)
        if names and all(self._manifests[name].route.packId in ignored for name in names):
            # 关闭某类剪贴板接管后，不要再交给普通文件解析器。
            return False
        self.load(names)
        return True

    async def prepare(self, options: TaskOptions) -> None:
        names = self.candidates(options)
        if not names:
            return
        if get_ident() == self._owner:
            self.load(names)
            return
        # 并发解析共享同一桌面线程的注册表，协程等待时不阻塞事件循环。
        ready = Future()

        def loadOnOwner():
            if not ready.set_running_or_notify_cancel():
                return
            try:
                self.load(names)
                ready.set_result(None)
            except Exception as error:
                ready.set_exception(error)

        self._services.coroutineRunner.post(loadOnOwner)
        await asyncio.wrap_future(ready)

    def prepareSaved(self, record: dict) -> bool:
        packId = record.get("packId")
        if packId in self._byId and not self._load(self._byId[packId]):
            return False
        for item in (record, *record.get("steps", [])):
            typeName = item.get("type")
            if not typeName:
                continue
            name = typeName.partition(".")[0] if "." in typeName else self._legacy.get(typeName)
            # 任务文件只能引用已发现且版本、依赖验证通过的包。
            if name in self._manifests and not self._load(name):
                return False
        return True

    def close(self) -> None:
        self._closed = True
