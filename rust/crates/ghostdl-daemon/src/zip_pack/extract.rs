use super::format::{Entry, Method, safe_component, validate_name};
use super::remote::Archive;
use super::{cancelled, changed, invalid, unsafe_path};
use crate::engine::{EngineEvent, TaskRunContext, commit_final_file_with_retry};
use crate::storage::now_unix_secs;
use crate::win32;
use flate2::{Decompress, FlushDecompress, Status};
use ghostdl_core::config::ConflictPolicy;
use ghostdl_core::segment::{SegmentState, decode_and_validate_ghd, encode_ghd};
use ghostdl_core::task::{EntityValidator, SegmentView, TaskError, TaskRecord, TaskStatus};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, Prefix};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
};

const PAYLOAD_CHUNK: usize = 2 * 1024 * 1024;
const BUFFER: usize = 64 * 1024;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);
const CHECKPOINT_BYTES: u64 = 16 * 1024 * 1024;
const ROUTE: &str = "ZIP";

pub(super) async fn run(mut ctx: TaskRunContext) {
    ctx.record.active_route = ROUTE.into();
    match run_task(&mut ctx).await {
        Ok(()) => return,
        Err(err) if err.code == "zip_cancelled" => {
            ctx.record.status = TaskStatus::Paused;
            ctx.record.last_error = None;
        }
        Err(err) => {
            ctx.record.status = TaskStatus::Failed;
            ctx.record.last_error = Some(err);
        }
    }
    let _ = persist(&mut ctx);
    let task_id = ctx.record.task_id.clone();
    let generation = ctx.record.generation;
    let _ = if ctx.record.status == TaskStatus::Paused {
        let segments = segment_view(&ctx.record, false);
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

async fn run_task(ctx: &mut TaskRunContext) -> Result<(), TaskError> {
    let selected = ctx
        .record
        .options
        .zip_entry
        .as_deref()
        .ok_or_else(invalid)?;
    validate_name(selected)?;
    validate_paths(&ctx.record)?;
    let mut allocation = ctx.worker_budget.join(&ctx.record.source_url);
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Err(cancelled()),
        () = allocation.acquire_one() => {},
    }
    let archive = Archive::open(
        &ctx.clients,
        &ctx.record.source_url,
        &ctx.record.headers,
        ctx.cancel.clone(),
        Some(ctx.limiter.clone()),
    )
    .await?;
    let entry = archive
        .directory()
        .await?
        .into_iter()
        .find(|entry| entry.name == selected)
        .ok_or_else(|| {
            TaskError::permanent("zip_entry_missing", "ZIP 中不存在选中的文件条目", None)
        })?;
    let local = archive.local(&entry).await?;
    let old_record = ctx.record.clone();
    let file_entry = entry.clone();
    let url = archive.url().to_owned();
    let validator = archive.validators().clone();
    let cancellation = ctx.cancel.clone();
    let (mut output, ready) =
        blocking(move || prepare(&old_record, &file_entry, &url, &validator, cancellation))
            .await??;
    #[cfg(test)]
    {
        output.writes = crate::engine::AUDIT_WRITES
            .try_with(std::sync::Arc::clone)
            .ok();
    }

    ctx.record.resolved_url = Some(archive.url().into());
    ctx.record.file_size = Some(entry.size);
    ctx.record.validator = archive.validators().clone();
    ctx.record.supports_range = true;
    ctx.record.received_bytes = output.resume;
    ctx.record.status = TaskStatus::Running;
    ctx.record.last_error = None;
    checkpoint(ctx, &output, ready).await?;
    let _ = ctx.events_tx.send(EngineEvent::Probed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });

    if !ready {
        let start = local
            .start
            .checked_add(output.input_offset())
            .ok_or_else(invalid)?;
        let outcome = transfer(ctx, &archive, output, start, local.end).await;
        output = outcome.0?;
        if let Err(error) = outcome.1 {
            if error.retryable {
                checkpoint(ctx, &output, false).await?;
            }
            return Err(error);
        }
    }
    drop(allocation);

    let expected_hash = ctx
        .record
        .expected_sha256
        .clone()
        .or_else(|| ctx.record.options.sha256.clone());
    let check = entry.clone();
    let (verified, result) = blocking(move || {
        let result = output.verify(&check, expected_hash.as_deref());
        (output, result)
    })
    .await?;
    output = verified;
    result?;
    checkpoint(ctx, &output, true).await?;
    ctx.record.status = TaskStatus::Finalizing;
    persist(ctx)?;
    if ctx.cancel.is_cancelled() {
        return Err(cancelled());
    }

    // Keep the output ancestors pinned until the move completes. Win32 rename needs the part handle closed.
    let Output { file, _folders, .. } = output;
    drop(file);
    if ctx.record.conflict_policy == ConflictPolicy::Overwrite {
        check_overwrite_target(&ctx.record.output_path())?;
    }
    let final_name = commit_final_file_with_retry(
        Some(ctx.record.partial_path.clone()),
        ctx.record.output_folder.clone(),
        ctx.record.name.clone(),
        ctx.record.conflict_policy,
    )
    .await?;
    ctx.files
        .mark_owned(ctx.record.output_folder.join(&final_name));
    ctx.record.name = final_name;
    ctx.record.output_owned = true;
    ctx.record.status = TaskStatus::Completed;
    ctx.record.received_bytes = entry.size;
    ctx.record.completed_at = Some(now_unix_secs());
    let _ = persist(ctx);
    let _ = fs::remove_file(&ctx.record.progress_path);
    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });
    Ok(())
}

