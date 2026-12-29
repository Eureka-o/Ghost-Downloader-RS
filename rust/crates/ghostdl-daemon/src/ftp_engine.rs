//! FTP adapter for the daemon's task scheduler and task records.

use crate::engine::{EngineEvent, TaskRunContext, commit_final_file_with_retry, file_sha256};
use crate::ftp_pack::{
    self, FtpCheckpoint, FtpEntry, FtpError, FtpFile, FtpProbe, FtpSource, FtpTransfer,
};
use crate::storage::{atomic_write_bytes, now_unix_secs};
use ghostdl_core::config::ConflictPolicy;
use ghostdl_core::filename::{sanitize_windows_filename, unique_filename};
use ghostdl_core::segment::{SegmentState, decode_and_validate_ghd, encode_ghd};
use ghostdl_core::task::{
    CatalogItem, EntityValidator, FtpLogin, ProbeResult, ProviderKind, SegmentView, TaskError,
    TaskRecord, TaskStatus,
};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, GetFileInformationByHandle,
};

const CATALOG_DEPTH: usize = 8;
const CATALOG_ENTRIES: usize = 2_048;
const CATALOG_TIMEOUT: Duration = Duration::from_secs(20);

pub async fn preview(raw: &str, login: Option<FtpLogin>) -> Result<ProbeResult, TaskError> {
    let source = attach_credentials(anonymous_source(raw)?, login)?;
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let file = probe_file(source, cancel).await?;
    Ok(probe_result(&file))
}

pub async fn list(raw: &str, login: Option<FtpLogin>) -> Result<Vec<CatalogItem>, TaskError> {
    let source = attach_credentials(anonymous_source(raw)?, login)?;
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::time::timeout(CATALOG_TIMEOUT, list_tree(source, cancel))
        .await
        .map_err(|_| TaskError::retryable("ftp_catalog_timeout", "FTP 目录列出超时", None))?
}

async fn list_tree(
    source: FtpSource,
    cancel: CancellationToken,
) -> Result<Vec<CatalogItem>, TaskError> {
    let root = directory_url(&source);
    let mut pending = VecDeque::from([(source, String::new(), 0)]);
    let mut seen = HashSet::from([root.clone()]);
    let mut catalog = Vec::new();
    while let Some((source, relative, depth)) = pending.pop_front() {
        let parent = directory_url(&source);
        let result = ftp_pack::probe(source, cancel.clone())
            .await
            .map_err(ftp_error)?;
        let entries = match result {
            FtpProbe::File(file) if depth == 0 => {
                return Ok(vec![catalog_item(
                    file.source(),
                    sanitize_windows_filename(file.name(), "ftp"),
                    file.size(),
                )]);
            }
            FtpProbe::File(_) => return Err(unsafe_catalog()),
            FtpProbe::Directory(entries) => entries,
        };
        let mut local_names = HashSet::new();
        for entry in entries {
            let child = entry.source().redacted_url();
            if !catalog_child(&entry, &root, &parent) {
                return Err(unsafe_catalog());
            }
            if !seen.insert(child.to_owned()) {
                continue;
            }
            // Count both files and directories, including directories still in the queue.
            if seen.len() - 1 > CATALOG_ENTRIES {
                return Err(catalog_limit());
            }
            let name = sanitize_windows_filename(entry.name(), "ftp");
            if !local_names.insert(name.to_lowercase()) {
                return Err(unsafe_catalog());
            }
            let path = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            if entry.is_directory() {
                if depth >= CATALOG_DEPTH {
                    return Err(catalog_limit());
                }
                pending.push_back((entry.source().clone(), path, depth + 1));
            } else {
                catalog.push(catalog_item(entry.source(), path, entry.size()));
            }
        }
    }
    Ok(catalog)
}

fn directory_url(source: &FtpSource) -> String {
    let url = source.redacted_url();
    if url.ends_with('/') {
        url.to_owned()
    } else {
        format!("{url}/")
    }
}

fn catalog_child(entry: &FtpEntry, root: &str, parent: &str) -> bool {
    let url = entry.source().redacted_url();
    let Some(component) = url.strip_prefix(parent) else {
        return false;
    };
    let component = if entry.is_directory() {
        let Some(component) = component.strip_suffix('/') else {
            return false;
        };
        component
    } else {
        component
    };
    url.starts_with(root) && !component.is_empty() && !component.contains('/')
}

