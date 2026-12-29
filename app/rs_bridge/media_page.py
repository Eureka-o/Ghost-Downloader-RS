from __future__ import annotations

import asyncio
from pathlib import Path
from urllib.parse import urlsplit

from PySide6.QtCore import Qt, Slot
from PySide6.QtWidgets import (
    QApplication, QFileDialog, QGridLayout, QHBoxLayout, QVBoxLayout, QWidget,
)
from qfluentwidgets import (
    BodyLabel, ComboBox, FluentIcon, LineEdit, PlainTextEdit, PrimaryPushButton, PushButton, SpinBox, TitleLabel,
)

from app.config.cfg import cfg
from app.rs_bridge.collection import TASK_ID, checkOutput, parseOrigin
from app.rs_bridge.ipc import IpcCommandError
from app.rs_bridge.protocol import cmdCreateTransfer, conflictToRust


class RsMediaPage(QWidget):
    icon = FluentIcon.VIDEO
    title = "媒体下载"
    marketSummary = "检查并下载公开媒体清单或单视频。"

    def __init__(self, ipc, coroutineRunner, categoryService, parent=None):
        super().__init__(parent)
        self._ipc = ipc
        self._runner = coroutineRunner
        self._categoryService = categoryService
        self._connected = ipc.isConnected
        self._closing = False
        self._pending = None
        self._generation = 0
        self._initWidget()
        self._initLayout()
        self._bind()
        self._render()

    def _initWidget(self):
        self.titleLabel = TitleLabel(self.tr("媒体下载"), self)
        self.modeBox = ComboBox(self)
        self.modeBox.addItems([self.tr("远程 M3U8 / MPD"), self.tr("公开单视频网页")])
        self.urlEdit = LineEdit(self)
        self.urlEdit.setPlaceholderText(self.tr("输入公开 HTTPS 链接"))
        self.formatBox = ComboBox(self)
        self.formatBox.addItems(["MP4", "MKV", "M4A"])
        self.liveBox = SpinBox(self)
        self.liveBox.setRange(0, 14400)
        self.liveBox.setSpecialValueText(self.tr("点播"))
        self.liveBox.setSuffix(self.tr(" 秒"))
        self.nameEdit = LineEdit(self)
        self.nameEdit.setPlaceholderText(self.tr("文件名（不含扩展名）"))
        self.nameEdit.setText("media")
        self.folderEdit = LineEdit(self)
        self.folderEdit.setText(str(cfg.downloadFolder.value))
        self.folderButton = PushButton(self.tr("选择目录"), self)
        self.inspectButton = PushButton(self.tr("检查媒体"), self)
        self.downloadButton = PrimaryPushButton(self.tr("开始下载"), self)
        self.sourceHint = BodyLabel(self.tr("仅支持有权下载的公开内容。请先在“下载工具”中准备 FFmpeg 和 ffprobe。"), self)
        self.sourceHint.setWordWrap(True)
        self.infoEdit = PlainTextEdit(self)
        self.infoEdit.setReadOnly(True)
        self.infoEdit.setMinimumHeight(56)
        self.infoEdit.setPlaceholderText(self.tr("检查结果会在此显示。"))
        self.messageLabel = BodyLabel("", self)
        self.messageLabel.setWordWrap(True)
        self.messageLabel.setTextFormat(Qt.TextFormat.PlainText)
        if not self._connected:
            self.messageLabel.setText(self.tr("尚未连接下载服务。"))

    def _initLayout(self):
        layout = QVBoxLayout(self)
        layout.setContentsMargins(20, 16, 20, 16)
        layout.setSpacing(8)
        layout.addWidget(self.titleLabel)

        form = QGridLayout()
        form.addWidget(self.modeBox, 0, 0)
        form.addWidget(self.urlEdit, 0, 1, 1, 4)
        form.addWidget(BodyLabel(self.tr("输出格式"), self), 1, 0)
        form.addWidget(self.formatBox, 1, 1)
        form.addWidget(self.nameEdit, 1, 2)
        form.addWidget(BodyLabel(self.tr("直播时长"), self), 1, 3)
        form.addWidget(self.liveBox, 1, 4)
        form.addWidget(BodyLabel(self.tr("保存目录"), self), 2, 0)
        form.addWidget(self.folderEdit, 2, 1, 1, 3)
        form.addWidget(self.folderButton, 2, 4)
        form.setColumnStretch(2, 1)
        layout.addLayout(form)
        layout.addWidget(self.sourceHint)

        actions = QHBoxLayout()
        actions.addWidget(self.inspectButton)
        actions.addWidget(self.downloadButton)
        actions.addStretch()
        layout.addLayout(actions)
        layout.addWidget(self.infoEdit, 1)
        layout.addWidget(self.messageLabel)

    def _bind(self):
        self.modeBox.currentIndexChanged.connect(self._onSourceChanged)
        self.urlEdit.textChanged.connect(self._onSourceChanged)
        self.formatBox.currentIndexChanged.connect(self._onSourceChanged)
        self.liveBox.valueChanged.connect(self._onSourceChanged)
        self.folderButton.clicked.connect(self._chooseFolder)
        self.inspectButton.clicked.connect(self.inspect)
        self.downloadButton.clicked.connect(self.download)
        self._ipc.connected.connect(self._onConnected)
        self._ipc.disconnected.connect(self._onDisconnected)
        self._ipc.shuttingDown.connect(self._onShuttingDown)
        QApplication.instance().aboutToQuit.connect(self._onShuttingDown)

    def _chooseFolder(self):
        folder = QFileDialog.getExistingDirectory(self, self.tr("选择保存目录"), self.folderEdit.text())
        if folder and not self._closing:
            self.folderEdit.setText(folder)

    def _onSourceChanged(self):
        self.urlEdit.setPlaceholderText(
            self.tr("输入公开 YouTube 或哔哩哔哩单视频链接") if self.modeBox.currentIndex() == 1
            else self.tr("输入公开 HTTPS 清单链接")
        )
        self.infoEdit.clear()
        self.sourceHint.setText(
            self.tr("仅支持有权下载的公开单视频。请在“下载工具”中准备 yt-dlp、FFmpeg 和 ffprobe。")
            if self.modeBox.currentIndex() == 1 else
            self.tr("仅支持有权下载的公开清单。请在“下载工具”中准备 FFmpeg 和 ffprobe。")
        )
        self._render()

    def _buildSource(self):
        url = self.urlEdit.text().strip()
        scheme, _, port = parseOrigin(url)
        if scheme != "https" or port != 443 or "#" in url:
            raise ValueError(self.tr("请输入有效的公开 HTTPS 链接。"))
        isPage = self.modeBox.currentIndex() == 1
        if not isPage:
            # Some playlist endpoints omit the suffix. The gateway identifies
            # those from the response type or the manifest header.
            leaf = urlsplit(url).path.rstrip("/").rsplit("/", 1)[-1].lower()
            if not leaf or ("." in leaf and not leaf.endswith((".m3u8", ".mpd"))):
                raise ValueError(self.tr("请输入 M3U8 或 MPD 清单链接。"))
        options = {"format": self.formatBox.currentText().lower(), "page": isPage}
        if not isPage and self.liveBox.value():
            options["liveSecs"] = self.liveBox.value()
        return url, options

    def inspect(self):
        if not self._canRequest():
            return
        try:
            url, options = self._buildSource()
        except ValueError as error:
            self.messageLabel.setText(str(error))
            return
        self.infoEdit.clear()
        self._request("InspectMedia", {"url": url, "options": options}, self._onInspected, 120_000)

    def download(self):
        if not self._canRequest():
            return
        try:
            url, media = self._buildSource()
            name = self.nameEdit.text().strip()
            if not name or "/" in name or "\\" in name:
                raise ValueError(self.tr("请输入有效的文件名。"))
            output = checkOutput(Path(self.folderEdit.text().strip()), (f"{name}.{media['format']}",))
        except (ValueError, OSError) as error:
            self.messageLabel.setText(str(error))
            return
        options = {"media": media}
        if cfg.isCategoryEnabled.value:
            options["categoryId"] = self._categoryService.matchByName(output.name)
        command, data = cmdCreateTransfer({
            "url": url,
            "filename": output.name,
            "folder": str(output.parent),
            "headers": {},
            "conflictPolicy": conflictToRust("keepBoth"),
            "autoStart": True,
        }, options)
        self._request(command, data, self._onCreated, 10_000)

    def _request(self, command, data, done, timeoutMs):
        generation = self._generation
        self._pending = command
        self.messageLabel.setText(
            self.tr("正在检查媒体…") if command == "InspectMedia" else self.tr("正在提交任务…")
        )
        self._render()
        future = self._ipc.request(command, data, timeoutMs=timeoutMs)

        async def wait():
            return await asyncio.wrap_future(future)

        def onDone(response):
            if generation != self._generation:
                return
            self._pending = None
            done(response)
            self._render()

        def onFailed(error):
            if generation != self._generation:
                return
            self._pending = None
            if isinstance(error, IpcCommandError):
                message = str(error)
                if error.code in {"missing_media_tools", "missing_extractor", "tool_not_verified"}:
                    message = self.tr(
                        "请在“下载工具”中检查 FFmpeg 和 ffprobe。下载公开网页中的视频还需要 yt-dlp。"
                    )
            elif command == "CreateTransfer":
                message = self.tr("服务未确认任务是否创建，请在任务列表中核对后再试。")
            else:
                message = self.tr("检查媒体失败，请确认服务已连接后再试。")
            self.messageLabel.setText(message)
            self._render()

        self._runner.submit(wait(), done=onDone, failed=onFailed, owner=self)

    def _onInspected(self, response):
        data = response.get("data") if isinstance(response, dict) and response.get("type") == "MediaInfo" else None
        tracks = data.get("tracks") if isinstance(data, dict) else None
        duration = data.get("durationMillis") if isinstance(data, dict) else None
        if (not isinstance(tracks, list) or not all(isinstance(track, str) for track in tracks)
                or (duration is not None and (type(duration) is not int or duration < 0))):
            self.messageLabel.setText(self.tr("下载服务返回了无效的媒体信息。"))
            return
        lines = [self.tr("时长未知") if duration is None else self.tr("时长：{} 秒").format(duration / 1000)]
        lines.extend(tracks)
        self.infoEdit.setPlainText("\n".join(lines))
        self.messageLabel.setText(self.tr("媒体检查完成。"))

    def _onCreated(self, response):
        data = response.get("data") if isinstance(response, dict) and response.get("type") == "Created" else None
        taskId = data.get("taskId") if isinstance(data, dict) else None
        if isinstance(taskId, str) and TASK_ID.fullmatch(taskId) and data.get("drafted") is False:
            self.messageLabel.setText(self.tr("已创建媒体任务，可在任务列表查看进度。"))
        else:
            self.messageLabel.setText(self.tr("服务未确认任务是否创建，请在任务列表中核对后再试。"))

    @Slot(str, str)
    def _onConnected(self, daemonId, appVersion):
        if not self._closing:
            if not self._connected:
                self.messageLabel.setText(self.tr("下载服务已连接。如有待确认的任务，请先核对任务列表。"))
            self._connected = True
            self._render()

    @Slot(str)
    def _onDisconnected(self, reason):
        self._connected = False
        self._generation += 1
        if self._pending == "CreateTransfer":
            self.messageLabel.setText(self.tr("连接已断开，请在重新连接后核对任务列表。"))
        else:
            self.messageLabel.setText(self.tr("下载服务已断开。"))
        self._pending = None
        self.infoEdit.clear()
        self._render()

    @Slot()
    def _onShuttingDown(self):
        self._closing = True
        self._generation += 1
        self._pending = None
        self._render()

    def closeEvent(self, event):
        self._onShuttingDown()
        super().closeEvent(event)

    def _canRequest(self):
        return (self._connected and self._ipc.isConnected and not self._closing
                and self._pending is None and bool(self.urlEdit.text().strip()))

    def _render(self):
        canEdit = self._pending is None and not self._closing
        for widget in (
            self.modeBox, self.urlEdit, self.formatBox, self.nameEdit, self.folderEdit,
            self.folderButton,
        ):
            widget.setEnabled(canEdit)
        self.liveBox.setEnabled(canEdit and self.modeBox.currentIndex() == 0)
        self.inspectButton.setEnabled(self._canRequest())
        self.downloadButton.setEnabled(self._canRequest())
