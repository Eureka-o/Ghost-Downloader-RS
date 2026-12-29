use ghostdl_core::language::ui;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ghostdl_core::ipc::DAEMON_MUTEX_NAME;
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, AsRawSocket};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HLOCAL, HWND, LocalFree, LPARAM,
    LRESULT, WPARAM,
};
use windows_sys::Win32::Networking::WinSock::{SOL_SOCKET, SO_EXCLUSIVEADDRUSE, setsockopt};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, CRYPT_INTEGER_BLOB,
    CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::SetProcessWorkingSetSizeEx;
use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcessToken, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetProcessInformation,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIM_SETVERSION, NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
    ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW,
    GetWindowLongPtrW, IDI_APPLICATION, LoadIconW, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SW_SHOWNORMAL, SetWindowLongPtrW, TranslateMessage,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_USER,
    WNDCLASSEXW, WS_OVERLAPPED,
};

const APP_DISPLAY_NAME: &str = "Ghost Downloader RS";
const TRAY_UID: u32 = 1;
const WM_TRAY_ICON: u32 = WM_USER + 1;
const WM_TRAY_VISIBILITY: u32 = WM_USER + 2;
const WM_MONITOR_CLIPBOARD:u32=WM_USER+3;
const WM_TRAY_TIP: u32 = WM_USER + 4;

const DPAPI_ENTROPY: &[u8] = b"GhostDownloaderRS.Secrets.v1";

pub fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn path_to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

impl SingleInstanceGuard {
    /// Returns `Ok(Some(guard))` if this process acquired the daemon mutex,
    /// or `Ok(None)` if another daemon instance already holds it.
    pub fn acquire(agent: bool, instance: Option<&str>) -> Result<Option<Self>, String> {
        let name = match (agent, instance) {
            (true, Some(name)) => to_wide(&format!("{DAEMON_MUTEX_NAME}.Agent.Instance.{name}")),
            (true, None) => to_wide(&format!("{DAEMON_MUTEX_NAME}.Agent")),
            (false, _) => to_wide(DAEMON_MUTEX_NAME),
        };
        unsafe {
            let handle = CreateMutexW(null(), 0, name.as_ptr());
            if handle.is_null() {
                return Err(format!(
                    "CreateMutexW failed: {}",
                    io::Error::last_os_error()
                ));
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return Ok(None);
            }
            Ok(Some(Self { handle }))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

pub fn random_bytes(buf: &mut [u8]) -> Result<(), String> {
    if buf.is_empty() {
        return Ok(());
    }
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(format!("BCryptGenRandom failed: 0x{status:08x}"));
    }
    Ok(())
}

pub fn generate_url_safe_token(byte_len: usize) -> String {
    let mut buf = vec![0u8; byte_len.max(18)];
    if random_bytes(&mut buf).is_err() {
        // Fallback only if BCrypt fails unexpectedly; mix time and pid.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        let mut x = now ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        for b in &mut buf {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *b = (x >> 56) as u8;
        }
    }
    URL_SAFE_NO_PAD.encode(buf)
}

pub fn generate_id(prefix: &str) -> String {
    let mut buf = [0u8; 12];
    let _ = random_bytes(&mut buf);
    format!("{prefix}_{}", URL_SAFE_NO_PAD.encode(buf))
}

pub fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let mut in_blob = CRYPT_INTEGER_BLOB {
        cbData: plaintext.len() as u32,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let mut entropy = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &mut in_blob,
            null(),
            &mut entropy,
            null_mut(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(format!(
            "CryptProtectData failed: {}",
            io::Error::last_os_error()
        ));
    }
    let result = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let vec = slice.to_vec();
        LocalFree(out_blob.pbData as HLOCAL);
        vec
    };
    Ok(result)
}

