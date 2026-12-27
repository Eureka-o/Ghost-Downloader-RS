use super::super::{
    APPROVED, Action, CANCELED, Countdown, PromptLanguage, PromptSignal, UNANSWERED, error,
    seconds_left,
};
use super::open_file::Document;
use ghostdl_core::task::TaskError;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
    RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, GetSysColorBrush, MONITOR_DEFAULTTONULL,
    MonitorFromWindow,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSActive, WTSConnectState, WTSFreeMemory,
    WTSQuerySessionInformationW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY, GA_ROOT, GWLP_USERDATA,
    GetAncestor, GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowRect, GetWindowThreadProcessId, IDC_ARROW, IsDialogMessageW, IsIconic, IsWindow,
    IsWindowVisible, LoadCursorW, MSG, MoveWindow, PostMessageW, PostQuitMessage, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, SendMessageW, SetTimer, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, TranslateMessage, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_NCCREATE,
    WM_SETFONT, WM_SIZE, WM_TIMER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    WS_VSCROLL, WindowFromPoint,
};

const ALLOW: usize = 100;
const CANCEL: usize = 2; // IDCANCEL, also used by IsDialogMessageW for Escape.
const TIMER: usize = 1;
const DESKTOP_READOBJECTS: u32 = 0x0001;
const UOI_NAME: i32 = 2;
const DWMWA_CLOAKED: u32 = 14;
const WM_DISMISS: u32 = 0x8001;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> HANDLE;
    fn CloseDesktop(desktop: HANDLE) -> i32;
    fn GetThreadDesktop(thread_id: u32) -> HANDLE;
    fn GetUserObjectInformationW(
        handle: HANDLE,
        index: i32,
        info: *mut c_void,
        bytes: u32,
        required: *mut u32,
    ) -> i32;
}

#[link(name = "dwmapi", kind = "raw-dylib")]
unsafe extern "system" {
    fn DwmGetWindowAttribute(hwnd: HWND, attribute: u32, value: *mut c_void, bytes: u32) -> i32;
}

struct Confirmation {
    countdown: Countdown,
    language: PromptLanguage,
    signal: Arc<PromptSignal>,
    seconds: HWND,
    allow: HWND,
    cancel: HWND,
    last_seconds: Option<u16>,
}

enum Content {
    Confirmation(Confirmation),
    Document { edit: HWND },
}

pub(in crate::after_queue) fn show_prompt(
    countdown: Countdown,
    language: PromptLanguage,
    closed: mpsc::UnboundedSender<u64>,
    signal: Arc<PromptSignal>,
) -> Result<(), TaskError> {
    std::thread::Builder::new()
        .name("after-queue-confirmation".into())
        .spawn(move || {
            let generation = countdown.generation;
            let window = Confirmation {
                countdown,
                language,
                signal: signal.clone(),
                seconds: null_mut(),
                allow: null_mut(),
                cancel: null_mut(),
                last_seconds: None,
            };
            let _ = run_confirmation(window);
            signal.window.store(0, Ordering::Release);
            signal.decision.store(CANCELED, Ordering::Release);
            if !signal.close_requested.load(Ordering::Acquire) {
                let _ = closed.send(generation);
            }
        })
        .map(|_| ())
        .map_err(|_| window_error())
}

pub(in crate::after_queue) fn close_prompt(signal: &PromptSignal) {
    let hwnd = signal.window.load(Ordering::Acquire) as HWND;
    if !hwnd.is_null() {
        unsafe { PostMessageW(hwnd, WM_DISMISS, 0, 0) };
    }
}

pub(in crate::after_queue) fn prompt_visible_for_action(signal: &PromptSignal) -> bool {
    if !prompt_visible(signal) {
        return false;
    }
    let hwnd = signal.window.load(Ordering::Acquire) as HWND;
    let button = signal.cancel_button.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() || button.is_null() {
        return false;
    }
    unsafe {
        // A logically visible but covered prompt cannot offer cancellation.
        let mut bounds = RECT::default();
        if IsWindowVisible(button) == 0 || GetWindowRect(button, &mut bounds) == 0 {
            return false;
        }
        let point = POINT {
            x: bounds.left + (bounds.right - bounds.left) / 2,
            y: bounds.top + (bounds.bottom - bounds.top) / 2,
        };
        let at_point = WindowFromPoint(point);
        !at_point.is_null() && GetAncestor(at_point, GA_ROOT) == hwnd
    }
}

