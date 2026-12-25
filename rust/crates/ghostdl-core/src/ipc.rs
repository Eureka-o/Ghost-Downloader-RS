use crate::config::{AppConfig, ConflictPolicy};
use crate::task::{
    CreateTaskSpec, DraftId, DraftSummary, MirrorProbeResult, ProbeResult, ProviderKind,
    RequestId, TaskAction, TaskError, TaskId, TaskSummary,
};
use crate::MAX_IPC_FRAME_BYTES;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const DAEMON_MUTEX_NAME: &str = "Local\\GhostDownloaderRS.Daemon";
pub const UI_MUTEX_NAME: &str = "Local\\GhostDownloaderRS.UI";

pub fn default_ipc_pipe_name() -> String {
    let raw_user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_string());
    let clean: String = raw_user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(32)
        .collect();
    let tag = if clean.is_empty() { "user" } else { &clean };
    format!(r"\\.\pipe\GhostDownloaderRS.Ipc.{tag}")
}

pub fn encode_ipc_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let payload = serde_json::to_vec(value).map_err(|e| format!("ipc serialize error: {e}"))?;
    if payload.is_empty() || payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(format!("invalid ipc frame size: {}", payload.len()));
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn validate_ipc_frame_len(len: u32) -> Result<usize, String> {
    let len = len as usize;
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        return Err(format!("invalid ipc frame length: {len}"));
    }
    Ok(len)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    Ui,
    Launcher,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum UiRoute {
    Main,
    NewTask,
    Draft(DraftId),
    Pair(RequestId),
    Settings,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRoute {
    pub route_id: u64,
    pub route: UiRoute,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairRequestView {
    pub handle: String,
    pub request_id: RequestId,
    pub peer_address: String,
    pub extension_version: String,
    pub client_kind: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenStatus {
    Disabled,
    Listening,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSessionView {
    pub install_type: String,
    pub version: String,
    pub client_kind: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenState {
    pub status: ListenStatus,
    pub port: Option<u16>,
    pub ipv6_enabled: bool,
    pub connected_clients: usize,
    #[serde(default)]
    pub sessions: Vec<BrowserSessionView>,
    #[serde(default)]
    pub error: Option<String>,
}

impl Default for ListenState {
    fn default() -> Self {
        Self {
            status: ListenStatus::Disabled,
            port: None,
            ipv6_enabled: false,
            connected_clients: 0,
            sessions: Vec::new(),
            error: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppState {
    pub daemon_id: String,
    pub app_version: String,
    pub config: AppConfig,
    pub config_revision: u64,
    pub tasks: Vec<TaskSummary>,
    #[serde(default)]
    pub waiting_order: Vec<TaskId>,
    pub pending_pair: Option<PairRequestView>,
    pub drafts: Vec<DraftSummary>,
    pub listen_state: ListenState,
    pub pending_routes: Vec<PendingRoute>,
    pub total_speed_bps: u64,
    pub active_count: usize,
    #[serde(default)]
    pub github_sites: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientFrame {
    pub version: u16,
    pub request_id: u64,
    pub command: IpcClientMsg,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all_fields = "camelCase")]
pub enum IpcClientMsg {
    Hello {
        client_id: String,
        role: ClientRole,
    },
    GetState,
    CreateTask(CreateTaskSpec),
    ProbeUrl {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    ConfirmDraft {
        draft_id: DraftId,
        filename: String,
        folder: PathBuf,
        workers: u16,
        #[serde(default = "default_true")]
        auto_start: bool,
        #[serde(default)]
        conflict_policy: Option<ConflictPolicy>,
        #[serde(default)]
        headers: Option<BTreeMap<String, String>>,
    },
    DismissDraft {
        draft_id: DraftId,
    },
    TaskAction {
        task_id: TaskId,
        action: TaskAction,
    },
    MoveToFront {
        task_ids: Vec<TaskId>,
    },
    PauseAll,
    ResumeAll,
    ApprovePair {
        handle: String,
    },
    RejectPair {
        handle: String,
    },
    RegenerateToken,
    SetHfToken {
        token: Option<String>,
    },
    SaveConfig {
        expected_revision: u64,
        config: AppConfig,
    },
    ProbeMirrors {
        provider: ProviderKind,
    },
    ShowOrFocusUi {
        route: UiRoute,
    },
    OpenUrls {
        urls: Vec<String>,
    },
    RouteHandled {
        route_id: u64,
    },
    ShutdownDaemon,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerFrame {
    pub version: u16,
    pub request_id: Option<u64>,
    pub revision: u64,
    pub message: IpcServerMsg,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToastLevel {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all_fields = "camelCase")]
pub enum IpcServerMsg {
    HelloAck {
        daemon_id: String,
        app_version: String,
    },
    State(AppState),
    Ack,
    Created {
        task_id: TaskId,
        drafted: bool,
        #[serde(default)]
        draft_id: Option<DraftId>,
    },
    TokenRegenerated {
        token: String,
    },
    ProbeResult(ProbeResult),
    MirrorResults {
        provider: ProviderKind,
        results: Vec<MirrorProbeResult>,
    },
    TaskSnapshot {
        tasks: Vec<TaskSummary>,
        #[serde(default)]
        waiting_order: Vec<TaskId>,
        total_speed_bps: u64,
        active_count: usize,
    },
    PairRequestChanged(Option<PairRequestView>),
    DraftsChanged(Vec<DraftSummary>),
    ListenStateChanged(ListenState),
    ConfigChanged {
        config: AppConfig,
        revision: u64,
    },
    ShowOrFocusUi {
        route_id: u64,
        route: UiRoute,
    },
    Toast {
        level: ToastLevel,
        message: String,
    },
    Error(TaskError),
    ShuttingDown,
}
