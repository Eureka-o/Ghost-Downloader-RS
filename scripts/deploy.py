from __future__ import annotations

import argparse
import ast
import importlib.util
import os
import shutil
import subprocess
import sys
import xml.etree.ElementTree as ET
from collections import deque
from collections.abc import Iterable, Mapping
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO))

from app.config.constants import AUTHOR, BUILD_VERSION, VERSION, YEAR

# Do not bundle QtPdf or virtual keyboard plugins/DLLs.
PLATFORM_EXCLUDED_DLLS = {
    "win32": ["PySide6/qt-plugins/imageformats/qpdf.dll", "qt6pdf.dll"],
}

# Banned legacy Python backend packages that must never enter the RS UI closure.
BANNED_BACKEND_PACKAGES = {
    "aioftp",
    "certifi",
    "desktop_notifier",
    "libtorrent",
    "qrcode",
    "uvloop",
    "websockets",
    "winloop",
    "winrt",
    "wreq",
}

# Legacy Python core/updater modules replaced by the Rust daemon (excluded from Nuitka closure).
EXCLUDED_LEGACY_MODULES = {
    "app.client",
    "app.engine",
    "app.install",
    "app.loader",
    "app.sources",
    "app.update",
    "app.services.aria2_rpc",
    "app.services.browser_service",
    "app.services.feature_service",
    "app.services.name_conflict_queue",
    "app.services.task_service",
    "app.services.update_service",
    "app.services.websocket_stream",
    "app.view.components.progress_toast",
    "app.view.dialogs.pack_info",
    "app.view.dialogs.release_info",
    "app.view.shell.tray",
    "app.view.windows.oobe_window",
}

EXTRA_INCLUDE_MODULES = [
    "concurrent.futures",
    "ctypes",
    "ctypes.wintypes",
    "hashlib",
    "json",
    "urllib.parse",
    "zipfile",
]


def _isTypeCheckingGuard(test: ast.expr) -> bool:
    return (isinstance(test, ast.Name) and test.id == "TYPE_CHECKING") or (
        isinstance(test, ast.Attribute) and test.attr == "TYPE_CHECKING"
    )


def _typeCheckingImportIds(tree: ast.Module) -> set[int]:
    ids: set[int] = set()
    for stmt in tree.body:
        if isinstance(stmt, ast.If) and _isTypeCheckingGuard(stmt.test):
            for node in ast.walk(stmt):
                if isinstance(node, (ast.Import, ast.ImportFrom)):
                    ids.add(id(node))
    return ids


def _resolveLocalAppModule(dotted: str) -> Path | None:
    parts = dotted.split(".")
    if not parts or parts[0] != "app":
        return None
    base = REPO.joinpath(*parts)
    py_file = base.with_suffix(".py")
    if py_file.is_file():
        return py_file
    init_file = base / "__init__.py"
    if init_file.is_file():
        return init_file
    return None


def _resolveRelativeImport(current_file: Path, level: int, module: str | None) -> str | None:
    rel = current_file.relative_to(REPO)
    pkg_parts = list(rel.parts[:-1]) if current_file.name != "__init__.py" else list(rel.parts[:-1])
    if level > len(pkg_parts):
        return None
    base_parts = pkg_parts[: len(pkg_parts) - (level - 1)] if level > 1 else pkg_parts
    if module:
        base_parts = [*base_parts, *module.split(".")]
    return ".".join(base_parts) if base_parts else None


def findReachableAppFiles(entry: Path) -> list[Path]:
    """Walk the AST import graph of local `app.*` modules starting from entry."""
    visited: set[Path] = set()
    queue: deque[Path] = deque([entry.resolve()])

    while queue:
        current = queue.popleft()
        if current in visited or not current.is_file():
            continue
        visited.add(current)

        tree = ast.parse(current.read_text(encoding="utf-8"), filename=str(current))
        typeCheckingIds = _typeCheckingImportIds(tree)

        candidates: set[str] = set()
        for node in ast.walk(tree):
            if id(node) in typeCheckingIds:
                continue
            if isinstance(node, ast.Import):
                for alias in node.names:
                    candidates.add(alias.name)
            elif isinstance(node, ast.ImportFrom):
                if node.level == 0 and node.module:
                    base_mod = node.module
                elif node.level > 0:
                    base_mod = _resolveRelativeImport(current, node.level, node.module)
                else:
                    base_mod = None
                if not base_mod:
                    continue
                candidates.add(base_mod)
                for alias in node.names:
                    if alias.name != "*":
                        candidates.add(f"{base_mod}.{alias.name}")

        for mod in candidates:
            # Also visit parent packages so package __init__.py files are scanned.
            parts = mod.split(".")
            if parts[0] != "app":
                continue
            if any(".".join(parts[:i]) in EXCLUDED_LEGACY_MODULES for i in range(1, len(parts) + 1)):
                continue
            for idx in range(1, len(parts) + 1):
                sub = ".".join(parts[:idx])
                if sub in EXCLUDED_LEGACY_MODULES:
                    continue
                resolved = _resolveLocalAppModule(sub)
                if resolved is not None and resolved.resolve() not in visited:
                    queue.append(resolved.resolve())

    return sorted(visited)


