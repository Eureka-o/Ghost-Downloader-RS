from __future__ import annotations

import json
import os
import sys
from enum import Enum
from pathlib import Path
from re import compile
from urllib.parse import urlsplit

from app.config.serializers import PathSerializer
from app.config.paths import APP_DATA_DIR, DOWNLOAD_DIR
from app.i18n import N
from qfluentwidgets import (
    QConfig,
    ConfigItem,
    OptionsConfigItem,
    BoolValidator,
    OptionsValidator,
    RangeConfigItem,
    RangeValidator,
    ConfigValidator,
    ConfigSerializer,
    EnumSerializer,
    Theme,
)

from app.platform.android import IS_ANDROID
from app.platform.proxy import loadSystemProxies

BASE_HEADERS = {
    "accept-encoding": "deflate, br, gzip",
    "accept-language": "zh-CN,zh;q=0.9",
    "cookie": "down_ip=1",
    "sec-fetch-dest": "document",
    "sec-fetch-mode": "navigate",
    "sec-fetch-site": "none",
    "sec-fetch-user": "?1",
    "upgrade-insecure-requests": "1",
}

class CloseMode(Enum):
    ASK = "Ask"
    BACKGROUND = "Background"
    QUIT = "Quit"


class NoticeStyle(Enum):
    POPUP = "Popup"
    SYSTEM = "System"
    OFF = "Off"


class TaskPopupPlace(Enum):
    OFF = "Off"
    CORNER = "Corner"
    TASKBAR = "Taskbar"


def canShowPopup() -> bool:
    # Wayland 不许客户端定位窗口；XWayland 在鼠标移到 Wayland 原生窗口时不发离开事件，Popup 会一直不关
    return (sys.platform != "darwin" and os.environ.get("XDG_SESSION_TYPE") != "wayland"
            and not os.environ.get("WAYLAND_DISPLAY"))


class ProxyValidator(ConfigValidator):
    PATTERN = compile(
        r"^"
        r"(?P<protocol>http|https|socks4|socks5|socks5h)://"
        r"(?:(?P<user>\w+):(?P<password>[\w!@#$%^&*()]+)@)?"
        r"(?:"
        r"(?P<ip>(?:(?:25[0-5]|2[0-4]\d|[01]?\d\d?)\.){3}(?:25[0-5]|2[0-4]\d|[01]?\d\d?))|"
        r"(?P<domain>(?:[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?\.)+[a-zA-Z]{2,6})"
        r")"
        r":(?P<port>\d{1,5})"
        r"$"
    )

    def validate(self, value: str) -> bool:
        if value in {"Auto", "Off"}:
            return True
        matched = self.PATTERN.match(value)
        return matched is not None and 1 <= int(matched["port"]) <= 65535

    def correct(self, value) -> str:
        return value if self.validate(value) else "Auto"


class RecentCustomProxyValidator(ProxyValidator):
    def validate(self, value: str) -> bool:
        return value == "" or (value not in {"Auto", "Off"} and super().validate(value))

    def correct(self, value) -> str:
        return value if self.validate(value) else ""


class GeometrySerializer(ConfigSerializer):
    def serialize(self, value: tuple[int, int, int, int]) -> str:
        return ",".join(map(str, value))

    def deserialize(self, value: str) -> tuple[int, int, int, int]:
        try:
            x, y, w, h = map(int, value.split(","))
            return (x, y, w, h)
        except (ValueError, TypeError):
            return (0, 0, 0, 0)


class LanguageConfigItem(ConfigItem):
    # 语言列表要等 resources.rcc 注册后才读得到，加载配置时无法校验
    @property
    def options(self) -> list[str]:
        from app.i18n import loadLanguages
        return ["Auto", *loadLanguages()]


class ThemeSerializer(ConfigSerializer):
    def serialize(self, theme: Theme) -> str:
        return theme.value

    def deserialize(self, value: str) -> Theme:
        try:
            return Theme(value)
        except ValueError:
            return Theme.AUTO


class StringListValidator(ConfigValidator):
    def validate(self, value) -> bool:
        return isinstance(value, list) and all(isinstance(i, str) for i in value)

    def correct(self, value) -> list:
        if not isinstance(value, list):
            return []
        return [i for i in value if isinstance(i, str)]


class CategoryListValidator(ConfigValidator):
    def validate(self, value) -> bool:
        if not isinstance(value, list):
            return False
        return all(
            isinstance(item, dict) and isinstance(item.get("name"), str)
            for item in value
        )

    def correct(self, value) -> list:
        return value if self.validate(value) else []


class JsonConfigSerializer(ConfigSerializer):
    def __init__(self, expected: type, fallback):
        self._expected = expected
        self._fallback = fallback

    def serialize(self, value) -> str:
        return json.dumps(value, ensure_ascii=False)

    def deserialize(self, value: str):
        try:
            result = json.loads(value)
            return result if isinstance(result, self._expected) else self._fallback()
        except (ValueError, TypeError):
            return self._fallback()


