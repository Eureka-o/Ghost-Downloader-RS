use ghostdl_core::task::{TaskError, TaskRecord};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle,
};

use super::{error, metadata::Metainfo};

#[derive(Deserialize, Serialize)]
struct Owner {
    task_id: String,
    source: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Plan {
    pub hash: String,
    pub files: BTreeSet<usize>,
}

#[derive(Deserialize, Serialize)]
struct Publication {
    name: String,
    identity: (u32, u64),
}

pub(super) struct Stage {
    pub root: PathBuf,
    pub payload: PathBuf,
    _lock: File,
}

impl Stage {
    pub(super) fn open(record: &TaskRecord) -> Result<Self, TaskError> {
        let output = &record.output_folder;
        let partial = &record.partial_path;
        let leaf = partial
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(invalid_path)?;
        if !output.is_absolute()
            || partial.parent() != Some(output.as_path())
            || !leaf.ends_with(".part")
            || leaf.contains([':', '\\', '/', '?', '*', '"', '<', '>', '|'])
            || leaf.chars().any(char::is_control)
        {
            return Err(invalid_path());
        }
        fs::create_dir_all(output).map_err(|_| disk_error())?;
        plain_directory(output)?;
        let root = output.canonicalize().map_err(|_| disk_error())?.join(leaf);
        let new_stage = match fs::create_dir(&root) {
            Ok(()) => true,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
            Err(_) => return Err(disk_error()),
        };
        plain_directory(&root)?;
        let owner = Owner {
            task_id: record.task_id.clone(),
            source: format!("{:x}", Sha256::digest(record.source_url.as_bytes())),
        };
        let marker = root.join("owner.json");
        if new_stage {
            write_new(
                &marker,
                &serde_json::to_vec(&owner).map_err(|_| disk_error())?,
            )?;
        } else {
            let existing: Owner = serde_json::from_slice(&read_bounded(&marker, 2_048)?)
                .map_err(|_| invalid_path())?;
            if existing.task_id != owner.task_id || existing.source != owner.source {
                return Err(error(
                    "torrent_stage_owner",
                    "BT 暂存目录已由另一任务或来源占用",
                    false,
                ));
            }
        }
        let lock_path = root.join("worker.lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(0)
            .open(&lock_path)
            .map_err(|_| error("torrent_stage_busy", "BT 暂存目录正在使用", true))?;
        validate_file(&lock)?;
        let payload = root.join("payload");
        match fs::create_dir(&payload) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => plain_directory(&payload)?,
            Err(_) => return Err(disk_error()),
        }
        let stage = Self {
            root,
            payload,
            _lock: lock,
        };
        stage.check_root()?;
        Ok(stage)
    }

    fn check_root(&self) -> Result<(), TaskError> {
        for item in fs::read_dir(&self.root).map_err(|_| disk_error())? {
            let item = item.map_err(|_| disk_error())?;
            let name = item.file_name();
            let name = name.to_str().ok_or_else(invalid_path)?;
            match name {
                "payload" | "swarm" => plain_directory(&item.path())?,
                "worker.lock" => (),
                "owner.json"
                | "plan.json"
                | "source.torrent"
                | "export.torrent"
                | "ready"
                | "publication.json"
                | "publication.json.tmp" => {
                    plain_file(&item.path())?;
                }
                _ => return Err(invalid_path()),
            }
        }
        Ok(())
    }

