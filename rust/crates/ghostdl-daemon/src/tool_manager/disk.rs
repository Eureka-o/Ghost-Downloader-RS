// SPDX-License-Identifier: GPL-3.0-only

use super::{
    Job, MAX_EXE, ToolId, ToolInfo, ToolOrigin, ToolPhase, ToolState, catalog, error, zip_format,
};
use crate::win32::{atomic_replace_file, move_file_no_replace, random_bytes};
use ghostdl_core::task::TaskError;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
    GetFileInformationByHandle,
};

const META: &str = ".tool-manager";
const MAX_META: u64 = 16 * 1024;
pub(super) const ASSET: &str = "download.bin";
const TMP_RECEIPT: &str = "receipt.new";
const TMP_PENDING: &str = "transaction.new";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    schema: u8,
    tool: ToolId,
    origin: ToolOrigin,
    pub version: Option<String>,
    pub asset_sha256: Option<String>,
    files: BTreeMap<String, String>,
}

impl Receipt {
    pub(super) fn official(
        tool: ToolId,
        asset: &catalog::Asset,
        files: BTreeMap<String, String>,
    ) -> Self {
        Self {
            schema: 1,
            tool,
            origin: ToolOrigin::OfficialRelease,
            version: Some(asset.version.clone()),
            asset_sha256: Some(asset.sha256.clone()),
            files,
        }
    }

    fn valid(&self, tool: ToolId) -> bool {
        self.schema == 1
            && self.tool == tool
            && check_hashes(tool, &self.files).is_ok()
            && match self.origin {
                ToolOrigin::OfficialRelease => {
                    self.version
                        .as_deref()
                        .is_some_and(|v| catalog::compare_versions(v, v).is_some())
                        && self
                            .asset_sha256
                            .as_deref()
                            .and_then(catalog::normalize_hash)
                            .is_some()
                }
                ToolOrigin::UserImport => self.version.is_none() && self.asset_sha256.is_none(),
            }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    stage: String,
    previous: Option<Receipt>,
    next: Receipt,
}

// Keep each ancestor open without share-delete. Reparse points are opened as
// objects and rejected, so checked directories cannot be exchanged in flight.
struct Directory {
    path: PathBuf,
    _parents: Vec<File>,
}

impl Directory {
    fn open(path: &Path) -> io::Result<Self> {
        validate_path(path).map_err(|_| io::ErrorKind::InvalidInput)?;
        let parents: Vec<_> = path.ancestors().filter(|path| path.has_root()).collect();
        let mut handles = Vec::new();
        for folder in parents.into_iter().rev() {
            let file = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(folder)?;
            let meta = file.metadata()?;
            if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            handles.push(file);
        }
        Ok(Self {
            path: path.to_owned(),
            _parents: handles,
        })
    }

