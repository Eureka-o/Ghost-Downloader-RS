from __future__ import annotations

from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING

from PySide6.QtCore import QCoreApplication, Qt, Slot
from PySide6.QtGui import QColor, QPainter
from PySide6.QtWidgets import QHBoxLayout, QVBoxLayout, QSizePolicy, QWidget
from qfluentwidgets import (
    Action, BodyLabel, CaptionLabel, FluentIcon, IconWidget, LineEdit, RoundMenu, Slider,
    isDarkTheme,
)

from app.config.cfg import cfg, currentHeaders, currentOutputFolder

if TYPE_CHECKING:
    from PySide6.QtGui import QPaintEvent

PROFILE_FAMILY_LABELS = {
    "chrome": "Chrome", "edge": "Edge",
    "firefox": "Firefox", "firefox-android": "Firefox Android", "opera": "Opera",
    "safari": "Safari", "safari-ios": "Safari iOS", "safari-ipad": "Safari iPad",
    "okhttp": "OkHttp",
}


def toProfileLabel(value: str) -> str:
    if value in {"", "auto"}:
        return QCoreApplication.translate("ClientProfileCard", "自动（匹配来源）")
    if value == "raw":
        return QCoreApplication.translate("ClientProfileCard", "不模拟（原样发送）")
    if value in PROFILE_FAMILY_LABELS:
        return QCoreApplication.translate("ClientProfileCard", "{0}（最新）").format(
            PROFILE_FAMILY_LABELS[value]
        )
    head = value.rstrip("0123456789_")
    version = value[len(head):].replace("_", ".")
    return f"{head} {version}" if version else value


def buildProfileMenu(parent: QWidget, onPick: Callable[[str], None], *, includeAuto: bool = True) -> RoundMenu:
    try:
        from app.client import profileFamilies, profileVersions
    except ImportError:
        def profileFamilies():
            return ()
        def profileVersions(_family):
            return ()

    menu = RoundMenu(parent=parent)

    if includeAuto:
        action = Action(FluentIcon.ROBOT, toProfileLabel("auto"), parent)
        action.triggered.connect(lambda checked=False: onPick("auto"))
        menu.addAction(action)
    else:
        action = Action(toProfileLabel(""), parent)
        action.triggered.connect(lambda checked=False: onPick(""))
        menu.addAction(action)

    rawAction = Action(FluentIcon.CANCEL, toProfileLabel("raw"), parent)
    rawAction.triggered.connect(lambda checked=False: onPick("raw"))
    menu.addAction(rawAction)

    menu.addSeparator()

    for family in profileFamilies():
        submenu = RoundMenu(PROFILE_FAMILY_LABELS.get(family, family), parent)
        latest = Action(toProfileLabel(family), parent)
        latest.triggered.connect(lambda checked=False, v=family: onPick(v))
        submenu.addAction(latest)
        submenu.addSeparator()
        for name in profileVersions(family):
            action = Action(toProfileLabel(name), parent)
            action.triggered.connect(lambda checked=False, v=name: onPick(v))
            submenu.addAction(action)
        menu.addMenu(submenu)

    return menu


class OptionCard(QWidget):

    def options(self) -> dict:
        return {}

    def reset(self) -> None:
        pass

    def paintEvent(self, event: QPaintEvent) -> None:
        painter = QPainter(self)
        painter.fillRect(0, 0, self.width(), 1, QColor(0, 0, 0, 96 if isDarkTheme() else 24))


