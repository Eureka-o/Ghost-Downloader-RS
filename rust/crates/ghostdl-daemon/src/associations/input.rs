// SPDX-License-Identifier: GPL-3.0-only

use super::{AssociationKind, error, layout::{INSTALLER, Registry, Slot, Value}};
use ghostdl_core::task::TaskError;
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Read},
    os::windows::{fs::{MetadataExt, OpenOptionsExt}, io::AsRawHandle},
    path::{Component, Path, Prefix},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetFileInformationByHandle,
};

const MARKER: &str = "--open-associated";
const MAX_ARGUMENT: usize = 16_384;
const MAX_TORRENT: u64 = 4 * 1024 * 1024;
const MAX_EXE: u64 = 128 * 1024 * 1024;
const MAX_MANIFEST: usize = 256 * 1024;

#[derive(Debug)]
pub enum AssociationInvocation {
    Open(AssociatedSource),
    Wake,
    Launch,
}

/// Hold a local file's guard until it has been handed off or consumed.
#[derive(Debug)]
pub struct AssociatedSource {
    #[cfg(test)]
    kind: AssociationKind,
    raw: String,
    _file: Option<LockedFile>,
}

impl AssociatedSource {
    #[cfg(test)]
    pub fn kind(&self) -> AssociationKind { self.kind }
    pub fn as_str(&self) -> &str { &self.raw }
}

/// Arguments exclude argv[0]. Inspect this result before generic argv handling.
/// An invalid reserved invocation must never fall through to other switches.
pub fn parse_invocation(args: &[OsString]) -> Option<Result<AssociationInvocation, TaskError>> {
    if !args.iter().any(|arg| arg == MARKER
        || arg.to_str().is_some_and(|arg| arg.starts_with("--open-associated="))) {
        return None;
    }
    let result = (|| {
        let [marker, kind, value] = args else { return Err(bad_input()); };
        if marker != MARKER { return Err(bad_input()); }
        let kind = kind.to_str().and_then(AssociationKind::from_argument).ok_or_else(bad_input)?;
        validate_invocation(kind, value)
    })();
    Some(result)
}

/// Repeat validation at an IPC receiver or later file consumer.
pub fn validate_invocation(kind: AssociationKind, value: &OsStr) -> Result<AssociationInvocation, TaskError> {
    let raw = value.to_str().filter(|s| !s.is_empty() && s.len() <= MAX_ARGUMENT
        && s.trim() == *s && !s.chars().any(char::is_control) && !s.contains('"')).ok_or_else(bad_input)?;
    let file = match kind {
        AssociationKind::Torrent => {
            let path = Path::new(raw);
            if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("torrent")) {
                return Err(bad_input());
            }
            Some(LockedFile::open(path, MAX_TORRENT).map_err(|_| bad_input())?)
        }
        AssociationKind::Magnet => {
            if !starts_with(raw, "magnet:?") || !crate::torrent_pack::accepts(raw) { return Err(bad_input()); }
            None
        }
        AssociationKind::Ed2k => {
            if !starts_with(raw, "ed2k://") || crate::ed2k_pack::preview(raw).is_err() { return Err(bad_input()); }
            None
        }
        AssociationKind::AppUri => {
            let route = raw.strip_suffix('/').unwrap_or(raw);
            return if route.eq_ignore_ascii_case("ghostdownloader://wake") {
                Ok(AssociationInvocation::Wake)
            } else if route.eq_ignore_ascii_case("ghostdownloader://launch") {
                Ok(AssociationInvocation::Launch)
            } else {
                Err(bad_input())
            };
        }
    };
    Ok(AssociationInvocation::Open(AssociatedSource {
        #[cfg(test)]
        kind,
        raw: raw.into(),
        _file: file,
    }))
}

fn starts_with(value: &str, prefix: &str) -> bool {
    value.get(..prefix.len()).is_some_and(|value| value.eq_ignore_ascii_case(prefix))
}

fn bad_input() -> TaskError {
    error("association_input", "文件或链接关联参数无效")
}

pub(super) struct Installed {
    pub command_path: String,
    _registered: LockedFile,
    _running: LockedFile,
}

pub(super) fn installed(reg: &impl Registry) -> Result<Option<Installed>, TaskError> {
    let read = |name| reg.read(&Slot::new(INSTALLER, name));
    let Some(location) = read("InstallLocation")?.and_then(|entry| entry.as_text()) else {
        return Ok(None);
    };
    if read("Format")? != Some(Value::text("GhostDownloaderRS installer v1")) { return Ok(None); }
    let Some(manifest) = read("Payload")?.filter(|entry| entry.ty == 3 && entry.bytes.len() <= MAX_MANIFEST) else {
        return Ok(None);
    };
    let Some(version) = read("Version")?.and_then(|entry| entry.as_text()) else {
        return Ok(None);
    };
    let Some(receipt_hash) = read("PayloadSHA256")?.and_then(|entry| entry.as_text()) else {
        return Ok(None);
    };
    let Some(digest) = manifest_digest(&manifest.bytes, &version, &receipt_hash) else {
        return Ok(None);
    };
    let Some(path) = executable_path(&location) else { return Ok(None); };
    let current = std::env::current_exe().map_err(|_| {
        error("association_install", "无法验证当前应用的可执行程序")
    })?;
    Ok(verify_image(&path, &current, digest).ok())
}

