// SPDX-License-Identifier: GPL-3.0-only

use super::{
    UpgradeError,
    release::{SETUP_LIMIT, Version, parse_hex},
};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, GetDriveTypeW,
    GetFileInformationByHandle, MOVEFILE_WRITE_THROUGH, MoveFileExW, SetFileInformationByHandle,
};

const INSTALLED_EXE: &str = "Ghost-Downloader-RS.exe";
const UNINSTALLER: &str = "Uninstall.exe";
const INSTALL_FORMAT: &str = "GhostDownloaderRS installer v1";
const MANIFEST_FORMAT: &str = "GHOSTDL-PAYLOAD-1";
const MANIFEST_LIMIT: usize = 256 * 1024;

/// Values read by the caller from the current user's 64-bit installer registration.
/// The installer record is not accepted from an IPC client.
pub struct InstallRecord {
    pub format: String,
    pub install_location: PathBuf,
    pub version: String,
    pub payload: Vec<u8>,
    pub payload_sha256: String,
    pub uninstaller_sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstalledTarget {
    pub(super) dir: PathBuf,
    pub(super) version: Version,
    exe_digest: [u8; 32],
    uninstall_digest: [u8; 32],
}

/// Use the actual current executable and running application version, rather than a path supplied
/// by the UI. Portable mode only exposes the release page and manual assets.
pub fn verify_installation(
    running_exe: &Path,
    current: &str,
    portable: bool,
    record: &InstallRecord,
) -> Result<InstalledTarget, UpgradeError> {
    if portable
        || record.format != INSTALL_FORMAT
        || record.version != current
        || record.payload.len() > MANIFEST_LIMIT
        || !running_exe
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(INSTALLED_EXE))
    {
        return Err(UpgradeError::ManualOnly);
    }
    let version = Version::parse(current).ok_or(UpgradeError::ManualOnly)?;
    let declared = parse_hex(&record.payload_sha256).ok_or(UpgradeError::ManualOnly)?;
    if <[u8; 32]>::from(Sha256::digest(&record.payload)) != declared {
        return Err(UpgradeError::ManualOnly);
    }
    let exe_digest = manifest_exe(&record.payload, current)?;
    let uninstall_digest = parse_hex(&record.uninstaller_sha256).ok_or(UpgradeError::ManualOnly)?;
    let running_dir = running_exe.parent().ok_or(UpgradeError::UnsafePath)?;
    let _registered = hold_directory(&record.install_location)?;
    let _running = hold_directory(running_dir)?;
    let dir = fs::canonicalize(&record.install_location)?;
    if fs::canonicalize(running_dir)? != dir {
        return Err(UpgradeError::ManualOnly);
    }
    let target = InstalledTarget {
        dir,
        version,
        exe_digest,
        uninstall_digest,
    };
    target.revalidate()?;
    Ok(target)
}

fn manifest_exe(manifest: &[u8], current: &str) -> Result<[u8; 32], UpgradeError> {
    let text = std::str::from_utf8(manifest).map_err(|_| UpgradeError::ManualOnly)?;
    let mut lines = text.lines();
    if lines.next() != Some(MANIFEST_FORMAT) || lines.next() != Some(current) {
        return Err(UpgradeError::ManualOnly);
    }
    let mut found = None;
    for line in lines {
        let mut columns = line.split('\t');
        if columns.next() == Some("F")
            && columns
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(INSTALLED_EXE))
        {
            let digest = columns
                .next()
                .and_then(parse_hex)
                .ok_or(UpgradeError::ManualOnly)?;
            if found.replace(digest).is_some() || columns.next().is_some() {
                return Err(UpgradeError::ManualOnly);
            }
        }
    }
    found.ok_or(UpgradeError::ManualOnly)
}

impl InstalledTarget {
    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub(super) fn revalidate(&self) -> Result<(), UpgradeError> {
        for (name, expected) in [
            (INSTALLED_EXE, &self.exe_digest),
            (UNINSTALLER, &self.uninstall_digest),
        ] {
            let file =
                PinnedFile::open(&self.dir.join(name)).map_err(|_| UpgradeError::InstallChanged)?;
            let size = file
                .file
                .metadata()
                .map_err(|_| UpgradeError::InstallChanged)?
                .len();
            if !(1..=SETUP_LIMIT).contains(&size) || file.verify_digest(size, expected).is_err() {
                return Err(UpgradeError::InstallChanged);
            }
        }
        Ok(())
    }
}