pub fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let mut in_blob = CRYPT_INTEGER_BLOB {
        cbData: ciphertext.len() as u32,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let mut entropy = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &mut in_blob,
            null_mut(),
            &mut entropy,
            null_mut(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(format!(
            "CryptUnprotectData failed: {}",
            io::Error::last_os_error()
        ));
    }
    let result = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let vec = slice.to_vec();
        LocalFree(out_blob.pbData as HLOCAL);
        vec
    };
    Ok(result)
}

// std::fs can create the partial file even when its checkpoint suffix puts
// the full path beyond MAX_PATH. MoveFileExW needs an extended path too.
fn move_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::path::{Component, Prefix};
    let wide = path_to_wide(path);
    if wide.len() <= 260 {
        return Ok(wide);
    }
    // Normalize separators and relative components before entering the
    // verbatim namespace. Do not resolve symlinks or require a destination.
    let full = std::path::absolute(path)?;
    let mut wide = path_to_wide(&full);
    if let Some(Component::Prefix(prefix)) = full.components().next() {
        match prefix.kind() {
            Prefix::Disk(_) => {
                wide.splice(..0, r"\\?\".encode_utf16());
            }
            Prefix::UNC(..) => {
                wide.splice(..2, r"\\?\UNC\".encode_utf16());
            }
            _ => {}
        }
    }
    Ok(wide)
}

pub fn atomic_replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = move_path(src)?;
    let dst_w = move_path(dst)?;
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Atomically moves `src` to `dst` without overwriting an existing destination file.
pub fn move_file_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = move_path(src)?;
    let dst_w = move_path(dst)?;
    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[test]
fn move_paths_keep_short_and_verbatim_names_and_expand_long_unc_paths() {
    let short = Path::new(r"C:\downloads\short.zip");
    assert_eq!(move_path(short).unwrap(), path_to_wide(short));
    let part = format!(r"{}\{}", "dir".repeat(50), "资料".repeat(70));
    for (plain, extended) in [
        (format!(r"C:\{part}"), format!(r"\\?\C:\{part}")),
        (format!(r"\\server\share\{part}"), format!(r"\\?\UNC\server\share\{part}")),
    ] {
        let expected = path_to_wide(Path::new(&extended));
        assert_eq!(move_path(Path::new(&plain)).unwrap(), expected);
        assert_eq!(move_path(Path::new(&extended)).unwrap(), expected);
    }
}

pub fn set_sparse_file(file: &std::fs::File) -> bool {
    let mut bytes_returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as HANDLE,
            FSCTL_SET_SPARSE,
            null(),
            0,
            null_mut(),
            0,
            &mut bytes_returned,
            null_mut(),
        )
    };
    ok != 0
}

pub fn set_exclusive_addr_use(socket: &socket2::Socket) -> io::Result<()> {
    let val: i32 = 1;
    let rc = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&val as *const i32).cast::<u8>(),
            size_of::<i32>() as i32,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Owned Windows SECURITY_DESCRIPTOR for per-user protected named-pipe DACL.
pub struct PipeSecurity {
    sd: PSECURITY_DESCRIPTOR,
}

impl PipeSecurity {
    pub fn current_user_only() -> Result<Self, String> {
        let sddl = match current_user_sid_string() {
            Ok(sid) => format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"),
            Err(_) => "D:P(A;;GA;;;CO)(A;;GA;;;SY)(A;;GA;;;BA)".to_string(),
        };
        let wide = to_wide(&sddl);
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(format!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(Self { sd })
    }

    pub fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: 0,
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            unsafe {
                LocalFree(self.sd as HLOCAL);
            }
        }
    }
}

fn current_user_sid_string() -> Result<String, String> {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(format!(
                "OpenProcessToken failed: {}",
                io::Error::last_os_error()
            ));
        }
        let mut needed: u32 = 0;
        let _ = GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return Err("GetTokenInformation returned size 0".to_string());
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast::<c_void>(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return Err(format!(
                "GetTokenInformation failed: {}",
                io::Error::last_os_error()
            ));
        }
        let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
        let mut sid_ptr: *mut u16 = null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr) == 0 || sid_ptr.is_null() {
            return Err(format!(
                "ConvertSidToStringSidW failed: {}",
                io::Error::last_os_error()
            ));
        }
        let mut len = 0usize;
        while *sid_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_ptr, len);
        let sid_str = String::from_utf16_lossy(slice);
        LocalFree(sid_ptr as HLOCAL);
        Ok(sid_str)
    }
}