fn catalog_item(source: &FtpSource, relative_path: String, size: Option<u64>) -> CatalogItem {
    CatalogItem {
        url: source.redacted_url().to_owned(),
        relative_path,
        size,
        sha256: None,
        padding: false,
        torrent_root: None,
    }
}

fn unsafe_catalog() -> TaskError {
    TaskError::permanent(
        "ftp_catalog_path",
        "FTP 目录条目路径无效或目标路径冲突",
        None,
    )
}

fn catalog_limit() -> TaskError {
    TaskError::permanent(
        "ftp_catalog_limit",
        "FTP 目录超出遍历深度或条目数限制",
        None,
    )
}

pub async fn run(mut ctx: TaskRunContext) {
    // Normalize each field that could otherwise publish stale credentials before
    // a cancellation or an invalid source reaches the terminal event.
    let credentials = ctx.record.options.ftp_login.take();
    ctx.record.provider = ProviderKind::Ftp;
    ctx.record.headers.clear();
    ctx.record.active_route = "FTP".into();
    let source = FtpSource::parse(&ctx.record.source_url);
    ctx.record.source_url = source
        .as_ref()
        .map(|source| source.redacted_url())
        .unwrap_or("")
        .into();
    ctx.record.resolved_url = ctx.record.resolved_url.take().and_then(|url| {
        anonymous_source(&url)
            .ok()
            .map(|source| source.redacted_url().to_owned())
    });
    let result = match source {
        Ok(source) if source.has_credentials() => Err(embedded_credentials()),
        Ok(source) => match attach_credentials(source, credentials) {
            Ok(source) => run_task(&mut ctx, source).await,
            Err(err) => Err(err),
        },
        Err(err) => Err(ftp_error(err)),
    };
    match result {
        Ok(true) => return,
        Ok(false) => {
            ctx.record.status = TaskStatus::Paused;
            ctx.record.last_error = None;
        }
        Err(err) => {
            ctx.record.status = TaskStatus::Failed;
            ctx.record.last_error = Some(err);
        }
    }
    ctx.record.updated_at = now_unix_secs();
    if !ctx.record.source_url.is_empty() {
        let _ = ctx.save_record(&ctx.record);
    }
    let task_id = ctx.record.task_id.clone();
    let generation = ctx.record.generation;
    let _ = if ctx.record.status == TaskStatus::Paused {
        let segments = segment_view(ctx.record.file_size, ctx.record.received_bytes, false);
        ctx.events_tx.send(EngineEvent::Paused {
            task_id,
            generation,
            record: ctx.record,
            segments,
        })
    } else {
        ctx.events_tx.send(EngineEvent::Failed {
            task_id,
            generation,
            record: ctx.record,
        })
    };
}

fn anonymous_source(raw: &str) -> Result<FtpSource, TaskError> {
    let source = FtpSource::parse(raw).map_err(ftp_error)?;
    if source.has_credentials() {
        return Err(embedded_credentials());
    }
    Ok(source)
}

fn embedded_credentials() -> TaskError {
    TaskError::permanent("ftp_url_credentials", "FTP 链接不可包含用户名或密码", None)
}

fn attach_credentials(
    source: FtpSource,
    credentials: Option<FtpLogin>,
) -> Result<FtpSource, TaskError> {
    let Some(credentials) = credentials else {
        return Ok(source);
    };
    let (scheme, endpoint) = source
        .redacted_url()
        .split_once("://")
        .ok_or_else(|| ftp_error(FtpError::InvalidUrl))?;
    let mut url = format!("{scheme}://");
    encode_userinfo(&mut url, &credentials.username);
    url.push(':');
    encode_userinfo(&mut url, &credentials.password);
    url.push('@');
    url.push_str(endpoint);
    let source = match source.tls_mode() {
        Some(mode) => FtpSource::parse_with_tls(&url, mode),
        None => FtpSource::parse(&url),
    };
    source.map_err(|_| TaskError::permanent("ftp_login", "FTP 登录信息格式无效", None))
}

fn encode_userinfo(out: &mut String, value: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        out.push('%');
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
}

