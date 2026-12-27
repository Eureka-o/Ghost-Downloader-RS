// SPDX-License-Identifier: GPL-3.0-only

use super::files::{self, NewProfile, decode_path, encode_path};
use super::{DataMode, PortableError};
use ghostdl_core::config::{AppConfig, CONFIG_SCHEMA_VERSION, ProxyMode};
use ghostdl_core::task::{DraftSummary, TaskRecord, TaskStatus};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

const JSON_LIMIT: u64 = 2 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 96 * 1024 * 1024;
const MAX_ENTRIES: usize = 50_000;
const CONFIG: &str = "config.json";
const QUEUE: &str = "waiting_order.json";

type PathCodec = fn(&Path, &Path) -> Result<PathBuf, PortableError>;

fn config_paths(root: &Path, cfg: &mut AppConfig, map: PathCodec) -> Result<(), PortableError> {
    cfg.download_folder = map(root, &cfg.download_folder)?;
    for path in cfg
        .ed2k
        .server_lists
        .iter_mut()
        .chain(&mut cfg.ed2k.node_lists)
    {
        *path = map(root, path)?;
    }
    Ok(())
}

fn task_paths(root: &Path, task: &mut TaskRecord, map: PathCodec) -> Result<(), PortableError> {
    if !files::safe_name(OsStr::new(&task.name)) {
        return Err(PortableError::UnsafePath);
    }
    task.output_folder = map(root, &task.output_folder)?;
    task.partial_path = map(root, &task.partial_path)?;
    task.progress_path = map(root, &task.progress_path)?;
    Ok(())
}

pub fn decode_config_paths(root: &Path, cfg: &mut AppConfig) -> Result<(), PortableError> {
    config_paths(root, cfg, decode_path)
}

pub fn encode_config_paths(root: &Path, cfg: &mut AppConfig) -> Result<(), PortableError> {
    config_paths(root, cfg, encode_path)
}

pub fn decode_task_paths(root: &Path, task: &mut TaskRecord) -> Result<(), PortableError> {
    task_paths(root, task, decode_path)
}

pub fn encode_task_paths(root: &Path, task: &mut TaskRecord) -> Result<(), PortableError> {
    task_paths(root, task, encode_path)
}

pub fn decode_draft_paths(root: &Path, draft: &mut DraftSummary) -> Result<(), PortableError> {
    draft.output_folder = decode_path(root, &draft.output_folder)?;
    Ok(())
}

pub fn encode_draft_paths(root: &Path, draft: &mut DraftSummary) -> Result<(), PortableError> {
    draft.output_folder = encode_path(root, &draft.output_folder)?;
    Ok(())
}

fn sensitive_url(url: &str) -> bool {
    url.contains(['@', '?', '#'])
}

fn clear_private_url(url: &mut Option<String>) -> bool {
    if url.as_deref().is_some_and(sensitive_url) {
        *url = None;
        return true;
    }
    false
}

fn scrub_config(cfg: &mut AppConfig) {
    cfg.auto_start = false;
    cfg.browser.pair_token.clear();
    cfg.huggingface.has_token = false;
    cfg.huggingface.allow_token_on_mirror = false;
    if clear_private_url(&mut cfg.proxy.custom_url) && cfg.proxy.mode == ProxyMode::Custom {
        cfg.proxy.mode = ProxyMode::Direct;
    }
    clear_private_url(&mut cfg.github.custom_site);
    clear_private_url(&mut cfg.huggingface.custom_mirror);
    // A private tracker can carry its passkey in an otherwise ordinary URL path.
    cfg.torrent.trackers.clear();
}

fn fresh_config(mode: DataMode) -> AppConfig {
    let mut cfg = AppConfig::default();
    if mode == DataMode::Portable {
        cfg.download_folder = PathBuf::from("downloads");
    }
    cfg
}

pub(super) fn initialize(mode: DataMode, target: &mut NewProfile) -> Result<(), PortableError> {
    target.write(Path::new(CONFIG), &fresh_config(mode))
}

