use crate::browser::BrowserTaskStatus;
use crate::config::ConflictPolicy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub type TaskId = String;
pub type DraftId = String;
pub type RequestId = String;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Waiting,
    Probing,
    Running,
    Pausing,
    Paused,
    Finalizing,
    Completed,
    Failed,
    Canceling,
}

impl TaskStatus {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Probing | Self::Running | Self::Pausing | Self::Finalizing
        )
    }

    pub fn is_transferring(self) -> bool {
        matches!(self, Self::Probing | Self::Running | Self::Finalizing)
    }

    pub fn to_browser_status(self) -> BrowserTaskStatus {
        match self {
            Self::Waiting | Self::Probing => BrowserTaskStatus::Waiting,
            Self::Running | Self::Pausing | Self::Finalizing | Self::Canceling => {
                BrowserTaskStatus::Running
            }
            Self::Paused => BrowserTaskStatus::Paused,
            Self::Completed => BrowserTaskStatus::Completed,
            Self::Failed => BrowserTaskStatus::Failed,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Direct,
    Github,
    HuggingFace,
}

impl ProviderKind {
    pub fn pack_name(self) -> &'static str {
        match self {
            Self::Direct => "http_pack",
            Self::Github => "github_pack",
            Self::HuggingFace => "huggingface_pack",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "HTTP",
            Self::Github => "GitHub",
            Self::HuggingFace => "HuggingFace",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntityValidator {
    #[serde(default)]
    pub strong_etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default)]
    pub http_status: Option<u16>,
}

impl TaskError {
    pub fn permanent(code: impl Into<String>, message: impl Into<String>, status: Option<u16>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
            http_status: status,
        }
    }

    pub fn retryable(code: impl Into<String>, message: impl Into<String>, status: Option<u16>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: true,
            http_status: status,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    pub schema_version: u32,
    pub task_id: TaskId,
    pub generation: u64,

    pub source_url: String,
    #[serde(default)]
    pub resolved_url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub provider: ProviderKind,

    pub name: String,
    pub output_folder: PathBuf,
    pub partial_path: PathBuf,
    pub progress_path: PathBuf,

    pub status: TaskStatus,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub completed_at: Option<i64>,

    pub file_size: Option<u64>,
    pub received_bytes: u64,
    pub supports_range: bool,
    pub requested_workers: u16,
    #[serde(default)]
    pub has_explicit_name: bool,
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
    /// True only once this task has actually produced or replaced its final output file.
    #[serde(default)]
    pub output_owned: bool,
    #[serde(default)]
    pub validator: EntityValidator,

    #[serde(default)]
    pub pinned_revision: Option<String>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub active_route: String,
    #[serde(default)]
    pub checkpoint_generation: u64,
    #[serde(default)]
    pub last_error: Option<TaskError>,
}

impl TaskRecord {
    pub fn output_path(&self) -> PathBuf {
        self.output_folder.join(&self.name)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentView {
    pub start: u64,
    pub pos: u64,
    pub end: u64,
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSummary {
    pub task_id: TaskId,
    pub name: String,
    pub source_url: String,
    pub output_path: PathBuf,
    pub output_folder: PathBuf,
    pub provider: ProviderKind,
    pub status: TaskStatus,
    /// Percentage in [0.0, 100.0].
    pub progress: f64,
    pub received_bytes: u64,
    /// Total known size in bytes (`None` if unknown).
    pub file_size: Option<u64>,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub active_workers: u16,
    #[serde(default)]
    pub requested_workers: u16,
    #[serde(default)]
    pub generation: u64,
    pub supports_range: bool,
    pub can_pause: bool,
    pub can_open_file: bool,
    pub can_open_folder: bool,
    pub created_at: i64,
    #[serde(default)]
    pub completed_at: Option<i64>,
    #[serde(default)]
    pub active_route: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub segments: Vec<SegmentView>,
    #[serde(default)]
    pub last_error: Option<TaskError>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftSummary {
    pub draft_id: DraftId,
    pub task_id: TaskId,
    pub url: String,
    pub suggested_name: String,
    pub output_folder: PathBuf,
    pub file_size: Option<u64>,
    pub supports_range: bool,
    pub workers: u16,
    pub provider: ProviderKind,
    pub source: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub reason: Option<String>,
    pub created_at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskSpec {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub folder: Option<PathBuf>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub workers: Option<u16>,
    #[serde(default)]
    pub conflict_policy: Option<ConflictPolicy>,
    #[serde(default)]
    pub draft_id: Option<DraftId>,
    #[serde(default = "default_auto_start_task")]
    pub auto_start: bool,
}

fn default_auto_start_task() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAction {
    TogglePause,
    Pause,
    Resume,
    Cancel,
    Remove,
    Redownload,
    OpenFile,
    OpenFolder,
}

impl TaskAction {
    pub const ALL_WIRE_NAMES: [&'static str; 6] = [
        "toggle_pause",
        "cancel",
        "remove",
        "redownload",
        "open_file",
        "open_folder",
    ];
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub original_url: String,
    pub final_url: String,
    pub filename: String,
    pub file_size: Option<u64>,
    pub supports_range: bool,
    pub provider: ProviderKind,
    pub active_route: String,
    #[serde(default)]
    pub strong_etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub pinned_revision: Option<String>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorProbeResult {
    pub site: String,
    pub ok: bool,
    pub latency_ms: Option<u64>,
    pub status_code: Option<u16>,
    pub error: Option<String>,
}
