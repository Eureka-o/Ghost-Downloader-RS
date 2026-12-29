use futures_util::stream::{FuturesUnordered, StreamExt};
use ghostdl_core::IPC_PROTOCOL_VERSION;
use ghostdl_core::ipc::{
    ClientFrame, ClientRole, IpcClientMsg, IpcServerMsg, ServerFrame, agent_ipc_pipe_name, default_ipc_pipe_name,
    encode_ipc_frame, validate_ipc_frame_len,
};
use std::collections::HashSet;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, ERROR_PIPE_BUSY,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindFirstFileW, FindNextFileW, SECURITY_IDENTIFICATION, SYNCHRONIZE,
    WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    EVENT_MODIFY_STATE, OpenEventW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, QueryFullProcessImageNameW, SetEvent, TerminateProcess, WaitForSingleObject,
};

#[path = "../../mcp_exit_event.rs"]
mod mcp_exit_event;

const DAEMON: &str = "Ghost-Downloader-RS.exe";
const UI: &str = "Ghost-Downloader-UI.exe";
const IPC_TIMEOUT: Duration = Duration::from_secs(3);
const GRACE_PERIOD: Duration = Duration::from_secs(20);
const TERMINATE_TIMEOUT: Duration = Duration::from_secs(5);

struct Process {
    pid: u32,
    is_daemon: bool,
    handle: OwnedHandle,
    terminate_error: Option<io::Error>,
}

impl Process {
    fn wait(&self, timeout: Duration) -> Result<bool, String> {
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), timeout.as_millis() as u32) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(format!("wait for PID {}: {}", self.pid, io::Error::last_os_error())),
        }
    }
}

pub fn stop(root: &Path) -> Result<(), String> {
    let root = root.canonicalize().map_err(|err| format!("resolve install root: {err}"))?;
    let targets = [installed_image(&root, DAEMON)?, installed_image(&root, UI)?];
    let processes = find_processes(&root, &targets)?;
    if processes.is_empty() {
        return Ok(());
    }

    if processes.iter().any(|process| process.is_daemon) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|err| format!("initialize shutdown IPC: {err}"))?;
        runtime.block_on(async {
            // The verified pipe may be unreachable or unresponsive. Always allow the
            // processes time to exit before falling back to their retained handles.
            let _ = tokio::time::timeout(IPC_TIMEOUT, request_shutdowns(&processes)).await;
        });
    }

    let deadline = Instant::now() + GRACE_PERIOD;
    for process in &processes {
        process.wait(deadline.saturating_duration_since(Instant::now()))?;
    }

    let mut termination_errors = Vec::new();
    for process in &processes {
        if process.wait(Duration::ZERO)? {
            continue;
        }
        if let Some(err) = &process.terminate_error {
            termination_errors.push(format!("cannot terminate PID {}: {err}", process.pid));
        } else if unsafe { TerminateProcess(process.handle.as_raw_handle(), 1) } == 0 {
            let err = io::Error::last_os_error();
            if !process.wait(Duration::ZERO)? {
                termination_errors.push(format!("terminate PID {}: {err}", process.pid));
            }
        }
    }

    let deadline = Instant::now() + TERMINATE_TIMEOUT;
    for process in &processes {
        if !process.wait(deadline.saturating_duration_since(Instant::now()))? {
            termination_errors.push(format!("PID {} is still running", process.pid));
        }
    }
    // A replacement process must get its own graceful shutdown attempt.
    for process in find_processes(&root, &targets)? {
        if !process.wait(Duration::ZERO)? {
            termination_errors.push(format!("installed process PID {} is running", process.pid));
        }
    }
    if termination_errors.is_empty() {
        Ok(())
    } else {
        Err(termination_errors.join("; "))
    }
}

