from __future__ import annotations

import re
from pathlib import PureWindowsPath

from PySide6.QtWidgets import QFileDialog, QHBoxLayout
from qfluentwidgets import BodyLabel, CheckBox, LineEdit, MessageBoxBase, PushButton, SubtitleLabel


TOOL_FILES = {
    "ffmpeg": ("ffmpeg.exe", "ffprobe.exe"),
    "yt-dlp": ("yt-dlp.exe",),
    "aria2c": ("aria2c.exe",),
    "kelpie": ("kelpie.exe",),
    "deno": ("deno.exe",),
}


class ToolImportDialog(MessageBoxBase):
    def __init__(self, tool, parent=None):
        super().__init__(parent)
        self.titleLabel = SubtitleLabel(self.tr("导入本地工具"), self)
        self.helpLabel = BodyLabel(self.tr("选择包含以下文件的本地目录，并分别输入从独立可信来源获得的 SHA-256。"), self)
        self.folderEdit = LineEdit(self)
        self.browseButton = PushButton(self.tr("选择目录"), self)
        self.hashEdits = {name: LineEdit(self) for name in TOOL_FILES[tool]}
        self.confirmBox = CheckBox(self.tr("我已独立核对目录和每个文件的 SHA-256，确认导入"), self)
        self._initWidget()
        self._initLayout()
        self._bind()

    def _initWidget(self):
        self.widget.setMinimumWidth(520)
        self.helpLabel.setWordWrap(True)
        self.folderEdit.setPlaceholderText(self.tr("本地目录的绝对路径"))
        for name, edit in self.hashEdits.items():
            edit.setPlaceholderText(self.tr("{} 的 SHA-256（64 位十六进制）").format(name))
        self.yesButton.setText(self.tr("确认导入"))
        self.cancelButton.setText(self.tr("取消"))
        self.yesButton.setEnabled(False)

    def _initLayout(self):
        folder = QHBoxLayout()
        folder.addWidget(self.folderEdit, 1)
        folder.addWidget(self.browseButton)
        self.viewLayout.addWidget(self.titleLabel)
        self.viewLayout.addWidget(self.helpLabel)
        self.viewLayout.addLayout(folder)
        for edit in self.hashEdits.values():
            self.viewLayout.addWidget(edit)
        self.viewLayout.addWidget(self.confirmBox)

    def _bind(self):
        self.browseButton.clicked.connect(self._selectFolder)
        self.folderEdit.textChanged.connect(self._onInputChanged)
        for edit in self.hashEdits.values():
            edit.textChanged.connect(self._onInputChanged)
        self.confirmBox.stateChanged.connect(self._updateReady)

    def _selectFolder(self):
        folder = QFileDialog.getExistingDirectory(self, self.tr("选择工具所在目录"), self.folderEdit.text())
        if folder:
            self.folderEdit.setText(folder)

    def _onInputChanged(self, *_):
        self.confirmBox.setChecked(False)
        self._updateReady()

    def _updateReady(self, *args):
        folder = PureWindowsPath(self.folderEdit.text().strip())
        ready = folder.is_absolute() and len(folder.drive) == 2 and self.confirmBox.isChecked()
        ready = ready and all(re.fullmatch(r"[0-9a-fA-F]{64}", edit.text().strip()) for edit in self.hashEdits.values())
        self.yesButton.setEnabled(bool(ready))

    def action(self):
        return {"type": "import", "directory": self.folderEdit.text().strip(),
                "sha256": {name: edit.text().strip() for name, edit in self.hashEdits.items()}}
