use crate::http::{
    ContentRange, CredentialPolicy, HttpClients, HttpProbe, classify_http_status, classify_reqwest_error,
    header_str, is_identity_encoding, parse_content_range, parse_retry_after, probe_http_resource,
    send_with_redirects,
};
use crate::providers::{DownloadCandidate, plan_download};
use crate::scheduler::{Adaptive, ConnectionPool};
use crate::storage::{Storage, atomic_write_bytes, now_unix_secs};
use crate::win32;
use bytes::{Bytes, BytesMut};
use ghostdl_core::config::{AppConfig, ConflictPolicy};
use ghostdl_core::filename::unique_filename;
use ghostdl_core::segment::{
    SegmentState, decode_and_validate_ghd, encode_ghd, initial_segments, total_completed_bytes,
};
use ghostdl_core::task::{
    EntityValidator, ProbeResult, SegmentView, TaskError, TaskId, TaskRecord, TaskStatus,
};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const LEASE_CHUNK_BYTES: usize = 64 * 1024;
const WRITE_BATCH_BYTES: usize = 1024 * 1024;
const WRITE_BATCH_WINDOW: Duration = Duration::from_millis(50);
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);
const CHECKPOINT_BYTES_THRESHOLD: u64 = 16 * 1024 * 1024;
const FIRST_WAVE: usize = 4;
const EXPANSION_DELAY: Duration = Duration::from_millis(50);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(200);
const MAX_GHD_SEGMENTS: usize = 512;
const MAX_WORKER_RETRIES: u32 = 5;

/// Shared daemon-wide token-bucket rate limiter with FIFO wakeup.
pub struct GlobalLimiter {
    inner: Mutex<BucketState>,
    notify: Notify,
}

struct BucketState {
    rate_bps: Option<u64>,
    capacity: u64,
    available: f64,
    last_refill: Instant,
    waiters: VecDeque<u64>,
    next_waiter_id: u64,
}

impl GlobalLimiter {
    pub fn new(rate_bps: Option<u64>) -> Self {
        let rate = rate_bps.filter(|&r| r > 0);
        let cap = bucket_capacity(rate.unwrap_or(0));
        Self {
            inner: Mutex::new(BucketState {
                rate_bps: rate,
                capacity: cap,
                available: cap as f64,
                last_refill: Instant::now(),
                waiters: VecDeque::new(),
                next_waiter_id: 1,
            }),
            notify: Notify::new(),
        }
    }

    pub fn set_rate(&self, rate_bps: Option<u64>) {
        let rate = rate_bps.filter(|&r| r > 0);
        let mut st = self.inner.lock().unwrap();
        st.rate_bps = rate;
        st.capacity = bucket_capacity(rate.unwrap_or(0));
        st.available = st.available.min(st.capacity as f64);
        st.last_refill = Instant::now();
        drop(st);
        self.notify.notify_waiters();
    }

    pub(crate) fn rate_bps(&self)->Option<u64>{
        self.inner.lock().unwrap().rate_bps
    }

    pub fn is_limited(&self) -> bool {
        self.inner.lock().unwrap().rate_bps.is_some()
    }

    pub async fn acquire(&self, wanted: usize, cancel: &CancellationToken) -> Option<usize> {
        if wanted == 0 {
            return Some(0);
        }

        // Fast bypass when unlimited.
        {
            let st = self.inner.lock().unwrap();
            if st.rate_bps.is_none() {
                return Some(wanted);
            }
        }

        let waiter_id = {
            let mut st = self.inner.lock().unwrap();
            if st.rate_bps.is_none() {
                return Some(wanted);
            }
            let id = st.next_waiter_id;
            st.next_waiter_id = st.next_waiter_id.wrapping_add(1);
            st.waiters.push_back(id);
            id
        };

        struct WaiterCleanup<'a> {
            limiter: &'a GlobalLimiter,
            id: u64,
            done: bool,
        }
        impl Drop for WaiterCleanup<'_> {
            fn drop(&mut self) {
                if !self.done {
                    let mut st = self.limiter.inner.lock().unwrap();
                    if let Some(pos) = st.waiters.iter().position(|&w| w == self.id) {
                        st.waiters.remove(pos);
                    }
                    drop(st);
                    self.limiter.notify.notify_waiters();
                }
            }
        }

        let mut guard = WaiterCleanup {
            limiter: self,
            id: waiter_id,
            done: false,
        };

        loop {
            if cancel.is_cancelled() {
                return None;
            }

            let notified = self.notify.notified();
            let sleep_dur = {
                let mut st = self.inner.lock().unwrap();
                let Some(rate) = st.rate_bps else {
                    if let Some(pos) = st.waiters.iter().position(|&w| w == waiter_id) {
                        st.waiters.remove(pos);
                    }
                    guard.done = true;
                    drop(st);
                    self.notify.notify_waiters();
                    return Some(wanted);
                };

                let now = Instant::now();
                let elapsed = now.saturating_duration_since(st.last_refill).as_secs_f64();
                if elapsed > 0.0 {
                    st.available = (st.available + elapsed * rate as f64).min(st.capacity as f64);
                    st.last_refill = now;
                }

                let is_head = st.waiters.front().copied() == Some(waiter_id);
                if is_head {
                    let grant_cap = (wanted as u64).min(st.capacity).max(1) as f64;
                    if st.available >= grant_cap {
                        st.available -= grant_cap;
                        st.waiters.pop_front();
                        guard.done = true;
                        drop(st);
                        self.notify.notify_waiters();
                        return Some(grant_cap as usize);
                    }
                    let deficit = (grant_cap - st.available).max(1.0);
                    let secs = (deficit / rate as f64).clamp(0.002, 0.25);
                    Some(Duration::from_secs_f64(secs))
                } else {
                    None
                }
            };

            match sleep_dur {
                Some(dur) => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return None,
                        _ = notified => {}
                        _ = tokio::time::sleep(dur) => {}
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return None,
                        _ = notified => {}
                    }
                }
            }
        }
    }

    /// Charge exactly the bytes we hand to the writer. HTTP frames are not
    /// bounded by LEASE_CHUNK_BYTES and a low-rate bucket can be much smaller.
    async fn receive(
        &self,
        response: &mut reqwest::Response,
        pending: &mut Bytes,
        cancel: &CancellationToken,
    ) -> Result<BodyRead, reqwest::Error> {
        if cancel.is_cancelled() {
            return Ok(BodyRead::Cancelled);
        }
        while pending.is_empty() {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(BodyRead::Cancelled),
                chunk = response.chunk() => chunk?,
            };
            let Some(data) = next else {
                return Ok(BodyRead::Eof);
            };
            *pending = data;
        }
        let wanted = pending.len().min(LEASE_CHUNK_BYTES);
        let Some(count) = self.acquire(wanted, cancel).await else {
            return Ok(BodyRead::Cancelled);
        };
        Ok(BodyRead::Data(pending.split_to(count)))
    }

    async fn receive_until(
        &self,
        response: &mut reqwest::Response,
        pending: &mut Bytes,
        cancel: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<BodyRead, reqwest::Error> {
        if !pending.is_empty() && !self.is_limited() {
            // Already buffered and ready to deliver. No timer allocation on this path.
            if cancel.is_cancelled() {
                return Ok(BodyRead::Cancelled);
            }
            return Ok(BodyRead::Data(pending.split_to(pending.len().min(LEASE_CHUNK_BYTES))));
        }
        let receive = self.receive(response, pending, cancel);
        let Some(deadline) = deadline else {
            return receive.await;
        };
        // Pending bytes stay with the worker. Dropping an unserved limiter
        // waiter removes it from the FIFO without charging its token budget.
        tokio::time::timeout_at(deadline.into(), receive)
            .await
            .unwrap_or(Ok(BodyRead::Flush))
    }
}

enum BodyRead {
    Data(Bytes),
    Flush,
    Eof,
    Cancelled,
}

fn bucket_capacity(rate_bps: u64) -> u64 {
    (rate_bps / 4).clamp(4 * 1024, 1024 * 1024)
}

// Keep the limiter's granularity and commit the first block promptly. Fast
// responses can then amortize the worker round trip and blocking disk writes.
fn batch_ready(len: usize, first: bool, started: Instant) -> bool {
    len >= WRITE_BATCH_BYTES
        || (len >= LEASE_CHUNK_BYTES && (first || started.elapsed() >= WRITE_BATCH_WINDOW))
}

fn flush_deadline(buffered: usize, remaining: u64, started: Instant) -> Option<Instant> {
    // Never publish the final block of a known-length response before clean EOF.
    (buffered > 0 && (buffered as u64) < remaining).then_some(started + WRITE_BATCH_WINDOW)
}

struct OutputFile {
    file: File,
    needs_sync: bool,
}

/// Every worker writes directly into the final directory's one .part file.
/// Queue on the async side *before* taking a blocking-pool thread. An idle
/// transfer or a task waiting for quota must not strand a blocking thread
/// needed to open files, checkpoint progress, or complete other downloads.
struct DiskWriter {
    file: Arc<tokio::sync::Mutex<OutputFile>>,
    #[cfg(test)]
    writes: Option<WriteAudit>,
}

#[cfg(test)]
pub(crate) type WriteAudit = Arc<Mutex<Vec<(u64, u64)>>>;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static AUDIT_WRITES: WriteAudit;
}

