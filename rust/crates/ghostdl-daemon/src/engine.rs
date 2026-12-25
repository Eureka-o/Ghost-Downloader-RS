use crate::http::{
    ContentRange, CredentialPolicy, HttpClients, classify_http_status, classify_reqwest_error,
    header_str, is_identity_encoding, parse_content_range, parse_retry_after, probe_http_resource,
    send_with_redirects,
};
use crate::providers::{DownloadCandidate, plan_download};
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const LEASE_CHUNK_BYTES: usize = 64 * 1024;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);
const CHECKPOINT_BYTES_THRESHOLD: u64 = 16 * 1024 * 1024;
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

    pub fn refund(&self, unused: usize) {
        if unused == 0 {
            return;
        }
        let mut st = self.inner.lock().unwrap();
        if st.rate_bps.is_some() {
            st.available = (st.available + unused as f64).min(st.capacity as f64);
            drop(st);
            self.notify.notify_waiters();
        }
    }
}

fn bucket_capacity(rate_bps: u64) -> u64 {
    (rate_bps / 4).clamp(4 * 1024, 1024 * 1024)
}

/// Serialized per-file disk writer running on Tokio's bounded blocking pool.
struct DiskWriter {
    tx: mpsc::Sender<DiskOp>,
    join: tokio::task::JoinHandle<()>,
}

enum DiskOp {
    Write {
        offset: u64,
        data: Bytes,
        reply: oneshot::Sender<io::Result<()>>,
    },
    Sync {
        reply: oneshot::Sender<io::Result<()>>,
    },
    Close {
        reply: oneshot::Sender<io::Result<()>>,
    },
}

impl DiskWriter {
    async fn open(
        path: PathBuf,
        preallocate_size: Option<u64>,
        sparse: bool,
        truncate_zero: bool,
    ) -> Result<Self, TaskError> {
        let open_path = path.clone();
        let file = tokio::task::spawn_blocking(move || -> io::Result<File> {
            if let Some(parent) = open_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&open_path)?;
            if truncate_zero {
                file.set_len(0)?;
            } else if let Some(total) = preallocate_size {
                if sparse {
                    let _ = win32::set_sparse_file(&file);
                }
                let cur_len = file.metadata()?.len();
                if cur_len != total {
                    file.set_len(total)?;
                }
            }
            Ok(file)
        })
        .await
        .map_err(|e| TaskError::permanent("disk_open_panic", format!("打开文件线程失败: {e}"), None))?
        .map_err(|e| TaskError::permanent("disk_open_error", format!("无法创建临时文件: {e}"), None))?;

        let (tx, mut rx) = mpsc::channel::<DiskOp>(64);
        let join = tokio::task::spawn_blocking(move || {
            let mut file_opt = Some(file);
            while let Some(op) = rx.blocking_recv() {
                match op {
                    DiskOp::Write {
                        offset,
                        data,
                        reply,
                    } => {
                        let res = match file_opt.as_ref() {
                            Some(f) => write_all_at(f, offset, &data),
                            None => Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "disk writer closed",
                            )),
                        };
                        let _ = reply.send(res);
                    }
                    DiskOp::Sync { reply } => {
                        let res = match file_opt.as_ref() {
                            Some(f) => f.sync_data(),
                            None => Ok(()),
                        };
                        let _ = reply.send(res);
                    }
                    DiskOp::Close { reply } => {
                        let res = if let Some(f) = file_opt.take() {
                            let r = f.sync_data();
                            drop(f);
                            r
                        } else {
                            Ok(())
                        };
                        let _ = reply.send(res);
                        break;
                    }
                }
            }
        });

        Ok(Self { tx, join })
    }

    async fn write_at(&self, offset: u64, data: Bytes) -> Result<(), TaskError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(DiskOp::Write {
                offset,
                data,
                reply: reply_tx,
            })
            .await
            .map_err(|_| TaskError::permanent("disk_closed", "磁盘写入通道已关闭", None))?;
        reply_rx
            .await
            .map_err(|_| TaskError::permanent("disk_closed", "磁盘写入已中断", None))?
            .map_err(|e| TaskError::permanent("disk_write_error", format!("写入磁盘失败: {e}"), None))
    }

    async fn sync_barrier(&self) -> Result<(), TaskError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self.tx.send(DiskOp::Sync { reply: reply_tx }).await.is_err() {
            return Ok(());
        }
        reply_rx
            .await
            .map_err(|_| TaskError::permanent("disk_closed", "磁盘同步已中断", None))?
            .map_err(|e| TaskError::permanent("disk_sync_error", format!("同步磁盘失败: {e}"), None))
    }

    async fn close(self) -> Result<(), TaskError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = self.tx.send(DiskOp::Close { reply: reply_tx }).await;
        let _ = reply_rx.await;
        let _ = self.join.await;
        Ok(())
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

