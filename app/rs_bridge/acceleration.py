from __future__ import annotations

import concurrent.futures
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlparse

from PySide6.QtCore import QUrl
from PySide6.QtWidgets import QWidget
from qfluentwidgets import (
    ComboBox,
    FluentIcon,
    HyperlinkButton,
    InfoBar,
    InfoBarPosition,
    LineEdit,
    PasswordLineEdit,
    PrimaryPushButton,
    SettingCard,
    SwitchSettingCard,
    ToolButton,
    ToolTipFilter,
)
from shiboken6 import isValid

from app.config.cfg import cfg
from app.rs_bridge.ipc import DaemonIpcClient, IpcCommandError
from app.rs_bridge.protocol import cmdProbeMirrors
from app.view.components.setting_card_group import CollapsibleSettingCardGroup

AUTO_SITE_KEY = "__auto__"
CUSTOM_SITE_KEY = "__custom__"
HF_DEFAULT_MIRROR = "https://hf-mirror.com"
HF_TOKEN_URL = "https://huggingface.co/settings/tokens"


@dataclass
class RsVirtualPack:
    packId: str
    config: Any = None
    capturedLinks: str = ""
    proxySchemes: frozenset[str] | None = None

    def fileTypes(self) -> list:
        return []

    def uriSchemes(self) -> list:
        return []


def _formatLatency(entry: dict[str, Any] | None) -> str:
    if entry is None:
        return ""
    if not entry.get("ok"):
        return "不可用"
    ms = entry.get("latencyMs")
    return f"{int(ms)} ms" if ms is not None else "可用"


class _GitHubSiteCard(SettingCard):
    def __init__(self, ghConfig: RsGithubConfig, parent: QWidget | None = None) -> None:
        super().__init__(
            FluentIcon.GLOBE,
            self.tr("代理站"),
            self.tr("选择 GitHub 反向代理站，延迟由 Rust 后端探测"),
            parent,
        )
        self._ghConfig = ghConfig
        self._results: dict[str, dict[str, Any]] = {}
        self._probing = False

        self.comboBox = ComboBox(self)
        self.comboBox.setMinimumWidth(260)
        self.customSiteEdit = LineEdit(self)
        self.customSiteEdit.setPlaceholderText("https://example.com/{url}")
        self.customSiteEdit.setClearButtonEnabled(True)
        self.customSiteEdit.setMinimumWidth(220)
        self.refreshButton = ToolButton(FluentIcon.SYNC, self)
        self.refreshButton.setToolTip(self.tr("刷新延迟"))
        self.refreshButton.installEventFilter(ToolTipFilter(self.refreshButton))

        self.hBoxLayout.addWidget(self.comboBox)
        self.hBoxLayout.addSpacing(8)
        self.hBoxLayout.addWidget(self.customSiteEdit)
        self.hBoxLayout.addSpacing(8)
        self.hBoxLayout.addWidget(self.refreshButton)
        self.hBoxLayout.addSpacing(16)

        self._options: list[str] = []
        self._rebuildOptions()

        self.comboBox.currentIndexChanged.connect(self._onSitePicked)
        self.customSiteEdit.editingFinished.connect(self._onCustomEdited)
        self.refreshButton.clicked.connect(self.refreshLatencies)
        cfg.githubSite.valueChanged.connect(self._syncSelection)
        cfg.githubCustomSite.valueChanged.connect(self._syncCustomText)

    def _rebuildOptions(self) -> None:
        self._options = [AUTO_SITE_KEY, *self._ghConfig.sites, CUSTOM_SITE_KEY]
        self.comboBox.blockSignals(True)
        self.comboBox.clear()
        self.comboBox.addItem(self.tr("自动"))
        for site in self._ghConfig.sites:
            self.comboBox.addItem(urlparse(site).netloc or site.rstrip("/"))
        self.comboBox.addItem(self.tr("自定义"))
        self.comboBox.blockSignals(False)
        self._syncSelection(cfg.githubSite.value)
        self._syncCustomText(cfg.githubCustomSite.value)

    def _syncSelection(self, value: str) -> None:
        if not isValid(self):
            return
        idx = self._options.index(value) if value in self._options else 0
        self.comboBox.blockSignals(True)
        self.comboBox.setCurrentIndex(idx)
        self.comboBox.blockSignals(False)
        self.customSiteEdit.setVisible(self._options[idx] == CUSTOM_SITE_KEY)

    def _syncCustomText(self, value: str) -> None:
        if not isValid(self):
            return
        if self.customSiteEdit.text() != value:
            self.customSiteEdit.setText(value)

    def _onSitePicked(self, index: int) -> None:
        if index < 0 or index >= len(self._options):
            return
        selected = self._options[index]
        cfg.set(cfg.githubSite, selected)
        self.customSiteEdit.setVisible(selected == CUSTOM_SITE_KEY)

    def _onCustomEdited(self) -> None:
        cfg.set(cfg.githubCustomSite, self.customSiteEdit.text().strip())

    def _refreshLabels(self) -> None:
        for idx, site in enumerate(self._ghConfig.sites, start=1):
            base = urlparse(site).netloc or site.rstrip("/")
            tag = _formatLatency(self._results.get(site))
            self.comboBox.setItemText(idx, f"{base} ({tag})" if tag else base)
        custom = cfg.githubCustomSite.value.strip()
        tag = _formatLatency(self._results.get(custom)) if custom else ""
        self.comboBox.setItemText(
            len(self._options) - 1,
            f"{self.tr('自定义')} ({tag})" if tag else self.tr("自定义"),
        )

    def refreshLatencies(self) -> None:
        if self._probing:
            return
        self._probing = True
        self._results.clear()
        self._refreshLabels()
        self.refreshButton.setEnabled(False)
        self._ghConfig.probeMirrors(self._onProbeDone, self._onProbeError)

    def _onProbeDone(self, results: list[dict[str, Any]]) -> None:
        if not isValid(self):
            return
        self._probing = False
        self.refreshButton.setEnabled(True)
        self._results = {str(r.get("site") or ""): r for r in results}
        self._refreshLabels()

    def _onProbeError(self, error: BaseException) -> None:
        if not isValid(self):
            return
        self._probing = False
        self.refreshButton.setEnabled(True)
        InfoBar.error(
            self.tr("探测失败"),
            str(error),
            duration=3000,
            position=InfoBarPosition.BOTTOM_RIGHT,
            parent=self.window(),
        )


