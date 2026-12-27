use super::policy::{permanent, transient};
use crate::win32::random_bytes;
use ghostdl_core::task::TaskError;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const OUTPUT_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct MediaToolPaths {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub yt_dlp: Option<PathBuf>,
}

static TOOL_PATHS: LazyLock<RwLock<MediaToolPaths>> =
    LazyLock::new(|| RwLock::new(MediaToolPaths::default()));
pub fn configure_tools(paths: MediaToolPaths) -> Result<(), TaskError> {
    for path in [&paths.ffmpeg, &paths.ffprobe, &paths.yt_dlp]
        .into_iter()
        .flatten()
    {
        if !ordinary_local_path(path)
            || !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(unavailable());
        }
    }
    *TOOL_PATHS
        .write()
        .unwrap_or_else(|error| error.into_inner()) = paths;
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum Tool {
    Ffmpeg,
    Ffprobe,
    YtDlp,
}

fn unavailable() -> TaskError {
    permanent(
        "media_tool_unavailable",
        "请安装媒体工具或在设置中手动选择受信任的本机程序",
    )
}

impl Tool {
    pub(super) fn path(self) -> Result<PathBuf, TaskError> {
        let overrides = TOOL_PATHS.read().unwrap_or_else(|error| error.into_inner());
        let path = match self {
            Self::Ffmpeg => &overrides.ffmpeg,
            Self::Ffprobe => &overrides.ffprobe,
            Self::YtDlp => &overrides.yt_dlp,
        }
        .as_ref()
        .ok_or_else(unavailable)?;
        validate_tool(path)?;
        Ok(path.clone())
    }
}

pub(super) fn ordinary_local_path(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return false;
    };
    let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
    // DRIVE_FIXED, DRIVE_REMOVABLE or DRIVE_RAMDISK.
    path.is_absolute()
        && matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 6)
        && path.components().all(|part| match part {
            Component::ParentDir | Component::CurDir => false,
            Component::Normal(part) => part.to_str().is_some_and(|name| {
                !name.ends_with(['.', ' '])
                    && !name.contains([':', '*', '?', '"', '<', '>', '|'])
                    && !name.chars().any(char::is_control)
            }),
            _ => true,
        })
}

pub(super) fn no_reparse(path: &Path) -> bool {
    path.ancestors().all(|part| {
        fs::symlink_metadata(part)
            .is_ok_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
    })
}

fn validate_tool(path: &Path) -> Result<(), TaskError> {
    if !ordinary_local_path(path)
        || !no_reparse(path)
        || !path.is_file()
        || !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn nonce() -> Result<String, TaskError> {
    let mut bytes = [0; 18];
    random_bytes(&mut bytes).map_err(|_| transient("media_init", "无法初始化媒体任务"))?;
    use base64::Engine;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, TaskError> {
        let temp = std::env::temp_dir();
        if !ordinary_local_path(&temp) || !no_reparse(&temp) {
            return Err(transient("media_scratch", "无法创建隔离的媒体工具临时目录"));
        }
        let path = temp.join(format!("ghostdl-media-{}", nonce()?));
        fs::create_dir(&path)
            .map_err(|_| transient("media_scratch", "无法创建隔离的媒体工具临时目录"))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Job(HANDLE);

impl Job {
    fn new() -> Result<Self, TaskError> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(tool_error());
        }
        let job = Self(handle);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let success = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        };
        if success == 0 {
            return Err(tool_error());
        }
        Ok(job)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn tool_error() -> TaskError {
    transient(
        "media_tool_failed",
        "媒体工具执行失败，请检查工具版本或媒体是否可用",
    )
}

pub(super) async fn execute(
    executable: PathBuf,
    args: Vec<OsString>,
    proxy: Option<String>,
    capture: bool,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<u8>, TaskError> {
    execute_with_finish(executable, args, proxy, capture, timeout, cancel, None).await
}

pub(super) async fn execute_with_finish(
    executable: PathBuf,
    args: Vec<OsString>,
    proxy: Option<String>,
    capture: bool,
    timeout: Duration,
    cancel: CancellationToken,
    finish: Option<CancellationToken>,
) -> Result<Vec<u8>, TaskError> {
    let cancel = cancel.child_token();
    let _stop_on_drop = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        run(executable, args, proxy, capture, timeout, cancel, finish)
    })
    .await
    .map_err(|_| tool_error())?
}

fn run(
    executable: PathBuf,
    args: Vec<OsString>,
    proxy: Option<String>,
    capture: bool,
    timeout: Duration,
    cancel: CancellationToken,
    finish: Option<CancellationToken>,
) -> Result<Vec<u8>, TaskError> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    validate_tool(&executable)?;
    let scratch = Scratch::new()?;
    let job = Job::new()?;
    let mut command = Command::new(executable);
    command
        .args(args)
        .env_clear()
        .current_dir(&scratch.0)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(if finish.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    for key in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for key in [
        "USERPROFILE",
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "TMP",
        "TEMP",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
    ] {
        command.env(key, &scratch.0);
    }
    command
        .env("PATH", "")
        .env("PYTHONNOUSERSITE", "1")
        .env("NO_PROXY", "");
    if let Some(proxy) = proxy {
        command
            .env("HTTP_PROXY", &proxy)
            .env("HTTPS_PROXY", &proxy)
            .env("ALL_PROXY", &proxy);
    }
    let mut child = command.spawn().map_err(|_| tool_error())?;
    if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err(tool_error());
    }
    let reader = child.stdout.take().map(|stdout| {
        thread::spawn(move || {
            let mut output = Vec::new();
            stdout
                .take((OUTPUT_LIMIT + 1) as u64)
                .read_to_end(&mut output)?;
            Ok::<_, std::io::Error>(output)
        })
    });
    let start = Instant::now();
    let mut finishing: Option<Instant> = None;
    let result = loop {
        if cancel.is_cancelled() {
            break Err(cancelled());
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break Ok(()),
            Ok(Some(_)) | Err(_) => break Err(tool_error()),
            Ok(None) => {}
        }
        if finishing.is_none() && finish.as_ref().is_some_and(CancellationToken::is_cancelled) {
            if let Some(mut input) = child.stdin.take() {
                let _ = input.write_all(b"q\n");
            }
            finishing = Some(Instant::now());
        }
        if finishing.is_some_and(|since| since.elapsed() >= Duration::from_secs(25)) {
            break Err(transient(
                "media_live_finish_timeout",
                "等待直播完成写入超时",
            ));
        }
        if finishing.is_none() && start.elapsed() >= timeout {
            break Err(transient("media_tool_timeout", "媒体工具等待超时"));
        }
        thread::sleep(Duration::from_millis(40));
    };
    drop(job);
    let _ = child.wait();
    let output = match reader {
        Some(reader) => reader
            .join()
            .map_err(|_| tool_error())?
            .map_err(|_| tool_error())?,
        None => Vec::new(),
    };
    result?;
    if output.len() > OUTPUT_LIMIT {
        return Err(permanent("media_tool_output_limit", "媒体元数据过大"));
    }
    Ok(output)
}

pub(super) fn cancelled() -> TaskError {
    transient("media_cancelled", "媒体任务已暂停")
}