def findQfwModules(
    files: Iterable[Path],
    packageExports: Mapping[str, Mapping[str, str]],
) -> set[str]:
    modules: set[str] = set()
    for source in files:
        tree = ast.parse(source.read_text(encoding="utf-8"), filename=str(source))
        typeCheckingIds = _typeCheckingImportIds(tree)
        for node in ast.walk(tree):
            if id(node) in typeCheckingIds:
                continue
            if isinstance(node, ast.Import):
                for alias in node.names:
                    if alias.name == "qfluentwidgets" or alias.name.startswith("qfluentwidgets."):
                        raise ValueError(
                            f"{source}:{node.lineno}: use 'from qfluentwidgets import ...' instead of 'import {alias.name}'"
                        )
            elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
                module = node.module
                if module != "qfluentwidgets" and not module.startswith("qfluentwidgets."):
                    continue
                exports = packageExports.get(module)
                for alias in node.names:
                    if alias.name == "*":
                        raise ValueError(
                            f"{source}:{node.lineno}: wildcard import from {module} breaks tree-shaking"
                        )
                    if exports is not None:
                        target = exports.get(alias.name)
                        if target is not None:
                            modules.add(target)
                            continue
                        candidate = f"{module}.{alias.name}"
                        if candidate in packageExports or importlib.util.find_spec(candidate) is not None:
                            modules.add(candidate)
                            continue
                        raise ValueError(
                            f"{source}:{node.lineno}: unknown qfluentwidgets symbol {module}.{alias.name}"
                        )
                    if importlib.util.find_spec(module) is None:
                        raise ValueError(f"{source}:{node.lineno}: unknown qfluentwidgets module {module}")
                    modules.add(module)
    return modules


def findIncludes() -> tuple[list[str], list[str]]:
    from qfluentwidgets._symbols import PACKAGE_EXPORTS

    entry = REPO / "Ghost-Downloader-UI.py"
    if not entry.is_file():
        raise FileNotFoundError(f"UI entry script not found: {entry}")

    reachableFiles = findReachableAppFiles(entry)
    qfwModules = findQfwModules(reachableFiles, PACKAGE_EXPORTS)

    # Ensure every reachable local app module and extra stdlib module is included.
    appModules: set[str] = set()
    for path in reachableFiles:
        if path == entry:
            continue
        rel = path.relative_to(REPO)
        if rel.name == "__init__.py":
            dotted = ".".join(rel.parts[:-1])
        else:
            dotted = ".".join((*rel.parts[:-1], rel.stem))
        if dotted:
            appModules.add(dotted)

    modules = sorted(appModules | set(EXTRA_INCLUDE_MODULES) | qfwModules)
    return [], modules


def buildArgs() -> list[str]:
    if sys.platform != "win32":
        raise SystemExit("Ghost-Downloader-RS deploy.py currently targets Windows x64 only.")

    includePackages, includeModules = findIncludes()
    from qfluentwidgets._rc import RCC_PATH as QFW_RCC_PATH

    args = [
        sys.executable,
        "-m",
        "nuitka",
        "--standalone",
        "--windows-console-mode=disable",
        "--plugin-enable=pyside6",
        *(f"--include-package={package}" for package in includePackages),
        *(f"--include-module={module}" for module in includeModules),
        *(f"--nofollow-import-to={module}" for module in sorted(EXCLUDED_LEGACY_MODULES | BANNED_BACKEND_PACKAGES)),
        "--report=dist/compilation-report.xml",
        "--include-data-files=app/assets/resources.rcc=app/assets/resources.rcc",
        f"--include-data-files={QFW_RCC_PATH}=qfluentwidgets/_rc/resource.rcc",
        "--include-data-files=app/assets/logo.ico=app/assets/logo.ico",
        "--include-data-files=app/assets/logo.png=app/assets/logo.png",
        "--include-data-dir=app/assets/file_icons=app/assets/file_icons",
        *(f"--noinclude-dlls={path}" for path in PLATFORM_EXCLUDED_DLLS["win32"]),
        "--assume-yes-for-downloads",
        "--msvc=latest",
        "--windows-icon-from-ico=app/assets/logo.ico",
        "--output-filename=Ghost-Downloader-UI.exe",
        "--company-name=Eureka-o",
        "--product-name=Ghost-Downloader-RS",
        f"--file-version={BUILD_VERSION}",
        f"--product-version={BUILD_VERSION}",
        "--file-description=Ghost-Downloader-RS Fluent UI",
        f"--copyright=Copyright (C) {YEAR} {AUTHOR}",
        "--output-dir=dist",
        "Ghost-Downloader-UI.py",
    ]
    return args