class RsGithubConfig:
    def __init__(self, ipc: DaemonIpcClient, coroutineRunner) -> None:
        self._ipc = ipc
        self._runner = coroutineRunner
        self._sites: list[str] = []

    @property
    def sites(self) -> list[str]:
        return list(self._sites)

    def setSites(self, sites: list[str]) -> None:
        self._sites = [str(s) for s in sites if s]

    def probeMirrors(self, onDone, onError) -> None:
        cmd, data = cmdProbeMirrors("github")
        future = self._ipc.request(cmd, data, timeoutMs=30000)

        def finished(f: concurrent.futures.Future[Any]) -> None:
            exc = f.exception()
            if exc is not None:
                self._runner.post(onError, exc)
                return
            payload = (f.result() or {}).get("data") or {}
            self._runner.post(onDone, list(payload.get("results") or []))

        future.add_done_callback(finished)

    def settingGroups(self, parent: QWidget) -> list[CollapsibleSettingCardGroup]:
        group = CollapsibleSettingCardGroup("GitHub 加速", "github_pack", parent)
        group.addSettingCards([
            SwitchSettingCard(
                FluentIcon.SPEED_HIGH,
                "启用 GitHub 下载加速",
                "自动通过代理站加速 GitHub Releases、源码与文件下载",
                cfg.githubEnabled,
            ),
            _GitHubSiteCard(self, group),
        ])
        return [group]