    fn child(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

pub(super) struct Store {
    tools: Directory,
    meta: Directory,
    _lock: File,
}

impl Store {
    pub(super) fn open(path: &Path) -> Result<Self, TaskError> {
        let parent = path.parent().ok_or_else(path_error)?;
        let _parent = Directory::open(parent).map_err(io_error)?;
        create_dir(path)?;
        let tools = Directory::open(path).map_err(io_error)?;
        let meta_path = tools.child(META);
        create_dir(&meta_path)?;
        let meta = Directory::open(&meta_path).map_err(io_error)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(meta.child("lock"))
            .map_err(io_error)?;
        verify_file(&lock).map_err(io_error)?;
        Ok(Self {
            tools,
            meta,
            _lock: lock,
        })
    }

    fn receipt(&self, tool: ToolId) -> PathBuf {
        self.meta.child(&receipt_name(tool))
    }

    fn pending(&self, tool: ToolId) -> PathBuf {
        self.meta.child(&pending_name(tool))
    }

    pub(super) fn has_pending(&self, tool: ToolId) -> Result<bool, TaskError> {
        exists(&self.pending(tool))
    }

    pub(super) fn baseline(&self, tool: ToolId, job: &Job) -> Result<Option<Receipt>, TaskError> {
        let saved = read_json::<Receipt>(&self.receipt(tool))?;
        if saved.as_ref().is_some_and(|receipt| !receipt.valid(tool)) {
            return Err(state_error());
        }
        for &filename in tool.files() {
            let expected = saved.as_ref().and_then(|r| r.files.get(filename));
            let path = self.tools.child(filename);
            match (open_plain(&path)?, expected) {
                (None, None) => (),
                (Some(file), Some(expected))
                    if hash(file.try_clone().map_err(io_error)?, Some(job))? == *expected =>
                {
                    ()
                }
                _ => {
                    return Err(error(
                        "tool_foreign_file",
                        "组件文件未经管理或已被修改，现有文件已保留",
                    ));
                }
            }
        }
        Ok(saved)
    }

    pub(super) fn install(
        &self,
        stage: &Stage,
        tool: ToolId,
        previous: Option<Receipt>,
        next: Receipt,
        job: &Job,
    ) -> Result<(), TaskError> {
        if self.baseline(tool, job)? != previous || self.has_pending(tool)? {
            return Err(state_error());
        }
        if let Some(old) = &previous {
            for &filename in tool.files() {
                // A write-open fails for a mapped executable or a locked file.
                // This preflight runs before any member is replaced.
                check_replaceable(&self.tools.child(filename))?;
                let source = require_plain(&self.tools.child(filename))?;
                let mut backup = stage.create(&backup_name(filename))?;
                let digest = copy_hash(source, &mut backup, job, None)?;
                if old.files.get(filename) != Some(&digest) {
                    return Err(state_error());
                }
            }
        }
        let plan = Pending {
            stage: stage.name.clone(),
            previous,
            next,
        };
        write_json(stage, TMP_PENDING, &plan)?;
        write_json(stage, TMP_RECEIPT, &plan.next)?;
        job.commit()?;

        stage.keep.store(true, Ordering::Release);
        let pending = self.pending(tool);
        if let Err(e) = move_file_no_replace(&stage.path(TMP_PENDING), &pending) {
            stage.keep.store(false, Ordering::Release);
            return Err(io_error(e));
        }
        let committed = (|| {
            for &filename in tool.files() {
                let destination = self.tools.child(filename);
                if plan.previous.is_some() {
                    atomic_replace_file(&stage.path(filename), &destination).map_err(io_error)?;
                } else {
                    move_file_no_replace(&stage.path(filename), &destination).map_err(io_error)?;
                }
            }
            let receipt = self.receipt(tool);
            if plan.previous.is_some() {
                atomic_replace_file(&stage.path(TMP_RECEIPT), &receipt).map_err(io_error)?;
            } else {
                move_file_no_replace(&stage.path(TMP_RECEIPT), &receipt).map_err(io_error)?;
            }
            fs::remove_file(&pending).map_err(io_error)
        })();
        match committed {
            Ok(()) => {
                stage.keep.store(false, Ordering::Release);
                Ok(())
            }
            Err(failure) => {
                self.restore(tool, stage, &plan)
                    .map_err(|_| recovery_error())?;
                stage.keep.store(false, Ordering::Release);
                Err(failure)
            }
        }
    }

    pub(super) fn recover(self: &Arc<Self>, tool: ToolId) -> Result<(), TaskError> {
        let plan: Pending = read_json(&self.pending(tool))?.ok_or_else(recovery_error)?;
        if !valid_stage_name(&plan.stage)
            || !plan.next.valid(tool)
            || plan.previous.as_ref().is_some_and(|r| !r.valid(tool))
        {
            return Err(recovery_error());
        }
        let dir = Directory::open(&self.meta.child(&plan.stage)).map_err(io_error)?;
        let stage = Stage {
            _store: self.clone(),
            tool,
            name: plan.stage.clone(),
            dir: Some(dir),
            keep: AtomicBool::new(true),
        };
        self.restore(tool, &stage, &plan)?;
        stage.keep.store(false, Ordering::Release);
        Ok(())
    }

    fn restore(&self, tool: ToolId, stage: &Stage, plan: &Pending) -> Result<(), TaskError> {
        let saved = read_json::<Receipt>(&self.receipt(tool))?;
        if saved.as_ref() != plan.previous.as_ref() && saved.as_ref() != Some(&plan.next) {
            return Err(recovery_error());
        }
        let mut needs_revert = Vec::new();
        for &filename in tool.files() {
            let destination = self.tools.child(filename);
            let actual = open_plain(&destination)?
                .map(|file| hash(file, None))
                .transpose()?;
            let old = plan.previous.as_ref().and_then(|r| r.files.get(filename));
            let new = plan.next.files.get(filename);
            if actual.as_ref() == old {
                continue;
            }
            if actual.as_ref() != new {
                return Err(recovery_error());
            }
            check_replaceable(&destination)?;
            if let Some(expected) = old
                && hash(require_plain(&stage.path(&backup_name(filename)))?, None)? != *expected
            {
                return Err(recovery_error());
            }
            needs_revert.push(filename);
        }
        // Do not touch any member until all target files and backups are known.
        for filename in needs_revert {
            let destination = self.tools.child(filename);
            if plan.previous.is_some() {
                atomic_replace_file(&stage.path(&backup_name(filename)), &destination)
                    .map_err(io_error)?;
            } else {
                fs::remove_file(destination).map_err(io_error)?;
            }
        }
        if saved.as_ref() == Some(&plan.next) && saved.as_ref() != plan.previous.as_ref() {
            let receipt = self.receipt(tool);
            if let Some(old) = &plan.previous {
                let tmp = "receipt.restore";
                let path = stage.path(tmp);
                if exists(&path)? {
                    let claimed = read_json::<Receipt>(&path)?;
                    if claimed.as_ref() != Some(old) {
                        return Err(recovery_error());
                    }
                } else {
                    write_json(stage, tmp, old)?;
                }
                atomic_replace_file(&path, &receipt).map_err(io_error)?;
            } else {
                fs::remove_file(receipt).map_err(io_error)?;
            }
        }
        fs::remove_file(self.pending(tool)).map_err(io_error)
    }
}

pub(super) struct Stage {
    _store: Arc<Store>,
    tool: ToolId,
    name: String,
    dir: Option<Directory>,
    keep: AtomicBool,
}

impl Stage {
    pub(super) fn new(store: Arc<Store>, tool: ToolId) -> Result<Self, TaskError> {
        let mut nonce = [0; 16];
        random_bytes(&mut nonce).map_err(|_| state_error())?;
        let name = format!("stage-{}", catalog::hex(&nonce));
        let path = store.meta.child(&name);
        fs::create_dir(&path).map_err(io_error)?;
        let dir = Directory::open(&path).map_err(io_error)?;
        Ok(Self {
            _store: store,
            tool,
            name,
            dir: Some(dir),
            keep: AtomicBool::new(false),
        })
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.dir
            .as_ref()
            .expect("live staging directory")
            .child(name)
    }

    pub(super) fn create(&self, name: &str) -> Result<File, TaskError> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path(name))
            .map_err(io_error)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.keep.load(Ordering::Acquire) {
            return;
        }
        let Some(dir) = self.dir.take() else { return };
        for name in [ASSET, TMP_RECEIPT, TMP_PENDING, "receipt.restore"] {
            let _ = fs::remove_file(dir.child(name));
        }
        for &name in self.tool.files() {
            let _ = fs::remove_file(dir.child(name));
            let _ = fs::remove_file(dir.child(&backup_name(name)));
        }
        let path = dir.path.clone();
        drop(dir);
        let _ = fs::remove_dir(path);
    }
}

pub(super) fn validate_path(path: &Path) -> Result<(), TaskError> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(path_error());
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return Err(path_error());
    };
    if !matches!(parts.next(), Some(Component::RootDir))
        || !parts.all(|part| {
            matches!(part, Component::Normal(name)
            if name.to_str().is_some_and(zip_format::safe_component))
        })
        || path
            .as_os_str()
            .to_string_lossy()
            .split(['/', '\\'])
            .any(|s| s == "." || s == "..")
    {
        return Err(path_error());
    }
    let root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
    // Fixed, removable and RAM disks. Mapped shares are excluded as well as UNC.
    if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 6) {
        return Err(path_error());
    }
    Ok(())
}

