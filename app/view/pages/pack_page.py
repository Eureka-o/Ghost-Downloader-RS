# SPDX-License-Identifier: GPL-3.0-only
# Adapted from Ghost-Downloader-3 4.7.3, commit 8459b75a,
# app/view/pages/pack_page.py, by XiaoYouChR and contributors.
from __future__ import annotations

from typing import TYPE_CHECKING
from weakref import WeakSet

from PySide6.QtCore import QCoreApplication, QEasingCurve, QEvent, QPoint, QRect, QSize, Qt, Signal
from PySide6.QtGui import QColor, QFont, QFontMetrics, QPainter, QTextLayout, QTextOption
from PySide6.QtWidgets import QHBoxLayout, QLayout, QSizePolicy, QStackedWidget, QVBoxLayout, QWidget
from qfluentwidgets import (
    AdaptiveFlowLayout, BreadcrumbBar, CaptionLabel, CardWidget, DrillInTransitionStackedWidget,
    FluentIcon, IconWidget, PushButton, SegmentedToggleToolWidget, SimpleCardWidget,
    StrongBodyLabel, ToolTipFilter, TransparentToolButton, isDarkTheme,
)

from app.view.components.scroll_area import FastScrollArea, PAGE_MARGIN, ScrollArea
from app.view.components.setting_card_group import LabelElideFilter
from app.view.pages.task_page import EmptyStatusWidget

if TYPE_CHECKING:
    from app.rs_bridge.feature_service import RsFeatureService


SECONDARY_COLORS = (QColor(96, 96, 96), QColor(206, 206, 206))


def elideTwoLines(text: str, font: QFont, width: int) -> str:
    cleaned = " ".join(text.split())
    if not cleaned or width <= 20:
        return cleaned
    option = QTextOption()
    option.setWrapMode(QTextOption.WrapMode.WrapAtWordBoundaryOrAnywhere)
    layout = QTextLayout(cleaned, font)
    layout.setTextOption(option)
    layout.beginLayout()
    first = layout.createLine()
    if not first.isValid():
        layout.endLayout()
        return cleaned
    first.setLineWidth(width)
    firstEnd = first.textStart() + first.textLength()
    second = layout.createLine()
    layout.endLayout()
    if not second.isValid() or firstEnd >= len(cleaned):
        return cleaned
    firstLine = cleaned[:firstEnd].rstrip()
    secondLine = QFontMetrics(font).elidedText(cleaned[firstEnd:].lstrip(), Qt.TextElideMode.ElideRight, width)
    return f"{firstLine}\n{secondLine}" if secondLine else firstLine


def createScrollContainer(parent: QWidget, *, useFastScroll: bool = True) -> tuple[ScrollArea, QWidget]:
    scroll = FastScrollArea(parent) if useFastScroll else ScrollArea(parent)
    container = QWidget()
    scroll.setWidget(container)
    scroll.setWidgetResizable(True)
    scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
    scroll.enableTransparentBackground()
    container.setStyleSheet(".QWidget { background: transparent }")
    return scroll, container


def createEmptyPage(icon, text: str, parent: QWidget) -> tuple[QWidget, EmptyStatusWidget]:
    page = QWidget(parent)
    page.setStyleSheet(".QWidget { background: transparent }")
    status = EmptyStatusWidget(icon, text, page)
    status.setMinimumWidth(200)
    layout = QVBoxLayout(page)
    layout.setContentsMargins(PAGE_MARGIN, PAGE_MARGIN, PAGE_MARGIN, PAGE_MARGIN)
    layout.addStretch(1)
    layout.addWidget(status, 0, Qt.AlignmentFlag.AlignCenter)
    layout.addStretch(1)
    return page, status


