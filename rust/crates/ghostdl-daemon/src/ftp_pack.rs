//! On-demand FTP downloads. The coordinator owns task state and final publication.

#[path = "ftp_pack/curl.rs"]
mod curl;
#[path = "ftp_pack/listing.rs"]
mod listing;

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, GetFileInformationByHandle,
};

use curl::Request;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FtpTlsMode {
    Implicit,
    Explicit,
}

#[derive(Clone)]
struct Credentials {
    username: String,
    password: String,
}

#[derive(Clone)]
pub struct FtpSource {
    url: String,
    tls: Option<FtpTlsMode>,
    credentials: Option<Credentials>,
    name: Option<String>,
}

impl FtpSource {
    pub fn parse(input: &str) -> Result<Self, FtpError> {
        Self::parse_inner(input, None)
    }

    pub fn parse_with_tls(input: &str, mode: FtpTlsMode) -> Result<Self, FtpError> {
        Self::parse_inner(input, Some(mode))
    }

    fn parse_inner(input: &str, mode: Option<FtpTlsMode>) -> Result<Self, FtpError> {
        let input = input.trim_matches(' ');
        if input.len() > 8_192
            || input.contains(['\\', '?', '#'])
            || input.chars().any(char::is_control)
        {
            return Err(FtpError::InvalidUrl);
        }
        let (scheme, rest) = input.split_once("://").ok_or(FtpError::InvalidUrl)?;
        let root = rest.find('/').unwrap_or(rest.len());
        let (authority, raw_path) = rest.split_at(root);
        if authority.is_empty() || authority.chars().any(char::is_whitespace) {
            return Err(FtpError::InvalidUrl);
        }
        let (userinfo, host) = match authority.split_once('@') {
            Some((userinfo, host)) if !host.contains('@') => (Some(userinfo), host),
            Some(_) => return Err(FtpError::InvalidUrl),
            None => (None, authority),
        };
        let credentials = userinfo.map(parse_credentials).transpose()?;
        let endpoint = Url::parse(&format!("ftp://{host}/")).map_err(|_| FtpError::InvalidUrl)?;
        let hostname = endpoint.host_str().ok_or(FtpError::InvalidUrl)?;
        // The URL parser omits an explicit :21 when parsing an FTP authority.
        let port = match host.rsplit_once(':') {
            Some((_, raw)) if !host.ends_with(']') => {
                let port = raw.parse::<u16>().map_err(|_| FtpError::InvalidUrl)?;
                if port == 0 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(FtpError::InvalidUrl);
                }
                Some(port)
            }
            _ => None,
        };
        let tls = if scheme.eq_ignore_ascii_case("ftps") {
            Some(mode.unwrap_or(if port == Some(21) {
                FtpTlsMode::Explicit
            } else {
                FtpTlsMode::Implicit
            }))
        } else if scheme.eq_ignore_ascii_case("ftp") && mode.is_none() {
            None
        } else {
            return Err(FtpError::InvalidUrl);
        };
        let mut url = format!(
            "{}://{hostname}",
            if tls.is_some() { "ftps" } else { "ftp" }
        );
        let default_port = if tls == Some(FtpTlsMode::Implicit) {
            990
        } else {
            21
        };
        let port = port.unwrap_or(default_port);
        if port != default_port || tls == Some(FtpTlsMode::Explicit) {
            url.push(':');
            url.push_str(&port.to_string());
        }
        url.push('/');