def resolveRustExecutable(explicit: str | None) -> Path:
    candidates: list[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    candidates.extend(
        [
            REPO / "rust" / "target" / "x86_64-pc-windows-msvc" / "release" / "Ghost-Downloader-RS.exe",
            REPO / "rust" / "target" / "release" / "Ghost-Downloader-RS.exe",
            REPO / "rust" / "target" / "x86_64-pc-windows-gnu" / "release" / "Ghost-Downloader-RS.exe",
        ]
    )
    for path in candidates:
        resolved = path if path.is_absolute() else (REPO / path)
        if resolved.is_file():
            return resolved
    raise FileNotFoundError(
        "Could not locate built Ghost-Downloader-RS.exe. Checked:\n"
        + "\n".join(f"  - {c}" for c in candidates)
    )


def verifyCompilationReport(report_path: Path) -> None:
    if not report_path.is_file():
        return
    tree = ET.parse(report_path)
    root = tree.getroot()
    found_banned: set[str] = set()
    for module in root.iter("module"):
        name = module.attrib.get("name", "")
        top = name.split(".")[0]
        if top in BANNED_BACKEND_PACKAGES:
            found_banned.add(name)
    if found_banned:
        raise RuntimeError(
            f"Banned legacy backend modules leaked into UI build: {sorted(found_banned)}"
        )


def stageDistribution(rust_exe: Path) -> Path:
    ui_dist = REPO / "dist" / "Ghost-Downloader-UI.dist"
    final_dist = REPO / "dist" / "Ghost-Downloader-RS.dist"

    if not ui_dist.is_dir():
        raise FileNotFoundError(f"Expected Nuitka output directory not found: {ui_dist}")

    if final_dist.exists():
        shutil.rmtree(final_dist)
    shutil.move(str(ui_dist), str(final_dist))

    shutil.copy2(rust_exe, final_dist / "Ghost-Downloader-RS.exe")

    for doc_name in ("LICENSE", "THIRD-PARTY-NOTICES.txt"):
        doc_path = REPO / doc_name
        if doc_path.is_file():
            shutil.copy2(doc_path, final_dist / doc_name)

    ui_exe = final_dist / "Ghost-Downloader-UI.exe"
    daemon_exe = final_dist / "Ghost-Downloader-RS.exe"
    if not ui_exe.is_file() or not daemon_exe.is_file():
        raise RuntimeError(
            f"Incomplete distribution in {final_dist}: ui={ui_exe.is_file()}, daemon={daemon_exe.is_file()}"
        )

    print(f"Staged Ghost-Downloader-RS v{VERSION} distribution at {final_dist}")
    return final_dist


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build and stage Ghost-Downloader-RS Windows distribution.")
    parser.add_argument("--rust-exe", default=None, help="Path to built Ghost-Downloader-RS.exe")
    parser.add_argument("--skip-rust-stage", action="store_true", help="Only build Nuitka UI without staging Rust exe")
    parser.add_argument("--dry-run", action="store_true", help="Print resolved Nuitka command and exit")
    parsed = parser.parse_args(argv)

    os.chdir(REPO)
    args = buildArgs()

    if parsed.dry_run:
        print(" ".join(args))
        return 0

    rust_exe = None if parsed.skip_rust_stage else resolveRustExecutable(parsed.rust_exe)
    print("Running Nuitka:", " ".join(args))
    result = subprocess.run(args)
    if result.returncode != 0:
        return result.returncode

    verifyCompilationReport(REPO / "dist" / "compilation-report.xml")

    if rust_exe is not None:
        stageDistribution(rust_exe)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
