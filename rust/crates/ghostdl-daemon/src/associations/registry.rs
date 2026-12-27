// SPDX-License-Identifier: GPL-3.0-only

use super::{conflict, error, layout::{Registry, Slot, Value}};
use crate::win32::to_wide;
use ghostdl_core::task::TaskError;
use std::{mem::size_of, ptr::{null, null_mut}};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, LocalFree, WAIT_ABANDONED, WAIT_OBJECT_0},
    Security::{Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
    System::{
        Registry::{
            HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_CREATE_SUB_KEY, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE,
            KEY_SET_VALUE, KEY_WOW64_64KEY, REG_CREATED_NEW_KEY, REG_LINK, REG_OPTION_NON_VOLATILE,
            REG_OPTION_OPEN_LINK, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW, RegOpenKeyExW,
            RegQueryInfoKeyW, RegQueryValueExW, RegSetValueExW,
        },
        Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken, ReleaseMutex, WaitForSingleObject},
    },
    UI::Shell::SHChangeNotify,
};

const MAX_VALUE: u32 = 256 * 1024;
type Access = u32;

pub(super) const CURRENT_USER: WindowsRegistry = WindowsRegistry { root: HKEY_CURRENT_USER, writable: true };
pub(super) const LOCAL_MACHINE: WindowsRegistry = WindowsRegistry { root: HKEY_LOCAL_MACHINE, writable: false };

pub(super) struct WindowsRegistry {
    root: HKEY,
    writable: bool,
}

#[cfg(test)]
impl WindowsRegistry {
    pub(super) fn fixture(root: HKEY) -> Self {
        Self { root, writable: true }
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) { unsafe { RegCloseKey(self.0); } }
}

impl Registry for WindowsRegistry {
    fn read(&self, slot: &Slot) -> Result<Option<Value>, TaskError> {
        let Some(key) = open_path(self.root, &slot.0, KEY_QUERY_VALUE, false)? else { return Ok(None); };
        read(&key, &slot.1)
    }

    fn shape(&self, path: &str) -> Result<Option<(u32, u32)>, TaskError> {
        let Some(key) = open_path(self.root, path, KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS, false)? else {
            return Ok(None);
        };
        let (mut values, mut children) = (0, 0);
        check(unsafe { RegQueryInfoKeyW(key.0, null_mut(), null_mut(), null_mut(), &mut children,
            null_mut(), null_mut(), &mut values, null_mut(), null_mut(), null_mut(), null_mut()) })?;
        Ok(Some((values, children)))
    }

    fn change(&self, slot: &Slot, before: Option<&Value>, after: Option<&Value>) -> Result<(), TaskError> {
        if !self.writable { return Err(conflict()); }
        let key = open_path(self.root, &slot.0, KEY_QUERY_VALUE | KEY_SET_VALUE, after.is_some() && before.is_none())?;
        let Some(key) = key else {
            return if before.is_none() && after.is_none() { Ok(()) } else { Err(conflict()) };
        };
        if read(&key, &slot.1)?.as_ref() != before { return Err(conflict()); }
        if before == after { return Ok(()); }
        let name = to_wide(&slot.1);
        let status = unsafe {
            if let Some(value) = after {
                let data = if value.bytes.is_empty() { null() } else { value.bytes.as_ptr() };
                RegSetValueExW(key.0, name.as_ptr(), 0, value.ty, data, value.bytes.len() as u32)
            } else {
                RegDeleteValueW(key.0, name.as_ptr())
            }
        };
        check(status)
    }
}

fn split_user_classes(path: &str) -> Option<&str> {
    const PREFIX: &str = r"Software\Classes";
    let head = path.get(..PREFIX.len())?;
    if !head.eq_ignore_ascii_case(PREFIX) {
        return None;
    }
    match path.get(PREFIX.len()..) {
        Some("") => Some(""),
        Some(rest) => rest.strip_prefix('\\'),
        None => None,
    }
}

