from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
from threading import Event

from PySide6.QtCore import QEvent, QRect, QSortFilterProxyModel, Qt, Slot
from PySide6.QtGui import QColor, QPainter, QPen, QStandardItem, QStandardItemModel
from PySide6.QtWidgets import (
    QApplication, QDialog, QDialogButtonBox, QFileDialog, QFormLayout, QGridLayout, QHeaderView,
    QLineEdit, QStyle, QStyledItemDelegate, QVBoxLayout, QWidget,
)
from qfluentwidgets import (
    BodyLabel, ComboBox, FluentIcon, LineEdit, PrimaryPushButton, PushButton,
    SearchLineEdit, TableView, TitleLabel, isDarkTheme, themeColor,
)

from app.config.cfg import cfg
from app.format import toReadableSize
from app.rs_bridge.collection import (
    MAX_BATCH, CollectionEntry, CollectionJob, CollectionResult, fetchCatalog, parseLogin,
    parseOrigin, parseSource, submitBatch,
)


class FileChoiceDelegate(QStyledItemDelegate):
    """Draw one check indicator with the same hit area in both Fluent themes."""

    def paint(self, painter, option, index):
        painter.save()
        painter.setClipRect(option.rect)
        dark = isDarkTheme()
        if option.state & (QStyle.StateFlag.State_Selected | QStyle.StateFlag.State_MouseOver):
            painter.fillRect(option.rect, QColor(255, 255, 255, 18) if dark else QColor(0, 0, 0, 12))
        state = index.data(Qt.ItemDataRole.CheckStateRole)
        if state is not None:
            checked = Qt.CheckState(state) == Qt.CheckState.Checked
            box = QRect(option.rect.left() + 10, option.rect.center().y() - 8, 17, 17)
            painter.setRenderHint(QPainter.RenderHint.Antialiasing)
            painter.setPen(QPen(themeColor() if checked else QColor("#919191"), 1))
            painter.setBrush(themeColor() if checked else Qt.BrushStyle.NoBrush)
            painter.drawRoundedRect(box, 3, 3)
            if checked:
                painter.setPen(QPen(QColor("#111111" if dark else "#ffffff"), 2))
                x, y = box.left(), box.top()
                painter.drawLine(x + 4, y + 8, x + 7, y + 11)
                painter.drawLine(x + 7, y + 11, x + 13, y + 5)
        painter.setPen(QColor("#f5f5f5" if dark else "#202020"))
        rect = option.rect.adjusted(36, 0, -8, 0)
        name = option.fontMetrics.elidedText(index.data(), Qt.TextElideMode.ElideMiddle, rect.width())
        painter.drawText(rect, Qt.AlignmentFlag.AlignVCenter | Qt.AlignmentFlag.AlignLeft, name)
        painter.restore()

    def editorEvent(self, event, model, option, index):
        state = index.data(Qt.ItemDataRole.CheckStateRole)
        if state is None or not (index.flags() & Qt.ItemFlag.ItemIsUserCheckable):
            return False
        if event.type() in (QEvent.Type.MouseButtonPress, QEvent.Type.MouseButtonRelease, QEvent.Type.MouseButtonDblClick):
            if event.button() != Qt.MouseButton.LeftButton or event.position().x() > option.rect.left() + 36:
                return False
            if event.type() != QEvent.Type.MouseButtonRelease:
                return True
            checked = Qt.CheckState(state) == Qt.CheckState.Checked
            value = Qt.CheckState.Unchecked if checked else Qt.CheckState.Checked
            return model.setData(index, value.value, Qt.ItemDataRole.CheckStateRole)
        return super().editorEvent(event, model, option, index)