        let directory = raw_path.is_empty() || raw_path.ends_with('/');
        let mut name = None;
        if raw_path.len() > 1 {
            let segments = raw_path[1..].strip_suffix('/').unwrap_or(&raw_path[1..]);
            for (index, segment) in segments.split('/').enumerate() {
                let decoded = decode(segment)?;
                if !valid_segment(&decoded) {
                    return Err(FtpError::InvalidUrl);
                }
                if index != 0 {
                    url.push('/');
                }
                append_segment(&mut url, &decoded);
                name = Some(decoded);
            }
            if directory {
                url.push('/');
            }
        }
        Ok(Self {
            url,
            tls,
            credentials,
            name,
        })
    }

    pub fn redacted_url(&self) -> &str {
        &self.url
    }

    pub fn tls_mode(&self) -> Option<FtpTlsMode> {
        self.tls
    }

    pub fn has_credentials(&self) -> bool {
        self.credentials.is_some()
    }

    fn directory(&self) -> bool {
        self.url.ends_with('/')
    }

    fn as_directory(&self) -> Self {
        let mut source = self.clone();
        if !source.directory() {
            source.url.push('/');
        }
        source
    }

    fn child(&self, name: &str, directory: bool) -> Option<Self> {
        if !valid_segment(name) {
            return None;
        }
        let mut source = self.as_directory();
        append_segment(&mut source.url, name);
        if directory {
            source.url.push('/');
        }
        source.name = Some(name.to_owned());
        (source.url.len() <= 8_192).then_some(source)
    }
}

impl fmt::Debug for FtpSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FtpSource")
            .field("url", &self.url)
            .field("tls", &self.tls)
            .finish()
    }
}

fn parse_credentials(userinfo: &str) -> Result<Credentials, FtpError> {
    let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let username = decode(username)?;
    let password = decode(password)?;
    if username.is_empty() || username.contains(':') {
        return Err(FtpError::InvalidUrl);
    }
    Ok(Credentials { username, password })
}

fn decode(raw: &str) -> Result<String, FtpError> {
    let mut bytes = raw.bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let hi = bytes.next().and_then(hex).ok_or(FtpError::InvalidUrl)?;
        let lo = bytes.next().and_then(hex).ok_or(FtpError::InvalidUrl)?;
        decoded.push(hi * 16 + lo);
    }
    let decoded = String::from_utf8(decoded).map_err(|_| FtpError::InvalidUrl)?;
    if decoded.chars().any(char::is_control) {
        return Err(FtpError::InvalidUrl);
    }
    Ok(decoded)
}

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

fn valid_segment(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
        && !name.to_ascii_lowercase().contains(";type=")
}

fn append_segment(url: &mut String, name: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            url.push(byte as char);
        } else {
            url.push('%');
            url.push(HEX[(byte >> 4) as usize] as char);
            url.push(HEX[(byte & 15) as usize] as char);
        }
    }
}

#[derive(Clone, Debug)]
pub enum FtpProbe {
    File(FtpFile),
    Directory(Vec<FtpEntry>),
}

#[derive(Clone, Debug)]
pub struct FtpEntry {
    source: FtpSource,
    size: Option<u64>,
}

impl FtpEntry {
    pub fn name(&self) -> &str {
        self.source.name.as_deref().unwrap_or("")
    }

    pub fn size(&self) -> Option<u64> {
        self.size
    }

    pub fn is_directory(&self) -> bool {
        self.source.directory()
    }

    pub fn source(&self) -> &FtpSource {
        &self.source
    }

    pub fn file(&self) -> Option<FtpFile> {
        (!self.is_directory()).then(|| FtpFile {
            source: self.source.clone(),
            size: self.size,
            modified: None,
            supports_rest: false,
        })
    }
}

#[derive(Clone, Debug)]
pub struct FtpFile {
    source: FtpSource,
    size: Option<u64>,
    modified: Option<String>,
    supports_rest: bool,
}

impl FtpFile {
    pub fn name(&self) -> &str {
        self.source.name.as_deref().unwrap_or("")
    }

    pub fn size(&self) -> Option<u64> {
        self.size
    }

    pub fn last_modified(&self) -> Option<&str> {
        self.modified.as_deref()
    }

    pub fn source(&self) -> &FtpSource {
        &self.source
    }

    pub fn checkpoint(&self) -> Option<FtpCheckpoint> {
        if !self.supports_rest {
            return None;
        }
        Some(FtpCheckpoint {
            url: self.source.url.clone(),
            tls: self.source.tls,
            size: self.size?,
            modified: self.modified.clone()?,
        })
    }
}

