#[path = "open_file.rs"]
mod open_file;
#[path = "window.rs"]
mod window;

use super::{Action, NativePrompt, error};
use ghostdl_core::task::TaskError;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GetLastError, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    RevertToSelf, SE_PRIVILEGE_ENABLED, SecurityImpersonation, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenImpersonation,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken, SetThreadToken};

pub(super) use window::{close_prompt, prompt_visible_for_action, show_prompt};

#[link(name = "user32")]
unsafe extern "system" {
    fn ExitWindowsEx(flags: u32, reason: u32) -> i32;
}

#[link(name = "powrprof", kind = "raw-dylib")]
unsafe extern "system" {
    fn SetSuspendState(hibernate: u8, force: u8, disable_wake_events: u8) -> u8;
}

const EWX_LOGOFF: u32 = 0;
const EWX_REBOOT: u32 = 0x0000_0002;
const EWX_POWEROFF: u32 = 0x0000_0008;
const SHTDN_REASON_FLAG_PLANNED: u32 = 0x8000_0000;

pub(super) fn execute(
    action: &Action,
    prompt: &NativePrompt,
    graceful_exit: &CancellationToken,
) -> Result<(), TaskError> {
    match action {
        Action::Quit => {
            prompt.commit()?;
            graceful_exit.cancel();
            Ok(())
        }
        Action::OpenFile(path) => {
            let document = open_file::read_document(path)?;
            prompt.commit()?;
            window::show_document(document)
        }
        Action::Logoff => {
            prompt.commit()?;
            exit_windows(EWX_LOGOFF)
        }
        Action::Shutdown | Action::Restart | Action::Sleep => {
            let _privilege = ShutdownPrivilege::enable()?;
            prompt.commit()?;
            match action {
                Action::Shutdown => exit_windows(EWX_POWEROFF),
                Action::Restart => exit_windows(EWX_REBOOT),
                Action::Sleep => {
                    // Normal suspend, with no force, hibernation, or change to wake events.
                    if unsafe { SetSuspendState(0, 0, 0) } == 0 {
                        Err(error(
                            "schedule_os",
                            "Windows declined the scheduled sleep request.",
                        ))
                    } else {
                        Ok(())
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

fn exit_windows(flags: u32) -> Result<(), TaskError> {
    // Omit both force flags so applications can handle end-session normally.
    if unsafe { ExitWindowsEx(flags, SHTDN_REASON_FLAG_PLANNED) } == 0 {
        Err(error(
            "schedule_os",
            "Windows declined the scheduled session action.",
        ))
    } else {
        Ok(())
    }
}

struct ShutdownPrivilege {
    _token: OwnedHandle,
}

impl ShutdownPrivilege {
    fn enable() -> Result<Self, TaskError> {
        let denied = || {
            error(
                "schedule_privilege",
                "Windows did not grant the current session power-action permission.",
            )
        };
        unsafe {
            let mut base = null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY,
                &mut base,
            ) == 0
            {
                return Err(denied());
            }
            let base = OwnedHandle::from_raw_handle(base);
            use std::os::windows::io::AsRawHandle;
            let mut temporary = null_mut();
            if DuplicateTokenEx(
                base.as_raw_handle(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_IMPERSONATE | TOKEN_QUERY,
                null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut temporary,
            ) == 0
            {
                return Err(denied());
            }
            let temporary = OwnedHandle::from_raw_handle(temporary);
            let name: Vec<_> = "SeShutdownPrivilege"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut luid = LUID::default();
            if LookupPrivilegeValueW(null(), name.as_ptr(), &mut luid) == 0 {
                return Err(denied());
            }
            let change = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            if AdjustTokenPrivileges(
                temporary.as_raw_handle(),
                0,
                &change,
                0,
                null_mut(),
                null_mut(),
            ) == 0
                || GetLastError() != ERROR_SUCCESS
                || SetThreadToken(null(), temporary.as_raw_handle()) == 0
            {
                return Err(denied());
            }
            Ok(Self { _token: temporary })
        }
    }
}

impl Drop for ShutdownPrivilege {
    fn drop(&mut self) {
        // Privilege was enabled on a duplicate thread token only. Detach that
        // token before returning to the coordinator's normal session handling.
        if unsafe { RevertToSelf() } == 0 {
            let _ = unsafe { SetThreadToken(null(), null_mut()) };
        }
    }
}