pub(super) struct PinnedFile {
    path: PathBuf,
    pub(super) file: File,
    identity: FileIdentity,
    _dirs: Vec<File>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileIdentity(u32, u32, u32);

fn file_identity(file: &File) -> Result<FileIdentity, UpgradeError> {
    let meta = file.metadata()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: info is writable and the file handle stays open during the call.
    let valid = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    if !valid || !meta.is_file() || is_reparse(&meta) || info.nNumberOfLinks != 1 {
        return Err(UpgradeError::UnsafePath);
    }
    Ok(FileIdentity(
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

impl PinnedFile {
    pub(super) fn open(path: &Path) -> Result<Self, UpgradeError> {
        Self::open_for(path, GENERIC_READ)
    }

    fn open_for(path: &Path, access: u32) -> Result<Self, UpgradeError> {
        if !path.file_name().is_some_and(safe_name) {
            return Err(UpgradeError::UnsafePath);
        }
        let dirs = hold_directory(path.parent().ok_or(UpgradeError::UnsafePath)?)?;
        let file = OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let identity = file_identity(&file)?;
        Ok(Self {
            path: path.to_owned(),
            file,
            identity,
            _dirs: dirs,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn verify_digest(&self, size: u64, digest: &[u8; 32]) -> Result<(), UpgradeError> {
        if self.file.metadata()?.len() != size || size > SETUP_LIMIT {
            return Err(UpgradeError::Size);
        }
        let mut input = &self.file;
        input.seek(SeekFrom::Start(0))?;
        let mut input = input.take(size + 1);
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 128 * 1024];
        let mut read = 0;
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
            read += count as u64;
        }
        if read != size {
            return Err(UpgradeError::Size);
        }
        if <[u8; 32]>::from(hash.finalize()) != *digest {
            return Err(UpgradeError::Digest);
        }
        Ok(())
    }
}

pub(super) fn discard(path: &Path, size: u64, digest: &[u8; 32]) -> Result<(), UpgradeError> {
    let file = PinnedFile::open_for(path, GENERIC_READ | DELETE)?;
    file.verify_digest(size, digest)?;
    delete(file)?;
    if let Some(parent) = path.parent() {
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

fn delete(file: PinnedFile) -> Result<(), UpgradeError> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: file was opened for deletion and info is live through the call.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn is_reparse(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn safe_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        !name.is_empty()
            && !name.ends_with(['.', ' '])
            && !name
                .chars()
                .any(|ch| ch.is_control() || r#"<>:"/\|?*"#.contains(ch))
    })
}

fn hold_directory(dir: &Path) -> Result<Vec<File>, UpgradeError> {
    let mut parts = dir.components();
    if !matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || parts.next() != Some(Component::RootDir)
        || parts.any(|part| !matches!(part, Component::Normal(name) if safe_name(name)))
    {
        return Err(UpgradeError::UnsafePath);
    }
    let mut ancestors: Vec<_> = dir.ancestors().collect();
    ancestors.reverse();
    let root = wide(ancestors[0]);
    // SAFETY: the string is a nul-terminated local drive root. Exclude network volumes.
    if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
        return Err(UpgradeError::UnsafePath);
    }
    let mut handles = Vec::with_capacity(ancestors.len());
    for ancestor in ancestors {
        let handle = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(ancestor)?;
        let meta = handle.metadata()?;
        if !meta.is_dir() || is_reparse(&meta) {
            return Err(UpgradeError::UnsafePath);
        }
        handles.push(handle);
    }
    Ok(handles)
}

pub(super) fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

pub(super) struct Pending {
    dir: PathBuf,
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    committed: bool,
    identity: Option<FileIdentity>,
    dirs: Vec<File>,
}

impl Pending {
    pub(super) fn create(data_dir: &Path) -> Result<Self, UpgradeError> {
        let _parents = hold_directory(data_dir)?;
        let id = crate::win32::generate_url_safe_token(18);
        if id.len() != 24
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(UpgradeError::UnsafePath);
        }
        let dir = data_dir.join(format!(".ghostdl-upgrade-{id}"));
        fs::create_dir(&dir)?;
        let dirs = hold_directory(&dir)?;
        let mut pending = Self {
            path: dir.join("payload.part"),
            dir,
            writer: None,
            committed: false,
            identity: None,
            dirs,
        };
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .open(&pending.path)?;
        pending.identity = Some(file_identity(&file)?);
        pending.writer = Some(BufWriter::with_capacity(128 * 1024, file));
        Ok(pending)
    }

    pub(super) fn append(&mut self, bytes: &[u8]) -> Result<(), UpgradeError> {
        self.writer
            .as_mut()
            .ok_or(UpgradeError::UnsafePath)?
            .write_all(bytes)?;
        Ok(())
    }

    pub(super) fn finish(&mut self, name: &str) -> Result<PinnedFile, UpgradeError> {
        if !safe_name(OsStr::new(name)) {
            return Err(UpgradeError::UnsafePath);
        }
        if let Some(mut writer) = self.writer.take() {
            writer.flush()?;
            writer.get_ref().sync_all()?;
        }
        let partial = PinnedFile::open(&self.path)?;
        if Some(partial.identity) != self.identity {
            return Err(UpgradeError::UnsafePath);
        }
        // Keep the Internet zone on web-downloaded executables and archives for the handoff.
        let mut zone_name = self.path.as_os_str().to_owned();
        zone_name.push(":Zone.Identifier");
        let mut zone = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(zone_name)?;
        zone.write_all(b"[ZoneTransfer]\r\nZoneId=3\r\n")?;
        zone.sync_all()?;
        drop(zone);
        drop(partial);
        let ready = self.dir.join(name);
        let from = wide(&self.path);
        let to = wide(&ready);
        // SAFETY: both paths are nul-terminated and live through the no-replace move.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        self.path = ready;
        let file = PinnedFile::open(&self.path)?;
        if Some(file.identity) != self.identity {
            return Err(UpgradeError::UnsafePath);
        }
        Ok(file)
    }

    pub(super) fn commit(mut self, file: PinnedFile) -> PathBuf {
        self.committed = true;
        file.path.clone()
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            let (file, _) = writer.into_parts();
            drop(file);
        }
        if !self.committed {
            if let Ok(file) = PinnedFile::open_for(&self.path, GENERIC_READ | DELETE)
                && Some(file.identity) == self.identity
            {
                let _ = delete(file);
            }
            self.dirs.clear();
            let _ = fs::remove_dir(&self.dir);
        }
    }
}
