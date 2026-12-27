# Ghost-Downloader-RS

**Ghost-Downloader-RS** is a fork of [XiaoYouChR/Ghost-Downloader-3](https://github.com/XiaoYouChR/Ghost-Downloader-3) (GPL-3.0) that keeps the PySide6 Fluent Widgets desktop UI while replacing the resident download engine and background tray service with a low-memory Rust daemon.

## Architecture

```text
Ghost-Downloader-RS.exe (Rust, resident)
├── Native Win32 Fluent system tray (embedded logo.ico, hideable) & single-instance mutex
├── Multi-segment HTTP/HTTPS download engine (Range + single .ghostdl.part + .ghd resume)
├── GitHub 21-mirror & HuggingFace mirror acceleration (DPAPI-protected Bearer token)
├── Official Browser Extension WebSocket v2 server (ports 14370/24370/34370/44370/38370)
├── Aria2 JSON-RPC compatibility server & ghostdownloader:// protocol wake registration
├── User/Portable data storage modes (default downloads: %USERPROFILE%\Downloads)
├── Idle auto-exit (MagicDeck idle policy when no tasks, UI, or active connections remain)
└── Named Pipe IPC v2 server (\\.\pipe\GhostDownloaderRS.Ipc.<user>)
        │
        │  Spawned on demand
        ▼
Ghost-Downloader-UI.exe (PySide6-Fluent-Widgets, exits on background close)
├── app/rs_bridge/ (overlapped Win32 Named Pipe IPC + service/config/task adapters)
└── MSFluentWindow, TaskPage, TaskCard, TaskDraftDialog, TaskDrawer, SettingPage
```

## Features (v0.2.1)

- **HTTP/HTTPS multi-segment downloads**: Range probing, adaptive worker scheduling, single-file offset writes (`.ghostdl.part` + `.ghostdl.ghd`), pause/resume/redownload/move-to-front/remove, speed limiting, conflict policy (`RENAME`/`OVERWRITE`/`ASK`/`SKIP`), and checksum verification.
- **GitHub & HuggingFace acceleration**: 21 built-in GitHub mirrors, Auto/Custom `{url}` template, latency probing, HuggingFace mirror routing, and DPAPI-protected Bearer token storage.
- **Official Browser Extension compatibility (WS v2, v3.0.2)**: pairing confirmation, token copy/regeneration, draft vs immediate takeover, non-activating standalone dialogs, and default-enabled `ghostdownloader://` wake association.
- **Official UI parity in `SettingPage`**: system tray icon visibility (`hideTrayIcon`), browser wake association (`Associations`), notifications (`noticeMode`/`notifyComplete`/`noticeSound`), clipboard listener & inspect (`clipboardSuggestions`/`clipboardInspect`), User/Portable data storage migration (`StorageStatus`/`SwitchStorage`), and Aria2 RPC configuration (`RpcStatus`/`ConfigureRpc`).
- **Low-memory background residency**: closing the main window in background mode terminates the Python UI process, leaving `Ghost-Downloader-RS.exe` in the tray; idle auto-exit stops the daemon when no tasks, UI, or connections remain.
- **Windows x64 NSIS installer**: `scripts/Ghost-Downloader-RS.nsi` installs to `%LOCALAPPDATA%\Programs\Ghost Downloader RS` with default-enabled protocol wake registration, optional `/PORTABLE` extraction, and safe association rollback on uninstall.

## Development & Verification

### Rust Daemon

```powershell
cargo test --manifest-path rust/Cargo.toml --workspace
cargo build --manifest-path rust/Cargo.toml --release -p ghostdl-daemon
```

### Python UI Bridge & Headless Qt Tests

```powershell
$env:QT_QPA_PLATFORM = "offscreen"
$env:PYTHONUTF8 = "1"
$testRoot = "D:\Desktop\tmp\ghost-rs-validation\rust-temp\qt-test"
New-Item -ItemType Directory -Path "$testRoot\data","$testRoot\local","$testRoot\roaming" -Force | Out-Null
$env:GHOSTDL_DATA_DIR = "$testRoot\data"
$env:LOCALAPPDATA = "$testRoot\local"
$env:APPDATA = "$testRoot\roaming"
.\.venv\Scripts\python.exe -B -c "import ctypes, pytest, sys; ctypes.WinDLL('icuuc.dll', winmode=0x800); sys.exit(pytest.main(sys.argv[1:]))" tests_rs -q -p no:cacheprovider --basetemp "$testRoot\pytest"
```

### Packaging (Windows x64)

```powershell
cargo build --manifest-path rust/Cargo.toml --release --target x86_64-pc-windows-msvc -p ghostdl-daemon
.\.venv\Scripts\python.exe -B scripts\build_ui.py --output-dir ..\ghost-rs-validation\ui-build
makensis /INPUTCHARSET UTF8 /DPYTHON_EXE="$PWD\.venv\Scripts\python.exe" /DINPUT_DIR="<stage_dir>" /DOUTPUT_DIR="<out_dir>" scripts\Ghost-Downloader-RS.nsi
```

## License & Attribution

Distributed under the **GNU General Public License v3.0 (GPL-3.0)**. See [LICENSE](LICENSE) and [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

Based on [Ghost-Downloader-3](https://github.com/XiaoYouChR/Ghost-Downloader-3) by XiaoYouChR and contributors.