/// FTP restart validator. Persist with the owning task and part path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FtpCheckpoint {
    url: String,
    tls: Option<FtpTlsMode>,
    size: u64,
    modified: String,
}

pub async fn probe(source: FtpSource, cancel: CancellationToken) -> Result<FtpProbe, FtpError> {
    tokio::task::spawn_blocking(move || {
        if source.directory() {
            return list(&source, &cancel).map(FtpProbe::Directory);
        }
        let head = stat_file(&source, &cancel);
        match &head {
            Ok(file) if file.size.is_some() || file.modified.is_some() => {
                return head.map(FtpProbe::File);
            }
            Ok(_) | Err(FtpError::Client(9 | 78)) => (),
            Err(_) => return head.map(FtpProbe::File),
        }
        match list(&source.as_directory(), &cancel) {
            Ok(entries) => Ok(FtpProbe::Directory(entries)),
            Err(FtpError::Client(9 | 78)) if head.is_ok() => {
                // Servers can omit both SIZE and MDTM. Ask the parent for its entry.
                let mut parent = source.clone();
                parent
                    .url
                    .truncate(parent.url.rfind('/').ok_or(FtpError::InvalidUrl)? + 1);
                list(&parent, &cancel)?
                    .into_iter()
                    .find(|entry| entry.source.url == source.url)
                    .and_then(|entry| entry.file())
                    .map(FtpProbe::File)
                    .ok_or(FtpError::Client(78))
            }
            Err(FtpError::Client(9 | 78)) => head.map(FtpProbe::File),
            Err(err) => Err(err),
        }
    })
    .await
    .map_err(|_| FtpError::Process)?
}

fn stat_file(source: &FtpSource, cancel: &CancellationToken) -> Result<FtpFile, FtpError> {
    let bytes = bounded_request(source, Request::Head, 4_096, cancel)?;
    let headers = std::str::from_utf8(&bytes).map_err(|_| FtpError::UnexpectedData)?;
    let mut file = FtpFile {
        source: source.clone(),
        size: None,
        modified: None,
        supports_rest: false,
    };
    for (field, value) in headers.lines().filter_map(|line| line.split_once(':')) {
        let value = value.trim();
        if field.eq_ignore_ascii_case("content-length") {
            file.size = Some(value.parse().map_err(|_| FtpError::UnexpectedData)?);
        } else if field.eq_ignore_ascii_case("last-modified") && !value.is_empty() {
            file.modified = Some(value.to_owned());
        } else if field.eq_ignore_ascii_case("accept-ranges") && value.eq_ignore_ascii_case("bytes")
        {
            file.supports_rest = true;
        }
    }
    Ok(file)
}

fn list(source: &FtpSource, cancel: &CancellationToken) -> Result<Vec<FtpEntry>, FtpError> {
    const MAX_LIST: usize = 4 * 1024 * 1024;
    match bounded_request(source, Request::Mlsd, MAX_LIST, cancel) {
        Ok(data) => listing::parse(source, &data, true),
        Err(FtpError::Client(19)) => {
            let data = bounded_request(source, Request::List, MAX_LIST, cancel)?;
            listing::parse(source, &data, false)
        }
        Err(err) => Err(err),
    }
}

