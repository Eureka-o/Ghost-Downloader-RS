from __future__ import annotations

from app.services.port_listener import ListenState, ListenStatus
from app.signal import Signal


class RsCategoryService:
    categoriesChanged = Signal()

    def categories(self) -> list:
        return []

    def categoryById(self, categoryId):
        return None

    def categoryOf(self, task) -> str:
        return ""

    def matchByName(self, filename) -> str:
        return ""

    def folderOf(self, categoryId):
        return None

    def outputFolderOf(self, task):
        return None, task.outputFolder


class RsAria2Stub:
    listenStateChanged = Signal(object)
    listenState = ListenState(status=ListenStatus.OFF)


class RsUpdateStub:
    changed = Signal(object)

    def canSelfUpdate(self) -> bool:
        return False

    def infoById(self, _targetId: str):
        return None

    def check(self) -> None:
        pass
