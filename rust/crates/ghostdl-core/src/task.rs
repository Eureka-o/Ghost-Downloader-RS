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
    Ftp,
    Ed2k,
    Torrent,
    Zip,
    Media,
}

impl ProviderKind {
    pub fn pack_name(self) -> &'static str {
        match self {
            Self::Direct => "http_pack",
            Self::Github => "github_pack",
            Self::HuggingFace => "huggingface_pack",
            Self::Ftp => "ftp_pack",
            Self::Ed2k => "ed2k_pack",
            Self::Torrent => "bittorrent_pack",
            Self::Zip => "zip_pack",
            Self::Media => "ffmpeg_pack",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "HTTP",
            Self::Github => "GitHub",
            Self::HuggingFace => "HuggingFace",
            Self::Ftp => "FTP",
            Self::Ed2k => "eD2k",
            Self::Torrent => "BitTorrent",
            Self::Zip => "ZIP",
            Self::Media => crate::language::ui("媒体"),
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    #[serde(default)]
    pub options: TransferOptions,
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

#[derive(Clone,Eq,PartialEq,Serialize,Deserialize)]
#[serde(rename_all="camelCase")]
pub struct FtpLogin {
    pub username:String,
    pub password:String,
}
impl std::fmt::Debug for FtpLogin {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { f.write_str("FtpLogin(<redacted>)") }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all="camelCase")]
pub struct MediaOptions {
    pub site_video_format:Option<String>,
    pub site_audio_format:Option<String>,
    pub local_manifest:bool,
    pub audio_url:Option<String>,
    pub format:String,
    pub start_secs:Option<u64>,
    pub end_secs:Option<u64>,
    pub quality:Option<String>,
    pub page:bool,
    pub video_track:Option<u32>,
    pub audio_track:Option<u32>,
    pub subtitle_track:Option<u32>,
    pub live_secs:Option<u64>,
}

#[derive(Clone,Debug,Default,PartialEq,Serialize,Deserialize)]
#[serde(default,rename_all="camelCase")]
pub struct TorrentOptions {
    /// One-based metadata indexes. Empty selects every safe file in the torrent.
    pub files:Vec<u32>,
    pub sequential:bool,
    pub seed_minutes:u32,
    pub seed_ratio:Option<f64>,
    pub upload_bps:Option<u64>,
    pub connections:Option<u32>,
    pub listen_port:Option<u16>,
    pub dht:bool,
    pub trackers:Vec<String>,
    pub save_metadata:bool,
}

/// Transfer options unavailable to browser handoffs. The daemon derives auto_directory.
#[derive(Debug,Default,Clone,PartialEq,Serialize,Deserialize)]
#[serde(default,rename_all="camelCase")]
pub struct TransferOptions {
    /// While Finalizing this identifies the synced file about to be renamed.
    /// Only output_owned grants ownership of a published output.
    #[serde(skip_serializing_if="Option::is_none")]
    pub output_identity: Option<String>,
    #[serde(skip_serializing_if="Option::is_none")]
    pub proxy: Option<crate::config::ProxyConfig>,
    pub verify_existing:bool,
    pub auto_directory:bool,
    #[serde(skip_serializing_if="Option::is_none")]
    pub category_id:Option<String>,
    #[serde(skip_serializing_if="Option::is_none")]
    pub ftp_login:Option<FtpLogin>,
    #[serde(skip_serializing_if="Option::is_none")]
    pub sha256:Option<String>,
    #[serde(skip_serializing_if="Option::is_none")]
    pub media:Option<MediaOptions>,
    #[serde(skip_serializing_if="Option::is_none")]
    pub zip_entry:Option<String>,
    #[serde(skip_serializing_if="Option::is_none")]
    pub torrent:Option<TorrentOptions>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all="camelCase")]
pub struct TransferEdit {
    pub url:String,
    pub workers:u16,
    pub resume:bool,
    #[serde(default)]
    pub headers:BTreeMap<String,String>,
    #[serde(default)]
    pub proxy:Option<crate::config::ProxyConfig>,
    #[serde(default)]
    pub ftp_login:Option<FtpLogin>,
    #[serde(default)]
    pub clear_login:bool,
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
    #[serde(default)]
    pub live_recording:bool,
    #[serde(default)]
    pub open_when_done:bool,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub proxy:Option<crate::config::ProxyConfig>,
    pub task_id: TaskId,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub category_id:Option<String>,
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
    #[serde(default)]
    pub pinned:bool,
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
pub struct CatalogItem {
    pub url:String,
    pub relative_path:String,
    pub size:Option<u64>,
    pub sha256:Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub padding: bool,
    /// Present on the first row of a multi-file torrent catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_root: Option<String>,
}

#[derive(Clone,Debug,Eq,PartialEq,Serialize,Deserialize)]
#[serde(rename_all="camelCase")]
pub struct MirrorProbeResult {
    pub site: String,
    pub ok: bool,
    pub latency_ms: Option<u64>,
    pub status_code: Option<u16>,
    pub error: Option<String>,
}
