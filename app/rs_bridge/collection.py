from __future__ import annotations

import asyncio
import re
import stat
from dataclasses import dataclass, field
from pathlib import Path
from threading import Event, Lock
from unicodedata import category
from urllib.parse import urlsplit

from app.rs_bridge.ipc import IpcCommandError
from app.rs_bridge.protocol import cmdCreateTransfer, cmdTaskAction, conflictToRust

MAX_CATALOG = 4096
MAX_BATCH = 256
REQUEST_TIMEOUT_MS = 60_000
HTTP = {"http", "https"}
FTP = {"ftp", "ftps"}
DEFAULT_PORTS = {"http": 80, "https": 443, "ftp": 21, "ftps": 990}
DEVICE_NAME = re.compile(r"CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:COM|LPT)[1-9¹²³]")
SHA256 = re.compile(r"[0-9a-fA-F]{64}")
TASK_ID = re.compile(r"[A-Za-z0-9_-]{1,128}")


@dataclass
class FtpsLogin:
    source: CollectionSource
    username: str = field(repr=False)
    password: str = field(repr=False)
    _lock: Lock = field(default_factory=Lock, init=False, repr=False, compare=False)

    def payload(self, source: CollectionSource, url: str) -> dict[str, str]:
        origin = parseOrigin(source.url)
        if self.source != source or source.isArchive or origin[0] != "ftps" or parseOrigin(url) != origin:
            raise ValueError("登录信息仅适用于同源 FTPS 目录。")
        with self._lock:
            if not self.username:
                raise ValueError("FTPS 登录信息已清除。")
            return {"username": self.username, "password": self.password}

    def clear(self):
        with self._lock:
            self.username = ""
            self.password = ""


def parseLogin(source: CollectionSource, username: str, password: str) -> FtpsLogin:
    if source.isArchive or parseOrigin(source.url)[0] != "ftps":
        raise ValueError("登录仅适用于 FTPS 目录。")
    if (not username.strip() or ":" in username
            or len((username + password).encode("utf-8", errors="replace")) > 2048
            or any(category(ch) in {"Cc", "Cs"} for value in (username, password) for ch in value)):
        raise ValueError("请检查 FTPS 用户名和密码。")
    return FtpsLogin(source, username, password)


@dataclass(frozen=True)
class CollectionSource:
    url: str
    isArchive: bool

    def request(self, login: FtpsLogin | None = None):
        if login is not None:
            return "ListFiles", {"url": self.url, "ftpLogin": login.payload(self, self.url)}
        if self.isArchive:
            return "ListArchive", {"url": self.url, "headers": {}}
        return "ListFiles", {"url": self.url}


@dataclass(frozen=True)
class CollectionEntry:
    path: str
    parts: tuple[str, ...]
    url: str
    size: int | None
    sha256: str | None


@dataclass(frozen=True)
class CollectionJob:
    index: int
    entry: CollectionEntry
    categoryId: str | None
    autoStart: bool
    taskId: str = ""
    outputPath: str = ""


@dataclass(frozen=True)
class CollectionResult:
    index: int
    taskId: str = ""
    error: str = ""
    isUncertain: bool = False
    autoStart: bool = True


def parseOrigin(url: str) -> tuple[str, str, int]:
    if not isinstance(url, str) or "\\" in url or any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in url):
        raise ValueError("链接格式不正确。")
    try:
        parsed = urlsplit(url)
        host = parsed.hostname
        port = parsed.port
    except ValueError:
        raise ValueError("链接格式不正确。") from None
    if parsed.scheme not in DEFAULT_PORTS or not host or "%" in host or port == 0:
        raise ValueError("请输入有效的 HTTP、HTTPS、FTP 或 FTPS 链接。")
    if "@" in parsed.netloc:
        raise ValueError("链接中不能包含登录信息。")
    return parsed.scheme, host, DEFAULT_PORTS[parsed.scheme] if port is None else port


def parseSource(url: str, isArchive: bool) -> CollectionSource:
    url = url.strip()
    scheme, _, _ = parseOrigin(url)
    if isArchive and scheme not in HTTP:
        raise ValueError("远程 ZIP 仅支持 HTTP 或 HTTPS 链接。")
    return CollectionSource(url, isArchive)


def parsePath(path: str) -> tuple[str, ...]:
    if not isinstance(path, str) or len(path.encode("utf-8")) > 4096:
        raise ValueError("清单中存在无效的文件路径。")
    parts = tuple(path.split("/"))
    for part in parts:
        if (not part or part != part.strip().rstrip(". ") or
                len(part.encode("utf-16-le")) > 360 or
                DEVICE_NAME.fullmatch(part.split(".", 1)[0].rstrip().upper()) or
                any(ch in '<>:"\\|?*' or ord(ch) < 32 or 127 <= ord(ch) <= 159 for ch in part)):
            raise ValueError("清单中存在不安全的文件路径。")
    return parts


