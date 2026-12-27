use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::{Once, OnceLock};
use std::sync::atomic::{AtomicIsize, Ordering};

use ghostdl_core::config::ThemeMode;
use ghostdl_core::language::{chinese, ui};
use tokio::sync::mpsc::UnboundedSender;

use windows_sys::Win32::Foundation::{
    ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_LEFT, DT_NOCLIP,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, GdiFlush,
    GetMonitorInfoW, GetTextFaceW, HBITMAP, HDC, HFONT, HMONITOR, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, PAINTSTRUCT, SRCCOPY, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT, BeginPaint, EndPaint,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DI_MASK, DI_NORMAL, DefWindowProcW, DestroyIcon,
    DestroyWindow, DispatchMessageW, DrawIconEx, GWLP_USERDATA, GetClientRect, GetCursorPos,
    GetMessageW, GetWindowLongPtrW, HICON, IDC_ARROW, IMAGE_ICON, LR_DEFAULTCOLOR, LoadCursorW,
    LoadImageW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SW_SHOW, SetForegroundWindow,
    SetWindowLongPtrW, ShowWindow, TranslateMessage, WM_ACTIVATE,
    WM_CAPTURECHANGED, WM_CLOSE, WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_NULL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WNDCLASSEXW,
    WS_CLIPSIBLINGS, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::win32::{TrayCommand, to_wide};

const MENU_CLASS_NAME: &str = "GhostDownloaderRS.FluentTrayMenu";
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
const DWMWCP_ROUND: u32 = 2;
const DWMSBT_TRANSIENTWINDOW: u32 = 3;

const WCA_ACCENT_POLICY: u32 = 19;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;
const ACCENT_FLAG_DRAW_ALL_BORDERS: u32 = 2;

const DTT_TEXTCOLOR: u32 = 1 << 0;
const DTT_COMPOSITED: u32 = 1 << 13;

const TME_LEAVE: u32 = 0x0000_0002;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WA_INACTIVE: usize = 0;

const VK_RETURN: usize = 0x0D;
const VK_ESCAPE: usize = 0x1B;
const VK_UP: usize = 0x26;
const VK_DOWN: usize = 0x28;

const ANTIALIASED_QUALITY: u32 = 4;
const FW_NORMAL: i32 = 400;
const DEFAULT_CHARSET: u32 = 1;

const PAD_X_DP: i32 = 5;
const PAD_Y_DP: i32 = 5;
const ITEM_HEIGHT_DP: i32 = 32;
const SEP_HEIGHT_DP: i32 = 9;
const ICON_DP: i32 = 16;
const ROW_PAD_LEFT_DP: i32 = 11;
const ICON_GAP_DP: i32 = 11;
const ROW_PAD_RIGHT_DP: i32 = 14;
const MIN_WIDTH_DP: i32 = 176;
const MAX_WIDTH_DP: i32 = 320;
const HOVER_RADIUS_DP: f32 = 5.0;
const TEXT_FONT_DP: i32 = 14;
const ICON_FONT_DP: i32 = 15;
const SEP_INSET_DP: i32 = 11;

#[repr(C)]
struct Margins {
    cx_left_width: i32,
    cx_right_width: i32,
    cy_top_height: i32,
    cy_bottom_height: i32,
}

#[repr(C)]
struct DttOpts {
    dw_size: u32,
    dw_flags: u32,
    cr_text: u32,
    cr_border: u32,
    cr_shadow: u32,
    i_text_shadow_type: i32,
    pt_shadow_offset: POINT,
    i_border_size: i32,
    i_font_prop_id: i32,
    i_color_prop_id: i32,
    i_state_id: i32,
    f_apply_overlay: i32,
    i_glow_size: i32,
    pfn_draw_text_callback: usize,
    l_param: LPARAM,
}

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32,
    pv_data: *mut c_void,
    cb_data: usize,
}

#[repr(C)]
struct TrackMouseEventData {
    cb_size: u32,
    dw_flags: u32,
    hwnd_track: HWND,
    dw_hover_time: u32,
}

type SetWindowCompositionAttributeFn =
    unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> i32;
type GetDpiForMonitorFn = unsafe extern "system" fn(HMONITOR, i32, *mut u32, *mut u32) -> i32;
type GetDpiForWindowFn = unsafe extern "system" fn(HWND) -> u32;
type DwmSetWindowAttributeFn =
    unsafe extern "system" fn(HWND, u32, *const c_void, u32) -> i32;
type DwmExtendFrameIntoClientAreaFn =
    unsafe extern "system" fn(HWND, *const Margins) -> i32;
type OpenThemeDataFn = unsafe extern "system" fn(HWND, *const u16) -> *mut c_void;
type CloseThemeDataFn = unsafe extern "system" fn(*mut c_void) -> i32;
type DrawThemeTextExFn = unsafe extern "system" fn(
    *mut c_void,
    HDC,
    i32,
    i32,
    *const u16,
    i32,
    u32,
    *mut RECT,
    *const DttOpts,
) -> i32;

struct DynApis {
    dwm_set_window_attribute: Option<DwmSetWindowAttributeFn>,
    dwm_extend_frame: Option<DwmExtendFrameIntoClientAreaFn>,
    set_window_composition_attribute: Option<SetWindowCompositionAttributeFn>,
    open_theme_data: Option<OpenThemeDataFn>,
    close_theme_data: Option<CloseThemeDataFn>,
    draw_theme_text_ex: Option<DrawThemeTextExFn>,
    get_dpi_for_monitor: Option<GetDpiForMonitorFn>,
    get_dpi_for_window: Option<GetDpiForWindowFn>,
}

