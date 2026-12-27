//! Authorized public media tasks. Child tools receive only restricted inputs and an owned output.

mod backend;
mod gateway;
mod local;
mod manifest;
mod policy;
mod process;
mod site;
mod subtitles;

pub use backend::{MediaInspection, MediaTrack};
pub use process::{MediaToolPaths, configure_tools};
use ghostdl_core::site::PageCatalog;
pub use subtitles::export_subtitle;

use crate::engine::{EngineEvent, TaskRunContext, commit_final_file_with_retry, file_sha256};
use crate::storage::now_unix_secs;
use ghostdl_core::config::ConflictPolicy;
use ghostdl_core::filename::sanitize_windows_filename;
use ghostdl_core::task::{
    EntityValidator, MediaOptions, ProviderKind, TaskError, TaskRecord, TaskStatus,
};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle,
};

/// Call before storing an IPC request. The caller must reject any custom request headers.
pub fn validate_request(raw: &str, options: &MediaOptions) -> Result<(), TaskError> {
    policy::Request::parse(raw, options).map(|_| ())
}

pub(crate) fn needs_extractor(raw:&str,options:&MediaOptions)->Result<bool,TaskError>{
    if options.local_manifest {validate_local_request(raw,options)?;return Ok(false);}
    Ok(policy::Request::parse(raw,options)?.page.is_some())
}

/// Only call for a local path granted by the desktop file picker.
pub fn validate_local_request(raw: &str, options: &MediaOptions) -> Result<(), TaskError> {
    let request = policy::Request::parse_local(raw, options)?;
    local::Directory::open(Path::new(request.source.as_str())).map(|_| ())
}

pub async fn inspect_page(raw: &str) -> Result<PageCatalog, TaskError> {
    let cancel = CancellationToken::new();
    let _stop_on_drop = cancel.clone().drop_guard();
    site::catalog(raw, cancel).await
}

static LIVE_RECORDINGS: LazyLock<Mutex<HashMap<(String, u64), CancellationToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Request a normal FFmpeg shutdown and publish the finalized recording on success.
pub fn finish_live_recording(task_id: &str, generation: u64) -> bool {
    let recordings = LIVE_RECORDINGS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(token) = recordings.get(&(task_id.to_owned(), generation)) else {
        return false;
    };
    token.cancel();
    true
}

struct LiveRecording {
    key: (String, u64),
    finish: CancellationToken,
}

impl LiveRecording {
    fn register(task_id: &str, generation: u64) -> Result<Self, TaskError> {
        let key = (task_id.to_owned(), generation);
        let mut recordings = LIVE_RECORDINGS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let std::collections::hash_map::Entry::Vacant(entry) = recordings.entry(key.clone()) else {
            return Err(policy::transient(
                "media_live_running",
                "同一任务的直播录制正在运行",
            ));
        };
        let finish = CancellationToken::new();
        entry.insert(finish.clone());
        Ok(Self { key, finish })
    }
}

impl Drop for LiveRecording {
    fn drop(&mut self) {
        LIVE_RECORDINGS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.key);
    }
}

/// Richer metadata for callers that support duration and track selection.
pub async fn inspect(raw: &str, options: &MediaOptions) -> Result<MediaInspection, TaskError> {
    let request = policy::Request::parse(raw, options)?;
    inspect_request(&request, CancellationToken::new()).await
}

/// Only call for a local path granted by the desktop file picker.
pub async fn inspect_local(
    raw: &str,
    options: &MediaOptions,
) -> Result<MediaInspection, TaskError> {
    let request = policy::Request::parse_local(raw, options)?;
    inspect_request(&request, CancellationToken::new()).await
}

async fn inspect_request(
    request: &policy::Request,
    cancel: CancellationToken,
) -> Result<MediaInspection, TaskError> {
    let _stop_on_drop = cancel.clone().drop_guard();
    let executable = process::Tool::Ffprobe.path()?;
    let gateway = open_gateway(request, None, cancel.clone()).await?;
    let mut media = backend::inspect(executable.clone(), &gateway, 0, cancel.clone()).await?;
    if gateway.inputs.len() == 2 {
        let audio = backend::inspect(executable, &gateway, 1, cancel).await?;
        media.is_live |= audio.is_live;
        if media.is_live {
            media.duration_millis = None;
        }
        media.tracks.extend(audio.tracks);
    }
    Ok(media)
}

