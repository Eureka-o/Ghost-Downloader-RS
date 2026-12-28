from __future__ import annotations

from app.rs_bridge.category_service import RsCategoryService
from app.services.port_listener import ListenState, ListenStatus
from app.signal import Signal


__all__ = ["RsAria2Stub", "RsCategoryService", "RsUpdateStub"]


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
