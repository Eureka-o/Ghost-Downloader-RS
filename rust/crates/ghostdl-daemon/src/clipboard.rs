// SPDX-License-Identifier: GPL-3.0-only

//! Opt-in, read-only clipboard suggestions. Only the caller can submit a task.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::hash::{BuildHasher, RandomState};
use std::time::{Duration, Instant};
use url::{Host, Url};

pub const INTERNAL_COPY_FORMAT: &str = "Ghost Downloader RS.Clipboard.Internal.v1";
pub const MAX_URL_BYTES: usize = 2048;
const QUIET_REPEAT: Duration = Duration::from_secs(30);
const MAX_RECENT: usize = 32;
const UNICODE_TEXT: u32 = 13;
const FILE_DROP: u32 = 15;
const EXCLUDED_FORMATS: [&str; 5] = [
    INTERNAL_COPY_FORMAT,
    "ExcludeClipboardContentFromMonitorProcessing",
    "CanIncludeInClipboardHistory",
    "CanUploadToCloudClipboard",
    "Clipboard Viewer Ignore",
];

trait ClipboardSource {
    type Open<'s>: ClipboardItem
    where
        Self: 's;
    fn sequence(&self) -> u32;
    fn open(&self) -> Option<Self::Open<'_>>;
}

trait ClipboardItem {
    fn has_external_owner(&self) -> bool;
    fn has_format(&self, format: u32) -> bool;
    fn read_unicode(&self) -> Option<String>;
}

struct UpdateFilter {
    sequence: Cell<u32>,
    busy: Cell<bool>,
    hashes: RandomState,
    recent: RefCell<VecDeque<(u64, Instant)>>,
}

impl UpdateFilter {
    fn new(sequence: u32) -> Self {
        Self {
            sequence: Cell::new(sequence),
            busy: Cell::new(false),
            hashes: RandomState::new(),
            recent: RefCell::new(VecDeque::new()),
        }
    }

    fn update(
        &self,
        source: &impl ClipboardSource,
        excluded: &[u32],
        now: Instant,
    ) -> Option<String> {
        if self.busy.replace(true) {
            return None;
        }
        let _busy = Busy(&self.busy);
        let announced = source.sequence();
        if announced == 0 || announced == self.sequence.get() {
            return None;
        }
        let item = source.open()?;
        let sequence = source.sequence();
        if sequence == 0 || sequence != announced {
            return None;
        }
        self.sequence.set(sequence);
        if !item.has_external_owner()
            || item.has_format(FILE_DROP)
            || excluded.iter().any(|&format| item.has_format(format))
            || !item.has_format(UNICODE_TEXT)
        {
            return None;
        }
        let text = item.read_unicode()?;
        // Delayed rendering may change the clipboard sequence during the read.
        if source.sequence() != sequence {
            return None;
        }
        drop(item);
        let url = public_candidate(&text)?;
        let hash = self.hashes.hash_one(url.as_str());
        let mut recent = self.recent.borrow_mut();
        recent.retain(|&(_, at)| now.saturating_duration_since(at) < QUIET_REPEAT);
        if recent.iter().any(|&(seen, _)| seen == hash) {
            return None;
        }
        if recent.len() == MAX_RECENT {
            recent.pop_front();
        }
        recent.push_back((hash, now));
        Some(text)
    }
}

struct Busy<'a>(&'a Cell<bool>);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn public_candidate(text: &str) -> Option<Url> {
    if text.len() > MAX_URL_BYTES
        || !text.is_ascii()
        || text
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        || text.contains(['?', '#', '\\'])
    {
        return None;
    }
    let (scheme, rest) = text.split_once("://")?;
    let port = match scheme.to_ascii_lowercase().as_str() {
        "http" => "80",
        "https" => "443",
        _ => return None,
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty()
        || authority.contains(['@', '%'])
        || authority
            .split_once(':')
            .is_some_and(|(_, value)| value != port)
    {
        return None;
    }
    let url = Url::parse(text).ok()?;
    let Some(Host::Domain(domain)) = url.host() else {
        return None;
    };
    if !public_domain(domain) || !path.split('/').all(safe_segment) {
        return None;
    }
    Some(url)
}

fn public_domain(domain: &str) -> bool {
    let Some((_, suffix)) = domain.rsplit_once('.') else {
        return false;
    };
    if domain.len() > 253
        || suffix.len() < 2
        || !(suffix.bytes().all(|byte| byte.is_ascii_alphabetic()) || suffix.starts_with("xn--"))
        || matches!(
            suffix,
            "localhost"
                | "local"
                | "localdomain"
                | "internal"
                | "intranet"
                | "private"
                | "lan"
                | "home"
                | "corp"
                | "test"
                | "invalid"
                | "example"
                | "onion"
                | "i2p"
                | "arpa"
        )
    {
        return false;
    }
    domain.split('.').all(|part| {
        !part.is_empty()
            && part.len() <= 63
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !sensitive_words(part)
    })
}

fn safe_segment(segment: &str) -> bool {
    let mut bytes = segment.as_bytes().iter().copied();
    let mut decoded = Vec::with_capacity(segment.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let Some(high) = bytes.next().and_then(|b| char::from(b).to_digit(16)) else {
                return false;
            };
            let Some(low) = bytes.next().and_then(|b| char::from(b).to_digit(16)) else {
                return false;
            };
            decoded.push((high * 16 + low) as u8);
        } else if byte.is_ascii_alphanumeric() || b"-._~!$'()*+,".contains(&byte) {
            decoded.push(byte);
        } else {
            return false;
        }
    }
    let Ok(value) = std::str::from_utf8(&decoded) else {
        return false;
    };
    if matches!(value, "." | "..") || value.chars().any(|ch| {
        ch.is_control() || ch.is_whitespace() && ch != ' '
            || "/\\@?#%:=;&<>\"".contains(ch)
            || matches!(ch, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    }) || sensitive_words(value) {
        return false;
    }
    !value.split('.').any(|part| {
        part.len() >= 24
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    })
}

fn sensitive_words(value: &str) -> bool {
    value
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "password"
                    | "passwd"
                    | "passcode"
                    | "secret"
                    | "token"
                    | "apikey"
                    | "credential"
                    | "credentials"
                    | "login"
                    | "signin"
                    | "oauth"
                    | "sso"
                    | "reset"
                    | "session"
                    | "signature"
                    | "invite"
                    | "private"
                    | "localhost"
            )
        })
}