fn prompt_visible(signal: &PromptSignal) -> bool {
    let hwnd = signal.window.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() || signal.close_requested.load(Ordering::Acquire) {
        return false;
    }
    unsafe {
        let mut process = 0;
        let thread = GetWindowThreadProcessId(hwnd, &mut process);
        if thread == 0
            || process != std::process::id()
            || IsWindowVisible(hwnd) == 0
            || IsIconic(hwnd) != 0
            || MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL).is_null()
            || !active_session()
        {
            return false;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        ) < 0
            || cloaked != 0
        {
            return false;
        }
        let input = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if input.is_null() {
            return false;
        }
        let current = desktop_name(input);
        CloseDesktop(input);
        let window = desktop_name(GetThreadDesktop(thread));
        current.is_some() && current == window
    }
}

fn active_session() -> bool {
    let mut buffer = null_mut();
    let mut size = 0;
    unsafe {
        let ok = WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSConnectState,
            &mut buffer,
            &mut size,
        );
        let active = ok != 0
            && size >= size_of::<i32>() as u32
            && !buffer.is_null()
            && buffer.cast::<i32>().read_unaligned() == WTSActive;
        if !buffer.is_null() {
            WTSFreeMemory(buffer.cast());
        }
        active
    }
}

unsafe fn desktop_name(desktop: HANDLE) -> Option<Vec<u16>> {
    if desktop.is_null() {
        return None;
    }
    let mut name = [0u16; 256];
    let mut bytes = 0;
    if unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut bytes,
        )
    } == 0
    {
        return None;
    }
    let end = name.iter().position(|&ch| ch == 0)?;
    (end != 0).then(|| name[..end].to_vec())
}

fn run_confirmation(confirmation: Confirmation) -> Result<(), TaskError> {
    let signal = confirmation.signal.clone();
    let text = action_text(&confirmation.countdown.action, confirmation.language);
    let (allow, cancel) = match confirmation.language {
        PromptLanguage::English => ("Allow action", "Cancel plan"),
        PromptLanguage::SimplifiedChinese => ("允许执行", "取消计划"),
    };
    let mut window = Box::new(Content::Confirmation(confirmation));
    let instance = register()?;
    let (width, height) = (540, 238);
    let hwnd = top_window(
        instance,
        &mut window,
        "Ghost Downloader RS",
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        WS_CAPTION | WS_SYSMENU,
        width,
        height,
    )?;
    let controls = (|| {
        child(instance, hwnd, "STATIC", &text, 0, 0, (18, 16, 484, 64))?;
        let seconds = child(instance, hwnd, "STATIC", "", 0, 0, (18, 88, 484, 28))?;
        let allow = child(
            instance,
            hwnd,
            "BUTTON",
            allow,
            WS_TABSTOP,
            ALLOW,
            (255, 133, 118, 33),
        )?;
        let cancel = child(
            instance,
            hwnd,
            "BUTTON",
            cancel,
            WS_TABSTOP,
            CANCEL,
            (384, 133, 118, 33),
        )?;
        Ok::<_, TaskError>((seconds, allow, cancel))
    })();
    let (seconds, allow, cancel) = match controls {
        Ok(controls) => controls,
        Err(err) => {
            unsafe { DestroyWindow(hwnd) };
            return Err(err);
        }
    };
    if signal.close_requested.load(Ordering::Acquire) {
        unsafe { DestroyWindow(hwnd) };
        return Ok(());
    }
    signal
        .cancel_button
        .store(cancel as usize, Ordering::Release);
    signal.window.store(hwnd as usize, Ordering::Release);
    let Content::Confirmation(contents) = &mut *window else {
        unreachable!()
    };
    contents.seconds = seconds;
    contents.allow = allow;
    contents.cancel = cancel;
    let label = updated_label(contents);
    set_label(label);
    unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    if unsafe { SetTimer(hwnd, TIMER, 500, None) } == 0 {
        unsafe { DestroyWindow(hwnd) };
        return Err(window_error());
    }
    message_loop(hwnd);
    Ok(())
}