async fn probe_file(source: FtpSource, cancel: CancellationToken) -> Result<FtpFile, TaskError> {
    match ftp_pack::probe(source, cancel).await.map_err(ftp_error)? {
        FtpProbe::File(file) => Ok(file),
        FtpProbe::Directory(_) => Err(TaskError::permanent(
            "ftp_directory",
            "请选择 FTP 目录中的文件",
            None,
        )),
    }
}

fn probe_result(file: &FtpFile) -> ProbeResult {
    let url = file.source().redacted_url();
    ProbeResult {
        original_url: url.to_owned(),
        final_url: url.to_owned(),
        filename: sanitize_windows_filename(file.name(), "ftp"),
        file_size: file.size(),
        supports_range: file.checkpoint().is_some(),
        provider: ProviderKind::Ftp,
        active_route: route(file.source()).into(),
        strong_etag: None,
        last_modified: file.last_modified().map(str::to_owned),
        content_type: None,
        pinned_revision: None,
        expected_sha256: None,
    }
}

fn route(source: &FtpSource) -> &'static str {
    if source.tls_mode().is_some() {
        "FTPS"
    } else {
        "FTP"
    }
}

/// True means that completion was sent, false means the task paused.
async fn run_task(ctx: &mut TaskRunContext, source: FtpSource) -> Result<bool, TaskError> {
    if ctx.cancel.is_cancelled() {
        return Ok(false);
    }
    ctx.record.active_route = route(&source).into();
    validate_paths(&ctx.record)?;
    if let Some(size) = ready_checkpoint(&ctx.record) {
        return publish(ctx, size).await;
    }

    let mut allocation = ctx.worker_budget.join(source.redacted_url());
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Ok(false),
        () = allocation.acquire_one() => (),
    };
    let file = match probe_file(source, ctx.cancel.clone()).await {
        Ok(file) => file,
        Err(err) if err.code == "ftp_cancelled" => return Ok(false),
        Err(err) => return Err(err),
    };
    let probe = probe_result(&file);
    let partial_len = partial_length(&ctx.record.partial_path)?.unwrap_or(0);
    let (offset, resume) = resume_checkpoint(&ctx.record, &file, &probe, partial_len)?;
    apply_target(ctx, &probe, offset)?;
    if offset < partial_len {
        discard_uncheckpointed_tail(&ctx.record.partial_path, partial_len, offset)?;
    }
    if offset == 0 {
        match fs::remove_file(&ctx.record.progress_path) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(_) => {
                return Err(TaskError::permanent(
                    "ckpt_reset",
                    "无法清除旧 FTP 进度",
                    None,
                ));
            }
        }
    }
    ctx.record.resolved_url = Some(probe.final_url);
    ctx.record.supports_range = probe.supports_range;
    ctx.record.file_size = probe.file_size;
    ctx.record.validator = EntityValidator {
        strong_etag: None,
        last_modified: probe.last_modified,
    };
    ctx.record.received_bytes = offset;
    ctx.record.status = TaskStatus::Running;
    ctx.record.last_error = None;
    persist(ctx)?;
    checkpoint(ctx, offset, false)?;
    let task_id = ctx.record.task_id.clone();
    let generation = ctx.record.generation;
    let events = ctx.events_tx.clone();
    let active_route = ctx.record.active_route.clone();
    let _ = events.send(EngineEvent::Probed {
        task_id: task_id.clone(),
        generation,
        record: ctx.record.clone(),
    });

    let started = Arc::new(AtomicBool::new(false));
    let progress_started = started.clone();
    let limiter = ctx.limiter.clone();
    let budget_cancel = ctx.cancel.clone();
    let runtime = tokio::runtime::Handle::current();
    let result = ftp_pack::transfer_limited(
        file,
        ctx.record.output_folder.clone(),
        ctx.record.partial_path.clone(),
        resume,
        ctx.cancel.clone(),
        move |mut wanted| {
            if !limiter.is_limited() {
                return !budget_cancel.is_cancelled();
            }
            runtime.block_on(async {
                while wanted != 0 {
                    let Some(granted) =
                        limiter.acquire(wanted.min(64 * 1024), &budget_cancel).await
                    else {
                        return false;
                    };
                    wanted -= granted;
                }
                true
            })
        },
        move |progress| {
            progress_started.store(true, Ordering::Relaxed);
            let _ = events.send(EngineEvent::Progress {
                task_id: task_id.clone(),
                generation,
                received_bytes: progress.received_bytes,
                speed_bps: progress.speed_bps,
                active_workers: 1,
                segments: segment_view(progress.total_bytes, progress.received_bytes, true),
                active_route: active_route.clone(),
            });
        },
    )
    .await;
    drop(allocation);

    match result {
        Ok(FtpTransfer::Ready { received_bytes }) => {
            ctx.record.file_size = Some(received_bytes);
            persist(ctx)?;
            checkpoint(ctx, received_bytes, true)?;
            publish(ctx, received_bytes).await
        }
        Ok(FtpTransfer::Paused { received_bytes }) => {
            checkpoint(ctx, received_bytes, false)?;
            Ok(false)
        }
        Err(err) => {
            if started.load(Ordering::Relaxed) {
                let size = partial_length(&ctx.record.partial_path)?.unwrap_or(0);
                checkpoint(ctx, size, false)?;
            }
            if err == FtpError::Cancelled || ctx.cancel.is_cancelled() {
                Ok(false)
            } else {
                Err(ftp_error(err))
            }
        }
    }
}

