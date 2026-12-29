from __future__ import annotations

from pathlib import Path
from typing import Any
from uuid import uuid4

from app.config.cfg import currentOutputFolder
from app.models.task import SpecialFileSize, TaskError, TaskFile, TaskOptions, TaskStatus
from app.platform.filesystem import toSafeFilename
from app.rs_bridge.protocol import mapTaskStatus, toUiError

PROVIDER_PACKS = {
    "direct": "http_pack", "github": "github_pack", "hugging_face": "huggingface_pack",
    "ftp": "ftp_pack", "ed2k": "ed2k_pack", "torrent": "bittorrent_pack",
    "zip": "zip_pack", "media": "ffmpeg_pack",
}
HTTP_PROVIDERS = {"direct", "github", "hugging_face"}


class RsTask:
    """UI projection of a Rust daemon TaskSummary / DraftSummary with stable identity."""

    canSeed: bool = False
    isSeeding: bool = False
    isOutputFolder: bool = False
    hasOutputFile: bool = True

    def __init__(
        self,
        taskId: str,
        *,
        name: str = "download",
        url: str = "",
        packId: str = "http_pack",
        outputFolder: Path | None = None,
        fileSize: int = SpecialFileSize.UNKNOWN,
        headers: dict[str, str] | None = None,
        subworkerCount: int = 8,
        draftId: str | None = None,
        isDraft: bool = False,
        conflictPolicy: str | None = None,
    ) -> None:
        self.taskId = taskId
        self.name = toSafeFilename(name, fallback="download")
        self.url = url
        self.packId = packId

        self.status: TaskStatus = TaskStatus.WAITING
        self.rawStatus: str = "waiting"
        self.isTransitioning: bool = False
        self.createdAt: int = 0
        self.completedAt: int = 0

        self.outputFolder: Path = Path(outputFolder) if outputFolder is not None else currentOutputFolder()
        self._outputPath: str = str(self.outputFolder / self.name)
        self.fileSize: int = int(fileSize) if fileSize else int(SpecialFileSize.UNKNOWN)

        self.category: str | None = None
        self.checksums: dict[str, str] = {}
        self.files: list[TaskFile] | None = None
        self.torrentOptions: dict[str, Any] | None = None
        self.lastError: TaskError | None = None

        self.canPause: bool = True
        self.canOpenFile: bool = False
        self.canOpenFolder: bool = True
        self.isDraft: bool = isDraft
        self.canEdit: bool = isDraft

        self.headers: dict[str, str] = dict(headers or {})
        self.subworkerCount: int = int(subworkerCount or 8)
        self.draftId: str | None = draftId
        self.draftReason: str = ""
        self.generation: int = 1
        self.provider: str = "direct"
        self.activeRoute: str = "direct"
        self.supportsRange: bool = True
        self.etaSecs: int | None = None
        self.activeWorkers: int = 0
        self.requestedWorkers: int = int(subworkerCount or 8)
        self.segments: list[dict[str, Any]] = []
        self.conflictPolicy: str | None = conflictPolicy
        self.source: str = ""

        self._progress: float = 0.0
        self._speedBps: int = 0
        self._receivedBytes: int = 0

    @property
    def outputPath(self) -> str:
        if self.isDraft:
            return str(self.outputFolder / self.name)
        return self._outputPath or str(self.outputFolder / self.name)

    def applySummary(self, summary: dict[str, Any]) -> bool:
        """Update in place from a TaskSummary dict; returns True if metadata changed."""
        prevMeta = (
            self.name,
            self.url,
            str(self.outputFolder),
            self._outputPath,
            self.fileSize,
            self.completedAt,
            self.rawStatus,
            self.generation,
            self.canPause,
            self.category,
            self.canEdit,
            str(self.lastError) if self.lastError else "",
        )

        if "name" in summary and summary["name"]:
            self.name = str(summary["name"])
        if "sourceUrl" in summary:
            self.url = str(summary["sourceUrl"] or "")
        if "outputFolder" in summary and summary["outputFolder"]:
            self.outputFolder = Path(summary["outputFolder"])
        if "outputPath" in summary and summary["outputPath"]:
            self._outputPath = str(summary["outputPath"])
        elif summary.get("outputFolder") and summary.get("name"):
            self._outputPath = str(self.outputFolder / self.name)

        self.provider = str(summary.get("provider") or "direct")
        self.packId = PROVIDER_PACKS.get(self.provider, "http_pack")
        self.activeRoute = str(summary.get("activeRoute") or "direct")

        rawStatus = str(summary.get("status") or "waiting")
        self.rawStatus = rawStatus
        self.status, self.isTransitioning = mapTaskStatus(rawStatus)

        self._progress = float(summary.get("progress") or 0.0)
        self._receivedBytes = int(summary.get("receivedBytes") or 0)
        self._speedBps = int(summary.get("speedBps") or 0)
        rawFileSize = summary.get("fileSize")
        self.fileSize = int(rawFileSize) if (rawFileSize is not None and int(rawFileSize) > 0) else int(SpecialFileSize.UNKNOWN)
        self.etaSecs = summary.get("etaSecs")

        self.activeWorkers = int(summary.get("activeWorkers") or 0)
        requested = int(summary.get("requestedWorkers") or self.requestedWorkers or 8)
        self.requestedWorkers = requested
        self.subworkerCount = requested

        newGeneration = int(summary.get("generation") or self.generation)
        if newGeneration > self.generation:
            self.checksums.clear()
        self.generation = newGeneration

        self.supportsRange = bool(summary.get("supportsRange", True))
        self.category = str(summary.get("categoryId") or "")
        self.canPause = False if self.isTransitioning else bool(summary.get("canPause", False))
        self.canEdit = (
            not self.isTransitioning
            and self.status != TaskStatus.COMPLETED
            and self.provider in HTTP_PROVIDERS
        )
        self.canOpenFile = bool(summary.get("canOpenFile", self.status == TaskStatus.COMPLETED))
        self.canOpenFolder = bool(summary.get("canOpenFolder", True))
        self.createdAt = int(summary.get("createdAt") or self.createdAt or 0)
        self.completedAt = int(summary.get("completedAt") or 0)
        if "headers" in summary and isinstance(summary["headers"], dict):
            self.headers = {str(k): str(v) for k, v in summary["headers"].items()}
        if "segments" in summary and isinstance(summary["segments"], list):
            self.segments = list(summary["segments"])
        self.lastError = toUiError(summary.get("lastError"))

        curMeta = (
            self.name,
            self.url,
            str(self.outputFolder),
            self._outputPath,
            self.fileSize,
            self.completedAt,
            self.rawStatus,
            self.generation,
            self.canPause,
            self.category,
            self.canEdit,
            str(self.lastError) if self.lastError else "",
        )
        return curMeta != prevMeta

    def currentSnapshot(self) -> tuple[float, int, int]:
        return (self._progress, self._speedBps, self._receivedBytes)

    def setName(self, name: str) -> None:
        self.name = toSafeFilename(name, fallback=self.name or "download")
        if self.isDraft:
            self._outputPath = str(self.outputFolder / self.name)

    def setOptions(self, options: dict[str, Any]) -> None:
        newFolder = options.get("outputFolder")
        if isinstance(newFolder, (str, Path)) and str(newFolder):
            self.outputFolder = Path(newFolder)
            if self.isDraft:
                self._outputPath = str(self.outputFolder / self.name)
        if self.provider in HTTP_PROVIDERS and options.get("subworkerCount"):
            workers = int(options["subworkerCount"])
            self.subworkerCount = workers
            self.requestedWorkers = workers
        if self.provider in HTTP_PROVIDERS and isinstance(options.get("headers"), dict):
            self.headers = {str(k): str(v) for k, v in options["headers"].items()}
        if "category" in options:
            self.category = options["category"]
        if "conflictPolicy" in options:
            self.conflictPolicy = options["conflictPolicy"]

    def toDisplayPath(self, file: Any) -> str:
        return getattr(file, "relativePath", self.name)

    def setSelection(self, selectedIndexes: set[int]) -> None:
        if not self.isDraft or self.provider != "torrent" or not self.files:
            raise TaskError("{detail}", detail="只能在新建种子任务时选择文件")
        if not selectedIndexes or not selectedIndexes.issubset({file.index for file in self.files}):
            raise TaskError("{detail}", detail="请选择有效的种子文件")
        for file in self.files:
            file.selected = file.index in selectedIndexes
        self.fileSize = sum(file.size for file in self.files if file.selected)

    def __hash__(self) -> int:
        return hash(self.taskId)

    @classmethod
    def fromSummary(cls, summary: dict[str, Any]) -> RsTask:
        task = cls(str(summary["taskId"]), isDraft=False)
        task.applySummary(summary)
        return task

    @classmethod
    def fromProbe(cls, url: str, probe: dict[str, Any], options: TaskOptions | None = None) -> RsTask:
        folder = options.outputFolder if options is not None else currentOutputFolder()
        headers = dict(options.headers) if options is not None else {}
        workers = options.subworkerCount if options is not None else 8
        rawSize = probe.get("fileSize")
        size = int(rawSize) if (rawSize is not None and int(rawSize) > 0) else int(SpecialFileSize.UNKNOWN)
        provider = str(probe.get("provider") or "direct")
        task = cls(
            taskId=f"probe_{uuid4().hex}",
            name=str(probe.get("filename") or "download"),
            url=url,
            packId=PROVIDER_PACKS.get(provider, "http_pack"),
            outputFolder=folder,
            fileSize=size,
            headers=headers if provider in HTTP_PROVIDERS else {},
            subworkerCount=workers if provider in HTTP_PROVIDERS else 1,
            isDraft=True,
        )
        task.provider = provider
        task.activeRoute = str(probe.get("activeRoute") or "direct")
        task.supportsRange = bool(probe.get("supportsRange", True))
        return task

    @classmethod
    def fromDraft(cls, draft: dict[str, Any]) -> RsTask:
        rawSize = draft.get("fileSize")
        size = int(rawSize) if (rawSize is not None and int(rawSize) > 0) else int(SpecialFileSize.UNKNOWN)
        provider = str(draft.get("provider") or "direct")
        task = cls(
            taskId=str(draft.get("taskId") or draft["draftId"]),
            name=str(draft.get("suggestedName") or "download"),
            url=str(draft.get("url") or ""),
            packId=PROVIDER_PACKS.get(provider, "http_pack"),
            outputFolder=Path(draft["outputFolder"]) if draft.get("outputFolder") else currentOutputFolder(),
            fileSize=size,
            headers={str(k): str(v) for k, v in (draft.get("headers") or {}).items()},
            subworkerCount=int(draft.get("workers") or 8),
            draftId=str(draft["draftId"]),
            isDraft=True,
        )
        task.provider = provider
        if provider not in HTTP_PROVIDERS:
            task.headers.clear()
        task.supportsRange = bool(draft.get("supportsRange", True))
        task.createdAt = int(draft.get("createdAt") or 0)
        task.source = str(draft.get("source") or "")
        task.draftReason = str(draft.get("reason") or "")
        return task
