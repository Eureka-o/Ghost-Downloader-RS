use crate::config::{AppConfig, ConflictPolicy};
use crate::task::{
    CreateTaskSpec, DraftId, DraftSummary, MirrorProbeResult, ProbeResult, ProviderKind,
    RequestId, TaskAction, TaskError, TaskId, TaskSummary,
};
use crate::MAX_IPC_FRAME_BYTES;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone,Copy,Debug,Eq,PartialEq,Serialize,Deserialize)]
#[serde(rename_all="camelCase")]
pub enum Handler{Torrent,Magnet,Ed2k,App}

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

pub fn agent_ipc_pipe_name() -> String {
    format!("{}.Agent", default_ipc_pipe_name())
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
    Panel,
}

/// Compact, path-free subscription for clients that only present the queue.
#[derive(Clone,Debug,PartialEq,Serialize,Deserialize)]
#[serde(rename_all="camelCase")]
pub struct PanelTask {
    pub id:String,
    pub name:String,
    pub status:crate::task::TaskStatus,
    pub received_bytes:u64,
    pub file_size:Option<u64>,
    pub speed_bps:u64,
    pub active_workers:u16,
    pub eta_secs:Option<u64>,
    pub provider:String,
    pub can_open_folder:bool,
    pub can_pause:bool,
}

#[derive(Clone,Serialize,Deserialize)]
#[serde(tag="kind",content="value",rename_all="snake_case",deny_unknown_fields)]
pub enum PanelAction {
    Add(Vec<String>),Pause(String),Resume(String),ShowFolder(String),PauseAll,ResumeAll,OpenManager,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum UiRoute {
    Main,
    NewTask,
    Draft(DraftId),
    Clipboard,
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
    #[serde(default)]
    pub idle_secs: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientFrame {
    pub version: u16,
    pub request_id: u64,
    pub command: IpcClientMsg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentKeepAlive {
    Auto,
    Session,
    Exit,
    Seconds(u16),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub running: bool,
    pub host_detected: bool,
    pub policy: String,
    pub idle_seconds: Option<u64>,
    pub remaining_seconds: Option<u64>,
    pub busy: bool,
    pub other_holds: usize,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all_fields = "camelCase")]
pub enum IpcClientMsg {
    Hello {
        client_id: String,
        role: ClientRole,
    },
    AgentHello {
        session: String,
        keep_alive: Option<AgentKeepAlive>,
        submitting: bool,
    },
    GetState,
    /// Only changes inspections and transfers on this launcher connection.
    LauncherProxy { direct: bool },
    StorageStatus,
    SwitchStorage{portable:bool,migrate:bool},
    Panel(PanelAction),
    Site(crate::site::SiteRequest),
    Upgrade(crate::upgrade::UpgradeRequest),
    ClipboardHint,
    UseClipboard,
    Associations{change:Option<(Handler,bool)>},
    Diagnostics{directory:Option<PathBuf>},
    CheckUpdate {
        #[serde(default)]
        manual: bool,
    },
    CreateTask(CreateTaskSpec),
    CreateTransfer { spec:CreateTaskSpec,options:crate::task::TransferOptions },
    ListTorrent { url:String },
    ListArchive { url:String, #[serde(default)] headers:BTreeMap<String,String> },
    InspectMedia {url:String, options:crate::task::MediaOptions},
    RuntimeStatus,
    ToolsStatus,
    StartTool{tool:crate::tools::ToolId,action:crate::tools::ToolAction},
    CancelTool{operation_id:u64},
    ListFiles { url:String, #[serde(default)] ftp_login:Option<crate::task::FtpLogin> },
    ProbeFtp { url:String, #[serde(default)] ftp_login:Option<crate::task::FtpLogin> },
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
        #[serde(default)]
        category_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        torrent_files: Option<Vec<u32>>,
    },
    PinDraft{draft_id:DraftId,pinned:bool},
    DismissDraft {
        draft_id: DraftId,
    },
    TaskAction {
        task_id: TaskId,
        action: TaskAction,
    },
    HashFile {
        task_id: TaskId,
    },
    Checksums { task_id: TaskId },
    StopChecksums { task_id: TaskId },
    EditTransfer { task_id:TaskId,expected_generation:u64,edit:crate::task::TransferEdit },
    OpenWhenDone { task_id:TaskId, enabled:bool },
    BatchAction { task_ids: Vec<TaskId>, action:TaskAction },
    SetCategory { task_ids:Vec<TaskId>, category_id:Option<String> },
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
    Schedule {action:String, path:Option<PathBuf>, delay_seconds:u16},
    CancelSchedule,
    ScheduleStatus,
    RpcStatus,
    ConfigureRpc { enabled:bool, port:u16, #[serde(default)] secret:Option<String> },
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
    AgentStatus(AgentStatus),
    State(AppState),
    Site(crate::site::SiteReply),
    Upgrade(crate::upgrade::UpgradeReply),
    ClipboardHint(bool),
    ClipboardLink(Option<String>),
    Associations{available:bool,conflicted:bool,selected:Vec<Handler>},
    Diagnostics{lines:Vec<String>,saved:bool},
    StorageStatus{portable:bool,switchable:bool,directory:std::path::PathBuf},
    PanelState{tasks:Vec<PanelTask>,total_speed_bps:u64,active_count:usize},
    PanelAdded{accepted:usize,requested:usize},
    Ack,
    Created {
        task_id: TaskId,
        drafted: bool,
        #[serde(default)]
        draft_id: Option<DraftId>,
    },
    HashProgress {task_id:TaskId,percent:u8},
    Checksums {task_id:TaskId,values:BTreeMap<String,String>},
    FileHash {
        task_id: TaskId,
        sha256: String,
    },
    UpdateStatus {
        checked_at: i64,
        latest: Option<String>,
    },
    ScheduleStatus {action:String, path:Option<PathBuf>, remaining:Option<u16>},
    RpcStatus { enabled:bool, port:u16, running:bool },
    TokenRegenerated {
        token: String,
    },
    ProbeResult(ProbeResult),
    FileCatalog(Vec<crate::task::CatalogItem>),
    MediaInfo{duration_millis:Option<u64>,tracks:Vec<String>},
    RuntimeStatus{directory:PathBuf,tools:BTreeMap<String,bool>},
    ToolsStatus{status:crate::tools::ToolStatus,latest:Option<crate::tools::ToolOperation>},
    ToolOperation(crate::tools::ToolOperation),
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