class FtpsLoginDialog(QDialog):
    def __init__(self, source, parent=None):
        super().__init__(parent)
        self.source = source
        self.login = None
        self._initWidget()
        self._initLayout()
        self._bind()

    def _initWidget(self):
        self.setWindowTitle(self.tr("登录 FTPS 目录"))
        self.usernameEdit = QLineEdit(self)
        self.passwordEdit = QLineEdit(self)
        for edit in (self.usernameEdit, self.passwordEdit):
            edit.setEchoMode(QLineEdit.EchoMode.Password)
            edit.setContextMenuPolicy(Qt.ContextMenuPolicy.NoContextMenu)
            edit.setAcceptDrops(False)
            edit.setInputMethodHints(
                Qt.InputMethodHint.ImhHiddenText | Qt.InputMethodHint.ImhSensitiveData |
                Qt.InputMethodHint.ImhNoPredictiveText
            )
        self.notice = BodyLabel(self.tr(
            "请分开输入用户名和密码。创建任务后，账号和密码随任务由 Windows DPAPI 保护保存。"
        ), self)
        self.notice.setWordWrap(True)
        self.notice.setMaximumWidth(360)
        self.errorLabel = BodyLabel("", self)
        self.buttons = QDialogButtonBox(self)
        self.buttons.addButton(self.tr("登录"), QDialogButtonBox.ButtonRole.AcceptRole)
        self.buttons.addButton(self.tr("取消"), QDialogButtonBox.ButtonRole.RejectRole)

    def _initLayout(self):
        layout = QFormLayout(self)
        layout.addRow(self.notice)
        layout.addRow(self.tr("用户名"), self.usernameEdit)
        layout.addRow(self.tr("密码"), self.passwordEdit)
        layout.addRow(self.errorLabel)
        layout.addRow(self.buttons)

    def _bind(self):
        self.buttons.accepted.connect(self.accept)
        self.buttons.rejected.connect(self.reject)

    def accept(self):
        try:
            self.login = parseLogin(self.source, self.usernameEdit.text(), self.passwordEdit.text())
        except ValueError as error:
            self.errorLabel.setText(str(error))
            return
        super().accept()

    def clear(self):
        self.login = None
        self.usernameEdit.setText("")
        self.passwordEdit.setText("")


@dataclass
class CollectionRow:
    entry: CollectionEntry
    item: QStandardItem
    status: QStandardItem
    result: CollectionResult | None = None


