from __future__ import annotations

import os
import shutil
import sys
from pathlib import Path

from PySide6.QtCore import QStandardPaths

EXECUTABLE_PATH = (
    Path(os.environ["APPIMAGE"]) if "APPIMAGE" in os.environ
    else Path(sys.argv[0]).resolve() if "__compiled__" in globals()
    else Path(sys.executable).resolve()
)

EXECUTABLE_DIR = (
    Path(sys.executable).resolve().parent
    if "__compiled__" in globals()
    else Path(__file__).resolve().parents[2]
)

APP_DIR = EXECUTABLE_DIR.parent.parent if sys.platform == "darwin" else EXECUTABLE_DIR
ASSETS_DIR = EXECUTABLE_DIR / "app" / "assets"
RESOURCES_RCC = ASSETS_DIR / "resources.rcc"


def _resolveRsDataDir() -> Path:
    override = os.environ.get("GHOSTDL_DATA_DIR", "").strip()
    if override:
        return Path(override).expanduser()
    for i, arg in enumerate(sys.argv[1:], start=1):
        if arg == "--data-dir" and i + 1 < len(sys.argv):
            return Path(sys.argv[i + 1]).expanduser()
        if arg.startswith("--data-dir="):
            return Path(arg.split("=", 1)[1]).expanduser()
    localAppData = os.environ.get("LOCALAPPDATA", "").strip()
    if localAppData:
        return Path(localAppData) / "GhostDownloaderRS"
    return Path(QStandardPaths.writableLocation(
        QStandardPaths.StandardLocation.GenericDataLocation
    )) / "GhostDownloaderRS"


RS_DATA_DIR = _resolveRsDataDir()
APP_DATA_DIR = RS_DATA_DIR / "ui"
LOGS_DIR = RS_DATA_DIR / "logs"

PORTABLE_DIR = EXECUTABLE_DIR / "GhostDownloaderRS"

SEED_FEATURES_DIR = EXECUTABLE_DIR / "features"
FEATURES_DIR = (
    SEED_FEATURES_DIR
    if "__compiled__" not in globals()
    else APP_DATA_DIR / "features"
)
USER_DATA_DIR = RS_DATA_DIR

DOWNLOAD_DIR = Path(QStandardPaths.writableLocation(
    QStandardPaths.StandardLocation.DownloadLocation
))
EXTENSION_DIR = RS_DATA_DIR / "browser_extension"


def isPortable() -> bool:
    return APP_DATA_DIR == PORTABLE_DIR


def migrate(target: Path) -> None:
    from loguru import logger
    logger.remove()
    source = APP_DATA_DIR
    target.mkdir(parents=True, exist_ok=True)
    shutil.copytree(source, target, dirs_exist_ok=True)
    if isPortable():
        source.rename(source.with_suffix(".bak"))