pub struct TaskRunContext {
    pub record: TaskRecord,
    pub output_owned_flag: Arc<AtomicBool>,
    pub config: AppConfig,
    pub clients: HttpClients,
    pub hf_token: Option<String>,
    pub storage: Storage,
    pub limiter: Arc<GlobalLimiter>,
    pub worker_budget: Arc<Semaphore>,
    pub cancel: CancellationToken,
    pub events_tx: mpsc::UnboundedSender<EngineEvent>,
}

pub async fn run_download_task(mut ctx: TaskRunContext) {
    let task_id = ctx.record.task_id.clone();
    let generation = ctx.record.generation;

    if ctx.cancel.is_cancelled() {
        ctx.record.status = TaskStatus::Paused;
        ctx.record.updated_at = now_unix_secs();
        let _ = ctx.storage.save_task(&ctx.record);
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
            let _ = ctx.storage.save_task(&ctx.record);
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

    if let Some(ref rev) = plan.pinned_revision {
        ctx.record.pinned_revision = Some(rev.clone());
    }
    if let Some(ref sha) = plan.expected_sha256 {
        ctx.record.expected_sha256 = Some(sha.clone());
    }
    ctx.record.provider = plan.provider;

    let mut cand_idx = 0usize;
    let mut last_err: Option<TaskError> = None;

    while cand_idx < plan.candidates.len() {
        if ctx.cancel.is_cancelled() {
            ctx.record.status = TaskStatus::Paused;
            ctx.record.updated_at = now_unix_secs();
            let _ = ctx.storage.save_task(&ctx.record);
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
        let probe_res = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                ctx.record.status = TaskStatus::Paused;
                ctx.record.updated_at = now_unix_secs();
                let _ = ctx.storage.save_task(&ctx.record);
                let _ = ctx.events_tx.send(EngineEvent::Paused {
                    task_id,
                    generation,
                    record: ctx.record,
                    segments: Vec::new(),
                });
                return;
            }
            r = probe_http_resource(
                &client,
                &cand.url,
                &ctx.record.source_url,
                &ctx.record.headers,
                &cand.policy,
                explicit_name,
                &ctx.record.task_id,
                plan.provider,
                &cand.route_label,
            ) => r
        };

        let mut probe = match probe_res {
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

        // Apply probed metadata and enforce conflict policy before writing any output.
        let desired_name = if !ctx.record.has_explicit_name && !probe.filename.is_empty() {
            probe.filename.clone()
        } else {
            ctx.record.name.clone()
        };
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
        ctx.record.name = resolved_name;
        ctx.record.resolved_url = Some(probe.final_url.clone());
        ctx.record.active_route = cand.route_label.clone();
        ctx.record.supports_range = probe.supports_range;
        ctx.record.file_size = probe.file_size;
        ctx.record.validator = EntityValidator {
            strong_etag: probe.strong_etag.clone(),
            last_modified: probe.last_modified.clone(),
        };
        if resumed_segments.is_none() {
            ctx.record.received_bytes = 0;
        } else if let Some(ref segs) = resumed_segments {
            ctx.record.received_bytes = total_completed_bytes(segs);
        }
        ctx.record.status = TaskStatus::Running;
        ctx.record.last_error = None;
        ctx.record.updated_at = now_unix_secs();
        let _ = ctx.storage.save_task(&ctx.record);

        let _ = ctx.events_tx.send(EngineEvent::Probed {
            task_id: task_id.clone(),
            generation,
            record: ctx.record.clone(),
        });

        // Zero-byte file fast completion.
        if probe.file_size == Some(0) {
            match finalize_empty_file(&mut ctx).await {
                Ok(()) => return,
                Err(err) => {
                    fail_task(&ctx, err);
                    return;
                }
            }
        }

        let outcome = if probe.supports_range && probe.file_size.is_some() {
            run_ranged_transfer(
                &mut ctx,
                &client,
                &cand,
                &probe,
                resumed_segments,
            )
            .await
        } else {
            run_sequential_transfer(&mut ctx, &client, &cand, &probe).await
        };

        match outcome {
            TransferOutcome::Completed => return,
            TransferOutcome::Paused(segs) => {
                ctx.record.status = TaskStatus::Paused;
                ctx.record.updated_at = now_unix_secs();
                let _ = ctx.storage.save_task(&ctx.record);
                let _ = ctx.events_tx.send(EngineEvent::Paused {
                    task_id,
                    generation,
                    record: ctx.record,
                    segments: segs,
                });
                return;
            }
            TransferOutcome::FallbackToSequential => {
                // Server unexpectedly returned 200 OK to a ranged request.
                ctx.record.supports_range = false;
                ctx.record.received_bytes = 0;
                let _ = std::fs::remove_file(&ctx.record.progress_path);
                let mut seq_probe = probe.clone();
                seq_probe.supports_range = false;
                match run_sequential_transfer(&mut ctx, &client, &cand, &seq_probe).await {
                    TransferOutcome::Completed => return,
                    TransferOutcome::Paused(segs) => {
                        ctx.record.status = TaskStatus::Paused;
                        ctx.record.updated_at = now_unix_secs();
                        let _ = ctx.storage.save_task(&ctx.record);
                        let _ = ctx.events_tx.send(EngineEvent::Paused {
                            task_id,
                            generation,
                            record: ctx.record,
                            segments: segs,
                        });
                        return;
                    }
                    TransferOutcome::Failed(err) => {
                        if cand.is_mirror && cand_idx + 1 < plan.candidates.len() {
                            last_err = Some(err);
                            cand_idx += 1;
                            continue;
                        }
                        fail_task(&ctx, err);
                        return;
                    }
                    TransferOutcome::FallbackToSequential => {
                        fail_task(
                            &ctx,
                            TaskError::permanent("range_mismatch", "服务器不支持断点续传且顺序下载失败", None),
                        );
                        return;
                    }
                }
            }
            TransferOutcome::Failed(err) => {
                if cand.is_mirror && cand_idx + 1 < plan.candidates.len() {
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
    if !probe.supports_range || total == 0 {
        return None;
    }
    if record.file_size != Some(total) {
        return None;
    }
    if !record.partial_path.exists() || !record.progress_path.exists() {
        return None;
    }

    let validator_ok = if record.expected_sha256.is_some()
        && record.expected_sha256 == probe.expected_sha256
    {
        true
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
    decode_and_validate_ghd(&raw, total, MAX_GHD_SEGMENTS).ok()
}

fn fail_task(ctx: &TaskRunContext, err: TaskError) {
    let mut rec = ctx.record.clone();
    rec.status = TaskStatus::Failed;
    rec.last_error = Some(err.clone());
    rec.updated_at = now_unix_secs();
    let _ = ctx.storage.save_task(&rec);
    let _ = ctx.events_tx.send(EngineEvent::Failed {
        task_id: rec.task_id.clone(),
        generation: rec.generation,
        record: rec,
    });
}

enum TransferOutcome {
    Completed,
    Paused(Vec<SegmentView>),
    FallbackToSequential,
    Failed(TaskError),
}

struct SegmentSlot {
    id: u64,
    state: SegmentState,
    active_worker: Option<u64>,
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
    CheckRemaining {
        segment_id: u64,
        worker_id: u64,
        reply: oneshot::Sender<bool>,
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
    RateLimited,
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
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    policy: CredentialPolicy,
    if_range: Option<String>,
    writer: Arc<DiskWriter>,
    limiter: Arc<GlobalLimiter>,
    budget: Arc<Semaphore>,
    cancel: CancellationToken,
    tx: mpsc::UnboundedSender<WorkerMsg>,
}

async fn run_ranged_transfer(
    ctx: &mut TaskRunContext,
    client: &reqwest::Client,
    cand: &DownloadCandidate,
    probe: &ProbeResult,
    resumed_segments: Option<Vec<SegmentState>>,
) -> TransferOutcome {
    let total_size = probe.file_size.unwrap();
    let initial_workers = ctx
        .record
        .requested_workers
        .clamp(1, ctx.config.max_workers);
    let max_workers = ctx.config.max_workers.max(initial_workers);
    let min_seg_bytes = ctx.config.min_segment_bytes;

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
        .unwrap_or_else(|| initial_segments(total_size, initial_workers, min_seg_bytes));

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

    let base_headers = ctx.record.headers.clone();
    let base_limiter = ctx.limiter.clone();
    let base_budget = ctx.worker_budget.clone();
    let spawn_for_slot = |slot: &mut SegmentSlot,
                          next_worker_id: &mut u64,
                          active_workers: &mut usize,
                          handles: &mut Vec<tokio::task::JoinHandle<()>>| {
        let wid = *next_worker_id;
        *next_worker_id += 1;
        slot.active_worker = Some(wid);
        slot.reserved_until = slot.state.pos;
        *active_workers += 1;

        let args = WorkerLaunchArgs {
            segment_id: slot.id,
            worker_id: wid,
            start: slot.state.pos,
            end: slot.state.end,
            client: client.clone(),
            url: probe.final_url.clone(),
            headers: base_headers.clone(),
            policy: cand.policy.clone(),
            if_range: if_range.clone(),
            writer: writer.clone(),
            limiter: base_limiter.clone(),
            budget: base_budget.clone(),
            cancel: transfer_cancel.clone(),
            tx: wtx.clone(),
        };
        handles.push(tokio::spawn(run_segment_worker(args)));
    };

    // Launch initial workers on incomplete slots up to initial_workers.
    for slot in &mut slots {
        if active_workers >= initial_workers as usize {
            break;
        }
        if !slot.state.is_done() && slot.active_worker.is_none() {
            spawn_for_slot(slot, &mut next_worker_id, &mut active_workers, &mut handles);
        }
    }

    // Write initial .ghd checkpoint so crash right after start is recoverable.
    let _ = write_checkpoint(ctx, &writer, &slots).await;

    let mut progress_tick = tokio::time::interval(PROGRESS_EMIT_INTERVAL);
    progress_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sec_tick = tokio::time::interval(Duration::from_secs(1));
    sec_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut dirty = false;
    let mut bytes_since_ckpt: u64 = 0;
    let mut last_ckpt_at = Instant::now();
    let mut bytes_this_sec: u64 = 0;
    let mut current_speed_bps: u64 = 0;
    let mut speed_window: VecDeque<u64> = VecDeque::with_capacity(6);
    let mut last_speedup_at = Instant::now();
    let mut last_rate_limit_at: Option<Instant> = None;

    let mut draining = false;
    let mut pending_failure: Option<TaskError> = None;
    let mut fallback_sequential = false;

    loop {
        if active_workers == 0 {
            break;
        }

        tokio::select! {
            biased;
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
                            if slot.reserved_until < slot.state.end {
                                let start = slot.reserved_until;
                                let grant = (slot.state.end - start).min(wanted as u64);
                                if grant > 0 {
                                    let end = start + grant;
                                    slot.reserved_until = end;
                                    Some(WriteLease { segment_id, worker_id, start, end })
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
                    WorkerMsg::CheckRemaining { segment_id, worker_id, reply } => {
                        let has_more = !draining
                            && slots
                                .iter()
                                .find(|s| s.id == segment_id && s.active_worker == Some(worker_id))
                                .is_some_and(|s| s.reserved_until < s.state.end);
                        let _ = reply.send(has_more);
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
                            dirty = true;
                        }
                        if !draining && bytes_since_ckpt >= CHECKPOINT_BYTES_THRESHOLD {
                            let _ = write_checkpoint(ctx, &writer, &slots).await;
                            bytes_since_ckpt = 0;
                            last_ckpt_at = Instant::now();
                            dirty = false;
                        }
                    }
                    WorkerMsg::RateLimited => {
                        last_rate_limit_at = Some(Instant::now());
                    }
                    WorkerMsg::Finished { segment_id, worker_id } => {
                        if let Some(slot) = slots.iter_mut().find(|s| s.id == segment_id && s.active_worker == Some(worker_id)) {
                            slot.active_worker = None;
                            slot.reserved_until = slot.state.pos;
                        }
                        active_workers = active_workers.saturating_sub(1);

                        if !draining {
                            merge_adjacent_empty_slots(&mut slots);
                            if slots.iter().all(|s| s.state.is_done()) {
                                break;
                            }
                            // First claim any idle incomplete slot.
                            if let Some(idle_idx) = slots.iter().position(|s| s.active_worker.is_none() && !s.state.is_done()) {
                                spawn_for_slot(&mut slots[idle_idx], &mut next_worker_id, &mut active_workers, &mut handles);
                            } else if let Some(new_idx) = split_slowest_slot(&mut slots, &mut next_seg_id, min_seg_bytes) {
                                dirty = true;
                                spawn_for_slot(&mut slots[new_idx], &mut next_worker_id, &mut active_workers, &mut handles);
                            }
                        }
                    }
                    WorkerMsg::Unexpected200 { segment_id, worker_id } => {
                        if let Some(slot) = slots.iter_mut().find(|s| s.id == segment_id && s.active_worker == Some(worker_id)) {
                            slot.active_worker = None;
                            slot.reserved_until = slot.state.pos;
                        }
                        active_workers = active_workers.saturating_sub(1);
                        fallback_sequential = true;
                        draining = true;
                        transfer_cancel.cancel();
                    }
                    WorkerMsg::Failed { segment_id, worker_id, error } => {
                        if let Some(slot) = slots.iter_mut().find(|s| s.id == segment_id && s.active_worker == Some(worker_id)) {
                            slot.active_worker = None;
                            slot.reserved_until = slot.state.pos;
                        }
                        active_workers = active_workers.saturating_sub(1);
                        if pending_failure.is_none() {
                            pending_failure = Some(error);
                        }
                        draining = true;
                        transfer_cancel.cancel();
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

                if dirty && last_ckpt_at.elapsed() >= CHECKPOINT_INTERVAL {
                    let _ = write_checkpoint(ctx, &writer, &slots).await;
                    bytes_since_ckpt = 0;
                    last_ckpt_at = Instant::now();
                    dirty = false;
                }
            }
            _ = sec_tick.tick(), if !draining => {
                current_speed_bps = bytes_this_sec;
                bytes_this_sec = 0;

                if speed_window.len() == 5 {
                    speed_window.pop_front();
                }
                speed_window.push_back(current_speed_bps);

                // Optional auto-speedup heuristic: 5s plateau within +-5%.
                if ctx.config.auto_speedup
                    && speed_window.len() == 5
                    && active_workers < max_workers as usize
                    && !ctx.limiter.is_limited()
                    && ctx.worker_budget.available_permits() > 0
                    && last_speedup_at.elapsed() >= Duration::from_secs(5)
                    && last_rate_limit_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
                {
                    let min_s = *speed_window.iter().min().unwrap_or(&0);
                    let max_s = *speed_window.iter().max().unwrap_or(&0);
                    let avg_s = speed_window.iter().sum::<u64>() / 5;
                    if avg_s > 0
                        && min_s.saturating_mul(100) >= avg_s.saturating_mul(95)
                        && max_s.saturating_mul(100) <= avg_s.saturating_mul(105)
                    {
                        if let Some(new_idx) = split_slowest_slot(&mut slots, &mut next_seg_id, min_seg_bytes) {
                            dirty = true;
                            last_speedup_at = Instant::now();
                            speed_window.clear();
                            spawn_for_slot(&mut slots[new_idx], &mut next_worker_id, &mut active_workers, &mut handles);
                        }
                    }
                }
            }
        }
    }

    // Wait for every spawned worker task to exit cleanly.
    transfer_cancel.cancel();
    for h in handles {
        let _ = h.await;
    }

    let all_done = slots.iter().all(|s| s.state.is_done());
    if all_done && pending_failure.is_none() && !fallback_sequential {
        return finish_transfer(ctx, writer, total_size).await;
    }

    // Flush and checkpoint partial state before closing file handle.
    let _ = write_checkpoint(ctx, &writer, &slots).await;
    let views: Vec<SegmentView> = slots.iter().map(SegmentSlot::to_view).collect();
    if let Ok(w) = Arc::try_unwrap(writer) {
        let _ = w.close().await;
    }

    if ctx.cancel.is_cancelled() {
        TransferOutcome::Paused(views)
    } else if fallback_sequential {
        TransferOutcome::FallbackToSequential
    } else if let Some(err) = pending_failure {
        TransferOutcome::Failed(err)
    } else {
        TransferOutcome::Paused(views)
    }
}

fn split_slowest_slot(
    slots: &mut Vec<SegmentSlot>,
    next_seg_id: &mut u64,
    min_segment_bytes: u64,
) -> Option<usize> {
    let mut best_idx: Option<usize> = None;
    let mut best_eta: f64 = -1.0;

    for (idx, slot) in slots.iter().enumerate() {
        if slot.active_worker.is_none() {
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
        reserved_until: split,
        speed_bps: 0,
    };
    slots.insert(idx + 1, new_slot);
    Some(idx + 1)
}

fn merge_adjacent_empty_slots(slots: &mut Vec<SegmentSlot>) {
    if slots.len() < 2 {
        return;
    }
    let mut i = 0;
    while i + 1 < slots.len() {
        let can_merge = slots[i].active_worker.is_none()
            && slots[i + 1].active_worker.is_none()
            && slots[i].state.is_untouched()
            && slots[i + 1].state.is_untouched()
            && slots[i].reserved_until == slots[i].state.start
            && slots[i + 1].reserved_until == slots[i + 1].state.start
            && slots[i].state.end == slots[i + 1].state.start;
        if can_merge {
            slots[i].state.end = slots[i + 1].state.end;
            slots.remove(i + 1);
        } else {
            i += 1;
        }
    }
}

async fn write_checkpoint(
    ctx: &mut TaskRunContext,
    writer: &DiskWriter,
    slots: &[SegmentSlot],
) -> Result<(), TaskError> {
    let states: Vec<SegmentState> = slots.iter().map(|s| s.state).collect();
    writer.sync_barrier().await?;
    let encoded = encode_ghd(&states);
    let progress_path = ctx.record.progress_path.clone();
    tokio::task::spawn_blocking(move || atomic_write_bytes(&progress_path, &encoded))
        .await
        .map_err(|e| TaskError::permanent("ckpt_panic", format!("检查点写入异常: {e}"), None))?
        .map_err(|e| TaskError::permanent("ckpt_io", format!("保存 .ghd 进度失败: {e}"), None))?;

    ctx.record.received_bytes = total_completed_bytes(&states);
    ctx.record.checkpoint_generation = ctx.record.checkpoint_generation.saturating_add(1);
    ctx.record.updated_at = now_unix_secs();
    let _ = ctx.storage.save_task(&ctx.record);
    Ok(())
}

async fn run_segment_worker(args: WorkerLaunchArgs) {
    let _permit = tokio::select! {
        biased;
        _ = args.cancel.cancelled() => {
            let _ = args.tx.send(WorkerMsg::Finished {
                segment_id: args.segment_id,
                worker_id: args.worker_id,
            });
            return;
        }
        p = args.budget.clone().acquire_owned() => match p {
            Ok(p) => p,
            Err(_) => {
                let _ = args.tx.send(WorkerMsg::Finished {
                    segment_id: args.segment_id,
                    worker_id: args.worker_id,
                });
                return;
            }
        }
    };

    let mut cur_offset = args.start;
    let mut retries: u32 = 0;

    'retry: loop {
        if args.cancel.is_cancelled() || cur_offset >= args.end {
            let _ = args.tx.send(WorkerMsg::Finished {
                segment_id: args.segment_id,
                worker_id: args.worker_id,
            });
            return;
        }

        let range_hdr = format!("bytes={}-{}", cur_offset, args.end - 1);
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
            if status == StatusCode::TOO_MANY_REQUESTS {
                let _ = args.tx.send(WorkerMsg::RateLimited);
            }
            let err = classify_http_status(status, resp.headers());
            if !handle_worker_retry(&args, err, retry_after, &mut retries).await {
                return;
            }
            continue 'retry;
        }

        // Validate Content-Range starts at our expected offset and encoding is identity.
        let cr = header_str(resp.headers(), "content-range").and_then(parse_content_range);
        let valid_range = matches!(
            cr,
            Some(ContentRange::Satisfied { first, last, .. })
                if first == cur_offset && last >= cur_offset
        ) && is_identity_encoding(resp.headers());
        if !valid_range {
            let _ = args.tx.send(WorkerMsg::Failed {
                segment_id: args.segment_id,
                worker_id: args.worker_id,
                error: TaskError::permanent(
                    "invalid_content_range",
                    "服务器返回的分段 Content-Range 与请求不匹配",
                    Some(status.as_u16()),
                ),
            });
            return;
        }

        retries = 0;
        let mut buf = BytesMut::with_capacity(LEASE_CHUNK_BYTES);
        let mut batch_started = Instant::now();

        loop {
            if args.cancel.is_cancelled() {
                if !buf.is_empty() {
                    let _ = flush_worker_buffer(
                        &args,
                        &mut buf,
                        &mut cur_offset,
                        batch_started.elapsed().as_millis() as u64,
                    )
                    .await;
                }
                let _ = args.tx.send(WorkerMsg::Finished {
                    segment_id: args.segment_id,
                    worker_id: args.worker_id,
                });
                return;
            }

            let permitted = match args.limiter.acquire(LEASE_CHUNK_BYTES, &args.cancel).await {
                Some(n) => n,
                None => {
                    let _ = args.tx.send(WorkerMsg::Finished {
                        segment_id: args.segment_id,
                        worker_id: args.worker_id,
                    });
                    return;
                }
            };

            let chunk_res = tokio::select! {
                biased;
                _ = args.cancel.cancelled() => {
                    args.limiter.refund(permitted);
                    let _ = args.tx.send(WorkerMsg::Finished {
                        segment_id: args.segment_id,
                        worker_id: args.worker_id,
                    });
                    return;
                }
                c = resp.chunk() => c
            };

            match chunk_res {
                Ok(Some(chunk)) => {
                    if chunk.len() < permitted {
                        args.limiter.refund(permitted - chunk.len());
                    }
                    buf.extend_from_slice(&chunk);

                    while buf.len() >= LEASE_CHUNK_BYTES {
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
                Ok(None) => {
                    args.limiter.refund(permitted);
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
                    // Check if server closed stream early before supervisor's segment end without reserving a byte.
                    let (rtx, rrx) = oneshot::channel();
                    let _ = args.tx.send(WorkerMsg::CheckRemaining {
                        segment_id: args.segment_id,
                        worker_id: args.worker_id,
                        reply: rtx,
                    });
                    match rrx.await {
                        Ok(true) => {
                            // Still bytes remaining in this segment -> retry from cur_offset!
                            let err = TaskError::retryable(
                                "unexpected_eof",
                                "连接提前中断，正在从断点重试",
                                None,
                            );
                            if !handle_worker_retry(&args, err, None, &mut retries).await {
                                return;
                            }
                            continue 'retry;
                        }
                        _ => {
                            let _ = args.tx.send(WorkerMsg::Finished {
                                segment_id: args.segment_id,
                                worker_id: args.worker_id,
                            });
                            return;
                        }
                    }
                }
                Err(req_err) => {
                    args.limiter.refund(permitted);
                    // Flush any complete buffered bytes before retrying.
                    while !buf.is_empty() {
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
    let wanted = buf.len().min(LEASE_CHUNK_BYTES);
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
    let shortened = take < wanted;

    if let Err(err) = args.writer.write_at(lease.start, data).await {
        return FlushOutcome::DiskErr(err);
    }

    *cur_offset = lease.end;
    let _ = args.tx.send(WorkerMsg::Written { lease, elapsed_ms });

    if shortened {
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

async fn run_sequential_transfer(
    ctx: &mut TaskRunContext,
    client: &reqwest::Client,
    cand: &DownloadCandidate,
    probe: &ProbeResult,
) -> TransferOutcome {
    let writer = match DiskWriter::open(
        ctx.record.partial_path.clone(),
        None,
        false,
        true,
    )
    .await
    {
        Ok(w) => Arc::new(w),
        Err(e) => return TransferOutcome::Failed(e),
    };

    let _permit = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            if let Ok(w) = Arc::try_unwrap(writer) {
                let _ = w.close().await;
            }
            return TransferOutcome::Paused(Vec::new());
        }
        p = ctx.worker_budget.clone().acquire_owned() => match p {
            Ok(p) => p,
            Err(_) => return TransferOutcome::Paused(Vec::new()),
        }
    };

    let resp_res = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            if let Ok(w) = Arc::try_unwrap(writer) {
                let _ = w.close().await;
            }
            return TransferOutcome::Paused(Vec::new());
        }
        r = send_with_redirects(
            client,
            &probe.final_url,
            &ctx.record.headers,
            &cand.policy,
            &[("accept-encoding", "identity")],
            None,
        ) => r
    };

    let mut resp = match resp_res {
        Ok((r, _)) => r,
        Err(err) => {
            if let Ok(w) = Arc::try_unwrap(writer) {
                let _ = w.close().await;
            }
            return TransferOutcome::Failed(err);
        }
    };

    if !resp.status().is_success() {
        let err = classify_http_status(resp.status(), resp.headers());
        if let Ok(w) = Arc::try_unwrap(writer) {
            let _ = w.close().await;
        }
        return TransferOutcome::Failed(err);
    }

    let mut offset: u64 = 0;
    let mut bytes_this_sec: u64 = 0;
    let mut speed_bps: u64 = 0;
    let mut last_sec = Instant::now();
    let mut last_emit = Instant::now();
    let mut buf = BytesMut::with_capacity(LEASE_CHUNK_BYTES);

    loop {
        if ctx.cancel.is_cancelled() {
            if let Ok(w) = Arc::try_unwrap(writer) {
                let _ = w.close().await;
            }
            ctx.record.received_bytes = offset;
            return TransferOutcome::Paused(Vec::new());
        }

        let permitted = match ctx.limiter.acquire(LEASE_CHUNK_BYTES, &ctx.cancel).await {
            Some(n) => n,
            None => {
                if let Ok(w) = Arc::try_unwrap(writer) {
                    let _ = w.close().await;
                }
                ctx.record.received_bytes = offset;
                return TransferOutcome::Paused(Vec::new());
            }
        };

        let chunk_res = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                ctx.limiter.refund(permitted);
                if let Ok(w) = Arc::try_unwrap(writer) {
                    let _ = w.close().await;
                }
                ctx.record.received_bytes = offset;
                return TransferOutcome::Paused(Vec::new());
            }
            c = resp.chunk() => c
        };

        match chunk_res {
            Ok(Some(chunk)) => {
                if chunk.len() < permitted {
                    ctx.limiter.refund(permitted - chunk.len());
                }
                buf.extend_from_slice(&chunk);
                if buf.len() >= LEASE_CHUNK_BYTES {
                    let data = buf.split().freeze();
                    let len = data.len() as u64;
                    if let Err(err) = writer.write_at(offset, data).await {
                        if let Ok(w) = Arc::try_unwrap(writer) {
                            let _ = w.close().await;
                        }
                        return TransferOutcome::Failed(err);
                    }
                    offset += len;
                    bytes_this_sec += len;
                }

                if last_sec.elapsed() >= Duration::from_secs(1) {
                    speed_bps = bytes_this_sec;
                    bytes_this_sec = 0;
                    last_sec = Instant::now();
                }
                if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                    let _ = ctx.events_tx.send(EngineEvent::Progress {
                        task_id: ctx.record.task_id.clone(),
                        generation: ctx.record.generation,
                        received_bytes: offset,
                        speed_bps,
                        active_workers: 1,
                        segments: Vec::new(),
                        active_route: ctx.record.active_route.clone(),
                    });
                    last_emit = Instant::now();
                }
            }
            Ok(None) => {
                ctx.limiter.refund(permitted);
                if !buf.is_empty() {
                    let data = buf.split().freeze();
                    let len = data.len() as u64;
                    if let Err(err) = writer.write_at(offset, data).await {
                        if let Ok(w) = Arc::try_unwrap(writer) {
                            let _ = w.close().await;
                        }
                        return TransferOutcome::Failed(err);
                    }
                    offset += len;
                }
                if let Some(expected) = probe.file_size {
                    if offset != expected {
                        if let Ok(w) = Arc::try_unwrap(writer) {
                            let _ = w.close().await;
                        }
                        return TransferOutcome::Failed(TaskError::retryable(
                            "truncated_body",
                            format!("下载内容不完整: 预期 {expected} 字节，实际 {offset} 字节"),
                            None,
                        ));
                    }
                }
                return finish_transfer(ctx, writer, offset).await;
            }
            Err(req_err) => {
                ctx.limiter.refund(permitted);
                if let Ok(w) = Arc::try_unwrap(writer) {
                    let _ = w.close().await;
                }
                return TransferOutcome::Failed(classify_reqwest_error(req_err));
            }
        }
    }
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
            let _ = w.sync_barrier().await;
            drop(w);
        }
    }

    // Optional SHA-256 verification (e.g. HuggingFace LFS digest).
    if let Some(expected_hex) = ctx.record.expected_sha256.clone() {
        let partial = ctx.record.partial_path.clone();
        let verify_res = tokio::task::spawn_blocking(move || verify_sha256(&partial, &expected_hex))
            .await;
        match verify_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return TransferOutcome::Failed(err),
            Err(e) => {
                return TransferOutcome::Failed(TaskError::permanent(
                    "sha256_panic",
                    format!("SHA-256 校验异常: {e}"),
                    None,
                ));
            }
        }
    }

    // Persist Finalizing state before committing the final file for crash recovery.
    ctx.record.status = TaskStatus::Finalizing;
    ctx.record.received_bytes = final_size;
    ctx.record.file_size = Some(final_size);
    ctx.record.updated_at = now_unix_secs();
    let _ = ctx.storage.save_task(&ctx.record);

    if ctx.cancel.is_cancelled() {
        ctx.record.status = TaskStatus::Paused;
        ctx.record.updated_at = now_unix_secs();
        let _ = ctx.storage.save_task(&ctx.record);
        return TransferOutcome::Paused(Vec::new());
    }

    let final_name = match commit_final_file_with_retry(
        Some(ctx.record.partial_path.clone()),
        ctx.record.output_folder.clone(),
        ctx.record.name.clone(),
        ctx.record.conflict_policy,
    )
    .await
    {
        Ok(name) => name,
        Err(err) => return TransferOutcome::Failed(err),
    };

    ctx.output_owned_flag.store(true, Ordering::SeqCst);
    let _ = std::fs::remove_file(&ctx.record.progress_path);

    let now = now_unix_secs();
    ctx.record.name = final_name;
    ctx.record.output_owned = true;
    ctx.record.status = TaskStatus::Completed;
    ctx.record.received_bytes = final_size;
    ctx.record.file_size = Some(final_size);
    ctx.record.last_error = None;
    ctx.record.completed_at = Some(now);
    ctx.record.updated_at = now;
    let _ = ctx.storage.save_task(&ctx.record);

    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });
    TransferOutcome::Completed
}

async fn finalize_empty_file(ctx: &mut TaskRunContext) -> Result<(), TaskError> {
    if ctx.cancel.is_cancelled() {
        return Ok(());
    }
    let final_name = commit_final_file_with_retry(
        None,
        ctx.record.output_folder.clone(),
        ctx.record.name.clone(),
        ctx.record.conflict_policy,
    )
    .await?;

    ctx.output_owned_flag.store(true, Ordering::SeqCst);
    let _ = std::fs::remove_file(&ctx.record.partial_path);
    let _ = std::fs::remove_file(&ctx.record.progress_path);

    let now = now_unix_secs();
    ctx.record.name = final_name;
    ctx.record.output_owned = true;
    ctx.record.status = TaskStatus::Completed;
    ctx.record.file_size = Some(0);
    ctx.record.received_bytes = 0;
    ctx.record.last_error = None;
    ctx.record.completed_at = Some(now);
    ctx.record.updated_at = now;
    let _ = ctx.storage.save_task(&ctx.record);
    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });
    Ok(())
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

async fn commit_final_file_with_retry(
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

fn verify_sha256(path: &Path, expected_hex: &str) -> Result<(), TaskError> {
    let mut file = File::open(path)
        .map_err(|e| TaskError::permanent("sha256_io", format!("无法读取文件校验 SHA-256: {e}"), None))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| TaskError::permanent("sha256_io", format!("读取文件校验失败: {e}"), None))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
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