fn bounded_request(
    source: &FtpSource,
    request: Request,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, FtpError> {
    struct Bounded(Vec<u8>, usize);
    impl Write for Bounded {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.len() > self.1 - self.0.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut sink = Bounded(Vec::new(), limit);
    curl::run(source, request, &mut sink, cancel, || {})?;
    Ok(sink.0)
}

#[derive(Clone, Copy, Debug)]
pub struct FtpProgress {
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FtpTransfer {
    Paused { received_bytes: u64 },
    Ready { received_bytes: u64 },
}

/// Ready owns no open file handles. Final rename and conflict policy belong to the caller.
#[allow(
    dead_code,
    reason = "The standalone FTP harness exercises the unthrottled entry point."
)]
pub async fn transfer(
    file: FtpFile,
    output_folder: PathBuf,
    partial_path: PathBuf,
    resume: Option<FtpCheckpoint>,
    cancel: CancellationToken,
    on_progress: impl FnMut(FtpProgress) + Send + 'static,
) -> Result<FtpTransfer, FtpError> {
    transfer_limited(
        file,
        output_folder,
        partial_path,
        resume,
        cancel,
        |_| true,
        on_progress,
    )
    .await
}

/// Acquire bandwidth for each new body chunk before writing it to the partial.
/// The callback runs on the pipe reader and returns false when cancelled.
pub async fn transfer_limited(
    file: FtpFile,
    output_folder: PathBuf,
    partial_path: PathBuf,
    resume: Option<FtpCheckpoint>,
    cancel: CancellationToken,
    acquire_bytes: impl FnMut(usize) -> bool + Send + 'static,
    on_progress: impl FnMut(FtpProgress) + Send + 'static,
) -> Result<FtpTransfer, FtpError> {
    tokio::task::spawn_blocking(move || {
        transfer_blocking(
            file,
            &output_folder,
            &partial_path,
            resume,
            &cancel,
            acquire_bytes,
            on_progress,
        )
    })
    .await
    .map_err(|_| FtpError::Process)?
}

fn transfer_blocking(
    file: FtpFile,
    output_folder: &Path,
    partial_path: &Path,
    resume: Option<FtpCheckpoint>,
    cancel: &CancellationToken,
    mut acquire_bytes: impl FnMut(usize) -> bool + Send,
    mut on_progress: impl FnMut(FtpProgress),
) -> Result<FtpTransfer, FtpError> {
    let fresh = stat_file(&file.source, cancel)?;
    let checkpoint = fresh.checkpoint();
    if file
        .checkpoint()
        .is_some_and(|previous| Some(previous) != checkpoint)
        || resume
            .as_ref()
            .is_some_and(|previous| Some(previous) != checkpoint.as_ref())
    {
        return Err(FtpError::ResumeMismatch);
    }
    let mut output = open_part(output_folder, partial_path)?;
    let offset = output.seek(SeekFrom::End(0)).map_err(|_| FtpError::Io)?;
    if offset != 0 && (resume.is_none() || fresh.size.is_none_or(|size| offset >= size)) {
        return Err(FtpError::ResumeMismatch);
    }
    let total = fresh.size;
    let bytes = AtomicU64::new(offset);
    let mut writer = PartWriter {
        output,
        bytes: &bytes,
        acquire_bytes: &mut acquire_bytes,
        total,
        tail: None,
    };
    let mut last = Instant::now();
    let mut previous = offset;
    on_progress(FtpProgress {
        received_bytes: offset,
        total_bytes: total,
        speed_bps: 0,
    });
    let mut result = curl::run(
        &file.source,
        Request::Get(offset),
        &mut writer,
        cancel,
        || {
            let elapsed = last.elapsed();
            if elapsed >= Duration::from_millis(200) {
                let received = bytes.load(Relaxed);
                on_progress(FtpProgress {
                    received_bytes: received,
                    total_bytes: total,
                    speed_bps: received.saturating_sub(previous).saturating_mul(1_000)
                        / elapsed.as_millis() as u64,
                });
                previous = received;
                last = Instant::now();
            }
        },
    );
    if result.is_ok() && offset != 0 {
        result = stat_file(&file.source, cancel).and_then(|after| {
            (after.checkpoint() == checkpoint)
                .then_some(())
                .ok_or(FtpError::ResumeMismatch)
        });
        if result.is_err() {
            // Only the bytes appended by this attempt are unverified.
            writer.output.set_len(offset).map_err(|_| FtpError::Io)?;
            bytes.store(offset, Relaxed);
        }
    }
    if matches!(result, Err(FtpError::Cancelled)) || cancel.is_cancelled() {
        writer.output.sync_data().map_err(|_| FtpError::Io)?;
        let received_bytes = bytes.load(Relaxed);
        on_progress(FtpProgress {
            received_bytes,
            total_bytes: total,
            speed_bps: 0,
        });
        return Ok(FtpTransfer::Paused { received_bytes });
    }
    if let Err(err) = result {
        writer.output.sync_data().map_err(|_| FtpError::Io)?;
        return Err(err);
    }
    let received_bytes = bytes.load(Relaxed) + u64::from(writer.tail.is_some());
    if total.is_some_and(|size| received_bytes != size) {
        writer.output.sync_data().map_err(|_| FtpError::Io)?;
        return Err(FtpError::UnexpectedData);
    }
    if let Some(tail) = writer.tail {
        writer.output.write_all(&[tail]).map_err(|_| FtpError::Io)?;
    }
    writer.output.sync_data().map_err(|_| FtpError::Io)?;
    drop(writer);
    on_progress(FtpProgress {
        received_bytes,
        total_bytes: total,
        speed_bps: 0,
    });
    Ok(FtpTransfer::Ready { received_bytes })
}

fn open_part(output_folder: &Path, partial_path: &Path) -> Result<File, FtpError> {
    let name = partial_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(FtpError::InvalidTarget)?;
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let dos_device = matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
        .is_some_and(|suffix| suffix.chars().count() == 1 && "0123456789¹²³".contains(suffix));
    if !output_folder.is_absolute()
        || partial_path.parent() != Some(output_folder)
        || !name.ends_with(".part")
        || name.contains([':', '/', '\\', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
        || dos_device
    {
        return Err(FtpError::InvalidTarget);
    }
    let output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(partial_path)
        .map_err(|_| FtpError::Io)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // The handle is live through this call and points to a file opened without following its final reparse point.
    let ok = unsafe { GetFileInformationByHandle(output.as_raw_handle(), &mut info) };
    if ok == 0
        || info.nNumberOfLinks != 1
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(FtpError::InvalidTarget);
    }
    Ok(output)
}

struct PartWriter<'a> {
    output: File,
    bytes: &'a AtomicU64,
    acquire_bytes: &'a mut (dyn FnMut(usize) -> bool + Send),
    total: Option<u64>,
    tail: Option<u8>,
}

impl Write for PartWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let Some((&last, prefix)) = data.split_last() else {
            return Ok(0);
        };
        let pending = u64::from(self.tail.is_some());
        let next = self
            .bytes
            .load(Relaxed)
            .checked_add(pending + data.len() as u64)
            .ok_or(io::ErrorKind::InvalidData)?;
        if self.total.is_some_and(|total| next > total) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if !(self.acquire_bytes)(data.len()) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        // Keep the final byte pending until curl receives the server's completion reply.
        if let Some(tail) = self.tail {
            self.output.write_all(&[tail])?;
            self.bytes.fetch_add(1, Relaxed);
        }
        self.output.write_all(prefix)?;
        self.bytes.fetch_add(prefix.len() as u64, Relaxed);
        self.tail = Some(last);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FtpError {
    InvalidUrl,
    InvalidTarget,
    Unavailable,
    Process,
    Client(i32),
    Cancelled,
    UnexpectedData,
    ResumeMismatch,
    Io,
}

impl fmt::Display for FtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidUrl => "Invalid FTP or FTPS URL",
            Self::InvalidTarget => "Invalid FTP partial file path",
            Self::Unavailable => "Windows system curl is unavailable",
            Self::Process => "FTP client process failed",
            Self::Client(code) => return write!(f, "FTP client failed (curl exit {code})"),
            Self::Cancelled => "FTP request cancelled",
            Self::UnexpectedData => "Unexpected or oversized FTP response",
            Self::ResumeMismatch => {
                "FTP partial file cannot be resumed with the current remote metadata"
            }
            Self::Io => "FTP partial file I/O failed",
        })
    }
}

impl std::error::Error for FtpError {}
