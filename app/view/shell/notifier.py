from __future__ import annotations

from collections.abc import Callable, Coroutine
from dataclasses import replace
from typing import TYPE_CHECKING

from app.config.cfg import NoticeStyle, TaskPopupPlace, cfg

if TYPE_CHECKING:
    from desktop_notifier.common import Notification

    from app.models.task import Task
    from app.platform.desktop_notification import DoNotDisturb, NoticeSound, PopupNotifier, PopupStack, SystemNotifier
    from app.services.task_service import TaskService
    from app.signal import Signal

MAX_SHOWN_TASK_POPUPS = 3
TASK_POPUP_PREFIX = "task:"


class Notifier:
    def __init__(
        self,
        taskService: TaskService,
        speedChanged: Signal,
        submit: Callable[[Coroutine], object],
        activate: Callable[[], None],
        isWindowAway: Callable[[], bool],
    ) -> None:
        self._taskService = taskService
        self._speedChanged = speedChanged
        self._submit = submit
        self._activate = activate
        self._isWindowAway = isWindowAway
        self._isClosed = False
        self._candidates: set[str] = set()

        self._systemNotifier: SystemNotifier | None = None
        self._doNotDisturb: DoNotDisturb | None = None
        self._sound: NoticeSound | None = None
        self._popupStack: PopupStack | None = None
        self._popupNotifier: PopupNotifier | None = None
        self._canShowPopup = NoticeStyle.POPUP in cfg.noticeStyle.options

        if self._canShowPopup:
            taskService.taskAdded.connect(self._onTaskAdded)
            taskService.taskStarted.connect(self._onTaskStarted)
            taskService.taskRemoved.connect(self._onTaskRemoved)
            taskService.taskFailed.connect(self._onTaskFailed)
        taskService.taskCompleted.connect(self._onTaskCompleted)
        taskService.diskSpaceInsufficient.connect(self._onDiskSpaceInsufficient)

    def send(self, notification: Notification) -> None:
        if self._isClosed:
            return
        notification = self._applySoundPolicy(notification)
        match cfg.noticeStyle.value:
            case NoticeStyle.POPUP:
                self._sendPopup(notification)
            case NoticeStyle.SYSTEM:
                if self._systemNotifier is None:
                    from app.platform.desktop_notification import SystemNotifier
                    self._systemNotifier = SystemNotifier(self._submit)
                self._systemNotifier.send(notification)
            case NoticeStyle.OFF:
                if notification.sound and not self._getDoNotDisturb().isOn():
                    self._playSound()

    def request(
        self,
        requestId: str,
        buildNotification: Callable[[], Notification] | None,
        fallback: Callable[[], None] | None = None,
    ) -> None:
        if self._isClosed:
            return
        if buildNotification is not None and self._canShowPopup and self._isWindowAway():
            self._sendPopup(buildNotification(), requestId)
            return
        if self._popupStack is not None:
            self._popupStack.close(requestId)
        if fallback is not None:
            fallback()

    def openTaskPopup(self, task: Task) -> None:
        self._openTaskPopup(task, minimized=False)

    def close(self) -> None:
        if self._isClosed:
            return
        self._isClosed = True
        self._candidates.clear()
        if self._canShowPopup:
            self._taskService.taskAdded.disconnect(self._onTaskAdded)
            self._taskService.taskStarted.disconnect(self._onTaskStarted)
            self._taskService.taskRemoved.disconnect(self._onTaskRemoved)
            self._taskService.taskFailed.disconnect(self._onTaskFailed)
        self._taskService.taskCompleted.disconnect(self._onTaskCompleted)
        self._taskService.diskSpaceInsufficient.disconnect(self._onDiskSpaceInsufficient)
        if self._doNotDisturb is not None:
            self._doNotDisturb.close()
        if self._sound is not None:
            self._sound.close()
        if self._popupStack is not None:
            self._popupStack.clear()

    def _getDoNotDisturb(self) -> DoNotDisturb:
        if self._doNotDisturb is None:
            from app.platform.desktop_notification import createDoNotDisturb
            self._doNotDisturb = createDoNotDisturb()
        return self._doNotDisturb

    def _playSound(self) -> None:
        if self._sound is None:
            from app.platform.desktop_notification import NoticeSound
            self._sound = NoticeSound()
        self._sound.play()

    def _getPopupStack(self) -> PopupStack:
        if self._popupStack is None:
            from app.platform.desktop_notification import PopupStack
            self._popupStack = PopupStack(self._getDoNotDisturb(), self._playSound)
        return self._popupStack

    def _sendPopup(self, notification: Notification, popupId: str | None = None) -> None:
        if self._popupNotifier is None:
            from app.platform.desktop_notification import PopupNotifier
            self._popupNotifier = PopupNotifier(self._getPopupStack())
        self._popupNotifier.send(notification, popupId)

    def _applySoundPolicy(self, notification: Notification) -> Notification:
        if not cfg.isNoticeSoundEnabled.value:
            return replace(notification, sound=None)
        return notification

    def _openTaskPopup(self, task: Task, minimized: bool) -> None:
        if self._isClosed or not self._canShowPopup:
            return
        stack = self._getPopupStack()
        popupId = f"{TASK_POPUP_PREFIX}{task.taskId}"
        if (popup := stack.popup(popupId)) is not None:
            if minimized or not popup.isMinimized():
                return
            if stack.countShown(TASK_POPUP_PREFIX) >= MAX_SHOWN_TASK_POPUPS:
                return
            popup.showNormal()
            return
        if not minimized and stack.countShown(TASK_POPUP_PREFIX) >= MAX_SHOWN_TASK_POPUPS:
            return
        from app.view.shell.task_popup import TaskPopup
        popup = TaskPopup(task, self._taskService, self._speedChanged)
        popup.openOnTaskbar = minimized
        stack.add(popup)

    def _onTaskAdded(self, task: Task) -> None:
        self._candidates.add(task.taskId)

    def _onTaskStarted(self, task: Task) -> None:
        if task.taskId not in self._candidates:
            return
        self._candidates.discard(task.taskId)
        if cfg.noticeStyle.value != NoticeStyle.POPUP or cfg.taskPopupPlace.value == TaskPopupPlace.OFF:
            return
        self._openTaskPopup(task, minimized=cfg.taskPopupPlace.value == TaskPopupPlace.TASKBAR)

    def _onTaskRemoved(self, taskId: str) -> None:
        self._candidates.discard(taskId)
        if self._popupStack is not None:
            self._popupStack.close(f"{TASK_POPUP_PREFIX}{taskId}")

    def _onTaskCompleted(self, task: Task) -> None:
        if self._isClosed:
            return
        from app.platform.desktop_notification import buildTaskCompleted, toFileIcon
        notice = buildTaskCompleted(task, toFileIcon(task.outputPath))
        popupId = f"{TASK_POPUP_PREFIX}{task.taskId}"
        if self._popupStack is not None and self._popupStack.has(popupId):
            self._sendPopup(self._applySoundPolicy(notice), popupId)
            return
        self.send(notice)

    def _onTaskFailed(self, task: Task) -> None:
        if self._isClosed:
            return
        popupId = f"{TASK_POPUP_PREFIX}{task.taskId}"
        if self._popupStack is not None and self._popupStack.has(popupId):
            from app.platform.desktop_notification import buildTaskFailed
            self._sendPopup(buildTaskFailed(task, self._activate), popupId)

    def _onDiskSpaceInsufficient(self, free: int, needed: int) -> None:
        if self._isClosed:
            return
        from app.platform.desktop_notification import buildDiskSpaceInsufficient
        self.send(buildDiskSpaceInsufficient(free, needed, self._activate))