fn validate_paths(record: &TaskRecord) -> Result<(), TaskError> {
    let folder = &record.output_folder;
    if !folder.is_absolute()
        || record.partial_path.parent() != Some(folder.as_path())
        || record.progress_path.parent() != Some(folder.as_path())
        || [&record.partial_path, &record.progress_path]
            .iter()
            .any(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_none_or(|name| {
                        name.contains([':', '\\', '/', '*', '?', '"', '<', '>', '|'])
                            || name.chars().any(char::is_control)
                    })
            })
        || record
            .partial_path
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("part"))
        || record
            .progress_path
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("ghd"))
    {
        return Err(TaskError::permanent(
            "invalid_folder",
            "FTP 下载路径无效",
            None,
        ));
    }
    Ok(())
}

fn apply_target(
    ctx: &mut TaskRunContext,
    probe: &ProbeResult,
    offset: u64,
) -> Result<(), TaskError> {
    let desired = if ctx.record.has_explicit_name {
        sanitize_windows_filename(&ctx.record.name, "ftp")
    } else {
        probe.filename.clone()
    };
    if ctx.config.categories.enabled
        && ctx.record.options.auto_directory
        && !ctx.record.has_explicit_name
        && !ctx.record.output_owned
        && !ctx.record.partial_path.exists()
        && !ctx.record.progress_path.exists()
    {
        if ctx.record.options.category_id.is_none()
            && ctx.files.category_override().is_none()
            && let Some(matched) = ctx.config.categories.match_extension(&desired)
        {
            ctx.record.options.category_id = Some(matched.category_id.clone());
        }
        let folder = ctx
            .config
            .categories
            .output(&ctx.config.download_folder, &desired);
        if folder != ctx.record.output_folder {
            let part_name = ctx
                .record
                .partial_path
                .file_name()
                .ok_or_else(invalid_target)?;
            let progress_name = ctx
                .record
                .progress_path
                .file_name()
                .ok_or_else(invalid_target)?;
            ctx.record.partial_path = folder.join(part_name);
            ctx.record.progress_path = folder.join(progress_name);
            ctx.record.output_folder = folder;
        }
    }
    validate_paths(&ctx.record)?;
    fs::create_dir_all(&ctx.record.output_folder).map_err(|_| invalid_target())?;
    if offset == 0 && !ctx.record.output_owned && ctx.record.output_folder.join(&desired).exists() {
        ctx.record.name = match ctx.record.conflict_policy {
            ConflictPolicy::Overwrite => desired,
            ConflictPolicy::Rename => unique_filename(&ctx.record.output_folder, &desired),
            ConflictPolicy::Skip => {
                return Err(TaskError::permanent("file_exists", "目标文件已存在", None));
            }
            ConflictPolicy::Ask => {
                return Err(TaskError::permanent(
                    "file_conflict",
                    "目标目录已存在同名文件",
                    None,
                ));
            }
        };
    } else if offset == 0 || ctx.record.has_explicit_name {
        ctx.record.name = desired;
    } else {
        ctx.record.name = sanitize_windows_filename(&ctx.record.name, "ftp");
    }
    validate_output_name(&ctx.record)
}

