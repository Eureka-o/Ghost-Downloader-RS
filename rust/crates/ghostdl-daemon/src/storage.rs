use crate::win32;
use base64::{Engine, engine::general_purpose::STANDARD};
use ghostdl_core::config::AppConfig;
use ghostdl_core::segment::{decode_and_validate_ghd, total_completed_bytes};
use ghostdl_core::task::{DraftSummary, ProviderKind, TaskRecord, TaskStatus};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_GHD_SEGMENTS: usize = 512;

// Keep session headers, signed links and redirect targets out of both the
// final task JSON and its temporary file. This affects only persistence. IPC
// and the small .ghd offset map keep their existing wire formats.
#[derive(Serialize, Deserialize)]
struct ProtectedRequest {
    #[serde(rename = "protectedRequestV1")]
    ciphertext: String,
}

fn encode_request<T: Serialize>(request: &T, protect: bool) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(request).map_err(|e| e.to_string())?;
    if !protect {
        return Ok(bytes);
    }
    let envelope = ProtectedRequest {
        ciphertext: STANDARD.encode(win32::dpapi_protect(&bytes)?),
    };
    serde_json::to_vec(&envelope).map_err(|e| e.to_string())
}

fn decode_request<T: serde::de::DeserializeOwned>(raw: &[u8]) -> Option<T> {
    if let Ok(envelope) = serde_json::from_slice::<ProtectedRequest>(raw) {
        let protected = STANDARD.decode(envelope.ciphertext).ok()?;
        let plain = win32::dpapi_unprotect(&protected).ok()?;
        return serde_json::from_slice(&plain).ok();
    }
    // Older profiles and ordinary direct links use the unwrapped format.
    serde_json::from_slice(raw).ok()
}

