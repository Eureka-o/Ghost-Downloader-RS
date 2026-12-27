// SPDX-License-Identifier: GPL-3.0-only

use super::PortableError;
use serde::{Serialize, de::DeserializeOwned};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetDriveTypeW, GetFileInformationByHandle, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

pub(super) const MARKER_LIMIT: u64 = 8 * 1024;
const LOCK: &str = ".ghostdl-storage.lock";
const LOCK_STAMP: &[u8] = b"ghostdl-storage-lock-v1";

pub(super) fn safe_name(value: &OsStr) -> bool {
    let Some(name) = value.to_str() else {
        return false;
    };
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn validate_absolute(path: &Path, local_only: bool) -> Result<(), PortableError> {
    let mut parts = path.components();
    let allowed_prefix = match parts.next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => true,
            Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => {
                !local_only && safe_name(host) && safe_name(share)
            }
            _ => false,
        },
        _ => false,
    };
    if !allowed_prefix
        || parts.next() != Some(Component::RootDir)
        || parts.any(|part| !matches!(part, Component::Normal(name) if safe_name(name)))
    {
        return Err(PortableError::UnsafePath);
    }
    Ok(())
}

fn validate_relative(path: &Path) -> Result<(), PortableError> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(name) if safe_name(name)))
    {
        return Err(PortableError::UnsafePath);
    }
    Ok(())
}

fn no_reparse(meta: &Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

fn local_ancestors(path: &Path) -> Result<Vec<&Path>, PortableError> {
    validate_absolute(path, true)?;
    let mut ancestors: Vec<_> = path.ancestors().collect();
    ancestors.reverse();
    let root: Vec<_> = ancestors[0].as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: root is a nul-terminated volume root. Accept removable and fixed local media.
    if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
        return Err(PortableError::UnsafePath);
    }
    Ok(ancestors)
}

pub(super) fn directory(path: &Path, missing_ok: bool) -> Result<bool, PortableError> {
    for ancestor in local_ancestors(path)? {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.is_dir() && no_reparse(&meta) => {}
            Ok(_) => return Err(PortableError::UnsafePath),
            Err(err) if missing_ok && err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(true)
}

/// Refuse junctions and keep verified parent directories from being renamed during writes.
pub(super) fn hold_directory(path: &Path) -> Result<Vec<File>, PortableError> {
    let ancestors = local_ancestors(path)?;
    let mut handles = Vec::with_capacity(ancestors.len());
    for ancestor in ancestors {
        let handle = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(ancestor)?;
        let meta = handle.metadata()?;
        if !meta.is_dir() || !no_reparse(&meta) {
            return Err(PortableError::UnsafePath);
        }
        handles.push(handle);
    }
    Ok(handles)
}

pub(super) fn ensure_profile_base(path: &Path) -> Result<(), PortableError> {
    if !directory(path, true)? {
        let parent = path.parent().ok_or(PortableError::UnsafePath)?;
        let _handles = hold_directory(parent)?;
        fs::create_dir(path)?;
    }
    Ok(())
}

/// A relative path is explicit profile-relative data. Root-relative, drive-relative and device
/// paths are rejected. Explicit absolute preferences can be retained without touching the target.
pub fn decode_path(root: &Path, path: &Path) -> Result<PathBuf, PortableError> {
    if path.is_absolute() {
        validate_absolute(path, false)?;
        return Ok(path.to_owned());
    }
    validate_relative(path)?;
    let root_present = directory(root, true)?;
    let destination = root.join(path);
    // Existing links could otherwise turn a moveable, profile-relative value into an escape.
    if !root_present {
        return Ok(destination);
    }
    let mut item = root.to_owned();
    for component in path.components() {
        item.push(component.as_os_str());
        match fs::symlink_metadata(&item) {
            Ok(meta) if no_reparse(&meta) && (item == destination || meta.is_dir()) => {}
            Ok(_) => return Err(PortableError::UnsafePath),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(destination)
}

fn move_new(from: &Path, to: &Path) -> Result<(), PortableError> {
    let from: Vec<_> = from.as_os_str().encode_wide().chain([0]).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: both vectors contain nul-terminated paths and outlive the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn unique_temp(dir: &Path) -> Result<(PathBuf, File), PortableError> {
    let id = crate::win32::generate_url_safe_token(18);
    if !super::valid_id(&id) {
        return Err(PortableError::InvalidMarker);
    }
    let path = dir.join(format!(".ghostdl-storage-{id}.tmp"));
    let file = new_file(&path)?;
    Ok((path, file))
}

fn install_lock(dir: &Path, lock: &Path) -> Result<(), PortableError> {
    let (temp, mut file) = unique_temp(dir)?;
    let written = file.write_all(LOCK_STAMP).and_then(|()| file.sync_all());
    drop(file);
    let result = written
        .map_err(PortableError::from)
        .and_then(|()| move_new(&temp, lock));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    match result {
        Err(PortableError::Io(std::io::ErrorKind::AlreadyExists)) => Ok(()),
        other => other,
    }
}

/// Persist absolute paths under the current profile as relocatable paths. Other paths remain
/// explicitly absolute and are not copied as part of a profile migration.
pub fn encode_path(root: &Path, path: &Path) -> Result<PathBuf, PortableError> {
    let absolute = decode_path(root, path)?;
    if let Ok(relative) = absolute.strip_prefix(root)
        && !relative.as_os_str().is_empty()
    {
        decode_path(root, relative)?;
        return Ok(relative.to_owned());
    }
    Ok(absolute)
}

fn regular_file(file: &File) -> Result<(), PortableError> {
    let meta = file.metadata()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: info is writable and the file handle stays open for the duration of the call.
    let valid = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    if !valid || !meta.is_file() || !no_reparse(&meta) || info.nNumberOfLinks != 1 {
        return Err(PortableError::UnsafePath);
    }
    Ok(())
}

pub(super) fn read_bytes(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, PortableError> {
    let options = &mut OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    regular_file(&file)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(PortableError::Limit);
    }
    Ok(Some(bytes))
}

pub(super) fn read_json<T: DeserializeOwned>(
    path: &Path,
    limit: u64,
) -> Result<Option<T>, PortableError> {
    read_bytes(path, limit)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| PortableError::InvalidData))
        .transpose()
}

fn new_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn write_json<T: Serialize>(mut file: File, value: &T) -> Result<(), PortableError> {
    serde_json::to_writer_pretty(&mut file, value).map_err(|error| {
        error
            .io_error_kind()
            .map_or(PortableError::InvalidData, PortableError::Io)
    })?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

pub(super) struct SwitchLock {
    _file: File,
    _parents: Vec<File>,
}

impl SwitchLock {
    pub(super) fn acquire(dir: &Path) -> Result<Self, PortableError> {
        let parents = hold_directory(dir)?;
        let path = dir.join(LOCK);
        let options = &mut OpenOptions::new();
        options
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                install_lock(dir, &path)?;
                options.open(&path)?
            }
            Err(err) => return Err(err.into()),
        };
        regular_file(&file)?;
        file.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => PortableError::Busy,
            TryLockError::Error(err) => err.into(),
        })?;
        let mut stamp = Vec::new();
        (&file)
            .take(LOCK_STAMP.len() as u64 + 1)
            .read_to_end(&mut stamp)?;
        if stamp != LOCK_STAMP {
            return Err(PortableError::InvalidMarker);
        }
        Ok(Self {
            _file: file,
            _parents: parents,
        })
    }
}