fn open_path(root: HKEY, path: &str, access: Access, create: bool) -> Result<Option<Key>, TaskError> {
    let mut handle: Option<Key> = None;
    let mut remainder = path;
    if root == HKEY_CURRENT_USER
        && let Some(rest) = split_user_classes(path)
    {
        // Windows mounts HKCU\Software\Classes as an OS-managed REG_LINK to <SID>_Classes;
        // follow only that root link and keep REG_LINK rejection on every child subkey.
        let desired = KEY_WOW64_64KEY
            | KEY_QUERY_VALUE
            | if rest.is_empty() {
                access
            } else if create {
                KEY_CREATE_SUB_KEY
            } else {
                0
            };
        let mut raw = null_mut();
        let name = to_wide(r"Software\Classes");
        let status = unsafe { RegOpenKeyExW(root, name.as_ptr(), 0, desired, &mut raw) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(status)?;
        if rest.is_empty() {
            return Ok(Some(Key(raw)));
        }
        handle = Some(Key(raw));
        remainder = rest;
    }
    let mut parts = remainder.split('\\').peekable();
    while let Some(segment) = parts.next() {
        let desired = KEY_WOW64_64KEY | KEY_QUERY_VALUE | if parts.peek().is_none() {
            access
        } else if create {
            KEY_CREATE_SUB_KEY
        } else {
            0
        };
        let parent = handle.as_ref().map_or(root, |key| key.0);
        let name = to_wide(segment);
        let key = match open_key(parent, &name, desired)? {
            Some(key) => key,
            None if !create => return Ok(None),
            None => {
                let (mut raw, mut disposition) = (null_mut(), 0);
                check(unsafe { RegCreateKeyExW(parent, name.as_ptr(), 0, null(), REG_OPTION_NON_VOLATILE,
                    desired, null(), &mut raw, &mut disposition) })?;
                let created = Key(raw);
                if disposition == REG_CREATED_NEW_KEY {
                    created
                } else {
                    drop(created);
                    open_key(parent, &name, desired)?.ok_or_else(conflict)?
                }
            }
        };
        handle = Some(key);
    }
    Ok(handle)
}

fn open_key(parent: HKEY, name: &[u16], access: Access) -> Result<Option<Key>, TaskError> {
    let mut raw = null_mut();
    let status = unsafe { RegOpenKeyExW(parent, name.as_ptr(), REG_OPTION_OPEN_LINK, access, &mut raw) };
    if status == ERROR_FILE_NOT_FOUND { return Ok(None); }
    check(status)?;
    let key = Key(raw);
    let (mut kind, mut size) = (0, 0);
    let link = to_wide("SymbolicLinkValue");
    let status = unsafe { RegQueryValueExW(key.0, link.as_ptr(), null(), &mut kind, null_mut(), &mut size) };
    if status == ERROR_SUCCESS && kind == REG_LINK {
        return Err(conflict());
    }
    if status != ERROR_FILE_NOT_FOUND { check(status)?; }
    Ok(Some(key))
}

fn read(key: &Key, name: &str) -> Result<Option<Value>, TaskError> {
    let name = to_wide(name);
    let (mut kind, mut size) = (0, 0);
    let status = unsafe { RegQueryValueExW(key.0, name.as_ptr(), null(), &mut kind, null_mut(), &mut size) };
    if status == ERROR_FILE_NOT_FOUND { return Ok(None); }
    check(status)?;
    if size > MAX_VALUE { return Err(conflict()); }
    let mut bytes = vec![0u8; size as usize];
    let data = if size == 0 { null_mut() } else { bytes.as_mut_ptr() };
    check(unsafe { RegQueryValueExW(key.0, name.as_ptr(), null(), &mut kind, data, &mut size) })?;
    if size as usize > bytes.len() { return Err(conflict()); }
    bytes.truncate(size as usize);
    Ok(Some(Value { ty: kind, bytes }))
}

fn check(status: u32) -> Result<(), TaskError> {
    if status == ERROR_SUCCESS { Ok(()) } else {
        Err(error("association_registry", "无法访问当前用户的关联注册表项"))
    }
}

pub(super) fn write_user_value(path: &str, name: &str, value: &Value) -> Result<(), TaskError> {
    let key = open_path(CURRENT_USER.root, path, KEY_QUERY_VALUE | KEY_SET_VALUE, true)?
        .ok_or_else(conflict)?;
    let name = to_wide(name);
    let data = if value.bytes.is_empty() { null() } else { value.bytes.as_ptr() };
    check(unsafe {
        RegSetValueExW(key.0, name.as_ptr(), 0, value.ty, data, value.bytes.len() as u32)
    })
}

pub(super) fn delete_app_uri_keys() -> Result<bool, TaskError> {
    const KEYS: [(&str, bool); 4] = [
        (r"ghostdownloader\shell\open\command", true),
        (r"ghostdownloader\shell\open", false),
        (r"ghostdownloader\shell", false),
        (r"ghostdownloader", true),
    ];
    let Some(classes) = open_path(
        CURRENT_USER.root,
        r"Software\Classes",
        KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS,
        false,
    )?
    else {
        return Ok(false);
    };
    let mut deleted = false;
    for (subpath, allow_values) in KEYS {
        let full = format!(r"Software\Classes\{subpath}");
        let Some((values, children)) = CURRENT_USER.shape(&full)? else { continue };
        if children != 0 || (!allow_values && values != 0) {
            break;
        }
        let wide = to_wide(subpath);
        let status = unsafe { RegDeleteKeyW(classes.0, wide.as_ptr()) };
        if status == ERROR_FILE_NOT_FOUND {
            continue;
        }
        check(status)?;
        deleted = true;
    }
    Ok(deleted)
}

pub(super) fn notify() {
    // SHCNE_ASSOCCHANGED and SHCNF_IDLIST with no item parameters.
    unsafe { SHChangeNotify(0x0800_0000, 0, null(), null()); }
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) { unsafe { CloseHandle(self.0); } }
}

/// Share Setup's per-user mutex, including across interactive sessions.
pub(super) struct SetupLock(Handle);

impl SetupLock {
    pub fn acquire() -> Result<Self, TaskError> {
        let sid = user_sid().ok_or_else(busy)?;
        let name = to_wide(&format!("Global\\GhostDownloaderRS.Setup.{sid}"));
        let raw = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if raw.is_null() { return Err(busy()); }
        let handle = Handle(raw);
        match unsafe { WaitForSingleObject(handle.0, 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(handle)),
            _ => Err(busy()),
        }
    }
}

impl Drop for SetupLock {
    fn drop(&mut self) { unsafe { ReleaseMutex(self.0.0); } }
}

fn busy() -> TaskError {
    TaskError::retryable("association_busy", "安装、卸载或另一关联操作正在运行", None)
}

fn user_sid() -> Option<String> {
    unsafe {
        let mut raw = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) == 0 { return None; }
        let token = Handle(raw);
        let mut needed = 0;
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed);
        if !(size_of::<TOKEN_USER>() as u32..=4096).contains(&needed) { return None; }
        let mut words = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(token.0, TokenUser, words.as_mut_ptr().cast(), needed, &mut needed) == 0 {
            return None;
        }
        let user = &*words.as_ptr().cast::<TOKEN_USER>();
        let mut text = null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 || text.is_null() { return None; }
        let length = (0..192).find(|&index| *text.add(index) == 0);
        let sid = length.and_then(|length| String::from_utf16(std::slice::from_raw_parts(text, length)).ok());
        LocalFree(text.cast());
        sid
    }
}