async fn open_gateway(
    request: &policy::Request,
    limiter: Option<Arc<crate::engine::GlobalLimiter>>,
    cancel: CancellationToken,
) -> Result<gateway::Gateway, TaskError> {
    let source = match &request.source {
        policy::Source::Local(path) => {
            return gateway::Gateway::open_local(path.clone(), limiter, cancel).await;
        }
        policy::Source::Remote(url) => url,
    };
    let (primary, audio) = if let Some(page) = request.page {
        site::inputs(source, request, page, cancel.clone()).await?
    } else {
        (source.clone(), request.audio.clone())
    };
    gateway::Gateway::open(
        std::iter::once(primary).chain(audio).collect(),
        limiter,
        cancel,
    )
    .await
}

pub async fn run(mut ctx: TaskRunContext) {
    if ctx.record.status == TaskStatus::Completed || ctx.record.output_owned {
        emit_completed(ctx);
        return;
    }
    let private_headers = !ctx.record.headers.is_empty();
    ctx.record.headers.clear();
    ctx.record.options.ftp_login = None;
    ctx.record.resolved_url = None;
    ctx.record.provider = ProviderKind::Media;
    ctx.record.active_route = policy::ROUTE.into();
    let request = ctx
        .record
        .options
        .media
        .as_ref()
        .ok_or_else(|| policy::permanent("media_options_missing", "媒体任务缺少下载选项"))
        .and_then(|options| {
            if options.local_manifest {
                policy::Request::parse_local(&ctx.record.source_url, options)
            } else {
                policy::Request::parse(&ctx.record.source_url, options)
            }
        });
    if request.is_err() {
        ctx.record.source_url.clear();
        if let Some(options) = &mut ctx.record.options.media {
            options.audio_url = None;
        }
    }
    let result = match request {
        Ok(_) if private_headers => Err(policy::permanent(
            "media_private_headers",
            "媒体任务不接受自定义或登录请求头",
        )),
        Ok(request) => run_task(&mut ctx, &request).await,
        Err(error) => Err(error),
    };
    let error = match result {
        Ok(()) => return,
        Err(error) => error,
    };
    let paused = ctx.cancel.is_cancelled() || error.code == "media_cancelled";
    ctx.record.status = if paused {
        TaskStatus::Paused
    } else {
        TaskStatus::Failed
    };
    ctx.record.last_error = if paused { None } else { Some(error) };
    ctx.record.updated_at = now_unix_secs();
    if !ctx.record.source_url.is_empty() {
        let _ = ctx.save_record(&ctx.record);
    }
    let task_id = ctx.record.task_id.clone();
    let generation = ctx.record.generation;
    let _ = if paused {
        ctx.events_tx.send(EngineEvent::Paused {
            task_id,
            generation,
            record: ctx.record,
            segments: Vec::new(),
        })
    } else {
        ctx.events_tx.send(EngineEvent::Failed {
            task_id,
            generation,
            record: ctx.record,
        })
    };
}