fn has_private_url(url: &str) -> bool {
    url.contains(['?', '@', '#'])
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SecretStorePayload {
    #[serde(default)]
    hf_token: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Storage {
    root: PathBuf,
    profile_paths:bool,
}

impl Storage {
    pub fn default_data_dir() -> PathBuf {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let trimmed = local.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("GhostDownloaderRS");
            }
        }
        PathBuf::from("./.ghostdownloader-rs-data")
    }

    pub fn open(root: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(root.join("tasks"))
            .map_err(|e| format!("create tasks dir failed: {e}"))?;
        fs::create_dir_all(root.join("drafts"))
            .map_err(|e| format!("create drafts dir failed: {e}"))?;
        Ok(Self { root,profile_paths:false })
    }

    pub fn for_profile(profile:&crate::portable::LaunchProfile)->Result<Self,String>{
        let mut storage=Self::open(profile.data_dir.clone())?;
        storage.profile_paths=profile.instance_id.is_some();
        Ok(storage)
    }

    fn encode_paths<'a,T:Clone>(&self, item:&'a T, encode:fn(&Path,&mut T)->Result<(),crate::portable::PortableError>)->Result<std::borrow::Cow<'a,T>,String>{
        if !self.profile_paths{return Ok(std::borrow::Cow::Borrowed(item));}
        let mut stored=item.clone();
        encode(&self.root,&mut stored).map_err(|e|e.to_string())?;
        Ok(std::borrow::Cow::Owned(stored))
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.json")
    }

    pub fn secrets_path(&self) -> PathBuf {
        self.root.join("secrets.dpapi")
    }

    pub fn tasks_dir(&self) -> PathBuf {
        self.root.join("tasks")
    }

    pub fn drafts_dir(&self) -> PathBuf {
        self.root.join("drafts")
    }

    pub fn waiting_order_path(&self) -> PathBuf {
        self.root.join("waiting_order.json")
    }

    pub fn save_waiting_order(&self, order: &[String]) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(order)
            .map_err(|e| format!("serialize waiting order failed: {e}"))?;
        atomic_write_bytes(&self.waiting_order_path(), &bytes)
    }

    pub fn load_waiting_order(&self) -> Vec<String> {
        fs::read(self.waiting_order_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn task_path(&self, task_id: &str) -> PathBuf {
        self.tasks_dir().join(format!("{task_id}.json"))
    }

    pub fn draft_path(&self, draft_id: &str) -> PathBuf {
        self.drafts_dir().join(format!("{draft_id}.json"))
    }

    pub fn load_or_init_config(&self) -> Result<AppConfig, String> {
        let path = self.config_path();
        let mut changed = !path.exists();
        let mut cfg = match fs::read(&path) {
            Ok(bytes) => {
                let raw_schema = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| v.get("schemaVersion").and_then(|s| s.as_u64()));
                if raw_schema != Some(ghostdl_core::config::CONFIG_SCHEMA_VERSION as u64) {
                    changed = true;
                }
                AppConfig::from_json_with_migration(&bytes)
                    .map_err(|_| "配置文件格式无效，请检查 config.json，原文件已保留".to_string())?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => AppConfig::default(),
            Err(error) => return Err(format!("无法读取配置文件，原文件已保留: {error}")),
        };
        if self.profile_paths{
            crate::portable::decode_config_paths(&self.root,&mut cfg).map_err(|e|e.to_string())?;
        }
        cfg.normalize();

        if cfg.browser.pair_token.trim().len() < 22 {
            cfg.browser.pair_token = win32::generate_url_safe_token(24);
            changed = true;
        }

        let has_hf = self.load_hf_token().is_some();
        if cfg.huggingface.has_token != has_hf {
            cfg.huggingface.has_token = has_hf;
            changed = true;
        }

        if changed {
            self.save_config(&cfg)?;
        }
        Ok(cfg)
    }

    pub fn save_config(&self, config: &AppConfig) -> Result<(), String> {
        let stored=self.encode_paths(config,crate::portable::encode_config_paths)?;
        let bytes = serde_json::to_vec_pretty(stored.as_ref())
            .map_err(|e| format!("serialize config failed: {e}"))?;
        atomic_write_bytes(&self.config_path(), &bytes)
    }

    pub fn load_hf_token(&self) -> Option<String> {
        let raw = fs::read(self.secrets_path()).ok()?;
        if raw.is_empty() {
            return None;
        }
        let plain = win32::dpapi_unprotect(&raw).ok()?;
        let payload = serde_json::from_slice::<SecretStorePayload>(&plain).ok()?;
        payload.hf_token.filter(|s| !s.trim().is_empty())
    }

    pub fn save_hf_token(&self, token: Option<String>) -> Result<(), String> {
        let cleaned = token.and_then(|s| {
            let t = s.trim().to_string();
            (!t.is_empty()).then_some(t)
        });
        let payload = SecretStorePayload { hf_token: cleaned };
        let plain = serde_json::to_vec(&payload)
            .map_err(|e| format!("serialize secret store failed: {e}"))?;
        let protected = win32::dpapi_protect(&plain)?;
        atomic_write_bytes(&self.secrets_path(), &protected)
    }

    pub fn save_task(&self, record: &TaskRecord) -> Result<(), String> {
        let protect = record.options.ftp_login.is_some() || !record.headers.is_empty()
            || record.options.media.as_ref().and_then(|m|m.audio_url.as_deref()).is_some_and(has_private_url)
            || record.options.torrent.as_ref().is_some_and(|t| !t.trackers.is_empty())
            || has_private_url(&record.source_url)
            || record.resolved_url.as_deref().is_some_and(has_private_url);
        let stored=self.encode_paths(record,crate::portable::encode_task_paths)?;
        let bytes = encode_request(stored.as_ref(), protect)
            .map_err(|e| format!("serialize task {} failed: {e}", record.task_id))?;
        atomic_write_bytes(&self.task_path(&record.task_id), &bytes)
    }

    fn read_task(&self, path: &Path) -> Option<TaskRecord> {
        let mut record = decode_request::<TaskRecord>(&fs::read(path).ok()?)?;
        if self.profile_paths {
            crate::portable::decode_task_paths(&self.root, &mut record).ok()?;
        }
        Some(record)
    }

    pub(crate) fn update_category(&self, id: &str, category: Option<String>) -> Result<(), String> {
        let mut record = self.read_task(&self.task_path(id))
            .filter(|record| record.task_id == id)
            .ok_or_else(|| "无法读取任务记录".to_owned())?;
        record.options.category_id = category;
        self.save_task(&record)
    }

    pub fn delete_task(&self, task_id: &str) {
        let _ = fs::remove_file(self.task_path(task_id));
    }

    // HTTP Finalizing is saved only after EOF, disk sync and any hash check.
    // A path or a matching length alone cannot identify a completed download.
    fn recover_http_output(&self, record: &mut TaskRecord) -> bool {
        use crate::outputs::{is_partial, still_owned};
        use ghostdl_core::config::ConflictPolicy;
        use ghostdl_core::filename::{sanitize_windows_filename, unique_filename};

        let Some(stamp) = record.options.output_identity.as_deref() else { return false };
        let Some(size) = record.file_size else { return false };
        if record.output_owned || record.received_bytes != size
            || sanitize_windows_filename(&record.name, &record.task_id) != record.name
            || !is_partial(&record.partial_path, &record.output_folder, &record.task_id, "part")
        {
            return false;
        }
        match record.partial_path.try_exists() {
            Ok(true) => {
                if !still_owned(&record.partial_path, Some(stamp))
                    || !fs::metadata(&record.partial_path).is_ok_and(|m| m.len() == size)
                {
                    return false;
                }
                if record.conflict_policy == ConflictPolicy::Rename && record.output_path().exists() {
                    record.name = unique_filename(&record.output_folder, &record.name);
                    if self.save_task(record).is_err() {
                        return false;
                    }
                }
                // Never overwrite an intervening file on unattended startup.
                if win32::move_file_no_replace(&record.partial_path, &record.output_path()).is_err() {
                    return false;
                }
            }
            Ok(false) => {}
            Err(_) => return false,
        }
        let path = record.output_path();
        still_owned(&path, Some(stamp)) && fs::metadata(path).is_ok_and(|m| m.len() == size)
    }

    pub fn load_and_recover_tasks(&self) -> Vec<TaskRecord> {
        let Ok(entries) = fs::read_dir(self.tasks_dir()) else {
            return Vec::new();
        };
        let mut tasks = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(mut record) = self.read_task(&path) else {
                continue;
            };
            let mut dirty = false;
            let mut retire_progress = false;
            match record.status {
                TaskStatus::Running
                | TaskStatus::Probing
                | TaskStatus::Pausing
                | TaskStatus::Waiting
                | TaskStatus::Canceling => {
                    record.status = TaskStatus::Paused;
                    dirty = true;
                }
                TaskStatus::Finalizing if matches!(record.provider,
                    ProviderKind::Direct | ProviderKind::Github | ProviderKind::HuggingFace
                ) => {
                    if self.recover_http_output(&mut record) {
                        record.status = TaskStatus::Completed;
                        record.output_owned = true;
                        record.completed_at = Some(now_unix_secs());
                        record.last_error = None;
                        retire_progress = true;
                    } else {
                        record.status = TaskStatus::Paused;
                        record.output_owned = false;
                        record.options.output_identity = None;
                    }
                    dirty = true;
                }
                TaskStatus::Finalizing => {
                    if record.output_path().exists() && !record.partial_path.exists() {
                        record.status = TaskStatus::Completed;
                        record.output_owned = true;
                        if record.completed_at.is_none() {
                            record.completed_at = Some(now_unix_secs());
                        }
                        if let Ok(meta) = fs::metadata(record.output_path()) {
                            record.file_size = Some(meta.len());
                            record.received_bytes = meta.len();
                        }
                        let _ = fs::remove_file(&record.progress_path);
                    } else {
                        record.status = TaskStatus::Paused;
                    }
                    dirty = true;
                }
                TaskStatus::Completed => {
                    if record.completed_at.is_none() {
                        record.completed_at = Some(record.updated_at);
                        dirty = true;
                    }
                }
                TaskStatus::Paused | TaskStatus::Failed => {}
            }

            // Recompute received_bytes from validated .ghd sidecar when not completed.
            if record.status != TaskStatus::Completed {
                if let Some(expected_size) = record.file_size {
                    // Even a sequential 200 response can reuse acknowledged
                    // bytes from disk when a server ignores Range.
                    if record.progress_path.exists() {
                        match fs::read(&record.progress_path) {
                            Ok(bytes) => {
                                match decode_and_validate_ghd(
                                    &bytes,
                                    expected_size,
                                    MAX_GHD_SEGMENTS,
                                ) {
                                    Ok(segs) if fs::metadata(&record.partial_path).is_ok_and(|meta| {
                                        segs.iter().all(|s| s.completed() == 0 || s.pos <= meta.len())
                                    }) => {
                                        let completed = total_completed_bytes(&segs);
                                        if record.received_bytes != completed {
                                            record.received_bytes = completed;
                                            dirty = true;
                                        }
                                    }
                                    _ => {
                                        // Corrupt sidecar or missing partial file: reset cached progress.
                                        if record.received_bytes != 0 {
                                            record.received_bytes = 0;
                                            dirty = true;
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                if record.received_bytes != 0 {
                                    record.received_bytes = 0;
                                    dirty = true;
                                }
                            }
                        }
                    } else if record.received_bytes != 0 && (matches!(record.provider,
                        ProviderKind::Direct | ProviderKind::Github | ProviderKind::HuggingFace
                    ) || !record.partial_path.exists()) {
                        // A preallocated HTTP file can have its final length
                        // before a single recoverable byte has been written.
                        record.received_bytes = 0;
                        dirty = true;
                    }
                }
            }

            if dirty {
                let saved = self.save_task(&record);
                if saved.is_ok() && retire_progress {
                    crate::outputs::forget_partial(
                        &record.progress_path, &record.output_folder, &record.task_id, "ghd",
                    );
                }
            }
            tasks.push(record);
        }
        tasks.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        tasks
    }

    pub fn save_draft(&self, draft: &DraftSummary) -> Result<(), String> {
        let stored=self.encode_paths(draft,crate::portable::encode_draft_paths)?;
        let bytes = encode_request(stored.as_ref(), !draft.headers.is_empty() || has_private_url(&draft.url))
            .map_err(|e| format!("serialize draft {} failed: {e}", draft.draft_id))?;
        atomic_write_bytes(&self.draft_path(&draft.draft_id), &bytes)
    }

    pub fn delete_draft(&self, draft_id: &str) {
        let _ = fs::remove_file(self.draft_path(draft_id));
    }

    pub fn load_drafts(&self) -> Vec<DraftSummary> {
        let Ok(entries) = fs::read_dir(self.drafts_dir()) else {
            return Vec::new();
        };
        let mut drafts = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = fs::read(&path)
                && let Some(mut draft) = decode_request::<DraftSummary>(&raw)
                && (!self.profile_paths || crate::portable::decode_draft_paths(&self.root,&mut draft).is_ok())
            {
                drafts.push(draft);
            }
        }
        drafts.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        drafts
    }
}

pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create dir {} failed: {e}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmpfile");
    let tmp_path = parent.join(format!("{file_name}.tmp"));
    {
        let mut file =
            File::create(&tmp_path).map_err(|e| format!("create {} failed: {e}", tmp_path.display()))?;
        file.write_all(data)
            .map_err(|e| format!("write {} failed: {e}", tmp_path.display()))?;
        file.sync_data()
            .map_err(|e| format!("sync {} failed: {e}", tmp_path.display()))?;
    }
    win32::atomic_replace_file(&tmp_path, path)
        .map_err(|e| format!("replace {} failed: {e}", path.display()))
}

pub fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