pub(super) fn check_hashes(
    tool: ToolId,
    hashes: &BTreeMap<String, String>,
) -> Result<(), TaskError> {
    if hashes.len() != tool.files().len()
        || !tool.files().iter().all(|&filename| {
            hashes
                .get(filename)
                .and_then(|hash| catalog::normalize_hash(hash))
                .is_some()
        })
    {
        return Err(error(
            "tool_import_hashes",
            "请提供每个固定组件文件的可信 SHA-256",
        ));
    }
    Ok(())
}

pub(super) fn import(
    stage: &Stage,
    tool: ToolId,
    directory: &Path,
    hashes: BTreeMap<String, String>,
    job: &Job,
) -> Result<Receipt, TaskError> {
    check_hashes(tool, &hashes)?;
    let source = Directory::open(directory).map_err(io_error)?;
    let mut files = BTreeMap::new();
    let mut bytes_done = 0;
    let mut inputs = Vec::new();
    let mut total = 0;
    for &filename in tool.files() {
        let mut file = require_plain(&source.child(filename))?;
        let size = pe_x64(&mut file)?;
        total += size;
        inputs.push((filename, file, size));
    }
    job.phase(ToolPhase::Importing, Some(total));
    for (filename, source, size) in inputs {
        let mut dest = stage.create(filename)?;
        let digest = copy_hash(source, &mut dest, job, Some(bytes_done))?;
        if hashes
            .get(filename)
            .and_then(|h| catalog::normalize_hash(h))
            .as_deref()
            != Some(&digest)
        {
            return Err(error(
                "tool_sha256",
                "本地组件的 SHA-256 与提供的摘要不一致",
            ));
        }
        files.insert(filename.into(), digest);
        bytes_done += size;
    }
    Ok(Receipt {
        schema: 1,
        tool,
        origin: ToolOrigin::UserImport,
        version: None,
        asset_sha256: None,
        files,
    })
}