impl DiskWriter {
    async fn open(
        path: PathBuf,
        preallocate_size: Option<u64>,
        sparse: bool,
        start_fresh: bool,
    ) -> Result<Self, TaskError> {
        let output = tokio::task::spawn_blocking(move || -> io::Result<OutputFile> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(start_fresh)
                .truncate(start_fresh)
                .open(&path)?;
            let mut needs_sync = start_fresh;
            if let Some(total) = preallocate_size {
                // Mark the fresh file sparse *before* extending it. NTFS then
                // allocates ranges when payload arrives, without a zero-fill pass.
                if start_fresh && sparse {
                    let _ = win32::set_sparse_file(&file);
                }
                if file.metadata()?.len() != total {
                    file.set_len(total)?;
                    needs_sync = true;
                }
            }
            Ok(OutputFile { file, needs_sync })
        })
        .await
        .map_err(|e| TaskError::permanent("disk_open_panic", format!("打开文件线程失败: {e}"), None))?
        .map_err(|e| TaskError::permanent("disk_open_error", format!("无法创建临时文件: {e}"), None))?;
        Ok(Self {
            file: Arc::new(tokio::sync::Mutex::new(output)),
            #[cfg(test)]
            writes: AUDIT_WRITES.try_with(Arc::clone).ok(),
        })
    }

    async fn write_at(&self, offset: u64, data: Bytes) -> Result<(), TaskError> {
        let mut output = self.file.clone().lock_owned().await;
        #[cfg(test)]
        let len = data.len() as u64;
        tokio::task::spawn_blocking(move || {
            output.needs_sync = true;
            write_all_at(&output.file, offset, &data)
        })
            .await
            .map_err(|e| TaskError::permanent("disk_write_panic", format!("磁盘写入已中断: {e}"), None))?
            .map_err(|e| TaskError::permanent("disk_write_error", format!("写入磁盘失败: {e}"), None))?;
        #[cfg(test)]
        if let Some(writes) = &self.writes {
            writes.lock().unwrap().push((offset, offset + len));
        }
        Ok(())
    }

    // A fallback stream replays saved spans. Check them read-only even
    // if the current response has an ETag that the old checkpoint lacked.
    async fn check_existing(&self, offset: u64, data: Bytes) -> Result<(), TaskError> {
        let output = self.file.clone().lock_owned().await;
        let matches = tokio::task::spawn_blocking(move || -> io::Result<bool> {
            use std::os::windows::fs::FileExt;
            let mut bytes = vec![0; data.len()];
            let mut pos = 0;
            while pos < bytes.len() {
                let n = output.file.seek_read(&mut bytes[pos..], offset + pos as u64)?;
                if n == 0 {
                    return Ok(false);
                }
                pos += n;
            }
            Ok(bytes.as_slice() == data.as_ref())
        })
        .await
        .map_err(|e| TaskError::permanent("disk_read_panic", format!("校验线程失败: {e}"), None))?
        .map_err(|e| TaskError::permanent("disk_read_error", format!("读取已下载的数据失败: {e}"), None))?;
        if !matches {
            return Err(TaskError::permanent(
                "saved_bytes_changed", "文件内容与已下载的部分不一致，请重新下载", None,
            ));
        }
        Ok(())
    }

    async fn sync_barrier(&self) -> Result<(), TaskError> {
        let mut output = self.file.clone().lock_owned().await;
        // Closing immediately after a checkpoint must not sync unchanged bytes again.
        if !output.needs_sync {
            return Ok(());
        }
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            output.file.sync_data()?;
            output.needs_sync = false;
            Ok(())
        })
            .await
            .map_err(|e| TaskError::permanent("disk_sync_panic", format!("磁盘同步已中断: {e}"), None))?
            .map_err(|e| TaskError::permanent("disk_sync_error", format!("同步磁盘失败: {e}"), None))
    }

    async fn close(self) -> Result<(), TaskError> {
        self.sync_barrier().await
    }
}

fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                offset = offset
                    .checked_add(n as u64)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
                data = &data[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub enum EngineEvent {
    Probed {
        task_id: TaskId,
        generation: u64,
        record: TaskRecord,
    },
    Progress {
        task_id: TaskId,
        generation: u64,
        received_bytes: u64,
        speed_bps: u64,
        active_workers: u16,
        segments: Vec<SegmentView>,
        active_route: String,
    },
    Paused {
        task_id: TaskId,
        generation: u64,
        record: TaskRecord,
        segments: Vec<SegmentView>,
    },
    Completed {
        task_id: TaskId,
        generation: u64,
        record: TaskRecord,
    },
    Failed {
        task_id: TaskId,
        generation: u64,
        record: TaskRecord,
    },
    RedownloadReady {
        task_id: TaskId,
        generation: u64,
    },
}

/// A coordinator can remove a task before its last checkpoint is flushed.
/// Serialize retirement and record publication for this transfer only. Keep
/// the actual committed path, including any late conflict rename, for Cancel.
#[derive(Clone, Default)]
pub struct TransferFiles(Arc<Mutex<Publication>>);

#[derive(Default)]
struct Publication {
    // FTP never includes passwords in events. Hold the login here so that
    // a checkpoint can atomically replace the protected task after a crash.
    ftp_login: Option<ghostdl_core::task::FtpLogin>,
    category_change:Option<Option<String>>,
    retired: bool,
    output: Option<(PathBuf,String)>,
}

impl TransferFiles {
    pub fn save_category(&self, storage: &Storage, id: &str, category: Option<String>) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        if state.retired { return Err("任务已移除".into()); }
        // The coordinator snapshot may predate a durable rename journal.
        // Merge only this field under the same lock as save_record.
        storage.update_category(id, category.clone())?;
        state.category_change = Some(category);
        Ok(())
    }
    pub fn category_override(&self)->Option<Option<String>>{
        self.0.lock().unwrap().category_change.clone()
    }
    pub fn remember_login(&self, login:Option<ghostdl_core::task::FtpLogin>) {
        self.0.lock().unwrap().ftp_login=login;
    }
    pub fn retire(&self) {
        self.0.lock().unwrap().retired = true;
    }

    pub fn mark_owned(&self, path: PathBuf) {
        let stamp=crate::outputs::identity(&path);
        self.restore_output(path,stamp);
    }
    pub fn restore_output(&self,path:PathBuf,stamp:Option<String>){
        self.0.lock().unwrap().output=stamp.map(|s|(path,s));
    }
    pub fn identity(&self)->Option<String>{
        self.0.lock().unwrap().output.as_ref().map(|(_,id)|id.clone())
    }

    pub fn take_output(&self) -> Option<(PathBuf,String)> {
        self.0.lock().unwrap().output.take()
    }
}

pub struct TaskRunContext {
    pub record: TaskRecord,
    pub files: TransferFiles,
    pub config: AppConfig,
    pub clients: HttpClients,
    pub hf_token: Option<String>,
    pub storage: Storage,
    pub limiter: Arc<GlobalLimiter>,
    pub worker_budget: Arc<ConnectionPool>,
    pub cancel: CancellationToken,
    pub events_tx: mpsc::UnboundedSender<EngineEvent>,
}

impl TaskRunContext {
    pub(crate) fn save_record(&self, record: &TaskRecord) -> Result<(), String> {
        let state = self.files.0.lock().unwrap();
        if state.retired {
            return Ok(());
        }
        if state.ftp_login.is_some() || state.category_change.is_some() || (record.output_owned&&state.output.is_some()) {
            let mut protected=record.clone();
            if record.output_owned{protected.options.output_identity=state.output.as_ref().map(|(_,id)|id.clone());}
            if let Some(login)=&state.ftp_login{protected.options.ftp_login=Some(login.clone());}
            if let Some(id)=&state.category_change{protected.options.category_id=id.clone();}
            return self.storage.save_task(&protected)
        }
        self.storage.save_task(record)
    }
}

#[cfg(test)]
pub async fn run_download_task(ctx: TaskRunContext) {
    run_download_with_probe(ctx, None).await
}