class _HuggingFaceMirrorCard(SettingCard):
    def __init__(self, hfConfig: RsHuggingFaceConfig, parent: QWidget | None = None) -> None:
        super().__init__(
            FluentIcon.GLOBE,
            self.tr("镜像站"),
            self.tr("选择 HuggingFace 镜像站，延迟由 Rust 后端探测"),
            parent,
        )
        self._hfConfig = hfConfig
        self._options = [HF_DEFAULT_MIRROR, CUSTOM_SITE_KEY]
        self._results: dict[str, dict[str, Any]] = {}
        self._probing = False

        self.comboBox = ComboBox(self)
        self.comboBox.setMinimumWidth(240)
        self.comboBox.addItem("hf-mirror.com")
        self.comboBox.addItem(self.tr("自定义"))

        self.customMirrorEdit = LineEdit(self)
        self.customMirrorEdit.setPlaceholderText("https://example.com")
        self.customMirrorEdit.setClearButtonEnabled(True)
        self.customMirrorEdit.setMinimumWidth(220)

        self.refreshButton = ToolButton(FluentIcon.SYNC, self)
        self.refreshButton.setToolTip(self.tr("刷新延迟"))
        self.refreshButton.installEventFilter(ToolTipFilter(self.refreshButton))

        self.hBoxLayout.addWidget(self.comboBox)
        self.hBoxLayout.addSpacing(8)
        self.hBoxLayout.addWidget(self.customMirrorEdit)
        self.hBoxLayout.addSpacing(8)
        self.hBoxLayout.addWidget(self.refreshButton)
        self.hBoxLayout.addSpacing(16)

        self._syncSelection(cfg.hfMirror.value, cfg.hfCustomMirror.value)
        self.comboBox.currentIndexChanged.connect(self._onPicked)
        self.customMirrorEdit.editingFinished.connect(self._onCustomEdited)
        self.refreshButton.clicked.connect(self.refreshLatencies)
        cfg.hfMirror.valueChanged.connect(lambda v: self._syncSelection(v, cfg.hfCustomMirror.value))
        cfg.hfCustomMirror.valueChanged.connect(lambda v: self._syncSelection(cfg.hfMirror.value, v))

    def _syncSelection(self, mirror: str, customMirror: str) -> None:
        if not isValid(self):
            return
        isCustom = bool(customMirror) or mirror == CUSTOM_SITE_KEY
        self.comboBox.blockSignals(True)
        self.comboBox.setCurrentIndex(1 if isCustom else 0)
        self.comboBox.blockSignals(False)
        self.customMirrorEdit.setVisible(isCustom)
        if self.customMirrorEdit.text() != customMirror:
            self.customMirrorEdit.setText(customMirror)

    def _onPicked(self, index: int) -> None:
        if index == 0:
            cfg.set(cfg.hfMirror, HF_DEFAULT_MIRROR)
            cfg.set(cfg.hfCustomMirror, "")
            self.customMirrorEdit.setVisible(False)
        else:
            self.customMirrorEdit.setVisible(True)
            cfg.set(cfg.hfMirror, HF_DEFAULT_MIRROR)
            cfg.set(cfg.hfCustomMirror, self.customMirrorEdit.text().strip())

    def _onCustomEdited(self) -> None:
        cfg.set(cfg.hfCustomMirror, self.customMirrorEdit.text().strip())

    def _refreshLabels(self) -> None:
        tag = _formatLatency(self._results.get(HF_DEFAULT_MIRROR))
        self.comboBox.setItemText(0, f"hf-mirror.com ({tag})" if tag else "hf-mirror.com")
        custom = cfg.hfCustomMirror.value.strip()
        ctag = _formatLatency(self._results.get(custom)) if custom else ""
        self.comboBox.setItemText(1, f"{self.tr('自定义')} ({ctag})" if ctag else self.tr("自定义"))

    def refreshLatencies(self) -> None:
        if self._probing:
            return
        self._probing = True
        self._results.clear()
        self._refreshLabels()
        self.refreshButton.setEnabled(False)
        self._hfConfig.probeMirrors(self._onProbeDone, self._onProbeError)

    def _onProbeDone(self, results: list[dict[str, Any]]) -> None:
        if not isValid(self):
            return
        self._probing = False
        self.refreshButton.setEnabled(True)
        self._results = {str(r.get("site") or ""): r for r in results}
        self._refreshLabels()

    def _onProbeError(self, error: BaseException) -> None:
        if not isValid(self):
            return
        self._probing = False
        self.refreshButton.setEnabled(True)
        InfoBar.error(
            self.tr("探测失败"),
            str(error),
            duration=3000,
            position=InfoBarPosition.BOTTOM_RIGHT,
            parent=self.window(),
        )