const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
const ES_CONTINUOUS: u32 = 0x8000_0000;

pub fn set_keep_awake(active: bool) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }
    let flags = if active {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    unsafe {
        let _ = SetThreadExecutionState(flags);
    }
}

pub fn set_efficiency_mode(enabled: bool) {
    let state = if enabled {
        PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        }
    } else {
        PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: 0,
            StateMask: 0,
        }
    };
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

pub fn trim_working_set() {
    unsafe {
        let proc_handle = GetCurrentProcess();
        if K32EmptyWorkingSet(proc_handle) == 0 {
            let _ = SetProcessWorkingSetSizeEx(proc_handle, usize::MAX, usize::MAX, 0);
        }
    }
}

pub fn open_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(ui("文件不存在").to_string());
    }
    let op = to_wide("open");
    let file_w = path_to_wide(path);
    let rc = unsafe {
        ShellExecuteW(
            null_mut(),
            op.as_ptr(),
            file_w.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if rc > 32 {
        Ok(())
    } else {
        Err(ghostdl_core::ui_format!("无法打开文件 (错误码 {rc})","Could not open the file (error {rc})."))
    }
}

pub fn reveal_in_folder(path: &Path) -> Result<(), String> {
    let op = to_wide("open");
    if path.is_file() {
        let exe = to_wide("explorer.exe");
        let params = to_wide(&format!("/select,\"{}\"", path.display()));
        let rc = unsafe {
            ShellExecuteW(
                null_mut(),
                op.as_ptr(),
                exe.as_ptr(),
                params.as_ptr(),
                null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if rc > 32 {
            Ok(())
        } else {
            Err(ghostdl_core::ui_format!("无法打开所在文件夹 (错误码 {rc})","Could not show the file (error {rc})."))
        }
    } else if path.is_dir() {
        let dir_w = path_to_wide(path);
        let rc = unsafe {
            ShellExecuteW(
                null_mut(),
                op.as_ptr(),
                dir_w.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if rc > 32 {
            Ok(())
        } else {
            Err(ghostdl_core::ui_format!("无法打开文件夹 (错误码 {rc})","Could not open the folder (error {rc})."))
        }
    } else {
        Err(ui("目标路径不存在").to_string())
    }
}

fn split_command_line(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

fn find_dev_ui_launch() -> Option<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors() {
            roots.push(anc.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for anc in cwd.ancestors() {
            if !roots.iter().any(|r| r == anc) {
                roots.push(anc.to_path_buf());
            }
        }
    }
    for root in roots {
        let script = root.join("Ghost-Downloader-UI.py");
        if !script.is_file() {
            continue;
        }
        let pythonw = root.join(r".venv\Scripts\pythonw.exe");
        if pythonw.is_file() {
            return Some((pythonw, script, root));
        }
        let python = root.join(r".venv\Scripts\python.exe");
        if python.is_file() {
            return Some((python, script, root));
        }
    }
    None
}

pub fn launch_ui(pipe_name: &str, data_dir: &Path) -> Result<std::process::Child, String> {
    if let Ok(raw) = std::env::var("GHOSTDL_UI_CMD") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let mut cmd = if Path::new(trimmed).exists() {
                std::process::Command::new(trimmed)
            } else {
                let parts = split_command_line(trimmed);
                if parts.is_empty() {
                    return Err("GHOSTDL_UI_CMD 为空".to_string());
                }
                let mut c = std::process::Command::new(&parts[0]);
                c.args(&parts[1..]);
                c
            };
            cmd.arg("--pipe")
                .arg(pipe_name)
                .arg("--data-dir")
                .arg(data_dir);
            return cmd
                .spawn()
                .map_err(|e| format!("启动界面程序失败 (GHOSTDL_UI_CMD): {e}"));
        }
    }

    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            let ui_exe = dir.join("Ghost-Downloader-UI.exe");
            if ui_exe.is_file() {
                return std::process::Command::new(&ui_exe)
                    .arg("--pipe")
                    .arg(pipe_name)
                    .arg("--data-dir")
                    .arg(data_dir)
                    .spawn()
                    .map_err(|e| format!("启动界面程序失败: {e}"));
            }
        }
    }

    if let Some((python, script, root)) = find_dev_ui_launch() {
        return std::process::Command::new(&python)
            .arg(&script)
            .arg("--pipe")
            .arg(pipe_name)
            .arg("--data-dir")
            .arg(data_dir)
            .current_dir(&root)
            .spawn()
            .map_err(|e| format!("启动开发界面失败: {e}"));
    }

    Err("未找到界面程序 Ghost-Downloader-UI.exe 或开发环境 Ghost-Downloader-UI.py".to_string())
}

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
    };
    let key = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = to_wide("GhostDownloaderRS");
    let status = if enabled {
        let exe = std::env::current_exe().map_err(|e| ghostdl_core::ui_format!("无法获取程序路径: {e}","Could not locate the executable. {e}"))?;
        let value = to_wide(&format!("\"{}\" --silent", exe.display()));
        unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ,
                value.as_ptr().cast(), (value.len() * 2) as u32)
        }
    } else {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) }
    };
    if status == ERROR_SUCCESS || (!enabled && status == ERROR_FILE_NOT_FOUND) {
        Ok(())
    } else {
        Err(ghostdl_core::ui_format!("更改开机自启动失败: {}","Could not change the startup setting. {}", io::Error::from_raw_os_error(status as i32)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrayCommand {
    Suggest(Option<String>),ClipboardOpen,
    OpenMain,
    NewTask,
    PauseAll,
    ResumeAll,
    OpenSettings,
    Exit,
}

#[derive(Clone, Default)]
pub struct TrayHandle {
    hwnd: Arc<AtomicIsize>,
    visible: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    monitor:Arc<AtomicBool>,
    suggestion:Arc<AtomicBool>,
    speed_bps: Arc<AtomicU64>,
    theme: Arc<AtomicU8>,
}

fn theme_to_u8(theme: ghostdl_core::config::ThemeMode) -> u8 {
    match theme {
        ghostdl_core::config::ThemeMode::Auto => 0,
        ghostdl_core::config::ThemeMode::Dark => 1,
        ghostdl_core::config::ThemeMode::Light => 2,
    }
}

fn u8_to_theme(raw: u8) -> ghostdl_core::config::ThemeMode {
    match raw {
        1 => ghostdl_core::config::ThemeMode::Dark,
        2 => ghostdl_core::config::ThemeMode::Light,
        _ => ghostdl_core::config::ThemeMode::Auto,
    }
}

fn format_tray_tip(bps: u64) -> String {
    if bps > 0 {
        format!(
            "{APP_DISPLAY_NAME}\n↓ {}",
            ghostdl_core::format::format_speed(bps)
        )
    } else {
        APP_DISPLAY_NAME.to_string()
    }
}

impl TrayHandle {
    pub fn new() -> Self {
        Self::default()
    }

    fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd.store(hwnd as isize, Ordering::SeqCst);
    }

    pub fn set_visible(&self, visible: bool) {
        if self.visible.swap(visible, Ordering::SeqCst) == visible {
            return;
        }
        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw != 0 {
            unsafe { let _ = PostMessageW(raw as HWND, WM_TRAY_VISIBILITY, 0, 0); }
        }
    }

    pub fn set_speed_bps(&self, bps: u64) {
        if self.speed_bps.swap(bps, Ordering::SeqCst) == bps {
            return;
        }
        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw != 0 && self.visible.load(Ordering::SeqCst) {
            unsafe {
                let _ = PostMessageW(raw as HWND, WM_TRAY_TIP, 0, 0);
            }
        }
    }

    pub fn set_theme(&self, theme: ghostdl_core::config::ThemeMode) {
        self.theme.store(theme_to_u8(theme), Ordering::SeqCst);
    }

    #[allow(dead_code)]
    pub fn theme(&self) -> ghostdl_core::config::ThemeMode {
        u8_to_theme(self.theme.load(Ordering::SeqCst))
    }

    pub fn monitor_clipboard(&self,enabled:bool){
        if self.monitor.swap(enabled,Ordering::SeqCst)==enabled{return;}
        let raw=self.hwnd.load(Ordering::SeqCst);
        if raw!=0{unsafe{let _=PostMessageW(raw as HWND,WM_MONITOR_CLIPBOARD,0,0);}}
    }
    pub fn set_suggestion(&self,available:bool){self.suggestion.store(available,Ordering::SeqCst);}

    pub fn request_close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(raw as HWND, WM_CLOSE, 0, 0);
            }
        }
    }

    pub fn notify_error(&self, message: &str) {
        self.notify(&ghostdl_core::language::message(message), NIIF_ERROR);
    }

    pub fn notice_target(&self)->Option<crate::notifications::SystemTarget>{
        let raw=self.hwnd.load(Ordering::SeqCst);
        (raw!=0 && self.visible.load(Ordering::SeqCst)).then(||crate::notifications::SystemTarget::new(raw as usize,TRAY_UID))
    }

    fn notify(&self, message: &str, flags: u32) {
        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw == 0 || !self.visible.load(Ordering::SeqCst) {
            return;
        }
        let mut nid: NOTIFYICONDATAW = Default::default();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = raw as HWND;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = flags;
        let title = to_wide(APP_DISPLAY_NAME);
        let title_len = title.len().min(nid.szInfoTitle.len());
        nid.szInfoTitle[..title_len].copy_from_slice(&title[..title_len]);
        let body = to_wide(message);
        let mut body_len = body.len().min(nid.szInfo.len() - 1);
        if body_len > 0 && (0xd800..=0xdbff).contains(&body[body_len - 1]) {
            body_len -= 1;
        }
        nid.szInfo[..body_len].copy_from_slice(&body[..body_len]);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

struct TrayWindowState {
    tx: UnboundedSender<TrayCommand>,
    taskbar_created_msg: u32,
    monitor:Arc<AtomicBool>,suggestion:Arc<AtomicBool>,
    clipboard:std::cell::RefCell<Option<crate::clipboard::ClipboardListener>>,
    visible: Arc<AtomicBool>,
    speed_bps: Arc<AtomicU64>,
    theme: Arc<AtomicU8>,
}

pub fn run_tray_loop(tx: UnboundedSender<TrayCommand>, handle: TrayHandle) -> Result<(), String> {
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide("GhostDownloaderRS.TrayWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            to_wide(APP_DISPLAY_NAME).as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            return Err(format!(
                "CreateWindowExW failed: {}",
                io::Error::last_os_error()
            ));
        }

        let taskbar_created_msg = RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr());
        let state = Box::new(TrayWindowState {
            tx,
            taskbar_created_msg,
            monitor:handle.monitor.clone(),suggestion:handle.suggestion.clone(),clipboard:Default::default(),
            visible: handle.visible.clone(),
            speed_bps: handle.speed_bps.clone(),
            theme: handle.theme.clone(),
        });
        let state_ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        handle.set_hwnd(hwnd);
        if handle.monitor.load(Ordering::SeqCst){let _=PostMessageW(hwnd,WM_MONITOR_CLIPBOARD,0,0);}
        // The coordinator chooses the initial state after reading the config.
        // Keep the message loop alive without showing an icon for hidden starts.
        if handle.closing.load(Ordering::SeqCst) {
            handle.request_close();
        } else if handle.visible.load(Ordering::SeqCst) {
            add_tray_icon(hwnd, handle.speed_bps.load(Ordering::SeqCst));
        }

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        remove_tray_icon(hwnd);
        handle.set_hwnd(null_mut());
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(state_ptr));
        Ok(())
    }
}