class MarketFlowLayout(AdaptiveFlowLayout):
    """AdaptiveFlowLayout using item.isEmpty() so heightForWidth() stays valid while hidden,
    and placing newly shown cards immediately without initial jump."""

    def __init__(self, parent=None, needAni: bool = False, isTight: bool = False) -> None:
        super().__init__(parent, needAni, isTight)
        self._placed: WeakSet[QWidget] = WeakSet()
        if parent is not None:
            parent.installEventFilter(self)
            self._isInstalledEventFilter = True

    def takeAt(self, index: int):
        widget = super().takeAt(index)
        if widget is not None:
            self._placed.discard(widget)
        return widget

    def setGeometry(self, rect: QRect) -> None:
        QLayout.setGeometry(self, rect)
        if rect.width() <= 0:
            return
        parent = self.parentWidget()
        if (
            self.needAni
            and parent is not None
            and parent.isVisible()
            and all(
                (w := item.widget()) is None or w in self._placed
                for item in self._items
                if not (self.isTight and item.isEmpty())
            )
        ):
            self._deBounceTimer.start(80)
        else:
            self._deBounceTimer.stop()
            self._doLayout(rect, True)

    def eventFilter(self, obj, event) -> bool:
        if obj is self.parentWidget():
            eventType = event.type()
            if eventType == QEvent.Type.Hide:
                self._deBounceTimer.stop()
                self._aniGroup.stop()
                self._placed.clear()
            elif eventType == QEvent.Type.Show:
                self._deBounceTimer.stop()
                self._doLayout(self.geometry(), True)
            return QLayout.eventFilter(self, obj, event)
        return super().eventFilter(obj, event)

    def _doLayout(self, rect: QRect, move: bool) -> int:
        parent = self.parentWidget()
        isGeometryCurrent = rect.width() > 0
        if move and not isGeometryCurrent:
            if parent is None or parent.width() <= 0:
                return 0
            rect = parent.contentsRect()

        margin = self.contentsMargins()
        spaceX = self.horizontalSpacing()
        spaceY = self.verticalSpacing()
        availableWidth = max(0, rect.width() - margin.left() - margin.right())
        step = self._widgetMinimumWidth + spaceX
        cardsPerRow = max(1, (availableWidth + spaceX) // step) if step > 0 else 1
        cardWidth = (availableWidth - (cardsPerRow - 1) * spaceX) // cardsPerRow
        if self._widgetMaximumWidth is not None:
            cardWidth = min(cardWidth, self._widgetMaximumWidth)

        x = rect.x() + margin.left()
        y = rect.y() + margin.top()
        rowHeight = colIndex = 0
        isVisible = parent is not None and parent.isVisible()
        canAnimate = self.needAni and isVisible
        shouldRestartAni = False
        unchangedAnis = []

        for index, item in enumerate(self._items):
            ani = self._anis[index] if index < len(self._anis) else None
            widget = item.widget()
            if self.isTight and item.isEmpty():
                if move:
                    if widget is not None:
                        self._placed.discard(widget)
                    if ani is not None:
                        geo = item.geometry()
                        ani.stop()
                        ani.setStartValue(geo)
                        ani.setEndValue(geo)
                continue

            if colIndex >= cardsPerRow:
                x = rect.x() + margin.left()
                y += rowHeight + spaceY
                rowHeight = colIndex = 0

            itemHeight = item.sizeHint().height()
            if move:
                target = QRect(QPoint(x, y), QSize(cardWidth, itemHeight))
                if canAnimate and ani is not None and widget is not None and widget in self._placed:
                    if target != ani.endValue():
                        ani.stop()
                        ani.setStartValue(item.geometry())
                        ani.setEndValue(target)
                        shouldRestartAni = True
                    else:
                        unchangedAnis.append((item, ani))
                else:
                    if ani is not None:
                        ani.stop()
                        ani.setStartValue(target)
                        ani.setEndValue(target)
                    item.setGeometry(target)
                    if isVisible and isGeometryCurrent and widget is not None:
                        self._placed.add(widget)

            x += cardWidth + spaceX
            rowHeight = max(rowHeight, itemHeight)
            colIndex += 1

        if shouldRestartAni:
            for item, ani in unchangedAnis:
                ani.stop()
                ani.setStartValue(item.geometry())
            self._aniGroup.stop()
            self._aniGroup.start()

        return y + rowHeight + margin.bottom() - rect.y()


class InteractiveRow(QWidget):
    clicked = Signal()

    def __init__(self, parent=None, *, isInteractive: bool = True) -> None:
        super().__init__(parent)
        self._isInteractive = isInteractive
        self._isHovered = False
        self._isPressed = False
        self._hasTopDivider = False
        self.setAttribute(Qt.WidgetAttribute.WA_Hover, isInteractive)

    def setTopDividerVisible(self, isVisible: bool) -> None:
        if self._hasTopDivider != isVisible:
            self._hasTopDivider = isVisible
            self.update()

    def enterEvent(self, event) -> None:
        if self._isInteractive:
            self._isHovered = True
            self.update()
        super().enterEvent(event)

    def leaveEvent(self, event) -> None:
        if self._isHovered or self._isPressed:
            self._isHovered = False
            self._isPressed = False
            self.update()
        super().leaveEvent(event)

    def mousePressEvent(self, event) -> None:
        if self._isInteractive and event.button() == Qt.MouseButton.LeftButton:
            self._isPressed = True
            self.update()
            event.accept()
            return
        super().mousePressEvent(event)

    def mouseReleaseEvent(self, event) -> None:
        if self._isInteractive and self._isPressed and event.button() == Qt.MouseButton.LeftButton:
            self._isPressed = False
            self.update()
            if self.rect().contains(event.position().toPoint()):
                self.clicked.emit()
            event.accept()
            return
        super().mouseReleaseEvent(event)

    def paintEvent(self, event) -> None:
        isHighlighted = self._isInteractive and (self._isHovered or self._isPressed)
        if not self._hasTopDivider and not isHighlighted:
            return
        isDark = isDarkTheme()
        with QPainter(self) as painter:
            painter.setRenderHint(QPainter.RenderHint.Antialiasing)
            if self._hasTopDivider:
                divider = QColor(255, 255, 255, 14) if isDark else QColor(0, 0, 0, 14)
                painter.fillRect(16, 0, max(0, self.width() - 32), 1, divider)
            if isHighlighted:
                if isDark:
                    color = QColor(255, 255, 255, 7 if self._isPressed else 12)
                else:
                    color = QColor(0, 0, 0, 5 if self._isPressed else 9)
                painter.setPen(Qt.PenStyle.NoPen)
                painter.setBrush(color)
                painter.drawRoundedRect(self.rect().adjusted(4, 2, -4, -2), 6, 6)


class MarketPackCard(CardWidget):
    def __init__(self, icon, title: str, summary: str, parent=None) -> None:
        super().__init__(parent)
        self.summary = summary
        self.searchKey = f"{title} {summary}".lower()
        self.setFixedHeight(112)

        self.iconWidget = IconWidget(icon, self)
        self.iconWidget.setFixedSize(40, 40)
        self.titleLabel = StrongBodyLabel(title, self)
        self.titleLabel.setSizePolicy(QSizePolicy.Policy.Maximum, QSizePolicy.Policy.Preferred)
        self.titleLabel.setMinimumWidth(0)
        self.titleLabel.installEventFilter(LabelElideFilter(self.titleLabel))
        self.actionButton = PushButton(QCoreApplication.translate("PackPage", "打开"), self)
        self.actionButton.setFixedHeight(30)
        self.summaryLabel = CaptionLabel(self)
        self.summaryLabel.setTextColor(*SECONDARY_COLORS)
        self.summaryLabel.setWordWrap(True)
        self.summaryLabel.setFixedHeight(34)
        self.summaryLabel.setAlignment(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignTop)

        topRow = QHBoxLayout()
        topRow.setSpacing(12)
        topRow.addWidget(self.iconWidget, 0, Qt.AlignmentFlag.AlignVCenter)
        topRow.addWidget(self.titleLabel)
        topRow.addStretch(1)
        topRow.addWidget(self.actionButton, 0, Qt.AlignmentFlag.AlignVCenter)

        root = QVBoxLayout(self)
        root.setContentsMargins(16, 14, 16, 14)
        root.setSpacing(8)
        root.addLayout(topRow)
        root.addWidget(self.summaryLabel)
        root.addStretch(1)

    def resizeEvent(self, event) -> None:
        super().resizeEvent(event)
        self.summaryLabel.setText(
            elideTwoLines(self.summary, self.summaryLabel.font(), max(120, self.width() - 32))
        )


class InstalledPackCard(InteractiveRow):
    def __init__(self, icon, title: str, summary: str, parent=None) -> None:
        super().__init__(parent)
        self.iconWidget = IconWidget(icon, self)
        self.iconWidget.setFixedSize(40, 40)
        self.titleLabel = StrongBodyLabel(title, self)
        self.summaryLabel = CaptionLabel(summary, self)
        self.summaryLabel.setTextColor(*SECONDARY_COLORS)
        self.summaryLabel.setWordWrap(True)
        self.actionButton = PushButton(QCoreApplication.translate("PackPage", "打开"), self)
        self.actionButton.setFixedHeight(30)

        textLayout = QVBoxLayout()
        textLayout.setSpacing(3)
        textLayout.setAlignment(Qt.AlignmentFlag.AlignVCenter)
        textLayout.addWidget(self.titleLabel)
        textLayout.addWidget(self.summaryLabel)

        root = QHBoxLayout(self)
        root.setContentsMargins(16, 12, 16, 12)
        root.setSpacing(12)
        root.addWidget(self.iconWidget)
        root.addLayout(textLayout, 1)
        root.addWidget(self.actionButton)


class PackPage(QWidget):
    def __init__(self, featureService: RsFeatureService, parent=None) -> None:
        super().__init__(parent)
        self._featureService = featureService
        self.marketCards = {}
        self.installedCards = {}
        self._featureViews = {}

        self._initWidget()
        self._initLayout()
        self._bind()

    def _initWidget(self) -> None:
        self.setObjectName("PackPage")
        self.stack = DrillInTransitionStackedWidget(self)
        self.listView = QWidget(self.stack)

        self.tabSegment = SegmentedToggleToolWidget(self.listView)
        self.tabSegment.addItem("market", FluentIcon.SHOPPING_CART, onClick=lambda: self.showTab("market"))
        self.tabSegment.addItem("installed", FluentIcon.APPLICATION, onClick=lambda: self.showTab("installed"))
        self.tabSegment.setCurrentItem("market")
        for key, tip in (("market", self.tr("市场")), ("installed", self.tr("已安装"))):
            item = self.tabSegment.widget(key)
            item.setToolTip(tip)
            item.installEventFilter(ToolTipFilter(item))

        self.contentStack = QStackedWidget(self.listView)
        self.marketBodyStack = QStackedWidget(self.contentStack)
        self.marketScroll, self.marketContainer = createScrollContainer(self.marketBodyStack)
        self.marketEmptyPage, _ = createEmptyPage(
            FluentIcon.APPLICATION, self.tr("未找到匹配的功能包"), self.marketBodyStack,
        )

        self.installedStack = QStackedWidget(self.contentStack)
        self.installedScroll, self.installedContainer = createScrollContainer(self.installedStack)
        self.installedEmptyPage, _ = createEmptyPage(
            FluentIcon.APPLICATION, self.tr("未找到匹配的功能包"), self.installedStack,
        )

    def _initLayout(self) -> None:
        topBar = QHBoxLayout()
        topBar.setContentsMargins(PAGE_MARGIN, PAGE_MARGIN, PAGE_MARGIN, PAGE_MARGIN)
        topBar.setSpacing(8)
        topBar.addWidget(self.tabSegment)
        topBar.addStretch(1)

        self.installedLayout = QVBoxLayout(self.installedContainer)
        installedRightMargin = max(0, PAGE_MARGIN - 1 - self.installedScroll.viewportMargins().right())
        self.installedLayout.setContentsMargins(PAGE_MARGIN - 1, 0, installedRightMargin, PAGE_MARGIN)
        self.installedLayout.setSpacing(12)
        self.installedStack.addWidget(self.installedScroll)
        self.installedStack.addWidget(self.installedEmptyPage)

        self.marketGrid = MarketFlowLayout(self.marketContainer, needAni=True, isTight=True)
        self.marketGrid.setAnimation(200, QEasingCurve.Type.OutCubic)
        self.marketGrid.setWidgetMinimumWidth(380)
        self.marketGrid.setHorizontalSpacing(12)
        self.marketGrid.setVerticalSpacing(12)
        marketRightMargin = max(0, PAGE_MARGIN - 1 - self.marketScroll.viewportMargins().right())
        self.marketGrid.setContentsMargins(PAGE_MARGIN - 1, 0, marketRightMargin, PAGE_MARGIN)
        self.marketBodyStack.addWidget(self.marketScroll)
        self.marketBodyStack.addWidget(self.marketEmptyPage)

        self.contentStack.addWidget(self.marketBodyStack)
        self.contentStack.addWidget(self.installedStack)

        listLayout = QVBoxLayout(self.listView)
        listLayout.setContentsMargins(0, 0, 0, 0)
        listLayout.setSpacing(0)
        listLayout.addLayout(topBar)
        listLayout.addWidget(self.contentStack, 1)

        installedList = SimpleCardWidget(self.installedContainer)
        rows = QVBoxLayout(installedList)
        rows.setContentsMargins(0, 0, 0, 0)
        rows.setSpacing(0)
        self.installedLayout.addWidget(installedList)
        for cls in self._featureService.pages():
            title = QCoreApplication.translate("PackPage", cls.title)
            summary = QCoreApplication.translate(cls.__name__, cls.marketSummary)
            card = MarketPackCard(cls.icon, title, summary, self.marketContainer)
            self.marketCards[cls] = card
            self.marketGrid.addWidget(card)

            row = InstalledPackCard(cls.icon, title, summary, installedList)
            self.installedCards[cls] = row
            rows.addWidget(row)
        self.installedLayout.addStretch(1)
        self.setSearchText("")

        self.stack.addWidget(self.listView)
        root = QVBoxLayout(self)
        root.setContentsMargins(0, 0, 0, 0)
        root.addWidget(self.stack)

    def _bind(self) -> None:
        for cls, card in self.marketCards.items():
            for entry in (card, self.installedCards[cls]):
                entry.clicked.connect(lambda cls=cls: self._openFeature(cls))
                entry.actionButton.clicked.connect(lambda checked=False, cls=cls: self._openFeature(cls))

    @property
    def searchPlaceholder(self) -> str:
        return self.tr("搜索功能包")

    def setSearchText(self, text: str) -> None:
        query = text.strip().lower()
        hasMatch = False
        for cls, card in self.marketCards.items():
            matches = query in card.searchKey
            card.setVisible(matches)
            row = self.installedCards[cls]
            row.setVisible(matches)
            row.setTopDividerVisible(matches and hasMatch)
            hasMatch |= matches
        self.marketGrid.invalidate()
        self.marketBodyStack.setCurrentWidget(self.marketScroll if hasMatch else self.marketEmptyPage)
        self.installedStack.setCurrentWidget(self.installedScroll if hasMatch else self.installedEmptyPage)

    def showTab(self, tab: str = "market") -> None:
        key = "installed" if tab == "installed" else "market"
        self.tabSegment.setCurrentItem(key)
        self.contentStack.setCurrentIndex(1 if key == "installed" else 0)
        self._backToList()

    def _openFeature(self, cls) -> None:
        if cls not in self._featureViews:
            view = QWidget(self.stack)
            backButton = TransparentToolButton(FluentIcon.RETURN, view)
            backButton.setFixedSize(32, 32)
            backButton.setToolTip(self.tr("返回"))
            backButton.installEventFilter(ToolTipFilter(backButton))
            backButton.clicked.connect(self._backToList)
            breadcrumb = BreadcrumbBar(view)
            breadcrumb.addItem("root", self.tr("功能包"))
            breadcrumb.addItem("detail", QCoreApplication.translate("PackPage", cls.title))
            breadcrumb.currentItemChanged.connect(self._onBreadcrumbChanged)

            topBar = QHBoxLayout()
            topBar.setContentsMargins(PAGE_MARGIN, PAGE_MARGIN, PAGE_MARGIN, 0)
            topBar.setSpacing(8)
            topBar.addWidget(backButton)
            topBar.addWidget(breadcrumb, 1)

            layout = QVBoxLayout(view)
            layout.setContentsMargins(0, 0, 0, 0)
            layout.setSpacing(0)
            layout.addLayout(topBar)
            layout.addWidget(self._featureService.createPage(cls, parent=view), 1)
            self.stack.addWidget(view)
            self._featureViews[cls] = view, breadcrumb
        view, breadcrumb = self._featureViews[cls]
        breadcrumb.addItem("detail", QCoreApplication.translate("PackPage", cls.title))
        self._switchStack(view)

    def _onBreadcrumbChanged(self, key: str) -> None:
        if key == "root":
            self._backToList()

    def _backToList(self) -> None:
        self._switchStack(self.listView, isBack=True)

    def _switchStack(self, target: QWidget, *, isBack: bool = False) -> None:
        if self.stack.currentWidget() is target:
            return
        self.stack.setAnimationEnabled(self.isVisible() and not self.stack.size().isEmpty())
        self.stack.setCurrentWidget(target, isBack=isBack)