pub(super) fn show_document(doc: Document) -> Result<(), TaskError> {
    let (ready, started) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("after-queue-preview".into())
        .spawn(move || {
            let _ = run_document(doc, ready);
        })
        .map_err(|_| window_error())?;
    started
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| window_error())
}

fn run_document(doc: Document, ready: std::sync::mpsc::Sender<()>) -> Result<(), TaskError> {
    let mut contents = Box::new(Content::Document { edit: null_mut() });
    let instance = register()?;
    let title = format!("{} — Ghost Downloader RS", doc.filename);
    let hwnd = top_window(
        instance,
        &mut contents,
        &title,
        WS_EX_TOOLWINDOW,
        WS_OVERLAPPEDWINDOW,
        720,
        515,
    )?;
    let edit = match child(
        instance,
        hwnd,
        "EDIT",
        &doc.text,
        WS_VSCROLL | WS_TABSTOP | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32,
        0,
        (0, 0, 703, 475),
    ) {
        Ok(edit) => edit,
        Err(err) => {
            unsafe { DestroyWindow(hwnd) };
            return Err(err);
        }
    };
    *contents = Content::Document { edit };
    unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    if unsafe { IsWindowVisible(hwnd) } == 0 || ready.send(()).is_err() {
        unsafe { DestroyWindow(hwnd) };
        return Err(window_error());
    }
    message_loop(hwnd);
    Ok(())
}

fn register() -> Result<HINSTANCE, TaskError> {
    let class = wide("GhostDownloaderRS.AfterQueue");
    unsafe {
        let instance = GetModuleHandleW(null());
        if instance.is_null() {
            return Err(window_error());
        }
        let registration = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        if RegisterClassW(&registration) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(window_error());
        }
        Ok(instance)
    }
}

fn top_window(
    instance: HINSTANCE,
    content: &mut Content,
    title: &str,
    ex_style: u32,
    style: u32,
    width: i32,
    height: i32,
) -> Result<HWND, TaskError> {
    let title = wide(title);
    let class = wide("GhostDownloaderRS.AfterQueue");
    let display = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class.as_ptr(),
            title.as_ptr(),
            style,
            ((display.0 - width) / 2).max(0),
            ((display.1 - height) / 2).max(0),
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            (content as *mut Content).cast(),
        )
    };
    if hwnd.is_null() {
        Err(window_error())
    } else {
        Ok(hwnd)
    }
}

fn child(
    instance: HINSTANCE,
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    id: usize,
    bounds: (i32, i32, i32, i32),
) -> Result<HWND, TaskError> {
    let edge = if class == "EDIT" { WS_EX_CLIENTEDGE } else { 0 };
    let class = wide(class);
    let text = wide(text);
    let hwnd = unsafe {
        CreateWindowExW(
            edge,
            class.as_ptr(),
            text.as_ptr(),
            style | WS_CHILD | WS_VISIBLE,
            bounds.0,
            bounds.1,
            bounds.2,
            bounds.3,
            parent,
            id as *mut c_void,
            instance,
            null(),
        )
    };
    if hwnd.is_null() {
        return Err(window_error());
    }
    unsafe {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            GetStockObject(DEFAULT_GUI_FONT) as WPARAM,
            1,
        )
    };
    Ok(hwnd)
}

