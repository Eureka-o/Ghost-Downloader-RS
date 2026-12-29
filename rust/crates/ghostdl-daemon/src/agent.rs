// SPDX-License-Identifier: GPL-3.0-only
//! Only an actual CLI invocation selects a background service. A desktop launch,
//! file association or browser wake always belongs to the desktop instance.

use std::collections::HashMap;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{FILETIME, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject,
};

mod lifetime;
pub use lifetime::{Lifetimes, Owner};

pub struct Host {
    pid: u32,
    created: u64,
    handle: OwnedHandle,
}

impl Host {
    // Keep the handle, not just a PID. A replacement process must never extend
    // an old caller's lifetime. No access to terminate a host is requested.
    pub fn running(&self) -> bool {
        unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    fn open(pid: u32) -> Option<Self> {
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
        if raw.is_null() {
            return None;
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut start = FILETIME::default();
        let mut end = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if unsafe { GetProcessTimes(raw, &mut start, &mut end, &mut kernel, &mut user) } == 0
        {
            return None;
        }
        let created = u64::from(start.dwHighDateTime) << 32 | u64::from(start.dwLowDateTime);
        let host = Self { pid, created, handle };
        host.running().then_some(host)
    }
}

fn is_agent(image: &str) -> bool {
    matches!(image, "codex.exe" | "codex-app-server.exe" | "claude.exe" | "gemini.exe"
        | "agy.exe" | "opencode.exe")
}

// Stop at interactive applications. An editor, terminal or browser opened by an
// agent should not turn unrelated user operations into agent downloads.
fn is_wrapper(image: &str) -> bool {
    matches!(image, "pwsh.exe" | "powershell.exe" | "cmd.exe" | "python.exe" | "pythonw.exe"
        | "py.exe" | "node.exe" | "bash.exe" | "sh.exe" | "uv.exe" | "rtk.exe"
        | "codex-command-runner.exe" | "codex-windows-sandbox.exe")
}

fn find_host(client_pid: u32, parent_id: &mut Option<(u32, u64)>) -> Option<Host> {
    if client_pid == 0 {
        return None;
    }
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut parents = HashMap::new();
    let mut next = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while next != 0 {
        let end = entry.szExeFile.iter().position(|&v| v == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_ascii_lowercase();
        if entry.th32ProcessID == client_pid || is_agent(&name) || is_wrapper(&name) {
            parents.insert(entry.th32ProcessID, (entry.th32ParentProcessID, is_agent(&name)));
        }
        next = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }

    let mut pid = client_pid;
    let mut last_start = u64::MAX;
    for _ in 0..12 {
        let host = Host::open(pid)?;
        if host.created > last_start {
            return None; // The recorded parent PID has been reused.
        }
        if pid != client_pid && parent_id.is_none() {
            *parent_id = Some((pid, host.created));
        }
        // Use a verified direct parent for forced script mode even if it is
        // not an allowed wrapper. Do not walk past an unknown application.
        let (parent, agent) = parents.remove(&pid)?;
        if pid != client_pid && agent {
            return Some(host);
        }
        last_start = host.created;
        pid = parent;
    }
    None
}

pub fn caller(client_pid: u32) -> Option<Host> {
    find_host(client_pid, &mut None)
}

pub fn instance_name(raw: &str) -> Option<String> {
    (raw.len() <= 32
        && raw.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        .then(|| raw.to_ascii_lowercase())
}

/// The instance comes from the CLI parser or the internal daemon argument parser.
pub fn pipe_name(instance: Option<&str>) -> String {
    let base = ghostdl_core::ipc::agent_ipc_pipe_name();
    match instance {
        Some(name) => format!("{base}.Instance.{name}"),
        None => base,
    }
}

pub fn valid_session(value: &str) -> bool {
    value.len() <= 64 && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

pub fn use_agent(detected: Option<bool>) -> bool {
    match std::env::var("GHOSTDL_MODE").as_deref() {
        Ok("desktop") => false,
        Ok("agent") => true,
        _ => detected.unwrap_or_else(|| caller(std::process::id()).is_some()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names_are_normalized_and_restricted() {
        assert_eq!(instance_name("RePaIr_2-A").as_deref(), Some("repair_2-a"));
        assert_eq!(instance_name("A").as_deref(), Some("a"));
        assert!(instance_name(&"a".repeat(32)).is_some());
        assert!(instance_name(&"a".repeat(33)).is_none());
        for invalid in ["", "-x", "_x", "x.y", "x/y", "x\\y", "x y", "x\0y", "修复"] {
            assert!(instance_name(invalid).is_none(), "{invalid:?}");
        }
    }

    #[test]
    fn ordinary_shells_and_desktop_apps_are_not_hosts() {
        for name in ["codex.exe", "claude.exe", "agy.exe", "gemini.exe", "opencode.exe"] {
            assert!(is_agent(name));
        }
        for name in ["pwsh.exe", "powershell.exe", "python.exe", "node.exe", "cmd.exe"] {
            assert!(!is_agent(name) && is_wrapper(name));
        }
        for name in ["explorer.exe", "code.exe", "not-codex.exe", "windowsterminal.exe"] {
            assert!(!is_agent(name) && !is_wrapper(name));
        }
    }

    #[test]
    fn a_handle_tracks_the_specific_process_even_after_it_exits() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/q", "/c", "set /p x="])
            .stdin(std::process::Stdio::piped())
            .spawn().unwrap();
        let host = Host::open(child.id()).unwrap();
        assert!(host.running());
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(!host.running());
    }
}
