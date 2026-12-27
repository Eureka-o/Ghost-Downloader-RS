// SPDX-License-Identifier: GPL-3.0-only

//! Adapter for the opt-in Kelpie process and its eD2k file transfers.

mod link;
mod paths;
mod process;
mod protocol;

use crate::engine::{EngineEvent, TaskRunContext, commit_final_file_with_retry, file_sha256};
use crate::storage::{Storage, now_unix_secs};
pub use ghostdl_core::config::Ed2kConfig;
use ghostdl_core::filename::sanitize_windows_filename;
use ghostdl_core::task::{ProbeResult, ProviderKind, TaskError, TaskRecord, TaskStatus};
use link::Link;
use paths::State;
use process::Process;
use protocol::{Command, Message, RUN, WireSettings};
use std::path::Path;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const ROUTE: &str = "eD2k / Kelpie";
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const RATE_REFRESH: Duration = Duration::from_millis(500);
const PROGRESS_REFRESH: Duration = Duration::from_millis(200);
const SAVE_REFRESH: Duration = Duration::from_secs(5);
static ENGINE_SLOT: Semaphore = Semaphore::const_new(1);

/// Parse metadata locally. The original task URL remains distinct from the
/// canonical file-only link sent to the helper.
pub fn preview(raw: &str) -> Result<ProbeResult, TaskError> {
    let link = Link::parse(raw)?;
    Ok(ProbeResult {
        original_url: raw.to_owned(),
        final_url: link.canonical(),
        filename: link.filename(),
        file_size: Some(link.size),
        supports_range: true,
        provider: ProviderKind::Ed2k,
        active_route: ROUTE.into(),
        strong_etag: None,
        last_modified: None,
        content_type: None,
        pinned_revision: None,
        expected_sha256: None,
    })
}

pub async fn run(ctx: TaskRunContext) {
    let config_path = ctx.storage.config_path();
    run_at(ctx, config_path.parent()).await;
}

async fn run_at(mut ctx: TaskRunContext, data_root: Option<&Path>) {
    ctx.record.provider = ProviderKind::Ed2k;
    ctx.record.active_route = ROUTE.into();
    ctx.record.headers.clear();
    ctx.record.options.ftp_login = None;
    ctx.record.validator = Default::default();
    let result = if ctx.cancel.is_cancelled() {
        Ok(false)
    } else {
        match Link::parse(&ctx.record.source_url) {
            Ok(link) => run_task(&mut ctx, &link, data_root).await,
            Err(error) => Err(error),
        }
    };
    match result {
        Ok(true) => return,
        Ok(false) => {
            ctx.record.status = TaskStatus::Paused;
            ctx.record.last_error = None;
        }
        Err(error) => {
            ctx.record.status = TaskStatus::Failed;
            ctx.record.last_error = Some(error);
        }
    }
    let _ = persist(&mut ctx);
    let task_id = ctx.record.task_id.clone();
    let generation = ctx.record.generation;
    let event = if ctx.record.status == TaskStatus::Paused {
        EngineEvent::Paused {
            task_id,
            generation,
            record: ctx.record,
            // Kelpie counts downloaded blocks, which need not be contiguous.
            segments: Vec::new(),
        }
    } else {
        EngineEvent::Failed {
            task_id,
            generation,
            record: ctx.record,
        }
    };
    let _ = ctx.events_tx.send(event);
}

