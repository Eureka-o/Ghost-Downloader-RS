"""Generate a private NSIS include for Ghost-Downloader-RS.nsi at compile time."""

import hashlib
import json
import os
import stat
import sys
from collections.abc import Iterator
from pathlib import Path

REQUIRED = ("Ghost-Downloader-RS.exe", "Ghost-Downloader-UI.exe")
UNINSTALLER = "Uninstall.exe"


def listEntries(folder: Path) -> Iterator[Path]:
    # Check directories before descending. Never silently skip an unreadable subtree.
    for entry in sorted(folder.iterdir()):
        if (
            entry.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT
            or os.path.isreserved(entry.name)
            or "$" in entry.name
        ):
            raise ValueError(f"Unsafe distribution entry: {entry}")
        yield entry
        if entry.is_dir():
            yield from listEntries(entry)


def buildManifest(source: Path, output: Path, setupFolder: Path, index: Path | None = None) -> None:
    if not source.is_dir() or source.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT:
        raise ValueError(f"Expected a distribution folder: {source}")
    source = source.resolve(strict=True)
    if not setupFolder.is_dir() or setupFolder.resolve().is_relative_to(source):
        raise ValueError("Use an existing output folder outside the distribution")
    if output.resolve().is_relative_to(source) or (index and index.resolve().is_relative_to(source)):
        raise ValueError("The build temp folder must be outside the distribution")

    folders = []
    files = []
    seen = {UNINSTALLER.casefold()}
    for path in listEntries(source):
        name = str(path.relative_to(source))
        if name.casefold() in seen:
            raise ValueError(f"Conflicting distribution entry: {name}")
        seen.add(name.casefold())
        if path.is_dir():
            folders.append(name)
            continue
        if not path.is_file():
            raise ValueError(f"Expected a regular file: {name}")
        with path.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        files.append((name, digest))

    for name in REQUIRED:
        if not any(item == name for item, _ in files):
            raise FileNotFoundError(source / name)

    # Bind repair and uninstall to this exact file set, including directory names.
    payload = [f'  !insertmacro ${{action}} "{name}" "{digest}"' for name, digest in files]
    checkFolders = [f'  !insertmacro CheckFolder "{name}"' for name in folders]
    identity = hashlib.sha256("\n".join(checkFolders + payload).encode()).hexdigest()
    maxLength = 245 - max(len(name.encode("utf-16-le")) // 2 for name in seen)
    if maxLength < 3:
        raise ValueError("Distribution contains a path too long for NSIS")

    lines = [
        f'!define PAYLOAD_ID "{identity}"',
        f"!define MAX_ROOT {maxLength}",
        "!macro CheckFolders",
        *checkFolders,
        "!macroend",
        "!macro CreateFolders",
        *(f'  CreateDirectory "$INSTDIR\\{name}"' for name in folders),
        "!macroend",
        "!macro Payload action",
        *payload,
        "!macroend",
        "!macro RemoveFolders",
        *(f'  RMDir "$INSTDIR\\{name}"' for name in reversed(folders)),
        "!macroend",
    ]
    output.write_text("\n".join(lines) + "\n", encoding="utf-8-sig")
    if index is not None:
        index.write_text(json.dumps({"folders": folders, "files": files}), encoding="utf-8")


if __name__ == "__main__":
    buildManifest(*map(Path, sys.argv[1:]))
