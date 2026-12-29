from __future__ import annotations

import concurrent.futures
import copy
from typing import Any

from PySide6.QtCore import QObject, QTimer, Slot
from loguru import logger
from shiboken6 import isValid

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
    ("Market", "ShowInNav"),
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
_PEER_FIELDS = {
    "torrentEnabled": ("torrentEnabled",),
    "ed2kEnabled": ("ed2k", "enabled"),
    "ed2kAllowUpload": ("ed2k", "allowUpload"),
    "ed2kAllowIncoming": ("ed2k", "allowIncoming"),
}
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
_RUST_MAX_HEADER_PRESETS = 32
_RUST_MAX_PRESET_NAME_BYTES = 96
_RUST_MAX_HEADER_VALUE_BYTES = 512
_RUST_PRESET_HEADERS = frozenset({
    "accept",
    "accept-language",
    "cache-control",
    "dnt",
    "pragma",
    "sec-gpc",
    "user-agent",
})
_RUST_LANG_TO_QT: dict[str, str] = {
    "auto": "Auto",
    "zh-CN": "zh_CN",
    "en": "en_US",
}


def _qtLangToRust(lang: str) -> str:
    raw = str(lang or "Auto").strip()
    if raw in ("", "Auto", "auto"):
        return "auto"
    if raw.lower().startswith("zh") or raw == "yue_HK":
        return "zh-CN"
    return "en"


def _truncateUtf8(text: str, maxBytes: int) -> str:
    encoded = text.encode("utf-8")
    if len(encoded) <= maxBytes:
        return text
    return encoded[:maxBytes].decode("utf-8", errors="ignore").strip()