async fn run_task(
    ctx: &mut TaskRunContext,
    link: &Link,
    data_root: Option<&Path>,
) -> Result<bool, TaskError> {
    let config = ctx.config.ed2k.clone();
    check_network_consent(&config)?;
    paths::validate_lists(&config.server_lists)?;
    paths::validate_lists(&config.node_lists)?;
    let data_root = data_root.ok_or_else(|| {
        TaskError::permanent("ed2k_data_path", "无法确定 Ghost Downloader RS 私有数据目录", None)
    })?;
    let executable = paths::executable(data_root)?;

    // Keep a single active helper. Kelpie applies the download limit to the
    // whole process. The global connection budget also accounts for its slot.
    let _engine = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Ok(false),
        slot = ENGINE_SLOT.acquire() => slot.expect("engine semaphore is never closed"),
    };
    let canonical = link.canonical();
    ctx.record.resolved_url = Some(canonical.clone());
    ctx.record.name = if ctx.record.has_explicit_name {
        sanitize_windows_filename(&ctx.record.name, "ed2k")
    } else {
        link.filename()
    };
    paths::validate_target(&ctx.record)?;
    let state = State::open(&ctx.storage, &ctx.record, link)?;
    ctx.record.file_size = Some(link.size);
    ctx.record.supports_range = true;
    ctx.record.requested_workers = 1;
    if state.ready(&ctx.record.partial_path, link.size)? {
        return publish(ctx, &state, link).await;
    }
    if !state.resuming {
        ctx.record.received_bytes = 0;
    }

    let mut worker = ctx.worker_budget.join("ed2k://");
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Ok(false),
        () = worker.acquire_one() => (),
    }

    let mut helper = Process::start(&executable, &state.data)?;
    let mut submitted = false;
    let result = transfer(
        ctx,
        &mut helper,
        &state,
        &config,
        link,
        &canonical,
        &mut submitted,
    )
    .await;
    let exited = helper.close(submitted && !matches!(result, Ok(true))).await;
    drop(worker);
    if !result? {
        exited?;
        return Ok(false);
    }
    exited?;
    state.mark_ready(&ctx.record.partial_path, link.size)?;
    publish(ctx, &state, link).await
}

fn check_network_consent(config: &Ed2kConfig) -> Result<(), TaskError> {
    if !config.enabled {
        return Err(TaskError::permanent(
            "ed2k_disabled",
            "eD2k 下载默认关闭，请先在设置中启用",
            None,
        ));
    }
    // Stock v1 cannot disable upload during a download or prevent it from
    // listening. A value of zero selects unlimited upload or an automatic port.
    if !config.allow_upload || !config.allow_incoming {
        return Err(TaskError::permanent(
            "ed2k_network_consent",
            "此 Kelpie 版本需要分别允许传输期间上传和监听入站连接，授权前不会启动",
            None,
        ));
    }
    if config.upload_limit_bps > i64::MAX as u64 {
        return Err(TaskError::permanent(
            "ed2k_rate_limit",
            "Kelpie 上传限速超出范围",
            None,
        ));
    }
    Ok(())
}

async fn transfer(
    ctx: &mut TaskRunContext,
    helper: &mut Process,
    state: &State,
    config: &Ed2kConfig,
    link: &Link,
    canonical: &str,
    submitted: &mut bool,
) -> Result<bool, TaskError> {
    let mut download_limit = rate_limit(ctx);
    let hello = Command::Hello {
        protocol: 1,
        data_folder: &state.data,
        settings: WireSettings::new(config, download_limit),
    };
    if !send_or_pause(helper, hello, &ctx.cancel).await? {
        return Ok(false);
    }
    let ready = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Ok(false),
        message = tokio::time::timeout(READY_TIMEOUT, helper.next()) => {
            message.map_err(|_| TaskError::retryable(
                "ed2k_handshake_timeout", "Kelpie 未及时应答启动请求", None,
            ))??
        },
    };
    match ready {
        Message::Ready { version } => protocol::check_version(&version)?,
        Message::Failed { error } => return Err(error.task_error()),
        _ => return Err(protocol::protocol_error()),
    }
    let run = Command::Run {
        run: RUN,
        mode: "download",
        link: canonical,
        file: &ctx.record.partial_path,
    };
    *submitted = true;
    if !send_or_pause(helper, run, &ctx.cancel).await? {
        return Ok(false);
    }
    ctx.record.status = TaskStatus::Running;
    ctx.record.last_error = None;
    persist(ctx)?;
    let task_id = ctx.record.task_id.clone();
    let generation = ctx.record.generation;
    let _ = ctx.events_tx.send(EngineEvent::Probed {
        task_id: task_id.clone(),
        generation,
        record: ctx.record.clone(),
    });
    let mut next_progress = Instant::now();
    let mut next_save = next_progress + SAVE_REFRESH;
    let mut rate_tick = tokio::time::interval(RATE_REFRESH);
    rate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => return Ok(false),
            _ = rate_tick.tick() => {
                let current = rate_limit(ctx);
                if current != download_limit {
                    let update = Command::Update { settings: WireSettings::new(config, current) };
                    if !send_or_pause(helper, update, &ctx.cancel).await? {
                        return Ok(false);
                    }
                    download_limit = current;
                }
            }
            message = helper.next() => match message? {
                Message::Progress { run: RUN, hash, size, received, download_rate } => {
                    if !hash.eq_ignore_ascii_case(&link.hash) || size != link.size || received > size {
                        return Err(protocol::protocol_error());
                    }
                    ctx.record.received_bytes = received;
                    let now = Instant::now();
                    if now >= next_progress {
                        let _ = ctx.events_tx.send(EngineEvent::Progress {
                            task_id: task_id.clone(),
                            generation,
                            received_bytes: received,
                            speed_bps: download_rate,
                            active_workers: 1,
                            segments: Vec::new(),
                            active_route: ROUTE.into(),
                        });
                        next_progress = now + PROGRESS_REFRESH;
                    }
                    if now >= next_save {
                        persist(ctx)?;
                        next_save = now + SAVE_REFRESH;
                    }
                }
                Message::Ended { run: RUN, error } => {
                    protocol::ended(error)?;
                    return Ok(true);
                }
                Message::Failed { error } => return Err(error.task_error()),
                Message::Ready { .. } => return Err(protocol::protocol_error()),
                Message::Other | Message::Progress { .. } | Message::Ended { .. } => (),
            }
        }
    }
}