fn dyn_apis() -> &'static DynApis {
    static APIS: OnceLock<DynApis> = OnceLock::new();
    APIS.get_or_init(|| unsafe {
        let dwmapi = LoadLibraryW(to_wide("dwmapi.dll").as_ptr());
        let uxtheme = LoadLibraryW(to_wide("uxtheme.dll").as_ptr());
        let shcore = LoadLibraryW(to_wide("shcore.dll").as_ptr());
        let user32 = GetModuleHandleW(to_wide("user32.dll").as_ptr());
        macro_rules! load {
            ($mod:expr, $name:literal, $ty:ty) => {
                if !$mod.is_null() {
                    GetProcAddress($mod, concat!($name, "\0").as_ptr())
                        .map(|p| std::mem::transmute::<_, $ty>(p))
                } else {
                    None
                }
            };
        }
        DynApis {
            dwm_set_window_attribute: load!(dwmapi, "DwmSetWindowAttribute", DwmSetWindowAttributeFn),
            dwm_extend_frame: load!(
                dwmapi,
                "DwmExtendFrameIntoClientArea",
                DwmExtendFrameIntoClientAreaFn
            ),
            set_window_composition_attribute: load!(
                user32,
                "SetWindowCompositionAttribute",
                SetWindowCompositionAttributeFn
            ),
            open_theme_data: load!(uxtheme, "OpenThemeData", OpenThemeDataFn),
            close_theme_data: load!(uxtheme, "CloseThemeData", CloseThemeDataFn),
            draw_theme_text_ex: load!(uxtheme, "DrawThemeTextEx", DrawThemeTextExFn),
            get_dpi_for_monitor: load!(shcore, "GetDpiForMonitor", GetDpiForMonitorFn),
            get_dpi_for_window: load!(user32, "GetDpiForWindow", GetDpiForWindowFn),
        }
    })
}

#[link(name = "user32")]
unsafe extern "system" {
    fn TrackMouseEvent(event_track: *mut TrackMouseEventData) -> i32;
    fn GetFocus() -> HWND;
    fn SetFocus(hwnd: HWND) -> HWND;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MenuIcon {
    GhostLogo,
    Glyph(&'static str),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum MenuEntry {
    Item {
        label: &'static str,
        icon: MenuIcon,
        command: TrayCommand,
    },
    Separator,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BackdropKind {
    DwmAcrylic,
    AccentAcrylic,
    Opaque,
}

#[derive(Clone, Copy, Debug)]
struct ItemBounds {
    index: usize,
    top: i32,
    bottom: i32,
    is_separator: bool,
}

struct MenuLayout {
    width: i32,
    height: i32,
    pad_x: i32,
    pad_y: i32,
    icon_px: i32,
    row_pad_left: i32,
    icon_gap: i32,
    hover_radius: f32,
    sep_inset: i32,
    dpi: u32,
    rows: Vec<ItemBounds>,
}

struct MenuState {
    entries: Vec<MenuEntry>,
    layout: MenuLayout,
    dark: bool,
    backdrop: BackdropKind,
    hovered: Cell<Option<usize>>,
    tracking_leave: Cell<bool>,
    done: Cell<bool>,
    selected: RefCell<Option<TrayCommand>>,
}

static REGISTER_CLASS: Once = Once::new();
static ACTIVE_MENU_HWND: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static PENDING_REOPEN: Cell<Option<(bool, ThemeMode)>> = const { Cell::new(None) };
    static ACTIVE_DONE_PTR: Cell<*const Cell<bool>> = const { Cell::new(null()) };
}

fn build_menu_entries(suggestion: bool) -> Vec<MenuEntry> {
    let mut items = Vec::with_capacity(if suggestion { 8 } else { 7 });
    items.push(MenuEntry::Item {
        label: ui("仪表盘"),
        icon: MenuIcon::GhostLogo,
        command: TrayCommand::OpenMain,
    });
    items.push(MenuEntry::Item {
        label: ui("新建任务"),
        icon: MenuIcon::Glyph("\u{E710}"),
        command: TrayCommand::NewTask,
    });
    if suggestion {
        items.push(MenuEntry::Item {
            label: ui("查看剪贴板链接"),
            icon: MenuIcon::Glyph("\u{E77F}"),
            command: TrayCommand::ClipboardOpen,
        });
    }
    items.push(MenuEntry::Item {
        label: ui("全部开始"),
        icon: MenuIcon::Glyph("\u{E768}"),
        command: TrayCommand::ResumeAll,
    });
    items.push(MenuEntry::Item {
        label: ui("全部暂停"),
        icon: MenuIcon::Glyph("\u{E769}"),
        command: TrayCommand::PauseAll,
    });
    items.push(MenuEntry::Item {
        label: ui("设置"),
        icon: MenuIcon::Glyph("\u{E713}"),
        command: TrayCommand::OpenSettings,
    });
    items.push(MenuEntry::Separator);
    items.push(MenuEntry::Item {
        label: ui("退出程序"),
        icon: MenuIcon::Glyph("\u{E711}"),
        command: TrayCommand::Exit,
    });
    items
}

fn scale_dp(dp: i32, dpi: u32) -> i32 {
    ((dp as i64 * dpi as i64 + 48) / 96).max(1) as i32
}

fn compute_layout(entries: &[MenuEntry], dpi: u32, measured_text_w: i32) -> MenuLayout {
    let pad_x = scale_dp(PAD_X_DP, dpi);
    let pad_y = scale_dp(PAD_Y_DP, dpi);
    let item_h = scale_dp(ITEM_HEIGHT_DP, dpi);
    let sep_h = scale_dp(SEP_HEIGHT_DP, dpi);
    let icon_px = scale_dp(ICON_DP, dpi);
    let row_pad_left = scale_dp(ROW_PAD_LEFT_DP, dpi);
    let icon_gap = scale_dp(ICON_GAP_DP, dpi);
    let row_pad_right = scale_dp(ROW_PAD_RIGHT_DP, dpi);
    let min_w = scale_dp(MIN_WIDTH_DP, dpi);
    let max_w = scale_dp(MAX_WIDTH_DP, dpi);

    let needed_w = pad_x * 2 + row_pad_left + icon_px + icon_gap + measured_text_w + row_pad_right;
    let width = needed_w.clamp(min_w, max_w);

    let mut y = pad_y;
    let mut rows = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let is_separator = matches!(entry, MenuEntry::Separator);
        let h = if is_separator { sep_h } else { item_h };
        rows.push(ItemBounds {
            index,
            top: y,
            bottom: y + h,
            is_separator,
        });
        y += h;
    }

    MenuLayout {
        width,
        height: y + pad_y,
        pad_x,
        pad_y,
        icon_px,
        row_pad_left,
        icon_gap,
        hover_radius: HOVER_RADIUS_DP * (dpi as f32 / 96.0),
        sep_inset: scale_dp(SEP_INSET_DP, dpi),
        dpi,
        rows,
    }
}

fn hit_test_item(layout: &MenuLayout, x: i32, y: i32) -> Option<usize> {
    if x < layout.pad_x || x >= layout.width - layout.pad_x {
        return None;
    }
    if y < layout.pad_y || y >= layout.height - layout.pad_y {
        return None;
    }
    layout
        .rows
        .iter()
        .find(|row| !row.is_separator && y >= row.top && y < row.bottom)
        .map(|row| row.index)
}

fn clamp_menu_position(
    cursor_x: i32,
    cursor_y: i32,
    width: i32,
    height: i32,
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
) -> (i32, i32) {
    let max_x = (work_right - width).max(work_left);
    let max_y = (work_bottom - height).max(work_top);

    let x = if cursor_x + width > work_right && cursor_x - width >= work_left {
        cursor_x - width
    } else {
        cursor_x.clamp(work_left, max_x)
    };
    let y = if cursor_y + height > work_bottom && cursor_y - height >= work_top {
        cursor_y - height
    } else {
        cursor_y.clamp(work_top, max_y)
    };
    (x, y)
}

fn step_selection(rows: &[ItemBounds], current: Option<usize>, forward: bool) -> Option<usize> {
    let selectable: Vec<usize> = rows
        .iter()
        .filter(|r| !r.is_separator)
        .map(|r| r.index)
        .collect();
    if selectable.is_empty() {
        return None;
    }
    match current.and_then(|cur| selectable.iter().position(|&idx| idx == cur)) {
        Some(pos) if forward => Some(selectable[(pos + 1) % selectable.len()]),
        Some(pos) => Some(selectable[(pos + selectable.len() - 1) % selectable.len()]),
        None if forward => Some(selectable[0]),
        None => Some(*selectable.last().unwrap()),
    }
}

fn system_prefers_dark() -> bool {
    let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = to_wide("AppsUseLightTheme");
    let mut data: u32 = 1;
    let mut size: u32 = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut data as *mut u32).cast::<c_void>(),
            &mut size,
        )
    };
    status == ERROR_SUCCESS && data == 0
}

