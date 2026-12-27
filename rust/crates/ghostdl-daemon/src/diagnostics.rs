// SPDX-License-Identifier: GPL-3.0-only

use super::{DaemonCoordinator, IpcServerMsg, ListenStatus, TaskError, TaskStatus};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_READ,
    FileDispositionInfo, FileRenameInfo, GetDriveTypeW, QueryDosDeviceW,
    SetFileInformationByHandle,
};

const REPORT_NAME: &str = "GhostDownloaderRS-diagnostics.txt";
static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);
type Reply = oneshot::Sender<(u64, IpcServerMsg)>;

impl DaemonCoordinator {
    /// The IPC caller authorizes desktop membership and explicit folder selection.
    pub(super) fn diagnostics(&self, directory: Option<PathBuf>, reply: Reply) {
        if reply.is_closed() {
            return;
        }
        let revision = self.cur_state_rev();
        let mut counts = Counts::default();
        for entry in self.tasks.values() {
            let record = &entry.record;
            counts.observe(
                record.status,
                record.last_error.as_ref().map(|error| error.code.as_str()),
            );
        }
        let lines = counts.lines(
            self.listen_state.status,
            self.config.torrent_enabled,
            self.config.ed2k.enabled,
        );
        let Some(directory) = directory else {
            let _ = reply.send((
                revision,
                IpcServerMsg::Diagnostics {
                    lines,
                    saved: false,
                },
            ));
            return;
        };
        tokio::task::spawn_blocking(move || {
            let message = match export(&directory, &lines) {
                Ok(()) => IpcServerMsg::Diagnostics { lines, saved: true },
                Err(error) => error.reply(),
            };
            let _ = reply.send((revision, message));
        });
    }
}

#[derive(Default)]
struct Counts {
    tasks: [usize; 9],
    errors: [usize; 8],
}

impl Counts {
    fn observe(&mut self, status: TaskStatus, code: Option<&str>) {
        let index = match status {
            TaskStatus::Waiting => 0,
            TaskStatus::Probing => 1,
            TaskStatus::Running => 2,
            TaskStatus::Pausing => 3,
            TaskStatus::Paused => 4,
            TaskStatus::Finalizing => 5,
            TaskStatus::Completed => 6,
            TaskStatus::Failed => 7,
            TaskStatus::Canceling => 8,
        };
        self.tasks[index] += 1;
        if status == TaskStatus::Failed {
            self.errors[error_bucket(code)] += 1;
        }
    }

    fn lines(&self, listener: ListenStatus, torrent: bool, ed2k: bool) -> Vec<String> {
        let listener = match listener {
            ListenStatus::Disabled => "disabled",
            ListenStatus::Listening => "listening",
            ListenStatus::Error => "error",
        };
        let state = |enabled| if enabled { "enabled" } else { "disabled" };
        let mut lines = vec![
            "Ghost Downloader RS diagnostics v1".into(),
            format!("app_version: {}", ghostdl_core::APP_VERSION),
            format!("ipc_protocol: {}", ghostdl_core::IPC_PROTOCOL_VERSION),
            format!(
                "browser_protocol: {}",
                ghostdl_core::BROWSER_PROTOCOL_VERSION
            ),
            format!("browser_listener: {listener}"),
            format!("bittorrent: {}", state(torrent)),
            format!("ed2k: {}", state(ed2k)),
            format!("tasks.total: {}", self.tasks.iter().sum::<usize>()),
        ];
        for (name, count) in [
            "waiting",
            "probing",
            "running",
            "pausing",
            "paused",
            "finalizing",
            "completed",
            "failed",
            "canceling",
        ]
        .into_iter()
        .zip(self.tasks)
        {
            lines.push(format!("tasks.{name}: {count}"));
        }
        for (name, count) in [
            "connection",
            "timeout",
            "access",
            "storage",
            "integrity",
            "source",
            "component",
            "other",
        ]
        .into_iter()
        .zip(self.errors)
        {
            lines.push(format!("errors.{name}: {count}"));
        }
        lines
    }
}

fn error_bucket(code: Option<&str>) -> usize {
    match code {
        Some(
            "client_initialization"
            | "network_error"
            | "tls_error"
            | "http_error"
            | "dns_error"
            | "connection_error"
            | "all_routes_failed",
        ) => 0,
        Some("timeout" | "zip_timeout" | "ftp_catalog_timeout") => 1,
        Some(
            "ftp_login"
            | "ftp_url_credentials"
            | "url_credentials"
            | "http_401"
            | "http_403"
            | "permission_denied",
        ) => 2,
        Some(
            "disk_open_panic" | "disk_open_error" | "disk_write_panic" | "disk_write_error"
            | "disk_read_panic" | "disk_read_error" | "disk_sync_panic" | "disk_sync_error"
            | "ckpt_panic" | "ckpt_io" | "task_save" | "invalid_folder" | "file_exists",
        ) => 3,
        Some("sha256_mismatch" | "hash_mismatch" | "checksum_mismatch" | "zip_crc") => 4,
        Some(
            "invalid_url"
            | "source_changed"
            | "edited_source_mismatch"
            | "zip_format"
            | "zip_limit"
            | "http_404"
            | "http_410",
        ) => 5,
        Some(
            "torrent_disabled"
            | "ed2k_disabled"
            | "media_tools_missing"
            | "aria2_missing"
            | "kelpie_missing",
        ) => 6,
        _ => 7,
    }
}

