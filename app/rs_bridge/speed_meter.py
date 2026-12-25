from __future__ import annotations

from app.signal import Signal


class RsSpeedMeter:
    speedChanged = Signal(int)

    def __init__(self) -> None:
        self._currentSpeed = 0

    @property
    def currentSpeed(self) -> int:
        return self._currentSpeed

    def applySpeed(self, bytesPerSecond: int) -> None:
        value = max(0, int(bytesPerSecond or 0))
        if value == self._currentSpeed:
            return
        self._currentSpeed = value
        self.speedChanged.emit(value)