async fn transfer(
    ctx: &mut TaskRunContext,
    archive: &Archive,
    mut output: Output,
    mut offset: u64,
    end: u64,
) -> (Result<Output, TaskError>, Result<(), TaskError>) {
    let mut last_save = Instant::now();
    let mut last_progress = last_save;
    let mut persisted = output.resume;
    let mut reported = persisted;
    while offset < end {
        let bytes = (end - offset).min(PAYLOAD_CHUNK as u64) as usize;
        let payload = match archive.read(offset, bytes).await {
            Ok(payload) => payload,
            Err(err) => return (Ok(output), Err(err)),
        };
        match blocking(move || {
            let result = output.push(&payload);
            (output, result)
        })
        .await
        {
            Ok((next, Ok(()))) => output = next,
            Ok((next, Err(err))) => return (Ok(next), Err(err)),
            Err(err) => return (Err(err), Ok(())),
        }
        offset += bytes as u64;
        let written = output.checkpoint_offset(false);
        if last_progress.elapsed() >= Duration::from_millis(200) || offset == end {
            let speed = ((written.saturating_sub(reported) as f64)
                / last_progress.elapsed().as_secs_f64().max(0.001)) as u64;
            ctx.record.received_bytes = written;
            let _ = ctx.events_tx.send(EngineEvent::Progress {
                task_id: ctx.record.task_id.clone(),
                generation: ctx.record.generation,
                received_bytes: written,
                speed_bps: speed,
                active_workers: 1,
                segments: segment_view(&ctx.record, true),
                active_route: ROUTE.into(),
            });
            last_progress = Instant::now();
            reported = written;
        }
        if written.saturating_sub(persisted) >= CHECKPOINT_BYTES
            || (written > persisted && last_save.elapsed() >= CHECKPOINT_INTERVAL)
        {
            if let Err(err) = checkpoint(ctx, &output, false).await {
                return (Ok(output), Err(err));
            }
            last_save = Instant::now();
            persisted = written;
        }
    }
    (Ok(output), Ok(()))
}

fn persist(ctx: &mut TaskRunContext) -> Result<(), TaskError> {
    ctx.record.updated_at = now_unix_secs();
    ctx.save_record(&ctx.record).map_err(|_| io_error())
}