fn invalid_target() -> TaskError {
    TaskError::permanent("invalid_folder", "无法使用 FTP 下载目录", None)
}

fn validate_output_name(record: &TaskRecord) -> Result<(), TaskError> {
    let name = std::ffi::OsStr::new(&record.name);
    if [&record.partial_path, &record.progress_path]
        .iter()
        .any(|path| {
            path.file_name()
                .is_some_and(|entry| entry.eq_ignore_ascii_case(name))
        })
    {
        return Err(ftp_error(FtpError::InvalidTarget));
    }
    Ok(())
}

fn partial_length(path: &Path) -> Result<Option<u64>, TaskError> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 =>
        {
            Ok(Some(meta.len()))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(ftp_error(FtpError::InvalidTarget)),
    }
}

fn read_offset(record: &TaskRecord, total: u64) -> Option<u64> {
    let meta = fs::symlink_metadata(&record.progress_path).ok()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    let mut raw = Vec::new();
    fs::File::open(&record.progress_path)
        .ok()?
        .take(SegmentState::RECORD_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .ok()?;
    let segments = decode_and_validate_ghd(&raw, total, 1).ok()?;
    Some(segments.first().map(|state| state.pos).unwrap_or(0))
}

fn ready_checkpoint(record: &TaskRecord) -> Option<u64> {
    let total = record.file_size?;
    if record.resolved_url.as_deref() != Some(record.source_url.as_str())
        || record.checkpoint_generation == 0
        || record.received_bytes != total
        || read_offset(record, total) != Some(total)
        || partial_length(&record.partial_path).ok().flatten() != Some(total)
    {
        return None;
    }
    Some(total)
}

fn resume_checkpoint(
    record: &TaskRecord,
    file: &FtpFile,
    probe: &ProbeResult,
    part_len: u64,
) -> Result<(u64, Option<FtpCheckpoint>), TaskError> {
    if part_len == 0 {
        return Ok((0, None));
    }
    let mismatch = || ftp_error(FtpError::ResumeMismatch);
    let total = probe.file_size.ok_or_else(mismatch)?;
    let checkpoint = file.checkpoint().ok_or_else(mismatch)?;
    let saved = read_offset(record, total).ok_or_else(mismatch)?;
    if record.file_size != Some(total)
        || part_len > total
        || saved > part_len
        || saved >= total
        || record.resolved_url.as_deref() != Some(probe.final_url.as_str())
        || record.validator.last_modified != probe.last_modified
    {
        return Err(mismatch());
    }
    Ok((saved, Some(checkpoint)))
}

fn discard_uncheckpointed_tail(
    path: &Path,
    previous_len: u64,
    offset: u64,
) -> Result<(), TaskError> {
    let part = OpenOptions::new()
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| ftp_error(FtpError::Io))?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // Check the opened object before truncating any unacknowledged bytes.
    let valid = unsafe { GetFileInformationByHandle(part.as_raw_handle(), &mut info) } != 0;
    if !valid
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.nNumberOfLinks != 1
    {
        return Err(ftp_error(FtpError::InvalidTarget));
    }
    if part.metadata().map_err(|_| ftp_error(FtpError::Io))?.len() != previous_len {
        return Err(ftp_error(FtpError::ResumeMismatch));
    }
    part.set_len(offset)
        .and_then(|()| part.sync_data())
        .map_err(|_| ftp_error(FtpError::Io))
}

fn checkpoint(ctx: &mut TaskRunContext, mut received: u64, ready: bool) -> Result<(), TaskError> {
    if let Some(total) = ctx.record.file_size {
        if received > total {
            return Err(ftp_error(FtpError::UnexpectedData));
        }
        if !ready {
            received = received.min(total.saturating_sub(1));
        }
        if total != 0 || ready {
            let encoded = if total == 0 {
                Vec::new()
            } else {
                encode_ghd(&[SegmentState {
                    start: 0,
                    pos: received,
                    end: total,
                }])
            };
            atomic_write_bytes(&ctx.record.progress_path, &encoded)
                .map_err(|_| TaskError::permanent("ckpt_io", "保存 FTP 下载进度失败", None))?;
            ctx.record.checkpoint_generation = ctx.record.checkpoint_generation.saturating_add(1);
        }
    }
    ctx.record.received_bytes = received;
    persist(ctx)
}

