// SPDX-License-Identifier: GPL-3.0-only
use std::{io, ptr};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\GhostDownloaderRS";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn check(code: u32) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}

pub struct Registration(HKEY);

impl Registration {
    pub fn open() -> io::Result<Self> {
        let mut key = ptr::null_mut();
        check(unsafe {
            RegOpenKeyExW(HKEY_CURRENT_USER, wide(KEY).as_ptr(), 0,
                KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_64KEY, &mut key)
        })?;
        Ok(Self(key))
    }

    pub fn read(&self, name: &str) -> io::Result<String> {
        let mut data = [0u16; 1024];
        let mut bytes = std::mem::size_of_val(&data) as u32;
        check(unsafe {
            RegGetValueW(self.0, ptr::null(), wide(name).as_ptr(), RRF_RT_REG_SZ,
                ptr::null_mut(), data.as_mut_ptr().cast(), &mut bytes)
        })?;
        if bytes < 2 || bytes % 2 != 0 {
            return Err(io::Error::other("invalid install record"));
        }
        let value = String::from_utf16(&data[..bytes as usize / 2 - 1])
            .map_err(io::Error::other)?;
        if value.is_empty() || value.contains('\0') {
            return Err(io::Error::other("empty or invalid install record"));
        }
        Ok(value)
    }

    pub fn write(&self, name: &str, value: &str) -> io::Result<()> {
        let data = wide(value);
        check(unsafe {
            RegSetValueExW(self.0, wide(name).as_ptr(), 0, REG_SZ,
                data.as_ptr().cast(), (data.len() * 2) as u32)
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0); }
    }
}
