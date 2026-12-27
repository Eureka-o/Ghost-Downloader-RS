// SPDX-License-Identifier: GPL-3.0-only

use super::link::Link;
use crate::storage::Storage;
use ghostdl_core::task::{TaskError, TaskRecord};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
};

const MAX_METADATA: u64 = 64 * 1024;

pub(super) fn executable(data_root: &Path) -> Result<PathBuf, TaskError> {
    let path = data_root.join("tools").join("kelpie.exe");
    let missing = || {
        TaskError::permanent(
            "ed2k_kelpie_missing",
            "请在 Ghost Downloader RS 私有数据目录的 tools 文件夹中手动放置受信任的 kelpie.exe",
            None,
        )
    };
    if !file_stamp(&path)
        .map_err(|_| missing())?
        .is_some_and(|stamp| stamp.size != 0)
    {
        return Err(missing());
    }
    Ok(path)
}

pub(super) fn validate_lists(lists: &[PathBuf]) -> Result<(), TaskError> {
    if lists.len() <= 64
        && lists
            .iter()
            .all(|path| file_stamp(path).is_ok_and(|file| file.is_some()))
    {
        Ok(())
    } else {
        Err(TaskError::permanent(
            "ed2k_bootstrap_path",
            "Kelpie 引导列表必须是本机磁盘上的普通文件",
            None,
        ))
    }
}

pub(super) fn validate_target(record: &TaskRecord) -> Result<(), TaskError> {
    let folder = &record.output_folder;
    let name = OsStr::new(&record.name);
    if !local_absolute(folder)
        || [
            (&record.partial_path, "part"),
            (&record.progress_path, "ghd"),
        ]
        .into_iter()
        .any(|(path, extension)| {
            path.parent() != Some(folder.as_path())
                || !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
                || path
                    .file_name()
                    .is_none_or(|entry| !valid_component(entry) || entry.eq_ignore_ascii_case(name))
        })
        || !valid_component(name)
    {
        return Err(target_error());
    }
    checked_dirs(folder, true).map_err(|_| target_error())
}

pub(super) struct State {
    root: PathBuf,
    pub(super) data: PathBuf,
    pub(super) resuming: bool,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Owner {
    schema: u8,
    hash: String,
    size: u64,
    partial: PathBuf,
}

impl Owner {
    fn new(record: &TaskRecord, link: &Link) -> Self {
        Self {
            schema: 1,
            hash: link.hash.clone(),
            size: link.size,
            partial: record.partial_path.clone(),
        }
    }
}

impl State {
    pub(super) fn open(
        storage: &Storage,
        record: &TaskRecord,
        link: &Link,
    ) -> Result<Self, TaskError> {
        let root = task_dir(storage, record)?;
        let mut state = Self {
            data: root.join("kelpie"),
            root,
            resuming: false,
        };
        checked_dirs(state.root.parent().ok_or_else(state_error)?, true)
            .map_err(|_| state_error())?;
        let partial = file_stamp(&record.partial_path).map_err(|_| target_error())?;
        let owner = Owner::new(record, link);
        if present(&state.root).map_err(|_| state_error())? {
            state.check_owner(&owner)?;
            if let Some(partial) = partial {
                state.resuming = true;
                checked_dirs(&state.data, false).map_err(|_| state_error())?;
                if partial.size > link.size {
                    return Err(state_error());
                }
                if state.ready(&record.partial_path, link.size)? {
                    return Ok(state);
                }
                if file_stamp(&state.data.join("state.json"))
                    .map_err(|_| state_error())?
                    .is_none()
                {
                    return Err(state_error());
                }
                // The native checkpoint has the piece map. Its bytes are opaque
                // to Ghost Downloader RS and are passed back to the same Kelpie data folder.
                return Ok(state);
            }
            // A removed partial cannot use the old native piece map.
            state.remove()?;
        } else if partial.is_some() {
            return Err(TaskError::permanent(
                "ed2k_foreign_partial",
                "已存在无法确认归属的 eD2k 临时文件，文件已保留",
                None,
            ));
        }
        fs::create_dir(&state.root).map_err(|_| state_error())?;
        write_new(&state.root.join("owner.json"), &owner).map_err(|_| state_error())?;
        fs::create_dir(&state.data).map_err(|_| state_error())?;
        Ok(state)
    }

    fn check_owner(&self, expected: &Owner) -> Result<(), TaskError> {
        checked_dirs(&self.root, false).map_err(|_| state_error())?;
        if read_small::<Owner>(&self.root.join("owner.json")).map_err(|_| state_error())?
            != *expected
        {
            return Err(state_error());
        }
        Ok(())
    }

    pub(super) fn ready(&self, part: &Path, size: u64) -> Result<bool, TaskError> {
        let marker = self.root.join("ready.json");
        if !present(&marker).map_err(|_| state_error())? {
            return Ok(false);
        }
        let saved: FileStamp = read_small(&marker).map_err(|_| state_error())?;
        let actual = file_stamp(part).map_err(|_| target_error())?;
        if saved.size != size || Some(saved) != actual {
            return Err(state_error());
        }
        Ok(true)
    }