async fn send_or_pause(
    helper: &Process,
    command: Command<'_>,
    cancel: &CancellationToken,
) -> Result<bool, TaskError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(false),
        result = helper.send(command) => result.map(|()| true),
    }
}

fn rate_limit(ctx: &TaskRunContext) -> u64 {
    ctx.limiter.rate_bps().unwrap_or(0).min(i64::MAX as u64)
}

fn persist(ctx: &mut TaskRunContext) -> Result<(), TaskError> {
    ctx.record.updated_at = now_unix_secs();
    ctx.save_record(&ctx.record)
        .map_err(|_| TaskError::permanent("task_save", "保存 eD2k 下载任务失败", None))
}

async fn publish(ctx: &mut TaskRunContext, state: &State, link: &Link) -> Result<bool, TaskError> {
    if ctx.cancel.is_cancelled() {
        return Ok(false);
    }
    if let Some(expected) = ctx.record.expected_sha256.as_deref() {
        let part = ctx.record.partial_path.clone();
        let cancel = ctx.cancel.clone();
        let actual = tokio::task::spawn_blocking(move || file_sha256(&part, &cancel))
            .await
            .map_err(|_| TaskError::permanent("sha256_panic", "SHA-256 校验异常", None))??;
        let Some(actual) = actual else {
            return Ok(false);
        };
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err(TaskError::permanent(
                "sha256_mismatch",
                "eD2k 文件 SHA-256 校验失败",
                None,
            ));
        }
    }
    if !state.ready(&ctx.record.partial_path, link.size)? {
        return Err(protocol::protocol_error());
    }
    ctx.record.received_bytes = link.size;
    ctx.record.status = TaskStatus::Finalizing;
    persist(ctx)?;
    if ctx.cancel.is_cancelled() {
        return Ok(false);
    }
    let name = commit_final_file_with_retry(
        Some(ctx.record.partial_path.clone()),
        ctx.record.output_folder.clone(),
        ctx.record.name.clone(),
        ctx.record.conflict_policy,
    )
    .await?;
    ctx.files.mark_owned(ctx.record.output_folder.join(&name));
    ctx.record.name = name;
    ctx.record.status = TaskStatus::Completed;
    ctx.record.output_owned = true;
    ctx.record.completed_at = Some(now_unix_secs());
    ctx.record.last_error = None;
    let _ = persist(ctx);
    let _ = discard_state(&ctx.storage, &ctx.record);
    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });
    Ok(true)
}

/// Call after a Cancel or Redownload has stopped the task and joined its worker.
/// Removes only that task's owned Kelpie state. The coordinator owns the partial.
pub(crate) fn discard_state(storage: &Storage, record: &TaskRecord) -> Result<(), TaskError> {
    let link = Link::parse(&record.source_url)?;
    paths::discard(storage, record, &link)
}

