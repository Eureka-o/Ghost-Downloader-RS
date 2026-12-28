from __future__ import annotations

from dataclasses import asdict
from typing import Any

from app.config.cfg import cfg
from app.services.category_service import Category, CategoryService


class RsCategoryService(CategoryService):
    """Daemon-backed category service mirroring CategoryService API."""

    def __init__(self) -> None:
        raw = cfg.categoryRules.value
        if raw:
            self._categories = [Category.fromDict(data) for data in raw if isinstance(data, dict)]
        else:
            self._categories = self._buildDefaults()

    def applyRemoteRules(self, rules: list[dict[str, Any]]) -> None:
        # Caller (ConfigBridge.applyRemote) suppresses local SaveConfig echo.
        self._categories = [Category.fromDict(data) for data in rules if isinstance(data, dict)]
        cfg.set(cfg.categoryRules, [asdict(c) for c in self._categories], save=False)
        self.categoriesChanged.emit()