fn resolve_dark_mode(theme: ThemeMode) -> bool {
    match theme {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::Auto => system_prefers_dark(),
    }
}

unsafe fn query_dpi(owner: HWND, pt: POINT) -> u32 {
    unsafe {
        let apis = dyn_apis();
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_null() {
            if let Some(func) = apis.get_dpi_for_monitor {
                let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
                if func(hmon, 0, &mut dpi_x, &mut dpi_y) == 0 && dpi_x >= 48 {
                    return dpi_x;
                }
            }
        }
        if let Some(func) = apis.get_dpi_for_window {
            let dpi = func(owner);
            if dpi >= 48 {
                return dpi;
            }
        }
        96
    }
}

unsafe fn query_work_area(pt: POINT) -> RECT {
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if !hmon.is_null() && GetMonitorInfoW(hmon, &mut mi) != 0 {
            mi.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        }
    }
}

unsafe fn ensure_class_registered() {
    REGISTER_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide(MENU_CLASS_NAME);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(menu_wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });
}

unsafe fn apply_backdrop(hwnd: HWND, dark: bool) -> BackdropKind {
    unsafe {
        let apis = dyn_apis();
        if let Some(dwm_set) = apis.dwm_set_window_attribute {
            let dark_val: u32 = u32::from(dark);
            let _ = dwm_set(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark_val as *const u32).cast(),
                size_of::<u32>() as u32,
            );
            let round: u32 = DWMWCP_ROUND;
            let _ = dwm_set(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&round as *const u32).cast(),
                size_of::<u32>() as u32,
            );
            let backdrop_type: u32 = DWMSBT_TRANSIENTWINDOW;
            let full_frame = Margins {
                cx_left_width: -1,
                cx_right_width: -1,
                cy_top_height: -1,
                cy_bottom_height: -1,
            };
            if let Some(dwm_extend) = apis.dwm_extend_frame {
                if dwm_set(
                    hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    (&backdrop_type as *const u32).cast(),
                    size_of::<u32>() as u32,
                ) == 0
                    && dwm_extend(hwnd, &full_frame) == 0
                {
                    return BackdropKind::DwmAcrylic;
                }
            }
        }

        if let (Some(set_wca), Some(dwm_extend)) = (
            apis.set_window_composition_attribute,
            apis.dwm_extend_frame,
        ) {
            let full_frame = Margins {
                cx_left_width: -1,
                cx_right_width: -1,
                cy_top_height: -1,
                cy_bottom_height: -1,
            };
            let mut policy = AccentPolicy {
                accent_state: ACCENT_ENABLE_ACRYLICBLURBEHIND,
                accent_flags: ACCENT_FLAG_DRAW_ALL_BORDERS,
                gradient_color: if dark { 0xB820_2020 } else { 0xC8F5_F5F5 },
                animation_id: 0,
            };
            let mut data = WindowCompositionAttribData {
                attrib: WCA_ACCENT_POLICY,
                pv_data: (&mut policy as *mut AccentPolicy).cast(),
                cb_data: size_of::<AccentPolicy>(),
            };
            if set_wca(hwnd, &mut data) != 0 && dwm_extend(hwnd, &full_frame) == 0 {
                return BackdropKind::AccentAcrylic;
            }
        }
        BackdropKind::Opaque
    }
}