pub(super) fn info(tool: ToolId, state: ToolState) -> ToolInfo {
    ToolInfo {
        tool,
        state,
        origin: None,
        version: None,
    }
}

// Hold the directory chain against renames and all executables against writes
// and replacement before hashing, through child process termination.
pub(super) fn hold_runtime(path:&Path,tool:ToolId)->Result<Vec<File>,TaskError>{
    let mut dir=Directory::open(path).map_err(io_error)?;
    for name in tool.files() {
        let file=require_plain(&dir.child(name))?;
        dir._parents.push(file);
    }
    Ok(dir._parents)
}

pub(super) fn status(path: &Path, tool: ToolId) -> Result<ToolInfo, TaskError> {
    validate_path(path)?;
    let directory = match Directory::open(path) {
        Ok(directory) => directory,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(info(tool, ToolState::Missing)),
        Err(e) => return Err(io_error(e)),
    };
    let metadata = match Directory::open(&directory.child(META)) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(e)),
    };
    let receipt = if let Some(metadata) = &metadata {
        if exists(&metadata.child(&pending_name(tool)))? {
            return Ok(info(tool, ToolState::RecoveryRequired));
        }
        match read_json::<Receipt>(&metadata.child(&receipt_name(tool))) {
            Ok(result) => result,
            Err(_) => return Ok(info(tool, ToolState::Changed)),
        }
    } else {
        None
    };
    let Some(receipt) = receipt else {
        for &filename in tool.files() {
            if exists(&directory.child(filename))? {
                return Ok(info(tool, ToolState::Unmanaged));
            }
        }
        return Ok(info(tool, ToolState::Missing));
    };
    if !receipt.valid(tool) {
        return Ok(info(tool, ToolState::Changed));
    }
    for (filename, digest) in &receipt.files {
        match open_plain(&directory.child(filename))
            .and_then(|file| file.map(|file| hash(file, None)).transpose())
        {
            Ok(Some(actual)) if actual == *digest => (),
            _ => return Ok(info(tool, ToolState::Changed)),
        }
    }
    if let Some(meta) = metadata {
        if exists(&meta.child(&pending_name(tool)))? {
            return Ok(info(tool, ToolState::RecoveryRequired));
        }
        if read_json::<Receipt>(&meta.child(&receipt_name(tool)))?.as_ref() != Some(&receipt) {
            return Ok(info(tool, ToolState::Changed));
        }
    }
    Ok(ToolInfo {
        tool,
        state: ToolState::Ready,
        origin: Some(receipt.origin),
        version: receipt.version,
    })
}

pub(super) fn pe_x64(file: &mut File) -> Result<u64, TaskError> {
    let bad = || error("tool_pe", "组件文件须为 Windows x64 PE 可执行程序");
    let len = file.metadata().map_err(io_error)?.len();
    if !(96..=MAX_EXE).contains(&len) {
        return Err(bad());
    }
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let mut dos = [0; 64];
    file.read_exact(&mut dos).map_err(|_| bad())?;
    let offset = u32::from_le_bytes(dos[60..64].try_into().unwrap()) as u64;
    if &dos[..2] != b"MZ" || !(64..=1024 * 1024).contains(&offset) || offset + 26 > len {
        return Err(bad());
    }
    file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    let mut pe = [0; 26];
    file.read_exact(&mut pe).map_err(|_| bad())?;
    let opt_size = u16::from_le_bytes([pe[20], pe[21]]) as u64;
    let flags = u16::from_le_bytes([pe[22], pe[23]]);
    if &pe[..4] != b"PE\0\0"
        || pe[4..6] != [0x64, 0x86]
        || pe[24..] != [0x0b, 0x02]
        || opt_size < 112
        || offset + 24 + opt_size > len
        || flags & 0x2002 != 0x0002
    {
        return Err(bad());
    }
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    Ok(len)
}

