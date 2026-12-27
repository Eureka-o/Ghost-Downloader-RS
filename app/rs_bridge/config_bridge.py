from __future__ import annotations

import concurrent.futures
import copy
from typing import Any

from PySide6.QtCore import QObject, QTimer, Slot
from loguru import logger

from app.config.cfg import CloseMode, NoticeStyle, canShowPopup
from app.rs_bridge.ipc import DaemonIpcClient, IpcCommandError
from app.rs_bridge.protocol import (
    cmdGetState,
    cmdSaveConfig,
    cmdSetHfToken,
    conflictToRust,
    conflictToUi,
    proxyToRust,
    proxyToUi,
    themeToQt,
    themeToRust,
)
from app.signal import Signal

# UI-only persistence allowlist (must NEVER contain daemon secrets or tokens).
UI_ONLY_CONFIG_KEYS: frozenset[tuple[str, str]] = frozenset({
    ("Personalization", "BackgroundEffect"),
    ("Personalization", "DpiScale"),
    ("Personalization", "Language"),
    ("Software", "CloseMode"),
    ("Software", "Geometry"),
    ("Software", "ClipboardListener"),
    ("Software", "ClipboardRequest"),
    ("Software", "ClipboardIgnoredPacks"),
    ("GeneralDownload", "RecentFolders"),
    ("GeneralDownload", "LastOutputFolder"),
    ("GeneralDownload", "UseLastFolder"),
    ("GeneralDownload", "DeleteFilesOnRemove"),
    ("UI", "ExpandedSettingGroups"),
    ("UI", "SettingGroupOrder"),
    ("UI", "DraftPinned"),
    ("Network", "HeadersPresets"),
    ("Network", "CurrentHeadersPreset"),
})

_DEBOUNCE_MS = 150
_WORKER_FIELDS = ("initialWorkers", "maxWorkers", "maxGlobalWorkers")
_CLOSE_ACTION_TO_MODE: dict[str, CloseMode] = {
    "background": CloseMode.BACKGROUND,
    "quit": CloseMode.QUIT,
    "ask": CloseMode.ASK,
}
_CLOSE_MODE_TO_ACTION: dict[CloseMode, str] = {v: k for k, v in _CLOSE_ACTION_TO_MODE.items()}
_NOTICE_MODE_TO_STYLE: dict[str, NoticeStyle] = {
    "popup": NoticeStyle.POPUP,
    "system": NoticeStyle.SYSTEM,
    "off": NoticeStyle.OFF,
}
_NOTICE_STYLE_TO_MODE: dict[NoticeStyle, str] = {v: k for k, v in _NOTICE_MODE_TO_STYLE.items()}


def _getNested(data: dict[str, Any], path: tuple[str, ...], default: Any = None) -> Any:
    cur: Any = data
    for key in path:
        if not isinstance(cur, dict) or key not in cur:
            return default
        cur = cur[key]
    return cur


def _setNested(data: dict[str, Any], path: tuple[str, ...], value: Any) -> None:
    cur = data
    for key in path[:-1]:
        nxt = cur.get(key)
        if not isinstance(nxt, dict):
            nxt = {}
            cur[key] = nxt
        cur = nxt
    cur[path[-1]] = value


def _clamp(value: int, low: int, high: int) -> int:
    return max(low, min(high, int(value)))