unsafe fn create_font_checked(face_candidates: &[&str], px: i32, quality: u32) -> HFONT {
    unsafe {
        for &face in face_candidates {
            let wide = to_wide(face);
            let hfont = CreateFontW(
                -px,
                0,
                0,
                0,
                FW_NORMAL,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                0,
                0,
                quality,
                0,
                wide.as_ptr(),
            );
            if hfont.is_null() {
                continue;
            }
            if face_candidates.len() == 1 || face == *face_candidates.last().unwrap() {
                return hfont;
            }
            let dc = CreateCompatibleDC(null_mut());
            if !dc.is_null() {
                let old = SelectObject(dc, hfont as _);
                let mut actual = [0u16; 64];
                let len = GetTextFaceW(dc, actual.len() as i32, actual.as_mut_ptr()) as usize;
                SelectObject(dc, old);
                DeleteDC(dc);
                let actual_name = String::from_utf16_lossy(&actual[..len.min(actual.len())]);
                if actual_name.eq_ignore_ascii_case(face) {
                    return hfont;
                }
            }
            DeleteObject(hfont as _);
        }
        null_mut()
    }
}

unsafe fn measure_max_label_width(entries: &[MenuEntry], dpi: u32) -> i32 {
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return 0;
        }
        let faces: &[&str] = if chinese() {
            &["Microsoft YaHei UI", "Segoe UI"]
        } else {
            &["Segoe UI Variable Text", "Segoe UI", "Microsoft YaHei UI"]
        };
        let font = create_font_checked(faces, scale_dp(TEXT_FONT_DP, dpi), CLEARTYPE_QUALITY.into());
        let old = if !font.is_null() {
            SelectObject(dc, font as _)
        } else {
            null_mut()
        };
        let mut max_w = 0;
        for entry in entries {
            if let MenuEntry::Item { label, .. } = entry {
                let wide = to_wide(label);
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                DrawTextW(
                    dc,
                    wide.as_ptr(),
                    (wide.len().saturating_sub(1)) as i32,
                    &mut rc,
                    DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
                );
                max_w = max_w.max(rc.right - rc.left);
            }
        }
        if !font.is_null() {
            SelectObject(dc, old);
            DeleteObject(font as _);
        }
        DeleteDC(dc);
        max_w
    }
}

unsafe fn create_top_down_dib(width: i32, height: i32) -> Option<(HDC, HBITMAP, *mut u8)> {
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = width;
        bmi.bmiHeader.biHeight = -height;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let dib = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if dib.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        std::ptr::write_bytes(bits.cast::<u8>(), 0, (width * height * 4) as usize);
        Some((dc, dib, bits.cast::<u8>()))
    }
}

#[inline]
fn premultiply(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    let af = a as u16;
    [
        ((b as u16 * af + 127) / 255) as u8,
        ((g as u16 * af + 127) / 255) as u8,
        ((r as u16 * af + 127) / 255) as u8,
        a,
    ]
}

#[inline]
fn blend_over(dst: &mut [u8], src_b: u8, src_g: u8, src_r: u8, src_a: u8) {
    if src_a == 0 {
        return;
    }
    if src_a == 255 {
        dst[0] = src_b;
        dst[1] = src_g;
        dst[2] = src_r;
        dst[3] = 255;
        return;
    }
    let inv = (255 - src_a) as u16;
    dst[0] = (src_b as u16 + (dst[0] as u16 * inv + 127) / 255).min(255) as u8;
    dst[1] = (src_g as u16 + (dst[1] as u16 * inv + 127) / 255).min(255) as u8;
    dst[2] = (src_r as u16 + (dst[2] as u16 * inv + 127) / 255).min(255) as u8;
    dst[3] = (src_a as u16 + (dst[3] as u16 * inv + 127) / 255).min(255) as u8;
}

fn fill_dib(pixels: &mut [u8], rgba: (u8, u8, u8, u8)) {
    let px = premultiply(rgba.0, rgba.1, rgba.2, rgba.3);
    for chunk in pixels.chunks_exact_mut(4) {
        chunk.copy_from_slice(&px);
    }
}

fn rounded_rect_coverage(x: f32, y: f32, l: f32, t: f32, r: f32, b: f32, rad: f32) -> f32 {
    let cx = (l + r) * 0.5;
    let cy = (t + b) * 0.5;
    let hx = (r - l) * 0.5 - rad;
    let hy = (b - t) * 0.5 - rad;
    let dx = (x - cx).abs() - hx;
    let dy = (y - cy).abs() - hy;
    let ox = dx.max(0.0);
    let oy = dy.max(0.0);
    let dist = (ox * ox + oy * oy).sqrt() + dx.max(dy).min(0.0) - rad;
    (0.5 - dist).clamp(0.0, 1.0)
}

fn draw_rounded_rect(
    pixels: &mut [u8],
    width: i32,
    height: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    radius: f32,
    rgba: (u8, u8, u8, u8),
) {
    let x0 = left.max(0);
    let y0 = top.max(0);
    let x1 = right.min(width);
    let y1 = bottom.min(height);
    let (lf, tf, rf, bf) = (left as f32, top as f32, right as f32, bottom as f32);
    for y in y0..y1 {
        for x in x0..x1 {
            let cov = rounded_rect_coverage(x as f32 + 0.5, y as f32 + 0.5, lf, tf, rf, bf, radius);
            if cov <= 0.0 {
                continue;
            }
            let a = (rgba.3 as f32 * cov + 0.5) as u8;
            let spx = premultiply(rgba.0, rgba.1, rgba.2, a);
            let idx = ((y * width + x) * 4) as usize;
            blend_over(&mut pixels[idx..idx + 4], spx[0], spx[1], spx[2], spx[3]);
        }
    }
}

fn draw_hline(
    pixels: &mut [u8],
    width: i32,
    height: i32,
    left: i32,
    right: i32,
    y: i32,
    rgba: (u8, u8, u8, u8),
) {
    if y < 0 || y >= height {
        return;
    }
    let spx = premultiply(rgba.0, rgba.1, rgba.2, rgba.3);
    for x in left.max(0)..right.min(width) {
        let idx = ((y * width + x) * 4) as usize;
        blend_over(&mut pixels[idx..idx + 4], spx[0], spx[1], spx[2], spx[3]);
    }
}