async fn checkpoint(
    ctx: &mut TaskRunContext,
    output: &Output,
    ready: bool,
) -> Result<(), TaskError> {
    let total = output.total;
    let saved = output.checkpoint_offset(ready);
    let file = output.file.try_clone().map_err(|_| io_error())?;
    let path = ctx.record.progress_path.clone();
    let encoded = if total == 0 {
        Vec::new()
    } else {
        encode_ghd(&[SegmentState {
            start: 0,
            pos: saved,
            end: total,
        }])
    };
    blocking(move || {
        file.sync_data().map_err(|_| io_error())?;
        replace_checkpoint(&path, &encoded)
    })
    .await??;
    ctx.record.received_bytes = saved;
    ctx.record.checkpoint_generation = ctx.record.checkpoint_generation.saturating_add(1);
    persist(ctx)
}

fn segment_view(record: &TaskRecord, active: bool) -> Vec<SegmentView> {
    record
        .file_size
        .filter(|&size| size > 0)
        .map(|end| {
            vec![SegmentView {
                start: 0,
                pos: record.received_bytes.min(end),
                end,
                active,
            }]
        })
        .unwrap_or_default()
}

fn io_error() -> TaskError {
    TaskError::permanent("zip_disk", "无法安全读写 ZIP 条目的临时文件或进度", None)
}

fn crc_error() -> TaskError {
    TaskError::permanent("zip_crc", "ZIP 条目的 CRC 校验失败", None)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, TaskError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| io_error())
}

fn validate_paths(record: &TaskRecord) -> Result<(), TaskError> {
    let mut components = record.output_folder.components();
    if !matches!(components.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || components.next() != Some(Component::RootDir)
        || !components.all(|part| matches!(part, Component::Normal(name) if name.to_str().is_some_and(safe_component)))
        || !safe_component(&record.name)
    { return Err(unsafe_path()); }
    for (path, suffix) in [
        (&record.partial_path, "part"),
        (&record.progress_path, "ghd"),
    ] {
        if path.parent() != Some(record.output_folder.as_path())
            || !path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(safe_component)
            || path
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case(OsStr::new(&record.name)))
            || !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(suffix))
        {
            return Err(unsafe_path());
        }
    }
    Ok(())
}

fn pin_folders(folder: &Path) -> Result<Vec<File>, TaskError> {
    let dirs: Vec<_> = folder.ancestors().collect();
    let mut pinned = Vec::with_capacity(dirs.len());
    for dir in dirs.into_iter().rev() {
        if !dir.is_absolute() {
            continue;
        }
        // Pin each ancestor before opening the next one. Excluding FILE_SHARE_DELETE
        // prevents another process from replacing the directory with a junction.
        match fs::create_dir(dir) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
            Err(_) if dir.parent().is_none() => (), // Opening a drive root does not require creating it.
            Err(_) => return Err(io_error()),
        }
        let handle = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir)
            .map_err(|_| io_error())?;
        let attrs = handle_info(&handle)?.dwFileAttributes;
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 || attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(unsafe_path());
        }
        pinned.push(handle);
    }
    Ok(pinned)
}

fn handle_info(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION, TaskError> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io_error());
    }
    Ok(info)
}

fn regular_file(path: &Path, write: bool, create_new: bool) -> Result<Option<File>, TaskError> {
    let result = OpenOptions::new()
        .read(true)
        .write(write)
        .create_new(create_new)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path);
    let file = match result {
        Ok(file) => file,
        Err(err) if !create_new && err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(io_error()),
    };
    let info = handle_info(&file)?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0
        || info.nNumberOfLinks != 1
    {
        return Err(unsafe_path());
    }
    Ok(Some(file))
}

fn check_overwrite_target(path: &Path) -> Result<(), TaskError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 =>
        {
            Ok(())
        }
        Ok(_) => Err(unsafe_path()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(io_error()),
    }
}