async fn run_task(ctx: &mut TaskRunContext, request: &policy::Request) -> Result<(), TaskError> {
    if ctx.cancel.is_cancelled() {
        return Err(process::cancelled());
    }
    validate_paths(&ctx.record)?;
    let name = output_name(
        ctx.record
            .has_explicit_name
            .then_some(ctx.record.name.as_str()),
        request,
    );
    if ctx.record.checkpoint_generation != 0
        && ctx.record.file_size == Some(ctx.record.received_bytes)
        && ctx.record.received_bytes > 0
        && safe_part_length(&ctx.record.partial_path)? == ctx.record.received_bytes
    {
        return publish(ctx).await;
    }
    let target = ctx.record.output_folder.join(&name);
    if target == ctx.record.partial_path || target == ctx.record.progress_path {
        return Err(invalid_path());
    }
    if target.exists() {
        match ctx.record.conflict_policy {
            ConflictPolicy::Ask => {
                return Err(policy::permanent("file_conflict", "目标目录已存在同名文件"));
            }
            ConflictPolicy::Skip => return Err(policy::permanent("file_exists", "目标文件已存在")),
            _ => {}
        }
    }

    let ffmpeg = process::Tool::Ffmpeg.path()?;
    let ffprobe = process::Tool::Ffprobe.path()?;
    let mut allocation = ctx.worker_budget.join(request.source.as_str());
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Err(process::cancelled()),
        () = allocation.acquire_one() => (),
    }
    let cancel = ctx.cancel.clone();
    let gateway = open_gateway(request, Some(ctx.limiter.clone()), cancel.clone()).await?;
    let primary = backend::inspect(ffprobe.clone(), &gateway, 0, cancel.clone()).await?;
    let audio = if gateway.inputs.len() == 2 {
        Some(backend::inspect(ffprobe, &gateway, 1, cancel.clone()).await?)
    } else {
        None
    };
    gateway.clear_probe_errors();
    let command = backend::output_args(
        request,
        &gateway,
        &primary,
        audio.as_ref(),
        &ctx.record.partial_path,
    )?;
    let part = Part::create(&ctx.record.partial_path)?;
    let recording = if request.live_secs.is_some() {
        Some(LiveRecording::register(
            &ctx.record.task_id,
            ctx.record.generation,
        )?)
    } else {
        None
    };
    ctx.record.name = name;
    ctx.record.resolved_url = match &request.source {
        policy::Source::Remote(url) => Some(url.to_string()),
        policy::Source::Local(_) => None,
    };
    ctx.record.status = TaskStatus::Running;
    ctx.record.file_size = None;
    ctx.record.received_bytes = 0;
    ctx.record.supports_range = false;
    ctx.record.last_error = None;
    ctx.record.validator = EntityValidator::default();
    ctx.record.checkpoint_generation = 0;
    persist(ctx)?;
    let _ = ctx.events_tx.send(EngineEvent::Probed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });

    let timeout = request
        .live_secs
        .map_or(policy::MAX_CLIP_SECS + 300, |seconds| seconds + 120);
    let transfer = process::execute_with_finish(
        ffmpeg,
        command,
        Some(gateway.proxy.clone()),
        false,
        Duration::from_secs(timeout),
        cancel.clone(),
        recording.as_ref().map(|recording| recording.finish.clone()),
    );
    tokio::pin!(transfer);
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    let mut last_at = Instant::now();
    let mut last_size = 0u64;
    let result = loop {
        tokio::select! {
            biased;
            result = &mut transfer => break result,
            _ = tick.tick() => {
                if let Ok(size) = part.length() {
                    let seconds = last_at.elapsed().as_secs_f64().max(0.001);
                    let speed_bps = (size.saturating_sub(last_size) as f64 / seconds) as u64;
                    last_size = size;
                    last_at = Instant::now();
                    let _ = ctx.events_tx.send(EngineEvent::Progress {
                        task_id: ctx.record.task_id.clone(), generation: ctx.record.generation,
                        received_bytes: size, speed_bps, active_workers: 1, segments: Vec::new(),
                        active_route: policy::ROUTE.into(),
                    });
                }
            }
        }
    };
    drop(allocation);
    drop(recording);
    if cancel.is_cancelled() {
        return Err(process::cancelled());
    }
    if let Some(error) = gateway.error() {
        return Err(error);
    }
    result?;
    let size = part.length()?;
    if size == 0 {
        return Err(policy::transient(
            "media_empty_output",
            "媒体工具没有生成可用内容",
        ));
    }
    part.file
        .as_ref()
        .ok_or_else(invalid_path)?
        .sync_all()
        .map_err(|_| invalid_path())?;
    ctx.record.file_size = Some(size);
    ctx.record.received_bytes = size;
    ctx.record.checkpoint_generation = 1;
    persist(ctx)?;
    part.keep();
    publish(ctx).await
}

fn invalid_path() -> TaskError {
    policy::permanent("media_invalid_path", "媒体任务的本机输出路径无效或已存在")
}

fn validate_paths(record: &TaskRecord) -> Result<(), TaskError> {
    let folder = record.output_folder.as_path();
    let part = record.partial_path.as_path();
    let task_id = &record.task_id;
    if task_id.is_empty()
        || task_id.len() > 64
        || !task_id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'-')
        || part.parent() != Some(folder)
        || !process::ordinary_local_path(part)
        || !process::no_reparse(folder)
        || !part
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(&format!(".{task_id}.ghostdl.part")))
    {
        return Err(invalid_path());
    }
    Ok(())
}