fn draw_border(pixels: &mut [u8], width: i32, height: i32, rgba: (u8, u8, u8, u8)) {
    let spx = premultiply(rgba.0, rgba.1, rgba.2, rgba.3);
    for x in 0..width {
        let top = (x * 4) as usize;
        blend_over(&mut pixels[top..top + 4], spx[0], spx[1], spx[2], spx[3]);
        let bot = (((height - 1) * width + x) * 4) as usize;
        blend_over(&mut pixels[bot..bot + 4], spx[0], spx[1], spx[2], spx[3]);
    }
    for y in 1..(height - 1) {
        let l = (y * width * 4) as usize;
        blend_over(&mut pixels[l..l + 4], spx[0], spx[1], spx[2], spx[3]);
        let r = ((y * width + width - 1) * 4) as usize;
        blend_over(&mut pixels[r..r + 4], spx[0], spx[1], spx[2], spx[3]);
    }
}

unsafe fn composite_embedded_icon(
    dst_pixels: &mut [u8],
    dst_w: i32,
    dst_h: i32,
    dst_x: i32,
    dst_y: i32,
    icon_px: i32,
) {
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let hicon = LoadImageW(
            hinstance,
            1usize as *const u16,
            IMAGE_ICON,
            icon_px,
            icon_px,
            LR_DEFAULTCOLOR,
        ) as HICON;
        if hicon.is_null() {
            return;
        }
        let Some((icon_dc, icon_dib, icon_bits)) = create_top_down_dib(icon_px, icon_px) else {
            DestroyIcon(hicon);
            return;
        };
        let old = SelectObject(icon_dc, icon_dib as _);
        DrawIconEx(
            icon_dc,
            0,
            0,
            hicon,
            icon_px,
            icon_px,
            0,
            null_mut(),
            DI_NORMAL,
        );
        GdiFlush();

        let len = (icon_px * icon_px * 4) as usize;
        let icon_slice = std::slice::from_raw_parts_mut(icon_bits, len);
        let has_alpha = icon_slice.chunks_exact(4).any(|px| px[3] != 0);
        if !has_alpha {
            // Legacy mask-only icon: recover opacity from the AND mask.
            if let Some((mask_dc, mask_dib, mask_bits)) = create_top_down_dib(icon_px, icon_px) {
                let mask_old = SelectObject(mask_dc, mask_dib as _);
                std::ptr::write_bytes(mask_bits, 0xFF, len);
                DrawIconEx(
                    mask_dc,
                    0,
                    0,
                    hicon,
                    icon_px,
                    icon_px,
                    0,
                    null_mut(),
                    DI_MASK,
                );
                GdiFlush();
                let mask_slice = std::slice::from_raw_parts(mask_bits, len);
                for (px, mk) in icon_slice
                    .chunks_exact_mut(4)
                    .zip(mask_slice.chunks_exact(4))
                {
                    if mk[0] == 0 {
                        px[3] = 255;
                    }
                }
                SelectObject(mask_dc, mask_old);
                DeleteObject(mask_dib as _);
                DeleteDC(mask_dc);
            }
        }
        let straight = icon_slice
            .chunks_exact(4)
            .any(|px| px[0] > px[3] || px[1] > px[3] || px[2] > px[3]);
        for sy in 0..icon_px {
            let dy = dst_y + sy;
            if dy < 0 || dy >= dst_h {
                continue;
            }
            for sx in 0..icon_px {
                let dx = dst_x + sx;
                if dx < 0 || dx >= dst_w {
                    continue;
                }
                let si = ((sy * icon_px + sx) * 4) as usize;
                let (sb, sg, sr, sa) = if straight {
                    let p = premultiply(
                        icon_slice[si + 2],
                        icon_slice[si + 1],
                        icon_slice[si],
                        icon_slice[si + 3],
                    );
                    (p[0], p[1], p[2], p[3])
                } else {
                    (
                        icon_slice[si],
                        icon_slice[si + 1],
                        icon_slice[si + 2],
                        icon_slice[si + 3],
                    )
                };
                let di = ((dy * dst_w + dx) * 4) as usize;
                blend_over(&mut dst_pixels[di..di + 4], sb, sg, sr, sa);
            }
        }

        SelectObject(icon_dc, old);
        DeleteObject(icon_dib as _);
        DeleteDC(icon_dc);
        DestroyIcon(hicon);
    }
}

unsafe fn draw_text_composited(
    htheme: *mut c_void,
    dc: HDC,
    pixels: &mut [u8],
    width: i32,
    height: i32,
    font: HFONT,
    text: &str,
    mut rect: RECT,
    dt_flags: u32,
    rgb: (u8, u8, u8),
) {
    unsafe {
        let wide = to_wide(text);
        let char_count = wide.len().saturating_sub(1) as i32;
        if !htheme.is_null()
            && let Some(draw_theme_text_ex) = dyn_apis().draw_theme_text_ex
        {
            let colorref = (rgb.0 as u32) | ((rgb.1 as u32) << 8) | ((rgb.2 as u32) << 16);
            let opts = DttOpts {
                dw_size: size_of::<DttOpts>() as u32,
                dw_flags: DTT_TEXTCOLOR | DTT_COMPOSITED,
                cr_text: colorref,
                cr_border: 0,
                cr_shadow: 0,
                i_text_shadow_type: 0,
                pt_shadow_offset: POINT { x: 0, y: 0 },
                i_border_size: 0,
                i_font_prop_id: 0,
                i_color_prop_id: 0,
                i_state_id: 0,
                f_apply_overlay: 0,
                i_glow_size: 0,
                pfn_draw_text_callback: 0,
                l_param: 0,
            };
            let old = if !font.is_null() {
                SelectObject(dc, font as _)
            } else {
                null_mut()
            };
            let hr = draw_theme_text_ex(
                htheme,
                dc,
                0,
                0,
                wide.as_ptr(),
                char_count,
                dt_flags,
                &mut rect,
                &opts,
            );
            GdiFlush();
            if !font.is_null() {
                SelectObject(dc, old);
            }
            if hr >= 0 {
                return;
            }
        }

        // Alpha-safe fallback when UxTheme is unavailable or fails.
        let rw = (rect.right - rect.left).max(1);
        let rh = (rect.bottom - rect.top).max(1);
        let Some((mask_dc, mask_dib, mask_bits)) = create_top_down_dib(rw, rh) else {
            return;
        };
        let old = if !font.is_null() {
            SelectObject(mask_dc, font as _)
        } else {
            null_mut()
        };
        SetBkMode(mask_dc, TRANSPARENT as i32);
        SetTextColor(mask_dc, 0x00FF_FFFF);
        let mut local_rc = RECT {
            left: 0,
            top: 0,
            right: rw,
            bottom: rh,
        };
        DrawTextW(
            mask_dc,
            wide.as_ptr(),
            char_count,
            &mut local_rc,
            dt_flags,
        );
        GdiFlush();
        let mask_slice = std::slice::from_raw_parts(mask_bits, (rw * rh * 4) as usize);
        for sy in 0..rh {
            let dy = rect.top + sy;
            if dy < 0 || dy >= height {
                continue;
            }
            for sx in 0..rw {
                let dx = rect.left + sx;
                if dx < 0 || dx >= width {
                    continue;
                }
                let si = ((sy * rw + sx) * 4) as usize;
                let cov = mask_slice[si].max(mask_slice[si + 1]).max(mask_slice[si + 2]);
                if cov == 0 {
                    continue;
                }
                let spx = premultiply(rgb.0, rgb.1, rgb.2, cov);
                let di = ((dy * width + dx) * 4) as usize;
                blend_over(&mut pixels[di..di + 4], spx[0], spx[1], spx[2], spx[3]);
            }
        }
        if !font.is_null() {
            SelectObject(mask_dc, old);
        }
        DeleteObject(mask_dib as _);
        DeleteDC(mask_dc);
    }
}