class ClientProfileValidator(ConfigValidator):
    def validate(self, value) -> bool:
        return isinstance(value, str) and bool(value)

    def correct(self, value) -> str:
        return value if self.validate(value) else "auto"


class IdentityPresetListValidator(ConfigValidator):
    REQUIRED_KEYS = {"name", "clientProfile", "userAgent", "hosts"}

    def _isValidPreset(self, item) -> bool:
        return (
            isinstance(item, dict)
            and self.REQUIRED_KEYS <= item.keys()
            and isinstance(item["name"], str)
            and isinstance(item["clientProfile"], str)
            and isinstance(item["userAgent"], str)
            and isinstance(item["hosts"], list)
            and all(isinstance(h, str) for h in item["hosts"])
        )

    def validate(self, value) -> bool:
        return isinstance(value, list) and all(self._isValidPreset(item) for item in value)

    def correct(self, value) -> list:
        if not isinstance(value, list):
            return []
        return [item for item in value if self._isValidPreset(item)]


class HeadersValidator(ConfigValidator):
    def validate(self, value) -> bool:
        return isinstance(value, dict) and all(
            isinstance(k, str) and isinstance(v, str) for k, v in value.items()
        )

    def correct(self, value) -> dict:
        return value if self.validate(value) else dict(BASE_HEADERS)


class HeadersPresetListValidator(ConfigValidator):
    def _isValid(self, item) -> bool:
        return (
            isinstance(item, dict)
            and {"name", "headers"} <= item.keys()
            and isinstance(item["name"], str)
            and HeadersValidator().validate(item["headers"])
        )

    def validate(self, value) -> bool:
        return isinstance(value, list) and bool(value) and all(map(self._isValid, value))

    def correct(self, value) -> list:
        presets = [i for i in value if self._isValid(i)] if isinstance(value, list) else []
        return presets or [{"name": N("Presets", "默认"), "headers": dict(BASE_HEADERS)}]