class ConfigBridge(QObject):
    """Bidirectional, loop-free sync between Qt cfg and Rust AppConfig."""

    hfHasTokenChanged = Signal(bool)
    saveFailed = Signal(object)

    def __init__(
        self,
        ipc: DaemonIpcClient,
        cfgObj,
        *,
        onPairToken=None,
        parent: QObject | None = None,
    ) -> None:
        super().__init__(parent)
        self._ipc = ipc
        self._cfg = cfgObj
        self._onPairToken = onPairToken

        self._applyingRemote = False
        self._configRevision = 0
        self._lastRemoteConfig: dict[str, Any] = {}
        self._pendingPatch: dict[str, Any] = {}
        self._saveInFlight = False
        self._hfHasToken = False
        self._needsResync = False

        self._debounceTimer = QTimer(self)
        self._debounceTimer.setSingleShot(True)
        self._debounceTimer.setInterval(_DEBOUNCE_MS)
        self._debounceTimer.timeout.connect(self._flushPending)

        self._bindLocalSignals()

    @property
    def configRevision(self) -> int:
        return self._configRevision

    @property
    def hfHasToken(self) -> bool:
        return self._hfHasToken

    def _bindLocalSignals(self) -> None:
        c = self._cfg
        mappings = [
            ("downloadFolder", c.downloadFolder),
            ("maxTaskNum", c.maxTaskNum),
            ("initialWorkers", c.preBlockNum),
            ("maxWorkers", c.maxWorkers),
            ("maxGlobalWorkers", c.maxGlobalWorkers),
            ("autoSpeedUp", c.autoSpeedUp),
            ("maxReassignSize", c.maxReassignSize),
            ("isSpeedLimitEnabled", c.isSpeedLimitEnabled),
            ("speedLimitation", c.speedLimitation),
            ("nameConflict", c.nameConflict),
            ("proxyServer", c.proxyServer),
            ("isBrowserExtensionEnabled", c.isBrowserExtensionEnabled),
            ("browserExtensionPort", c.browserExtensionPort),
            ("shouldAutoSelectBrowserPort", c.shouldAutoSelectBrowserPort),
            ("shouldDraftTakenDownload", c.shouldDraftTakenDownload),
            ("shouldRunAtLogin", c.shouldRunAtLogin),
            ("closeMode", c.closeMode),
            ("noticeStyle", c.noticeStyle),
            ("isNoticeSoundEnabled", c.isNoticeSoundEnabled),
            ("isClipboardListenerEnabled", c.isClipboardListenerEnabled),
            ("isClipboardRequestEnabled", c.isClipboardRequestEnabled),
            ("themeMode", c.themeMode),
            ("githubEnabled", c.githubEnabled),
            ("githubSite", c.githubSite),
            ("githubCustomSite", c.githubCustomSite),
            ("hfEnabled", c.hfEnabled),
            ("hfMirror", c.hfMirror),
            ("hfCustomMirror", c.hfCustomMirror),
            ("hfAllowTokenOnMirror", c.hfAllowTokenOnMirror),
        ]
        if hasattr(c, "shouldShowTrayIcon"):
            mappings.append(("shouldShowTrayIcon", c.shouldShowTrayIcon))
        # The config objects are process-wide. A bound Qt slot is disconnected
        # on destruction and cannot keep an old bridge or its timer alive.
        self._localFields = {item: fieldName for fieldName, item in mappings}
        for item in self._localFields:
            item.valueChanged.connect(self._localValueChanged)

    @Slot(object)
    def _localValueChanged(self, value: Any) -> None:
        field = self._localFields.get(self.sender())
        if field is not None:
            self.onLocalChanged(field, value)

    def applyRemote(self, config: dict[str, Any], revision: int) -> None:
        if not isinstance(config, dict):
            return
        self._lastRemoteConfig = copy.deepcopy(config)
        self._configRevision = int(revision)
        self._applyingRemote = True
        try:
            c = self._cfg
            if "downloadFolder" in config and config["downloadFolder"]:
                c.set(c.downloadFolder, str(config["downloadFolder"]), save=False)
            if "maxActiveTasks" in config:
                c.set(c.maxTaskNum, _clamp(config["maxActiveTasks"], 1, 16), save=False)
            workers = {field: self._pendingPatch[field] for field in _WORKER_FIELDS if field in self._pendingPatch}
            for field, value in self._normalizeWorkers({**config, **workers}).items():
                c.set(self._workerItem(field), value, save=False)
            if "autoSpeedup" in config:
                c.set(c.autoSpeedUp, bool(self._pendingPatch.get("autoSpeedUp", config["autoSpeedup"])), save=False)
            if "minSegmentBytes" in config:
                kib = _clamp(int(config["minSegmentBytes"]) // 1024, 64, 102400)
                c.set(c.maxReassignSize, kib, save=False)
            if "speedLimitEnabled" in config:
                c.set(c.isSpeedLimitEnabled, bool(config["speedLimitEnabled"]), save=False)
            if config.get("speedLimitBps") is not None:
                bps = _clamp(int(config["speedLimitBps"]), *c.speedLimitation.range)
                c.set(c.speedLimitation, bps, save=False)
            if "conflictPolicy" in config:
                c.set(c.nameConflict, conflictToUi(config.get("conflictPolicy")), save=False)
            if "proxy" in config:
                c.set(c.proxyServer, proxyToUi(config.get("proxy")), save=False)
            if "autoStart" in config:
                c.set(c.shouldRunAtLogin, bool(config["autoStart"]), save=False)
            if "hideTrayIcon" in config and hasattr(c, "shouldShowTrayIcon"):
                c.set(c.shouldShowTrayIcon, not bool(config["hideTrayIcon"]), save=False)
            if "closeAction" in config:
                mode = _CLOSE_ACTION_TO_MODE.get(str(config["closeAction"]).lower())
                if mode is not None:
                    c.set(c.closeMode, mode, save=False)
            if "noticeMode" in config:
                style = _NOTICE_MODE_TO_STYLE.get(str(config["noticeMode"]).lower())
                if style == NoticeStyle.POPUP and not canShowPopup():
                    style = NoticeStyle.SYSTEM
                if style is not None:
                    c.set(c.noticeStyle, style, save=False)
            elif "notifyComplete" in config and not bool(config["notifyComplete"]):
                c.set(c.noticeStyle, NoticeStyle.OFF, save=False)
            if "noticeSound" in config:
                c.set(c.isNoticeSoundEnabled, bool(config["noticeSound"]), save=False)
            if "clipboardSuggestions" in config:
                c.set(c.isClipboardListenerEnabled, bool(config["clipboardSuggestions"]), save=False)
            if "clipboardInspect" in config:
                c.set(c.isClipboardRequestEnabled, bool(config["clipboardInspect"]), save=False)
            if "theme" in config:
                c.set(c.themeMode, themeToQt(config.get("theme")), save=False)

            browser = config.get("browser") or {}
            if "enabled" in browser:
                c.set(c.isBrowserExtensionEnabled, bool(browser["enabled"]), save=False)
            if "port" in browser:
                c.set(c.browserExtensionPort, _clamp(int(browser["port"]), 1024, 65535), save=False)
            if "autoSelectPort" in browser:
                c.set(c.shouldAutoSelectBrowserPort, bool(browser["autoSelectPort"]), save=False)
            if "shouldDraftTakenDownload" in browser:
                c.set(c.shouldDraftTakenDownload, bool(browser["shouldDraftTakenDownload"]), save=False)
            if "pairToken" in browser:
                token = str(browser.get("pairToken") or "")
                c.set(c.browserExtensionPairToken, token, save=False)
                if self._onPairToken is not None:
                    self._onPairToken(token)

            github = config.get("github") or {}
            if "enabled" in github:
                c.set(c.githubEnabled, bool(github["enabled"]), save=False)
            if "selectedSite" in github:
                c.set(c.githubSite, str(github.get("selectedSite") or "__auto__"), save=False)
            if "customSite" in github:
                c.set(c.githubCustomSite, str(github.get("customSite") or ""), save=False)

            hf = config.get("huggingface") or {}
            if "enabled" in hf:
                c.set(c.hfEnabled, bool(hf["enabled"]), save=False)
            if "mirror" in hf:
                c.set(c.hfMirror, str(hf.get("mirror") or "https://hf-mirror.com"), save=False)
            if "customMirror" in hf:
                c.set(c.hfCustomMirror, str(hf.get("customMirror") or ""), save=False)
            if "allowTokenOnMirror" in hf:
                c.set(c.hfAllowTokenOnMirror, bool(hf["allowTokenOnMirror"]), save=False)
            newHasToken = bool(hf.get("hasToken", False))
            if newHasToken != self._hfHasToken:
                self._hfHasToken = newHasToken
                self.hfHasTokenChanged.emit(newHasToken)
        finally:
            self._applyingRemote = False

        if self._pendingPatch and not self._saveInFlight:
            # Reapply local pending edits left over after conflict recovery.
            self._needsResync = False
            self._debounceTimer.start()

    def onConfigChanged(self, config: dict[str, Any], revision: int) -> None:
        if int(revision) < self._configRevision:
            return
        self.applyRemote(config, revision)

    def onLocalChanged(self, field: str, value: Any) -> None:
        if self._applyingRemote:
            return
        self._pendingPatch[field] = value
        self._debounceTimer.start()

    def _workerItem(self, field: str):
        return self._cfg.preBlockNum if field == "initialWorkers" else getattr(self._cfg, field)

    def _normalizeWorkers(self, config: dict[str, Any]) -> dict[str, int]:
        limits: dict[str, int] = {}
        for field in _WORKER_FIELDS:
            item = self._workerItem(field)
            low, high = item.range
            limits[field] = _clamp(config.get(field, item.defaultValue), low, high)
        limits["initialWorkers"] = min(limits["initialWorkers"], limits["maxWorkers"])
        limits["maxGlobalWorkers"] = max(limits["maxWorkers"], limits["maxGlobalWorkers"])
        return limits

    def _buildMergedConfig(self, patch: dict[str, Any]) -> dict[str, Any]:
        merged = copy.deepcopy(self._lastRemoteConfig)
        for field, value in patch.items():
            if field == "downloadFolder":
                merged["downloadFolder"] = str(value)
            elif field == "maxTaskNum":
                merged["maxActiveTasks"] = _clamp(int(value), 1, 16)
            elif field in _WORKER_FIELDS:
                merged[field] = value
            elif field == "autoSpeedUp":
                merged["autoSpeedup"] = bool(value)
            elif field == "maxReassignSize":
                merged["minSegmentBytes"] = _clamp(int(value), 64, 102400) * 1024
            elif field == "isSpeedLimitEnabled":
                merged["speedLimitEnabled"] = bool(value)
            elif field == "speedLimitation":
                merged["speedLimitBps"] = max(0, int(value))
            elif field == "nameConflict":
                merged["conflictPolicy"] = conflictToRust(str(value)) or "RENAME"
            elif field == "proxyServer":
                existingBypass = bool(_getNested(merged, ("proxy", "bypassProxyForMirrors"), True))
                proxyDict = proxyToRust(str(value))
                proxyDict["bypassProxyForMirrors"] = existingBypass
                merged["proxy"] = proxyDict
            elif field == "isBrowserExtensionEnabled":
                _setNested(merged, ("browser", "enabled"), bool(value))
            elif field == "browserExtensionPort":
                _setNested(merged, ("browser", "port"), _clamp(int(value), 1024, 65535))
            elif field == "shouldAutoSelectBrowserPort":
                _setNested(merged, ("browser", "autoSelectPort"), bool(value))
            elif field == "shouldDraftTakenDownload":
                _setNested(merged, ("browser", "shouldDraftTakenDownload"), bool(value))
            elif field == "shouldRunAtLogin":
                merged["autoStart"] = bool(value)
            elif field == "shouldShowTrayIcon":
                merged["hideTrayIcon"] = not bool(value)
            elif field == "closeMode":
                mode = value if isinstance(value, CloseMode) else CloseMode(value)
                merged["closeAction"] = _CLOSE_MODE_TO_ACTION.get(mode, "ask")
            elif field == "noticeStyle":
                style = value if isinstance(value, NoticeStyle) else NoticeStyle(value)
                merged["noticeMode"] = _NOTICE_STYLE_TO_MODE.get(style, "system")
                merged["notifyComplete"] = style != NoticeStyle.OFF
            elif field == "isNoticeSoundEnabled":
                merged["noticeSound"] = bool(value)
            elif field == "isClipboardListenerEnabled":
                merged["clipboardSuggestions"] = bool(value)
            elif field == "isClipboardRequestEnabled":
                merged["clipboardInspect"] = bool(value)
            elif field == "themeMode":
                merged["theme"] = themeToRust(value)
            elif field == "githubEnabled":
                _setNested(merged, ("github", "enabled"), bool(value))
            elif field == "githubSite":
                _setNested(merged, ("github", "selectedSite"), str(value or "__auto__"))
            elif field == "githubCustomSite":
                text = str(value or "").strip()
                _setNested(merged, ("github", "customSite"), text or None)
            elif field == "hfEnabled":
                _setNested(merged, ("huggingface", "enabled"), bool(value))
            elif field == "hfMirror":
                _setNested(merged, ("huggingface", "mirror"), str(value or "https://hf-mirror.com"))
            elif field == "hfCustomMirror":
                text = str(value or "").strip()
                _setNested(merged, ("huggingface", "customMirror"), text or None)
            elif field == "hfAllowTokenOnMirror":
                _setNested(merged, ("huggingface", "allowTokenOnMirror"), bool(value))
        if any(field in patch for field in _WORKER_FIELDS):
            merged.update(self._normalizeWorkers(merged))
        return merged

    def _flushPending(self) -> concurrent.futures.Future[Any] | None:
        if self._saveInFlight or not self._pendingPatch or not self._lastRemoteConfig:
            return None
        self._debounceTimer.stop()
        sentPatch = dict(self._pendingPatch)
        self._pendingPatch.clear()
        merged = self._buildMergedConfig(sentPatch)
        expectedRev = self._configRevision
        self._saveInFlight = True

        cmd, data = cmdSaveConfig(expectedRev, merged)
        future = self._ipc.request(cmd, data)

        def onDone(f: concurrent.futures.Future[Any]) -> None:
            QTimer.singleShot(0, self, lambda: self._onSaveFinished(sentPatch, merged, expectedRev, f))

        future.add_done_callback(onDone)
        return future

    def _onSaveFinished(
        self,
        sentPatch: dict[str, Any],
        merged: dict[str, Any],
        expectedRev: int,
        future: concurrent.futures.Future[Any],
    ) -> None:
        self._saveInFlight = False
        exc = future.exception()
        if exc is None:
            if self._configRevision == expectedRev:
                self._lastRemoteConfig = merged
            if self._pendingPatch:
                self._debounceTimer.start()
            return

        if isinstance(exc, IpcCommandError) and exc.code == "config_conflict":
            # Restore unsent edits (newer local edits win over sentPatch) and refresh state.
            restored = dict(sentPatch)
            restored.update(self._pendingPatch)
            self._pendingPatch = restored
            if not self._needsResync:
                self._needsResync = True
                cmd, data = cmdGetState()
                self._ipc.request(cmd, data)
            return

        logger.warning("Failed to save config to daemon: {}", exc)
        self.saveFailed.emit(exc)

    def flush(self) -> concurrent.futures.Future[Any] | None:
        self._debounceTimer.stop()
        return self._flushPending()

    def setHfToken(self, token: str | None) -> concurrent.futures.Future[Any]:
        normalized = (token.strip() or None) if isinstance(token, str) else None
        cmd, data = cmdSetHfToken(normalized)
        return self._ipc.request(cmd, data)