unsafe fn paint_menu(hwnd: HWND, state: &MenuState) {
    unsafe {
        let mut ps: PAINTSTRUCT = zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_null() {
            return;
        }
        let w = state.layout.width;
        let h = state.layout.height;
        let Some((mem_dc, dib, bits)) = create_top_down_dib(w, h) else {
            EndPaint(hwnd, &ps);
            return;
        };
        let old_bmp = SelectObject(mem_dc, dib as _);
        let pixels = std::slice::from_raw_parts_mut(bits, (w * h * 4) as usize);

        let bg = match (state.backdrop, state.dark) {
            (BackdropKind::DwmAcrylic, _) | (BackdropKind::AccentAcrylic, _) => (0, 0, 0, 1),
            (BackdropKind::Opaque, true) => (44, 44, 44, 255),
            (BackdropKind::Opaque, false) => (249, 249, 249, 255),
        };
        fill_dib(pixels, bg);

        let hover_rgba = if state.dark {
            (255, 255, 255, 22)
        } else {
            (0, 0, 0, 15)
        };
        let sep_rgba = if state.dark {
            (255, 255, 255, 26)
        } else {
            (0, 0, 0, 22)
        };
        let text_rgb = if state.dark {
            (245, 245, 245)
        } else {
            (26, 26, 26)
        };

        if let Some(idx) = state.hovered.get() {
            if let Some(row) = state.layout.rows.get(idx).filter(|r| !r.is_separator) {
                draw_rounded_rect(
                    pixels,
                    w,
                    h,
                    state.layout.pad_x,
                    row.top,
                    w - state.layout.pad_x,
                    row.bottom,
                    state.layout.hover_radius,
                    hover_rgba,
                );
            }
        }

        for row in &state.layout.rows {
            if row.is_separator {
                let y = (row.top + row.bottom) / 2;
                draw_hline(
                    pixels,
                    w,
                    h,
                    state.layout.sep_inset,
                    w - state.layout.sep_inset,
                    y,
                    sep_rgba,
                );
            }
        }

        match state.backdrop {
            BackdropKind::AccentAcrylic => {
                let border = if state.dark {
                    (255, 255, 255, 28)
                } else {
                    (0, 0, 0, 24)
                };
                draw_border(pixels, w, h, border);
            }
            BackdropKind::Opaque => {
                let border = if state.dark {
                    (255, 255, 255, 32)
                } else {
                    (0, 0, 0, 28)
                };
                draw_border(pixels, w, h, border);
            }
            BackdropKind::DwmAcrylic => {}
        }

        let apis = dyn_apis();
        let mut htheme = if let Some(open) = apis.open_theme_data {
            let t = open(hwnd, to_wide("MENU").as_ptr());
            if t.is_null() {
                open(hwnd, to_wide("WINDOW").as_ptr())
            } else {
                t
            }
        } else {
            null_mut()
        };
        if apis.draw_theme_text_ex.is_none()
            && !htheme.is_null()
            && let Some(close) = apis.close_theme_data
        {
            close(htheme);
            htheme = null_mut();
        }
        let quality = if !htheme.is_null() {
            u32::from(CLEARTYPE_QUALITY)
        } else {
            ANTIALIASED_QUALITY
        };
        let text_faces: &[&str] = if chinese() {
            &["Microsoft YaHei UI", "Segoe UI"]
        } else {
            &["Segoe UI Variable Text", "Segoe UI", "Microsoft YaHei UI"]
        };
        let text_font = create_font_checked(
            text_faces,
            scale_dp(TEXT_FONT_DP, state.layout.dpi),
            quality,
        );
        let icon_font = create_font_checked(
            &["Segoe Fluent Icons", "Segoe MDL2 Assets"],
            scale_dp(ICON_FONT_DP, state.layout.dpi),
            quality,
        );

        let icon_x = state.layout.pad_x + state.layout.row_pad_left;
        let text_x = icon_x + state.layout.icon_px + state.layout.icon_gap;
        let text_r = w - state.layout.pad_x - scale_dp(4, state.layout.dpi);

        for (row, entry) in state.layout.rows.iter().zip(&state.entries) {
            let MenuEntry::Item { label, icon, .. } = entry else {
                continue;
            };
            let icon_y = row.top + ((row.bottom - row.top) - state.layout.icon_px) / 2;
            match icon {
                MenuIcon::GhostLogo => {
                    composite_embedded_icon(
                        pixels,
                        w,
                        h,
                        icon_x,
                        icon_y,
                        state.layout.icon_px,
                    );
                }
                MenuIcon::Glyph(glyph) => {
                    let glyph_rc = RECT {
                        left: icon_x,
                        top: row.top,
                        right: icon_x + state.layout.icon_px,
                        bottom: row.bottom,
                    };
                    draw_text_composited(
                        htheme,
                        mem_dc,
                        pixels,
                        w,
                        h,
                        icon_font,
                        glyph,
                        glyph_rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_NOCLIP,
                        text_rgb,
                    );
                }
            }

            let text_rc = RECT {
                left: text_x,
                top: row.top,
                right: text_r,
                bottom: row.bottom,
            };
            draw_text_composited(
                htheme,
                mem_dc,
                pixels,
                w,
                h,
                text_font,
                label,
                text_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                text_rgb,
            );
        }

        if !text_font.is_null() {
            DeleteObject(text_font as _);
        }
        if !icon_font.is_null() {
            DeleteObject(icon_font as _);
        }
        if !htheme.is_null()
            && let Some(close) = apis.close_theme_data
        {
            close(htheme);
        }

        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(dib as _);
        DeleteDC(mem_dc);
        EndPaint(hwnd, &ps);
    }
}