fn decode_unicode(units: &[u16]) -> Option<String> {
    let end = units
        .iter()
        .take(MAX_URL_BYTES + 1)
        .position(|&unit| unit == 0)?;
    let text = String::from_utf16(&units[..end]).ok()?;
    (text.len() <= MAX_URL_BYTES).then_some(text)
}

#[cfg(windows)]
pub use native::ClipboardListener;

#[cfg(windows)]
mod native {
    use super::*;
    use std::{io, ptr, rc::Rc, slice};
    use windows_sys::Win32::{
        Foundation::{HANDLE, HGLOBAL, HWND},
        System::{
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Threading::GetCurrentThreadId,
        },
        UI::WindowsAndMessaging::GetWindowThreadProcessId,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn AddClipboardFormatListener(hwnd: HWND) -> i32;
        fn RemoveClipboardFormatListener(hwnd: HWND) -> i32;
        fn GetClipboardSequenceNumber() -> u32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
        fn OpenClipboard(hwnd: HWND) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardOwner() -> HWND;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn GetClipboardData(format: u32) -> HANDLE;
    }

    fn format_id(name: &str) -> io::Result<u32> {
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let id = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
        if id == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(id)
        }
    }

    /// Own this on the tray HWND's thread and drop it before HWND destruction.
    pub struct ClipboardListener {
        source: Source,
        excluded: [u32; EXCLUDED_FORMATS.len()],
        filter: UpdateFilter,
        owner_thread: std::marker::PhantomData<Rc<()>>,
    }

    impl ClipboardListener {
        pub fn register(hwnd: HWND) -> io::Result<Self> {
            if hwnd.is_null()
                || unsafe {
                    GetWindowThreadProcessId(hwnd, ptr::null_mut()) != GetCurrentThreadId()
                }
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Clipboard listener requires the HWND owner thread",
                ));
            }
            let mut excluded = [0; EXCLUDED_FORMATS.len()];
            for (slot, name) in excluded.iter_mut().zip(EXCLUDED_FORMATS) {
                *slot = format_id(name)?;
            }
            if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let source = Source(hwnd);
            let filter = UpdateFilter::new(source.sequence());
            Ok(Self {
                source,
                excluded,
                filter,
                owner_thread: std::marker::PhantomData,
            })
        }

        /// Handle `WM_CLIPBOARDUPDATE`. A result is a local confirmation candidate.
        pub fn on_update(&self) -> Option<String> {
            self.filter
                .update(&self.source, &self.excluded, Instant::now())
        }
    }

    impl Drop for ClipboardListener {
        fn drop(&mut self) {
            unsafe {
                RemoveClipboardFormatListener(self.source.0);
            }
        }
    }

    struct Source(HWND);
    impl ClipboardSource for Source {
        type Open<'s> = OpenItem;

        fn sequence(&self) -> u32 {
            unsafe { GetClipboardSequenceNumber() }
        }

        fn open(&self) -> Option<OpenItem> {
            (unsafe { OpenClipboard(self.0) } != 0).then(|| OpenItem)
        }
    }

    struct OpenItem;
    impl Drop for OpenItem {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    impl ClipboardItem for OpenItem {
        fn has_external_owner(&self) -> bool {
            let owner = unsafe { GetClipboardOwner() };
            if owner.is_null() {
                return false;
            }
            let mut pid = 0;
            (unsafe { GetWindowThreadProcessId(owner, &mut pid) != 0 })
                && pid != 0
                && pid != std::process::id()
        }

        fn has_format(&self, format: u32) -> bool {
            unsafe { IsClipboardFormatAvailable(format) != 0 }
        }

        fn read_unicode(&self) -> Option<String> {
            let data: HGLOBAL = unsafe { GetClipboardData(UNICODE_TEXT) };
            if data.is_null() {
                return None;
            }
            let bytes = unsafe { GlobalSize(data) };
            let capacity = bytes / size_of::<u16>();
            if capacity == 0 || bytes > (MAX_URL_BYTES + 1) * size_of::<u16>() + 16 {
                return None;
            }
            let locked = ptr::NonNull::new(unsafe { GlobalLock(data) }.cast::<u16>())?;
            let text = decode_unicode(unsafe { slice::from_raw_parts(locked.as_ptr(), capacity) });
            unsafe {
                GlobalUnlock(data);
            }
            text
        }
    }
}

