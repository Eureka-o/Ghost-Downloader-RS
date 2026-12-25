use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ghostdl_core::ipc::DAEMON_MUTEX_NAME;
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, AsRawSocket};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HLOCAL, HWND, LocalFree, LPARAM,
    LRESULT, POINT, WPARAM,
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
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW, IDI_APPLICATION,
    LoadIconW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SW_SHOWNORMAL, SetForegroundWindow, SetWindowLongPtrW,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_CLOSE,
    WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_USER,
    WNDCLASSEXW, WS_OVERLAPPED,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TRAY_UID: u32 = 1;
const WM_TRAY_ICON: u32 = WM_USER + 1;

const MENU_OPEN_MAIN: u32 = 1001;
const MENU_NEW_TASK: u32 = 1002;
const MENU_PAUSE_ALL: u32 = 1003;
const MENU_RESUME_ALL: u32 = 1004;
const MENU_SETTINGS: u32 = 1005;
const MENU_EXIT: u32 = 1006;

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
    pub fn acquire() -> Result<Option<Self>, String> {
        let name = to_wide(DAEMON_MUTEX_NAME);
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

pub fn atomic_replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = path_to_wide(src);
    let dst_w = path_to_wide(dst);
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
    let src_w = path_to_wide(src);
    let dst_w = path_to_wide(dst);
    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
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
        return Err("文件不存在".to_string());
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
        Err(format!("无法打开文件 (错误码 {rc})"))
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
            Err(format!("无法打开所在文件夹 (错误码 {rc})"))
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
            Err(format!("无法打开文件夹 (错误码 {rc})"))
        }
    } else {
        Err("目标路径不存在".to_string())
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
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "GhostDownloaderRS";
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
        let val = format!("\"{}\" --silent", exe.display());
        let status = std::process::Command::new("reg.exe")
            .args(["add", RUN_KEY, "/v", VALUE_NAME, "/t", "REG_SZ", "/d", &val, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("执行 reg.exe 失败: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("写入开机自启失败: {status}"))
        }
    } else {
        let _ = std::process::Command::new("reg.exe")
            .args(["delete", RUN_KEY, "/v", VALUE_NAME, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayCommand {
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
}

impl TrayHandle {
    pub fn new() -> Self {
        Self::default()
    }

    fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd.store(hwnd as isize, Ordering::SeqCst);
    }

    pub fn request_close(&self) {
        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(raw as HWND, WM_CLOSE, 0, 0);
            }
        }
    }

    pub fn notify_error(&self, message: &str) {
        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw == 0 {
            return;
        }
        let mut nid: NOTIFYICONDATAW = Default::default();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = raw as HWND;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_ERROR;
        let title = to_wide("Ghost-Downloader-RS");
        let title_len = title.len().min(nid.szInfoTitle.len());
        nid.szInfoTitle[..title_len].copy_from_slice(&title[..title_len]);
        let body = to_wide(message);
        let body_len = body.len().min(nid.szInfo.len());
        nid.szInfo[..body_len].copy_from_slice(&body[..body_len]);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

struct TrayWindowState {
    tx: UnboundedSender<TrayCommand>,
    taskbar_created_msg: u32,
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
            to_wide("Ghost-Downloader-RS").as_ptr(),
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
        });
        let state_ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        handle.set_hwnd(hwnd);

        add_tray_icon(hwnd);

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

unsafe fn add_tray_icon(hwnd: HWND) {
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
    let tip = to_wide("Ghost-Downloader-RS");
    let copy_len = tip.len().min(nid.szTip.len());
    nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);

    unsafe {
        if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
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

unsafe fn show_tray_menu(hwnd: HWND, tx: &UnboundedSender<TrayCommand>) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let append = |id: u32, label: &str| {
            let w = to_wide(label);
            AppendMenuW(menu, MF_STRING, id as usize, w.as_ptr());
        };
        append(MENU_OPEN_MAIN, "打开 Ghost-Downloader-RS");
        append(MENU_NEW_TASK, "新建下载");
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        append(MENU_PAUSE_ALL, "暂停全部");
        append(MENU_RESUME_ALL, "恢复全部");
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        append(MENU_SETTINGS, "设置");
        append(MENU_EXIT, "退出 Ghost-Downloader-RS");

        let mut pt = POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        ) as u32;
        let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
        let _ = DestroyMenu(menu);

        let mapped = match cmd {
            MENU_OPEN_MAIN => Some(TrayCommand::OpenMain),
            MENU_NEW_TASK => Some(TrayCommand::NewTask),
            MENU_PAUSE_ALL => Some(TrayCommand::PauseAll),
            MENU_RESUME_ALL => Some(TrayCommand::ResumeAll),
            MENU_SETTINGS => Some(TrayCommand::OpenSettings),
            MENU_EXIT => Some(TrayCommand::Exit),
            _ => None,
        };
        if let Some(c) = mapped {
            let _ = tx.send(c);
        }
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
            if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
                add_tray_icon(hwnd);
                return 0;
            }
            if msg == WM_TRAY_ICON {
                let event = (lparam as u32) & 0xFFFF;
                match event {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT => {
                        let _ = state.tx.send(TrayCommand::OpenMain);
                        return 0;
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        show_tray_menu(hwnd, &state.tx);
                        return 0;
                    }
                    _ => {}
                }
            }
        }
        match msg {
            WM_CLOSE => {
                remove_tray_icon(hwnd);
                let _ = DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
