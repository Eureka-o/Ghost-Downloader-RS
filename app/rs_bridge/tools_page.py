from __future__ import annotations

import asyncio

from PySide6.QtCore import Qt
from PySide6.QtWidgets import QHBoxLayout, QVBoxLayout, QWidget
from qfluentwidgets import (
    BodyLabel, CaptionLabel, CardWidget, FluentIcon, IndeterminateProgressBar,
    ProgressBar, PushButton, ScrollArea, SubtitleLabel, TitleLabel,
)

from app.rs_bridge.tool_import import ToolImportDialog


FINISHED = {"succeeded", "failed", "cancelled"}
PHASE_ORDER = {
    "queued": 0, "resolving": 1, "downloading": 2, "verifying": 3,
    "extracting": 4, "importing": 4, "committing": 5,
    "succeeded": 6, "failed": 6, "cancelled": 6,
}


class ToolCard(CardWidget):
    def __init__(self, name, description, parent=None):
        super().__init__(parent)
        self.nameLabel = SubtitleLabel(name, self)
        self.descriptionLabel = BodyLabel(description, self)
        self.statusLabel = CaptionLabel(self.tr("尚未查询"), self)
        self.actionButton = PushButton(self.tr("安装"), self)
        self.importButton = PushButton(self.tr("导入"), self)
        self._initWidget()
        self._initLayout()

    def _initWidget(self):
        self.descriptionLabel.setWordWrap(True)
        self.statusLabel.setWordWrap(True)
        self.statusLabel.setTextFormat(Qt.TextFormat.PlainText)
        self.actionButton.setEnabled(False)
        self.importButton.setEnabled(False)

    def _initLayout(self):
        layout = QHBoxLayout(self)
        layout.setContentsMargins(20, 16, 20, 16)
        labels = QVBoxLayout()
        labels.addWidget(self.nameLabel)
        labels.addWidget(self.descriptionLabel)
        labels.addWidget(self.statusLabel)
        layout.addLayout(labels, 1)
        layout.addWidget(self.actionButton, 0, Qt.AlignmentFlag.AlignVCenter)
        layout.addWidget(self.importButton, 0, Qt.AlignmentFlag.AlignVCenter)