class RsCollectionPage(QWidget):
    icon = FluentIcon.ZIP_FOLDER
    title = "选择下载"
    marketSummary = "获取目录或压缩包清单，下载勾选的文件。"

    def __init__(self, ipc, coroutineRunner, categoryService, parent=None):
        super().__init__(parent)
        self._ipc = ipc
        self._runner = coroutineRunner
        self._categoryService = categoryService
        self._connected = ipc.isConnected
        self._closing = False
        self._listing = False
        self._updatingRows = False
        self._submitting = False
        self._batchStop = Event()
        self._source = None
        self._login = None
        self._loginDialog = None
        self._loginResults = {}
        self._rows = []
        self._selected = set()
        self._results = {}
        self._tasks = {}

        self.titleLabel = TitleLabel(self.tr("选择下载"), self)
        self.modeBox = ComboBox(self)
        self.urlEdit = LineEdit(self)
        self.fetchButton = PrimaryPushButton(self.tr("获取清单"), self)
        self.loginButton = PushButton(self.tr("登录 FTPS"), self)
        self.folderEdit = LineEdit(self)
        self.folderButton = PushButton(self.tr("选择目录"), self)
        self.searchEdit = SearchLineEdit(self)
        self.selectButton = PushButton(self.tr("勾选筛选结果"), self)
        self.clearButton = PushButton(self.tr("清空勾选"), self)
        self.downloadButton = PrimaryPushButton(self.tr("下载选中项"), self)
        self.laterButton = PushButton(self.tr("稍后下载"), self)
        self.retryButton = PushButton(self.tr("重试选中的失败项"), self)
        self.summaryLabel = BodyLabel("", self)
        self.messageLabel = BodyLabel("", self)
        self.table = TableView(self)
        self.model = QStandardItemModel(self)
        self.proxy = QSortFilterProxyModel(self)

        self._initWidget()
        self._initLayout()
        self._bind()
        self._render()

    def _initWidget(self):
        self.modeBox.addItems([self.tr("仓库或目录"), self.tr("远程 ZIP")])
        self.urlEdit.setPlaceholderText(self.tr("输入仓库、目录或 ZIP 的链接"))
        self.folderEdit.setPlaceholderText(self.tr("保存目录"))
        self.folderEdit.setText(str(cfg.downloadFolder.value))
        self.searchEdit.setPlaceholderText(self.tr("按相对路径筛选"))
        self.messageLabel.setWordWrap(True)
        self.messageLabel.setTextFormat(Qt.TextFormat.PlainText)
        self.model.setHorizontalHeaderLabels([self.tr("文件"), self.tr("大小"), self.tr("状态")])
        self.proxy.setSourceModel(self.model)
        self.proxy.setFilterCaseSensitivity(Qt.CaseSensitivity.CaseInsensitive)
        self.table.setModel(self.proxy)
        self.table.setItemDelegateForColumn(0, FileChoiceDelegate(self.table))
        self.table.setWordWrap(False)
        header = self.table.horizontalHeader()
        header.setSectionResizeMode(0, QHeaderView.ResizeMode.Stretch)
        header.setSectionResizeMode(1, QHeaderView.ResizeMode.Interactive)
        header.setSectionResizeMode(2, QHeaderView.ResizeMode.Interactive)
        header.resizeSection(1, 112)
        header.resizeSection(2, 145)
        self.table.verticalHeader().hide()

    def _initLayout(self):
        layout = QVBoxLayout(self)
        layout.setContentsMargins(20, 16, 20, 16)
        layout.setSpacing(8)
        layout.addWidget(self.titleLabel)

        source = QGridLayout()
        source.addWidget(self.modeBox, 0, 0)
        source.addWidget(self.urlEdit, 0, 1)
        source.addWidget(self.loginButton, 0, 2)
        source.addWidget(self.fetchButton, 0, 3)
        source.addWidget(self.folderEdit, 1, 0, 1, 2)
        source.addWidget(self.folderButton, 1, 2, 1, 2, Qt.AlignmentFlag.AlignRight)
        source.setColumnStretch(1, 1)
        layout.addLayout(source)

        filters = QGridLayout()
        filters.addWidget(self.searchEdit, 0, 0)
        filters.addWidget(self.selectButton, 0, 1)
        filters.addWidget(self.clearButton, 0, 2)
        filters.setColumnStretch(0, 1)
        layout.addLayout(filters)
        layout.addWidget(self.table, 1)
        layout.addWidget(self.summaryLabel)
        layout.addWidget(self.messageLabel)

        actions = QGridLayout()
        actions.addWidget(self.downloadButton, 0, 0)
        actions.addWidget(self.laterButton, 0, 1)
        actions.addWidget(self.retryButton, 0, 2)
        actions.setColumnStretch(3, 1)
        layout.addLayout(actions)

    def _bind(self):
        self.modeBox.currentIndexChanged.connect(self._onSourceChanged)
        self.urlEdit.textChanged.connect(self._onSourceChanged)
        self.urlEdit.returnPressed.connect(self.fetch)
        self.fetchButton.clicked.connect(self.fetch)
        self.loginButton.clicked.connect(self._openLogin)
        self.folderButton.clicked.connect(self._chooseFolder)
        self.searchEdit.textChanged.connect(self.proxy.setFilterFixedString)
        self.selectButton.clicked.connect(self._selectShown)
        self.clearButton.clicked.connect(self._clearSelection)
        self.model.itemChanged.connect(self._onItemChanged)
        self.downloadButton.clicked.connect(lambda: self.submit(True))
        self.laterButton.clicked.connect(lambda: self.submit(False))
        self.retryButton.clicked.connect(lambda: self.submit(True, retry=True))
        self._ipc.connected.connect(self._onConnected)
        self._ipc.disconnected.connect(self._onDisconnected)
        self._ipc.shuttingDown.connect(self._onShuttingDown)
        self._ipc.stateReceived.connect(self._onStateReceived)
        self._ipc.eventReceived.connect(self._onEventReceived)
        self.destroyed.connect(self._batchStop.set)
        QApplication.instance().aboutToQuit.connect(self._onShuttingDown)

    def _chooseFolder(self):
        folder = QFileDialog.getExistingDirectory(self, self.tr("选择保存目录"), self.folderEdit.text())
        if folder:
            self.folderEdit.setText(folder)

    @Slot()
    def _onSourceChanged(self):
        self._clearLogin()
        if self._submitting:
            self._batchStop.set()
        self._clearCatalog()
        self._render()

    def _clearCatalog(self):
        self._source = None
        self._rows.clear()
        self._selected.clear()
        self.model.removeRows(0, self.model.rowCount())
        self.searchEdit.clear()
        self.messageLabel.clear()

    def _canLogin(self):
        if self.modeBox.currentIndex() != 0:
            return False
        try:
            return parseOrigin(self.urlEdit.text().strip())[0] == "ftps"
        except ValueError:
            return False

    @Slot()
    def _openLogin(self):
        if (self._closing or not self._connected or self._listing or self._submitting
                or self._loginDialog is not None or not self._canLogin()):
            return
        if self._login is not None:
            self._clearLogin()
            self._clearCatalog()
            self._render()
            return
        dialog = FtpsLoginDialog(parseSource(self.urlEdit.text(), False), self)
        self._loginDialog = dialog
        dialog.finished.connect(self._onLoginFinished)
        dialog.open()
        self._render()

    @Slot(int)
    def _onLoginFinished(self, result):
        dialog = self._loginDialog
        self._loginDialog = None
        try:
            if (result == QDialog.DialogCode.Accepted and self._connected and not self._closing
                    and self._canLogin()):
                self._login = dialog.login
                self._clearCatalog()
        finally:
            dialog.clear()
            dialog.deleteLater()
        self._render()
        if self._login is not None:
            self.fetch()

    def _clearLogin(self):
        if self._login is not None:
            self._login.clear()
        self._login = None
        self._loginResults.clear()
        if self._loginDialog is not None:
            self._loginDialog.reject()

    @Slot()
    def fetch(self):
        if self._closing or not self._connected or self._listing or self._submitting or self._loginDialog:
            return
        self._clearCatalog()
        try:
            self._source = parseSource(self.urlEdit.text(), self.modeBox.currentIndex() == 1)
        except ValueError as error:
            self.messageLabel.setText(str(error))
            return
        self.messageLabel.setText(self.tr("正在获取文件清单…"))
        self._listing = True
        self._render()
        self._runner.submit(
            fetchCatalog(self._ipc, self._source, self._login),
            done=self._onCatalog, failed=self._onCatalogFailed, owner=self,
        )

    def _key(self, entry):
        return self._source, entry.path, entry.url

    def _catalogResults(self):
        return self._loginResults if self._login is not None else self._results

    def _onCatalog(self, entries):
        self._listing = False
        if self._closing or self._source is None:
            self._render()
            return
        if entries is None:
            self.messageLabel.setText(self.tr("获取 FTPS 清单失败，请检查登录信息、目录权限或连接。"))
            self._render()
            return
        with self._updating():
            for entry in entries:
                item = QStandardItem(entry.path)
                item.setToolTip(entry.path)
                item.setCheckable(True)
                size = QStandardItem(self.tr("未知") if entry.size is None else toReadableSize(entry.size))
                status = QStandardItem()
                for cell in (item, size, status):
                    cell.setEditable(False)
                row = CollectionRow(entry, item, status, self._catalogResults().get(self._key(entry)))
                self._rows.append(row)
                self.model.appendRow([item, size, status])
                self._setRow(row)
        self.messageLabel.setText("" if entries else self.tr("此链接没有可选文件。"))
        self._render()

    def _onCatalogFailed(self, error):
        self._listing = False
        if not self._closing:
            if self._source is not None:
                text = (self.tr("获取 FTPS 清单失败。") if self._login is not None
                        else self.tr("获取清单失败：{}").format(str(error)))
                self.messageLabel.setText(text)
            self._render()

    def _task(self, row):
        return self._tasks.get(row.result.taskId, {}) if row.result and row.result.taskId else {}

    def _canRetry(self, row):
        if row.result is None:
            return False
        if row.result.taskId:
            task = self._task(row)
            return task.get("status") == "failed" and bool(task.get("outputPath"))
        return bool(row.result.error) and not row.result.isUncertain

    def _canSelect(self, row):
        return row.result is None or self._canRetry(row)

    def _setRow(self, row):
        result, task = row.result, self._task(row)
        state = task.get("status")
        detail = result.error if result else ""
        if state == "failed":
            error = task.get("lastError")
            if self._login is None and isinstance(error, dict):
                detail = detail or error.get("message", "")
            status = self.tr("下载失败")
        elif result and result.isUncertain and not state:
            status = self.tr("待核对")
        elif result and result.taskId:
            status = {
                "completed": self.tr("已完成"),
                "paused": self.tr("已暂停"),
                "waiting": self.tr("等待下载"),
                "running": self.tr("下载中"),
                "probing": self.tr("正在解析"),
                "finalizing": self.tr("正在校验或保存"),
            }.get(state, self.tr("已创建任务"))
        elif result:
            status = self.tr("创建失败")
        else:
            status = self.tr("已勾选") if row.item.checkState() == Qt.CheckState.Checked else self.tr("未勾选")
        if detail:
            status = self.tr("{}：{}").format(status, detail)
        row.status.setText(status)
        row.status.setToolTip(status)
        canSelect = self._canSelect(row)
        row.item.setCheckable(canSelect)
        if not canSelect:
            self._selected.discard(row.item.row())
            row.item.setData(None, Qt.ItemDataRole.CheckStateRole)

    @contextmanager
    def _updating(self):
        self._updatingRows = True
        try:
            yield
        finally:
            self._updatingRows = False

    def _onItemChanged(self, item):
        if self._updatingRows or item.column() != 0:
            return
        index = item.row()
        if item.checkState() == Qt.CheckState.Checked and self._canSelect(self._rows[index]):
            if len(self._selected) >= MAX_BATCH:
                with self._updating():
                    item.setCheckState(Qt.CheckState.Unchecked)
                self.messageLabel.setText(self.tr("一次最多勾选 {} 项。").format(MAX_BATCH))
                return
            self._selected.add(index)
        else:
            self._selected.discard(index)
        with self._updating():
            self._setRow(self._rows[index])
        self._render()

    def _selectShown(self):
        indexes = set(self._selected)
        for row in range(self.proxy.rowCount()):
            index = self.proxy.mapToSource(self.proxy.index(row, 0)).row()
            if self._canSelect(self._rows[index]):
                indexes.add(index)
        if len(indexes) > MAX_BATCH:
            self.messageLabel.setText(self.tr("筛选结果超过每批上限（{} 项），请缩小范围。").format(MAX_BATCH))
            return
        self._setSelection(indexes)

    def _clearSelection(self):
        self._setSelection(set())

    def _setSelection(self, indexes):
        with self._updating():
            for index in self._selected ^ indexes:
                state = Qt.CheckState.Checked if index in indexes else Qt.CheckState.Unchecked
                self._rows[index].item.setCheckState(state)
                self._setRow(self._rows[index])
        self._selected = indexes
        self._render()

    def submit(self, autoStart, *, retry=False):
        if (self._closing or not self._connected or self._submitting or self._listing
                or self._source is None or self._loginDialog):
            return
        jobs = []
        folder = self.folderEdit.text().strip()
        for index in sorted(self._selected):
            row = self._rows[index]
            if (retry and not self._canRetry(row)) or (not retry and row.result is not None):
                continue
            task = self._task(row)
            taskId = row.result.taskId if row.result else ""
            if not taskId and not folder:
                self.messageLabel.setText(self.tr("请选择保存目录。"))
                return
            categoryId = None
            if not taskId and cfg.isCategoryEnabled.value:
                categoryId = self._categoryService.matchByName(row.entry.parts[-1])
            shouldStart = row.result.autoStart if row.result else autoStart
            jobs.append(CollectionJob(index, row.entry, categoryId, shouldStart, taskId, task.get("outputPath", "")))
        if not jobs or len(jobs) > MAX_BATCH:
            return
        self._batchStop.clear()
        self._submitting = True
        self.messageLabel.setText(self.tr("正在提交 {} 项…").format(len(jobs)))
        self._render()
        self._runner.submit(
            submitBatch(self._ipc, self._source, jobs, folder, self._batchStop, self._login),
            done=lambda results: self._onBatch(results, len(jobs)),
            failed=self._onBatchFailed,
            owner=self,
        )

    def _onBatch(self, results, count):
        self._submitting = False
        if self._closing:
            return
        if self._source is None:
            self._render()
            return
        with self._updating():
            for result in results:
                row = self._rows[result.index]
                row.result = result
                self._catalogResults()[self._key(row.entry)] = result
                self._setRow(row)
        failed = sum(bool(result.error) for result in results)
        self.messageLabel.setText(
            self.tr("已确认 {} 项，失败或待核对 {} 项，未提交 {} 项。").format(
                len(results) - failed, failed, count - len(results),
            )
        )
        self._render()

    def _onBatchFailed(self, error):
        self._submitting = False
        if not self._closing:
            text = (self.tr("提交中断，请核对任务列表。") if self._login is not None or self._source is None
                    else self.tr("提交中断，请核对任务列表：{}").format(str(error)))
            self.messageLabel.setText(text)
            self._render()

    @Slot(str, object, object)
    def _onEventReceived(self, kind, data, revision):
        if kind == "TaskSnapshot":
            self._onStateReceived(data)

    @Slot(object)
    def _onStateReceived(self, data):
        if self._closing or not isinstance(data, dict) or not isinstance(data.get("tasks"), list):
            return
        previous = self._tasks
        fields = ("status", "lastError", "outputPath")
        self._tasks = {
            task["taskId"]: {field: task.get(field) for field in fields}
            for task in data["tasks"] if isinstance(task, dict) and isinstance(task.get("taskId"), str)
        }
        changed = False
        with self._updating():
            for row in self._rows:
                if row.result and row.result.taskId and previous.get(row.result.taskId, {}) != self._task(row):
                    self._setRow(row)
                    changed = True
        if changed:
            self._render()

    @Slot(str, str)
    def _onConnected(self, daemonId, appVersion):
        if not self._closing:
            self._connected = True
            self._render()

    @Slot(str)
    def _onDisconnected(self, reason):
        self._connected = False
        if self._submitting:
            self._batchStop.set()
        if self._login is not None or self._loginDialog is not None:
            self._clearLogin()
            self._clearCatalog()
        if not self._closing:
            self.messageLabel.setText(self.tr("下载服务已断开。"))
            self._render()

    @Slot()
    def _onShuttingDown(self):
        self._closing = True
        self._onDisconnected("")
        self._render()

    def _render(self):
        isBusy = self._listing or self._submitting or self._loginDialog is not None
        isReady = self._connected and not self._closing and not isBusy
        for widget in (self.modeBox, self.urlEdit):
            widget.setEnabled(not self._closing and not self._submitting)
        for widget in (self.folderEdit, self.folderButton, self.table):
            widget.setEnabled(not self._closing and not isBusy)
        self.searchEdit.setEnabled(not self._closing)
        self.fetchButton.setEnabled(isReady and bool(self.urlEdit.text().strip()))
        canLogin = self._canLogin()
        self.loginButton.setVisible(canLogin)
        self.loginButton.setEnabled(isReady and canLogin)
        self.loginButton.setText(self.tr("退出登录") if self._login is not None else self.tr("登录 FTPS"))
        self.selectButton.setEnabled(not self._closing and not isBusy and bool(self._rows))
        self.clearButton.setEnabled(not self._closing and not isBusy and bool(self._selected))
        canCreate = any(self._rows[index].result is None for index in self._selected)
        self.downloadButton.setEnabled(isReady and canCreate)
        self.laterButton.setEnabled(isReady and canCreate)
        self.retryButton.setEnabled(isReady and any(self._canRetry(self._rows[index]) for index in self._selected))
        self.summaryLabel.setText(self.tr("{} 个文件，已勾选 {} 项").format(len(self._rows), len(self._selected)))