    pub(super) fn prepare_swarm(&self) -> Result<PathBuf, TaskError> {
        let dir = self.root.join("swarm");
        match fs::create_dir(&dir) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => plain_directory(&dir)?,
            Err(_) => return Err(disk_error()),
        }
        for entry in fs::read_dir(&dir).map_err(|_| disk_error())? {
            let entry = entry.map_err(|_| disk_error())?;
            plain_file(&entry.path())?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(invalid_path)?;
            let hash_torrent = name.strip_suffix(".torrent").is_some_and(|hash| {
                hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
            let old_config = name.starts_with("rpc-") && name.ends_with(".conf");
            if !hash_torrent && !old_config && !matches!(name, "dht-v4.dat" | "dht-v6.dat") {
                return Err(invalid_path());
            }
        }
        Ok(dir)
    }

    pub(super) fn save_plan(&self, plan: &Plan) -> Result<(), TaskError> {
        let path = self.root.join("plan.json");
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                let existing: Plan = serde_json::from_slice(&read_bounded(&path, 32 * 1024)?)
                    .map_err(|_| invalid_path())?;
                if existing != *plan {
                    return Err(error(
                        "torrent_stage_selection",
                        "种子或文件选择已变化，请使用新的下载任务",
                        false,
                    ));
                }
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if fs::read_dir(&self.payload)
                    .map_err(|_| disk_error())?
                    .next()
                    .is_some()
                {
                    return Err(invalid_path());
                }
                write_new(&path, &serde_json::to_vec(plan).map_err(|_| disk_error())?)
            }
            Err(_) => Err(disk_error()),
        }
    }

    pub(super) fn candidate(&self, meta: &Metainfo<'_>) -> PathBuf {
        self.payload.join(&meta.name)
    }

    pub(super) fn ready(&self) -> Result<bool, TaskError> {
        let marker = self.root.join("ready");
        match fs::symlink_metadata(&marker) {
            Ok(_) if read_bounded(&marker, 1)? == b"1" => Ok(true),
            Ok(_) => Err(invalid_path()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(disk_error()),
        }
    }

    pub(super) fn mark_ready(&self) -> Result<(), TaskError> {
        write_new(&self.root.join("ready"), b"1")
    }

    pub(super) fn prepare_publication(
        &self,
        candidate: &Path,
        name: &str,
    ) -> Result<(), TaskError> {
        let notice = Publication {
            name: name.to_owned(),
            identity: file_identity(candidate)?,
        };
        let bytes = serde_json::to_vec(&notice).map_err(|_| disk_error())?;
        let pending = self.root.join("publication.json.tmp");
        match fs::remove_file(&pending) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(_) => return Err(disk_error()),
        }
        write_new(&pending, &bytes)?;
        crate::win32::atomic_replace_file(&pending, &self.root.join("publication.json"))
            .map_err(|_| disk_error())
    }

    pub(super) fn committed(
        &self,
        candidate: &Path,
        folder: &Path,
    ) -> Result<Option<String>, TaskError> {
        match fs::symlink_metadata(candidate) {
            Ok(_) => return Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(_) => return Err(disk_error()),
        }
        let notice_path = self.root.join("publication.json");
        if !notice_path.exists() {
            return Ok(None);
        }
        let notice: Publication = serde_json::from_slice(&read_bounded(&notice_path, 2_048)?)
            .map_err(|_| invalid_path())?;
        super::metadata::component(notice.name.as_bytes())?;
        if file_identity(&folder.join(&notice.name))? != notice.identity {
            return Err(error(
                "torrent_publication",
                "BT 成品与暂存记录不匹配",
                false,
            ));
        }
        Ok(Some(notice.name))
    }

    pub(super) fn finish(self) {
        let Self {
            root,
            payload: _,
            _lock,
        } = self;
        drop(_lock);
        if plain_directory(&root).is_ok() {
            let _ = fs::remove_dir_all(root);
        }
    }