fn installed_image(root: &Path, name: &str) -> Result<PathBuf, String> {
    let path = root.join(name);
    match path.canonicalize() {
        Ok(image)
            if image.parent().map(Path::as_os_str) == Some(root.as_os_str())
                && image.file_name().and_then(|file| file.to_str())
                    .is_some_and(|file| file.eq_ignore_ascii_case(name)) =>
        {
            Ok(image)
        }
        Ok(_) => Err(format!("{} resolves to a different executable", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(err) => Err(format!("resolve {}: {err}", path.display())),
    }
}

fn find_processes(root: &Path, targets: &[PathBuf; 2]) -> Result<Vec<Process>, String> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(format!("snapshot processes: {}", io::Error::last_os_error()));
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut has_entry = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    let mut processes = Vec::new();
    while has_entry != 0 {
        let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        if (name.eq_ignore_ascii_case(DAEMON) || name.eq_ignore_ascii_case(UI))
            && let Some(process) = open_target(entry.th32ProcessID, root, targets)?
        {
            processes.push(process);
        }
        has_entry = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
        Ok(processes)
    } else {
        Err(format!("enumerate processes: {err}"))
    }
}

fn open_target(pid: u32, root: &Path, targets: &[PathBuf; 2]) -> Result<Option<Process>, String> {
    let query_access = PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE;
    let mut handle = unsafe { OpenProcess(query_access | PROCESS_TERMINATE, 0, pid) };
    let terminate_error = if handle.is_null() {
        let err = io::Error::last_os_error();
        handle = unsafe { OpenProcess(query_access, 0, pid) };
        if handle.is_null() {
            let query_err = io::Error::last_os_error();
            if query_err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                return Ok(None);
            }
            return Err(format!("cannot verify image for PID {pid}: {query_err}"));
        }
        Some(err)
    } else {
        None
    };
    let mut process = Process {
        pid,
        handle: unsafe { OwnedHandle::from_raw_handle(handle) },
        is_daemon: false,
        terminate_error,
    };
    let mut image = vec![0u16; 32_768];
    let mut len = image.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process.handle.as_raw_handle(), 0, image.as_mut_ptr(), &mut len) } == 0 {
        let err = io::Error::last_os_error();
        if process.wait(Duration::ZERO)? {
            return Ok(None);
        }
        return Err(format!("query image for PID {pid}: {err}"));
    }
    let image = PathBuf::from(std::ffi::OsString::from_wide(&image[..len as usize]));
    if !image.is_absolute() {
        return Err(format!("image for PID {pid} is not an absolute executable path"));
    }
    let Some(name) = image.file_name().and_then(|file| file.to_str()) else {
        return Ok(None);
    };
    if !name.eq_ignore_ascii_case(DAEMON) && !name.eq_ignore_ascii_case(UI) {
        return Ok(None);
    }
    let parent = image.parent().ok_or_else(|| format!("missing image directory for PID {pid}"))?;
    // Canonical paths normalize DOS aliases and Windows spelling. Compare the
    // resulting strings exactly to respect case-sensitive Windows directories.
    let parent = match parent.canonicalize() {
        Ok(parent) => parent,
        Err(_) if process.wait(Duration::ZERO)? => return Ok(None),
        Err(err) => return Err(format!("resolve image directory for PID {pid}: {err}")),
    };
    if parent.as_os_str() != root.as_os_str() {
        return Ok(None);
    }
    let image = match image.canonicalize() {
        Ok(image) => image,
        Err(_) if process.wait(Duration::ZERO)? => return Ok(None),
        Err(err) => return Err(format!("resolve image for PID {pid}: {err}")),
    };
    if image.as_os_str() == targets[0].as_os_str() {
        process.is_daemon = true;
    } else if image.as_os_str() != targets[1].as_os_str() {
        return Ok(None);
    }
    Ok(Some(process))
}

async fn request_shutdowns(processes: &[Process]) {
    let mut pending_mcp: Vec<_> = processes.iter().filter(|p| p.is_daemon).collect();
    let mut pipes = HashSet::from([default_ipc_pipe_name(), agent_ipc_pipe_name()]);
    let mut requests: FuturesUnordered<_> = pipes
        .iter()
        .cloned()
        .map(|pipe| request_shutdown(processes, pipe))
        .collect();
    let mut scan = tokio::time::interval(Duration::from_millis(120));
    loop {
        tokio::select! {
            _ = scan.tick() => {
                if processes.iter().filter(|p| p.is_daemon).all(|p| p.wait(Duration::ZERO) == Ok(true)) {
                    return;
                }
                // MCP may still be starting. Retry only inside the existing IPC window.
                pending_mcp.retain(|process| !request_mcp_exit(process));
                // A named daemon in the process snapshot may still be opening its pipe.
                for pipe in named_agent_pipes() {
                    if pipes.insert(pipe.clone()) {
                        requests.push(request_shutdown(processes, pipe));
                    }
                }
            }
            _ = requests.next(), if !requests.is_empty() => {}
        }
    }
}

fn request_mcp_exit(process: &Process) -> bool {
    let name = mcp_exit_event::name(process.pid);
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if event.is_null() {
        return false;
    }
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    // The event is only a hint. The verified process handle still governs shutdown.
    process.wait(Duration::ZERO) == Ok(false) && unsafe { SetEvent(event.as_raw_handle()) != 0 }
}

