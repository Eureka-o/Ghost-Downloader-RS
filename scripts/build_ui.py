r"""Build the Windows x64 UI bundle with .venv's Python 3.13.

Run: .venv\Scripts\python.exe -B scripts\build_ui.py [--output-dir PATH]
The output directory must be new. Copy its entire contents into the installer stage.
"""

from __future__ import annotations

import argparse
import importlib.metadata as metadata
import os
import platform
import shutil
import subprocess
import sys
import sysconfig
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VALIDATION = Path(os.environ.get("GHOST_WORK_DIR", REPO.parent / "ghost-rs-validation")).resolve()
TOOLS = VALIDATION / "uitools"
TOOL_VERSIONS = {
    "pyinstaller": "6.19.0",
    "pyinstaller-hooks-contrib": "2026.2",
    "altgraph": "0.17.4",
    "packaging": "26.0",
    "pefile": "2024.8.26",
    "pywin32-ctypes": "0.2.3",
    "setuptools": "80.9.0",
}
UI_NAME = "Ghost-Downloader-UI"
OMIT_WIN_RESOURCES = {"logo_macOS.png", "logo_menubar_template.png"}


def buildWindowsResources(workDir: Path, env: dict[str, str]) -> Path:
    assets = REPO / "app" / "assets"
    tree = ET.parse(assets / "resources.qrc")
    for qresource in tree.getroot().findall("qresource"):
        for elem in list(qresource.findall("file")):
            rel = (elem.text or "").strip()
            if rel in OMIT_WIN_RESOURCES:
                qresource.remove(elem)
                continue
            if "alias" not in elem.attrib:
                elem.attrib["alias"] = rel
            elem.text = str((assets / rel).resolve())
    qrcPath = workDir / "resources_win.qrc"
    rccPath = workDir / "resources.rcc"
    tree.write(qrcPath, encoding="utf-8", xml_declaration=False)
    rccExe = Path(sys.executable).parent / "pyside6-rcc.exe"
    subprocess.run(
        [str(rccExe), "--binary", "--compress-algo", "zlib", "--compress", "9",
         "-o", str(rccPath), str(qrcPath)],
        env=env, check=True,
    )
    return rccPath


def installTools(workDir: Path, env: dict[str, str]) -> Path:
    toolsDir = TOOLS / f"pyinstaller-{TOOL_VERSIONS['pyinstaller']}"
    if not toolsDir.exists():
        cacheDir = TOOLS / "uv-cache"
        installDir = workDir / "tool-install"
        uvEnv = env | {"UV_CACHE_DIR": str(cacheDir)}
        subprocess.run(
            ["uv", "--no-config", "pip", "install", "--python", sys.executable,
             "--target", str(installDir), "--link-mode", "copy", "--no-deps",
             "--only-binary", ":all:",
             *(f"{name}=={version}" for name, version in TOOL_VERSIONS.items())],
            env=uvEnv, check=True,
        )
        try:
            installDir.rename(toolsDir)
        except FileExistsError:
            # Another build installed the same pinned target first.
            pass

    installed = {dist.metadata["Name"].lower(): dist.version
                 for dist in metadata.distributions(path=[str(toolsDir)])}
    if installed != TOOL_VERSIONS:
        raise RuntimeError(f"PyInstaller tool versions at {toolsDir} differ from {TOOL_VERSIONS}: {installed}")
    print("Build tools:", ", ".join(f"{name}=={version}" for name, version in TOOL_VERSIONS.items()), flush=True)
    return toolsDir


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--output-dir", type=Path, default=VALIDATION / "ui-build",
                        help="new output directory (default: %(default)s)")
    args = parser.parse_args()
    if sys.platform != "win32" or platform.machine().upper() != "AMD64" or sys.version_info[:2] != (3, 13):
        parser.error("Windows x64 and Python 3.13 are required")
    if Path(sys.prefix).resolve() != (REPO / ".venv").resolve():
        parser.error("run this script with the repository .venv's Python")
    outputDir = args.output_dir.resolve()
    if outputDir.is_relative_to(REPO) or outputDir.is_relative_to(TOOLS / "uv-cache"):
        parser.error("choose an output directory outside the repository and tool cache")
    if outputDir.exists():
        parser.error(f"output directory already exists: {outputDir}")

    TOOLS.mkdir(parents=True, exist_ok=True)
    workDir = Path(tempfile.mkdtemp(prefix="build-", dir=TOOLS))
    tempDir = workDir / "tmp"
    tempDir.mkdir()
    env = os.environ | {
        "TEMP": str(tempDir), "TMP": str(tempDir),
        "PYINSTALLER_CONFIG_DIR": str(workDir / "cache"),
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONNOUSERSITE": "1",
    }
    toolsDir = installTools(workDir, env)
    spec = workDir / "ui.spec"
    shutil.copyfile(REPO / "scripts" / "ui.spec.in", spec)
    systemDir = Path(env["SYSTEMROOT"]) / "System32"
    qtDir = Path(sysconfig.get_path("platlib")) / "PySide6"
    condaBin = Path(sys.base_prefix) / "Library" / "bin"
    # Qt needs Windows' ICU. A Conda ICU of the same name can shadow it in hook subprocesses.
    if (condaBin / "icuuc.dll").is_file():
        (workDir / "sitecustomize.py").write_text(
            'import ctypes\nctypes.WinDLL("icuuc.dll", winmode=0x800)\n', encoding="utf-8",
        )
    dllDirs = [str(folder) for folder in (systemDir, qtDir, condaBin) if folder.is_dir()]
    env["PATH"] = os.pathsep.join([*dllDirs, env.get("PATH", "")])
    env["PYTHONPATH"] = os.pathsep.join((str(workDir), str(toolsDir)))
    env["GHOST_WIN_RESOURCES_RCC"] = str(buildWindowsResources(workDir, env))
    print(f"Building with Python {platform.python_version()} at {sys.executable}\nWork files: {workDir}", flush=True)
    subprocess.run(
        [sys.executable, "-B", "-X", "utf8", "-m", "PyInstaller", "--noconfirm",
         "--workpath", str(workDir / "work"), "--distpath", str(workDir / "dist"),
         str(spec)],
        cwd=REPO, env=env, check=True,
    )

    stagingDir = workDir / "dist" / UI_NAME
    for relative in (
        f"{UI_NAME}.exe", "python313.dll", "PySide6/Qt6Core.dll", "PySide6/Qt6Widgets.dll",
        "PySide6/plugins/platforms/qwindows.dll", "PySide6/plugins/platforms/qoffscreen.dll",
        "app/assets/resources.rcc", "app/assets/logo.ico",
        "qfluentwidgets/_rc/resource.rcc", "LICENSE", "THIRD-PARTY-NOTICES.txt",
    ):
        if not (stagingDir / relative).is_file():
            raise FileNotFoundError(f"Missing staged UI file: {relative}")

    shutil.copytree(stagingDir, outputDir)
    print(f"UI staged at {outputDir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