    pub(super) fn audit(
        &self,
        meta: &Metainfo<'_>,
        selected: &BTreeSet<usize>,
        completed: bool,
    ) -> Result<(), TaskError> {
        plain_directory(&self.payload)?;
        let mut allowed = BTreeMap::new();
        let mut directories = BTreeSet::new();
        for (index, file) in meta.files.iter().enumerate() {
            let mut path = self.payload.clone();
            if meta.multi {
                path.push(&meta.name);
                directories.insert(path.clone());
            }
            for (index, part) in file.path.iter().enumerate() {
                path.push(part);
                if index + 1 != file.path.len() {
                    directories.insert(path.clone());
                }
            }
            allowed.insert(path, (index + 1, file.length));
        }
        let control = self.payload.join(format!("{}.aria2", meta.name));
        let control_tmp = self.payload.join(format!("{}.aria2__temp", meta.name));
        let mut stack = vec![self.payload.clone()];
        while let Some(dir) = stack.pop() {
            for child in fs::read_dir(&dir).map_err(|_| disk_error())? {
                let child = child.map_err(|_| disk_error())?;
                let path = child.path();
                let info = fs::symlink_metadata(&path).map_err(|_| disk_error())?;
                if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(invalid_path());
                }
                if info.is_dir() {
                    if !directories.contains(&path) {
                        return Err(invalid_path());
                    }
                    stack.push(path);
                } else if path == control || path == control_tmp {
                    plain_file(&path)?;
                } else {
                    let &(index, length) = allowed.get(&path).ok_or_else(invalid_path)?;
                    plain_file(&path)?;
                    if info.len() > length
                        || (completed && selected.contains(&index) && info.len() != length)
                    {
                        return Err(error(
                            "torrent_output_size",
                            "BT 文件长度与种子不一致",
                            false,
                        ));
                    }
                }
            }
        }
        if completed {
            for (path, (index, length)) in allowed {
                if selected.contains(&index) {
                    if length == 0 && !path.exists() {
                        let parent = path.parent().ok_or_else(invalid_path)?;
                        fs::create_dir_all(parent).map_err(|_| disk_error())?;
                        write_new(&path, &[])?;
                    }
                    if plain_file(&path)? != length {
                        return Err(error("torrent_output_size", "BT 文件尚未完整写入", true));
                    }
                } else {
                    // Aria2 can save cross-file boundary pieces for an unselected file.
                    match fs::remove_file(path) {
                        Ok(()) => (),
                        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                        Err(_) => return Err(disk_error()),
                    }
                }
            }
            for dir in directories.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
        }
        Ok(())
    }
}

pub(super) struct Preview(pub PathBuf);

impl Preview {
    pub(super) fn open(root: &Path) -> Result<Self, TaskError> {
        plain_directory(root)?;
        let root = root.canonicalize().map_err(|_| disk_error())?;
        let name = format!(
            ".torrent-preview-{}",
            crate::win32::generate_url_safe_token(18)
        );
        let path = root.join(name);
        fs::create_dir(&path).map_err(|_| disk_error())?;
        Ok(Self(path))
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if plain_directory(&self.0).is_ok() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

pub(super) fn plain_directory(path: &Path) -> Result<(), TaskError> {
    let info = fs::symlink_metadata(path).map_err(|_| invalid_path())?;
    if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid_path());
    }
    Ok(())
}

pub(super) fn plain_file(path: &Path) -> Result<u64, TaskError> {
    let file = open_read(path)?;
    Ok(file.metadata().map_err(|_| disk_error())?.len())
}

fn open_read(path: &Path) -> Result<File, TaskError> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| disk_error())?;
    validate_file(&file)?;
    Ok(file)
}

fn validate_file(file: &File) -> Result<(), TaskError> {
    let info = file.metadata().map_err(|_| disk_error())?;
    let mut fs_info = BY_HANDLE_FILE_INFORMATION::default();
    // Query the opened object without following its final path component.
    let valid = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut fs_info) } != 0;
    if !valid
        || !info.is_file()
        || fs_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || fs_info.nNumberOfLinks != 1
    {
        return Err(invalid_path());
    }
    Ok(())
}

fn file_identity(path: &Path) -> Result<(u32, u64), TaskError> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|_| invalid_path())?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let valid = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    if !valid || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid_path());
    }
    Ok((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

pub(super) fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, TaskError> {
    let file = open_read(path)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| disk_error())?;
    if bytes.len() > limit {
        return Err(error(
            "torrent_metadata_size",
            "BT 元数据超出大小限制",
            false,
        ));
    }
    Ok(bytes)
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> Result<(), TaskError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| disk_error())?;
    file.write_all(bytes)
        .and_then(|()| file.sync_data())
        .map_err(|_| disk_error())
}

fn disk_error() -> TaskError {
    error("torrent_disk", "BT 暂存文件读写失败", true)
}

fn invalid_path() -> TaskError {
    error(
        "torrent_stage_path",
        "BT 暂存路径无效或包含链接与未知文件",
        false,
    )
}
