// SPDX-License-Identifier: GPL-3.0-only

use std::{ffi::c_void, ptr};

use windows_sys::Win32::{
    Foundation::HWND,
    System::RemoteDesktop::{
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSFreeMemory, WTSINFOEXW,
        WTSQuerySessionInformationW, WTSSessionInfoEx,
    },
    UI::{
        Shell::{
            NIF_INFO, NIF_REALTIME, NIIF_ERROR, NIIF_INFO, NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME,
            NIM_MODIFY, NOTIFYICONDATAW, QUNS_ACCEPTS_NOTIFICATIONS, SHQueryUserNotificationState,
            Shell_NotifyIconW,
        },
        WindowsAndMessaging::{
            GetWindowThreadProcessId, SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST,
            SystemParametersInfoW,
        },
    },
};

use super::{Accessibility, Backend, NoticeKind, SystemTarget, TaskNotice};

pub(super) struct Windows;

impl Backend for Windows {
    fn accepts_notifications(&self) -> bool {
        let mut state = 0;
        let status = unsafe { SHQueryUserNotificationState(&mut state) };
        status == 0 && state == QUNS_ACCEPTS_NOTIFICATIONS && session_unlocked()
    }

    fn accessibility(&self) -> Accessibility {
        // Subset of the Windows Accessibility bindings used by this crate.
        #[repr(C)]
        struct HighContrast {
            size: u32,
            flags: u32,
            scheme: *mut u16,
        }

        const HIGH_CONTRAST_ON: u32 = 1;
        let mut contrast = HighContrast {
            size: size_of::<HighContrast>() as u32,
            flags: 0,
            scheme: ptr::null_mut(),
        };
        let mut animation = 0i32;
        unsafe {
            let contrast_read = SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                contrast.size,
                ptr::from_mut(&mut contrast).cast(),
                0,
            ) != 0;
            let animation_read = SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                ptr::from_mut(&mut animation).cast(),
                0,
            ) != 0;
            Accessibility {
                animate: animation_read && animation != 0,
                high_contrast: !contrast_read || contrast.flags & HIGH_CONTRAST_ON != 0,
            }
        }
    }

    fn post(&self, target: SystemTarget, notice: TaskNotice<'_>, sound: bool) -> bool {
        let hwnd = target.hwnd as HWND;
        let mut pid = 0;
        if unsafe { GetWindowThreadProcessId(hwnd, &mut pid) } == 0 || pid != std::process::id() {
            return false;
        }
        let data = shell_data(target, notice, sound);
        // Use the transient notification fields of the caller's existing icon.
        // Windows owns the banner, animation, contrast, DND and optional sound.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 }
    }
}

fn session_unlocked() -> bool {
    let mut buffer = ptr::null_mut();
    let mut size = 0;
    unsafe {
        if WTSQuerySessionInformationW(
            ptr::null_mut(),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut size,
        ) == 0
            || buffer.is_null()
        {
            return false;
        }

        let allowed = size as usize >= size_of::<WTSINFOEXW>() && {
            let info = &*buffer.cast::<WTSINFOEXW>();
            if info.Level != 1 {
                false
            } else {
                let session = &info.Data.WTSInfoExLevel1;
                session.SessionState == WTSActive
                    && session.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
            }
        };
        WTSFreeMemory(buffer.cast::<c_void>());
        allowed
    }
}

fn shell_data(target: SystemTarget, notice: TaskNotice<'_>, sound: bool) -> NOTIFYICONDATAW {
    let icon_flags = match notice.kind {
        NoticeKind::Completed => NIIF_INFO,
        NoticeKind::Failed => NIIF_ERROR,
    };
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: target.hwnd as HWND,
        uID: target.icon_id,
        uFlags: NIF_INFO | NIF_REALTIME,
        dwInfoFlags: icon_flags | NIIF_RESPECT_QUIET_TIME | if sound { 0 } else { NIIF_NOSOUND },
        ..Default::default()
    };
    encode_caption(notice.title, &mut data.szInfoTitle);
    encode_caption(notice.body, &mut data.szInfo);
    data
}

fn encode_caption(input: &str, output: &mut [u16]) {
    // The shell expects a terminated, valid UTF-16 buffer with no embedded NUL.
    let mut offset = 0;
    for character in input.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        let count = character.len_utf16();
        if offset + count >= output.len() {
            break;
        }
        character.encode_utf16(&mut output[offset..offset + count]);
        offset += count;
    }
    if let Some(terminator) = output.get_mut(offset) {
        *terminator = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_request_does_not_include_activation_or_icon_changes() {
        let target = SystemTarget::new(123, 9);
        let notice = TaskNotice {
            kind: NoticeKind::Completed,
            title: "Finished",
            body: "sample.zip",
        };
        let silent = shell_data(target, notice, false);
        assert_eq!(silent.hWnd as usize, 123);
        assert_eq!(silent.uID, 9);
        assert_eq!(silent.uFlags, NIF_INFO | NIF_REALTIME);
        assert_eq!(
            silent.dwInfoFlags,
            NIIF_INFO | NIIF_RESPECT_QUIET_TIME | NIIF_NOSOUND
        );
        assert!(silent.hIcon.is_null());
        assert_eq!(silent.uCallbackMessage, 0);
        assert_eq!(
            shell_data(target, notice, true).dwInfoFlags,
            NIIF_INFO | NIIF_RESPECT_QUIET_TIME
        );
    }

    #[test]
    fn captions_are_terminated_and_never_split_surrogates() {
        let mut output = [0; 5];
        encode_caption("中\0🎈尾", &mut output);
        assert_eq!(String::from_utf16(&output[..4]).unwrap(), "中 🎈");
        assert_eq!(output[4], 0);

        let mut short = [0; 3];
        encode_caption("A🎈", &mut short);
        assert_eq!(short, [b'A' as u16, 0, 0]);
    }
}
