//! On-demand BitTorrent adapter using a user-supplied aria2 runtime.

#[path = "torrent_pack/metadata.rs"]
mod metadata;
#[path = "torrent_pack/runtime.rs"]
mod runtime;
#[path = "torrent_pack/stage.rs"]
mod stage;

use crate::engine::{EngineEvent, TaskRunContext, commit_final_file_with_retry};
use crate::http::{CredentialPolicy, HttpClients, send_with_redirects};
use crate::storage::now_unix_secs;
use base64::{Engine, engine::general_purpose::STANDARD};
use ghostdl_core::config::ConflictPolicy;
use ghostdl_core::task::{
    CatalogItem, ProviderKind, SegmentView, TaskError, TaskStatus, TorrentOptions,
};
use metadata::{Metainfo, Source};
use serde_json::{Value, json};
use stage::Stage;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub fn accepts(raw: &str) -> bool {
    Source::parse(raw).is_ok()
}

pub fn needs_runtime_for_preview(raw: &str) -> bool {
    matches!(Source::parse(raw), Ok(Source::Magnet { .. }))
}

pub async fn list_in(
    clients: &HttpClients,
    raw: &str,
    data_dir: &Path,
    options: &TorrentOptions,
) -> Result<Vec<CatalogItem>, TaskError> {
    let source = Source::parse(raw)?;
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let bytes = match source {
        Source::Magnet { hash, trackers } => {
            let exe = runtime::executable(data_dir)?;
            let area = stage::Preview::open(data_dir)?;
            let trackers = merge_trackers(trackers, &options.trackers)?;
            let mut aria = runtime::Aria::start(&exe, &area.0, options, &cancel).await?;
            let result =
                runtime::resolve(&mut aria, &area.0, &hash, &trackers, options.dht, &cancel).await;
            aria.stop(None).await;
            result?
        }
        source => read_source(clients, source, &BTreeMap::new(), &cancel).await?,
    };
    let info = Metainfo::parse(&bytes)?;
    Ok(info
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| CatalogItem {
            // The coordinator turns the selection indices into one torrent task.
            url: raw.trim().to_owned(),
            relative_path: file.path.join("/"),
            size: Some(file.length),
            sha256: None,
            padding: file.padding,
            torrent_root: (index == 0 && info.multi).then(|| info.name.clone()),
        })
        .collect())
}