fn write_tray_tip(dst: &mut [u16; 128], bps: u64) {
    let tip = to_wide(&format_tray_tip(bps));
    let mut copy_len = tip.len().min(dst.len() - 1);
    if copy_len > 0 && (0xd800..=0xdbff).contains(&tip[copy_len - 1]) {
        copy_len -= 1;
    }
    dst[..copy_len].copy_from_slice(&tip[..copy_len]);
    dst[copy_len] = 0;
}

unsafe fn add_tray_icon(hwnd: HWND, speed_bps: u64) {
    let mut nid: NOTIFYICONDATAW = Default::default();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_ICON;
    let hinstance = unsafe { GetModuleHandleW(null()) };
    let icon = unsafe { LoadIconW(hinstance, 1usize as *const u16) };
    nid.hIcon = if !icon.is_null() {
        icon
    } else {
        unsafe { LoadIconW(null_mut(), IDI_APPLICATION) }
    };
    write_tray_tip(&mut nid.szTip, speed_bps);

    unsafe {
        if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
    }
}

unsafe fn update_tray_tip(hwnd: HWND, speed_bps: u64) {
    let mut nid: NOTIFYICONDATAW = Default::default();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_TIP;
    write_tray_tip(&mut nid.szTip, speed_bps);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = Default::default();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayWindowState;
        if !ptr.is_null() {
            let state = &*ptr;
            if msg==WM_MONITOR_CLIPBOARD || msg==WM_CLOSE || msg==WM_DESTROY{
                if let Ok(mut listener)=state.clipboard.try_borrow_mut(){
                    if msg!=WM_MONITOR_CLIPBOARD||!state.monitor.load(Ordering::SeqCst){listener.take();}
                    else if listener.is_none(){*listener=crate::clipboard::ClipboardListener::register(hwnd).ok();}
                }
                if msg==WM_MONITOR_CLIPBOARD{return 0;}
            }
            if msg==windows_sys::Win32::UI::WindowsAndMessaging::WM_CLIPBOARDUPDATE{
                if state.monitor.load(Ordering::SeqCst) && let Ok(active)=state.clipboard.try_borrow()
                    && let Some(listener)=active.as_ref(){
                    let _=state.tx.send(TrayCommand::Suggest(listener.on_update()));
                }
                return 0;
            }
            if msg == WM_TRAY_TIP {
                if state.visible.load(Ordering::SeqCst) {
                    update_tray_tip(hwnd, state.speed_bps.load(Ordering::SeqCst));
                }
                return 0;
            }
            if msg == WM_TRAY_VISIBILITY ||
                (state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg) {
                if state.visible.load(Ordering::SeqCst) {
                    add_tray_icon(hwnd, state.speed_bps.load(Ordering::SeqCst));
                } else if msg == WM_TRAY_VISIBILITY {
                    remove_tray_icon(hwnd);
                }
                return 0;
            }
            if msg == WM_TRAY_ICON && state.visible.load(Ordering::SeqCst) {
                let event = (lparam as u32) & 0xFFFF;
                match event {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT => {
                        let _ = state.tx.send(TrayCommand::OpenMain);
                        return 0;
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        crate::tray_menu::show_tray_menu(
                            hwnd,
                            &state.tx,
                            state.suggestion.load(Ordering::SeqCst),
                            u8_to_theme(state.theme.load(Ordering::SeqCst)),
                        );
                        return 0;
                    }
                    _ => {}
                }
            }
        }
        match msg {
            WM_CLOSE => {
                crate::tray_menu::close_active_menu();
                remove_tray_icon(hwnd);
                let _ = DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                crate::tray_menu::close_active_menu();
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