class _HuggingFaceTokenCard(SettingCard):
    def __init__(self, hfConfig: RsHuggingFaceConfig, parent: QWidget | None = None) -> None:
        super().__init__(
            FluentIcon.FINGERPRINT,
            self.tr("Access Token"),
            self.tr("令牌仅通过 IPC 发送并由 Rust 使用 DPAPI 加密保存"),
            parent,
        )
        self._hfConfig = hfConfig
        self.tokenEdit = PasswordLineEdit(self)
        self.tokenEdit.setMinimumWidth(220)
        self.saveButton = PrimaryPushButton(self.tr("保存"), self)
        self.clearButton = ToolButton(FluentIcon.DELETE, self)
        self.clearButton.setToolTip(self.tr("清除已保存令牌"))
        self.clearButton.installEventFilter(ToolTipFilter(self.clearButton))
        self.openTokenPageButton = HyperlinkButton(self)
        self.openTokenPageButton.setText(self.tr("获取 Token"))
        self.openTokenPageButton.setUrl(QUrl(HF_TOKEN_URL))

        self.hBoxLayout.addWidget(self.tokenEdit)
        self.hBoxLayout.addSpacing(8)
        self.hBoxLayout.addWidget(self.saveButton)
        self.hBoxLayout.addSpacing(4)
        self.hBoxLayout.addWidget(self.clearButton)
        self.hBoxLayout.addSpacing(8)
        self.hBoxLayout.addWidget(self.openTokenPageButton)
        self.hBoxLayout.addSpacing(16)

        self._updateTokenState(self._hfConfig.hasToken)
        self._hfConfig.onHasTokenChanged(self._updateTokenState, owner=self)
        self.saveButton.clicked.connect(self._onSaveClicked)
        self.clearButton.clicked.connect(self._onClearClicked)

    def _updateTokenState(self, hasToken: bool) -> None:
        if not isValid(self):
            return
        self.tokenEdit.setPlaceholderText(self.tr("已保存（输入新令牌可覆盖）") if hasToken else "hf_xxxxxxxxxxxx")
        self.clearButton.setEnabled(hasToken)

    def _onSaveClicked(self) -> None:
        token = self.tokenEdit.text().strip()
        if not token:
            return
        # Clear widget immediately so the secret never lingers in memory.
        self.tokenEdit.clear()
        self._hfConfig.setToken(token, self._onDone, self._onError)

    def _onClearClicked(self) -> None:
        self.tokenEdit.clear()
        self._hfConfig.setToken(None, self._onDone, self._onError)

    def _onDone(self, _res: Any) -> None:
        if not isValid(self):
            return
        InfoBar.success(
            self.tr("令牌已更新"),
            "",
            duration=2000,
            position=InfoBarPosition.BOTTOM_RIGHT,
            parent=self.window(),
        )

    def _onError(self, error: BaseException) -> None:
        if not isValid(self):
            return
        msg = error.message if isinstance(error, IpcCommandError) else str(error)
        InfoBar.error(
            self.tr("更新令牌失败"),
            msg,
            duration=3000,
            position=InfoBarPosition.BOTTOM_RIGHT,
            parent=self.window(),
        )


class RsHuggingFaceConfig:
    def __init__(self, ipc: DaemonIpcClient, coroutineRunner, configBridge) -> None:
        self._ipc = ipc
        self._runner = coroutineRunner
        self._configBridge = configBridge

    @property
    def hasToken(self) -> bool:
        return bool(self._configBridge.hfHasToken)

    def onHasTokenChanged(self, slot, owner=None) -> None:
        self._configBridge.hfHasTokenChanged.connect(slot, owner=owner)

    def setToken(self, token: str | None, onDone, onError) -> None:
        future = self._configBridge.setHfToken(token)

        def finished(f: concurrent.futures.Future[Any]) -> None:
            exc = f.exception()
            if exc is not None:
                self._runner.post(onError, exc)
            else:
                self._runner.post(onDone, f.result())

        future.add_done_callback(finished)

    def probeMirrors(self, onDone, onError) -> None:
        cmd, data = cmdProbeMirrors("hugging_face")
        future = self._ipc.request(cmd, data, timeoutMs=30000)

        def finished(f: concurrent.futures.Future[Any]) -> None:
            exc = f.exception()
            if exc is not None:
                self._runner.post(onError, exc)
                return
            payload = (f.result() or {}).get("data") or {}
            self._runner.post(onDone, list(payload.get("results") or []))

        future.add_done_callback(finished)

    def settingGroups(self, parent: QWidget) -> list[CollapsibleSettingCardGroup]:
        group = CollapsibleSettingCardGroup("HuggingFace 加速", "huggingface_pack", parent)
        group.addSettingCards([
            SwitchSettingCard(
                FluentIcon.SPEED_HIGH,
                "启用 HuggingFace 下载加速",
                "使用镜像站加速模型与数据集下载",
                cfg.hfEnabled,
            ),
            _HuggingFaceMirrorCard(self, group),
            _HuggingFaceTokenCard(self, group),
            SwitchSettingCard(
                FluentIcon.VPN,
                "允许向镜像站发送令牌",
                "仅在你完全信任所选镜像站时开启",
                cfg.hfAllowTokenOnMirror,
            ),
        ])
        return [group]