class RsToolsPage(QWidget):
    icon = FluentIcon.APPLICATION
    title = "下载工具"
    marketSummary = "查看工具状态并安装或导入下载所需的工具。"

    def __init__(self, ipc, coroutineRunner, parent=None):
        super().__init__(parent)
        self._ipc = ipc
        self._runner = coroutineRunner
        self._connected = ipc.isConnected
        self._generation = 0
        self._eventSerial = 0
        self._statusPending = False
        self._refreshAgain = False
        self._statusReady = False
        self._commandPending = False
        self._cancelPending = False
        self._operation = None
        self._tools = {}

        self.scrollArea = ScrollArea(self)
        self.container = QWidget(self.scrollArea)
        self.titleLabel = TitleLabel(self.tr("下载工具"), self.container)
        self.introLabel = BodyLabel(self.tr("按需安装工具。首次安装使用内置的版本和校验值，更新时会检查发布方的校验信息。"), self.container)
        self.directoryLabel = CaptionLabel("", self.container)
        self.messageLabel = BodyLabel("", self)
        self.refreshButton = PushButton(self.tr("刷新状态"), self.container)
        self.operationLabel = BodyLabel("", self)
        self.progressBar = ProgressBar(self)
        self.waitBar = IndeterminateProgressBar(self, start=False)
        self.cancelButton = PushButton(self.tr("取消操作"), self)
        self.cards = {
            "ffmpeg": ToolCard("FFmpeg + ffprobe", self.tr("用于媒体信息读取及音视频合并。"), self.container),
            "yt-dlp": ToolCard("yt-dlp", self.tr("用于支持的视频站点解析和下载。"), self.container),
            "aria2c": ToolCard("aria2", self.tr("用于种子和磁力链接下载。"), self.container),
            "kelpie": ToolCard("Kelpie", self.tr("用于 eD2k 下载，使用时还需按设置授权。"), self.container),
            "deno": ToolCard("Deno", self.tr("JavaScript 运行环境。当前媒体解析未启用此功能，安装后不会自动启用。"), self.container),
        }
        self._initWidget()
        self._initLayout()
        self._bind()

    def _initWidget(self):
        self.scrollArea.setWidget(self.container)
        self.scrollArea.setWidgetResizable(True)
        self.scrollArea.setStyleSheet("QScrollArea {border: none; background: transparent;}")
        self.container.setObjectName("toolsPageContainer")
        self.container.setStyleSheet("#toolsPageContainer {background: transparent;}")
        for label in (self.introLabel, self.directoryLabel, self.messageLabel, self.operationLabel):
            label.setTextFormat(Qt.TextFormat.PlainText)
            label.setWordWrap(True)
        self.progressBar.hide()
        self.waitBar.hide()
        self.cancelButton.hide()
        self.operationLabel.hide()
        self.messageLabel.hide()

    def _initLayout(self):
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.addWidget(self.scrollArea, 1)
        content = QVBoxLayout(self.container)
        content.setContentsMargins(32, 24, 32, 24)
        content.setSpacing(12)
        header = QHBoxLayout()
        header.addWidget(self.titleLabel)
        header.addStretch()
        header.addWidget(self.refreshButton)
        content.addLayout(header)
        content.addWidget(self.introLabel)
        content.addWidget(self.directoryLabel)
        for card in self.cards.values():
            content.addWidget(card)
        content.addStretch(1)
        status = QHBoxLayout()
        status.setContentsMargins(24, 0, 24, 0)
        status.addWidget(self.operationLabel, 1)
        status.addWidget(self.messageLabel, 1)
        status.addWidget(self.cancelButton)
        layout.addLayout(status)
        layout.addWidget(self.progressBar)
        layout.addWidget(self.waitBar)

    def _bind(self):
        self.refreshButton.clicked.connect(self.refresh)
        self.cancelButton.clicked.connect(self.cancel)
        for tool, card in self.cards.items():
            card.actionButton.clicked.connect(lambda checked=False, tool=tool: self.start(tool))
            card.importButton.clicked.connect(lambda checked=False, tool=tool: self.openImport(tool))
        self._ipc.eventReceived.connect(self._onEventReceived)
        self._ipc.connected.connect(self._onConnected)
        self._ipc.disconnected.connect(self._onDisconnected)
        self._ipc.shuttingDown.connect(self._onDisconnected)

    def showEvent(self, event):
        super().showEvent(event)
        self.refresh()

    def _request(self, command, data, done, failed):
        generation = self._generation
        future = self._ipc.request(command, data)

        async def request():
            return await asyncio.wrap_future(future)

        def onDone(result):
            if generation == self._generation:
                done(result)

        def onFailed(error):
            if generation == self._generation:
                failed(error)

        self._runner.submit(request(), done=onDone, failed=onFailed, owner=self)

    def refresh(self):
        if not self._connected:
            self.messageLabel.setText(self.tr("尚未连接下载服务，连接后可刷新状态。"))
            self._render()
            return
        if self._statusPending:
            self._refreshAgain = True
            return
        self._statusPending = True
        serial = self._eventSerial
        self._render()
        self._request("ToolsStatus", None, lambda response: self._onStatus(response, serial), self._onStatusFailed)

    def _onStatus(self, response, serial):
        self._statusPending = False
        data = response.get("data") if response.get("type") == "ToolsStatus" else None
        status = data.get("status") if isinstance(data, dict) else None
        if not isinstance(status, dict) or not isinstance(status.get("tools"), list):
            self._onStatusFailed(ValueError(self.tr("下载服务返回了无效状态")))
            return
        self._tools = {item.get("tool"): item for item in status["tools"] if isinstance(item, dict)}
        self._statusReady = True
        self.directoryLabel.setText(self.tr("工具目录：{}").format(status.get("directory") or self.tr("未知")))
        self.messageLabel.clear()
        if serial == self._eventSerial and data.get("latest") is not None:
            latest = data["latest"]
            old = self._operation
            isNewFinish = (self._isOperation(latest) and latest["phase"] in FINISHED
                           and (not old or old["operationId"] != latest["operationId"]
                                or old["phase"] not in FINISHED))
            self._setOperation(latest, refreshOnFinished=False)
            if isNewFinish:
                self._statusReady = False
                self._refreshAgain = True
        self._render()
        self._finishRefresh()

    def _onStatusFailed(self, error):
        self._statusPending = False
        self._statusReady = False
        self.messageLabel.setText(self.tr("状态查询失败：{}").format(str(error)))
        self._render()
        self._finishRefresh()

    def _finishRefresh(self):
        if self._refreshAgain:
            self._refreshAgain = False
            if self.isVisible():
                self.refresh()

    def _action(self, tool):
        info = self._tools.get(tool, {})
        if info.get("state") == "missing":
            return "download"
        if info.get("state") == "ready" and info.get("origin") == "officialRelease":
            return "update"
        return None

    def start(self, tool):
        action = self._action(tool)
        if not action or not self._canStart():
            return
        self._commandPending = True
        self.messageLabel.clear()
        self._render()
        self._request("StartTool", {"tool": tool, "action": {"type": action}}, self._onCommand, self._onCommandFailed)

    def openImport(self, tool):
        if not self._canImport(tool):
            return
        dialog = ToolImportDialog(tool, self.window())
        dialog.finished.connect(lambda result: self._onImportFinished(tool, dialog, result))
        dialog.finished.connect(dialog.deleteLater)
        dialog.open()

    def _canImport(self, tool):
        return self._canStart() and self._tools.get(tool, {}).get("state") == "missing"

    def _onImportFinished(self, tool, dialog, result):
        if not result or not self._canImport(tool) or not dialog.yesButton.isEnabled():
            return
        self._commandPending = True
        self.messageLabel.clear()
        self._render()
        self._request("StartTool", {"tool": tool, "action": dialog.action()}, self._onCommand, self._onCommandFailed)

    def cancel(self):
        op = self._operation or {}
        if not self._connected or self._cancelPending or op.get("phase") in FINISHED | {"committing"} or not isinstance(op.get("operationId"), int):
            return
        self._cancelPending = True
        self._render()
        self._request("CancelTool", {"operationId": op["operationId"]}, self._onCancel, self._onCancelFailed)

    def _onCommand(self, response):
        self._commandPending = False
        if response.get("type") != "ToolOperation" or not self._isOperation(response.get("data")):
            self._onCommandFailed(ValueError(self.tr("下载服务返回了无效操作")))
            return
        self._setOperation(response.get("data"))
        self._render()

    def _onCommandFailed(self, error):
        self._commandPending = False
        self._statusReady = False
        self.messageLabel.setText(self.tr("启动请求未确认：{}。请刷新状态后重试。").format(str(error)))
        self._render()

    def _onCancel(self, response):
        if response.get("type") != "ToolOperation" or not self._isOperation(response.get("data")):
            self._onCancelFailed(ValueError(self.tr("下载服务返回了无效操作")))
            return
        self._setOperation(response.get("data"))
        if (self._operation or {}).get("phase") in FINISHED:
            self._cancelPending = False
        self._render()

    def _onCancelFailed(self, error):
        self._cancelPending = False
        self.messageLabel.setText(self.tr("取消请求失败：{}").format(str(error)))
        self._render()

    def _onEventReceived(self, kind, data, revision):
        if kind == "ToolOperation":
            self._eventSerial += 1
            self._setOperation(data)
            self._render()

    def _isOperation(self, op):
        return (isinstance(op, dict) and isinstance(op.get("operationId"), int)
                and op.get("phase") in PHASE_ORDER and op.get("tool") in self.cards)

    def _setOperation(self, op, refreshOnFinished=True):
        if not self._isOperation(op):
            return
        old = self._operation
        if old:
            if op["operationId"] < old["operationId"]:
                return
            if op["operationId"] == old["operationId"] and PHASE_ORDER[op["phase"]] < PHASE_ORDER[old["phase"]]:
                return
            if op["operationId"] == old["operationId"] and old["phase"] in FINISHED:
                return
            if (op["operationId"] == old["operationId"] and op["phase"] == old["phase"]
                    and isinstance(op.get("bytesDone"), int) and isinstance(old.get("bytesDone"), int)
                    and op["bytesDone"] < old["bytesDone"]):
                return
        self._operation = op
        if op["phase"] in FINISHED:
            self._cancelPending = False
            if refreshOnFinished:
                self._statusReady = False
                if self.isVisible():
                    self.refresh()

    def _onConnected(self, *args):
        self._connected = True
        if self.isVisible():
            self.refresh()

    def _onDisconnected(self, *args):
        self._connected = False
        self._generation += 1
        self._statusReady = False
        self._statusPending = False
        self._refreshAgain = False
        self._commandPending = False
        self._cancelPending = False
        self._operation = None
        self.messageLabel.setText(self.tr("下载服务已断开，重新连接后请检查操作状态。"))
        self._render()

    def _canStart(self):
        return (self._connected and self._statusReady and not self._statusPending
                and not self._commandPending and (not self._operation or self._operation.get("phase") in FINISHED))

    def _render(self):
        states = {
            "missing": self.tr("未安装"), "ready": self.tr("已就绪"),
            "unmanaged": self.tr("未受管理，现有文件将保留"),
            "changed": self.tr("文件已变更，现有文件将保留"),
            "recoveryRequired": self.tr("上次操作中断，需要恢复；当前没有单独的恢复入口，请保留工具目录及其内容"),
            "busy": self.tr("正在使用或处理中"),
        }
        for tool, card in self.cards.items():
            info = self._tools.get(tool, {})
            text = states.get(info.get("state"), self.tr("状态未知"))
            if info.get("version"):
                text += self.tr("，版本 {}").format(info["version"])
            if info.get("origin") == "userImport":
                text += self.tr("，手动导入，自动更新不可用")
            card.statusLabel.setText(text)
            action = self._action(tool)
            card.actionButton.setText(self.tr("更新") if action == "update" else self.tr("安装"))
            card.actionButton.setEnabled(bool(action) and self._canStart())
            card.importButton.setEnabled(self._canImport(tool))
        self.refreshButton.setEnabled(self._connected and not self._statusPending)
        op = self._operation or {}
        phase = op.get("phase")
        phases = {
            "queued": self.tr("等待中"), "resolving": self.tr("正在获取发布信息"),
            "downloading": self.tr("正在下载"), "verifying": self.tr("正在校验"),
            "extracting": self.tr("正在解压"), "importing": self.tr("正在导入"),
            "committing": self.tr("正在安装，无法取消"), "succeeded": self.tr("操作完成"),
            "cancelled": self.tr("操作已取消"), "failed": self.tr("操作失败"),
        }
        text = phases.get(phase, "")
        if text:
            text = "{}：{}".format(op.get("tool", ""), text)
            if phase == "succeeded" and op.get("changed") is False:
                text += self.tr("，已是当前版本")
            error = op.get("error")
            if phase == "failed" and isinstance(error, dict):
                text += "：" + str(error.get("message") or error.get("code") or self.tr("未知错误"))
        self.operationLabel.setText(text)
        self.messageLabel.setVisible(bool(self.messageLabel.text()))
        self.operationLabel.setVisible(bool(text) and not self.messageLabel.text())
        active = phase in PHASE_ORDER and phase not in FINISHED
        self.cancelButton.setVisible(active)
        self.cancelButton.setEnabled(self._connected and active and phase != "committing" and not self._cancelPending)
        total = op.get("bytesTotal")
        done = op.get("bytesDone")
        known = active and isinstance(total, int) and total > 0 and isinstance(done, int)
        self.progressBar.setVisible(known)
        self.waitBar.setVisible(active and not known)
        if active and not known:
            if not self.waitBar.isStarted():
                self.waitBar.start()
        else:
            self.waitBar.stop()
        if active:
            if known:
                self.progressBar.setRange(0, 100)
                self.progressBar.setValue(max(0, min(100, done * 100 // total)))
                self.operationLabel.setText(text + self.tr("（{} / {} 字节）").format(done, total))