pub async fn run(mut ctx: TaskRunContext) {
    ctx.record.provider = ProviderKind::Torrent;
    ctx.record.resolved_url = None;
    ctx.record.active_route = "BitTorrent".into();
    match run_task(&mut ctx).await {
        Ok(true) => return,
        Ok(false) => {
            ctx.record.status = TaskStatus::Paused;
            ctx.record.last_error = None;
        }
        Err(err) if err.code == "torrent_cancelled" => {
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
    let event = if ctx.record.status == TaskStatus::Paused {
        let segments = segments(ctx.record.file_size, ctx.record.received_bytes, false);
        EngineEvent::Paused {
            task_id,
            generation,
            record: ctx.record,
            segments,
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

async fn run_task(ctx: &mut TaskRunContext) -> Result<bool, TaskError> {
    if ctx.cancel.is_cancelled() {
        return Ok(false);
    }
    let options = ctx
        .record
        .options
        .torrent
        .clone()
        .unwrap_or_else(|| ctx.config.torrent.clone());
    validate_options(&options)?;
    let source = Source::parse(&ctx.record.source_url)?;
    let data = ctx.storage.tasks_dir();
    let data_dir = data
        .parent()
        .ok_or_else(|| error("torrent_data", "Ghost Downloader RS 数据目录无效", false))?;
    // One daemon worker reservation per runtime. Aria2 manages its peer sockets.
    let origin = match &source {
        Source::Remote(url) => url.as_str(),
        _ => "http://bittorrent.invalid/",
    };
    let mut slot = ctx.worker_budget.join(origin);
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Ok(false),
        () = slot.acquire_one() => (),
    }

    let stage = Stage::open(&ctx.record)?;
    let swarm = stage.prepare_swarm()?;
    let meta_path = stage.root.join("source.torrent");
    let bytes = match fs::symlink_metadata(&meta_path) {
        Ok(_) => stage::read_bounded(&meta_path, metadata::MAX_METADATA)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let bytes = match source {
                Source::Magnet { hash, trackers } => {
                    let trackers = merge_trackers(trackers, &options.trackers)?;
                    let saved = swarm.join(format!("{}.torrent", metadata::hex(&hash)));
                    let result = if saved.exists() {
                        stage::read_bounded(&saved, metadata::MAX_METADATA)
                    } else {
                        let exe = runtime::executable(data_dir)?;
                        let mut aria =
                            runtime::Aria::start(&exe, &swarm, &options, &ctx.cancel).await?;
                        let result = runtime::resolve(
                            &mut aria,
                            &swarm,
                            &hash,
                            &trackers,
                            options.dht,
                            &ctx.cancel,
                        )
                        .await;
                        aria.stop(None).await;
                        result
                    }?;
                    if Metainfo::parse(&result)?.hash != hash {
                        return Err(error(
                            "torrent_info_hash",
                            "磁力元数据与 BTIH 不匹配",
                            false,
                        ));
                    }
                    result
                }
                source => {
                    read_source(&ctx.clients, source, &ctx.record.headers, &ctx.cancel).await?
                }
            };
            Metainfo::parse(&bytes)?;
            stage::write_new(&meta_path, &bytes)?;
            bytes
        }
        Err(_) => return Err(error("torrent_disk", "无法读取 BT 元数据", true)),
    };

    let info = Metainfo::parse(&bytes)?;
    let selected = info.selection(&options.files)?;
    stage.save_plan(&stage::Plan {
        hash: metadata::hex(&info.hash),
        files: selected.clone(),
    })?;
    stage.audit(&info, &selected, false)?;
    let size = selected
        .iter()
        .map(|&index| info.files[index - 1].length)
        .sum();
    ctx.record.name = if ctx.record.has_explicit_name {
        metadata::component(ctx.record.name.as_bytes())?
    } else {
        info.name.clone()
    };
    if stage
        .root
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(std::ffi::OsStr::new(&ctx.record.name)))
    {
        return Err(error(
            "torrent_stage_path",
            "BT 成品名称与暂存目录冲突",
            false,
        ));
    }
    ctx.record.file_size = Some(size);
    ctx.record.supports_range = true;
    ctx.record.received_bytes = ctx.record.received_bytes.min(size);
    ctx.record.status = TaskStatus::Running;
    ctx.record.last_error = None;
    persist(ctx)?;
    let _ = ctx.events_tx.send(EngineEvent::Probed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });

    let encoded = info.encoded(&options.trackers)?;
    if stage.ready()? {
        ctx.record.received_bytes = size;
        if let Some(name) = stage.committed(&stage.candidate(&info), &ctx.record.output_folder)? {
            return complete(ctx, stage, name, &options, &encoded).await;
        }
        stage.audit(&info, &selected, true)?;
        return publish(ctx, stage, &info, &options, &encoded).await;
    }
    let _active_swarm = ActiveSwarm::acquire(info.hash)?;
    let mut peer_options = options.clone();
    if info.private {
        peer_options.dht = false;
    }
    let exe = runtime::executable(data_dir)?;
    let mut aria = runtime::Aria::start(&exe, &swarm, &peer_options, &ctx.cancel).await?;
    let settings = download_options(
        &stage.payload,
        &selected,
        &peer_options,
        ctx.config.effective_speed_limit_bps(),
        ctx.config.max_workers,
    );
    let gid = aria
        .add(
            "aria2.addTorrent",
            vec![json!(STANDARD.encode(&encoded)), json!([]), settings],
        )
        .await?;
    let result = download(ctx, &mut aria, &gid, size, &options).await;
    aria.stop(match &result {
        Ok(true) => None,
        _ => Some(&gid),
    })
    .await;
    drop(aria);
    drop(slot);
    if !result? {
        return Ok(false);
    }
    stage.audit(&info, &selected, true)?;
    stage.mark_ready()?;
    ctx.record.received_bytes = size;
    publish(ctx, stage, &info, &options, &encoded).await
}

async fn read_source(
    clients: &HttpClients,
    source: Source,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, TaskError> {
    match source {
        Source::Local(path) => {
            if cancel.is_cancelled() {
                return Err(runtime::cancelled());
            }
            tokio::task::spawn_blocking(move || stage::read_bounded(&path, metadata::MAX_METADATA))
                .await
                .map_err(|_| error("torrent_local_file", "无法读取本地种子文件", true))?
        }
        Source::Remote(url) => {
            let read = async {
                let (mut response, _) = send_with_redirects(
                    &clients.primary,
                    url.as_str(),
                    headers,
                    &CredentialPolicy::OriginalOriginOnly(url.origin()),
                    &[("accept-encoding", "identity")],
                    Some(Duration::from_secs(30)),
                )
                .await
                .map_err(|err| {
                    TaskError::retryable("torrent_http", "无法获取远程种子文件", err.http_status)
                })?;
                if !response.status().is_success() {
                    return Err(TaskError::permanent(
                        "torrent_http_status",
                        "远程种子服务器拒绝了请求",
                        Some(response.status().as_u16()),
                    ));
                }
                if response
                    .content_length()
                    .is_some_and(|length| length > metadata::MAX_METADATA as u64)
                {
                    return Err(metadata_size());
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_| error("torrent_http", "读取远程种子失败", true))?
                {
                    if chunk.len() > metadata::MAX_METADATA - bytes.len() {
                        return Err(metadata_size());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(bytes)
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(runtime::cancelled()),
                result = tokio::time::timeout(Duration::from_secs(30), read) => {
                    result.map_err(|_| error("torrent_http", "获取远程种子超时", true))?
                },
            }
        }
        Source::Magnet { .. } => Err(error("torrent_metadata", "磁力链接需要解析元数据", false)),
    }
}

fn metadata_size() -> TaskError {
    error("torrent_metadata_size", "种子文件超过 4 MiB 限制", false)
}

fn merge_trackers(mut trackers: Vec<String>, extra: &[String]) -> Result<Vec<String>, TaskError> {
    for tracker in extra {
        metadata::push_tracker(&mut trackers, tracker)?;
    }
    Ok(trackers)
}

fn validate_options(options: &TorrentOptions) -> Result<(), TaskError> {
    if options.seed_minutes > 24 * 60
        || options
            .seed_ratio
            .is_some_and(|ratio| !ratio.is_finite() || ratio <= 0.0)
        || options
            .connections
            .is_some_and(|peers| peers == 0 || peers > 256)
    {
        return Err(error(
            "torrent_options",
            "BT 做种、上传或连接参数无效",
            false,
        ));
    }
    merge_trackers(Vec::new(), &options.trackers)?;
    Ok(())
}

fn download_options(
    path: &Path,
    selected: &BTreeSet<usize>,
    options: &TorrentOptions,
    rate: Option<u64>,
    max_workers: u16,
) -> Value {
    let select = selected
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let peers = options.connections.unwrap_or(u32::from(max_workers)).max(1);
    let mut value = json!({
        "dir": path,
        "select-file": select,
        "check-integrity": "true",
        "seed-time": options.seed_minutes.to_string(),
        "seed-ratio": options.seed_ratio.unwrap_or(0.0).to_string(),
        "bt-max-peers": peers.to_string(),
        "bt-stop-timeout": "90",
        "max-upload-limit": options.upload_bps.unwrap_or(0).to_string(),
        "max-download-limit": rate.unwrap_or(0).to_string()
    });
    if options.sequential {
        value["bt-prioritize-piece"] = json!("head=16M");
    }
    value
}

async fn download(
    ctx: &mut TaskRunContext,
    aria: &mut runtime::Aria,
    gid: &str,
    total: u64,
    options: &TorrentOptions,
) -> Result<bool, TaskError> {
    let mut seed_deadline = None;
    let mut checkpoint = Instant::now();
    loop {
        let status = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Ok(false),
            result = aria.status(gid, &["status", "completedLength", "totalLength", "downloadSpeed",
                "connections", "seeder", "verifiedLength", "verifyIntegrityPending", "errorCode"]) => result?,
        };
        let phase = status
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(status_error)?;
        let received = number(&status, "completedLength").unwrap_or(0);
        let speed = number(&status, "downloadSpeed").unwrap_or(0);
        let peers = number(&status, "connections")
            .unwrap_or(0)
            .min(u16::MAX as u64) as u16;
        let seeder = status.get("seeder").and_then(Value::as_str) == Some("true");
        ctx.record.received_bytes = received.min(total);
        ctx.record.active_route = if seeder {
            "BitTorrent · 做种"
        } else if status.get("verifyIntegrityPending").and_then(Value::as_str) == Some("true")
            || status.get("verifiedLength").is_some()
        {
            "BitTorrent · 校验"
        } else {
            "BitTorrent"
        }
        .into();
        if checkpoint.elapsed() >= Duration::from_secs(2) {
            persist(ctx)?;
            checkpoint = Instant::now();
        }
        let _ = ctx.events_tx.send(EngineEvent::Progress {
            task_id: ctx.record.task_id.clone(),
            generation: ctx.record.generation,
            received_bytes: ctx.record.received_bytes,
            speed_bps: speed,
            active_workers: peers,
            segments: segments(
                Some(total),
                ctx.record.received_bytes,
                phase == "active" && !seeder,
            ),
            active_route: ctx.record.active_route.clone(),
        });
        match phase {
            "complete" if received >= total => return Ok(true),
            "paused" => return Ok(false),
            "active" | "waiting" => (),
            "error" | "removed" => {
                return Err(error("torrent_transfer", "aria2 未完成 BT 下载", true));
            }
            _ => return Err(status_error()),
        }
        if seeder && received >= total {
            let deadline = *seed_deadline.get_or_insert_with(|| {
                Instant::now() + Duration::from_secs(u64::from(options.seed_minutes) * 60)
            });
            if Instant::now() >= deadline {
                // The backend has verified all pieces and entered seeding.
                aria.stop(Some(gid)).await;
                return Ok(true);
            }
        }
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Ok(false),
            _ = tokio::time::sleep(Duration::from_millis(400)) => (),
        }
    }
}

fn status_error() -> TaskError {
    error("torrent_runtime_status", "aria2 返回的 BT 状态无效", true)
}

fn number(value: &Value, name: &str) -> Option<u64> {
    let value = value.get(name)?;
    value
        .as_str()
        .and_then(|number| number.parse().ok())
        .or_else(|| value.as_u64())
}

async fn publish(
    ctx: &mut TaskRunContext,
    stage: Stage,
    info: &Metainfo<'_>,
    options: &TorrentOptions,
    metadata: &[u8],
) -> Result<bool, TaskError> {
    let desired = ctx.record.name.clone();
    let candidate = stage.candidate(info);
    let policy = ctx.record.conflict_policy;
    for _ in 0..10 {
        let name = if policy == ConflictPolicy::Rename {
            ghostdl_core::filename::unique_filename(&ctx.record.output_folder, &desired)
        } else {
            desired.clone()
        };
        let target = ctx.record.output_folder.join(&name);
        if policy == ConflictPolicy::Overwrite
            && let Ok(existing) = fs::symlink_metadata(&target)
            && (info.multi || !existing.is_file() || stage::plain_file(&target).is_err())
        {
            return Err(error(
                "torrent_output_conflict",
                "BT 成品不能覆盖现有目录或链接",
                false,
            ));
        }
        if ctx.cancel.is_cancelled() {
            return Ok(false);
        }
        stage.prepare_publication(&candidate, &name)?;
        ctx.record.status = TaskStatus::Finalizing;
        ctx.record.name = name.clone();
        persist(ctx)?;
        let commit_policy = if policy == ConflictPolicy::Rename {
            ConflictPolicy::Skip
        } else {
            policy
        };
        match commit_final_file_with_retry(
            Some(candidate.clone()),
            ctx.record.output_folder.clone(),
            name,
            commit_policy,
        )
        .await
        {
            Ok(actual) => return complete(ctx, stage, actual, options, metadata).await,
            Err(err) if policy == ConflictPolicy::Rename && err.code == "file_exists" => (),
            Err(err) => return Err(err),
        }
    }
    Err(error(
        "torrent_output_conflict",
        "无法为 BT 成品预留唯一目标",
        true,
    ))
}

async fn complete(
    ctx: &mut TaskRunContext,
    stage: Stage,
    actual: String,
    options: &TorrentOptions,
    metadata: &[u8],
) -> Result<bool, TaskError> {
    ctx.files.mark_owned(ctx.record.output_folder.join(&actual));
    let metadata_saved = if options.save_metadata {
        save_metadata(ctx, &stage, &actual, metadata).await.is_ok()
    } else {
        true
    };
    ctx.record.name = actual;
    ctx.record.output_owned = true;
    ctx.record.active_route = "BitTorrent".into();
    ctx.record.status = TaskStatus::Completed;
    ctx.record.completed_at = Some(now_unix_secs());
    ctx.record.last_error = (!metadata_saved).then(|| {
        error(
            "torrent_metadata_export",
            "文件已完成，种子副本保存失败",
            false,
        )
    });
    let _ = persist(ctx);
    if metadata_saved {
        stage.finish();
    }
    let _ = ctx.events_tx.send(EngineEvent::Completed {
        task_id: ctx.record.task_id.clone(),
        generation: ctx.record.generation,
        record: ctx.record.clone(),
    });
    Ok(true)
}

async fn save_metadata(
    ctx: &TaskRunContext,
    stage: &Stage,
    name: &str,
    metadata: &[u8],
) -> Result<(), TaskError> {
    let candidate = stage.root.join("export.torrent");
    stage::write_new(&candidate, metadata)?;
    let name =
        ghostdl_core::filename::sanitize_windows_filename(&format!("{name}.torrent"), "metadata");
    commit_final_file_with_retry(
        Some(candidate),
        ctx.record.output_folder.clone(),
        name,
        ConflictPolicy::Rename,
    )
    .await?;
    Ok(())
}

fn persist(ctx: &mut TaskRunContext) -> Result<(), TaskError> {
    ctx.record.updated_at = now_unix_secs();
    ctx.save_record(&ctx.record)
        .map_err(|_| error("task_save", "保存 BT 下载任务失败", true))
}

fn segments(total: Option<u64>, received: u64, active: bool) -> Vec<SegmentView> {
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

fn error(code: &str, message: &str, retryable: bool) -> TaskError {
    if retryable {
        TaskError::retryable(code, message, None)
    } else {
        TaskError::permanent(code, message, None)
    }
}

struct ActiveSwarm([u8; 20]);

static ACTIVE_SWARMS: OnceLock<Mutex<BTreeSet<[u8; 20]>>> = OnceLock::new();

impl ActiveSwarm {
    fn acquire(hash: [u8; 20]) -> Result<Self, TaskError> {
        let mut active = ACTIVE_SWARMS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if !active.insert(hash) {
            return Err(error(
                "torrent_active",
                "同一种子已有正在运行的下载任务",
                true,
            ));
        }
        Ok(Self(hash))
    }
}

impl Drop for ActiveSwarm {
    fn drop(&mut self) {
        ACTIVE_SWARMS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&self.0);
    }
}