class OutputFolderCard(OptionCard):

    def __init__(self, parent: QWidget | None = None, *, initial: Path | None = None) -> None:
        super().__init__(parent)
        from app.view.components.editors import FolderPicker

        self.setFixedHeight(50)
        self.iconWidget = IconWidget(FluentIcon.DOWNLOAD, self)
        self.iconWidget.setFixedSize(16, 16)
        self.titleLabel = BodyLabel(self.tr("选择下载路径"), self)
        self.folderPicker = FolderPicker(lambda: cfg.downloadFolder.value, self.tr("默认"), self)
        self.folderPicker.setPath(str(initial or currentOutputFolder()))

        self._initLayout()

    def _initLayout(self) -> None:
        layout = QHBoxLayout(self)
        layout.setContentsMargins(24, 5, 24, 5)
        layout.setSpacing(15)
        layout.addWidget(self.iconWidget)
        layout.addWidget(self.titleLabel)
        layout.addStretch(1)
        layout.addWidget(self.folderPicker, stretch=3)

    def options(self) -> dict[str, Path]:
        return {"outputFolder": Path(self.folderPicker.path())}

    def reset(self) -> None:
        self.folderPicker.setPath(str(currentOutputFolder()))


def recommendedSubworkerCount(
    fileSize: int,
    minSegmentBytes: int,
    maxWorkers: int,
    initialWorkers: int,
    autoSpeedUp: bool,
) -> int:
    maxWorkers = max(1, int(maxWorkers))
    initialWorkers = max(1, int(initialWorkers))
    if fileSize <= 0:
        return min(8, initialWorkers, maxWorkers) if autoSpeedUp else min(initialWorkers, maxWorkers)
    slots = max(1, int(fileSize) // max(1, int(minSegmentBytes)))
    cap = max(1, min(maxWorkers, slots))
    if not autoSpeedUp:
        return max(1, min(initialWorkers, cap))
    # Mirror Adaptive::new before the daemon applies its per-site history.
    width = 8 if slots >= 8 else 4 if slots >= 4 else 2
    return min(width, cap, initialWorkers)


class SubworkerCountCard(OptionCard):

    def __init__(self, parent: QWidget | None = None, *, initial: int = 0, isRemote: bool = False) -> None:
        super().__init__(parent)
        self._isRemote = isRemote
        self._fileSizeHint = 0
        self._userEdited = False
        self._updatingSlider = False
        self.setFixedHeight(56 if isRemote else 50)
        self.iconWidget = IconWidget(FluentIcon.CLOUD, self)
        self.iconWidget.setFixedSize(16, 16)
        self.titleLabel = BodyLabel(self.tr("预分配线程数"), self)
        self.slider = Slider(Qt.Orientation.Horizontal, self)
        self.valueLabel = BodyLabel(self)

        value = initial or cfg.preBlockNum.value
        self.slider.setMinimumWidth(120 if isRemote else 268)
        self.slider.setSingleStep(1)
        self.slider.setRange(1, cfg.maxWorkers.value if isRemote else cfg.preBlockNum.range[1])
        self._setSliderValue(value)
        self.valueLabel.setNum(self.slider.value())
        self.slider.valueChanged.connect(self._onValueChanged)

        layout = QHBoxLayout(self)
        if isRemote:
            layout.setContentsMargins(18, 5, 18, 5)
            layout.setSpacing(10)
        else:
            layout.setContentsMargins(24, 5, 24, 5)
            layout.setSpacing(15)
        layout.addWidget(self.iconWidget)
        if isRemote:
            self.modeLabel = CaptionLabel(self)
            labels = QVBoxLayout()
            labels.setSpacing(0)
            labels.addWidget(self.titleLabel)
            labels.addWidget(self.modeLabel)
            layout.addLayout(labels)
            self._updateModeLabel(cfg.autoSpeedUp.value)
            cfg.autoSpeedUp.valueChanged.connect(self._onConnectionModeChanged)
            cfg.maxWorkers.valueChanged.connect(self._onMaxWorkersChanged)
            cfg.maxReassignSize.valueChanged.connect(self._onMinSegmentChanged)
        else:
            layout.addWidget(self.titleLabel)
        layout.addStretch(1)
        layout.addWidget(self.valueLabel)
        layout.addSpacing(6)
        layout.addWidget(self.slider)
        if not isRemote:
            layout.addSpacing(16)

    def options(self) -> dict[str, int]:
        return {"subworkerCount": self.slider.value()}

    def reset(self) -> None:
        self._userEdited = False
        self._fileSizeHint = 0
        self._setSliderValue(cfg.preBlockNum.value)
        if self._isRemote:
            self._updateModeLabel(cfg.autoSpeedUp.value)

    def setFileSizeHint(self, fileSize: int) -> None:
        self._fileSizeHint = max(0, int(fileSize))
        if not self._isRemote:
            return
        if cfg.autoSpeedUp.value and self._fileSizeHint > 0:
            recommended = recommendedSubworkerCount(
                self._fileSizeHint,
                cfg.maxReassignSize.value * 1024,
                cfg.maxWorkers.value,
                cfg.preBlockNum.value,
                True,
            )
            if not self._userEdited:
                self._setSliderValue(recommended)
            self._updateModeLabel(True, recommended)
        else:
            self._updateModeLabel(cfg.autoSpeedUp.value)

    def _setSliderValue(self, value: int) -> None:
        self._updatingSlider = True
        try:
            self.slider.setValue(max(self.slider.minimum(), min(self.slider.maximum(), int(value))))
        finally:
            self._updatingSlider = False

    def _updateModeLabel(self, isAuto: bool, recommended: int | None = None) -> None:
        if isAuto:
            self.titleLabel.setText(self.tr("起始连接数参考上限"))
            if recommended is not None:
                self.modeLabel.setText(
                    self.tr("按最小分块智能调用（预计 {0} 线程，上限 {1}）").format(
                        recommended, cfg.maxWorkers.value,
                    )
                )
            else:
                self.modeLabel.setText(self.tr("下载时按文件大小和最小分块自动调节"))
        else:
            self.titleLabel.setText(self.tr("固定连接数目标"))
            self.modeLabel.setText(self.tr("实际连接数仍受文件大小限制"))

    @Slot(bool)
    def _onConnectionModeChanged(self, isAuto: bool) -> None:
        if self._fileSizeHint > 0:
            self.setFileSizeHint(self._fileSizeHint)
        else:
            self._updateModeLabel(isAuto)

    @Slot(int)
    def _onMaxWorkersChanged(self, maxWorkers: int) -> None:
        self.slider.setMaximum(maxWorkers)
        if self._fileSizeHint > 0:
            self.setFileSizeHint(self._fileSizeHint)

    @Slot(int)
    def _onMinSegmentChanged(self, _kib: int) -> None:
        if self._fileSizeHint > 0:
            self.setFileSizeHint(self._fileSizeHint)

    def _onValueChanged(self, value: int) -> None:
        if not self._updatingSlider:
            self._userEdited = True
        self.valueLabel.setNum(value)
        self.valueLabel.adjustSize()


class ClientProfileCard(OptionCard):

    def __init__(self, parent: QWidget | None = None, *, initial: str = "", initialUserAgent: str = "") -> None:
        from qfluentwidgets import DropDownPushButton
        from app.config.cfg import cfg

        super().__init__(parent)
        self.setFixedHeight(50)
        self._value = initial
        self._userAgent = initialUserAgent
        self.iconWidget = IconWidget(FluentIcon.ROBOT, self)
        self.iconWidget.setFixedSize(16, 16)
        self.titleLabel = BodyLabel(self.tr("模拟身份"), self)

        label = self._presetLabelFor(initial, initialUserAgent) or toProfileLabel(initial)
        self.button = DropDownPushButton(label, self)
        self.button.setMinimumWidth(200)

        menu = buildProfileMenu(self, self._onPick, includeAuto=True)

        presets = cfg.identityPresets.value
        if presets:
            menu.addSeparator()
            for preset in presets:
                action = Action(QCoreApplication.translate("Presets", preset["name"]), self)
                action.triggered.connect(
                    lambda _=False, p=preset: self._onPickPreset(p))
                menu.addAction(action)

        self.button.setMenu(menu)

        layout = QHBoxLayout(self)
        layout.setContentsMargins(24, 5, 24, 5)
        layout.setSpacing(15)
        layout.addWidget(self.iconWidget)
        layout.addWidget(self.titleLabel)
        layout.addStretch(1)
        layout.addWidget(self.button)

    def options(self) -> dict[str, str]:
        result = {"clientProfile": self._value}
        if self._userAgent:
            result["userAgent"] = self._userAgent
        return result

    def reset(self) -> None:
        self._value = ""
        self._userAgent = ""
        self.button.setText(toProfileLabel(""))

    def _onPick(self, value: str) -> None:
        self._value = value
        self._userAgent = ""
        self.button.setText(toProfileLabel(value))

    def _onPickPreset(self, preset: dict) -> None:
        self._value = preset["clientProfile"]
        self._userAgent = preset["userAgent"]
        self.button.setText(QCoreApplication.translate("Presets", preset["name"]))

    def _presetLabelFor(self, clientProfile: str, userAgent: str) -> str:
        if not userAgent:
            return ""
        from app.config.cfg import cfg
        for preset in cfg.identityPresets.value:
            if preset["clientProfile"] == clientProfile and preset["userAgent"] == userAgent:
                return QCoreApplication.translate("Presets", preset["name"])
        return ""


class UrlEditCard(OptionCard):

    def __init__(self, parent: QWidget | None = None, *, initial: str = "") -> None:
        super().__init__(parent)
        self.setFixedHeight(50)
        self._initial = initial
        self.iconWidget = IconWidget(FluentIcon.LINK, self)
        self.iconWidget.setFixedSize(16, 16)
        self.titleLabel = BodyLabel(self.tr("下载链接"), self)
        self.urlEdit = LineEdit(self)
        self.urlEdit.setText(initial)

        layout = QHBoxLayout(self)
        layout.setContentsMargins(24, 5, 24, 5)
        layout.setSpacing(15)
        layout.addWidget(self.iconWidget)
        layout.addWidget(self.titleLabel)
        layout.addStretch(1)
        layout.addWidget(self.urlEdit, stretch=3)

    def options(self) -> dict[str, str]:
        return {"url": self.urlEdit.text().strip()}

    def reset(self) -> None:
        self.urlEdit.setText(self._initial)


class HeadersEditCard(OptionCard):

    def __init__(self, parent: QWidget | None = None, *, initial: dict[str, str] | None = None) -> None:
        from app.view.components.headers_editor import HeadersEditor

        super().__init__(parent)
        self.iconWidget = IconWidget(FluentIcon.GLOBE, self)
        self.iconWidget.setFixedSize(16, 16)
        self.titleLabel = BodyLabel(self.tr("请求标头"), self)
        self.headersEditor = HeadersEditor(self, defaults=currentHeaders())

        self.vBoxLayout = QVBoxLayout(self)
        self.titleRowLayout = QHBoxLayout()

        self._initWidget()
        self._initLayout()

        if initial is None:
            self.headersEditor.reset()
        else:
            self.headersEditor.setHeaders(initial)

    def _initWidget(self) -> None:
        self.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Expanding)

    def _initLayout(self) -> None:
        self.titleRowLayout.setSpacing(15)
        self.titleRowLayout.addWidget(self.iconWidget)
        self.titleRowLayout.addWidget(self.titleLabel)
        self.titleRowLayout.addStretch(1)
        self.titleRowLayout.addWidget(self.headersEditor.toolbar)

        self.vBoxLayout.setContentsMargins(24, 10, 24, 12)
        self.vBoxLayout.setSpacing(10)
        self.vBoxLayout.addLayout(self.titleRowLayout)
        self.vBoxLayout.addWidget(self.headersEditor)

    def options(self) -> dict[str, dict[str, str]]:
        return {"headers": self.headersEditor.headers()}

    def reset(self) -> None:
        self.headersEditor.reset()
