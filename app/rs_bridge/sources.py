from __future__ import annotations

import re
from collections.abc import Callable
from pathlib import PureWindowsPath
from urllib.parse import parse_qs, unquote, urlsplit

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
    if lower.startswith("magnet:?") or re.fullmatch(r"[a-f0-9]{40}|[a-z2-7]{32}", lower):
        return "torrent"
    if lower.endswith(".torrent"):
        path = PureWindowsPath(url)
        if lower.startswith("file:///") or (path.is_absolute() and len(path.drive) == 2):
            return "torrent"
    return "direct"


def checkSource(url: str, kind: str, isPeerAllowed: Callable[[str], bool] | None) -> None:
    if kind == "ftp":
        try:
            parseOrigin(url)
        except ValueError as error:
            raise TaskError("{detail}", detail=str(error)) from error
        path = urlsplit(url).path
        if not path or path.endswith("/"):
            raise TaskError("{detail}", detail="请在“选择下载”中打开 FTP 目录，或输入单个文件的链接")
    if kind in {"torrent", "ed2k"} and (isPeerAllowed is None or not isPeerAllowed(kind)):
        permissions = "BitTorrent 连接和上传" if kind == "torrent" else "eD2k、上传和入站连接"
        raise TaskError("{detail}", detail=f"请在“设置 › 点对点下载”中允许{permissions}，等待设置保存后重试")


def torrentDraft(options: TaskOptions, response: dict, preferences: dict) -> RsTask:
    from app.platform.filesystem import toSafeFilename

    items = response.get("data") if isinstance(response, dict) and response.get("type") == "FileCatalog" else None
    if not isinstance(items, list) or not items:
        raise TaskError("{detail}", detail="种子未返回文件列表")
    files = []
    for index, item in enumerate(items, start=1):
        if not isinstance(item, dict) or type(item.get("padding", False)) is not bool:
            raise TaskError("{detail}", detail="种子文件条目无效")
        if item.get("padding", False):
            continue
        if type(item.get("size")) is not int or not 0 <= item["size"] < 2**64:
            raise TaskError("{detail}", detail="种子文件大小无效")
        try:
            parts = parsePath(item.get("relativePath"))
        except ValueError as error:
            raise TaskError("{detail}", detail=str(error)) from error
        files.append(TaskFile(index=index, relativePath="/".join(parts), size=item["size"]))
    if not files:
        raise TaskError("{detail}", detail="种子没有可下载的文件")

    url = options.url
    root = items[0].get("torrentRoot")
    try:
        rootParts = parsePath(root) if root is not None else ()
    except ValueError:
        rootParts = ()
    root = rootParts[0] if len(rootParts) == 1 else None
    isOutputFolder = root is not None or len(items) > 1 or "/" in files[0].relativePath
    if root is not None:
        name = root
    elif not isOutputFolder:
        name = files[0].relativePath
    else:
        parsed = urlsplit(url)
        hint = (parse_qs(parsed.query).get("dn", [""])[0] if url.lower().startswith("magnet:?")
                else PureWindowsPath(unquote(parsed.path)).stem)
        name = toSafeFilename(hint, "BitTorrent")
    task = RsTask.fromProbe(url, {"provider": "torrent", "filename": name, "supportsRange": False}, options)
    task.files = files
    task.torrentOptions = preferences
    task.isOutputFolder = isOutputFolder
    task.fileSize = sum(file.size for file in files)
    return task
