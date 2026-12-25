# Ghost-Downloader-RS

**Ghost-Downloader-RS** is a fork of [XiaoYouChR/Ghost-Downloader-3](https://github.com/XiaoYouChR/Ghost-Downloader-3) (GPL-3.0) that retains the original PySide6 Fluent Widgets desktop UI while replacing the resident download engine and background tray service with an ultra-low-memory Rust daemon.

## Architecture

```text
Ghost-Downloader-RS.exe (Rust, resident)
├── Native Win32 system tray (embedded official logo.ico) & single-instance mutex
├── Multi-segment HTTP/HTTPS download engine (Range + dynamic work-stealing + .ghd resume)
├── GitHub 21-mirror acceleration (auto race + custom {url} template + latency probe)
├── HuggingFace mirror acceleration (hf-mirror.com + DPAPI Bearer token + probe)
├── Official Browser Extension WebSocket v2 server (ports 14370/24370/34370/44370/38370, zero reload)
├── Config, task, draft & DPAPI secret storage (%LOCALAPPDATA%\GhostDownloaderRS)
└── Named Pipe IPC v2 server (\\.\pipe\GhostDownloaderRS.Ipc.<user>)
        │
        │  Spawned on demand
        ▼
Ghost-Downloader-UI.exe (PySide6-Fluent-Widgets, exits cleanly on background close -> 0 MB RAM)
├── app/rs_bridge/ (Win32 overlapped Named Pipe IPC + service/config/task adapters)
└── Original MSFluentWindow, TaskPage, TaskCard, TaskDraftDialog, TaskDrawer, SettingPage
```

## Migrated Scope (v0.1.0)

- **HTTP/HTTPS multi-segment downloads**: Range probing, dynamic work-stealing, `.ghd` checkpoint recovery, pause/resume/redownload/move-to-front/remove/delete-with-files, global speed limiter with preserved limit value, file conflict policy (`RENAME`/`OVERWRITE`/`ASK`/`SKIP`), and UI checksum verification.
- **GitHub & HuggingFace acceleration**: 21 built-in GitHub mirrors, Auto/Custom `{url}` template, mirror latency probing, HuggingFace mirror routing, and Windows DPAPI-protected Bearer token storage (never written to plaintext JSON).
- **Official Browser Extension compatibility (WS v2, v3.0.2)**: auto-pairing approval dialog, token copy/regeneration, draft vs immediate takeover, zero unsolicited `reload` frames, and non-activating standalone dialogs (`SW_SHOWNOACTIVATE`) that do not steal browser focus.
- **Low-memory background residency**: closing the main window in background mode terminates the Python UI process completely (`0 MB RAM`), leaving only `Ghost-Downloader-RS.exe` in the tray (EcoQoS + working-set trimming after 15 s idle).
- **Official-style Windows installer**: Inno Setup modern wizard (`scripts/Ghost-Downloader-RS.iss`) using the official `installer_logo.ico`, distinct `AppId`, Start Menu/Desktop shortcuts, and clean upgrade/uninstall shutdown.

### Deferred for Incremental Migration

BitTorrent (`libtorrent`), FTP (`aioftp`), M3U8/DASH/ffmpeg, yt-dlp, eD2k, Bilibili/arXiv/ZIP packs, and Aria2 RPC are currently disabled and excluded from the UI packaging closure.

## Development & Verification

### Rust Daemon

```powershell
cargo test --manifest-path rust/Cargo.toml --workspace
cargo build --manifest-path rust/Cargo.toml --release -p ghostdl-daemon
```

### Python UI Bridge & Headless Qt Tests

```powershell
uv sync --group dev
$env:QT_QPA_PLATFORM = "offscreen"
uv run pytest tests_rs -q
```

### Packaging (Windows x64)

```powershell
uv sync --group build --group dev
cargo build --manifest-path rust/Cargo.toml --release --target x86_64-pc-windows-msvc -p ghostdl-daemon
uv run --no-sync python scripts/deploy.py --rust-exe rust/target/x86_64-pc-windows-msvc/release/Ghost-Downloader-RS.exe
uv run --no-sync python scripts/fetch_installer_languages.py
iscc /DMyAppVersion=0.1.0 scripts/Ghost-Downloader-RS.iss
```

## License & Attribution

Distributed under the **GNU General Public License v3.0 (GPL-3.0)**. See [LICENSE](LICENSE) and [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

Based on [Ghost-Downloader-3](https://github.com/XiaoYouChR/Ghost-Downloader-3) by XiaoYouChR and contributors.