pub async fn run_download_with_probe(mut ctx: TaskRunContext, first: Option<HttpProbe>) {
    use ghostdl_core::task::ProviderKind;
    match ctx.record.provider{
        ProviderKind::Ftp=>return crate::ftp_engine::run(ctx).await,
        ProviderKind::Zip=>return crate::zip_pack::run(ctx).await,
        ProviderKind::Media | ProviderKind::Torrent | ProviderKind::Ed2k=>{
            // Only runtimes::run_verified may dispatch executable-backed providers.
            fail_task(&ctx,TaskError::permanent("tool_not_verified","工具缺失或无法验证其文件",None));
            return;
        }
        _=>{}
    }
    let task_id = ctx.record.task_id.clone();
    let generation = ctx.record.generation;

    if ctx.cancel.is_cancelled() {
        ctx.record.status = TaskStatus::Paused;
        ctx.record.updated_at = now_unix_secs();
        let _ = ctx.save_record(&ctx.record);
        let _ = ctx.events_tx.send(EngineEvent::Paused {
            task_id,
            generation,
            record: ctx.record,
            segments: Vec::new(),
        });
        return;
    }

    // Plan download route(s) via provider packs.
    let plan = match tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            ctx.record.status = TaskStatus::Paused;
            ctx.record.updated_at = now_unix_secs();
            let _ = ctx.save_record(&ctx.record);
            let _ = ctx.events_tx.send(EngineEvent::Paused {
                task_id,
                generation,
                record: ctx.record,
                segments: Vec::new(),
            });
            return;
        }
        res = plan_download(
            &ctx.clients,
            &ctx.record.source_url,
            &ctx.record.headers,
            &ctx.config,
            ctx.hf_token.as_deref(),
            ctx.record.pinned_revision.as_deref(),
        ) => res
    } {
        Ok(p) => p,
        Err(err) => {
            fail_task(&ctx, err);
            return;
        }
    };

    ctx.record.provider = plan.provider;

    let mut cand_idx = 0usize;
    let mut preflight = first.filter(|probe| {
        plan.provider == ProviderKind::Direct && plan.configured_headers().is_none()
            && plan.candidates.first().is_some_and(|c| !c.is_mirror && c.url == probe.info.final_url)
    });
    let mut last_err: Option<TaskError> = None;

    while cand_idx < plan.candidates.len() {
        if ctx.cancel.is_cancelled() {
            ctx.record.status = TaskStatus::Paused;
            ctx.record.updated_at = now_unix_secs();
            let _ = ctx.save_record(&ctx.record);
            let _ = ctx.events_tx.send(EngineEvent::Paused {
                task_id,
                generation,
                record: ctx.record,
                segments: Vec::new(),
            });
            return;
        }

        let cand = plan.candidates[cand_idx].clone();
        let client = if cand.is_mirror {
            ctx.clients.client_for_mirror().clone()
        } else {
            ctx.clients.client_for_direct().clone()
        };

        let explicit_name = ctx
            .record
            .has_explicit_name
            .then_some(ctx.record.name.as_str());
        let from_launcher = preflight.is_some() && cand_idx == 0;
        let probe_res = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                ctx.record.status = TaskStatus::Paused;
                ctx.record.updated_at = now_unix_secs();
                let _ = ctx.save_record(&ctx.record);
                let _ = ctx.events_tx.send(EngineEvent::Paused {
                    task_id,
                    generation,
                    record: ctx.record,
                    segments: Vec::new(),
                });
                return;
            }
            r = async {
                if let Some(result)=preflight.take() {return Ok(result);}
                crate::providers::probe_route(&cand,probe_http_resource(
                &client,
                &cand.url,
                &ctx.record.source_url,
                plan.configured_headers().unwrap_or(&ctx.record.headers),
                &cand.policy,
                explicit_name,
                &ctx.record.task_id,
                plan.provider,
                &cand.route_label,
                )).await
            } => r
        };

        let HttpProbe { info: mut probe, full_response } = match probe_res {
            Ok(p) => p,
            Err(err) => {
                if !cand.is_mirror && !err.retryable {
                    fail_task(&ctx, err);
                    return;
                }
                last_err = Some(err);
                cand_idx += 1;
                continue;
            }
        };

        if probe.file_size.is_none() {
            probe.file_size = plan.hint_size;
        }
        probe.pinned_revision = plan.pinned_revision.clone();
        probe.expected_sha256 = plan.expected_sha256.clone();

        // Check whether existing .ghd progress can be resumed safely.
        let resumed_segments = try_load_resumable_segments(&ctx.record, &probe);
        if ctx.record.options.verify_existing && resumed_segments.is_none(){
            fail_task(&ctx,TaskError::permanent("edited_source_mismatch",
                "无法用新链接验证旧进度，已保留下载数据。请恢复原链接或手动重新下载。",None));
            return;
        }
        if cand_idx!=0 && resumed_segments.is_none() && ctx.record.received_bytes>0 && ctx.record.partial_path.exists() {
            fail_task(&ctx,TaskError::retryable("source_changed","备用源与已下载内容不匹配，已保留原文件与进度。请检查下载来源后重试。",None));
            return;
        }
        // Equal lengths alone cannot establish identity across restarts.
        // Without an earlier validator or an end-to-end digest, compare the
        // saved bytes while streaming and only write the missing intervals.
        let verify_prefixes = resumed_segments.as_ref().is_some_and(|segments| {
            segments.iter().any(|s| s.completed() > 0)
                && (ctx.record.options.verify_existing ||
                (ctx.record.validator.strong_etag.is_none()
                && ctx.record.validator.last_modified.is_none()
                && ctx.record.expected_sha256.is_none()
                && probe.expected_sha256.is_none()))
        });

        // Apply probed metadata and enforce conflict policy before writing any output.
        let desired_name = if !ctx.record.has_explicit_name && !probe.filename.is_empty() {
            probe.filename.clone()
        } else {
            ctx.record.name.clone()
        };
        // A Content-Disposition filename can become available only now. Route
        // before creating the target, and never relocate a partial download.
        if ctx.config.categories.enabled && ctx.record.options.auto_directory
            && !ctx.record.has_explicit_name && !ctx.record.output_owned && resumed_segments.is_none()
            && !ctx.record.partial_path.exists() && !ctx.record.progress_path.exists(){
            if ctx.record.options.category_id.is_none()
                && ctx.files.category_override().is_none()
                && let Some(matched) = ctx.config.categories.match_extension(&desired_name)
            {
                ctx.record.options.category_id = Some(matched.category_id.clone());
            }
            let folder=ctx.config.categories.output(&ctx.config.download_folder, &desired_name);
            if folder!=ctx.record.output_folder{
                if !folder.is_absolute() || std::fs::create_dir_all(&folder).is_err(){
                    fail_task(&ctx, TaskError::permanent("invalid_folder","无法创建分类目录",None));return;
                }
                ctx.record.partial_path=folder.join(format!("{}.{}.ghostdl.part",&desired_name,&ctx.record.task_id));
                ctx.record.progress_path=folder.join(format!("{}.{}.ghostdl.ghd",&desired_name,&ctx.record.task_id));
                ctx.record.output_folder=folder;
            }
        }
        let resolved_name = if resumed_segments.is_none()
            && !ctx.record.output_owned
            && ctx.record.output_folder.join(&desired_name).exists()
        {
            match ctx.record.conflict_policy {
                ConflictPolicy::Rename => unique_filename(&ctx.record.output_folder, &desired_name),
                ConflictPolicy::Overwrite => desired_name,
                ConflictPolicy::Skip => {
                    fail_task(
                        &ctx,
                        TaskError::permanent(
                            "file_exists",
                            format!("目标文件已存在: {desired_name}"),
                            None,
                        ),
                    );
                    return;
                }
                ConflictPolicy::Ask => {
                    fail_task(
                        &ctx,
                        TaskError::permanent(
                            "file_conflict",
                            format!("目标目录已存在同名文件: {desired_name}"),
                            None,
                        ),
                    );
                    return;
                }
            }
        } else {
            desired_name
        };
        if resumed_segments.is_none() {
            // Discard stale offsets before publishing new validators. A crash
            // between those operations must not relabel an old checkpoint.
            if let Err(err) = std::fs::remove_file(&ctx.record.progress_path)
                && err.kind() != io::ErrorKind::NotFound
            {
                fail_task(&ctx, TaskError::permanent(
                    "ckpt_reset", format!("清除失效的下载进度失败: {err}"), None,
                ));
                return;
            }
        }
        if let Some(rev) = &plan.pinned_revision {
            ctx.record.pinned_revision = Some(rev.clone());
        }
        if let Some(sha) = ctx.record.options.sha256.as_ref().or(plan.expected_sha256.as_ref()) {
            ctx.record.expected_sha256 = Some(sha.clone());
        }
        ctx.record.name = resolved_name;
        ctx.record.resolved_url = Some(probe.final_url.clone());
        ctx.record.active_route = cand.route_label.clone();
        ctx.record.supports_range = probe.supports_range && !verify_prefixes;
        ctx.record.file_size = probe.file_size;
        if !verify_prefixes {
            ctx.record.options.verify_existing=false;
            // A pause before comparison is complete must not bless old bytes
            // with an identity learned only from today's probe.
            ctx.record.validator = EntityValidator {
                strong_etag: probe.strong_etag.clone(),
                last_modified: probe.last_modified.clone(),
            };
        }
        if resumed_segments.is_none() {
            ctx.record.received_bytes = 0;
        } else if let Some(ref segs) = resumed_segments {
            ctx.record.received_bytes = total_completed_bytes(segs);
        }
        ctx.record.status = TaskStatus::Running;
        ctx.record.last_error = None;
        ctx.record.updated_at = now_unix_secs();
        if let Err(error) = persist_transfer(&ctx) {
            fail_task(&ctx, error);
            return;
        }

        let _ = ctx.events_tx.send(EngineEvent::Probed {
            task_id: task_id.clone(),
            generation,
            record: ctx.record.clone(),
        });

        let outcome = if probe.file_size == Some(0) {
            // Even an empty download needs the same recoverable rename as a
            // non-empty one. Never create or truncate the final path in place.
            match DiskWriter::open(ctx.record.partial_path.clone(), Some(0), false, true).await {
                Ok(writer) => finish_transfer(&mut ctx, Arc::new(writer), 0).await,
                Err(error) => TransferOutcome::Failed(error),
            }
        } else if ctx.record.supports_range && probe.file_size.is_some() {
            run_ranged_transfer(
                &mut ctx,
                &client,
                &cand,
                &probe,
                resumed_segments,
                plan.candidates.get(cand_idx+1),
                plan.configured_headers(),
            )
            .await
        } else {
            let reuse = full_response.is_some() && resumed_segments.is_none();
            let result = run_sequential_transfer(
                &mut ctx,
                &client,
                &cand,
                &probe,
                resumed_segments,
                plan.configured_headers(),
                full_response,
            )
            .await;
            // Some origins abort the body of a ranged request even though
            // they replied 200. Try one ordinary GET only if nothing was
            // written. Keep the length and validator from the original probe.
            if reuse && ctx.record.received_bytes == 0 && !ctx.cancel.is_cancelled()
                && let TransferOutcome::Failed(error) = &result
                && matches!(error.code.as_str(), "network_error" | "http_error" | "timeout" | "truncated_body")
            {
                run_sequential_transfer(
                    &mut ctx, &client, &cand, &probe, None, plan.configured_headers(), None,
                ).await
            } else {
                result
            }
        };

        match outcome {
            TransferOutcome::Completed => return,
            TransferOutcome::Switch(probe) => {
                preflight=Some(HttpProbe::from(*probe));
                cand_idx+=1;
                continue;
            }
            TransferOutcome::Paused(segs) => {
                ctx.record.status = TaskStatus::Paused;
                ctx.record.updated_at = now_unix_secs();
                let _ = ctx.save_record(&ctx.record);
                let _ = ctx.events_tx.send(EngineEvent::Paused {
                    task_id,
                    generation,
                    record: ctx.record,
                    segments: segs,
                });
                return;
            }
            TransferOutcome::Failed(err) => {
                // The CLI handoff is single-use. If If-Range saw a new object
                // before the first write, obtain a fresh plan once.
                if from_launcher && err.code == "stream_changed" && ctx.record.received_bytes == 0
                    && !ctx.record.progress_path.exists() && !ctx.cancel.is_cancelled()
                {
                    continue;
                }
                // A local publication failure must not redownload a verified body.
                if ctx.record.status != TaskStatus::Finalizing
                    && cand.is_mirror && cand_idx + 1 < plan.candidates.len()
                {
                    last_err = Some(err);
                    cand_idx += 1;
                    continue;
                }
                fail_task(&ctx, err);
                return;
            }
        }
    }

    fail_task(
        &ctx,
        last_err.unwrap_or_else(|| TaskError::retryable("all_routes_failed", "所有下载线路均失败", None)),
    );
}

fn try_load_resumable_segments(record: &TaskRecord, probe: &ProbeResult) -> Option<Vec<SegmentState>> {
    let total = probe.file_size?;
    if total == 0 {
        return None;
    }
    if record.file_size != Some(total) {
        return None;
    }
    if !record.partial_path.exists() || !record.progress_path.exists() {
        return None;
    }

    // Compare the *previous* object identity before persisting today's plan.
    // A digest mismatch must not be masked by an unchanged URL, date or ETag.
    let validator_ok = if let (Some(previous), Some(current)) =
        (&record.expected_sha256, &probe.expected_sha256)
    {
        previous.eq_ignore_ascii_case(current)
    } else if matches!(
        (&record.pinned_revision, &probe.pinned_revision),
        (Some(previous), Some(current)) if previous != current
    ) {
        false
    } else if let Some(old_etag) = &record.validator.strong_etag {
        probe.strong_etag.as_deref() == Some(old_etag.as_str())
    } else if let Some(old_lm) = &record.validator.last_modified {
        probe.last_modified.as_deref() == Some(old_lm.as_str())
    } else {
        true
    };
    if !validator_ok {
        return None;
    }

    let raw = std::fs::read(&record.progress_path).ok()?;
    let states = decode_and_validate_ghd(&raw, total, MAX_GHD_SEGMENTS).ok()?;
    let len = std::fs::metadata(&record.partial_path).ok()?.len();
    // Never resume holes that would be filled with zeros after a truncated
    // partial file was expanded back to its advertised size.
    if states.iter().any(|s| s.completed() > 0 && s.pos > len) {
        return None;
    }
    Some(states)
}

pub(crate) fn fail_task(ctx: &TaskRunContext, err: TaskError) {
    let mut rec = ctx.record.clone();
    rec.status = TaskStatus::Failed;
    rec.last_error = Some(err.clone());
    rec.updated_at = now_unix_secs();
    let _ = ctx.save_record(&rec);
    let _ = ctx.events_tx.send(EngineEvent::Failed {
        task_id: rec.task_id.clone(),
        generation: rec.generation,
        record: rec,
    });
}

fn bytes_per_second(bytes: u64, elapsed: Duration) -> u64 {
    if elapsed.is_zero() {
        return 0;
    }
    (bytes as f64 / elapsed.as_secs_f64()) as u64
}

enum TransferOutcome {
    Completed,
    Switch(Box<ProbeResult>),
    Paused(Vec<SegmentView>),
    Failed(TaskError),
}

struct SegmentSlot {
    id: u64,
    state: SegmentState,
    active_worker: Option<u64>,
    retire: Option<CancellationToken>,
    reserved_until: u64,
    speed_bps: u64,
}