fn finish_menu(state: &MenuState, command: Option<TrayCommand>) {
    if state.done.replace(true) {
        return;
    }
    *state.selected.borrow_mut() = command;
}

unsafe fn track_mouse_leave(hwnd: HWND, state: &MenuState) {
    if state.tracking_leave.get() {
        return;
    }
    let mut tme = TrackMouseEventData {
        cb_size: size_of::<TrackMouseEventData>() as u32,
        dw_flags: TME_LEAVE,
        hwnd_track: hwnd,
        dw_hover_time: 0,
    };
    if unsafe { TrackMouseEvent(&mut tme) } != 0 {
        state.tracking_leave.set(true);
    }
}

unsafe fn set_hovered(hwnd: HWND, state: &MenuState, next: Option<usize>) {
    if state.hovered.get() != next {
        state.hovered.set(next);
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
    }
}

unsafe fn cursor_in_client(hwnd: HWND, lparam: LPARAM) -> (i32, i32, bool) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    let mut rc: RECT = unsafe { zeroed() };
    let inside = unsafe { GetClientRect(hwnd, &mut rc) } != 0
        && x >= rc.left
        && x < rc.right
        && y >= rc.top
        && y < rc.bottom;
    (x, y, inside)
}

unsafe extern "system" fn menu_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const MenuState;
        if !ptr.is_null() {
            let state = &*ptr;
            match msg {
                WM_ERASEBKGND => return 1,
                WM_PAINT => {
                    paint_menu(hwnd, state);
                    return 0;
                }
                WM_MOUSEMOVE => {
                    track_mouse_leave(hwnd, state);
                    let (x, y, _) = cursor_in_client(hwnd, lparam);
                    set_hovered(hwnd, state, hit_test_item(&state.layout, x, y));
                    return 0;
                }
                WM_MOUSELEAVE => {
                    state.tracking_leave.set(false);
                    set_hovered(hwnd, state, None);
                    return 0;
                }
                WM_LBUTTONUP | WM_RBUTTONUP => {
                    let (x, y, _) = cursor_in_client(hwnd, lparam);
                    let cmd = hit_test_item(&state.layout, x, y).and_then(|idx| {
                        match state.entries.get(idx) {
                            Some(MenuEntry::Item { command, .. }) => Some(command.clone()),
                            _ => None,
                        }
                    });
                    finish_menu(state, cmd);
                    return 0;
                }
                WM_RBUTTONDOWN | WM_LBUTTONDOWN => {
                    let (_, _, inside) = cursor_in_client(hwnd, lparam);
                    if !inside {
                        finish_menu(state, None);
                        return 0;
                    }
                    return 0;
                }
                WM_KEYDOWN => match wparam {
                    VK_DOWN => {
                        let next = step_selection(&state.layout.rows, state.hovered.get(), true);
                        set_hovered(hwnd, state, next);
                        return 0;
                    }
                    VK_UP => {
                        let next = step_selection(&state.layout.rows, state.hovered.get(), false);
                        set_hovered(hwnd, state, next);
                        return 0;
                    }
                    VK_RETURN => {
                        let cmd = state.hovered.get().and_then(|idx| {
                            match state.entries.get(idx) {
                                Some(MenuEntry::Item { command, .. }) => Some(command.clone()),
                                _ => None,
                            }
                        });
                        finish_menu(state, cmd);
                        return 0;
                    }
                    VK_ESCAPE => {
                        finish_menu(state, None);
                        return 0;
                    }
                    _ => {}
                },
                WM_ACTIVATE => {
                    if (wparam & 0xFFFF) == WA_INACTIVE {
                        finish_menu(state, None);
                    }
                    return 0;
                }
                WM_KILLFOCUS => {
                    finish_menu(state, None);
                    return 0;
                }
                WM_CAPTURECHANGED => {
                    if lparam != hwnd as isize && GetFocus() != hwnd {
                        finish_menu(state, None);
                    }
                    return 0;
                }
                WM_CLOSE => {
                    finish_menu(state, None);
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

pub fn close_active_menu() {
    PENDING_REOPEN.with(|slot| slot.set(None));
    ACTIVE_DONE_PTR.with(|ptr_cell| {
        let ptr = ptr_cell.get();
        if !ptr.is_null() {
            unsafe { (*ptr).set(true) };
        }
    });
    let raw = ACTIVE_MENU_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(raw as HWND, WM_NULL, 0, 0);
        }
    }
}

struct ActiveMenuGuard;

impl Drop for ActiveMenuGuard {
    fn drop(&mut self) {
        ACTIVE_DONE_PTR.with(|cell| cell.set(null()));
        ACTIVE_MENU_HWND.store(0, Ordering::SeqCst);
    }
}

pub unsafe fn show_tray_menu(
    owner: HWND,
    tx: &UnboundedSender<TrayCommand>,
    suggestion: bool,
    theme: ThemeMode,
) {
    if ACTIVE_MENU_HWND.load(Ordering::SeqCst) != 0 {
        // Defer reopening until the active modal loop unwinds instead of nesting message loops.
        close_active_menu();
        PENDING_REOPEN.with(|slot| slot.set(Some((suggestion, theme))));
        return;
    }

    let mut next = Some((suggestion, theme));
    while let Some((cur_suggestion, cur_theme)) = next.take() {
        let command = unsafe { run_single_menu(owner, cur_suggestion, cur_theme) };
        if let Some(cmd) = command {
            let _ = tx.send(cmd);
            return;
        }
        next = PENDING_REOPEN.with(|slot| slot.take());
    }
}

unsafe fn run_single_menu(owner: HWND, suggestion: bool, theme: ThemeMode) -> Option<TrayCommand> {
    unsafe {
        ensure_class_registered();

        let mut pt = POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut pt);
        let dpi = query_dpi(owner, pt);
        let work = query_work_area(pt);
        let entries = build_menu_entries(suggestion);
        let measured_w = measure_max_label_width(&entries, dpi);
        let layout = compute_layout(&entries, dpi, measured_w);
        let (x, y) = clamp_menu_position(
            pt.x,
            pt.y,
            layout.width,
            layout.height,
            work.left,
            work.top,
            work.right,
            work.bottom,
        );
        let dark = resolve_dark_mode(theme);

        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide(MENU_CLASS_NAME);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            null(),
            WS_POPUP | WS_CLIPSIBLINGS,
            x,
            y,
            layout.width,
            layout.height,
            owner,
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            return None;
        }

        let backdrop = apply_backdrop(hwnd, dark);
        let state = Box::new(MenuState {
            entries,
            layout,
            dark,
            backdrop,
            hovered: Cell::new(None),
            tracking_leave: Cell::new(false),
            done: Cell::new(false),
            selected: RefCell::new(None),
        });
        let state_ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        ACTIVE_MENU_HWND.store(hwnd as isize, Ordering::SeqCst);
        ACTIVE_DONE_PTR.with(|cell| cell.set(&(*state_ptr).done));
        let _guard = ActiveMenuGuard;

        // Prime foreground ownership on the tray owner before focusing the popup.
        let _ = SetForegroundWindow(owner);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(hwnd);

        let mut msg: MSG = zeroed();
        while !(*state_ptr).done.get() {
            let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
            if ret <= 0 {
                if ret == 0 {
                    PostQuitMessage(msg.wParam as i32);
                }
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let chosen = (*state_ptr).selected.borrow_mut().take();
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
        let _ = PostMessageW(owner, WM_NULL, 0, 0);
        drop(Box::from_raw(state_ptr));
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_menu_position_handles_taskbar_flip_edges_and_negative_monitors() {
        // Bottom-right near taskbar flips above and left of cursor.
        assert_eq!(
            clamp_menu_position(1910, 1030, 180, 220, 0, 0, 1920, 1040),
            (1730, 810)
        );
        // Top-left clamps cleanly to work area origin.
        assert_eq!(
            clamp_menu_position(-10, -20, 180, 220, 0, 0, 1920, 1040),
            (0, 0)
        );
        // Secondary monitor with negative coordinates stays inside its work rect.
        assert_eq!(
            clamp_menu_position(-100, 1030, 180, 220, -1920, 0, 0, 1040),
            (-280, 810)
        );
        assert_eq!(
            clamp_menu_position(-2000, -50, 180, 220, -1920, 0, 0, 1040),
            (-1920, 0)
        );
        // Center position stays at cursor verbatim.
        assert_eq!(
            clamp_menu_position(400, 300, 180, 220, 0, 0, 1920, 1040),
            (400, 300)
        );
        // Oversized menu clamps to work area start instead of underflowing.
        assert_eq!(
            clamp_menu_position(50, 50, 500, 500, 0, 0, 300, 300),
            (0, 0)
        );
    }

    #[test]
    fn hit_test_item_respects_padding_and_skips_separator() {
        let entries = build_menu_entries(false);
        let layout = compute_layout(&entries, 96, 100);
        // Outer padding is not clickable.
        assert_eq!(hit_test_item(&layout, layout.pad_x - 1, layout.pad_y + 4), None);
        assert_eq!(hit_test_item(&layout, layout.width - layout.pad_x, layout.pad_y + 4), None);
        assert_eq!(hit_test_item(&layout, layout.pad_x + 10, layout.pad_y - 1), None);
        assert_eq!(hit_test_item(&layout, layout.pad_x + 10, layout.height - layout.pad_y), None);

        let mid_x = layout.width / 2;
        for (i, row) in layout.rows.iter().enumerate() {
            let mid_y = (row.top + row.bottom) / 2;
            if row.is_separator {
                assert_eq!(hit_test_item(&layout, mid_x, mid_y), None);
            } else {
                assert_eq!(hit_test_item(&layout, mid_x, mid_y), Some(i));
            }
        }
    }

    #[test]
    fn menu_items_match_official_order_with_and_without_suggestion() {
        let commands = |suggestion: bool| -> Vec<Option<TrayCommand>> {
            build_menu_entries(suggestion)
                .into_iter()
                .map(|entry| match entry {
                    MenuEntry::Item { command, .. } => Some(command),
                    MenuEntry::Separator => None,
                })
                .collect()
        };
        assert_eq!(
            commands(false),
            vec![
                Some(TrayCommand::OpenMain),
                Some(TrayCommand::NewTask),
                Some(TrayCommand::ResumeAll),
                Some(TrayCommand::PauseAll),
                Some(TrayCommand::OpenSettings),
                None,
                Some(TrayCommand::Exit),
            ]
        );
        assert_eq!(
            commands(true),
            vec![
                Some(TrayCommand::OpenMain),
                Some(TrayCommand::NewTask),
                Some(TrayCommand::ClipboardOpen),
                Some(TrayCommand::ResumeAll),
                Some(TrayCommand::PauseAll),
                Some(TrayCommand::OpenSettings),
                None,
                Some(TrayCommand::Exit),
            ]
        );
    }
}
