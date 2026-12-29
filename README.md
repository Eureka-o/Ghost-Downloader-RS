# Ghost-Downloader-RS

**Ghost-Downloader-RS** is a fork of [XiaoYouChR/Ghost-Downloader-3](https://github.com/XiaoYouChR/Ghost-Downloader-3) (GPL-3.0) that keeps the PySide6 Fluent Widgets desktop UI while replacing the resident download engine and background tray service with a low-memory Rust daemon.

## Architecture

```text
Ghost-Downloader-RS.exe (Rust, desktop instance)
├── Native Win32 Fluent system tray (embedded logo.ico, hideable) & single-instance mutex
├── Multi-segment HTTP/HTTPS download engine (Range + single .ghostdl.part + .ghd resume)
├── GitHub 21-mirror & HuggingFace mirror acceleration (DPAPI-protected Bearer token)
├── Official Browser Extension WebSocket v2 server (ports 14370/24370/34370/44370/38370)
├── Aria2 JSON-RPC compatibility server & ghostdownloader:// protocol wake registration
├── User/Portable data storage modes (default downloads: %USERPROFILE%\Downloads)
├── Idle auto-exit (15 seconds by default for new desktop profiles)
└── Named Pipe IPC v2 server (\\.\pipe\GhostDownloaderRS.Ipc.<user>)
        │
        │  Spawned on demand
        ▼
Ghost-Downloader-UI.exe (PySide6-Fluent-Widgets, exits on background close)
├── app/rs_bridge/ (overlapped Win32 Named Pipe IPC + service/config/task adapters)
└── MSFluentWindow, TaskPage, TaskCard, TaskDraftDialog, TaskDrawer, SettingPage
```

## Features (v0.2.5)

Download the [Windows x64 installer and SHA-256 checksums](https://github.com/Eureka-o/Ghost-Downloader-RS/releases/latest). See the [Chinese guide](docs/Ghost-Downloader-RS-使用说明.txt) and [release notes](docs/releases/v0.2.5.md).

- **In-place upgrades.** Run Setup over an existing registered installation. It verifies the old bundle, asks both the desktop and agent processes in that installation to save their progress and exit, and replaces the program files. Keep the original installation directory. For file-only extraction, use a new empty folder.
- **Desktop navigation.** The sidebar follows the upstream 4.7.3 layout. File selection, media and tool management are available from the feature market. New Task loads torrent metadata without importing the legacy Python installer.
- **Agent downloads.** Recognized CLI callers share a separate headless process. Closing the last caller leaves active downloads running. The process exits after 60 idle seconds.

- **Download scheduling.** Fresh profiles request eight initial connections with a 512 KiB minimum segment. Existing settings are preserved. The scheduler accounts for file size, site feedback and global capacity. Task details show the active route, workers and segments.
- **Single-file HTTP recovery.** Workers write to their assigned offsets in one partial file. A progress map records confirmed ranges. When a server ignores Range, the downloader can compare existing bytes and fill gaps. The completed file is renamed in place without a full-file merge. A crash can lose progress since the last successful checkpoint.
- **File selection.** Browse and filter GitHub directories and releases, Hugging Face repositories, FTP/FTPS directories and remote ZIP entries. Queue selected files or retry individual failures. Torrent selection requires the relevant peer settings.
- **Media and download tools.** Inspect supported HTTPS playlists or public video pages, choose the output format and manage optional tools. Importing a local tool requires an independently obtained SHA-256 digest.

- **HTTP/HTTPS multi-segment downloads**: Range probing, adaptive worker scheduling, single-file offset writes (`.ghostdl.part` + `.ghostdl.ghd`), pause/resume/redownload/move-to-front/remove, speed limiting, conflict policy (`RENAME`/`OVERWRITE`/`ASK`/`SKIP`), and checksum verification.
- **GitHub & HuggingFace acceleration**: 21 built-in GitHub mirrors, Auto/Custom `{url}` template, latency probing, HuggingFace mirror routing, and DPAPI-protected Bearer token storage.
- **Official Browser Extension compatibility (WS v2, v3.0.2)**: pairing confirmation, token copy/regeneration, draft vs immediate takeover, non-activating standalone dialogs, and default-enabled `ghostdownloader://` wake association.
- **Settings** include tray icon visibility, browser wake association, notifications, clipboard suggestions, User/Portable storage migration and Aria2 RPC configuration.
- **Low-memory background residency**: closing the main window in background mode terminates the Python UI process, leaving `Ghost-Downloader-RS.exe` in the tray; idle auto-exit stops the daemon when no tasks, UI, or connections remain.
- **Windows x64 NSIS installer**: `scripts/Ghost-Downloader-RS.nsi` installs to `%LOCALAPPDATA%\Programs\Ghost Downloader RS` with default-enabled protocol wake registration, optional `/PORTABLE` extraction, and safe association rollback on uninstall.

## Command line

The Windows executable accepts terminal commands directly. Run `Ghost-Downloader-RS.exe help` to list them. For one HTTP(S) URL in `$url` and a destination in `$folder`, use the following PowerShell 7 example. The first command can start the background service. Add `--no-start` to `add` if the client must use an existing service.

```powershell
$exe = ".\Ghost-Downloader-RS.exe"
$added = & $exe add $url --folder $folder --conflict keep | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or !$added.result[0].taskId) { throw "Could not add download" }
$taskId = $added.result[0].taskId
$done = & $exe wait $taskId --timeout 600 --no-start | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or $done.result[0].status -ne "completed") { throw "Check task $taskId before retrying" }
$file = Join-Path $done.result[0].outputFolder $done.result[0].name
Get-Item -LiteralPath $file -ErrorAction Stop
```

`add` confirms submission. Persist the task ID and use `wait` to confirm completion. Read the final path from the completed task because `--conflict keep` can change the file name. Verify a publisher-provided digest when available.

- `waitTimeout` ends the wait and leaves the download running. Check `task ID` or repeat `wait ID` before considering a new submission.
- For a batch, exit code 1 can include both successful submissions and errors. Match `result` entries by `inputIndex` and retain all returned task IDs. Invalid command arguments return exit code 2.
- Use `--folder` for downloaded files. `--data-dir` selects service state. Explicit `--pipe` or `--data-dir` options take precedence over automatic routing.

### Which process handles a command?

Ordinary terminal downloads share the desktop queue. On a new profile, the desktop process exits after 15 seconds without active work, windows or clients. Saved `autoExitIdle` preferences survive upgrades. To override the preference when starting a stopped desktop instance, use `--auto-exit` or `--no-auto-exit`. The optional `--idle-exit-secs` sets the delay from 1 to 3600 seconds. Active downloads, verification, open windows, pending drafts, clipboard monitoring, browser connections and a running RPC listener prevent idle exit.

For default CLI endpoints the downloader checks the Windows caller chain, including common PowerShell, Python and command shell wrappers. It recognizes `codex.exe`, `codex-app-server.exe`, `claude.exe`, `gemini.exe`, `agy.exe` and `opencode.exe`. Agent tasks share a separate process and queue under `%LOCALAPPDATA%\GhostDownloaderRS\Agent`. This process has no tray, browser extension listener or RPC listener. The default `rpc-status` command always queries the desktop.

Use the same mode for `add`, `wait` and later queries. To override detection, set `GHOSTDL_MODE` to `agent` or `desktop` in the calling process. If the service has exited, omit `--no-start` when querying a saved task ID. A host application must still invoke the executable for its downloads.

### Agent lifetime

Use `agent-status` before deciding how to manage an existing Agent process. It returns JSON even when stopped. Check `defaultMode` to see which queue a plain `add` or `wait` would use. If it reports `desktop` for an automation script, set `GHOSTDL_MODE=agent` for all of its download commands. `running` and `busy` describe the Agent service. `hostDetected`, `policy` and `idleSeconds` describe this caller. `otherHolds` counts other reservations. `remainingSeconds` is the shared idle countdown, or `null` while busy or held by a live host.

| Expected work | Agent option |
| --- | --- |
| Unknown, single or burst downloads | Default `auto` counts accepted or resumed tasks per caller over the last 60 seconds at each submission. It keeps the idle process for 15 seconds for one, 120 seconds for two to four, or 300 seconds for five or more. |
| Last task | Use `wait ID --agent-keepalive exit` or call `agent-release` when finished. |
| Another step soon | Use e.g. `--agent-keepalive 90` for a 90-second idle window. The range is 1 to 3600 seconds. |
| Long, unpredictable session | Use `--agent-keepalive session` to follow a recognized host. After host exit, or without a recognized host, the fallback is 60 idle seconds. |

An explicit option overrides `GHOSTDL_AGENT_KEEPALIVE`, the default for `add` and `start`. A hold lasts until it expires, is changed or is released. Use `--agent-keepalive auto` to switch back. Keepalive options require the Agent queue. Use `GHOSTDL_AGENT_SESSION` to separate conversations within one host or to group script calls across shells (1–64 ASCII letters, digits, dots, underscores or hyphens). A valid `CODEX_THREAD_ID` is used automatically when available. This scopes lifetime decisions only. Agent tasks still share a queue.

Plain queries and waits do not extend the countdown. Neither `agent-status` nor `agent-release` starts the service. Release drops only this caller's hold. All downloads, verification and connected clients must finish, and every other hold must expire, before the Agent process can exit.

## Development & Verification

Select `speed_check` in the Windows Actions workflow to compare the packaged daemon with RS 0.2.2 and the upstream 4.7.3 HTTP engine on one loopback server. The report separates engine completion from completion with an extra OS flush. Upstream starts with the size and range capability known. RS uses IPC, probes the origin and saves checkpoints. The benchmark verifies the SHA-256 of each output after timing. Public network speeds will vary.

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
Copy-Item rust\target\x86_64-pc-windows-msvc\release\Ghost-Downloader-RS.exe ..\ghost-rs-validation\ui-build
makensis /INPUTCHARSET UTF8 /DPYTHON_EXE="$PWD\.venv\Scripts\python.exe" /DINPUT_DIR="<stage_dir>" /DOUTPUT_DIR="<out_dir>" scripts\Ghost-Downloader-RS.nsi
```

The NSIS script embeds the matching `setup-upgrade.exe` from the Rust release directory. Set `/DUPGRADE_EXE=...` if using a custom target directory. Only the daemon belongs in the UI stage.

## License & Attribution

Distributed under the **GNU General Public License v3.0 (GPL-3.0)**. See [LICENSE](LICENSE) and [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

Based on [Ghost-Downloader-3](https://github.com/XiaoYouChR/Ghost-Downloader-3) by XiaoYouChR and contributors.
