// SPDX-License-Identifier: GPL-3.0-only

use super::{
    PublisherTrust,
    disk::{PinnedFile, wide},
};
use std::ffi::c_void;
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE, HWND, TRUST_E_NOSIGNATURE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::core::GUID;

// The WinTrust module is not enabled in the daemon's windows-sys features.
// These C layouts are the WINTRUST_* structures for WTD_CHOICE_FILE.
#[repr(C)]
struct FileInfo {
    size: u32,
    path: *const u16,
    file: HANDLE,
    known_subject: *mut GUID,
}

#[repr(C)]
struct TrustData {
    size: u32,
    policy_callback: *mut c_void,
    sip_client: *mut c_void,
    ui: u32,
    revocation_checks: u32,
    choice: u32,
    file_info: *mut FileInfo,
    state_action: u32,
    state_data: HANDLE,
    url: *mut u16,
    provider_flags: u32,
    ui_context: u32,
    signature_settings: *mut c_void,
}

struct TrustLibrary(HMODULE);

impl Drop for TrustLibrary {
    fn drop(&mut self) {
        // SAFETY: the module was loaded successfully and we hold its load reference.
        unsafe { FreeLibrary(self.0) };
    }
}

type VerifyTrust = unsafe extern "system" fn(HWND, *mut GUID, *mut c_void) -> i32;

pub(super) fn publisher(file: &PinnedFile) -> PublisherTrust {
    const NO_UI: u32 = 2;
    const CHOICE_FILE: u32 = 1;
    const VERIFY: u32 = 1;
    const CLOSE: u32 = 2;
    const CACHE_ONLY_URL_RETRIEVAL: u32 = 0x1000;
    const DISABLE_MD2_MD4: u32 = 0x2000;

    let name: Vec<_> = "wintrust.dll".encode_utf16().chain([0]).collect();
    // SAFETY: the filename is nul-terminated and resolution is restricted to System32.
    let module = unsafe { LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return PublisherTrust::Untrusted;
    }
    let library = TrustLibrary(module);
    // SAFETY: this symbol has the documented WinVerifyTrust signature in the system DLL.
    let Some(symbol) = (unsafe { GetProcAddress(library.0, c"WinVerifyTrust".as_ptr().cast()) })
    else {
        return PublisherTrust::Untrusted;
    };
    let verify: VerifyTrust = unsafe { std::mem::transmute(symbol) };

    let path = wide(file.path());
    let mut info = FileInfo {
        size: std::mem::size_of::<FileInfo>() as u32,
        path: path.as_ptr(),
        file: file.file.as_raw_handle(),
        known_subject: null_mut(),
    };
    let mut data = TrustData {
        size: std::mem::size_of::<TrustData>() as u32,
        policy_callback: null_mut(),
        sip_client: null_mut(),
        ui: NO_UI,
        revocation_checks: 0,
        choice: CHOICE_FILE,
        file_info: &mut info,
        state_action: VERIFY,
        state_data: null_mut(),
        url: null_mut(),
        provider_flags: CACHE_ONLY_URL_RETRIEVAL | DISABLE_MD2_MD4,
        ui_context: 1, // WTD_UICONTEXT_INSTALL
        signature_settings: null_mut(),
    };
    let mut action = GUID::from_u128(0x00aac56b_cd44_11d0_8cc2_00c04fc295ee);
    // SAFETY: the file stays open and all structures and pointed-to data outlive both calls.
    // The provider state opened for verification is closed even if verification fails.
    let status = unsafe {
        let status = verify(null_mut(), &mut action, (&raw mut data).cast());
        data.state_action = CLOSE;
        let _ = verify(null_mut(), &mut action, (&raw mut data).cast());
        status
    };
    match status {
        0 => PublisherTrust::Trusted,
        TRUST_E_NOSIGNATURE => PublisherTrust::Unsigned,
        _ => PublisherTrust::Untrusted,
    }
}