impl SegmentSlot {
    fn to_view(&self) -> SegmentView {
        SegmentView {
            start: self.state.start,
            pos: self.state.pos,
            end: self.state.end,
            active: self.active_worker.is_some(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct WriteLease {
    segment_id: u64,
    worker_id: u64,
    start: u64,
    end: u64,
    final_chunk: bool,
}

impl WriteLease {
    fn len(self) -> usize {
        (self.end - self.start) as usize
    }
}

enum WorkerMsg {
    Reserve {
        segment_id: u64,
        worker_id: u64,
        wanted: usize,
        reply: oneshot::Sender<Option<WriteLease>>,
    },
    CurrentEnd {
        segment_id: u64,
        worker_id: u64,
        reply: oneshot::Sender<Option<u64>>,
    },
    Written {
        lease: WriteLease,
        elapsed_ms: u64,
    },
    Finished {
        segment_id: u64,
        worker_id: u64,
    },
    Unexpected200 {
        segment_id: u64,
        worker_id: u64,
    },
    RateLimited { worker_id: u64, wait: Duration },
    Failed {
        segment_id: u64,
        worker_id: u64,
        error: TaskError,
    },
}

struct WorkerLaunchArgs {
    segment_id: u64,
    worker_id: u64,
    start: u64,
    end: u64,
    total_size: u64,
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    policy: CredentialPolicy,
    if_range: Option<String>,
    writer: Arc<DiskWriter>,
    limiter: Arc<GlobalLimiter>,
    cancel: CancellationToken,
    tx: mpsc::UnboundedSender<WorkerMsg>,
}

/// The preferred mirror gets the entire start-up budget. A fallback uses
/// actual bytes that reached disk, never a parallel speed test on each URL.
#[derive(Default)]
struct SlowRoute {
    slow_secs:u8,
    tried:bool,
}
impl SlowRoute {
    fn sample(&mut self, rate:u64, limit:u64, remaining:u64, busy:bool)->bool {
        if self.tried || limit==0 {return false;}
        if !busy || rate>=limit || remaining<rate.saturating_mul(4).max(1_000_000) {
            self.slow_secs=0;
            return false;
        }
        self.slow_secs+=1;
        if self.slow_secs<4 {return false;}
        self.tried=true;
        true
    }
}

fn same_object(a:&ProbeResult,b:&ProbeResult)->bool{
    a.file_size.is_some() && a.file_size==b.file_size && b.supports_range &&
        ((a.strong_etag.is_some() && a.strong_etag==b.strong_etag) ||
            (a.expected_sha256.as_ref().is_some_and(|s|s.len()==64) && a.pinned_revision.is_some()))
}

#[test]
fn fallback_requires_sustained_slow_output_and_ignores_throttled_or_tail_samples(){
    let mut w=SlowRoute::default();
    for _ in 0..10 {assert!(!w.sample(42,1000,12_000_000,false));}
    for _ in 0..3 {assert!(!w.sample(42,1000,12_000_000,true));}
    assert!(!w.sample(1100,1000,12_000_000,true));
    assert!(!w.sample(42,1000,200_000,true));
    for _ in 0..3 {assert!(!w.sample(42,1000,12_000_000,true));}
    assert!(w.sample(42,1000,12_000_000,true));
    for _ in 0..10 {assert!(!w.sample(42,1000,12_000_000,true));}
}

async fn run_ranged_transfer(
    ctx: &mut TaskRunContext,
    client: &reqwest::Client,
    cand: &DownloadCandidate,
    probe: &ProbeResult,
    resumed_segments: Option<Vec<SegmentState>>,
    alternate:Option<&DownloadCandidate>,
    configured_headers: Option<&BTreeMap<String, String>>,
) -> TransferOutcome {
    let total_size = probe.file_size.unwrap();
    let min_seg_bytes = ctx.config.min_segment_bytes.max(1);
    let remaining = total_size.saturating_sub(ctx.record.received_bytes);
    let mut allocation = ctx.worker_budget.join(&probe.final_url);
    let mut plan = Adaptive::new(
        ctx.config.auto_speedup,
        ctx.record.requested_workers.max(1) as usize,
        ctx.config.max_workers as usize,
        (remaining / min_seg_bytes).max(1) as usize,
        allocation.hint,
    );

    let is_resume = resumed_segments.is_some();
    let writer = match DiskWriter::open(
        ctx.record.partial_path.clone(),
        Some(total_size),
        ctx.config.sparse_files,
        !is_resume,
    )
    .await
    {
        Ok(w) => Arc::new(w),
        Err(e) => return TransferOutcome::Failed(e),
    };

    let init_states = resumed_segments
        .unwrap_or_else(|| initial_segments(total_size, plan.target() as u16, min_seg_bytes));

    let mut next_seg_id: u64 = 1;
    let mut slots: Vec<SegmentSlot> = init_states
        .into_iter()
        .map(|s| {
            let id = next_seg_id;
            next_seg_id += 1;
            SegmentSlot {
                id,
                state: s,
                active_worker: None,
                retire: None,
                reserved_until: s.pos,
                speed_bps: 0,
            }
        })
        .collect();

    if slots.iter().all(|s| s.state.is_done()) {
        return finish_transfer(ctx, writer, total_size).await;
    }

    let if_range = probe
        .strong_etag
        .clone()
        .or_else(|| probe.last_modified.clone());

    let (wtx, mut wrx) = mpsc::unbounded_channel::<WorkerMsg>();
    let transfer_cancel = ctx.cancel.child_token();
    let mut next_worker_id: u64 = 1;
    let mut active_workers: usize = 0;
    let mut handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    let base_headers = configured_headers.unwrap_or(&ctx.record.headers).clone();
    let base_limiter = ctx.limiter.clone();
    let spawn_for_slot = |slot: &mut SegmentSlot,
                          next_worker_id: &mut u64,
                          active_workers: &mut usize,
                          handles: &mut Vec<tokio::task::JoinHandle<()>>| {
        let wid = *next_worker_id;
        *next_worker_id += 1;
        let cancel = transfer_cancel.child_token();
        slot.active_worker = Some(wid);
        slot.retire = Some(cancel.clone());
        slot.speed_bps = 0;
        slot.reserved_until = slot.state.pos;
        *active_workers += 1;

        let args = WorkerLaunchArgs {
            segment_id: slot.id,
            worker_id: wid,
            start: slot.state.pos,
            end: slot.state.end,
            total_size,
            client: client.clone(),
            url: probe.final_url.clone(),
            headers: base_headers.clone(),
            policy: cand.policy.clone(),
            if_range: if_range.clone(),
            writer: writer.clone(),
            limiter: base_limiter.clone(),
            cancel,
            tx: wtx.clone(),
        };
        handles.push(tokio::spawn(run_segment_worker(args)));
    };

    // A fresh plan has zero durable bytes until its first checkpoint.
    // Preallocation and splitting a range alone do not advance that map.

    let mut progress_tick = tokio::time::interval(PROGRESS_EMIT_INTERVAL);
    progress_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_sample = Instant::now();
    let mut sec_tick = tokio::time::interval_at(
        (last_sample + Duration::from_secs(1)).into(), Duration::from_secs(1),
    );
    sec_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut bytes_since_ckpt: u64 = 0;
    let mut last_ckpt_at = Instant::now();
    let mut bytes_this_sec: u64 = 0;
    let mut current_speed_bps: u64 = 0;
    let mut reassess = true;
    let mut draining = false;
    let mut pending_failure: Option<TaskError> = None;
    let mut fallback_sequential = false;
    let mut rejected_worker = None;
    let mut speed_check=SlowRoute::default();
    let started=Instant::now();
    // Keep all ranges disjoint from the start. On large fresh auto-mode
    // downloads give four connections a brief head start. If even the first
    // checkpoint cannot be filled in that time, release the rest immediately.
    let mut first_wave = ctx.config.auto_speedup && !is_resume
        && plan.target() > FIRST_WAVE && !ctx.limiter.is_limited()
        && remaining >= 4 * CHECKPOINT_BYTES_THRESHOLD;
    let expand = tokio::time::sleep(EXPANSION_DELAY);
    tokio::pin!(expand);
    let mut next_probe:Option<Box<ProbeResult>>=None;
    // Constructing the future performs no I/O. Poll it only after the slow
    // window. While the server responds, current workers continue writing.
    let mut testing_alternate=false;
    let fallback_client=ctx.clients.client_for_direct().clone();
    let source=ctx.record.source_url.clone();
    let task_id=ctx.record.task_id.clone();
    let source_name=ctx.record.name.clone();
    let check=async {
        let alternate=alternate?;
        if alternate.is_mirror {return None;}
        tokio::time::timeout(Duration::from_secs(4),probe_http_resource(
            &fallback_client,&alternate.url,&source,&base_headers,&alternate.policy,
            Some(&source_name),&task_id,probe.provider,&alternate.route_label
        )).await.ok()?.ok().map(|probe| probe.info)
    };
    tokio::pin!(check);

    loop {
        if !draining && ctx.cancel.is_cancelled() {
            draining = true;
            transfer_cancel.cancel();
        }
        if !draining && reassess {
            reassess = false;
            merge_completed_slots(&mut slots);
            if slots.iter().all(|s| s.state.is_done()) {
                // Some workers may still be waiting for a final lease reply.
                draining = true;
                transfer_cancel.cancel();
            } else {
                let ready = plan.can_launch(Instant::now());
                let wanted = if ready {
                    plan.target()
                } else {
                    plan.target().min(active_workers)
                };
                let wanted = if first_wave { wanted.min(FIRST_WAVE) } else { wanted };
                let target = allocation.sync(wanted, active_workers);
                let rejected = rejected_worker.take();
                if target < active_workers {
                    retire_excess(&slots, target, rejected);
                }
                if ready {
                    handles.retain(|h| !h.is_finished());
                    while active_workers < target {
                        let index = if let Some(i) = slots.iter().position(|s| {
                            s.active_worker.is_none() && !s.state.is_done()
                        }) {
                            i
                        } else if let Some(i) = split_slowest_slot(&mut slots, &mut next_seg_id, min_seg_bytes) {
                            i
                        } else {
                            // The final few bytes cannot use another connection.
                            allocation.sync(active_workers, active_workers);
                            break;
                        };
                        spawn_for_slot(&mut slots[index], &mut next_worker_id, &mut active_workers, &mut handles);
                    }
                }
            }
        }
        if draining && active_workers == 0 { break; }

        tokio::select! {
            _ = &mut expand, if first_wave && !draining => {
                first_wave = false;
                reassess = true;
            }
            next=&mut check, if testing_alternate && !draining => {
                testing_alternate=false;
                if let Some(result)=next && same_object(probe,&result)
                    && current_speed_bps<ctx.config.mirror_min_bps && !ctx.limiter.is_limited(){
                    next_probe=Some(Box::new(result));
                    draining=true;
                    transfer_cancel.cancel();
                }
            }
            _ = allocation.changed(), if !draining => {
                reassess = true;
            }
            _ = ctx.cancel.cancelled(), if !draining => {
                draining = true;
                transfer_cancel.cancel();
            }
            Some(msg) = wrx.recv() => {
                match msg {
                    WorkerMsg::Reserve { segment_id, worker_id, wanted, reply } => {
                        let lease = if draining {
                            None
                        } else if let Some(slot) = slots.iter_mut().find(|s| s.id == segment_id && s.active_worker == Some(worker_id)) {
                            if slot.reserved_until < slot.state.end && !slot.retire.as_ref().is_some_and(CancellationToken::is_cancelled) {
                                let start = slot.reserved_until;
                                let grant = (slot.state.end - start).min(wanted as u64);
                                if grant > 0 {
                                    let end = start + grant;
                                    slot.reserved_until = end;
                                    Some(WriteLease { segment_id, worker_id, start, end, final_chunk: end == slot.state.end })
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let _ = reply.send(lease);
                    }
                    WorkerMsg::CurrentEnd { segment_id, worker_id, reply } => {
                        let end = slots.iter()
                            .find(|s| s.id == segment_id && s.active_worker == Some(worker_id))
                            .filter(|s| !draining && s.reserved_until < s.state.end)
                            .map(|s| s.state.end);
                        let _ = reply.send(end);
                    }
                    WorkerMsg::Written { lease, elapsed_ms } => {
                        if let Some(slot) = slots.iter_mut().find(|s| s.id == lease.segment_id && s.active_worker == Some(lease.worker_id)) {
                            let n = lease.len() as u64;
                            slot.state.pos = lease.end;
                            if slot.reserved_until < slot.state.pos {
                                slot.reserved_until = slot.state.pos;
                            }
                            let inst_bps = (n * 1000) / elapsed_ms.max(1);
                            slot.speed_bps = if slot.speed_bps == 0 {
                                inst_bps
                            } else {
                                (slot.speed_bps * 7 + inst_bps * 3) / 10
                            };
                            bytes_this_sec = bytes_this_sec.saturating_add(n);
                            bytes_since_ckpt = bytes_since_ckpt.saturating_add(n);
                        }
                        if !draining && bytes_since_ckpt >= CHECKPOINT_BYTES_THRESHOLD
                            && slots.iter().any(|slot| !slot.state.is_done())
                        {
                            let before_sync = Instant::now();
                            if let Err(error) = write_checkpoint(ctx, &writer, &slots).await {
                                pending_failure.get_or_insert(error);
                                draining = true;
                                transfer_cancel.cancel();
                            } else {
                                bytes_since_ckpt = 0;
                                last_ckpt_at = Instant::now();
                                if first_wave {
                                    first_wave = false;
                                    reassess = true;
                                    if active_workers == FIRST_WAVE && !ctx.limiter.is_limited() {
                                        plan.observe_first_sync(last_ckpt_at, active_workers,
                                            before_sync.duration_since(started),
                                            last_ckpt_at.duration_since(before_sync));
                                    }
                                }
                            }
                        }
                    }
                    WorkerMsg::RateLimited { worker_id, wait } => {
                        if let Some(reduced) = plan.reject(Instant::now(), active_workers, wait) {
                            allocation.learn(reduced, true);
                        }
                        rejected_worker = Some(worker_id);
                        reassess = true;
                    }
                    WorkerMsg::Finished { segment_id, worker_id }
                    | WorkerMsg::Failed { segment_id, worker_id, .. }
                    | WorkerMsg::Unexpected200 { segment_id, worker_id } => {
                        let Some(slot) = slots.iter_mut().find(|s| s.id == segment_id && s.active_worker == Some(worker_id)) else {
                            continue;
                        };
                        slot.active_worker = None;
                        slot.retire = None;
                        slot.reserved_until = slot.state.pos;
                        active_workers -= 1;
                        match msg {
                            WorkerMsg::Finished { .. } => reassess = true,
                            WorkerMsg::Unexpected200 { .. } => {
                                fallback_sequential = true;
                                draining = true;
                                transfer_cancel.cancel();
                            }
                            WorkerMsg::Failed { error, .. } => {
                                pending_failure.get_or_insert(error);
                                draining = true;
                                transfer_cancel.cancel();
                            }
                            _ => unreachable!(),
                        }
                    }
                }
            }
            _ = progress_tick.tick(), if !draining => {
                let received = slots.iter().map(|s| s.state.completed()).sum::<u64>();
                let views: Vec<SegmentView> = slots.iter().map(SegmentSlot::to_view).collect();
                let _ = ctx.events_tx.send(EngineEvent::Progress {
                    task_id: ctx.record.task_id.clone(),
                    generation: ctx.record.generation,
                    received_bytes: received,
                    speed_bps: current_speed_bps,
                    active_workers: active_workers as u16,
                    segments: views,
                    active_route: ctx.record.active_route.clone(),
                });

                if bytes_since_ckpt > 0 && last_ckpt_at.elapsed() >= CHECKPOINT_INTERVAL {
                    if let Err(error) = write_checkpoint(ctx, &writer, &slots).await {
                        pending_failure.get_or_insert(error);
                        draining = true;
                        transfer_cancel.cancel();
                    } else {
                        bytes_since_ckpt = 0;
                        last_ckpt_at = Instant::now();
                    }
                }
            }
            _ = sec_tick.tick(), if !draining => {
                let now = Instant::now();
                let sample_bytes = std::mem::take(&mut bytes_this_sec);
                current_speed_bps = bytes_per_second(sample_bytes, now.duration_since(last_sample));
                last_sample = now;
                let left = slots.iter().map(|s| s.state.remaining()).sum::<u64>();
                if cand.is_mirror && alternate.is_some() && started.elapsed()>=Duration::from_millis(900)
                    && (probe.strong_etag.is_some() || probe.expected_sha256.is_some())
                    && speed_check.sample(current_speed_bps,ctx.config.mirror_min_bps,left,
                        active_workers>0 && !ctx.limiter.is_limited()){
                    testing_alternate=true;
                }
                let before = plan.target();
                plan.observe(
                    now,
                    sample_bytes,
                    active_workers,
                    left,
                    ctx.limiter.is_limited(),
                    min_seg_bytes,
                );
                // Also wake a task whose Retry-After expired with no workers.
                if before != plan.target() || (active_workers < plan.target() && plan.can_launch(now)) {
                    reassess = true;
                }
            }
        }
    }

    // Wait for every spawned worker task to exit cleanly.
    transfer_cancel.cancel();
    for h in handles {
        let _ = h.await;
    }

    // Before a pause, fallback or hash verification, publish any last writes.
    // Avoid rewriting the same checkpoint when a peer stalled after a save.
    if bytes_since_ckpt > 0
        && let Err(error) = write_checkpoint(ctx, &writer, &slots).await
    {
        return TransferOutcome::Failed(error);
    }
    let all_done = slots.iter().all(|s| s.state.is_done());
    if all_done && pending_failure.is_none() && !fallback_sequential {
        if let Some(start) = plan.learned_start() {
            allocation.learn(start, false);
        }
        drop(allocation);
        return finish_transfer(ctx, writer, total_size).await;
    }

    let views: Vec<SegmentView> = slots.iter().map(SegmentSlot::to_view).collect();
    if let Ok(w) = Arc::try_unwrap(writer) {
        let _ = w.close().await;
    }

    if ctx.cancel.is_cancelled() {
        TransferOutcome::Paused(views)
    } else if let Some(next)=next_probe && pending_failure.is_none() && !fallback_sequential {
        TransferOutcome::Switch(next)
    } else if fallback_sequential {
        // A 200 response to If-Range can mean that the source changed. Check
        // the fresh stream before reusing any part of the acknowledged map.
        drop(allocation);
        let states = slots.iter().map(|slot| slot.state).collect();
        run_sequential_transfer(ctx, client, cand, probe, Some(states), configured_headers, None).await
    } else if let Some(err) = pending_failure {
        TransferOutcome::Failed(err)
    } else {
        TransferOutcome::Paused(views)
    }
}

/// Prefer the rejected connection or a slow worker. A cancelled worker still
/// owns its segment until it has sent the final write acknowledgement.
fn retire_excess(slots: &[SegmentSlot], target: usize, rejected: Option<u64>) {
    let mut choices: Vec<_> = slots.iter().filter_map(|slot| {
        let token = slot.retire.as_ref()?;
        (!token.is_cancelled()).then_some((
            slot.active_worker != rejected,
            slot.speed_bps,
            std::cmp::Reverse(slot.state.remaining()),
            token,
        ))
    }).collect();
    let excess = choices.len().saturating_sub(target);
    choices.sort_unstable_by_key(|(healthy, speed, left, _)| (*healthy, *speed, *left));
    for (_, _, _, token) in choices.into_iter().take(excess) {
        token.cancel();
    }
}

fn split_slowest_slot(
    slots: &mut Vec<SegmentSlot>,
    next_seg_id: &mut u64,
    min_segment_bytes: u64,
) -> Option<usize> {
    if slots.len() >= MAX_GHD_SEGMENTS {
        return None;
    }
    let mut best_idx: Option<usize> = None;
    let mut best_eta: f64 = -1.0;

    for (idx, slot) in slots.iter().enumerate() {
        if slot.active_worker.is_none() || slot.retire.as_ref().is_some_and(CancellationToken::is_cancelled) {
            continue;
        }
        let floor = slot.reserved_until.max(slot.state.pos);
        let remaining = slot.state.end.saturating_sub(floor);
        if remaining < min_segment_bytes.saturating_mul(2) {
            continue;
        }
        let eta = remaining as f64 / (slot.speed_bps.max(1) as f64);
        if eta > best_eta {
            best_eta = eta;
            best_idx = Some(idx);
        }
    }

    let idx = best_idx?;
    let slot = &mut slots[idx];
    let floor = slot.reserved_until.max(slot.state.pos);
    let remaining = slot.state.end - floor;
    let split = floor + remaining / 2;
    let old_end = slot.state.end;
    slot.state.end = split;

    let new_id = *next_seg_id;
    *next_seg_id += 1;
    let new_slot = SegmentSlot {
        id: new_id,
        state: SegmentState::new(split, old_end),
        active_worker: None,
        retire: None,
        reserved_until: split,
        speed_bps: 0,
    };
    slots.insert(idx + 1, new_slot);
    Some(idx + 1)
}

fn merge_completed_slots(slots: &mut Vec<SegmentSlot>) {
    if slots.len() < 2 {
        return;
    }
    let mut i = 0;
    while i + 1 < slots.len() {
        let can_merge = slots[i].active_worker.is_none()
            && slots[i + 1].active_worker.is_none()
            && slots[i].state.is_done()
            && slots[i + 1].state.is_done()
            && slots[i].reserved_until == slots[i].state.pos
            && slots[i + 1].reserved_until == slots[i + 1].state.pos
            && slots[i].state.end == slots[i + 1].state.start;
        if can_merge {
            slots[i].state.end = slots[i + 1].state.end;
            slots[i].state.pos = slots[i].state.end;
            slots[i].reserved_until = slots[i].state.end;
            slots.remove(i + 1);
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod tail_scheduling_tests {
    use super::*;

    #[test]
    fn split_prefers_longest_eta_without_crossing_a_write_lease() {
        let mut slots = vec![
            SegmentSlot {
                id: 1,
                state: SegmentState::new(0, 200),
                active_worker: Some(1),
                retire: Some(CancellationToken::new()),
                reserved_until: 0,
                speed_bps: 100,
            },
            SegmentSlot {
                id: 2,
                state: SegmentState::new(200, 320),
                active_worker: Some(2),
                retire: Some(CancellationToken::new()),
                reserved_until: 260,
                speed_bps: 10,
            },
        ];
        let mut next_id = 3;

        assert_eq!(split_slowest_slot(&mut slots, &mut next_id, 30), Some(2));
        assert_eq!(slots[0].state.end, 200);
        assert_eq!(slots[1].state.pos, 200);
        assert_eq!(slots[1].reserved_until, 260);
        assert_eq!(slots[1].state.end, 290);
        assert_eq!(slots[2].state.start, 290);
        assert_eq!(slots[2].state.pos, 290);
        assert_eq!(slots[2].state.end, 320);
        assert_eq!(slots[2].active_worker, None);
    }

    #[test]
    fn merge_waits_for_the_completed_tail_worker_to_exit() {
        let mut slots = vec![
            SegmentSlot {
                id: 1,
                state: SegmentState { start: 0, pos: 100, end: 100 },
                active_worker: None,
                retire: None,
                reserved_until: 100,
                speed_bps: 0,
            },
            SegmentSlot {
                id: 2,
                state: SegmentState { start: 100, pos: 120, end: 120 },
                active_worker: Some(2),
                retire: Some(CancellationToken::new()),
                reserved_until: 120,
                speed_bps: 0,
            },
        ];

        merge_completed_slots(&mut slots);
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[1].active_worker, Some(2));

        slots[1].active_worker = None;
        slots[1].retire = None;
        merge_completed_slots(&mut slots);
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].state.start, 0);
        assert_eq!(slots[0].state.end, 120);
        assert_eq!(slots[0].state.pos, 120);
        assert_eq!(slots[0].reserved_until, 120);
    }
}

fn persist_transfer(ctx: &TaskRunContext) -> Result<(), TaskError> {
    ctx.save_record(&ctx.record).map_err(|err| TaskError::permanent(
        "task_save", format!("保存下载任务状态失败: {err}"), None,
    ))
}

async fn write_checkpoint(
    ctx: &mut TaskRunContext,
    writer: &DiskWriter,
    slots: &[SegmentSlot],
) -> Result<(), TaskError> {
    let states: Vec<SegmentState> = slots.iter().map(|s| s.state).collect();
    checkpoint_states(ctx, writer, &states).await
}

async fn checkpoint_states(
    ctx: &mut TaskRunContext,
    writer: &DiskWriter,
    states: &[SegmentState],
) -> Result<(), TaskError> {
    writer.sync_barrier().await?;
    let encoded = encode_ghd(states);
    let progress_path = ctx.record.progress_path.clone();
    tokio::task::spawn_blocking(move || atomic_write_bytes(&progress_path, &encoded))
        .await
        .map_err(|e| TaskError::permanent("ckpt_panic", format!("检查点写入异常: {e}"), None))?
        .map_err(|e| TaskError::permanent("ckpt_io", format!("保存 .ghd 进度失败: {e}"), None))?;

    ctx.record.received_bytes = total_completed_bytes(states);
    ctx.record.checkpoint_generation = ctx.record.checkpoint_generation.saturating_add(1);
    ctx.record.updated_at = now_unix_secs();
    // The HTTP plan (including validators and expected size) is durable before
    // the first write. Recovery derives the offset from the synchronized .ghd,
    // so periodic saves need not rewrite the task record as well.
    Ok(())
}

fn validator_matches(expected: &Option<String>, headers: &reqwest::header::HeaderMap) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    // Servers may omit validators from 206 responses to If-Range requests.
    let name = if expected.starts_with('"') { "etag" } else { "last-modified" };
    header_str(headers, name).is_none_or(|value| value == expected)
}

async fn run_segment_worker(args: WorkerLaunchArgs) {
    let mut cur_offset = args.start;
    let mut retries: u32 = 0;
    let mut first_end = Some(args.end);

    'retry: loop {
        // Another worker may have taken the tail while this request was
        // running or backing off. Refresh the boundary before each retry.
        let request_end = if let Some(end) = first_end.take() {
            end
        } else {
            let (reply, result) = oneshot::channel();
            let _ = args.tx.send(WorkerMsg::CurrentEnd {
                segment_id: args.segment_id,
                worker_id: args.worker_id,
                reply,
            });
            result.await.ok().flatten().unwrap_or(cur_offset)
        };
        if args.cancel.is_cancelled() || cur_offset >= request_end {
            let _ = args.tx.send(WorkerMsg::Finished {
                segment_id: args.segment_id,
                worker_id: args.worker_id,
            });
            return;
        }

        let range_hdr = format!("bytes={}-{}", cur_offset, request_end - 1);
        let mut extra: Vec<(&str, &str)> = vec![
            ("range", range_hdr.as_str()),
            ("accept-encoding", "identity"),
        ];
        if let Some(ref ir) = args.if_range {
            extra.push(("if-range", ir.as_str()));
        }

        let resp_res = tokio::select! {
            biased;
            _ = args.cancel.cancelled() => {
                let _ = args.tx.send(WorkerMsg::Finished {
                    segment_id: args.segment_id,
                    worker_id: args.worker_id,
                });
                return;
            }
            r = send_with_redirects(
                &args.client,
                &args.url,
                &args.headers,
                &args.policy,
                &extra,
                None,
            ) => r
        };

        let mut resp = match resp_res {
            Ok((r, _)) => r,
            Err(err) => {
                if !handle_worker_retry(&args, err, None, &mut retries).await {
                    return;
                }
                continue 'retry;
            }
        };

        let status = resp.status();
        if status == StatusCode::OK {
            let _ = args.tx.send(WorkerMsg::Unexpected200 {
                segment_id: args.segment_id,
                worker_id: args.worker_id,
            });
            return;
        }
        if status != StatusCode::PARTIAL_CONTENT {
            let retry_after = parse_retry_after(resp.headers());
            if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
                let _ = args.tx.send(WorkerMsg::RateLimited {
                    worker_id: args.worker_id,
                    wait: retry_after.unwrap_or(Duration::from_secs(1)),
                });
            }
            let err = classify_http_status(status, resp.headers());
            if !handle_worker_retry(&args, err, retry_after, &mut retries).await {
                return;
            }
            continue 'retry;
        }

        // A 206 for another object or outside the requested interval must
        // never contribute bytes to the shared file, even on a retry.
        let response_end = match header_str(resp.headers(), "content-range")
            .and_then(parse_content_range)
        {
            Some(ContentRange::Satisfied { first, last, total })
                if first == cur_offset && last < request_end && total == Some(args.total_size)
                    && resp.content_length().is_none_or(|len| len == last - first + 1)
                    && is_identity_encoding(resp.headers())
                    && validator_matches(&args.if_range, resp.headers()) => last + 1,
            _ => {
                let _ = args.tx.send(WorkerMsg::Failed {
                    segment_id: args.segment_id,
                    worker_id: args.worker_id,
                    error: TaskError::permanent(
                        "invalid_content_range",
                        "服务器返回的范围、总长度或文件标识已变化，请重新连接",
                        Some(status.as_u16()),
                    ),
                });
                return;
            }
        };

        let request_start = cur_offset;
        let mut pending = Bytes::new();
        let mut buf = BytesMut::with_capacity(LEASE_CHUNK_BYTES);
        let mut batch_started = Instant::now();

        loop {
            if args.cancel.is_cancelled() {
                // No outstanding write: unleased bytes are fetched again on resume.
                let _ = args.tx.send(WorkerMsg::Finished {
                    segment_id: args.segment_id,
                    worker_id: args.worker_id,
                });
                return;
            }

            let deadline = flush_deadline(buf.len(), response_end - cur_offset, batch_started);
            match args.limiter.receive_until(&mut resp, &mut pending, &args.cancel, deadline).await {
                Ok(BodyRead::Cancelled) => {
                    let _ = args.tx.send(WorkerMsg::Finished {
                        segment_id: args.segment_id,
                        worker_id: args.worker_id,
                    });
                    return;
                }
                Ok(read @ (BodyRead::Data(_) | BodyRead::Flush)) => {
                    let timed_out = matches!(read, BodyRead::Flush);
                    let chunk = match read {
                        BodyRead::Data(chunk) => chunk,
                        _ => Bytes::new(),
                    };
                    if (buf.len() + chunk.len()) as u64 > response_end.saturating_sub(cur_offset) {
                        let _ = args.tx.send(WorkerMsg::Failed {
                            segment_id: args.segment_id,
                            worker_id: args.worker_id,
                            error: TaskError::permanent(
                                "oversize_range",
                                "下载数据超过服务器声明的区间",
                                Some(status.as_u16()),
                            ),
                        });
                        return;
                    }
                    buf.extend_from_slice(&chunk);

                    // The final lease can complete the task. Wait for EOF first:
                    // a chunked 206 may still send extra data or a framing error.
                    while !buf.is_empty()
                        && (timed_out || batch_ready(buf.len(), cur_offset == request_start, batch_started))
                        && (buf.len() as u64) < response_end - cur_offset
                    {
                        let elapsed_ms = batch_started.elapsed().as_millis() as u64;
                        match flush_worker_buffer(&args, &mut buf, &mut cur_offset, elapsed_ms).await {
                            FlushOutcome::Continue => {
                                batch_started = Instant::now();
                            }
                            FlushOutcome::SegmentDone => {
                                let _ = args.tx.send(WorkerMsg::Finished {
                                    segment_id: args.segment_id,
                                    worker_id: args.worker_id,
                                });
                                return;
                            }
                            FlushOutcome::DiskErr(err) => {
                                let _ = args.tx.send(WorkerMsg::Failed {
                                    segment_id: args.segment_id,
                                    worker_id: args.worker_id,
                                    error: err,
                                });
                                return;
                            }
                        }
                    }
                }
                Ok(BodyRead::Eof) => {
                    while !buf.is_empty() {
                        let elapsed_ms = batch_started.elapsed().as_millis() as u64;
                        match flush_worker_buffer(&args, &mut buf, &mut cur_offset, elapsed_ms).await {
                            FlushOutcome::Continue => {
                                batch_started = Instant::now();
                            }
                            FlushOutcome::SegmentDone => {
                                let _ = args.tx.send(WorkerMsg::Finished {
                                    segment_id: args.segment_id,
                                    worker_id: args.worker_id,
                                });
                                return;
                            }
                            FlushOutcome::DiskErr(err) => {
                                let _ = args.tx.send(WorkerMsg::Failed {
                                    segment_id: args.segment_id,
                                    worker_id: args.worker_id,
                                    error: err,
                                });
                                return;
                            }
                        }
                    }
                    if cur_offset > request_start {
                        retries = 0;
                    }
                    // A server can cap each 206 at a smaller interval. If it
                    // delivered that entire interval, continue without a 1 s
                    // penalty. Keep backoff for truncation and tiny replies.
                    if cur_offset == response_end && cur_offset - request_start >= LEASE_CHUNK_BYTES as u64 {
                        continue 'retry;
                    }
                    let err = TaskError::retryable(
                        "unexpected_eof", "连接提前中断，正在从断点重试", None,
                    );
                    if !handle_worker_retry(&args, err, None, &mut retries).await {
                        return;
                    }
                    continue 'retry;
                }
                Err(req_err) => {
                    // A failed body must leave the final lease unacknowledged.
                    while !buf.is_empty() && (buf.len() as u64) < response_end - cur_offset {
                        let elapsed_ms = batch_started.elapsed().as_millis() as u64;
                        match flush_worker_buffer(&args, &mut buf, &mut cur_offset, elapsed_ms).await {
                            FlushOutcome::Continue => {}
                            FlushOutcome::SegmentDone => {
                                let _ = args.tx.send(WorkerMsg::Finished {
                                    segment_id: args.segment_id,
                                    worker_id: args.worker_id,
                                });
                                return;
                            }
                            FlushOutcome::DiskErr(err) => {
                                let _ = args.tx.send(WorkerMsg::Failed {
                                    segment_id: args.segment_id,
                                    worker_id: args.worker_id,
                                    error: err,
                                });
                                return;
                            }
                        }
                    }
                    let err = classify_reqwest_error(req_err);
                    if cur_offset > request_start {
                        retries = 0;
                    }
                    if !handle_worker_retry(&args, err, None, &mut retries).await {
                        return;
                    }
                    continue 'retry;
                }
            }
        }
    }
}

enum FlushOutcome {
    Continue,
    SegmentDone,
    DiskErr(TaskError),
}

async fn flush_worker_buffer(
    args: &WorkerLaunchArgs,
    buf: &mut BytesMut,
    cur_offset: &mut u64,
    elapsed_ms: u64,
) -> FlushOutcome {
    let wanted = buf.len().min(WRITE_BATCH_BYTES);
    let (rtx, rrx) = oneshot::channel();
    if args
        .tx
        .send(WorkerMsg::Reserve {
            segment_id: args.segment_id,
            worker_id: args.worker_id,
            wanted,
            reply: rtx,
        })
        .is_err()
    {
        return FlushOutcome::SegmentDone;
    }

    let lease = match rrx.await {
        Ok(Some(l)) => l,
        _ => {
            buf.clear();
            return FlushOutcome::SegmentDone;
        }
    };

    let take = lease.len().min(buf.len());
    let data = buf.split_to(take).freeze();

    if let Err(err) = args.writer.write_at(lease.start, data).await {
        return FlushOutcome::DiskErr(err);
    }

    *cur_offset = lease.end;
    let _ = args.tx.send(WorkerMsg::Written { lease, elapsed_ms });

    if lease.final_chunk {
        // Segment was shortened by work-stealing; discard excess buffered bytes and stop.
        buf.clear();
        FlushOutcome::SegmentDone
    } else {
        FlushOutcome::Continue
    }
}

async fn handle_worker_retry(
    args: &WorkerLaunchArgs,
    err: TaskError,
    retry_after: Option<Duration>,
    retries: &mut u32,
) -> bool {
    if args.cancel.is_cancelled() {
        let _ = args.tx.send(WorkerMsg::Finished {
            segment_id: args.segment_id,
            worker_id: args.worker_id,
        });
        return false;
    }
    if !err.retryable || *retries >= MAX_WORKER_RETRIES {
        let _ = args.tx.send(WorkerMsg::Failed {
            segment_id: args.segment_id,
            worker_id: args.worker_id,
            error: err,
        });
        return false;
    }
    *retries += 1;
    let backoff_secs = (1u64 << (*retries - 1).min(4)).min(16);
    let wait = retry_after.unwrap_or_else(|| Duration::from_secs(backoff_secs));
    tokio::select! {
        biased;
        _ = args.cancel.cancelled() => {
            let _ = args.tx.send(WorkerMsg::Finished {
                segment_id: args.segment_id,
                worker_id: args.worker_id,
            });
            false
        }
        _ = tokio::time::sleep(wait) => true,
    }
}

/// The server may stop honoring Range after a probe or a restart. A new
/// HTTP 200 starts at zero, but it must fill only the holes in the same file.
struct StreamProgress {
    states: Vec<SegmentState>,
    index: usize,
    offset: u64,
    received: u64,
}

impl StreamProgress {
    async fn accept(&mut self, writer: &DiskWriter, mut data: Bytes) -> Result<(), TaskError> {
        if self.states.is_empty() {
            // Chunked response without a known total. No durable range map.
            let len = data.len() as u64;
            writer.write_at(self.offset, data).await?;
            self.offset += len;
            self.received += len;
            return Ok(());
        }
        while !data.is_empty() {
            while self.index < self.states.len() && self.offset >= self.states[self.index].end {
                self.index += 1;
            }
            let Some(state) = self.states.get_mut(self.index) else {
                return Err(TaskError::permanent(
                    "oversize_body", "下载数据超过预期文件大小", None,
                ));
            };
            let saved = self.offset < state.pos;
            let boundary = if saved { state.pos } else { state.end };
            let count = (boundary - self.offset).min(data.len() as u64) as usize;
            let piece = data.split_to(count);
            if saved {
                writer.check_existing(self.offset, piece).await?;
            } else {
                writer.write_at(self.offset, piece).await?;
                state.pos += count as u64;
                self.received += count as u64;
            }
            self.offset += count as u64;
        }
        Ok(())
    }
}

async fn run_sequential_transfer(
    ctx: &mut TaskRunContext,
    client: &reqwest::Client,
    cand: &DownloadCandidate,
    probe: &ProbeResult,
    resumed: Option<Vec<SegmentState>>,
    configured_headers: Option<&BTreeMap<String, String>>,
    full_response: Option<reqwest::Response>,
) -> TransferOutcome {
    let mut allocation = ctx.worker_budget.join(&probe.final_url);
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return TransferOutcome::Paused(Vec::new()),
        _ = allocation.acquire_one() => {}
    }

    let mut resp = if let Some(body) = full_response {
        body
    } else {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return TransferOutcome::Paused(Vec::new()),
            r = send_with_redirects(
                client,
                &probe.final_url,
                configured_headers.unwrap_or(&ctx.record.headers),
                &cand.policy,
                &[("accept-encoding", "identity")],
                None,
            ) => match r {
                Ok((body, _)) => body,
                Err(err) => return TransferOutcome::Failed(err),
            }
        }
    };
    if !resp.status().is_success() {
        return TransferOutcome::Failed(classify_http_status(resp.status(), resp.headers()));
    }
    let expected_validator = probe.strong_etag.clone().or_else(|| probe.last_modified.clone());
    if resp.status() != StatusCode::OK
        || resp.headers().contains_key("content-range")
        || !is_identity_encoding(resp.headers())
        || !validator_matches(&expected_validator, resp.headers())
        || matches!((probe.file_size, resp.content_length()), (Some(expected), Some(actual)) if actual != expected)
    {
        return TransferOutcome::Failed(TaskError::retryable(
            "stream_changed", "顺序下载的文件长度、标识或编码已变化，请重试", Some(resp.status().as_u16()),
        ));
    }
    let total = probe.file_size.or_else(|| resp.content_length());
    let is_resume = resumed.is_some();
    let states = resumed.unwrap_or_else(|| {
        total.filter(|&n| n > 0).map(|n| vec![SegmentState::new(0, n)]).unwrap_or_default()
    });
    let mut progress = StreamProgress {
        received: total_completed_bytes(&states),
        states,
        index: 0,
        offset: 0,
    };
    let writer = match DiskWriter::open(
        ctx.record.partial_path.clone(), total, ctx.config.sparse_files, !is_resume,
    ).await {
        Ok(w) => Arc::new(w),
        Err(err) => return TransferOutcome::Failed(err),
    };
    // The initial plan was already saved. Update it only for a Range fallback
    // or when the GET response supplied information missing from the probe.
    if ctx.record.supports_range || ctx.record.file_size != total
        || ctx.record.received_bytes != progress.received
    {
        ctx.record.supports_range = false;
        ctx.record.file_size = total;
        ctx.record.received_bytes = progress.received;
        if let Err(err) = persist_transfer(ctx) {
            return TransferOutcome::Failed(err);
        }
    }

    let mut last_saved = progress.received;
    let mut checkpoint = Instant::now();
    let mut bytes_this_sec = 0u64;
    let mut speed_bps = 0u64;
    let mut last_sec = Instant::now();
    let mut last_emit = Instant::now();
    let mut batch_started = Instant::now();
    let mut pending = Bytes::new();
    let mut buf = BytesMut::with_capacity(LEASE_CHUNK_BYTES);
    let stopped = loop {
        let remaining = total.map_or(u64::MAX, |size| size - progress.offset);
        let mut deadline = flush_deadline(buf.len(), remaining, batch_started);
        if !progress.states.is_empty() && progress.received > last_saved {
            let save_at = checkpoint + CHECKPOINT_INTERVAL;
            deadline = Some(deadline.map_or(save_at, |at| at.min(save_at)));
        }
        let incoming = ctx.limiter.receive_until(&mut resp, &mut pending, &ctx.cancel, deadline).await;
        let timed_out = matches!(incoming, Ok(BodyRead::Flush));
        let eof = match incoming {
            Ok(BodyRead::Cancelled) => break Some(TransferOutcome::Paused(Vec::new())),
            Err(err) => break Some(TransferOutcome::Failed(classify_reqwest_error(err))),
            Ok(BodyRead::Eof) => true,
            Ok(BodyRead::Flush) => false,
            Ok(BodyRead::Data(chunk)) => {
                bytes_this_sec += chunk.len() as u64;
                buf.extend_from_slice(&chunk);
                false
            }
        };
        // A complete checkpoint can be published on resume without another GET.
        // Keep the last block pending until the stream ends cleanly.
        if buf.len() as u64 > remaining {
            break Some(TransferOutcome::Failed(TaskError::permanent(
                "oversize_body", "下载数据超过预期文件大小", None,
            )));
        }
        if !buf.is_empty() && (eof || ((buf.len() as u64) < remaining
            && (timed_out || batch_ready(buf.len(), progress.offset == 0, batch_started))))
        {
            if let Err(err) = progress.accept(&writer, buf.split().freeze()).await {
                return TransferOutcome::Failed(err);
            }
            batch_started = Instant::now();
        }
        if eof {
            if let Some(expected) = total && progress.offset != expected {
                break Some(TransferOutcome::Failed(TaskError::retryable(
                    "truncated_body",
                    format!("下载内容不完整: 预期 {expected} 字节，实际 {} 字节", progress.offset), None,
                )));
            }
            break None;
        }
        let added = progress.received - last_saved;
        if !progress.states.is_empty() && added > 0
            && (checkpoint.elapsed() >= CHECKPOINT_INTERVAL || added >= CHECKPOINT_BYTES_THRESHOLD)
        {
            if let Err(error) = checkpoint_states(ctx, &writer, &progress.states).await {
                return TransferOutcome::Failed(error);
            }
            last_saved = progress.received;
            checkpoint = Instant::now();
        }
        let now = Instant::now();
        if now.duration_since(last_sec) >= Duration::from_secs(1) {
            speed_bps = bytes_per_second(bytes_this_sec, now.duration_since(last_sec));
            bytes_this_sec = 0;
            last_sec = now;
        }
        if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
            let _ = ctx.events_tx.send(EngineEvent::Progress {
                task_id: ctx.record.task_id.clone(),
                generation: ctx.record.generation,
                received_bytes: progress.received,
                speed_bps,
                active_workers: 1,
                segments: Vec::new(),
                active_route: ctx.record.active_route.clone(),
            });
            last_emit = Instant::now();
        }
    };
    drop(resp);
    drop(allocation);
    if progress.received != last_saved && !progress.states.is_empty()
        && let Err(error) = checkpoint_states(ctx, &writer, &progress.states).await
    {
        return TransferOutcome::Failed(error);
    }
    ctx.record.received_bytes = progress.received;
    if let Some(outcome) = stopped {
        return outcome;
    }
    finish_transfer(ctx, writer, progress.offset).await
}

async fn finish_transfer(
    ctx: &mut TaskRunContext,
    writer: Arc<DiskWriter>,
    final_size: u64,
) -> TransferOutcome {
    // Sync & close file handle before hash verification and rename.
    match Arc::try_unwrap(writer) {
        Ok(w) => {
            if let Err(err) = w.close().await {
                return TransferOutcome::Failed(err);
            }
        }
        Err(w) => {
            if let Err(err) = w.sync_barrier().await {
                return TransferOutcome::Failed(err);
            }
            drop(w);
        }
    }

    // Optional SHA-256 verification (e.g. HuggingFace LFS digest).
    if let Some(expected_hex) = ctx.record.expected_sha256.clone() {
        let partial = ctx.record.partial_path.clone();
        let cancel = ctx.cancel.clone();
        let verify_res = tokio::task::spawn_blocking(move || verify_sha256(&partial, &expected_hex, &cancel))
            .await;
        match verify_res {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return TransferOutcome::Paused(Vec::new()),
            Ok(Err(err)) => {
                // A proven bad payload must not get stuck in verify-only retries.
                if err.code == "sha256_mismatch" {
                    let _ = std::fs::remove_file(&ctx.record.progress_path);
                    ctx.record.received_bytes = 0;
                }
                return TransferOutcome::Failed(err);
            }
            Err(e) => {
                return TransferOutcome::Failed(TaskError::permanent(
                    "sha256_panic",
                    format!("SHA-256 校验异常: {e}"),
                    None,
                ));
            }
        }
    }

    // Set the timestamp before taking the file stamp so it survives the move.
    apply_modified_time(ctx, &ctx.record.partial_path);
    ctx.record.status = TaskStatus::Finalizing;
    ctx.record.received_bytes = final_size;
    ctx.record.file_size = Some(final_size);
    ctx.record.updated_at = now_unix_secs();
    let stamp = crate::outputs::identity(&ctx.record.partial_path);
    let final_name = match commit_http_file(ctx, stamp.clone()).await {
        Ok(Some(name)) => name,
        Ok(None) => return TransferOutcome::Paused(Vec::new()),
        Err(error) => return TransferOutcome::Failed(error),
    };

    let now = now_unix_secs();
    ctx.record.name = final_name;
    ctx.files.restore_output(ctx.record.output_path(), stamp.clone());
    ctx.record.options.output_identity = stamp;
    ctx.record.output_owned = true;
    ctx.record.status = TaskStatus::Completed;
    ctx.record.received_bytes = final_size;
    ctx.record.file_size = Some(final_size);
    ctx.record.last_error = None;
    ctx.record.completed_at = Some(now);
    ctx.record.updated_at = now;
    if ctx.save_record(&ctx.record).is_ok() {
        let _ = std::fs::remove_file(&ctx.record.progress_path);
    }

    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });
    TransferOutcome::Completed
}