pub(super) fn copy(
    source: &Path,
    mode: DataMode,
    target: &mut NewProfile,
) -> Result<(), PortableError> {
    if !files::directory(source, true)? {
        return initialize(mode, target);
    }
    let _source_guard = files::hold_directory(source)?;
    let mut budget = TOTAL_LIMIT;
    let config = match read(&source.join(CONFIG), &mut budget)? {
        Some(raw) => {
            let value: Value = parse(&raw)?;
            if let Some(version) = value.get("schemaVersion")
                && !version
                    .as_u64()
                    .is_some_and(|value| value <= u64::from(CONFIG_SCHEMA_VERSION))
            {
                return Err(PortableError::InvalidData);
            }
            let mut cfg = AppConfig::from_json_with_migration(&raw)
                .map_err(|_| PortableError::InvalidData)?;
            scrub_config(&mut cfg);
            // Keep the same selected directory. Migration never copies its contents.
            decode_config_paths(source, &mut cfg)?;
            cfg
        }
        None => fresh_config(mode),
    };
    target.write(Path::new(CONFIG), &config)?;
    copy_records(
        source,
        target,
        "tasks",
        &mut budget,
        |mut task: TaskRecord| {
            check_task(source, &mut task)?;
            Ok((task.task_id.clone(), task))
        },
    )?;
    copy_records(
        source,
        target,
        "drafts",
        &mut budget,
        |mut draft: DraftSummary| {
            if !draft.headers.is_empty() || sensitive_url(&draft.url) {
                return Err(PortableError::ProtectedRecords);
            }
            decode_draft_paths(source, &mut draft)?;
            Ok((draft.draft_id.clone(), draft))
        },
    )?;
    if let Some(raw) = read(&source.join(QUEUE), &mut budget)? {
        let queue: Vec<String> = parse(&raw)?;
        if queue.len() > MAX_ENTRIES {
            return Err(PortableError::Limit);
        }
        target.write(Path::new(QUEUE), &queue)?;
    }
    Ok(())
}

fn check_task(root: &Path, task: &mut TaskRecord) -> Result<(), PortableError> {
    if matches!(
        task.status,
        TaskStatus::Probing
            | TaskStatus::Running
            | TaskStatus::Pausing
            | TaskStatus::Finalizing
            | TaskStatus::Canceling
    ) {
        return Err(PortableError::Busy);
    }
    let options = &task.options;
    if !task.headers.is_empty()
        || sensitive_url(&task.source_url)
        || task.resolved_url.as_deref().is_some_and(sensitive_url)
        || options.ftp_login.is_some()
        || options
            .media
            .as_ref()
            .and_then(|media| media.audio_url.as_deref())
            .is_some_and(sensitive_url)
        || options
            .proxy
            .as_ref()
            .and_then(|proxy| proxy.custom_url.as_deref())
            .is_some_and(sensitive_url)
        || options
            .torrent
            .as_ref()
            .is_some_and(|torrent| !torrent.trackers.is_empty())
    {
        return Err(PortableError::ProtectedRecords);
    }
    decode_task_paths(root, task)?;
    for (path, extension) in [(&task.partial_path, "part"), (&task.progress_path, "ghd")] {
        let suffix = format!(".{}.ghostdl.{extension}", task.task_id);
        if path.parent() != Some(task.output_folder.as_path())
            || !path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.ends_with(&suffix))
        {
            return Err(PortableError::UnsafePath);
        }
    }
    // The old profile still owns the published output. A copy keeps its reference and history.
    task.output_owned = false;
    task.options.output_identity = None;
    Ok(())
}

fn copy_records<T: Serialize + DeserializeOwned>(
    source: &Path,
    target: &mut NewProfile,
    name: &str,
    budget: &mut u64,
    prepare: impl Fn(T) -> Result<(String, T), PortableError>,
) -> Result<(), PortableError> {
    let folder = source.join(name);
    if !files::directory(&folder, true)? {
        return Ok(());
    }
    let _guard = files::hold_directory(&folder)?;
    target.subdirectory(name)?;
    for (index, entry) in fs::read_dir(&folder)?.enumerate() {
        if index >= MAX_ENTRIES {
            return Err(PortableError::Limit);
        }
        let entry = entry?;
        let path = entry.path();
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let raw = read(&path, budget)?.ok_or(PortableError::InvalidData)?;
        let value: Value = parse(&raw)?;
        if value.get("protectedRequestV1").is_some() {
            return Err(PortableError::ProtectedRecords);
        }
        let record = serde_json::from_value(value).map_err(|_| PortableError::InvalidData)?;
        let (id, record) = prepare(record)?;
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || path.file_stem() != Some(OsStr::new(&id))
        {
            return Err(PortableError::InvalidData);
        }
        let file_name = entry.file_name();
        target.write(&Path::new(name).join(file_name), &record)?;
    }
    Ok(())
}

fn read(path: &Path, budget: &mut u64) -> Result<Option<Vec<u8>>, PortableError> {
    let bytes = files::read_bytes(path, JSON_LIMIT.min(*budget))?;
    if let Some(bytes) = &bytes {
        *budget -= bytes.len() as u64;
    }
    Ok(bytes)
}

fn parse<T: DeserializeOwned>(raw: &[u8]) -> Result<T, PortableError> {
    serde_json::from_slice(raw).map_err(|_| PortableError::InvalidData)
}