def parseCatalog(source: CollectionSource, response: dict) -> list[CollectionEntry]:
    data = response.get("data") if isinstance(response, dict) and response.get("type") == "FileCatalog" else None
    if not isinstance(data, list):
        raise ValueError("下载服务返回了无效的文件清单。")
    if len(data) > MAX_CATALOG:
        raise ValueError(f"清单超过 {MAX_CATALOG} 个文件，请改用范围更小的目录。")
    origin = parseOrigin(source.url)
    entries = []
    seen = set()
    for item in data:
        if not isinstance(item, dict):
            raise ValueError("下载服务返回了无效的清单条目。")
        path = item.get("relativePath")
        parts = parsePath(path)
        size, sha256 = item.get("size"), item.get("sha256")
        if size is not None and (type(size) is not int or not 0 <= size < 2**64):
            raise ValueError("清单中存在无效的文件大小。")
        if sha256 is not None and (not isinstance(sha256, str) or not SHA256.fullmatch(sha256)):
            raise ValueError("清单中存在无效的 SHA-256 校验值。")
        url = source.url if source.isArchive else item.get("url")
        if not source.isArchive:
            child = parseOrigin(url)
            if origin[0] in FTP and child != origin:
                raise ValueError("FTP 清单包含其他源的文件链接。")
            if origin[0] in HTTP and child[0] not in HTTP:
                raise ValueError("网页清单包含不受支持的文件链接。")
        key = (path, url)
        if key in seen:
            if source.isArchive:
                raise ValueError("ZIP 中存在重名条目，无法唯一定位文件。")
            continue
        seen.add(key)
        entries.append(CollectionEntry(path, parts, url, size, sha256))
    return entries


def checkOutput(root: Path, parts: tuple[str, ...]) -> Path:
    if (not root.is_absolute() or root.drive.startswith(("\\\\?\\", "\\\\.\\")) or
            any(part != part.rstrip(". ") or ":" in part for part in root.parts[1:])):
        raise ValueError("请选择有效的绝对保存目录。")
    target = root.joinpath(*parsePath("/".join(parts)))
    for path in (*reversed(target.parents), target):
        try:
            info = path.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
            raise ValueError("保存路径包含符号链接或目录联接。")
        isValid = stat.S_ISREG(info.st_mode) if path == target else stat.S_ISDIR(info.st_mode)
        if not isValid:
            raise ValueError("保存路径与现有文件或目录冲突。")
    return target


def buildTransfer(source: CollectionSource, job: CollectionJob, folder: str, login: FtpsLogin | None = None):
    entry = job.entry
    output = checkOutput(Path(folder), entry.parts)
    spec = {
        "url": entry.url,
        "filename": output.name,
        "folder": str(output.parent),
        "headers": {},
        "conflictPolicy": conflictToRust("keepBoth"),
        "autoStart": job.autoStart,
    }
    options = {}
    if login is not None:
        options["ftpLogin"] = login.payload(source, entry.url)
    if job.categoryId is not None:
        options["categoryId"] = job.categoryId
    if entry.sha256 is not None:
        options["sha256"] = entry.sha256
    if source.isArchive:
        options["zipEntry"] = entry.path
    return cmdCreateTransfer(spec, options)


async def fetchCatalog(
    ipc, source: CollectionSource, login: FtpsLogin | None = None,
) -> list[CollectionEntry] | None:
    try:
        command, data = source.request(login)
        pending = ipc.request(command, data, timeoutMs=REQUEST_TIMEOUT_MS)
        del data
        response = await asyncio.wrap_future(pending)
        return parseCatalog(source, response)
    except Exception:
        if login is None:
            raise
        # The runner logs uncaught exceptions with tracebacks.
        return None


async def submitBatch(
    ipc, source: CollectionSource, jobs: list[CollectionJob], folder: str, stopped: Event,
    login: FtpsLogin | None = None,
) -> list[CollectionResult]:
    if len(jobs) > MAX_BATCH:
        raise ValueError(f"一次最多提交 {MAX_BATCH} 项。")
    results = []
    for job in jobs:
        if stopped.is_set() or not ipc.isConnected:
            break
        try:
            if job.taskId:
                output = Path(job.outputPath)
                if not job.outputPath:
                    raise ValueError("无法确认原任务的保存路径。")
                checkOutput(output.parent, parsePath(output.name))
                command, data = cmdTaskAction(job.taskId, "resume")
            else:
                command, data = buildTransfer(source, job, folder, login)
        except (OSError, ValueError) as error:
            results.append(CollectionResult(job.index, job.taskId, str(error), autoStart=job.autoStart))
            continue
        if stopped.is_set() or not ipc.isConnected:
            break
        try:
            pending = ipc.request(command, data, timeoutMs=REQUEST_TIMEOUT_MS)
            del data
            response = await asyncio.wrap_future(pending)
            if job.taskId:
                if response.get("type") != "Ack":
                    raise ValueError
                taskId = job.taskId
            else:
                payload = response.get("data")
                taskId = payload.get("taskId") if isinstance(payload, dict) else None
                if (response.get("type") != "Created" or not isinstance(taskId, str) or
                        not TASK_ID.fullmatch(taskId) or payload.get("drafted") is not False):
                    raise ValueError
        except IpcCommandError as error:
            detail = str(error) if login is None else "FTPS 操作失败，请检查登录信息或目录权限。"
            results.append(CollectionResult(job.index, job.taskId, detail, autoStart=job.autoStart))
        except Exception:
            results.append(CollectionResult(
                job.index, job.taskId, "服务未确认操作结果，请在任务列表中核对。",
                isUncertain=True, autoStart=job.autoStart,
            ))
            break
        else:
            results.append(CollectionResult(job.index, taskId, autoStart=job.autoStart))
    return results