class Config(QConfig):

    # 覆盖 QConfig.themeMode，让 QConfig.load() 自动用正确的 key 和 default
    themeMode = OptionsConfigItem(
        "Personalization", "ThemeMode", Theme.AUTO,
        OptionsValidator(Theme), ThemeSerializer(),
    )

    # 下载
    downloadFolder = ConfigItem(
        "GeneralDownload", "DownloadFolder",
        "/storage/emulated/0/Download" if IS_ANDROID else str(DOWNLOAD_DIR),
        serializer=PathSerializer(APP_DATA_DIR),
    )
    recentFolders = ConfigItem(
        "GeneralDownload", "RecentFolders", [], StringListValidator(), PathSerializer(APP_DATA_DIR),
    )
    shouldUseLastFolder = ConfigItem("GeneralDownload", "UseLastFolder", False, BoolValidator())
    lastOutputFolder = ConfigItem(
        "GeneralDownload", "LastOutputFolder", "", serializer=PathSerializer(APP_DATA_DIR),
    )
    maxTaskNum = RangeConfigItem("GeneralDownload", "MaxTaskNum", 3, RangeValidator(1, 16))
    nameConflict = OptionsConfigItem(
        "GeneralDownload", "NameConflict", "keepBoth", OptionsValidator(["keepBoth", "overwrite", "ask"])
    )
    shouldRemoveMissingTasks = ConfigItem("GeneralDownload", "RemoveMissingTasks", False, BoolValidator())
    isSpeedLimitEnabled = ConfigItem("GeneralDownload", "isSpeedLimitEnabled", False, BoolValidator())
    speedLimitation = RangeConfigItem(
        "GeneralDownload", "SpeedLimitation", 4194304, RangeValidator(1024, 104857600)
    )
    shouldVerifySsl = ConfigItem("GeneralDownload", "shouldVerifySsl", False, BoolValidator(), restart=True)
    proxyServer = ConfigItem("GeneralDownload", "ProxyServer", "Auto", ProxyValidator())
    recentCustomProxy = ConfigItem("GeneralDownload", "RecentCustomProxy", "", RecentCustomProxyValidator())
    preBlockNum = RangeConfigItem("GeneralDownload", "PreBlockNum", 8, RangeValidator(1, 32))
    autoSpeedUp = ConfigItem("GeneralDownload", "AutoSpeedUp", True, BoolValidator())
    shouldPreserveLastModified = ConfigItem("GeneralDownload", "PreserveLastModified", False, BoolValidator())
    shouldDeleteFilesOnRemove = ConfigItem("GeneralDownload", "DeleteFilesOnRemove", False, BoolValidator())
    maxReassignSize = RangeConfigItem(
        "GeneralDownload", "MaxReassignSize", 512, RangeValidator(64, 102400)
    )

    # 分类
    isCategoryEnabled = ConfigItem("Category", "EnableCategory", False, BoolValidator())
    categoryRules = ConfigItem(
        "Category", "CategoryRules", [],
        CategoryListValidator(), JsonConfigSerializer(list, list),
    )

    # 浏览器扩展
    isBrowserExtensionEnabled = ConfigItem("Browser", "EnableBrowserExtension", True, BoolValidator())
    browserExtensionPairToken = ConfigItem("Browser", "BrowserExtensionPairToken", "")
    shouldAutoSelectBrowserPort = ConfigItem("Browser", "AutoSelectPort", True, BoolValidator())
    browserExtensionPort = RangeConfigItem("Browser", "Port", 14370, RangeValidator(1024, 65535))
    shouldDraftTakenDownload = OptionsConfigItem(
        "Browser", "EnableRaiseWindowWhenReceiveMsg", True, OptionsValidator([False, True])
    )
    isUrlSchemeRegistered = ConfigItem("Browser", "UrlSchemeRegistered", True, BoolValidator())

    # Aria2 RPC 兼容
    isAria2RpcEnabled = ConfigItem("Aria2Rpc", "Enabled", False, BoolValidator())
    aria2RpcPort = RangeConfigItem("Aria2Rpc", "Port", 16800, RangeValidator(1024, 65535))
    aria2RpcToken = ConfigItem("Aria2Rpc", "Token", "")
    aria2RpcEmulateFingerprint = ConfigItem("Aria2Rpc", "EmulateFingerprint", False, BoolValidator())

    # 个性化
    if sys.platform == "win32":
        from app.platform.windows import isWin10
        backgroundEffect = OptionsConfigItem(
            "Personalization", "BackgroundEffect",
            "None" if isWin10() else "Mica",
            OptionsValidator(["Acrylic", "Mica", "MicaAlt", "Aero", "None"]),
        )
    elif sys.platform == "darwin":
        backgroundEffect = OptionsConfigItem(
            "Personalization", "BackgroundEffect",
            "Acrylic",
            OptionsValidator(["Acrylic", "None"]),
        )
    dpiScale = RangeConfigItem("Personalization", "DpiScale", 0, RangeValidator(0, 5), restart=True)
    if sys.platform == "darwin":
        shouldShowDockIcon = ConfigItem("Personalization", "ShowDockIcon", True, BoolValidator())
        shouldShowDockSpeed = ConfigItem("Personalization", "ShowDockSpeed", True, BoolValidator())
        shouldShowMenuBarSpeed = ConfigItem("Personalization", "ShowMenuBarSpeed", True, BoolValidator())
    else:
        shouldShowTrayIcon = ConfigItem("Personalization", "ShowTrayIcon", True, BoolValidator())
    showMarketInNav = ConfigItem("Market", "ShowInNav", True, BoolValidator())
    language = LanguageConfigItem("Personalization", "Language", "Auto", restart=True)

    # 软件
    shouldCheckUpdateAtStartup = ConfigItem("Software", "CheckUpdateAtStartUp", False, BoolValidator())
    shouldRunAtLogin = ConfigItem("Software", "AutoRun", False, BoolValidator())
    shouldAutoExitIdle = ConfigItem("Software", "AutoExitIdle", True, BoolValidator())
    idleExitSecs = RangeConfigItem("Software", "IdleExitSecs", 15, RangeValidator(1, 3600))
    closeMode = OptionsConfigItem(
        "Software", "CloseMode", CloseMode.ASK,
        OptionsValidator(CloseMode), EnumSerializer(CloseMode),
    )
    isClipboardListenerEnabled = ConfigItem("Software", "ClipboardListener", True, BoolValidator())
    isClipboardRequestEnabled = ConfigItem("Software", "ClipboardRequest", False, BoolValidator())
    noticeStyle = OptionsConfigItem(
        "Notice", "Style", NoticeStyle.POPUP if canShowPopup() else NoticeStyle.SYSTEM,
        OptionsValidator([s for s in NoticeStyle if s != NoticeStyle.POPUP or canShowPopup()]),
        EnumSerializer(NoticeStyle),
    )
    isNoticeSoundEnabled = ConfigItem("Notice", "SoundEnabled", True, BoolValidator())
    taskPopupPlace = OptionsConfigItem(
        "Notice", "TaskPopupPlace", TaskPopupPlace.TASKBAR,
        OptionsValidator(TaskPopupPlace), EnumSerializer(TaskPopupPlace),
    )
    clipboardIgnoredPacks = ConfigItem("Software", "ClipboardIgnoredPacks", [], StringListValidator())
    geometry = ConfigItem(
        "Software", "Geometry", (0, 0, 0, 0), serializer=GeometrySerializer(),
    )

    # OOBE
    hasCompletedOobe = ConfigItem("Software", "HasCompletedOobe", True, BoolValidator())

    # Ghost-Downloader-RS bridge items (memory-only; daemon owns persistence)
    torrentEnabled = ConfigItem("PeerDownloads", "TorrentEnabled", False, BoolValidator())
    ed2kEnabled = ConfigItem("PeerDownloads", "Ed2kEnabled", False, BoolValidator())
    ed2kAllowUpload = ConfigItem("PeerDownloads", "Ed2kAllowUpload", False, BoolValidator())
    ed2kAllowIncoming = ConfigItem("PeerDownloads", "Ed2kAllowIncoming", False, BoolValidator())
    maxWorkers = RangeConfigItem("GeneralDownload", "MaxWorkers", 16, RangeValidator(1, 64))
    maxGlobalWorkers = RangeConfigItem("GeneralDownload", "MaxGlobalWorkers", 32, RangeValidator(1, 128))
    githubEnabled = ConfigItem("GitHub", "Enabled", True, BoolValidator())
    githubSite = ConfigItem("GitHub", "SelectedSite", "__auto__")
    githubCustomSite = ConfigItem("GitHub", "CustomSite", "")
    hfEnabled = ConfigItem("HuggingFace", "Enabled", True, BoolValidator())
    hfMirror = ConfigItem("HuggingFace", "Mirror", "https://hf-mirror.com")
    hfCustomMirror = ConfigItem("HuggingFace", "CustomMirror", "")
    hfAllowTokenOnMirror = ConfigItem("HuggingFace", "AllowTokenOnMirror", False, BoolValidator())

    # UI 状态
    expandedSettingGroups = ConfigItem("UI", "ExpandedSettingGroups", [], StringListValidator())
    settingGroupOrder = ConfigItem("UI", "SettingGroupOrder", [], StringListValidator())
    isDraftPinned = ConfigItem("UI", "DraftPinned", False, BoolValidator())

    # 网络
    clientProfile = ConfigItem("Network", "ClientProfile", "auto", ClientProfileValidator())
    shouldUseSystemDns = ConfigItem("Network", "ShouldUseSystemDns", True, BoolValidator())
    headersPresets = ConfigItem(
        "Network", "HeadersPresets", [],
        HeadersPresetListValidator(), JsonConfigSerializer(list, list),
    )
    currentHeadersPreset = RangeConfigItem(
        "Network", "CurrentHeadersPreset", 0, RangeValidator(0, 99)
    )
    identityPresets = ConfigItem(
        "Network", "IdentityPresets",
        [{"name": N("Presets", "百度网盘客户端"), "clientProfile": "raw",
          "userAgent": "pan.baidu.com", "hosts": ["*.pcs.baidu.com"],
          "isEnabled": True}],
        IdentityPresetListValidator(), JsonConfigSerializer(list, list),
    )

    _UI_ONLY_KEYS = frozenset({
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

    def save(self):
        # Persist only UI-local preferences so daemon-owned settings and secrets never touch UserConfig.json.
        raw = self.toDict()
        filtered: dict[str, dict] = {}
        for group, name in self._UI_ONLY_KEYS:
            section = raw.get(group)
            if isinstance(section, dict) and name in section:
                filtered.setdefault(group, {})[name] = section[name]
        path = Path(self.file)
        if not str(path) or str(path) == ".":
            return
        path.parent.mkdir(parents=True, exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            json.dump(filtered, f, ensure_ascii=False, indent=4)

    def set(self, item, value, save=True, copy=True):
        isDefaultChanged = item is self.downloadFolder and item.value != value
        super().set(item, value, save=save, copy=copy)
        if isDefaultChanged:
            super().set(self.lastOutputFolder, "", save=save)


cfg = Config()


def currentOutputFolder() -> Path:
    if cfg.shouldUseLastFolder.value and cfg.lastOutputFolder.value:
        return Path(cfg.lastOutputFolder.value)
    return Path(cfg.downloadFolder.value)


def saveLastOutputFolder(folder: Path) -> None:
    cfg.set(cfg.lastOutputFolder, str(folder))


def currentHeadersPresetIndex() -> int:
    return min(cfg.currentHeadersPreset.value, len(cfg.headersPresets.value) - 1)


def currentHeaders() -> dict:
    return dict(cfg.headersPresets.value[currentHeadersPresetIndex()]["headers"])


def proxy(schemes: frozenset[str] | None = None) -> str | None:
    value = cfg.proxyServer.value
    if value == "Off":
        return None
    candidates = loadSystemProxies() if value == "Auto" else ((value,) if value else ())
    if schemes is None:
        return candidates[0] if candidates else None
    return next((url for url in candidates if urlsplit(url).scheme in schemes), None)