    pub(super) fn mark_ready(&self, part: &Path, size: u64) -> Result<(), TaskError> {
        let stamp = file_stamp(part)
            .map_err(|_| target_error())?
            .filter(|stamp| stamp.size == size)
            .ok_or_else(|| {
                TaskError::retryable(
                    "ed2k_incomplete",
                    "Kelpie 已结束，但临时文件缺失或大小不符",
                    None,
                )
            })?;
        write_new(&self.root.join("ready.json"), &stamp).map_err(|_| state_error())
    }

    fn remove(&self) -> Result<(), TaskError> {
        checked_dirs(&self.root, false).map_err(|_| state_error())?;
        // Never remove unknown items placed beside the dedicated backend folder.
        for entry in fs::read_dir(&self.root).map_err(|_| state_error())? {
            let name = entry.map_err(|_| state_error())?.file_name();
            if !["owner.json", "ready.json", "kelpie"]
                .iter()
                .any(|item| name == *item)
            {
                return Err(state_error());
            }
        }
        // std removes directory junctions themselves and does not recurse through them.
        fs::remove_dir_all(&self.root).map_err(|_| state_error())
    }
}

pub(super) fn discard(
    storage: &Storage,
    record: &TaskRecord,
    link: &Link,
) -> Result<(), TaskError> {
    let root = task_dir(storage, record)?;
    if !present(&root).map_err(|_| state_error())? {
        return Ok(());
    }
    let state = State {
        data: root.join("kelpie"),
        root,
        resuming: false,
    };
    state.check_owner(&Owner::new(record, link))?;
    state.remove()
}

fn task_dir(storage: &Storage, record: &TaskRecord) -> Result<PathBuf, TaskError> {
    if record.task_id.is_empty()
        || record.task_id.len() > 64
        || !record
            .task_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        || !valid_component(OsStr::new(&record.task_id))
    {
        return Err(state_error());
    }
    let path = storage.config_path();
    let root = path.parent().ok_or_else(state_error)?;
    if !local_absolute(root) {
        return Err(state_error());
    }
    Ok(root.join("ed2k").join(&record.task_id))
}

fn valid_component(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        !name.is_empty()
            && !name.ends_with([' ', '.'])
            && !name.contains([':', '/', '\\', '<', '>', '|', '?', '*', '"'])
            && !name.chars().any(char::is_control)
    })
}

fn local_absolute(path: &Path) -> bool {
    let mut parts = path.components();
    matches!(parts.next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        && matches!(parts.next(), Some(Component::RootDir))
        && parts.all(|part| matches!(part, Component::Normal(name) if valid_component(name)))
}

fn checked_dirs(path: &Path, create: bool) -> io::Result<()> {
    if !local_absolute(path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let ancestors: Vec<_> = path.ancestors().collect();
    for directory in ancestors.into_iter().rev() {
        let meta = match fs::symlink_metadata(directory) {
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(directory) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error),
                }
                fs::symlink_metadata(directory)?
            }
            result => result?,
        };
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
struct FileStamp {
    size: u64,
    volume: u32,
    index: u64,
    modified: u64,
}

fn ordinary_file(path: &Path) -> io::Result<Option<(File, FileStamp)>> {
    if !local_absolute(path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    checked_dirs(path.parent().ok_or(io::ErrorKind::InvalidInput)?, false)?;
    let file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // Inspect the object we opened, including whether this name is one of several links.
    let valid = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    if !valid
        || !file.metadata()?.is_file()
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.nNumberOfLinks != 1
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let to_u64 = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    Ok(Some((
        file,
        FileStamp {
            size: to_u64(info.nFileSizeHigh, info.nFileSizeLow),
            volume: info.dwVolumeSerialNumber,
            index: to_u64(info.nFileIndexHigh, info.nFileIndexLow),
            modified: to_u64(
                info.ftLastWriteTime.dwHighDateTime,
                info.ftLastWriteTime.dwLowDateTime,
            ),
        },
    )))
}

fn file_stamp(path: &Path) -> io::Result<Option<FileStamp>> {
    ordinary_file(path).map(|file| file.map(|(_, stamp)| stamp))
}

fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn read_small<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let (file, _) = ordinary_file(path)?.ok_or(io::ErrorKind::NotFound)?;
    let mut data = Vec::new();
    file.take(MAX_METADATA + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_METADATA {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&data).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn write_new(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(&bytes)?;
    file.sync_all()
}

fn state_error() -> TaskError {
    TaskError::permanent(
        "ed2k_resume_state",
        "无法验证 eD2k 恢复状态，临时文件已保留",
        None,
    )
}

fn target_error() -> TaskError {
    TaskError::permanent("ed2k_target_path", "eD2k 本地目标路径无效或被占用", None)
}