fn output_name(explicit: Option<&str>, request: &policy::Request) -> String {
    let name = explicit
        .or_else(|| request.source.filename())
        .unwrap_or("媒体");
    let safe = sanitize_windows_filename(name, "media");
    let stem = Path::new(&safe)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("media");
    sanitize_windows_filename(
        &format!("{stem}.{}", request.container.extension()),
        "media",
    )
}

struct Part {
    path: PathBuf,
    file: Option<File>,
    keep: bool,
}

impl Part {
    fn create(path: &Path) -> Result<Self, TaskError> {
        // Hold the exclusively created file open without sharing delete while FFmpeg writes it.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .map_err(|_| invalid_path())?;
        Ok(Self {
            path: path.to_owned(),
            file: Some(file),
            keep: false,
        })
    }
    fn length(&self) -> Result<u64, TaskError> {
        regular_part_length(self.file.as_ref().ok_or_else(invalid_path)?)
    }
    fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        let _ = self.file.take();
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn regular_part_length(file: &File) -> Result<u64, TaskError> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.nNumberOfLinks != 1
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(invalid_path());
    }
    Ok((u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow))
}

fn safe_part_length(path: &Path) -> Result<u64, TaskError> {
    if !process::no_reparse(path) {
        return Err(invalid_path());
    }
    regular_part_length(&File::open(path).map_err(|_| invalid_path())?)
}

fn persist(ctx: &mut TaskRunContext) -> Result<(), TaskError> {
    ctx.record.updated_at = now_unix_secs();
    ctx.save_record(&ctx.record)
        .map_err(|_| policy::transient("media_task_save", "无法保存媒体任务状态"))
}

async fn publish(ctx: &mut TaskRunContext) -> Result<(), TaskError> {
    if ctx.cancel.is_cancelled() {
        return Err(process::cancelled());
    }
    validate_paths(&ctx.record)?;
    ctx.record.name = sanitize_windows_filename(&ctx.record.name, "media");
    if ctx.record.output_path() == ctx.record.partial_path
        || ctx.record.output_path() == ctx.record.progress_path
    {
        return Err(invalid_path());
    }
    if safe_part_length(&ctx.record.partial_path)? != ctx.record.received_bytes {
        return Err(invalid_path());
    }
    if let Some(expected) = ctx.record.expected_sha256.as_deref() {
        let path = ctx.record.partial_path.clone();
        let cancel = ctx.cancel.clone();
        let actual = tokio::task::spawn_blocking(move || file_sha256(&path, &cancel))
            .await
            .map_err(|_| policy::transient("media_verify", "无法验证媒体文件"))??
            .ok_or_else(process::cancelled)?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(policy::permanent(
                "sha256_mismatch",
                "媒体文件 SHA-256 校验失败",
            ));
        }
    }
    ctx.record.status = TaskStatus::Finalizing;
    persist(ctx)?;
    if ctx.cancel.is_cancelled() {
        return Err(process::cancelled());
    }
    let mut conflict_policy = ctx.record.conflict_policy;
    if ctx
        .record
        .options
        .media
        .as_ref()
        .is_some_and(|options| options.local_manifest)
        && matches!(conflict_policy, ConflictPolicy::Overwrite)
    {
        conflict_policy = ConflictPolicy::Rename;
    }
    let final_name = commit_final_file_with_retry(
        Some(ctx.record.partial_path.clone()),
        ctx.record.output_folder.clone(),
        ctx.record.name.clone(),
        conflict_policy,
    )
    .await?;
    ctx.files
        .mark_owned(ctx.record.output_folder.join(&final_name));
    ctx.record.name = final_name;
    ctx.record.output_owned = true;
    ctx.record.status = TaskStatus::Completed;
    ctx.record.last_error = None;
    ctx.record.completed_at = Some(now_unix_secs());
    let _ = persist(ctx);
    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });
    Ok(())
}

fn emit_completed(mut ctx: TaskRunContext) {
    ctx.record.status = TaskStatus::Completed;
    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record,
    });
}