fn persist(ctx: &mut TaskRunContext) -> Result<(), TaskError> {
    ctx.record.updated_at = now_unix_secs();
    ctx.save_record(&ctx.record)
        .map_err(|_| TaskError::permanent("task_save", "保存 FTP 下载任务失败", None))
}

async fn publish(ctx: &mut TaskRunContext, size: u64) -> Result<bool, TaskError> {
    ctx.record.name = sanitize_windows_filename(&ctx.record.name, "ftp");
    validate_output_name(&ctx.record)?;
    if let Some(expected) = ctx.record.expected_sha256.as_deref() {
        let partial = ctx.record.partial_path.clone();
        let cancel = ctx.cancel.clone();
        let actual = tokio::task::spawn_blocking(move || file_sha256(&partial, &cancel))
            .await
            .map_err(|_| TaskError::permanent("sha256_panic", "SHA-256 校验异常", None))??;
        let Some(actual) = actual else {
            return Ok(false);
        };
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            let _ = fs::remove_file(&ctx.record.progress_path);
            ctx.record.received_bytes = 0;
            return Err(TaskError::permanent(
                "sha256_mismatch",
                "FTP 文件 SHA-256 校验失败",
                None,
            ));
        }
    }
    ctx.record.status = TaskStatus::Finalizing;
    persist(ctx)?;
    if ctx.cancel.is_cancelled() {
        return Ok(false);
    }
    let final_name = commit_final_file_with_retry(
        Some(ctx.record.partial_path.clone()),
        ctx.record.output_folder.clone(),
        ctx.record.name.clone(),
        ctx.record.conflict_policy,
    )
    .await?;
    crate::engine::publish_output(ctx,&final_name);
    let _ = fs::remove_file(&ctx.record.progress_path);
    ctx.record.name = final_name;
    ctx.record.output_owned = true;
    ctx.record.status = TaskStatus::Completed;
    ctx.record.received_bytes = size;
    ctx.record.file_size = Some(size);
    ctx.record.last_error = None;
    ctx.record.completed_at = Some(now_unix_secs());
    let _ = persist(ctx);
    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });
    Ok(true)
}

fn segment_view(total: Option<u64>, received: u64, active: bool) -> Vec<SegmentView> {
    total
        .filter(|&total| total != 0)
        .map(|end| {
            vec![SegmentView {
                start: 0,
                pos: received.min(end),
                end,
                active,
            }]
        })
        .unwrap_or_default()
}

fn ftp_error(err: FtpError) -> TaskError {
    let (code, message, retryable) = match err {
        FtpError::InvalidUrl => ("ftp_url", "FTP 或 FTPS 链接无效", false),
        FtpError::InvalidTarget => ("ftp_target", "FTP 临时文件路径无效", false),
        FtpError::Unavailable => ("ftp_unavailable", "Windows 系统 curl 不可用", false),
        FtpError::Process => ("ftp_process", "FTP 客户端运行失败", true),
        FtpError::Client(67) => ("ftp_login", "FTP 登录失败", false),
        FtpError::Client(9 | 78) => ("ftp_not_found", "FTP 路径不存在或无权访问", false),
        FtpError::Client(51 | 58 | 60 | 64 | 77 | 83 | 90 | 91) => {
            ("ftp_tls", "FTPS 安全连接验证失败", false)
        }
        FtpError::Client(31) | FtpError::ResumeMismatch => (
            "ftp_resume_mismatch",
            "FTP 断点信息与远程文件不匹配，已保留临时文件",
            false,
        ),
        FtpError::Client(_) => ("ftp_transfer", "FTP 请求失败", true),
        FtpError::Cancelled => ("ftp_cancelled", "FTP 请求已取消", false),
        FtpError::UnexpectedData => ("ftp_response", "FTP 响应无效或超出限制", false),
        FtpError::Io => ("ftp_io", "FTP 临时文件读写失败", true),
    };
    if retryable {
        TaskError::retryable(code, message, None)
    } else {
        TaskError::permanent(code, message, None)
    }
}