fn replace_checkpoint(path: &Path, bytes: &[u8]) -> Result<(), TaskError> {
    drop(regular_file(path, false, false)?);
    let tmp = path.with_file_name(format!("{}.tmp", win32::generate_id("zip")));
    let result = (|| {
        let mut file = regular_file(&tmp, true, true)?.ok_or_else(io_error)?;
        file.write_all(bytes)
            .and_then(|()| file.sync_data())
            .map_err(|_| io_error())?;
        drop(file);
        win32::atomic_replace_file(&tmp, path).map_err(|_| io_error())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn saved_offset(record: &TaskRecord, total: u64) -> Result<Option<u64>, TaskError> {
    let Some(checkpoint) = regular_file(&record.progress_path, false, false)? else {
        return Ok(None);
    };
    let mut data = Vec::new();
    checkpoint
        .take((SegmentState::RECORD_BYTES + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|_| io_error())?;
    if total == 0 && data.is_empty() {
        return Ok(Some(0));
    }
    let states = decode_and_validate_ghd(&data, total, 1).map_err(|_| changed())?;
    let [state] = states.as_slice() else {
        return Err(changed());
    };
    Ok(Some(state.pos))
}

fn prepare(
    record: &TaskRecord,
    entry: &Entry,
    url: &str,
    validator: &EntityValidator,
    cancel: CancellationToken,
) -> Result<(Output, bool), TaskError> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let folders = pin_folders(&record.output_folder)?;
    let existing = regular_file(&record.partial_path, true, false)?;
    let len = existing
        .as_ref()
        .map(|file| file.metadata().map(|m| m.len()).map_err(|_| io_error()))
        .transpose()?
        .unwrap_or(0);
    let saved = saved_offset(record, entry.size)?;
    let resume = saved.unwrap_or(0);
    if len > entry.size
        || resume > len
        || (len != 0 && saved.is_none())
        || (resume != 0
            && (record.file_size != Some(entry.size)
                || record.resolved_url.as_deref() != Some(url)
                || &record.validator != validator))
    {
        return Err(changed());
    }
    let file = match existing {
        Some(file) => file,
        None => regular_file(&record.partial_path, true, true)?.ok_or_else(io_error)?,
    };
    if len > resume {
        file.set_len(resume).map_err(|_| io_error())?;
    }
    let ready = entry.size > 0 && resume == entry.size;
    let seek_store = entry.method == Method::Store && validator.strong_etag.is_some();
    let mut output = Output::new(file, folders, entry, resume, cancel);
    if resume > 0 && (ready || seek_store) {
        output.hash_saved_prefix()?;
    }
    if ready {
        output.finished = true;
    }
    Ok((output, ready))
}

struct Output {
    file: File,
    _folders: Vec<File>,
    decoder: Option<Decompress>,
    crc: crc32fast::Hasher,
    sha: Sha256,
    total: u64,
    resume: u64,
    position: u64,
    finished: bool,
    cancel: CancellationToken,
    #[cfg(test)]
    writes: Option<crate::engine::WriteAudit>,
}

impl Output {
    fn new(
        file: File,
        folders: Vec<File>,
        entry: &Entry,
        resume: u64,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            file,
            _folders: folders,
            decoder: (entry.method == Method::Deflate).then(|| Decompress::new(false)),
            crc: crc32fast::Hasher::new(),
            sha: Sha256::new(),
            total: entry.size,
            resume,
            position: 0,
            finished: false,
            cancel,
            #[cfg(test)]
            writes: None,
        }
    }

    fn input_offset(&self) -> u64 {
        if self.decoder.is_some() {
            0
        } else {
            self.position
        }
    }

    fn checkpoint_offset(&self, ready: bool) -> u64 {
        if ready {
            self.total
        } else {
            self.resume
                .max(self.position)
                .min(self.total.saturating_sub(1))
        }
    }

    fn hash_saved_prefix(&mut self) -> Result<(), TaskError> {
        self.file.seek(SeekFrom::Start(0)).map_err(|_| io_error())?;
        let mut scratch = [0u8; BUFFER];
        while self.position < self.resume {
            if self.cancel.is_cancelled() {
                return Err(cancelled());
            }
            let size = (self.resume - self.position).min(BUFFER as u64) as usize;
            self.file
                .read_exact(&mut scratch[..size])
                .map_err(|_| changed())?;
            self.crc.update(&scratch[..size]);
            self.sha.update(&scratch[..size]);
            self.position += size as u64;
        }
        Ok(())
    }

    fn consume(&mut self, data: &[u8]) -> Result<(), TaskError> {
        if data.is_empty() {
            return Ok(());
        }
        if self.cancel.is_cancelled() {
            return Err(cancelled());
        }
        let end = self
            .position
            .checked_add(data.len() as u64)
            .filter(|&end| end <= self.total)
            .ok_or_else(invalid)?;
        self.file
            .seek(SeekFrom::Start(self.position))
            .map_err(|_| io_error())?;
        let prefix = self
            .resume
            .saturating_sub(self.position)
            .min(data.len() as u64) as usize;
        if prefix != 0 {
            let mut scratch = [0u8; BUFFER];
            self.file
                .read_exact(&mut scratch[..prefix])
                .map_err(|_| changed())?;
            if scratch[..prefix] != data[..prefix] {
                return Err(changed());
            }
        }
        if prefix < data.len() {
            self.file
                .write_all(&data[prefix..])
                .map_err(|_| io_error())?;
            #[cfg(test)]
            if let Some(writes) = &self.writes {
                writes
                    .lock()
                    .unwrap()
                    .push((self.position + prefix as u64, end));
            }
        }
        self.crc.update(data);
        self.sha.update(data);
        self.position = end;
        Ok(())
    }

    fn push(&mut self, mut data: &[u8]) -> Result<(), TaskError> {
        if self.decoder.is_none() {
            for chunk in data.chunks(BUFFER) {
                self.consume(chunk)?;
            }
            return Ok(());
        }
        let mut buffer = [0u8; BUFFER];
        while !data.is_empty() {
            if self.finished {
                return Err(invalid());
            }
            if self.cancel.is_cancelled() {
                return Err(cancelled());
            }
            let (input, bytes) = self.inflate(data, &mut buffer, FlushDecompress::None)?;
            if input == 0 && bytes == 0 {
                return Err(invalid());
            }
            self.consume(&buffer[..bytes])?;
            data = &data[input..];
        }
        Ok(())
    }

    fn inflate(
        &mut self,
        data: &[u8],
        buffer: &mut [u8],
        flush: FlushDecompress,
    ) -> Result<(usize, usize), TaskError> {
        let decoder = self.decoder.as_mut().ok_or_else(invalid)?;
        let before = (decoder.total_in(), decoder.total_out());
        let status = decoder
            .decompress(data, buffer, flush)
            .map_err(|_| invalid())?;
        self.finished = status == Status::StreamEnd;
        Ok((
            (decoder.total_in() - before.0) as usize,
            (decoder.total_out() - before.1) as usize,
        ))
    }

    fn verify(&mut self, entry: &Entry, expected_sha: Option<&str>) -> Result<(), TaskError> {
        if self.cancel.is_cancelled() {
            return Err(cancelled());
        }
        if self.decoder.is_some() && !self.finished {
            let mut buffer = [0u8; BUFFER];
            while !self.finished {
                let (_, bytes) = self.inflate(&[], &mut buffer, FlushDecompress::Finish)?;
                if !self.finished && bytes == 0 {
                    return Err(invalid());
                }
                self.consume(&buffer[..bytes])?;
            }
        }
        if self.position != entry.size {
            return Err(invalid());
        }
        if self.crc.clone().finalize() != entry.crc {
            return Err(crc_error());
        }
        if expected_sha.is_some_and(|expected| {
            !format!("{:x}", self.sha.clone().finalize()).eq_ignore_ascii_case(expected.trim())
        }) {
            return Err(TaskError::permanent(
                "zip_sha256",
                "ZIP 条目的 SHA-256 校验失败",
                None,
            ));
        }
        Ok(())
    }
}