fn action_text(action: &Action, language: PromptLanguage) -> String {
    let description = match (action, language) {
        (Action::Quit, PromptLanguage::English) => "Exit Ghost Downloader RS".into(),
        (Action::Logoff, PromptLanguage::English) => "Sign out of Windows".into(),
        (Action::Shutdown, PromptLanguage::English) => "Shut down Windows".into(),
        (Action::Restart, PromptLanguage::English) => "Restart Windows".into(),
        (Action::Sleep, PromptLanguage::English) => "Put Windows to sleep".into(),
        (Action::OpenFile(path), PromptLanguage::English) => format!("Preview {}", path.display()),
        (Action::Quit, PromptLanguage::SimplifiedChinese) => "退出 Ghost Downloader RS".into(),
        (Action::Logoff, PromptLanguage::SimplifiedChinese) => "注销 Windows".into(),
        (Action::Shutdown, PromptLanguage::SimplifiedChinese) => "关闭计算机".into(),
        (Action::Restart, PromptLanguage::SimplifiedChinese) => "重启 Windows".into(),
        (Action::Sleep, PromptLanguage::SimplifiedChinese) => "使 Windows 进入睡眠".into(),
        (Action::OpenFile(path), PromptLanguage::SimplifiedChinese) => {
            format!("预览 {}", path.display())
        }
    };
    match language {
        PromptLanguage::English => format!(
            "{description}\r\nDownloads completed. Confirm this action before the countdown ends."
        ),
        PromptLanguage::SimplifiedChinese => {
            format!("{description}\r\n下载已完成。请在倒计时结束前确认此操作。")
        }
    }
}

fn updated_label(w: &mut Confirmation) -> Option<(HWND, Vec<u16>)> {
    let seconds = seconds_left(w.countdown.deadline, Instant::now());
    if w.last_seconds == Some(seconds) {
        return None;
    }
    w.last_seconds = Some(seconds);
    let approved = w.signal.decision.load(Ordering::Acquire) == APPROVED;
    let text = match (w.language, approved) {
        (PromptLanguage::English, false) => format!("Awaiting confirmation · {seconds}s"),
        (PromptLanguage::English, true) => format!("Confirmed · {seconds}s"),
        (PromptLanguage::SimplifiedChinese, false) => format!("等待确认 · {seconds} 秒"),
        (PromptLanguage::SimplifiedChinese, true) => format!("已确认 · {seconds} 秒"),
    };
    Some((w.seconds, wide(&text)))
}

fn set_label(label: Option<(HWND, Vec<u16>)>) {
    if let Some((hwnd, text)) = label {
        unsafe { SetWindowTextW(hwnd, text.as_ptr()) };
    }
}

fn message_loop(hwnd: HWND) {
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = unsafe { &*(lparam as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize) };
        return 1;
    }
    let data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Content;
    // The thread retains the Box for the entire lifetime of the window. Avoid
    // holding a mutable reference across calls that recursively dispatch messages.
    match msg {
        WM_CLOSE | WM_DISMISS => {
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
        WM_DESTROY => {
            if let Some(Content::Confirmation(w)) = unsafe { data.as_ref() } {
                w.signal.decision.store(CANCELED, Ordering::Release);
                w.signal.window.store(0, Ordering::Release);
            }
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        WM_SIZE => {
            let edit = match unsafe { data.as_ref() } {
                Some(Content::Document { edit }) => *edit,
                _ => null_mut(),
            };
            if !edit.is_null() {
                unsafe {
                    MoveWindow(
                        edit,
                        0,
                        0,
                        (lparam & 0xffff) as i32,
                        ((lparam >> 16) & 0xffff) as i32,
                        1,
                    )
                };
            }
        }
        WM_TIMER if wparam == TIMER => {
            if let Some(Content::Confirmation(w)) = unsafe { data.as_mut() } {
                if !prompt_visible(&w.signal)
                    || Instant::now() > w.countdown.deadline + Duration::from_secs(10)
                {
                    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                } else {
                    let label = updated_label(w);
                    set_label(label);
                }
            }
            return 0;
        }
        WM_COMMAND if wparam >> 16 == 0 => {
            if let Some(Content::Confirmation(w)) = unsafe { data.as_mut() } {
                if wparam == CANCEL && (lparam == 0 || lparam as HWND == w.cancel) {
                    w.signal.decision.store(CANCELED, Ordering::Release);
                    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                } else if wparam == ALLOW
                    && lparam as HWND == w.allow
                    && unsafe { GetForegroundWindow() } == hwnd
                    && prompt_visible_for_action(&w.signal)
                    && Instant::now() < w.countdown.deadline
                {
                    let _ = w.signal.decision.compare_exchange(
                        UNANSWERED,
                        APPROVED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    w.last_seconds = None;
                    let label = updated_label(w);
                    set_label(label);
                }
            }
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn window_error() -> TaskError {
    error("schedule_window", "Could not show the Ghost Downloader RS action window.")
}