pub(super) fn copy_hash(
    mut input: File,
    output: &mut File,
    job: &Job,
    progress: Option<u64>,
) -> Result<String, TaskError> {
    let result = hash_read(&mut input, Some(output), Some(job), progress)?;
    output.sync_all().map_err(io_error)?;
    Ok(result)
}

fn hash(mut file: File, job: Option<&Job>) -> Result<String, TaskError> {
    hash_read(&mut file, None, job, None)
}

fn hash_read(
    input: &mut File,
    mut output: Option<&mut File>,
    job: Option<&Job>,
    start: Option<u64>,
) -> Result<String, TaskError> {
    let mut sum = Sha256::new();
    let mut count = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if let Some(job) = job {
            job.check()?;
        }
        let n = input.read(&mut buf).map_err(io_error)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        if count > MAX_EXE {
            return Err(error("tool_file_size", "组件文件超出大小限制"));
        }
        sum.update(&buf[..n]);
        if let Some(dest) = output.as_deref_mut() {
            dest.write_all(&buf[..n]).map_err(io_error)?;
        }
        if let (Some(job), Some(offset)) = (job, start) {
            job.progress(offset + count);
        }
    }
    Ok(catalog::hex(&sum.finalize()))
}

pub(super) fn require_plain(path: &Path) -> Result<File, TaskError> {
    open_plain(path)?.ok_or_else(|| error("tool_file_missing", "缺少组件所需的固定文件"))
}

fn open_plain(path: &Path) -> Result<Option<File>, TaskError> {
    let result = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path);
    let file = match result {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(e)),
    };
    verify_file(&file).map_err(io_error)?;
    Ok(Some(file))
}

fn verify_file(file: &File) -> io::Result<()> {
    let mut attrs = BY_HANDLE_FILE_INFORMATION::default();
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut attrs) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if !file.metadata()?.is_file()
        || attrs.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || attrs.nNumberOfLinks != 1
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn check_replaceable(path: &Path) -> Result<(), TaskError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(io_error)?;
    verify_file(&file).map_err(io_error)
}

fn create_dir(path: &Path) -> Result<(), TaskError> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(io_error(e)),
    }
}

fn exists(path: &Path) -> Result<bool, TaskError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_error(e)),
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, TaskError> {
    let Some(file) = open_plain(path)? else {
        return Ok(None);
    };
    if file.metadata().map_err(io_error)?.len() > MAX_META {
        return Err(state_error());
    }
    let mut buffer = Vec::new();
    file.take(MAX_META + 1)
        .read_to_end(&mut buffer)
        .map_err(io_error)?;
    if buffer.len() as u64 > MAX_META {
        return Err(state_error());
    }
    serde_json::from_slice(&buffer)
        .map(Some)
        .map_err(|_| state_error())
}

fn write_json(stage: &Stage, name: &str, value: &impl Serialize) -> Result<(), TaskError> {
    let bytes = serde_json::to_vec(value).map_err(|_| state_error())?;
    if bytes.len() as u64 > MAX_META {
        return Err(state_error());
    }
    let mut file = stage.create(name)?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(io_error)
}

fn pending_name(tool: ToolId) -> String {
    format!("{}.pending.json", tool.key())
}
fn receipt_name(tool: ToolId) -> String {
    format!("{}.json", tool.key())
}
fn backup_name(filename: &str) -> String {
    format!("old-{filename}")
}

fn valid_stage_name(name: &str) -> bool {
    name.strip_prefix("stage-")
        .is_some_and(|name| name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn state_error() -> TaskError {
    error("tool_state", "无法验证组件的本地状态，已保留现有文件")
}
fn recovery_error() -> TaskError {
    error("tool_recovery", "无法安全恢复上次组件操作，已保留现场")
}
fn path_error() -> TaskError {
    error("tool_path", "组件目录须使用本机磁盘上的绝对路径")
}
pub(super) fn io_error(err: io::Error) -> TaskError {
    match err.raw_os_error() {
        Some(5 | 32 | 33 | 1224) => TaskError::retryable(
            "tool_locked",
            "组件文件正在使用或目录不可写，请先停止相关任务",
            None,
        ),
        _ if err.kind() == io::ErrorKind::InvalidData => {
            error("tool_path", "组件文件或目录包含链接或其他不安全的项目")
        }
        _ => error("tool_disk", "无法读取、保存或替换组件文件"),
    }
}
