from __future__ import annotations

from pathlib import PureWindowsPath
from urllib.parse import parse_qs, unquote, urlsplit

from app.config.cfg import cfg
from app.models.task import TaskError, TaskFile, TaskOptions
from app.rs_bridge.collection import parseOrigin, parsePath
from app.rs_bridge.task import RsTask


def sourceKind(url: str) -> str:
    """Recognize explicit desktop input. Remote .torrent URLs stay ordinary HTTP downloads."""
    url = url.strip()
    lower = url.lower()
    if lower.startswith(("ftp://", "ftps://")):
        return "ftp"
    if lower.startswith("ed2k://"):
        return "ed2k"
    if lower.startswith("magnet:?"):
        return "torrent"
    if lower.endswith(".torrent"):
        path = PureWindowsPath(url)
        if lower.startswith("file:///") or (path.is_absolute() and len(path.drive) == 2):
            return "torrent"
    return "direct"


def checkSource(url: str, kind: str) -> None:
    if kind == "ftp":
        try:
            parseOrigin(url)
        except ValueError as error:
            raise TaskError("{detail}", detail=str(error)) from error
        path = urlsplit(url).path
        if not path or path.endswith("/"):
            raise TaskError("{detail}", detail="请在“选择下载”中打开 FTP 目录，或输入单个文件的链接")
    if kind == "torrent" and not cfg.torrentEnabled.value:
        raise TaskError("{detail}", detail="请先在“设置 › 点对点下载”中允许 BitTorrent 连接和上传")
    if kind == "ed2k" and not (cfg.ed2kEnabled.value and cfg.ed2kAllowUpload.value
                               and cfg.ed2kAllowIncoming.value):
        raise TaskError("{detail}", detail="请在“设置 › 点对点下载”中分别启用 eD2k、上传和入站连接")


def torrentDraft(options: TaskOptions, response: dict, preferences: dict) -> RsTask:
    items = response.get("data") if isinstance(response, dict) and response.get("type") == "FileCatalog" else None
    if not isinstance(items, list) or not items:
        raise TaskError("{detail}", detail="种子未返回文件列表")
    files = []
    for index, item in enumerate(items, start=1):
        if not isinstance(item, dict) or type(item.get("size")) is not int or not 0 <= item["size"] < 2**64:
            raise TaskError("{detail}", detail="种子文件大小无效")
        try:
            parts = parsePath(item.get("relativePath"))
        except ValueError as error:
            raise TaskError("{detail}", detail=str(error)) from error
        files.append(TaskFile(index=index, relativePath="/".join(parts), size=item["size"]))

    url = options.url
    if len(files) == 1:
        name = files[0].relativePath.rsplit("/", 1)[-1]
    elif url.lower().startswith("magnet:?"):
        name = parse_qs(urlsplit(url).query).get("dn", ["BitTorrent"])[0]
    else:
        name = PureWindowsPath(unquote(urlsplit(url).path)).stem
    task = RsTask.fromProbe(url, {"provider": "torrent", "filename": name, "supportsRange": False}, options)
    task.files = files
    task.torrentOptions = preferences
    task.isOutputFolder = len(files) > 1
    task.fileSize = sum(file.size for file in files)
    return task
