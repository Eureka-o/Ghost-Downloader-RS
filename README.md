# Ghost-Downloader-RS

[Install on Windows](#install-on-windows) · [Agent setup](#agent-setup) · [中文安装与 Agent 接入](README_zh.md)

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

## Features (v0.2.7)

Download the [Windows x64 installer and SHA-256 checksums](https://github.com/Eureka-o/Ghost-Downloader-RS/releases/latest). See the [Chinese guide](docs/Ghost-Downloader-RS-使用说明.txt) and [release notes](docs/releases/v0.2.7.md).

- **In-place upgrades.** Run Setup again to reuse the installation directory and existing settings. Setup skips extraction of unchanged files, verifies the installed and replacement files, then asks that installation's desktop and Agent processes to save and exit. For file-only extraction, use a new empty folder.
- **Desktop navigation.** The sidebar follows the upstream 4.7.3 layout. The feature market opens the built-in file selection, media and tool pages. Third-party Python packs are unavailable. New Task loads torrent metadata without importing the legacy Python installer.
- **Agent downloads.** The [built-in MCP server](#mcp-and-magpie) and CLI share a headless queue separate from the desktop. Recent demand determines the default idle time of 15, 120 or 300 seconds. Agents can [choose when to exit](#agent-lifetime) or use an isolated queue.

- **Download scheduling.** Fresh profiles request eight initial connections with a 512 KiB minimum segment. Existing settings are preserved. The scheduler accounts for file size, site feedback and global capacity. Task details show the active route, workers and segments.
- **HTTP transfers.** A plain CLI download that starts immediately can reuse its own inspection result. When a server ignores Range and returns the full file, the downloader can consume that response directly. Segments write to offsets in one temporary file. After verification the file is renamed in place. Recovery uses the last checkpoint saved after the data was flushed.
- **Single-file HTTP recovery.** Workers write to their assigned offsets in one partial file. A progress map records confirmed ranges. When a server ignores Range, the downloader can compare existing bytes and fill gaps. The completed file is renamed in place without a full-file merge. A crash can lose progress since the last successful checkpoint.
- **File selection.** Browse and filter GitHub directories and releases, Hugging Face repositories, FTP/FTPS directories and remote ZIP entries. Queue selected files or retry individual failures. Torrent selection requires the relevant peer settings.
- **Media and download tools.** Inspect supported HTTPS playlists or public video pages, choose the output format and manage optional tools. Importing a local tool requires an independently obtained SHA-256 digest.

- **HTTP/HTTPS multi-segment downloads**: Range probing, adaptive worker scheduling, single-file offset writes (`.ghostdl.part` + `.ghostdl.ghd`), pause/resume/redownload/move-to-front/remove, speed limiting, conflict policy (`RENAME`/`OVERWRITE`/`ASK`/`SKIP`), and checksum verification.
- **GitHub & HuggingFace acceleration**: 21 built-in GitHub mirrors, Auto/Custom `{url}` template, latency probing, HuggingFace mirror routing, and DPAPI-protected Bearer token storage.
- **Official Browser Extension compatibility (WS v2, v3.0.3)**: pairing confirmation, token copy/regeneration, draft vs immediate takeover, non-activating standalone dialogs, and default-enabled `ghostdownloader://` wake association.
- **Settings** include tray icon visibility, browser wake association, notifications, clipboard suggestions, User/Portable storage migration and Aria2 RPC configuration.
- **Desktop auto-exit.** Closing the window in background mode lets active downloads finish. Choose the idle delay in Settings → Application → Background auto-exit (`后台自动退出`). The default is 15 seconds. Reopening the window or starting work cancels the countdown.
- **Browser downloads.** New profiles ask for confirmation by default. Magnet and eD2k links from the extension always go through desktop confirmation and the existing peer permissions. HTTP(S) CLI downloads still start with `add`.
- **Download completion.** The CLI and task summaries reserve 100% for completed files. Windows shortens long file names while preserving common compound extensions.
- **Playlists.** Media Download accepts extensionless playlist endpoints. For HLS child requests denied with HTTP 401 or 403, RS can retry once with missing public parameters such as `format=hls` or `quality=high` from a same-origin parent playlist. The media gateway still rejects credentials and signed URLs.
- **Windows x64 NSIS installer**: `scripts/Ghost-Downloader-RS.nsi` installs to `%LOCALAPPDATA%\Programs\Ghost Downloader RS` with default-enabled protocol wake registration, optional `/PORTABLE` extraction, and safe association rollback on uninstall.

## Install on Windows

On Windows 10 or 11 x64, download the `Windows-x64-Setup.exe` asset from the [latest stable release](https://github.com/Eureka-o/Ghost-Downloader-RS/releases/latest). Check its SHA-256 against `SHA256SUMS.txt`, then run Setup. A new installation defaults to `%LOCALAPPDATA%\Programs\Ghost Downloader RS`.

For an upgrade, run Setup directly. It keeps the registered directory, existing shortcuts and browser association. Each Windows user keeps their RS desktop and Agent profiles, including download folders, proxy choices, mirrors and idle timeouts. If you uninstall v0.2.7 or later, the next interactive installation suggests the previous location, desktop shortcut and browser wake-up choices. Silent fresh installs and `/PORTABLE` extraction ignore those suggestions. A fresh installation still requires an empty or new folder.

### Unattended installation

An agent with permission to install or upgrade software can use PowerShell 7 below. Skip this step if RS v0.2.6 or newer is already installed. This downloads the installer once, verifies the release asset digest and runs Setup silently for the current user. Setup contains the application. New profiles follow the system proxy. An upgrade preserves explicit proxy preferences.

```powershell
$releases = 'https://github.com/Eureka-o/Ghost-Downloader-RS/releases'
$page = Invoke-WebRequest "$releases/latest" -ErrorAction Stop
$tag = $page.BaseResponse.RequestMessage.RequestUri.Segments[-1]
if ($tag -notmatch '^v\d+\.\d+\.\d+$') { throw 'Expected a stable release' }
$base = "$releases/download/$tag"
$name = "Ghost-Downloader-RS-$tag-Windows-x64-Setup.exe"
$sums = Invoke-RestMethod "$base/Ghost-Downloader-RS-$tag-SHA256SUMS.txt" -ErrorAction Stop
$entry = @($sums -split '\r?\n' | Where-Object { $_.EndsWith("  $name") })
if ($entry.Count -ne 1 -or $entry[0] -notmatch '^[0-9a-f]{64}  ') { throw 'Missing installer checksum' }
$dir = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString())) -ErrorAction Stop
$setup = Join-Path $dir.FullName $name
Invoke-WebRequest "$base/$name" -OutFile $setup -ErrorAction Stop
$hash = (Get-FileHash -LiteralPath $setup -Algorithm SHA256 -ErrorAction Stop).Hash
if ("$hash  $name" -ne $entry[0]) { throw 'Installer checksum mismatch' }
$install = Start-Process -FilePath $setup -ArgumentList '/S' -WindowStyle Hidden -Wait -PassThru -ErrorAction Stop
if ($install.ExitCode -ne 0) { throw "Setup failed with exit code $($install.ExitCode)" }
```

### Locate and verify the CLI

Run this in the **agent's own Windows shell** to find the registered installation, including custom directories. For a portable copy, set `$exe` to its absolute path instead of reading the registry. The status check does not start a download or wake a stopped service.

```powershell
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\GhostDownloaderRS'
$root = Get-ItemPropertyValue -LiteralPath $key -Name InstallLocation -ErrorAction Stop
$exe = Join-Path $root 'Ghost-Downloader-RS.exe'
if ([version](Get-Item -LiteralPath $exe -ErrorAction Stop).VersionInfo.ProductVersion -lt [version]'0.2.6') { throw 'Upgrade RS for MCP and per-download routing' }
$state = & $exe agent-status | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or !$state.result.defaultMode) { throw 'Agent status unavailable' }
$state.result
```

`defaultMode` shows where a plain `add` goes. If it is `desktop`, set `$env:GHOSTDL_MODE = 'agent'` only in the agent's download process and repeat the check. Use the same environment for each subsequent command, including retries in a fresh shell. `running: false` is expected before the first download.

## Agent setup

Install RS on the Windows machine where the agent runs commands. Append the following instruction to each client's user rules, or distribute it through your shared instructions. Keep existing rules. Substitute the full `$exe` path from the check above for `<RS_EXE>`. Start a new session so the client reloads its instructions.

```text
For HTTP(S) file downloads on Windows, prefer the Ghost Downloader RS MCP.
Call ghost_add(url, folder) once, then ghost_wait(task_id) on result[0].taskId.
Reuse the ID after timeouts. For a trusted mainland China mirror use no_proxy=true.
If MCP is unavailable, use "<RS_EXE>" and add --no-proxy for that mirror.
Set GHOSTDL_MODE=agent for each downloader process. Submit once with
add <URL> --folder <absolute-folder> --conflict keep. Parse JSON, save result[0].taskId
and run wait <taskId> --timeout 600. On timeout query or wait on the same ID.
Report success only after exit code 0, status completed and checking outputFolder + name.
Use the default auto policy for several downloads. On the final wait add
--agent-keepalive exit. Keep Git, package managers and API calls on their native tools.
```

| Client | Default user instruction file (`~` is your home directory) |
| --- | --- |
| [Codex](https://developers.openai.com/codex/guides/agents-md/) | `~/.codex/AGENTS.md` or the active `AGENTS.override.md` in Codex home |
| [Claude Code](https://code.claude.com/docs/en/memory) | `~/.claude/CLAUDE.md` |
| [Gemini CLI](https://geminicli.com/docs/cli/gemini-md/) and [Antigravity](https://antigravity.google/docs/rules/) | `~/.gemini/GEMINI.md` |
| [OpenCode](https://opencode.ai/docs/instructions/) | `~/.config/opencode/AGENTS.md` |
| [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/context/agent-instructions/README.md) | `~/.dsh/AGENTS.md` or `$DSH_HOME/AGENTS.md` when configured |
| [GitHub Copilot CLI](https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-custom-instructions) | `~/.copilot/copilot-instructions.md` |

For a single project, use the instruction file your client reads in that repository. To verify adoption, ask for a small file you can download and check that the agent reports an RS task ID and the saved path. Process detection only routes calls that reach RS. For enforced use, configure the host's download tool to call the CLI. A remote agent needs access to a Windows runner with RS installed.

### MCP and Magpie

RS v0.2.6 includes a stdio MCP server. Let the client or Magpie start `Ghost-Downloader-RS.exe mcp`. Tool discovery and status checks leave the download service stopped. The first `ghost_add` starts it. Subsequent calls run the CLI logic in the MCP process and reuse the same download queue. Closing the input stream exits the MCP process. Active transfers finish independently. No Windows startup entry is needed.

For clients with an `mcpServers` configuration, merge this entry and replace the example path with the [installed executable](#locate-and-verify-the-cli).

```json
{
  "mcpServers": {
    "ghost-downloader": {
      "command": "C:\\Users\\YOUR_NAME\\AppData\\Local\\Programs\\Ghost Downloader RS\\Ghost-Downloader-RS.exe",
      "args": ["mcp"]
    }
  }
}
```

If you manage clients with Magpie, register the server once using `$exe` from the path check. Edit the recipient list for your clients. Skip the manual JSON entry on these clients. The example keeps the absolute path local to this PC. Magpie's shared router can serve multiple clients from one MCP process.

```powershell
magpie library mcp add ghost-downloader "$exe" mcp 'agents=codex,opencode,dsh,gemini,antigravity' idle=90 call-timeout=120 --local
magpie library mcp show ghost-downloader
```

Open a new client session. Check `ghost_agent_status({})`, then call `ghost_add` with `{"url":"https://example.org/archive.zip","folder":"D:\\Downloads"}` using your actual URL and absolute folder. Keep `result[0].taskId`. Call `ghost_wait` with `{"task_id":"ID","timeout":20}`, adding `"keepalive":"exit"` on the last wait. Check `isError`, `status`, the saved path and the publisher's checksum when available. Repeat a timed-out wait with the same ID. `ghost_task` looks up a task, `ghost_probe` inspects an HTTP(S) URL on a running backend, and `ghost_agent_release` releases a hold. If an idle backend has already exited, use the CLI's `task ID` in the same Agent queue to read the saved record.

### Proxy and instance selection

New desktop and Agent profiles follow Windows or environment proxy settings. Use `--no-proxy` or `--proxy direct` for a direct HTTP(S) request, or `--proxy system` to override a saved custom proxy. These options apply to `add` and `probe`. The choice follows the transfer through retries and resume. Other downloads keep their own settings.

For public datasets, assets and libraries, an agent can prefer a trusted mainland China mirror in that region. Set `no_proxy: true` for that MCP request or pass `--no-proxy` to the CLI. For an origin retry, omit this override. Keep credentials and signed URLs on the publisher's service. Built-in GitHub and Hugging Face mirrors bypass the proxy by default. For package managers, set the mirror and direct routing only for that command.

Submit parallel downloads to the default queue first. Use `--instance build1` only when you need a separate process, pipe, settings and task history. Repeat the same name on `wait`, `task`, `agent-status` and `agent-release`, or pass `"instance":"build1"` to each MCP call. Names are case insensitive, 1–32 ASCII letters, digits, underscores or hyphens, starting with a letter or digit. Each named instance starts on demand. The default `keep` policy preserves existing files.

```powershell
$job = & $exe add $mirrorUrl --folder $folder --no-proxy --instance build1 | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or !$job.result[0].taskId) { throw 'Check the add response' }
& $exe wait $job.result[0].taskId --instance build1 --timeout 600 --agent-keepalive exit
```

## Command line

Run `& $exe help` to list commands. Use the [verified executable](#locate-and-verify-the-cli), one HTTP(S) URL in `$url` and the destination directory in `$folder`. The first command can start the service. Add `--no-start` to `add` if the client must use an existing service.

```powershell
$added = & $exe add $url --folder $folder --conflict keep | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or !$added.result[0].taskId) { throw "Could not add download" }
$taskId = $added.result[0].taskId
$done = & $exe wait $taskId --timeout 600 | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or $done.result[0].status -ne "completed") { throw "Check task $taskId before retrying" }
$file = Join-Path $done.result[0].outputFolder $done.result[0].name
Get-Item -LiteralPath $file -ErrorAction Stop
```

`add` confirms submission. Persist the task ID and use `wait` to confirm completion. Read the final path from the completed task because `--conflict keep` can change the file name. Verify a publisher-provided digest when available.

- `waitTimeout` ends the wait and leaves the download running. Check `task ID` or repeat `wait ID` before considering a new submission.
- For a batch, exit code 1 can include both successful submissions and errors. Match `result` entries by `inputIndex` and retain all returned task IDs. Invalid command arguments return exit code 2.
- Use `--folder` for downloaded files. `--data-dir` selects service state. Explicit `--pipe` or `--data-dir` options take precedence over automatic routing.

### Which process handles a command?

Ordinary terminal downloads share the desktop queue. Background auto-exit is enabled on new profiles. Under Settings → Application you can turn it off or set the delay from 1 to 3600 seconds. The default is 15 seconds. The timer starts after the last window closes and all queued transfers, verification and file writes finish. A minimized window, an active CLI client, pending drafts, clipboard monitoring and a running RPC listener keep the desktop process alive. An idle browser extension can reconnect after a wake-up.

Upgrades preserve `autoExitIdle` and `idleExitSecs`. To override them for one desktop launch, use `--auto-exit` or `--no-auto-exit` and optionally `--idle-exit-secs 30` when starting a stopped instance. Choosing **Quit** explicitly exits the application. The desktop timer does not affect the Agent queue. Use `--version`, `--help` or `-h` to inspect the executable without starting the desktop.

For default CLI endpoints the downloader checks the Windows caller chain, including common PowerShell, Python and command shell wrappers. It recognizes `codex.exe`, `codex-app-server.exe`, `claude.exe`, `gemini.exe`, `agy.exe` and `opencode.exe`. Agent tasks share a separate process and queue under `%LOCALAPPDATA%\GhostDownloaderRS\Agent`. This process has no tray, browser extension listener or RPC listener. The default `rpc-status` command always queries the desktop.

Use the same mode for `add`, `wait` and later queries. To override detection, set `GHOSTDL_MODE` to `agent` or `desktop` in the calling process. If the service has exited, omit `--no-start` when querying a saved task ID. A host application must still invoke the executable for its downloads.

### Agent lifetime

`agent-status` returns a JSON `result` object even when stopped. `defaultMode` shows which queue a plain `add` or `wait` would use. `running` and `busy` describe the Agent service. `hostDetected`, `policy` and `idleSeconds` describe this caller. `otherHolds` counts other reservations. `remainingSeconds` is the shared idle countdown, or `null` while busy or held by a live host.

| Expected work | Agent option |
| --- | --- |
| Unknown, single or burst downloads | Default `auto` counts accepted or resumed tasks per caller over the last 60 seconds at each submission. It keeps the idle process for 15 seconds for one, 120 seconds for two to four, or 300 seconds for five or more. |
| Last task | Use `wait ID --agent-keepalive exit` or call `agent-release` when finished. |
| Another step soon | Use e.g. `--agent-keepalive 90` for a 90-second idle window. The range is 1 to 3600 seconds. |
| Long, unpredictable session | Use `--agent-keepalive session` to follow a recognized host. After host exit, or without a recognized host, the fallback is 60 idle seconds. |

An explicit option overrides `GHOSTDL_AGENT_KEEPALIVE`, the default for `add` and `start`. A hold lasts until it expires, is changed or is released. Use `--agent-keepalive auto` to switch back. Keepalive options require the Agent queue. Use `GHOSTDL_AGENT_SESSION` to separate conversations within one host or to group script calls across shells (1–64 ASCII letters, digits, dots, underscores or hyphens). A valid `CODEX_THREAD_ID` is used automatically when available. This scopes lifetime decisions only. Agent tasks still share a queue.

Plain queries and waits do not extend the countdown. Neither `agent-status` nor `agent-release` starts the service. Release drops only this caller's hold. All downloads, verification and connected clients must finish, and every other hold must expire, before the Agent process can exit.

## Development & Verification

Select `speed_check` in the Windows Actions workflow to compare the packaged daemon with RS 0.2.5 and the upstream 4.7.3 HTTP engine on one loopback server. Compare `defaults` and `previous` for the two RS versions with their shipped settings. The report separates engine completion from completion with an extra OS flush. Upstream starts with the size and range capability known. RS uses IPC, probes the origin and saves checkpoints. Timing starts at the first payload request, including any complete response sent in place of a requested range. The benchmark verifies the SHA-256 of each output after timing. Public network speeds will vary.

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