def _sanitizeHeaderPresets(
    presets: list[dict[str, Any]],
    currentIndex: int,
    existingPresets: list[dict[str, Any]] | None = None,
    sitePresets: list[dict[str, Any]] | None = None,
) -> tuple[list[dict[str, Any]], str | None]:
    sanitized: list[dict[str, Any]] = []
    seenNames: set[str] = set()
    activeName: str | None = None
    for idx, item in enumerate(presets):
        if len(sanitized) >= _RUST_MAX_HEADER_PRESETS or not isinstance(item, dict):
            continue
        rawName = "".join(ch for ch in str(item.get("name") or "") if ord(ch) >= 0x20 and ord(ch) != 0x7F).strip()
        name = _truncateUtf8(rawName, _RUST_MAX_PRESET_NAME_BYTES)
        if not name or name.lower() in seenNames:
            continue
        headers: dict[str, str] = {}
        rawHeaders = item.get("headers")
        if isinstance(rawHeaders, dict):
            for key, val in rawHeaders.items():
                lowerKey = str(key).strip().lower()
                if lowerKey not in _RUST_PRESET_HEADERS or lowerKey in headers:
                    continue
                valStr = str(val).strip()
                if (
                    not valStr
                    or len(valStr.encode("utf-8")) > _RUST_MAX_HEADER_VALUE_BYTES
                    or not all(0x20 <= ord(ch) <= 0x7E for ch in valStr)
                ):
                    continue
                headers[lowerKey] = valStr
        sanitized.append({"name": name, "headers": headers})
        seenNames.add(name.lower())
        if idx == currentIndex:
            activeName = name
    # Keep presets still referenced by sitePresets so SaveConfig never fails UnknownHeaderPreset.
    if sitePresets and existingPresets:
        byLower = {str(p.get("name") or "").lower(): p for p in existingPresets if isinstance(p, dict)}
        for site in sitePresets:
            if len(sanitized) >= _RUST_MAX_HEADER_PRESETS or not isinstance(site, dict):
                continue
            ref = str(site.get("headerPreset") or "")
            if ref and ref.lower() not in seenNames and ref.lower() in byLower:
                sanitized.append(copy.deepcopy(byLower[ref.lower()]))
                seenNames.add(ref.lower())
    return sanitized, activeName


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
        onCategoriesRemote=None,
        parent: QObject | None = None,
    ) -> None:
        super().__init__(parent)
        self._ipc = ipc
        self._cfg = cfgObj
        self._onPairToken = onPairToken
        self._onCategoriesRemote = onCategoriesRemote

        self._applyingRemote = False
        self._configRevision = 0
        self._lastRemoteConfig: dict[str, Any] = {}
        self._pendingPatch: dict[str, Any] = {}
        self._sentPatch: dict[str, Any] = {}
        self._saveFuture: concurrent.futures.Future[Any] | None = None
        self._hfHasToken = False
        self._isClosed = False
        self._hasPeerSnapshot = False
        self._allowedPeers: frozenset[str] = frozenset()
        self._resyncFuture: concurrent.futures.Future[Any] | None = None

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

    def torrentOptions(self) -> dict[str, Any]:
        options = self._lastRemoteConfig.get("torrent")
        result = copy.deepcopy(options) if isinstance(options, dict) else {}
        result.pop("files", None)
        return result

    def isPeerAllowed(self, kind: str) -> bool:
        # The coroutine runner must not read Qt controls or mutable patches.
        return kind in self._allowedPeers

    def _applyPeerSwitches(self) -> None:
        allowed = {"torrent", "ed2k"} if self._hasPeerSnapshot else set()
        for field, path in _PEER_FIELDS.items():
            value = self._pendingPatch.get(field, self._sentPatch.get(field, _getNested(self._lastRemoteConfig, path)))
            if value is not True or field in self._pendingPatch or field in self._sentPatch:
                allowed.discard("torrent" if field == "torrentEnabled" else "ed2k")
            self._cfg.set(getattr(self._cfg, field), value is True, save=False)
        self._allowedPeers = frozenset(allowed)

    def _restorePeerSwitches(self) -> None:
        self._applyingRemote = True
        try:
            self._applyPeerSwitches()
        finally:
            self._applyingRemote = False

    @Slot(str)
    def onDisconnected(self, reason: str) -> None:
        if self._isClosed:
            return
        lostPeerEdit = any(field in self._pendingPatch or field in self._sentPatch for field in _PEER_FIELDS)
        self._debounceTimer.stop()
        self._lastRemoteConfig = {}
        self._configRevision = 0
        self._hasPeerSnapshot = False
        self._sentPatch = {}
        self._saveFuture = None
        self._resyncFuture = None
        for field in _PEER_FIELDS:
            self._pendingPatch.pop(field, None)
        self._restorePeerSwitches()
        if lostPeerEdit:
            self.saveFailed.emit(ConnectionError(reason))

    @Slot()
    def close(self) -> None:
        self._isClosed = True
        self._allowedPeers = frozenset()
        self._debounceTimer.stop()
        self._pendingPatch.clear()
        self._sentPatch = {}
        self._saveFuture = None
        self._resyncFuture = None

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
            ("autoExitIdle", c.shouldAutoExitIdle),
            ("idleExitSecs", c.idleExitSecs),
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
            ("torrentEnabled", c.torrentEnabled),
            ("ed2kEnabled", c.ed2kEnabled),
            ("ed2kAllowUpload", c.ed2kAllowUpload),
            ("ed2kAllowIncoming", c.ed2kAllowIncoming),
            ("isCategoryEnabled", c.isCategoryEnabled),
            ("categoryRules", c.categoryRules),
            ("shouldPreserveLastModified", c.shouldPreserveLastModified),
            ("shouldRemoveMissingTasks", c.shouldRemoveMissingTasks),
            ("shouldUseLastFolder", c.shouldUseLastFolder),
            ("language", c.language),
            ("headersPresets", c.headersPresets),
            ("currentHeadersPreset", c.currentHeadersPreset),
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
        if self._isClosed or not isinstance(config, dict):
            return
        revision = int(revision)
        if revision < self._configRevision:
            return
        if self._resyncFuture is not None:
            if revision == self._configRevision:
                return
            self._requeueAfterSnapshot()
        self._lastRemoteConfig = copy.deepcopy(config)
        self._configRevision = revision
        self._hasPeerSnapshot = True
        self._applyingRemote = True
        try:
            c = self._cfg
            self._applyPeerSwitches()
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
            c.set(c.shouldAutoExitIdle, bool(config.get("autoExitIdle", True)), save=False)
            delay = _clamp(config.get("idleExitSecs", c.idleExitSecs.defaultValue), *c.idleExitSecs.range)
            c.set(c.idleExitSecs, delay, save=False)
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
            if "preserveModified" in config:
                c.set(c.shouldPreserveLastModified, bool(config["preserveModified"]), save=False)
            if "cleanMissing" in config:
                c.set(c.shouldRemoveMissingTasks, bool(config["cleanMissing"]), save=False)
            if "reuseFolder" in config:
                c.set(c.shouldUseLastFolder, bool(config["reuseFolder"]), save=False)
            if "language" in config:
                remoteLang = str(config["language"])
                mapped = _RUST_LANG_TO_QT.get(remoteLang)
                if mapped is not None and (c.language.value == "Auto" or _qtLangToRust(c.language.value) != remoteLang):
                    c.set(c.language, mapped, save=False)

            categories = config.get("categories")
            if isinstance(categories, dict):
                if "enabled" in categories:
                    c.set(c.isCategoryEnabled, bool(categories["enabled"]), save=False)
                if "rules" in categories and isinstance(categories["rules"], list):
                    if self._onCategoriesRemote is not None:
                        self._onCategoriesRemote(copy.deepcopy(categories["rules"]))
                    else:
                        c.set(c.categoryRules, copy.deepcopy(categories["rules"]), save=False)

            network = config.get("network")
            if isinstance(network, dict):
                remotePresets = network.get("headerPresets")
                if isinstance(remotePresets, list) and remotePresets:
                    validPresets = [
                        {"name": str(p["name"]), "headers": {str(k): str(v) for k, v in (p.get("headers") or {}).items()}}
                        for p in remotePresets
                        if isinstance(p, dict) and isinstance(p.get("name"), str) and isinstance(p.get("headers"), dict)
                    ]
                    if validPresets:
                        c.set(c.headersPresets, validPresets, save=False)
                        activeName = str(network.get("activeHeaderPreset") or "")
                        activeIdx = next(
                            (i for i, p in enumerate(validPresets) if p["name"].lower() == activeName.lower()),
                            0,
                        )
                        c.set(c.currentHeadersPreset, activeIdx, save=False)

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

        if self._pendingPatch and self._saveFuture is None:
            self._debounceTimer.start()

    def onConfigChanged(self, config: dict[str, Any], revision: int) -> None:
        if self._lastRemoteConfig:
            self.applyRemote(config, revision)

    def onLocalChanged(self, field: str, value: Any) -> None:
        if self._applyingRemote or self._isClosed:
            return
        if field in _PEER_FIELDS:
            self._allowedPeers = self._allowedPeers.difference({"torrent" if field == "torrentEnabled" else "ed2k"})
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
            elif field == "autoExitIdle":
                merged["autoExitIdle"] = bool(value)
            elif field == "idleExitSecs":
                merged["idleExitSecs"] = _clamp(int(value), *self._cfg.idleExitSecs.range)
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
            elif field in _PEER_FIELDS:
                _setNested(merged, _PEER_FIELDS[field], value is True)
            elif field == "isCategoryEnabled":
                _setNested(merged, ("categories", "enabled"), bool(value))
            elif field == "categoryRules":
                _setNested(merged, ("categories", "rules"), copy.deepcopy(list(value or [])))
            elif field == "shouldPreserveLastModified":
                merged["preserveModified"] = bool(value)
            elif field == "shouldRemoveMissingTasks":
                merged["cleanMissing"] = bool(value)
            elif field == "shouldUseLastFolder":
                merged["reuseFolder"] = bool(value)
            elif field == "language":
                merged["language"] = _qtLangToRust(str(value))
        if "headersPresets" in patch or "currentHeadersPreset" in patch:
            presets = list(patch.get("headersPresets", self._cfg.headersPresets.value) or [])
            rawIdx = int(patch.get("currentHeadersPreset", self._cfg.currentHeadersPreset.value) or 0)
            currentIdx = min(rawIdx, len(presets) - 1) if presets else 0
            existingNet = merged.get("network") if isinstance(merged.get("network"), dict) else {}
            sanitized, activeName = _sanitizeHeaderPresets(
                presets,
                currentIdx,
                existingPresets=existingNet.get("headerPresets") if isinstance(existingNet.get("headerPresets"), list) else None,
                sitePresets=existingNet.get("sitePresets") if isinstance(existingNet.get("sitePresets"), list) else None,
            )
            _setNested(merged, ("network", "headerPresets"), sanitized)
            _setNested(merged, ("network", "activeHeaderPreset"), activeName)
        if any(field in patch for field in _WORKER_FIELDS):
            merged.update(self._normalizeWorkers(merged))
        return merged

    def _flushPending(self) -> concurrent.futures.Future[Any] | None:
        if (
            self._isClosed
            or self._saveFuture is not None
            or self._resyncFuture is not None
            or not self._pendingPatch
            or not self._lastRemoteConfig
        ):
            return None
        self._debounceTimer.stop()
        sentPatch = dict(self._pendingPatch)
        self._pendingPatch.clear()
        self._sentPatch = sentPatch
        merged = self._buildMergedConfig(sentPatch)
        expectedRev = self._configRevision
        cmd, data = cmdSaveConfig(expectedRev, merged)
        future = self._ipc.request(cmd, data)
        self._saveFuture = future

        def onDone(f: concurrent.futures.Future[Any]) -> None:
            if isValid(self):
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
        if self._isClosed or sentPatch is not self._sentPatch:
            return
        self._saveFuture = None
        self._sentPatch = {}
        hasPeerEdit = any(field in sentPatch for field in _PEER_FIELDS)
        exc = concurrent.futures.CancelledError() if future.cancelled() else future.exception()
        if exc is None and hasPeerEdit:
            result = future.result()
            if not isinstance(result, dict) or result.get("type") != "Ack":
                exc = RuntimeError("Unexpected SaveConfig response")
        if exc is None:
            if self._configRevision == expectedRev:
                self._lastRemoteConfig = merged
                if hasPeerEdit:
                    self._configRevision = expectedRev + 1
            if hasPeerEdit:
                self._restorePeerSwitches()
            if self._pendingPatch:
                self._debounceTimer.start()
            return

        if isinstance(exc, IpcCommandError) and exc.code == "config_conflict":
            if self._configRevision > expectedRev:
                self._pendingPatch = {**sentPatch, **self._pendingPatch}
                self._debounceTimer.start()
            else:
                # Keep rejected edits separate until the fresh snapshot arrives.
                self._sentPatch = sentPatch
                self._requestSnapshot()
            return

        if hasPeerEdit:
            if not isinstance(exc, IpcCommandError) and self._configRevision == expectedRev:
                # A transport failure can leave the commit outcome unknown.
                self._hasPeerSnapshot = False
                if not isinstance(exc, ConnectionError):
                    self._requestSnapshot()
            self._restorePeerSwitches()
        if self._pendingPatch:
            self._debounceTimer.start()
        logger.warning("Failed to save config to daemon: {}", exc)
        self.saveFailed.emit(exc)

    def _requestSnapshot(self) -> None:
        self._hasPeerSnapshot = False
        self._allowedPeers = frozenset()
        cmd, data = cmdGetState()
        self._resyncFuture = self._ipc.request(cmd, data)
        self._resyncFuture.add_done_callback(self._queueResyncFinished)

    def _queueResyncFinished(self, future: concurrent.futures.Future[Any]) -> None:
        if isValid(self):
            QTimer.singleShot(0, self, lambda: self._onResyncFinished(future))

    def _onResyncFinished(self, future: concurrent.futures.Future[Any]) -> None:
        if self._isClosed or future is not self._resyncFuture:
            return
        try:
            result = future.result()
            state = result.get("data") if isinstance(result, dict) and result.get("type") == "State" else None
            if not isinstance(state, dict):
                raise RuntimeError("Unexpected GetState response")
            config, revision = state.get("config"), state.get("configRevision")
            if not isinstance(config, dict) or type(revision) is not int or revision < self._configRevision:
                raise RuntimeError("Invalid config snapshot")
        except Exception as exc:
            self._resyncFuture = None
            self._sentPatch = {}
            self._restorePeerSwitches()
            if self._pendingPatch:
                self._debounceTimer.start()
            self.saveFailed.emit(exc)
            return
        self._requeueAfterSnapshot()
        self.applyRemote(config, revision)

    def _requeueAfterSnapshot(self) -> None:
        self._pendingPatch = {**self._sentPatch, **self._pendingPatch}
        self._sentPatch = {}
        self._resyncFuture = None

    def flush(self) -> concurrent.futures.Future[Any] | None:
        self._debounceTimer.stop()
        return self._saveFuture or self._resyncFuture or self._flushPending()

    def setHfToken(self, token: str | None) -> concurrent.futures.Future[Any]:
        normalized = (token.strip() or None) if isinstance(token, str) else None
        cmd, data = cmdSetHfToken(normalized)
        return self._ipc.request(cmd, data)