pub(super) struct NewProfile {
    pub(super) root: PathBuf,
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    committed: bool,
    _parents: Vec<File>,
}

impl NewProfile {
    pub(super) fn create(root: PathBuf) -> Result<Self, PortableError> {
        let parent = root.parent().ok_or(PortableError::UnsafePath)?;
        let parents = hold_directory(parent)?;
        fs::create_dir(&root)?;
        Ok(Self {
            root,
            files: Vec::new(),
            dirs: Vec::new(),
            committed: false,
            _parents: parents,
        })
    }

    pub(super) fn subdirectory(&mut self, name: &str) -> Result<(), PortableError> {
        let _guard = hold_directory(&self.root)?;
        let path = self.root.join(name);
        fs::create_dir(&path)?;
        self.dirs.push(path);
        Ok(())
    }

    pub(super) fn write<T: Serialize>(
        &mut self,
        relative: &Path,
        value: &T,
    ) -> Result<(), PortableError> {
        validate_relative(relative)?;
        let path = self.root.join(relative);
        let _guard = hold_directory(path.parent().ok_or(PortableError::UnsafePath)?)?;
        let file = new_file(&path)?;
        self.files.push(path);
        write_json(file, value)
    }

    pub(super) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for NewProfile {
    fn drop(&mut self) {
        if self.committed || directory(&self.root, false).is_err() {
            return;
        }
        for path in &self.files {
            if let Some(parent) = path.parent()
                && let Ok(_guard) = hold_directory(parent)
            {
                let _ = fs::remove_file(path);
            }
        }
        for dir in self.dirs.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
        let _ = fs::remove_dir(&self.root);
    }
}

pub(super) fn replace_marker<T: Serialize>(
    dir: &Path,
    marker: &Path,
    value: &T,
    replace: bool,
) -> Result<(), PortableError> {
    let (temp, file) = unique_temp(dir)?;
    let result = write_json(file, value).and_then(|()| {
        if replace {
            return crate::win32::atomic_replace_file(&temp, marker).map_err(Into::into);
        }
        // Initial activation uses a no-replace move so an unexpected marker is left intact.
        move_new(&temp, marker)
    });
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
