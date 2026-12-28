from __future__ import annotations

from PySide6.QtCore import QRectF, QTimer, Qt
from PySide6.QtGui import QColor, QPainter, QPaintEvent
from PySide6.QtWidgets import QWidget
from qfluentwidgets import isDarkTheme, themeColor

from app.view.cards.task_cards import TaskCard

FILL_EASING = 0.25


class RsSegmentedProgressBar(QWidget):
    """Multi-segment progress bar driven by daemon TaskSummary.segments."""

    def __init__(self, task, parent: QWidget | None = None):
        super().__init__(parent)
        self._task = task
        self._isPaused = False
        self._isError = False
        self._fillProgress: dict[int, float] = {}
        self._spans: list[tuple[float, float]] = []
        self._fillTimer = QTimer(self)
        self._fillTimer.setInterval(16)
        self._fillTimer.timeout.connect(self._onFillTimeout)

    def setValue(self, _value: float) -> None:
        self._fillTimer.start()
        self._onFillTimeout()

    def _onFillTimeout(self) -> None:
        segments = list(getattr(self._task, "segments", None) or ())
        live: dict[int, float] = {}
        for seg in segments:
            if not isinstance(seg, dict):
                continue
            start = int(seg.get("start") or 0)
            pos = int(seg.get("pos") or start)
            end = int(seg.get("end") or pos)
            target = max(start, min(pos, end)) if end > start else max(start, pos)
            if start not in live or target > live[start]:
                live[start] = float(target)

        fresh = not self._fillProgress
        settled = True
        for start, target in live.items():
            shown = self._fillProgress.get(start, target if fresh else float(start))
            if target - shown > 1:
                self._fillProgress[start] = shown + (target - shown) * FILL_EASING
                settled = False
            else:
                self._fillProgress[start] = target
        self._fillProgress = {start: self._fillProgress[start] for start in live}

        self._spans = self._toMergedSpans()
        received = int(self._task.currentSnapshot()[2] or 0)
        if not self._spans and received > 0:
            self._spans = [(0.0, float(received))]
        if settled:
            self._fillTimer.stop()
        self.update()

    def setError(self, isError: bool) -> None:
        self._isError = isError
        if not isError:
            self._isPaused = False
        self.update()

    def pause(self) -> None:
        self._isPaused = True
        self.update()

    def barColor(self) -> QColor:
        if self._isPaused:
            return QColor(252, 225, 0) if isDarkTheme() else QColor(157, 93, 0)
        if self._isError:
            return QColor(255, 153, 164) if isDarkTheme() else QColor(196, 43, 28)
        return themeColor()

    def _toMergedSpans(self) -> list[tuple[float, float]]:
        intervals = sorted(
            (float(start), shown) for start, shown in self._fillProgress.items() if shown > start
        )
        merged: list[tuple[float, float]] = []
        for start, end in intervals:
            if merged and start <= merged[-1][1]:
                merged[-1] = (merged[-1][0], max(merged[-1][1], end))
            else:
                merged.append((start, end))
        return merged

    def paintEvent(self, _event: QPaintEvent) -> None:
        fileSize = self._task.fileSize
        if fileSize <= 0 or not self._spans:
            return

        painter = QPainter(self)
        painter.setRenderHints(QPainter.RenderHint.Antialiasing)
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(self.barColor())

        width = self.width()
        height = self.height()
        radius = height / 2
        for start, end in self._spans:
            x = start / fileSize * width
            w = (end - start) / fileSize * width
            painter.drawRoundedRect(QRectF(x, 0, w, height), radius, radius)


class RsTaskCard(TaskCard):
    """Task card using RsSegmentedProgressBar for range-capable tasks."""

    def _createProgressBar(self) -> QWidget:
        if self._task.supportsRange and self._task.fileSize > 0:
            return RsSegmentedProgressBar(self._task, self)
        return super()._createProgressBar()