fn named_agent_pipes() -> Vec<String> {
    let pattern: Vec<_> = r"\\.\pipe\GhostDownloaderRS.Ipc.*.Agent.Instance.*"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut entry = WIN32_FIND_DATAW::default();
    let search = unsafe { FindFirstFileW(pattern.as_ptr(), &mut entry) };
    if search == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut pipes = Vec::new();
    loop {
        let end = entry.cFileName.iter().position(|&c| c == 0).unwrap_or(entry.cFileName.len());
        if let Ok(name) = String::from_utf16(&entry.cFileName[..end]) {
            let name = name.to_ascii_lowercase();
            if is_named_agent_pipe(&name) {
                pipes.push(format!(r"\\.\pipe\{name}"));
            }
        }
        if unsafe { FindNextFileW(search, &mut entry) } == 0 {
            break;
        }
    }
    unsafe { FindClose(search) };
    pipes
}

fn is_named_agent_pipe(name: &str) -> bool {
    let Some((user, instance)) = name
        .strip_prefix("ghostdownloaderrs.ipc.")
        .and_then(|suffix| suffix.split_once(".agent.instance."))
    else {
        return false;
    };
    (1..=32).contains(&user.len())
        && user.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && instance.len() <= 32
        && instance.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && instance.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

async fn request_shutdown(processes: &[Process], pipe_name: String) -> Option<()> {
    let mut pipe = loop {
        match ClientOptions::new().security_qos_flags(SECURITY_IDENTIFICATION).open(&pipe_name) {
            Ok(pipe) => break pipe,
            Err(err)
                if matches!(err.raw_os_error(), Some(code)
                    if code == ERROR_PIPE_BUSY as i32 || code == ERROR_FILE_NOT_FOUND as i32) =>
            {
                // A cold daemon may still be loading its task records.
                if processes.iter().filter(|p| p.is_daemon).all(|p| p.wait(Duration::ZERO) == Ok(true)) {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            Err(_) => return None,
        }
    };

    // Verify the server of the very same connection used for every write.
    let mut pid = 0;
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return None;
    }
    let server = processes.iter().find(|process| process.is_daemon && process.pid == pid)?;
    if server.wait(Duration::ZERO).ok()? {
        return None;
    }

    send(
        &mut pipe,
        1,
        IpcClientMsg::Hello { client_id: "launcher".into(), role: ClientRole::Launcher },
    )
    .await?;
    let hello = read_reply(&mut pipe).await?;
    if hello.version != IPC_PROTOCOL_VERSION
        || hello.request_id != Some(1)
        || !matches!(hello.message, IpcServerMsg::HelloAck { .. })
        || server.wait(Duration::ZERO).ok()?
    {
        return None;
    }

    send(&mut pipe, 2, IpcClientMsg::ShutdownDaemon).await?;
    // Keep the connection open long enough for the daemon to consume the frame.
    let _ = read_reply(&mut pipe).await;
    Some(())
}

async fn send(pipe: &mut NamedPipeClient, request_id: u64, command: IpcClientMsg) -> Option<()> {
    let frame = encode_ipc_frame(&ClientFrame { version: IPC_PROTOCOL_VERSION, request_id, command }).ok()?;
    pipe.write_all(&frame).await.ok()?;
    pipe.flush().await.ok()
}

async fn read_reply(pipe: &mut NamedPipeClient) -> Option<ServerFrame> {
    let len = validate_ipc_frame_len(pipe.read_u32_le().await.ok()?).ok()?;
    let mut payload = vec![0; len];
    pipe.read_exact(&mut payload).await.ok()?;
    serde_json::from_slice(&payload).ok()
}

#[cfg(test)]
mod tests {
    use super::is_named_agent_pipe;

    #[test]
    fn recognizes_only_named_agent_pipes() {
        assert!(is_named_agent_pipe("ghostdownloaderrs.ipc.some_user.agent.instance.repair-2"));
        for name in [
            "ghostdownloaderrs.ipc.some_user.agent",
            "ghostdownloaderrs.ipc.some_user.agent.instance.",
            "ghostdownloaderrs.ipc.some_user.agent.instance._repair",
            "ghostdownloaderrs.ipc.some_user.agent.instance.repair.extra",
            "ghostdownloaderrs.ipc.some_user.agent.instance.repair\\extra",
            "other.ipc.some_user.agent.instance.repair",
        ] {
            assert!(!is_named_agent_pipe(name), "{name}");
        }
    }
}