pub(super) fn executable_path(location: &str) -> Option<std::path::PathBuf> {
    // Windows may interpret percent placeholders in a registered command.
    if location.contains('%') || location.encode_utf16().count() > 195 { return None; }
    let location = Path::new(location);
    validate_path(location).ok()?;
    Some(location.join("Ghost-Downloader-RS.exe"))
}

pub(super) fn manifest_digest<'a>(bytes: &'a [u8], version: &str, receipt: &str) -> Option<&'a str> {
    if bytes.len() > MAX_MANIFEST || hex(&Sha256::digest(bytes)) != receipt { return None; }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    if lines.next()? != "GHOSTDL-PAYLOAD-1" || lines.next()? != version { return None; }
    let mut found = None;
    for line in lines {
        let mut fields = line.split('\t');
        let (Some(kind), Some(path)) = (fields.next(), fields.next()) else { return None; };
        if !path.eq_ignore_ascii_case("Ghost-Downloader-RS.exe") { continue; }
        let digest = fields.next()?;
        if kind != "F" || path != "Ghost-Downloader-RS.exe" || fields.next().is_some() || found.is_some()
            || digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return None;
        }
        found = Some(digest);
    }
    found
}

pub(super) fn verify_image(registered: &Path, current: &Path, digest: &str) -> io::Result<Installed> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    if !current.file_name().is_some_and(|name| name.eq_ignore_ascii_case("Ghost-Downloader-RS.exe")) {
        return Err(invalid());
    }
    let registered_file = LockedFile::open(registered, MAX_EXE)?;
    let running_file = LockedFile::open(current, MAX_EXE)?;
    if registered_file.identity != running_file.identity { return Err(invalid()); }
    let mut reader = (&registered_file.file).take(MAX_EXE + 1);
    let mut sum = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let length = reader.read(&mut buf)?;
        if length == 0 { break; }
        sum.update(&buf[..length]);
    }
    if hex(&sum.finalize()) != digest { return Err(invalid()); }
    Ok(Installed { command_path: registered.to_str().ok_or_else(invalid)?.into(),
        _registered: registered_file, _running: running_file })
}

pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes.iter().flat_map(|byte| [DIGITS[(byte >> 4) as usize] as char, DIGITS[(byte & 15) as usize] as char]).collect()
}

#[derive(Debug)]
struct LockedFile {
    file: File,
    _ancestors: Vec<File>,
    identity: (u32, u64),
}

impl LockedFile {
    fn open(path: &Path, max: u64) -> io::Result<Self> {
        validate_path(path)?;
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let parents = path.ancestors().skip(1).filter(|path| path.has_root()).collect::<Vec<_>>();
        let mut handles = Vec::with_capacity(parents.len());
        for parent in parents.into_iter().rev() {
            let folder = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).open(parent)?;
            let metadata = folder.metadata()?;
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(invalid());
            }
            handles.push(folder);
        }
        let file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
        let metadata = file.metadata()?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if !metadata.is_file() || !(1..=max).contains(&metadata.len())
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || info.nNumberOfLinks != 1 {
            return Err(invalid());
        }
        let identity = (info.dwVolumeSerialNumber, u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow));
        Ok(Self { file, _ancestors: handles, identity })
    }
}

pub(super) fn validate_path(path: &Path) -> io::Result<()> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    let raw = path.to_str().ok_or_else(invalid)?;
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else { return Err(invalid()); };
    let Prefix::Disk(drive) = prefix.kind() else { return Err(invalid()); };
    if !matches!(parts.next(), Some(Component::RootDir)) || !raw.as_bytes().get(2).is_some_and(|b| *b == b'\\')
        || !raw[3..].split('\\').all(safe_name) || raw.encode_utf16().count() >= 260 {
        return Err(invalid());
    }
    let root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
    if unsafe { GetDriveTypeW(root.as_ptr()) } != 3 { return Err(invalid()); }
    Ok(())
}

fn safe_name(name: &str) -> bool {
    if name.is_empty() || name.ends_with(['.', ' ']) || name.contains(['/', ':', '"', '<', '>', '|', '?', '*'])
        || name.chars().any(char::is_control) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        && !stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| matches!(n, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
}