/// Apply only metadata. A server without a valid Last-Modified header, or a
/// filesystem that does not support setting it, still produces a valid file.
pub(crate) fn publish_output(ctx:&TaskRunContext,name:&str) {
    let path=ctx.record.output_folder.join(name);
    apply_modified_time(ctx, &path);
    ctx.files.mark_owned(path);
}

fn apply_modified_time(ctx: &TaskRunContext, path: &Path) {
    if ctx.config.preserve_modified
        && let Some(stamp)=ctx.record.validator.last_modified.as_deref().and_then(|value|httpdate::parse_http_date(value).ok())
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT,FILE_WRITE_ATTRIBUTES};
        if let Ok(file)=OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path) {
            let _=file.set_modified(stamp);
        }
    }
}

/// Persist the exact candidate *before* the move. If a concurrent publisher
/// takes it, choose another name and update the journal before trying again.
async fn commit_http_file(
    ctx: &TaskRunContext,
    stamp: Option<String>,
) -> Result<Option<String>, TaskError> {
    let mut pending = ctx.record.clone();
    pending.output_owned = false;
    pending.options.output_identity = stamp;
    let rename = pending.conflict_policy == ConflictPolicy::Rename;
    let policy = if rename { ConflictPolicy::Skip } else { pending.conflict_policy };
    for _ in 0..10_000 {
        if ctx.cancel.is_cancelled() {
            return Ok(None);
        }
        if rename {
            pending.name = unique_filename(&pending.output_folder, &ctx.record.name);
        }
        ctx.save_record(&pending).map_err(|err| TaskError::permanent(
            "task_save", format!("保存文件重命名状态失败: {err}"), None,
        ))?;
        if ctx.cancel.is_cancelled() {
            return Ok(None);
        }
        match commit_final_file_with_retry(
            Some(pending.partial_path.clone()),
            pending.output_folder.clone(),
            pending.name.clone(),
            policy,
        ).await {
            Ok(name) => return Ok(Some(name)),
            Err(error) if rename && error.code == "file_exists" => {
                if unique_filename(&pending.output_folder, &ctx.record.name) == pending.name {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(TaskError::permanent("file_exists", "无法为下载文件分配唯一名称", None))
}

enum CommitErr {
    Conflict(TaskError),
    Io(io::Error),
}

fn is_already_exists_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::AlreadyExists || matches!(err.raw_os_error(), Some(80 | 183))
}

fn try_commit_path(src: Option<&Path>, dst: &Path, overwrite: bool) -> io::Result<()> {
    match src {
        Some(s) => {
            if overwrite {
                win32::atomic_replace_file(s, dst)
            } else {
                win32::move_file_no_replace(s, dst)
            }
        }
        None => {
            let mut opts = OpenOptions::new();
            opts.write(true);
            if overwrite {
                opts.create(true).truncate(true);
            } else {
                opts.create_new(true);
            }
            let file = opts.open(dst)?;
            file.sync_data()
        }
    }
}

fn commit_final_file(
    src: Option<&Path>,
    folder: &Path,
    desired_name: &str,
    policy: ConflictPolicy,
) -> Result<String, CommitErr> {
    std::fs::create_dir_all(folder).map_err(CommitErr::Io)?;
    match policy {
        ConflictPolicy::Overwrite => {
            let dst = folder.join(desired_name);
            try_commit_path(src, &dst, true).map_err(CommitErr::Io)?;
            Ok(desired_name.to_string())
        }
        ConflictPolicy::Rename => {
            let first_dst = folder.join(desired_name);
            match try_commit_path(src, &first_dst, false) {
                Ok(()) => return Ok(desired_name.to_string()),
                Err(e) if is_already_exists_error(&e) => {}
                Err(e) => return Err(CommitErr::Io(e)),
            }
            let (stem, ext) = match desired_name.rfind('.') {
                Some(dot) if dot > 0 => (&desired_name[..dot], &desired_name[dot..]),
                _ => (desired_name, ""),
            };
            for idx in 1u32..10_000 {
                let candidate = format!("{stem} ({idx}){ext}");
                let dst = folder.join(&candidate);
                match try_commit_path(src, &dst, false) {
                    Ok(()) => return Ok(candidate),
                    Err(e) if is_already_exists_error(&e) => continue,
                    Err(e) => return Err(CommitErr::Io(e)),
                }
            }
            Err(CommitErr::Conflict(TaskError::permanent(
                "file_exists",
                format!("无法为文件分配唯一名称: {desired_name}"),
                None,
            )))
        }
        ConflictPolicy::Skip => {
            let dst = folder.join(desired_name);
            match try_commit_path(src, &dst, false) {
                Ok(()) => Ok(desired_name.to_string()),
                Err(e) if is_already_exists_error(&e) => Err(CommitErr::Conflict(
                    TaskError::permanent(
                        "file_exists",
                        format!("目标文件已存在: {desired_name}"),
                        None,
                    ),
                )),
                Err(e) => Err(CommitErr::Io(e)),
            }
        }
        ConflictPolicy::Ask => {
            let dst = folder.join(desired_name);
            match try_commit_path(src, &dst, false) {
                Ok(()) => Ok(desired_name.to_string()),
                Err(e) if is_already_exists_error(&e) => Err(CommitErr::Conflict(
                    TaskError::permanent(
                        "file_conflict",
                        format!("目标目录已存在同名文件: {desired_name}"),
                        None,
                    ),
                )),
                Err(e) => Err(CommitErr::Io(e)),
            }
        }
    }
}

pub(crate) async fn commit_final_file_with_retry(
    src: Option<PathBuf>,
    folder: PathBuf,
    desired_name: String,
    policy: ConflictPolicy,
) -> Result<String, TaskError> {
    let mut last_io_err = None;
    for _ in 0..10 {
        let s = src.clone();
        let f = folder.clone();
        let d = desired_name.clone();
        match tokio::task::spawn_blocking(move || commit_final_file(s.as_deref(), &f, &d, policy))
            .await
        {
            Ok(Ok(actual_name)) => return Ok(actual_name),
            Ok(Err(CommitErr::Conflict(err))) => return Err(err),
            Ok(Err(CommitErr::Io(e))) => {
                last_io_err = Some(e);
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            Err(e) => {
                return Err(TaskError::permanent(
                    "rename_panic",
                    format!("重命名线程失败: {e}"),
                    None,
                ));
            }
        }
    }
    let msg = last_io_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "unknown error".to_string());
    Err(TaskError::permanent(
        "finalize_rename_failed",
        format!("完成重命名失败（可能被安全软件占用）: {msg}"),
        None,
    ))
}

/// Returns false only when interrupted. Keep the fully written range map
/// so Resume can verify again without writing the payload.
fn verify_sha256(path: &Path, expected_hex: &str, cancel: &CancellationToken) -> Result<bool, TaskError> {
    let Some(actual) = file_sha256(path, cancel)? else { return Ok(false) };
    check_sha256(&actual, expected_hex)?;
    Ok(true)
}

fn check_sha256(actual: &str, expected_hex: &str) -> Result<(), TaskError> {
    if actual.eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        Err(TaskError::permanent(
            "sha256_mismatch",
            format!("文件 SHA-256 校验不匹配 (预期 {expected_hex}, 实际 {actual})"),
            None,
        ))
    }
}

/// Read a completed file without materializing a second copy, also used by HF verification.
pub(crate) fn file_sha256(path: &Path, cancel: &CancellationToken) -> Result<Option<String>, TaskError> {
    let mut file = File::open(path)
        .map_err(|e| TaskError::permanent("sha256_io", format!("无法读取文件校验 SHA-256: {e}"), None))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let n = file
            .read(&mut buf)
            .map_err(|e| TaskError::permanent("sha256_io", format!("读取文件校验失败: {e}"), None))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some(format!("{:x}", hasher.finalize())))
}

#[cfg(test)]
#[path = "engine_http_tests.rs"]
mod engine_http_tests;