#[derive(Debug, Eq, PartialEq)]
enum ExportError {
    Directory,
    Exists,
    Write,
}

impl ExportError {
    fn reply(self) -> IpcServerMsg {
        let (code, message) = match self {
            Self::Directory => (
                "diagnostics_directory",
                "Choose an existing folder on a local drive without redirects.",
            ),
            Self::Exists => (
                "diagnostics_exists",
                "A diagnostics report already exists in the selected folder.",
            ),
            Self::Write => (
                "diagnostics_write",
                "Could not save the diagnostics report.",
            ),
        };
        IpcServerMsg::Error(TaskError::permanent(code, message, None))
    }
}

fn export(directory: &Path, lines: &[String]) -> Result<(), ExportError> {
    let (directory, _directory_handles) = pin_directory(directory)?;
    let mut stage = Stage::create(&directory)?;
    for line in lines {
        writeln!(stage.file, "{line}").map_err(|_| ExportError::Write)?;
    }
    stage.file.sync_all().map_err(|_| ExportError::Write)?;
    stage.publish(&directory.join(REPORT_NAME))
}

fn pin_directory(directory: &Path) -> Result<(PathBuf, Vec<File>), ExportError> {
    let mut components = directory.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(ExportError::Directory);
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return Err(ExportError::Directory);
    };
    if components.next() != Some(Component::RootDir) || !local_volume(drive) {
        return Err(ExportError::Directory);
    }
    let mut path = PathBuf::from(format!("{}:\\", char::from(drive)));
    let mut handles = vec![pin(&path)?];
    for component in components {
        let Component::Normal(name) = component else {
            return Err(ExportError::Directory);
        };
        let name = name
            .to_str()
            .filter(|name| ordinary_component(name))
            .ok_or(ExportError::Directory)?;
        path.push(name);
        handles.push(pin(&path)?);
    }
    Ok((path, handles))
}

fn ordinary_component(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    !device
        && !name.ends_with([' ', '.'])
        && !name.chars().any(|character| {
            character.is_control() || matches!(character, ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
}

fn local_volume(drive: u8) -> bool {
    let device = [u16::from(drive), u16::from(b':'), 0];
    let root = [device[0], device[1], u16::from(b'\\'), 0];
    let mut target = [0u16; 512];
    // Only query the selected DOS device. Reject aliases before opening a path.
    let length =
        unsafe { QueryDosDeviceW(device.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
    if length == 0 {
        return false;
    }
    let target = target.split(|unit| *unit == 0).next().unwrap_or(&[]);
    let device = String::from_utf16_lossy(target);
    if !device
        .strip_prefix(r"\Device\HarddiskVolume")
        .is_some_and(|volume| {
            !volume.is_empty() && volume.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return false;
    }
    matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3)
}

fn pin(path: &Path) -> Result<File, ExportError> {
    // Keep every ancestor open without sharing write or delete access while exporting.
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| ExportError::Directory)?;
    let metadata = handle.metadata().map_err(|_| ExportError::Directory)?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(ExportError::Directory);
    }
    Ok(handle)
}

struct Stage {
    file: File,
    published: bool,
}

impl Stage {
    fn create(directory: &Path) -> Result<Self, ExportError> {
        for _ in 0..16 {
            let number = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
            let path = directory.join(format!(".ghostdl-diagnostics-{number}.tmp"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .access_mode(GENERIC_WRITE | DELETE)
                .share_mode(0)
                .open(path)
            {
                Ok(file) => {
                    return Ok(Self {
                        file,
                        published: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(ExportError::Write),
            }
        }
        Err(ExportError::Write)
    }

    fn publish(&mut self, destination: &Path) -> Result<(), ExportError> {
        let name = destination.as_os_str().encode_wide().collect::<Vec<_>>();
        let length = name.len() * size_of::<u16>();
        let total =
            (offset_of!(FILE_RENAME_INFO, FileName) + length).max(size_of::<FILE_RENAME_INFO>());
        let mut buffer = vec![0usize; total.div_ceil(size_of::<usize>())];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // The zeroed header sets ReplaceIfExists to false and RootDirectory to NULL.
        // The aligned buffer has space for the complete UTF-16 name after the header.
        let renamed = unsafe {
            (*info).FileNameLength = length as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                (&raw mut (*info).FileName).cast(),
                name.len(),
            );
            SetFileInformationByHandle(
                self.file.as_raw_handle(),
                FileRenameInfo,
                info.cast(),
                total as u32,
            )
        };
        if renamed == 0 {
            return Err(
                match io::Error::last_os_error()
                    .raw_os_error()
                    .map(|code| code as u32)
                {
                    Some(ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS) => ExportError::Exists,
                    _ => ExportError::Write,
                },
            );
        }
        self.published = true;
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.published {
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            // DELETE access belongs to this handle. Cleanup never uses a user path.
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const disposition).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                );
            }
        }
    }
}
