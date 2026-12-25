use crate::win32;
use ghostdl_core::config::AppConfig;
use ghostdl_core::segment::{decode_and_validate_ghd, total_completed_bytes};
use ghostdl_core::task::{DraftSummary, TaskRecord, TaskStatus};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_GHD_SEGMENTS: usize = 512;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SecretStorePayload {
    #[serde(default)]
    hf_token: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Storage {
    root: PathBuf,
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
        Ok(Self { root })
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
                AppConfig::from_json_with_migration(&bytes).unwrap_or_default()
            }
            Err(_) => AppConfig::default(),
        };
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
        let bytes = serde_json::to_vec_pretty(config)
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
        let bytes = serde_json::to_vec_pretty(record)
            .map_err(|e| format!("serialize task {} failed: {e}", record.task_id))?;
        atomic_write_bytes(&self.task_path(&record.task_id), &bytes)
    }

    pub fn delete_task(&self, task_id: &str) {
        let _ = fs::remove_file(self.task_path(task_id));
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
            let Ok(raw) = fs::read(&path) else {
                continue;
            };
            let Ok(mut record) = serde_json::from_slice::<TaskRecord>(&raw) else {
                continue;
            };

            let mut dirty = false;
            match record.status {
                TaskStatus::Running
                | TaskStatus::Probing
                | TaskStatus::Pausing
                | TaskStatus::Waiting
                | TaskStatus::Canceling => {
                    record.status = TaskStatus::Paused;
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
                    if record.supports_range && record.progress_path.exists() {
                        match fs::read(&record.progress_path) {
                            Ok(bytes) => {
                                match decode_and_validate_ghd(
                                    &bytes,
                                    expected_size,
                                    MAX_GHD_SEGMENTS,
                                ) {
                                    Ok(segs) if record.partial_path.exists() => {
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
                    } else if !record.partial_path.exists() && record.received_bytes != 0 {
                        record.received_bytes = 0;
                        dirty = true;
                    }
                }
            }

            if dirty {
                let _ = self.save_task(&record);
            }
            tasks.push(record);
        }
        tasks.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        tasks
    }

    pub fn save_draft(&self, draft: &DraftSummary) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(draft)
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
            if let Ok(raw) = fs::read(&path) {
                if let Ok(draft) = serde_json::from_slice::<DraftSummary>(&raw) {
                    drafts.push(draft);
                }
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
