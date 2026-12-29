#[path = "transfers.rs"]
mod transfers;
#[path="edit_transfer.rs"] mod edit_transfer;
#[path="rpc_control.rs"]
mod rpc_control;
#[path="management.rs"]
mod management;
#[path="completion.rs"]
mod completion;
#[path="download_panel.rs"]
mod download_panel;
#[path="profile_control.rs"] mod profile_control;
#[path="site_control.rs"] mod site_control;
#[path="tool_control.rs"] mod tool_control;
#[path="upgrade_control.rs"] mod upgrade_control;
#[path="diagnostics.rs"] mod diagnostics;
#[path="association_control.rs"] mod association_control;
use crate::browser_ws::{
    BrowserWsHandle, WsCommand, WsSessionRegistry, WsTaskAction, constant_time_eq, start_browser_ws,
    start_browser_ws_on_port,
};
use crate::engine::{EngineEvent, GlobalLimiter, TaskRunContext, TransferFiles, run_download_with_probe};
use crate::scheduler::ConnectionPool;
use crate::http::{HttpClients, HttpProbe, parse_http_url};
use crate::ipc_server::{IpcCommand, IpcUiRegistry, run_ipc_server};
use crate::providers::{detect_provider, probe_github_mirrors, probe_hf_mirrors, probe_planned_url};
use crate::storage::{Storage, now_unix_secs};
use crate::win32::{self, TrayCommand, TrayHandle};
use ghostdl_core::browser::{
    BrowserPayload, BrowserServerMsg, BrowserTaskSummary, CreateTaskResultStatus,
};
use ghostdl_core::config::{AppConfig, ConflictPolicy, GITHUB_SITES, ProxyConfig, ProxyMode};
use ghostdl_core::filename::{
    extract_url_basename, preserve_title_suffix, sanitize_windows_filename, unique_filename,
};
use ghostdl_core::ipc::{
    AppState, BrowserSessionView, IpcClientMsg, IpcServerMsg, ListenState, ListenStatus,
    PairRequestView, PendingRoute, UiRoute,
};
use ghostdl_core::task::{
    CreateTaskSpec, DraftId, DraftSummary, ProviderKind, SegmentView, TaskAction, TaskError,
    TaskId, TaskRecord, TaskStatus, TaskSummary,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const IDLE_OPTIMIZE_DELAY: Duration = Duration::from_secs(15);
const SNAPSHOT_THROTTLE: Duration = Duration::from_millis(200);
const PAIR_TIMEOUT: Duration = Duration::from_secs(120);
const HANDOFF_GRACE: Duration = Duration::from_secs(30);
const TASK_SCHEMA_VERSION: u32 = 1;

pub struct CoordinatorOptions {
    pub data_dir: PathBuf,
    pub pipe_name: String,
    pub enable_ui_launch: bool,
    pub enable_autostart_sync: bool,
    pub agent_mode: bool,
    pub auto_exit_override: Option<bool>,
    pub idle_exit_override: Option<Duration>,
    pub ws_port_override: Option<u16>,
    pub startup_route: Option<UiRoute>,
    pub startup_urls: Vec<String>,
    pub tray_rx: Option<mpsc::UnboundedReceiver<TrayCommand>>,
    pub tray_handle: Option<TrayHandle>,
    pub shutdown_token: CancellationToken,
}

enum UiLaunchState {
    Absent,
    Starting {
        child: std::process::Child,
    },
    Connected {
        child: Option<std::process::Child>,
        first_live_route: u64,
    },
    Closing {
        child: Option<std::process::Child>,
        started_at: Instant,
        relaunch_after_close: bool,
    },
}

impl UiLaunchState {
    fn disconnected(self, pending: &[PendingRoute]) -> Self {
        let Self::Connected { mut child, first_live_route } = self else {
            return self;
        };
        // Qt stops handling routes while it flushes settings, before IPC closes.
        // Retry only requests sent during this connection. Replaying the initial
        // snapshot on every disconnect would restart a crashing UI indefinitely.
        let relaunch_after_close = pending.iter().any(|request| {
            request.route_id >= first_live_route
                && matches!(request.route, UiRoute::Main | UiRoute::Settings | UiRoute::NewTask | UiRoute::Draft(_))
        });
        if relaunch_after_close || child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None))) {
            Self::Closing { child, started_at: Instant::now(), relaunch_after_close }
        } else {
            Self::Absent
        }
    }
}

#[derive(Default)]
struct LauncherState {
    proxy: Option<ProxyConfig>,
    probe: Option<ProbeHandoff>,
}

// CLI add first inspects the URL, then submits on the same connection.
// The client cannot supply the result. Keep only the last daemon probe,
// briefly, and consume it once for an immediately scheduled direct transfer.
struct ProbeHandoff {
    until: Arc<OnceLock<Instant>>,
    result: oneshot::Receiver<(AppConfig, HttpProbe)>,
}

impl ProbeHandoff {
    fn expired(&self, now: Instant) -> bool {
        self.until.get().is_some_and(|deadline| *deadline <= now)
    }

    fn take(mut self, config: &AppConfig, task: &TaskRecord) -> Option<HttpProbe> {
        if self.expired(Instant::now()) || task.provider != ProviderKind::Direct
            || !task.headers.is_empty()
        {
            return None;
        }
        let (previous, probe) = self.result.try_recv().ok()?;
        (&previous.proxy == task.options.proxy.as_ref().unwrap_or(&config.proxy)
            && previous.network == config.network
            && probe.info.provider == ProviderKind::Direct
            && probe.info.original_url == task.source_url
            && parse_http_url(&task.source_url).is_ok_and(|url| url.as_str() == probe.info.final_url))
            .then_some(probe)
    }
}

struct TaskEntry {
    record: TaskRecord,
    files: TransferFiles,
    pending_redownload: bool,
    edit:Option<edit_transfer::Pending>,
    open_when_done:bool,
    handoff_at: Option<Instant>,
    cancel: Option<CancellationToken>,
    join: Option<tokio::task::JoinHandle<()>>,
    speed_bps: u64,
    active_workers: u16,
    segments: Vec<SegmentView>,
}

impl TaskEntry {
    fn from_record(record: TaskRecord) -> Self {
        let files = TransferFiles::default();
        if record.output_owned {
            files.restore_output(record.output_path(),record.options.output_identity.clone());
        }
        Self {
            record,
            files,
            pending_redownload: false,
            edit:None,
            open_when_done:false,
            handoff_at: None,
            cancel: None,
            join: None,
            speed_bps: 0,
            active_workers: 0,
            segments: Vec::new(),
        }
    }

    fn apply_record(&mut self,mut record:TaskRecord){
        // An FTP worker deliberately strips credentials from every event.
        record.options.ftp_login=self.record.options.ftp_login.take();
        record.options.category_id=match self.files.category_override(){
            Some(choice)=>choice,
            None=>record.options.category_id,
        };
        if record.output_owned {record.options.output_identity=self.files.identity();}
        self.record=record;
    }

    fn progress(&self) -> f64 {
        if self.record.status == TaskStatus::Completed {
            return 100.0;
        }
        // The last byte can arrive before validation and the final rename.
        // CLI consumers round to one decimal place.
        match self.record.file_size {
            Some(total) if total > 0 => {
                (self.record.received_bytes as f64 / total as f64 * 100.0).min(99.9)
            }
            _ => 0.0,
        }
    }

    fn can_pause(&self) -> bool {
        matches!(
            self.record.status,
            TaskStatus::Waiting | TaskStatus::Probing | TaskStatus::Running | TaskStatus::Paused | TaskStatus::Failed
        )
    }

    fn file_actions(&self, path: &Path) -> (bool, bool) {
        let available = path.exists();
        (self.record.status == TaskStatus::Completed && available,
         available || self.record.output_folder.exists())
    }

    /// Browser panels only get display data. In particular, never clone a URL,
    /// authentication headers, per-range progress or errors for their snapshots.
    fn to_browser_summary(&self) -> BrowserTaskSummary {
        let r = &self.record;
        let (can_open_file, can_open_folder) = self.file_actions(&r.output_path());
        BrowserTaskSummary {
            open_when_done:self.open_when_done,
            task_id: r.task_id.clone(),
            name: r.name.clone(),
            status: r.status.to_browser_status(),
            progress: (self.progress() * 100.0).round() / 100.0,
            received_bytes: r.received_bytes,
            file_size: r.file_size.unwrap_or(0),
            speed: self.speed_bps,
            created_at: r.created_at,
            can_pause: self.can_pause(),
            can_open_file,
            can_open_folder,
            pack_name: r.provider.pack_name().to_string(),
        }
    }

    fn to_summary(&self) -> TaskSummary {
        let progress = self.progress();
        let eta_secs = match (self.record.file_size, self.speed_bps) {
            (Some(total), spd)
                if spd > 0
                    && total > self.record.received_bytes
                    && self.record.status == TaskStatus::Running =>
            {
                Some((total - self.record.received_bytes) / spd)
            }
            _ => None,
        };
        let output_path = self.record.output_path();
        let can_pause = self.can_pause();
        let (can_open_file, can_open_folder) = self.file_actions(&output_path);

        TaskSummary {
            live_recording:self.record.options.media.as_ref().is_some_and(|v|v.live_secs.is_some()),
            open_when_done:self.open_when_done,proxy:self.record.options.proxy.clone(),
            category_id:self.record.options.category_id.clone(),
            task_id: self.record.task_id.clone(),
            name: self.record.name.clone(),
            source_url: self.record.source_url.clone(),
            output_path,
            output_folder: self.record.output_folder.clone(),
            provider: self.record.provider,
            status: self.record.status,
            progress,
            received_bytes: self.record.received_bytes,
            file_size: self.record.file_size,
            speed_bps: self.speed_bps,
            eta_secs,
            active_workers: self.active_workers,
            requested_workers: self.record.requested_workers,
            generation: self.record.generation,
            supports_range: self.record.supports_range,
            can_pause,
            can_open_file,
            can_open_folder,
            created_at: self.record.created_at,
            completed_at: self.record.completed_at,
            active_route: self.record.active_route.clone(),
            headers: self.record.headers.clone(),
            segments: self.segments.clone(),
            last_error: self.record.last_error.clone(),
        }
    }
}

struct PendingPairState {
    handle: String,
    session_id: u64,
    generation: u64,
    request_id: String,
    peer_address: String,
    extension_version: String,
    client_kind: String,
    reply_tx: Option<oneshot::Sender<BrowserServerMsg>>,
}

impl PendingPairState {
    fn to_view(&self) -> PairRequestView {
        PairRequestView {
            handle: self.handle.clone(),
            request_id: self.request_id.clone(),
            peer_address: self.peer_address.clone(),
            extension_version: self.extension_version.clone(),
            client_kind: self.client_kind.clone(),
        }
    }
}

pub struct DaemonCoordinator {
    daemon_id: String,
    pipe_name: String,
    data_dir: PathBuf,
    storage: Storage,
    config: AppConfig,
    config_revision: u64,
    state_revision: Arc<AtomicU64>,
    clients: Option<HttpClients>,
    // Keep one alternate pool so repeated direct mirror calls share connections.
    alternate_clients: Option<(ProxyConfig, HttpClients)>,
    hf_token: Option<String>,
    limiter: Arc<GlobalLimiter>,
    worker_budget: Arc<ConnectionPool>,

    tasks: BTreeMap<TaskId, TaskEntry>,
    pending_queue: VecDeque<TaskId>,
    drafts: BTreeMap<DraftId, DraftSummary>,
    pending_pair: Option<PendingPairState>,
    next_pair_gen: u64,

    listen_state: ListenState,
    ws_handle: Option<BrowserWsHandle>,
    ws_sessions: WsSessionRegistry,
    ws_cmd_tx: mpsc::UnboundedSender<WsCommand>,
    ws_port_override: Option<u16>,

    panels:IpcUiRegistry,
    ui_clients: IpcUiRegistry,
    ui_launch_state: UiLaunchState,
    pending_routes: Vec<PendingRoute>,
    next_route_id: u64,

    engine_tx: mpsc::UnboundedSender<EngineEvent>,
    shutdown_token: CancellationToken,
    shutting_down_sent: bool,
    enable_ui_launch: bool,
    enable_autostart_sync: bool,
    tray_handle: Option<TrayHandle>,

    idle_since: Option<Instant>,
    idle_optimized: bool,
    keep_awake: bool,
    auto_exit_override: Option<bool>,
    launchers: BTreeMap<u64, LauncherState>,
    agent_lifetimes: Option<crate::agent::Lifetimes>,
    idle_exit_override: Option<Duration>,
    idle_exit_since: Option<Instant>,
    daemon_idle_since: Option<Instant>,
    last_rpc_running: bool,
    snapshot_dirty: bool,
    last_snapshot_at: Instant,
    pair_timeout_tx: mpsc::UnboundedSender<(String, u64)>,
    update_tx: mpsc::UnboundedSender<(u64, String)>,
    updates: crate::updates::Updates,
    hash_slot: Arc<tokio::sync::Semaphore>,
    hash_job:Option<(String,CancellationToken)>,
    completion:completion::Completion,
    upgrade:upgrade_control::UpgradeState,
    clipboard:Option<(String,Instant)>,
    allow_registration:bool,
    notifications:crate::notifications::Notifications,
    tool_manager:std::sync::OnceLock<crate::tool_manager::ToolManager>,
    batching:bool,
    removals:tokio::task::JoinSet<Result<(),String>>,
}

pub async fn run_daemon(opts: CoordinatorOptions) -> Result<Option<u16>, String> {
    let profile=if opts.enable_autostart_sync{
        let exe=std::env::current_exe().map_err(|e|e.to_string())?;
        Some(crate::portable::resolve(&exe,&opts.data_dir).map_err(|e|e.to_string())?)
    }else{None};
    let storage=match &profile{
        Some(p)=>Storage::for_profile(p)?,
        None=>Storage::open(opts.data_dir.clone())?,
    };
    let mut config = storage.load_or_init_config()?;
    if opts.agent_mode {
        config.browser.enabled = false;
        config.clipboard_suggestions = false;
        config.download_panel = false;
        config.notify_complete = false;
        config.notify_failure = false;
    }
    ghostdl_core::language::select(&config.language);
    if let Some(tray) = &opts.tray_handle {
        tray.set_theme(config.theme);
        tray.set_visible(!config.hide_tray_icon);
        tray.monitor_clipboard(opts.enable_autostart_sync && config.clipboard_suggestions);
    }
    let hf_token = storage.load_hf_token();
    // Do not initialize TLS, system proxy discovery or connection pools for an idle tray.
    HttpClients::validate(&config.proxy)?;
    let clients = None;
    let limiter = Arc::new(GlobalLimiter::new(config.effective_speed_limit_bps()));
    let worker_budget = Arc::new(ConnectionPool::new(config.max_global_workers as usize));

    let daemon_id = win32::generate_id("dmn");
    let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel::<IpcCommand>();
    let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<WsCommand>();
    let (engine_tx, mut engine_rx) = mpsc::unbounded_channel::<EngineEvent>();
    let (pair_timeout_tx, mut pair_timeout_rx) = mpsc::unbounded_channel::<(String, u64)>();

    let (update_tx, mut update_rx) = mpsc::unbounded_channel::<(u64, String)>();
    let mut tasks = BTreeMap::new();
    for rec in storage.load_and_recover_tasks() {
        if config.clean_missing && management::missing(&rec){
            storage.delete_task(&rec.task_id);
            continue;
        }
        tasks.insert(rec.task_id.clone(), TaskEntry::from_record(rec));
    }
    let mut drafts = BTreeMap::new();
    let mut pending_routes = Vec::new();
    for d in storage.load_drafts().into_iter().rev() {
        // Idempotent recovery: drop drafts whose task was already committed before a crash.
        if tasks.contains_key(&d.task_id) {
            storage.delete_draft(&d.draft_id);
            continue;
        }
        pending_routes.push(PendingRoute {
            route_id: pending_routes.len() as u64 + 1,
            route: UiRoute::Draft(d.draft_id.clone()),
        });
        drafts.insert(d.draft_id.clone(), d);
    }
    let next_route_id = pending_routes.len() as u64 + 1;

    let mut pending_queue = VecDeque::new();
    let mut seen = BTreeSet::new();
    for id in storage.load_waiting_order() {
        if tasks
            .get(&id)
            .is_some_and(|e| e.record.status == TaskStatus::Waiting)
            && seen.insert(id.clone())
        {
            pending_queue.push_back(id);
        }
    }

    let (prompt_tx,mut prompt_rx)=mpsc::unbounded_channel();
    let mut coord = DaemonCoordinator {
        completion:completion::Completion::new(prompt_tx),
        upgrade:upgrade_control::UpgradeState::new(!opts.enable_ui_launch || profile.as_ref().is_none_or(|p|p.mode==crate::portable::DataMode::Portable)),
        clipboard:None,
        allow_registration:opts.enable_ui_launch && profile.as_ref().is_some_and(|p|p.mode==crate::portable::DataMode::User),
        notifications:crate::notifications::Notifications::new(),
        tool_manager:std::sync::OnceLock::new(),
        daemon_id: daemon_id.clone(),
        pipe_name: opts.pipe_name.clone(),
        data_dir: profile.as_ref().map_or_else(||opts.data_dir.clone(),|p|p.data_dir.clone()),
        storage,
        config,
        config_revision: 1,
        state_revision: Arc::new(AtomicU64::new(1)),
        clients,
        alternate_clients: None,
        hf_token,
        limiter,
        worker_budget,
        tasks,
        pending_queue,
        drafts,
        pending_pair: None,
        next_pair_gen: 1,
        listen_state: ListenState::default(),
        ws_handle: None,
        ws_sessions: WsSessionRegistry::default(),
        ws_cmd_tx: ws_tx,
        ws_port_override: opts.ws_port_override,
        panels:IpcUiRegistry::default(),
        ui_clients: IpcUiRegistry::default(),
        ui_launch_state: UiLaunchState::Absent,
        pending_routes,
        next_route_id,
        engine_tx,
        shutdown_token: opts.shutdown_token.clone(),
        shutting_down_sent: false,
        enable_ui_launch: opts.enable_ui_launch,
        enable_autostart_sync: opts.enable_autostart_sync,
        tray_handle: opts.tray_handle,
        idle_since: Some(Instant::now()),
        idle_optimized: false,
        keep_awake: false,
        auto_exit_override: opts.auto_exit_override,
        launchers: BTreeMap::new(),
        agent_lifetimes: opts.agent_mode.then(|| {
            crate::agent::Lifetimes::starting(Instant::now() + Duration::from_secs(60))
        }),
        idle_exit_override: opts.idle_exit_override,
        idle_exit_since: None,
        daemon_idle_since: None,
        last_rpc_running: false,
        snapshot_dirty: false,
        last_snapshot_at: Instant::now(),
        pair_timeout_tx,
        update_tx,
        updates: crate::updates::Updates::default(),
        hash_slot: Arc::new(tokio::sync::Semaphore::new(1)),
        hash_job:None,batching:false,removals:tokio::task::JoinSet::new(),
    };

    coord.restart_browser_transport();
    let bound_ws_port = coord.listen_state.port;

    // Start Windows named-pipe IPC listener with separate accept vs force-close tokens so
    // ShuttingDown and final Ack frames flush cleanly before pipes disconnect.
    let ipc_accept_cancel = opts.shutdown_token.child_token();
    let ipc_force_close = CancellationToken::new();
    let ipc_task = tokio::spawn(run_ipc_server(
        opts.pipe_name.clone(),
        daemon_id,
        opts.agent_mode,
        ipc_tx,
        ipc_accept_cancel,
        ipc_force_close.clone(),
    ));

    if !opts.startup_urls.is_empty() {
        if let Err(message) = coord.open_urls(opts.startup_urls) {
            eprintln!("{message}");
            if let Some(tray) = &coord.tray_handle {
                tray.notify_error(&message);
            }
        }
    } else if let Some(route) = opts.startup_route {
        coord.ensure_ui(route);
    }

    let mut rpc=rpc_control::Service::load(&coord.data_dir, !opts.agent_mode);
    let mut tray_rx = opts.tray_rx;
    let mut host_check = tokio::time::interval(Duration::from_secs(2));
    host_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let clipboard_deadline=coord.clipboard.as_ref().map(|(_,until)|*until);
        let completion_deadline=coord.completion.due();
        let idle_deadline = coord.idle_since
            .filter(|_| !coord.idle_optimized)
            .map(|since| since + IDLE_OPTIMIZE_DELAY);
        let rpc_running = rpc.is_running();
        let exit_deadline = coord.auto_exit_deadline(rpc_running);
        tokio::select! {
            biased;
            _ = opts.shutdown_token.cancelled() => break,
            Some(result)=coord.removals.join_next(), if !coord.removals.is_empty()=>{
                if let Err(message)=result.unwrap_or_else(|_|Err("清理临时文件时发生错误。".into())){
                    coord.ui_clients.broadcast_event(coord.next_state_rev(),IpcServerMsg::Toast{
                        level:ghostdl_core::ipc::ToastLevel::Error,message:message.clone()
                    });
                    if let Some(tray)=&coord.tray_handle{tray.notify_error(&message);}
                }
            }
            Some(ev) = engine_rx.recv() => {
                coord.handle_engine_event(ev);
            }
            Some(cmd) = ipc_rx.recv() => {
                match cmd {
                    IpcCommand::Request{command:IpcClientMsg::StorageStatus,reply,..}=>{
                        let portable=profile.as_ref().is_some_and(|p|p.mode==crate::portable::DataMode::Portable);
                        let _=reply.send((coord.cur_state_rev(),IpcServerMsg::StorageStatus{
                            portable,switchable:profile.is_some() && coord.enable_ui_launch,directory:coord.data_dir.clone()
                        }));
                    }
                    IpcCommand::Request{command:IpcClientMsg::SwitchStorage{portable,migrate},reply,..}=>{
                        let result=coord.switch_profile(profile.clone(),opts.data_dir.clone(),portable,migrate).await;
                        let _=reply.send((coord.cur_state_rev(),result));
                    }
                    IpcCommand::Request{command:IpcClientMsg::RpcStatus,reply,..}=>{
                        let _=reply.send((coord.cur_state_rev(),rpc.status()));
                    }
                    IpcCommand::Request{command:IpcClientMsg::ConfigureRpc{enabled,port,secret},reply,..}=>{
                        let result=rpc.configure(enabled,port,secret).await;
                        let _=reply.send((coord.cur_state_rev(),result));
                    }
                    other=>coord.handle_ipc_command(other)
                }
            }
            _=async{if let Some(at)=clipboard_deadline{tokio::time::sleep_until(at.into()).await;}},if clipboard_deadline.is_some()=>coord.set_suggestion(None),
            Some(event)=coord.upgrade.recv()=>coord.upgrade_event(event),
            Some(generation)=prompt_rx.recv()=>coord.cancel_completion(Some(generation)),
            _=async{if let Some((_,at))=completion_deadline{tokio::time::sleep_until(at.into()).await;}},if completion_deadline.is_some()=>{
                if let Some((generation,_))=completion_deadline{coord.finish_completion(generation);}
            }
            Some(call)=rpc.recv()=>coord.rpc_call(call),
            Some(cmd) = ws_rx.recv() => {
                coord.handle_ws_command(cmd);
            }
            Some((session_id, latest)) = update_rx.recv() => {
                if coord.ws_sessions.is_authenticated(session_id) && coord.may_notify_update(&latest) {
                    coord.ws_sessions.send_direct(session_id, &BrowserServerMsg::UpdateNotice { latest });
                }
            }
            Some((handle, pair_gen)) = pair_timeout_rx.recv() => {
                coord.handle_pair_timeout(&handle, pair_gen);
            }
            Some(tcmd) = async {
                match tray_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                coord.handle_tray_command(tcmd);
            }
            // Poll retained handles only while a known host is alive. No new
            // process snapshots are needed between CLI calls.
            _ = host_check.tick(), if coord.agent_lifetimes.as_ref().is_some_and(|a| a.watches_hosts()) => {
                if let Some(agent) = &mut coord.agent_lifetimes {
                    agent.check_hosts();
                }
            }
            // A quiet tray process waits for one deadline and then only for
            // real events. Poll solely for pending snapshots and child exits.
            _ = async {
                if let Some(at) = idle_deadline {
                    tokio::time::sleep_until(at.into()).await;
                }
            }, if idle_deadline.is_some() => coord.on_tick(),
            _ = tick.tick(), if coord.snapshot_dirty
                || matches!(coord.ui_launch_state, UiLaunchState::Starting { .. } | UiLaunchState::Closing { .. }) => {
                coord.on_tick();
            }
            _ = async {
                if let Some(at) = exit_deadline {
                    tokio::time::sleep_until(at.into()).await;
                }
            }, if exit_deadline.is_some() => {
                if coord.auto_exit_deadline(rpc.is_running()).is_some_and(|at| at <= Instant::now()) {
                    coord.send_shutting_down();
                    coord.shutdown_token.cancel();
                }
            }
        }
    }

    coord.cancel_completion(None);
    coord.stop_tools().await;
    rpc.stop().await;
    coord.graceful_shutdown().await;
    ipc_force_close.cancel();
    ipc_task.abort();
    Ok(bound_ws_port)
}

impl DaemonCoordinator {
    fn cur_state_rev(&self) -> u64 {
        self.state_revision.load(Ordering::Relaxed)
    }

    fn next_state_rev(&self) -> u64 {
        self.state_revision.fetch_add(1, Ordering::Relaxed).saturating_add(1)
    }

    fn persist_waiting_order(&self) {
        if self.batching {return;}
        let order: Vec<String> = self.pending_queue.iter().cloned().collect();
        let _ = self.storage.save_waiting_order(&order);
    }

    fn send_shutting_down(&mut self) {
        if self.shutting_down_sent {
            return;
        }
        self.shutting_down_sent = true;
        let rev = self.next_state_rev();
        self.panels.broadcast_event(rev,IpcServerMsg::ShuttingDown);
        self.ui_clients
            .broadcast_event(rev, IpcServerMsg::ShuttingDown);
    }

    fn restart_browser_transport(&mut self) {
        if let Some(old) = self.ws_handle.take() {
            old.stop();
        }
        if !self.config.browser.enabled {
            self.ws_sessions.disconnect_authenticated();
            self.listen_state = ListenState {
                status: ListenStatus::Disabled,
                port: None,
                ipv6_enabled: false,
                connected_clients: self.ws_sessions.connected_count(),
                sessions: self.ws_sessions.authenticated_sessions(),
                error: None,
            };
            self.broadcast_listen_state();
            return;
        }
        let handle = if let Some(override_port) = self.ws_port_override {
            match start_browser_ws_on_port(
                override_port,
                self.ws_cmd_tx.clone(),
                self.shutdown_token.clone(),
            ) {
                Ok(h) => h,
                Err(err) => {
                    self.listen_state = ListenState {
                        status: ListenStatus::Error,
                        port: None,
                        ipv6_enabled: false,
                        connected_clients: self.ws_sessions.connected_count(),
                        sessions: self.ws_sessions.authenticated_sessions(),
                        error: Some(err),
                    };
                    self.broadcast_listen_state();
                    return;
                }
            }
        } else {
            start_browser_ws(
                Some(self.config.browser.port),
                self.config.browser.auto_select_port,
                self.ws_cmd_tx.clone(),
                self.shutdown_token.clone(),
            )
        };
        let mut st = handle.state.clone();
        st.connected_clients = self.ws_sessions.connected_count();
        st.sessions = self.ws_sessions.authenticated_sessions();
        self.listen_state = st;
        self.ws_handle = Some(handle);
        self.broadcast_listen_state();
    }

    fn build_sorted_summaries(&self) -> Vec<TaskSummary> {
        let mut out: Vec<TaskSummary> = self.tasks.values().map(TaskEntry::to_summary).collect();
        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.task_id.cmp(&a.task_id))
        });
        out
    }

    fn build_browser_summaries(&self) -> Vec<BrowserTaskSummary> {
        let mut out: Vec<_> = self.tasks.values().map(TaskEntry::to_browser_summary).collect();
        out.sort_unstable_by(|a, b| {
            b.created_at.cmp(&a.created_at).then_with(|| b.task_id.cmp(&a.task_id))
        });
        out
    }

    fn build_drafts_vec(&self) -> Vec<DraftSummary> {
        let mut out: Vec<DraftSummary> = self.drafts.values().cloned().collect();
        out.sort_by(|a, b| {
            b.pinned.cmp(&a.pinned).then_with(||b.created_at.cmp(&a.created_at))
                .then_with(|| b.draft_id.cmp(&a.draft_id))
        });
        out
    }

    fn build_app_state(&self) -> AppState {
        let tasks = self.build_sorted_summaries();
        let total_speed_bps = tasks.iter().map(|t| t.speed_bps).sum();
        let active_count = tasks.iter().filter(|t| t.status.is_transferring()).count();
        AppState {
            daemon_id: self.daemon_id.clone(),
            app_version: ghostdl_core::APP_VERSION.to_string(),
            config: self.config.clone(),
            config_revision: self.config_revision,
            tasks,
            waiting_order: self.pending_queue.iter().cloned().collect(),
            pending_pair: self.pending_pair.as_ref().map(PendingPairState::to_view),
            drafts: self.build_drafts_vec(),
            listen_state: self.listen_state.clone(),
            pending_routes: self.pending_routes.clone(),
            total_speed_bps,
            active_count,
            github_sites: GITHUB_SITES.iter().map(|s| (*s).to_string()).collect(),
            idle_secs: self
                .daemon_idle(self.last_rpc_running)
                .then_some(())
                .and(self.daemon_idle_since)
                .map(|since| since.elapsed().as_secs()),
        }
    }

    fn task_notice(&mut self,kind:crate::notifications::NoticeKind,body:&str){
        use crate::notifications::{NoticeOptions,NoticeMode,NoticeKind,TaskNotice,Delivery};
        use ghostdl_core::ipc::ToastLevel;
        let visible=self.ui_clients.has_ui();
        let mode=match self.config.notice_mode.as_str(){
            "system" if !visible=>NoticeMode::System,
            "popup" | "app" => NoticeMode::InApp,
            _=>NoticeMode::Off,
        };
        let (title,level)=match kind{
            NoticeKind::Completed=>(ghostdl_core::ui_format!("下载完成","Download finished"),ToastLevel::Success),
            NoticeKind::Failed=>(ghostdl_core::ui_format!("下载失败","Download failed"),ToastLevel::Error)
        };
        let options=NoticeOptions{mode,completed:self.config.notify_complete,failed:self.config.notify_failure,sound:self.config.notice_sound};
        if let Delivery::InApp(notice)=self.notifications.publish(options,TaskNotice{kind,title:&title,body},visible,
            self.tray_handle.as_ref().and_then(|t|t.notice_target())){
            let message=format!("{} · {}",notice.task.title,notice.task.body);
            self.ui_clients.broadcast_event(self.next_state_rev(),IpcServerMsg::Toast{level,message});
        }
    }

    fn broadcast_snapshots_now(&mut self) {
        if self.batching {return;}
        self.observe_completion();
        self.snapshot_dirty = false;
        self.last_snapshot_at = Instant::now();
        let rev = self.next_state_rev();
        self.publish_panel(rev);
        let to_ui = self.ui_clients.has_ui();
        let to_browser = self.ws_sessions.has_subscribers();
        if let Some(tray) = &self.tray_handle {
            let total_speed_bps: u64 = self.tasks.values().map(|t| t.speed_bps).sum();
            tray.set_speed_bps(total_speed_bps);
        }
        if !to_ui {
            if to_browser {
                self.ws_sessions.broadcast_snapshot(self.build_browser_summaries());
            }
            return;
        }
        let tasks = self.build_sorted_summaries();
        if to_browser {
            self.ws_sessions.broadcast_snapshot(tasks.iter().map(BrowserTaskSummary::from).collect());
        }
        let waiting_order: Vec<TaskId> = self.pending_queue.iter().cloned().collect();
        let total_speed_bps = tasks.iter().map(|t| t.speed_bps).sum();
        let active_count = tasks.iter().filter(|t| t.status.is_transferring()).count();
        self.ui_clients.broadcast_snapshot(
            rev,
            IpcServerMsg::TaskSnapshot {
                tasks,
                waiting_order,
                total_speed_bps,
                active_count,
            },
        );
    }

    fn broadcast_drafts(&mut self) {
        let rev = self.next_state_rev();
        let drafts = self.build_drafts_vec();
        self.ui_clients
            .broadcast_event(rev, IpcServerMsg::DraftsChanged(drafts));
    }

    fn broadcast_pair(&mut self) {
        let rev = self.next_state_rev();
        let view = self.pending_pair.as_ref().map(PendingPairState::to_view);
        self.ui_clients
            .broadcast_event(rev, IpcServerMsg::PairRequestChanged(view));
    }

    fn broadcast_listen_state(&mut self) {
        self.listen_state.connected_clients = self.ws_sessions.connected_count();
        self.listen_state.sessions = self.ws_sessions.authenticated_sessions();
        let rev = self.next_state_rev();
        self.ui_clients.broadcast_event(
            rev,
            IpcServerMsg::ListenStateChanged(self.listen_state.clone()),
        );
    }

    fn broadcast_config(&mut self) {
        let rev = self.next_state_rev();
        self.ui_clients.broadcast_event(
            rev,
            IpcServerMsg::ConfigChanged {
                config: self.config.clone(),
                revision: self.config_revision,
            },
        );
    }

    fn spawn_ui_if_needed(&mut self) {
        if !self.enable_ui_launch || self.ui_clients.has_ui() {
            return;
        }
        let prev = std::mem::replace(&mut self.ui_launch_state, UiLaunchState::Absent);
        match prev {
            UiLaunchState::Starting { mut child } => {
                if matches!(child.try_wait(), Ok(None)) {
                    self.ui_launch_state = UiLaunchState::Starting { child };
                    return;
                }
            }
            UiLaunchState::Closing {
                mut child,
                started_at,
                ..
            } => {
                let still_alive = child
                    .as_mut()
                    .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
                if still_alive && started_at.elapsed() < Duration::from_secs(5) {
                    self.ui_launch_state = UiLaunchState::Closing {
                        child,
                        started_at,
                        relaunch_after_close: true,
                    };
                    return;
                }
            }
            connected @ UiLaunchState::Connected { .. } => {
                self.ui_launch_state = connected;
                return;
            }
            UiLaunchState::Absent => {}
        }

        match win32::launch_ui(&self.pipe_name, &self.data_dir) {
            Ok(child) => {
                self.ui_launch_state = UiLaunchState::Starting { child };
            }
            Err(err) => {
                if let Some(tray) = &self.tray_handle {
                    tray.notify_error(&err);
                }
            }
        }
    }

    fn poll_ui_launch_state(&mut self) {
        let mut should_relaunch = false;
        let prev = std::mem::replace(&mut self.ui_launch_state, UiLaunchState::Absent);
        self.ui_launch_state = match prev {
            UiLaunchState::Absent => UiLaunchState::Absent,
            UiLaunchState::Starting { mut child } => match child.try_wait() {
                Ok(None) => UiLaunchState::Starting { child },
                Ok(Some(status)) => {
                    if !status.success() {
                        if let Some(tray) = &self.tray_handle {
                            tray.notify_error(&format!("界面进程提前退出 ({status})"));
                        }
                    }
                    UiLaunchState::Absent
                }
                Err(_) => UiLaunchState::Absent,
            },
            UiLaunchState::Connected { mut child, first_live_route } => {
                if child
                    .as_mut()
                    .is_some_and(|c| !matches!(c.try_wait(), Ok(None)))
                {
                    child = None;
                }
                UiLaunchState::Connected { child, first_live_route }
            }
            UiLaunchState::Closing {
                mut child,
                started_at,
                relaunch_after_close,
            } => {
                let alive = child
                    .as_mut()
                    .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
                if alive && started_at.elapsed() < Duration::from_secs(5) {
                    UiLaunchState::Closing {
                        child,
                        started_at,
                        relaunch_after_close,
                    }
                } else {
                    should_relaunch = relaunch_after_close;
                    UiLaunchState::Absent
                }
            }
        };
        if should_relaunch {
            self.spawn_ui_if_needed();
        }
    }

    fn ensure_ui(&mut self, route: UiRoute) {
        let route_id = self.next_route_id;
        self.next_route_id = self.next_route_id.saturating_add(1);
        self.pending_routes.push(PendingRoute {
            route_id,
            route: route.clone(),
        });
        if self.ui_clients.has_ui() {
            let rev = self.next_state_rev();
            self.ui_clients
                .broadcast_event(rev, IpcServerMsg::ShowOrFocusUi { route_id, route });
        } else {
            self.spawn_ui_if_needed();
        }
    }

    fn save_draft(&mut self, draft: DraftSummary) -> Result<(), String> {
        self.storage
            .save_draft(&draft)
            .map_err(|err| format!("无法保存下载草稿: {err}"))?;
        self.drafts.insert(draft.draft_id.clone(), draft);
        Ok(())
    }

    /// Resolve before validating the protocol. Never reuse caller headers at a
    /// different origin (for example, a paper link translated to arxiv.org).
    fn translate(&self, raw: &str, headers:&mut BTreeMap<String,String>) -> Result<(String,Option<String>),TaskError>{
        let resolved=crate::link_packs::resolve(raw,&self.config.link_packs)
            .map_err(|e|TaskError::permanent("invalid_link",e,None))?;
        let Some(link)=resolved else {
            let name=if transfers::is_ed2k(raw){Some(crate::ed2k_pack::preview(raw.trim())?.filename)}else{None};
            return Ok((raw.trim().to_string(),name))
        };
        if !headers.is_empty() && !matches!((parse_http_url(raw),parse_http_url(&link.url)),(Ok(a),Ok(b)) if a.origin()==b.origin()){
            headers.clear();
        }
        Ok((link.url,link.filename))
    }

    fn save_link_draft(
        &mut self,
        url: &str,
        name: Option<String>,
        source: &str,
    ) -> Result<(DraftId, TaskId), String> {
        let task_id = win32::generate_id("tsk");
        let draft_id = win32::generate_id("drf");
        let suggested_name = name.or_else(|| extract_url_basename(url))
            .map(|s| sanitize_windows_filename(&s, &task_id))
            .unwrap_or_else(|| format!("download_{task_id}"));
        self.save_draft(DraftSummary {
            pinned: false,
            draft_id: draft_id.clone(),
            task_id: task_id.clone(),
            url: url.to_string(),
            output_folder: self.config.categories.output(&self.config.download_folder, &suggested_name),
            suggested_name,
            file_size: None,
            supports_range: false,
            workers: self.config.initial_workers,
            provider: detect_provider(url, &self.config.huggingface),
            source: source.to_string(),
            headers: BTreeMap::new(),
            reason: None,
            created_at: now_unix_secs(),
        })?;
        Ok((draft_id, task_id))
    }

    fn open_urls(&mut self, urls: Vec<String>) -> Result<(), String> {
        let mut draft_ids = Vec::new();
        let mut first_error = None;
        for raw in urls {
            use crate::associations::{AssociationKind,validate_invocation};
            let lower=raw.to_ascii_lowercase();
            let kind=if lower.starts_with("ed2k://"){Some(AssociationKind::Ed2k)}
                else if lower.starts_with("magnet:?"){Some(AssociationKind::Magnet)}
                else if lower.ends_with(".torrent") && Path::new(&raw).is_absolute(){Some(AssociationKind::Torrent)}
                else{None};
            let _source=match kind.map(|kind|validate_invocation(kind,raw.as_ref())).transpose(){
                Ok(v)=>v,Err(e)=>{first_error.get_or_insert(e.message);continue;}
            };
            let (input, name) = match self.translate(&raw,&mut BTreeMap::new()) {
                Ok(link)=>link,
                Err(e)=>{first_error.get_or_insert(e.message);continue;}
            };
            let trimmed = input.trim();
            if trimmed.is_empty() || transfers::validate_source(trimmed).is_err() {
                continue;
            }
            match self.save_link_draft(trimmed, name, "cli") {
                Ok((draft_id, _)) => {
                    draft_ids.push(draft_id);
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
        }
        if !draft_ids.is_empty() {
            self.broadcast_drafts();
            for id in draft_ids {
                self.ensure_ui(UiRoute::Draft(id));
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn daemon_idle(&self, rpc_running: bool) -> bool {
        self.profile_idle()
            && !self.upgrade.busy()
            && !self.ui_clients.has_ui()
            && !self.panels.has_ui()
            && self.drafts.is_empty()
            && !rpc_running
            && !self.config.clipboard_suggestions
            && self.clipboard.is_none()
            && matches!(self.ui_launch_state, UiLaunchState::Absent)
    }

    fn auto_exit_deadline(&mut self, rpc_running: bool) -> Option<Instant> {
        self.last_rpc_running = rpc_running;
        let daemon_idle = self.daemon_idle(rpc_running);
        if daemon_idle {
            self.daemon_idle_since.get_or_insert_with(Instant::now);
        } else {
            self.daemon_idle_since = None;
        }
        let idle = self.auto_exit_override.unwrap_or(self.config.auto_exit_idle) && daemon_idle;
        if let Some(agent) = &mut self.agent_lifetimes {
            let now = Instant::now();
            agent.sync(idle, now);
            return if idle && self.launchers.is_empty() { agent.deadline(now) } else { None };
        }
        if idle && self.launchers.is_empty() {
            let delay = self.idle_exit_override
                .unwrap_or_else(|| Duration::from_secs(self.config.idle_exit_secs));
            let deadline = *self.idle_exit_since.get_or_insert_with(Instant::now) + delay;
            // Passive extension subscriptions can wake us later. Protect an
            // actual handoff until the browser has had time to confirm it.
            let handoff = self.tasks.values().filter_map(|task| task.handoff_at).max();
            Some(handoff.map_or(deadline, |at| deadline.max(at + HANDOFF_GRACE)))
        } else {
            self.idle_exit_since = None;
            None
        }
    }

    fn sync_keep_awake(&mut self, active: bool) {
        if self.keep_awake != active {
            win32::set_keep_awake(active);
            self.keep_awake = active;
        }
    }

    fn update_idle_state(&mut self) {
        if self.batching {return;}
        let transferring = self.tasks.values().any(|t| t.record.status.is_transferring());
        self.sync_keep_awake(transferring);
        if self.ui_clients.has_ui() || transferring {
            self.idle_since = None;
            if self.idle_optimized {
                win32::set_efficiency_mode(false);
                self.idle_optimized = false;
            }
        } else if self.idle_since.is_none() {
            self.idle_since = Some(Instant::now());
        }
    }

    fn on_tick(&mut self) {
        self.poll_ui_launch_state();
        let now = Instant::now();
        for launcher in self.launchers.values_mut() {
            if launcher.probe.as_ref().is_some_and(|p| p.expired(now)) {
                launcher.probe = None;
            }
        }
        if self.snapshot_dirty && self.last_snapshot_at.elapsed() >= SNAPSHOT_THROTTLE {
            self.broadcast_snapshots_now();
        }
        self.update_idle_state();
        if !self.idle_optimized
            && self
                .idle_since
                .is_some_and(|t| t.elapsed() >= IDLE_OPTIMIZE_DELAY)
        {
            // Drop idle pooled sockets and their buffers before trimming resident pages.
            self.clients = None;
            self.alternate_clients = None;
            if self.config.efficiency_mode {
                win32::set_efficiency_mode(true);
            }
            if self.config.trim_idle_working_set {
                win32::trim_working_set();
            }
            self.idle_optimized = true;
        }
    }

    fn schedule_tasks(&mut self) {
        self.schedule_queue(None, None);
    }

    // A new task is durable before it enters this queue. Persist only the
    // resulting order, and avoid two file flushes when it can start immediately.
    fn schedule_queue(&mut self, enqueue: Option<TaskId>, mut probe: Option<HttpProbe>) {
        let had_waiters = !self.pending_queue.is_empty();
        let mut queue_changed = enqueue.is_some();
        self.pending_queue.extend(enqueue.iter().cloned());
        if self.batching {return;}
        let max_active = self.config.max_active_tasks as usize;
        let mut active = self
            .tasks
            .values()
            .filter(|t| t.record.status.is_transferring())
            .count();
        while active < max_active {
            let Some(task_id) = self.pending_queue.pop_front() else {
                break;
            };
            queue_changed = true;
            let Some(entry) = self.tasks.get_mut(&task_id) else {
                continue;
            };
            if entry.record.status != TaskStatus::Waiting
                || entry.cancel.is_some()
                || entry.pending_redownload
            {
                continue;
            }
            let mut config=self.config.clone();
            if let Some(proxy) = &entry.record.options.proxy {
                config.proxy = proxy.clone();
            }
            let pool = HttpClients::for_route(
                &mut self.clients, &mut self.alternate_clients, &self.config.proxy,
                &config.proxy, &config.network.connection,
            );
            let clients = match pool {
                Ok(clients) => clients,
                Err(error) => {
                    entry.record.status = TaskStatus::Failed;
                    entry.record.last_error = Some(error);
                    entry.record.updated_at = now_unix_secs();
                    let _ = self.storage.save_task(&entry.record);
                    self.snapshot_dirty = true;
                    continue;
                }
            };
            // Exit EcoQoS immediately before starting a download.
            self.idle_since = None;
            if self.idle_optimized {
                win32::set_efficiency_mode(false);
                self.idle_optimized = false;
            }

            let cancel = CancellationToken::new();
            entry.record.status = TaskStatus::Probing;
            entry.record.last_error = None;
            entry.record.updated_at = now_unix_secs();
            entry.cancel = Some(cancel.clone());
            // Waiting and Probing both recover as Paused. The engine persists
            // the resolved plan before writing any data, or saves the error.

            entry.files.remember_login(entry.record.options.ftp_login.clone());
            let ctx = TaskRunContext {
                record: entry.record.clone(),
                files: entry.files.clone(),
                config,
                clients,
                hf_token: self.hf_token.clone(),
                storage: self.storage.clone(),
                limiter: self.limiter.clone(),
                worker_budget: self.worker_budget.clone(),
                cancel,
                events_tx: self.engine_tx.clone(),
            };
            entry.join = Some(match ctx.record.provider{
                ProviderKind::Media|ProviderKind::Torrent|ProviderKind::Ed2k=>{
                    let manager=self.tool_manager.get_or_init(||crate::tool_manager::ToolManager::new(&self.storage)).clone();
                    tokio::spawn(crate::runtimes::run_verified(ctx,manager))
                }
                _ => {
                    let first = if enqueue.as_ref() == Some(&task_id) { probe.take() } else { None };
                    tokio::spawn(run_download_with_probe(ctx, first))
                }
            });
            active += 1;
        }
        if queue_changed && (had_waiters || !self.pending_queue.is_empty()) {
            self.persist_waiting_order();
        }
        self.sync_keep_awake(active > 0);
    }

    fn handle_engine_event(&mut self, ev: EngineEvent) {
        match ev {
            EngineEvent::Probed {
                task_id,
                generation,
                record,
            } => {
                let Some(entry) = self.tasks.get_mut(&task_id) else {
                    return;
                };
                if entry.record.generation != generation {
                    return;
                }
                entry.apply_record(record);
                self.broadcast_snapshots_now();
            }
            EngineEvent::Progress {
                task_id,
                generation,
                received_bytes,
                speed_bps,
                active_workers,
                segments,
                active_route,
            } => {
                let Some(entry) = self.tasks.get_mut(&task_id) else {
                    return;
                };
                if entry.record.generation != generation {
                    return;
                }
                entry.record.received_bytes = received_bytes;
                entry.speed_bps = speed_bps;
                entry.active_workers = active_workers;
                entry.segments = segments;
                entry.record.active_route = active_route;
                self.snapshot_dirty = self.panels.has_ui()
                    || self.ui_clients.has_ui()
                    || self.ws_sessions.has_subscribers()
                    || (self.tray_handle.is_some() && !self.config.hide_tray_icon);
            }
            EngineEvent::Paused {
                task_id,
                generation,
                record,
                segments,
            } => {
                if let Some(entry) = self.tasks.get_mut(&task_id) {
                    if entry.record.generation == generation {
                        entry.apply_record(record);
                        entry.cancel = None;
                        entry.join = None;
                        entry.speed_bps = 0;
                        entry.active_workers = 0;
                        entry.segments = segments;
                    }
                }
                self.finish_edit(&task_id,generation);
                self.schedule_tasks();
                self.update_idle_state();
                self.broadcast_snapshots_now();
            }
            EngineEvent::Completed {
                task_id,
                generation,
                record,
            } => {
                let mut notify=None;
                if let Some(entry) = self.tasks.get_mut(&task_id) {
                    if entry.record.generation == generation {
                        if std::mem::take(&mut entry.open_when_done){
                            let path=record.output_path();
                            let identity=entry.files.identity();
                            if record.output_owned&&crate::outputs::safe_preview(&path){
                                tokio::task::spawn_blocking(move||{
                                    if crate::outputs::still_owned(&path,identity.as_deref()){let _=win32::open_file(&path);}
                                });
                            }
                        }
                        if self.config.notify_complete {notify=Some(record.name.clone());}
                        entry.apply_record(record);
                        entry.cancel = None;
                        entry.join = None;
                        entry.speed_bps = 0;
                        entry.active_workers = 0;
                        entry.segments.clear();
                    }
                }
                if let Some(name)=notify{self.task_notice(crate::notifications::NoticeKind::Completed,&name);}
                self.finish_edit(&task_id,generation);
                self.schedule_tasks();
                self.update_idle_state();
                self.broadcast_snapshots_now();
            }
            EngineEvent::Failed {
                task_id,
                generation,
                record,
            } => {
                let mut notify=None;
                if let Some(entry) = self.tasks.get_mut(&task_id) {
                    if entry.record.generation == generation {
                        if self.config.notify_failure {notify=Some(record.name.clone());}
                        entry.apply_record(record);
                        entry.cancel = None;
                        entry.join = None;
                        entry.speed_bps = 0;
                        entry.active_workers = 0;
                    }
                }
                if let Some(name)=notify{self.task_notice(crate::notifications::NoticeKind::Failed,&name);}
                self.finish_edit(&task_id,generation);
                self.schedule_tasks();
                self.update_idle_state();
                self.broadcast_snapshots_now();
            }
            EngineEvent::RedownloadReady {
                task_id,
                generation,
            } => {
                let mut should_enqueue = false;
                if let Some(entry) = self.tasks.get_mut(&task_id) {
                    if entry.record.generation == generation && entry.pending_redownload {
                        if entry.record.provider==ProviderKind::Ed2k{let _=crate::ed2k_pack::discard_state(&self.storage,&entry.record);}
                        let _ = std::fs::remove_file(&entry.record.partial_path);
                        let _ = std::fs::remove_file(&entry.record.progress_path);
                        entry.cancel = None;
                        entry.join = None;
                        entry.pending_redownload = false;
                        entry.record.updated_at = now_unix_secs();
                        let _ = self.storage.save_task(&entry.record);
                        should_enqueue = entry.record.status == TaskStatus::Waiting;
                    }
                }
                if should_enqueue {
                    if !self.pending_queue.iter().any(|id| id == &task_id) {
                        self.pending_queue.push_back(task_id);
                        self.persist_waiting_order();
                    }
                    self.schedule_tasks();
                    self.broadcast_snapshots_now();
                }
                self.update_idle_state();
            }
        }
    }

    fn set_suggestion(&mut self,link:Option<String>){
        let link=link.filter(|url|{
            let path=url.to_ascii_lowercase();
            let category=if path.ends_with(".torrent"){"torrent"}
                else if [".m3u8",".mpd",".ismc",".mp4",".webm",".mkv",".m4a",".mp3"].iter().any(|ext|path.ends_with(ext)){"media"}
                else{match detect_provider(url,&self.config.huggingface){
                    ProviderKind::Github=>"github",ProviderKind::HuggingFace=>"huggingface",_=>"http"
                }};
            self.config.clipboard_suggestions && !self.config.clipboard_ignore.iter().any(|ignore|ignore==category)
        });
        if link.is_none() && self.clipboard.is_none(){return;}
        let enabled=link.is_some();
        self.clipboard=link.map(|s|(s,Instant::now()+Duration::from_secs(90)));
        if let Some(tray)=&self.tray_handle{tray.set_suggestion(enabled);}
        if self.ui_clients.has_ui(){self.ui_clients.broadcast_event(self.next_state_rev(),IpcServerMsg::ClipboardHint(enabled));}
    }

    fn handle_tray_command(&mut self, cmd: TrayCommand) {
        match cmd {
            TrayCommand::Suggest(link)=>self.set_suggestion(link),
            TrayCommand::ClipboardOpen=>if self.clipboard.is_some(){self.ensure_ui(UiRoute::Clipboard);},
            TrayCommand::OpenMain => self.ensure_ui(UiRoute::Main),
            TrayCommand::NewTask => self.ensure_ui(UiRoute::NewTask),
            TrayCommand::OpenSettings => self.ensure_ui(UiRoute::Settings),
            TrayCommand::PauseAll => self.pause_all(),
            TrayCommand::ResumeAll => self.resume_all(),
            TrayCommand::Exit => self.shutdown_token.cancel(),
        }
    }

    fn pause_all(&mut self) {
        let ids: Vec<TaskId> = self.tasks.keys().cloned().collect();
        for id in ids {
            self.pause_task(&id);
        }
        self.broadcast_snapshots_now();
    }

    fn resume_all(&mut self) {
        let ids: Vec<TaskId> = self
            .tasks
            .values()
            .filter(|t| matches!(t.record.status, TaskStatus::Paused | TaskStatus::Failed)
                && t.handoff_at.is_none_or(|at| at.elapsed() > HANDOFF_GRACE))
            .map(|t| t.record.task_id.clone())
            .collect();
        for id in ids {
            self.resume_task(&id);
        }
        self.schedule_tasks();
        self.broadcast_snapshots_now();
    }

    fn pause_task(&mut self, task_id: &str) {
        let before = self.pending_queue.len();
        self.pending_queue.retain(|id| id != task_id);
        if self.pending_queue.len() != before {
            self.persist_waiting_order();
        }
        let Some(entry) = self.tasks.get_mut(task_id) else {
            return;
        };
        if entry.pending_redownload {
            // Keep the old writer's join barrier even if Pause is followed
            // immediately by Resume. RedownloadReady will honor the new status.
            entry.record.status = TaskStatus::Paused;
            entry.record.updated_at = now_unix_secs();
            let _ = self.storage.save_task(&entry.record);
            return;
        }
        match entry.record.status {
            TaskStatus::Waiting => {
                entry.record.status = TaskStatus::Paused;
                entry.record.updated_at = now_unix_secs();
                let _ = self.storage.save_task(&entry.record);
            }
            TaskStatus::Probing | TaskStatus::Running => {
                entry.record.status = TaskStatus::Pausing;
                entry.record.updated_at = now_unix_secs();
                if let Some(cancel) = &entry.cancel {
                    cancel.cancel();
                }
            }
            _ => {}
        }
    }

    fn resume_task(&mut self, task_id: &str) {
        let Some(entry) = self.tasks.get_mut(task_id) else {
            return;
        };
        if !matches!(entry.record.status, TaskStatus::Paused | TaskStatus::Failed) {
            return;
        }
        entry.handoff_at = None;
        if entry.pending_redownload {
            entry.record.status = TaskStatus::Waiting;
            entry.record.updated_at = now_unix_secs();
            let _ = self.storage.save_task(&entry.record);
            return;
        }
        if entry.cancel.is_some() {
            return;
        }
        entry.record.generation = entry.record.generation.saturating_add(1);
        entry.record.status = TaskStatus::Waiting;
        entry.record.last_error = None;
        entry.record.updated_at = now_unix_secs();
        let _ = self.storage.save_task(&entry.record);
        if !self.pending_queue.iter().any(|id| id == task_id) {
            self.pending_queue.push_back(task_id.to_string());
            self.persist_waiting_order();
        }
    }

    fn move_to_front(&mut self, task_ids: &[TaskId]) {
        if task_ids.is_empty() || self.pending_queue.is_empty() {
            return;
        }
        let queued: BTreeSet<TaskId> = self.pending_queue.iter().cloned().collect();
        let mut next = VecDeque::with_capacity(self.pending_queue.len());
        let mut placed = BTreeSet::new();
        for id in task_ids {
            if queued.contains(id) && placed.insert(id.clone()) {
                next.push_back(id.clone());
            }
        }
        for id in self.pending_queue.drain(..) {
            if !placed.contains(&id) {
                next.push_back(id);
            }
        }
        self.pending_queue = next;
        self.persist_waiting_order();
        self.broadcast_snapshots_now();
    }

    fn make_task_paths(folder: &Path, filename: &str, task_id: &str) -> (PathBuf, PathBuf) {
        let partial = folder.join(format!("{filename}.{task_id}.ghostdl.part"));
        let progress = folder.join(format!("{filename}.{task_id}.ghostdl.ghd"));
        (partial, progress)
    }

    fn build_new_task_entry(
        &self,
        task_id: String,
        url: String,
        raw_filename: Option<&str>,
        folder: PathBuf,
        headers: BTreeMap<String, String>,
        workers: u16,
        conflict_policy: ConflictPolicy,
        auto_start: bool,
    ) -> Result<(TaskEntry, bool), TaskError> {
        let has_explicit_name = raw_filename.is_some_and(|s| !s.trim().is_empty());
        let base_name = raw_filename
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| sanitize_windows_filename(s, &task_id))
            .or_else(|| {
                extract_url_basename(&url).map(|s| sanitize_windows_filename(&s, &task_id))
            })
            .unwrap_or_else(|| format!("download_{task_id}"));

        let name = if has_explicit_name && folder.join(&base_name).exists() {
            match conflict_policy {
                ConflictPolicy::Rename => unique_filename(&folder, &base_name),
                ConflictPolicy::Overwrite => base_name,
                ConflictPolicy::Skip => {
                    return Err(TaskError::permanent(
                        "file_exists",
                        format!("目标文件已存在: {base_name}"),
                        None,
                    ));
                }
                ConflictPolicy::Ask => base_name,
            }
        } else {
            base_name
        };

        let (partial_path, progress_path) = Self::make_task_paths(&folder, &name, &task_id);
        let provider = detect_provider(&url, &self.config.huggingface);
        let now = now_unix_secs();
        let record = TaskRecord {
            options:Default::default(),
            schema_version: TASK_SCHEMA_VERSION,
            task_id,
            generation: 1,
            source_url: url,
            resolved_url: None,
            headers,
            provider,
            name,
            output_folder: folder,
            partial_path,
            progress_path,
            status: if auto_start {
                TaskStatus::Waiting
            } else {
                TaskStatus::Paused
            },
            created_at: now,
            updated_at: now,
            completed_at: None,
            file_size: None,
            received_bytes: 0,
            supports_range: false,
            requested_workers: workers.clamp(1, self.config.max_workers),
            has_explicit_name,
            conflict_policy,
            output_owned: false,
            validator: Default::default(),
            pinned_revision: None,
            expected_sha256: None,
            active_route: String::new(),
            checkpoint_generation: 0,
            last_error: None,
        };
        let entry = TaskEntry::from_record(record);
        Ok((entry, has_explicit_name))
    }

    fn execute_task_action(
        &mut self,
        task_id: &str,
        action: WsTaskAction,
        from_browser: bool,
    ) -> Result<(), String> {
        if self.tasks.get(task_id).is_some_and(|e|e.edit.is_some())&&!matches!(action,WsTaskAction::Cancel|WsTaskAction::Remove){
            return Err("正在更新任务，请稍候。".into());
        }
        match action {
            WsTaskAction::TogglePause => {
                let Some(entry) = self.tasks.get(task_id) else {
                    return Err("任务不存在".to_string());
                };
                match entry.record.status {
                    // The extension uses the resume button for both queued and probing tasks.
                    TaskStatus::Waiting | TaskStatus::Probing if from_browser => {
                        self.schedule_tasks();
                    }
                    TaskStatus::Waiting | TaskStatus::Probing | TaskStatus::Running => {
                        self.pause_task(task_id);
                    }
                    TaskStatus::Paused | TaskStatus::Failed => {
                        self.resume_task(task_id);
                        self.schedule_tasks();
                    }
                    TaskStatus::Completed => return Err("任务已完成".to_string()),
                    TaskStatus::Pausing | TaskStatus::Finalizing | TaskStatus::Canceling => {}
                }
                self.broadcast_snapshots_now();
                Ok(())
            }
            WsTaskAction::Pause => {
                if !self.tasks.contains_key(task_id) {
                    return Err("任务不存在".to_string());
                }
                self.pause_task(task_id);
                self.broadcast_snapshots_now();
                Ok(())
            }
            WsTaskAction::Resume => {
                if !self.tasks.contains_key(task_id) {
                    return Err("任务不存在".to_string());
                }
                self.resume_task(task_id);
                self.schedule_tasks();
                self.broadcast_snapshots_now();
                Ok(())
            }
            WsTaskAction::OpenWhenDone|WsTaskAction::CancelOpen=>{
                let Some(entry)=self.tasks.get_mut(task_id)else{return Err("任务不存在".into());};
                let enable=action==WsTaskAction::OpenWhenDone;
                if enable&&(entry.record.status==TaskStatus::Completed||entry.record.status==TaskStatus::Canceling){
                    return Err("任务已结束".into());
                }
                if enable&&!crate::outputs::safe_preview(&entry.record.output_path()){
                    return Err("此类型需要在下载完成后手动打开。".into());
                }
                entry.open_when_done=enable;
                self.broadcast_snapshots_now();
                Ok(())
            }
            WsTaskAction::Cancel|WsTaskAction::Remove=>self.retire_task(task_id,action==WsTaskAction::Cancel),
            WsTaskAction::Redownload => {
                let before = self.pending_queue.len();
                self.pending_queue.retain(|id| id != task_id);
                if self.pending_queue.len() != before {
                    self.persist_waiting_order();
                }
                let Some(entry) = self.tasks.get_mut(task_id) else {
                    return Err("任务不存在".to_string());
                };
                if let Some(cancel) = entry.cancel.take() {
                    cancel.cancel();
                }
                let old_join = entry.join.take();
                entry.record.generation = entry.record.generation.saturating_add(1);
                let new_gen = entry.record.generation;
                entry.record.received_bytes = 0;
                entry.record.file_size = None;
                entry.record.supports_range = false;
                entry.record.validator = Default::default();
                entry.record.last_error = None;
                entry.record.completed_at = None;
                entry.record.output_owned = false;
                entry.record.options.output_identity=None;
                entry.record.options.verify_existing=false;
                entry.open_when_done=false;
                entry.files.retire();
                entry.files = TransferFiles::default();
                entry.record.status = TaskStatus::Waiting;
                entry.record.updated_at = now_unix_secs();
                entry.speed_bps = 0;
                entry.active_workers = 0;
                entry.segments.clear();

                if let Some(j) = old_join {
                    // Wait for the previous generation worker to exit and close files before deleting partials.
                    entry.pending_redownload = true;
                    let _ = self.storage.save_task(&entry.record);
                    let ev_tx = self.engine_tx.clone();
                    let tid = task_id.to_string();
                    entry.join = Some(tokio::spawn(async move {
                        // A timeout can detach an old writer still using this path.
                        let _ = j.await;
                        let _ = ev_tx.send(EngineEvent::RedownloadReady {
                            task_id: tid,
                            generation: new_gen,
                        });
                    }));
                } else {
                    entry.pending_redownload = false;
                    if entry.record.provider==ProviderKind::Ed2k{let _=crate::ed2k_pack::discard_state(&self.storage,&entry.record);}
                    let _ = std::fs::remove_file(&entry.record.partial_path);
                    let _ = std::fs::remove_file(&entry.record.progress_path);
                    let _ = self.storage.save_task(&entry.record);
                    if !self.pending_queue.iter().any(|id| id == task_id) {
                        self.pending_queue.push_back(task_id.to_string());
                        self.persist_waiting_order();
                    }
                    self.schedule_tasks();
                }
                self.broadcast_snapshots_now();
                Ok(())
            }
            WsTaskAction::OpenFile => {
                let Some(entry) = self.tasks.get(task_id) else {
                    return Err("任务不存在".to_string());
                };
                if entry.record.status != TaskStatus::Completed {
                    return Err("任务尚未完成".to_string());
                }
                win32::open_file(&entry.record.output_path())
            }
            WsTaskAction::OpenFolder => {
                let Some(entry) = self.tasks.get(task_id) else {
                    return Err("任务不存在".to_string());
                };
                let target = if entry.record.output_path().exists() {
                    entry.record.output_path()
                } else {
                    entry.record.output_folder.clone()
                };
                win32::reveal_in_folder(&target)
            }
        }
    }

    fn may_check_automatically(&self) -> bool {
        self.enable_autostart_sync && self.config.update_checks
            && self.config.remind_after <= now_unix_secs()
            && !self.tasks.values().any(|task| task.record.status.is_active())
    }

    fn may_notify_update(&self, version: &str) -> bool {
        self.may_check_automatically() && self.config.skipped_version.as_deref() != Some(version)
    }

    fn handle_ipc_command(&mut self, cmd: IpcCommand) {
        match cmd {
            IpcCommand::LauncherConnected { conn_id, ready } => {
                if self.shutting_down_sent || self.shutdown_token.is_cancelled() {
                    return;
                }
                self.launchers.insert(conn_id, LauncherState::default());
                if ready.send(()).is_err() {
                    self.launchers.remove(&conn_id);
                }
            }
            IpcCommand::AgentConnected { conn_id, owner, host, keep_alive, submitting, reply } => {
                let now = Instant::now();
                let idle = self.daemon_idle(false);
                let Some(agent) = &mut self.agent_lifetimes else { return };
                agent.connect(conn_id, &owner, host, keep_alive, submitting);
                agent.sync(idle, now);
                let _ = reply.send(agent.status(&owner, idle, now));
            }
            IpcCommand::LauncherDisconnected { conn_id } => {
                self.launchers.remove(&conn_id);
                if let Some(agent) = &mut self.agent_lifetimes {
                    agent.disconnect(conn_id);
                }
            }
            IpcCommand::PanelConnected{conn_id,outbox}=>self.panel_connect(conn_id,outbox),
            IpcCommand::PanelDisconnected{conn_id}=>self.panels.remove(conn_id),
            IpcCommand::PanelAction{conn_id,request_id,action}=>self.panel_action(conn_id,request_id,action),
            IpcCommand::UiConnected {
                conn_id,
                outbox,
                reply,
            } => {
                self.ui_clients.insert(conn_id, outbox);
                let prev = std::mem::replace(&mut self.ui_launch_state, UiLaunchState::Absent);
                let child = match prev {
                    UiLaunchState::Starting { child } => Some(child),
                    UiLaunchState::Connected { child, .. } => child,
                    UiLaunchState::Closing { child, .. } => child,
                    UiLaunchState::Absent => None,
                };
                self.ui_launch_state = UiLaunchState::Connected {
                    child,
                    first_live_route: self.next_route_id,
                };
                self.update_idle_state();
                let _ = reply.send((self.cur_state_rev(), self.build_app_state()));
            }
            IpcCommand::UiDisconnected { conn_id } => {
                self.ui_clients.remove(conn_id);
                self.update_idle_state();
                if !self.ui_clients.has_ui() {
                    if let Some((_,token))=self.hash_job.take(){token.cancel();}
                    let prev = std::mem::replace(&mut self.ui_launch_state, UiLaunchState::Absent);
                    self.ui_launch_state = prev.disconnected(&self.pending_routes);
                }
            }
            IpcCommand::Request { conn_id, command, reply } => {
                match command {
                    IpcClientMsg::LauncherProxy { direct } => {
                        let message = if let Some(launcher) = self.launchers.get_mut(&conn_id) {
                            launcher.probe = None;
                            launcher.proxy = Some(ProxyConfig {
                                mode: if direct { ProxyMode::Direct } else { ProxyMode::System },
                                custom_url: None,
                                bypass_proxy_for_mirrors: self.config.proxy.bypass_proxy_for_mirrors,
                            });
                            IpcServerMsg::Ack
                        } else {
                            IpcServerMsg::Error(TaskError::permanent("launcher_only", "Requires a command-line client.", None))
                        };
                        let _ = reply.send((self.cur_state_rev(), message));
                    }
                    IpcClientMsg::AgentHello { .. } => {
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Error(
                            TaskError::permanent("agent_only", "Use the Agent pipe handshake.", None),
                        )));
                    }
                    IpcClientMsg::Hello { .. } => {
                        let _ = reply.send((
                            self.cur_state_rev(),
                            IpcServerMsg::HelloAck {
                                daemon_id: self.daemon_id.clone(),
                                app_version: ghostdl_core::APP_VERSION.to_string(),
                            },
                        ));
                    }
                    IpcClientMsg::CheckUpdate { manual } => {
                        if !manual && !self.may_check_automatically() {
                            let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
                            return;
                        }
                        let updates = self.updates.clone();
                        let path = self.data_dir.join("updates.json");
                        let proxy = self.config.proxy.clone();
                        let rev = self.state_revision.clone();
                        let skipped = self.config.skipped_version.clone();
                        tokio::spawn(async move {
                            let message = match updates.check(path, proxy, manual).await {
                                Ok((checked_at, latest)) => IpcServerMsg::UpdateStatus {
                                    checked_at,
                                    latest: latest.filter(|v| manual || skipped.as_ref() != Some(v)),
                                },
                                Err(()) => IpcServerMsg::Error(TaskError::retryable(
                                    "update_unavailable", "暂时无法获取稳定版本信息，请稍后再试", None,
                                )),
                            };
                            let _ = reply.send((rev.load(Ordering::Relaxed), message));
                        });
                    }
                    IpcClientMsg::Site(request)=>self.site_request(request,reply),
                    IpcClientMsg::Panel(_)=>{
                        let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(TaskError::permanent("panel_handshake","Connect as a panel.",None))));
                    }
                    IpcClientMsg::StorageStatus|IpcClientMsg::SwitchStorage{..}=>unreachable!("handled by coordinator loop"),
                    IpcClientMsg::GetState => {
                        let _ = reply.send((
                            self.cur_state_rev(),
                            IpcServerMsg::State(self.build_app_state()),
                        ));
                    }
                    IpcClientMsg::HashFile{task_id}=>self.checksums(task_id,false,reply),
                    IpcClientMsg::Checksums{task_id}=>self.checksums(task_id,true,reply),
                    IpcClientMsg::StopChecksums{task_id}=>{
                        if let Some((id,token))=&self.hash_job&&id==&task_id{token.cancel();}
                        let _=reply.send((self.cur_state_rev(),IpcServerMsg::Ack));
                    }
                    IpcClientMsg::EditTransfer{task_id,expected_generation,edit}=>self.edit_transfer(task_id,expected_generation,edit,reply),
                    IpcClientMsg::OpenWhenDone{task_id,enabled}=>{
                        let action=if enabled{WsTaskAction::OpenWhenDone}else{WsTaskAction::CancelOpen};
                        let result=self.execute_task_action(&task_id,action,false).map_or_else(|e|
                            IpcServerMsg::Error(TaskError::permanent("task_action_failed",e,None)),|_|IpcServerMsg::Ack);
                        let _=reply.send((self.cur_state_rev(),result));
                    }
                    IpcClientMsg::BatchAction{task_ids,action}=>{
                        let result=self.batch_action(task_ids,action,conn_id);
                        let _=reply.send((self.cur_state_rev(),result));
                    }
                    IpcClientMsg::SetCategory{task_ids,category_id}=>{
                        let result=self.assign_category(task_ids,category_id);
                        let _=reply.send((self.cur_state_rev(),result));
                    }
                    IpcClientMsg::CreateTask(spec) => {
                        let msg = self.handle_ipc_create_task(spec);
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::CreateTransfer { spec, mut options }=>{
                        let pending = self.launchers.get_mut(&conn_id).and_then(|launcher| {
                            if let Some(proxy) = &launcher.proxy {
                                options.proxy = Some(proxy.clone());
                            }
                            launcher.probe.take()
                        });
                        let msg=self.create_transfer(spec,options,pending);
                        if let Some(agent) = &mut self.agent_lifetimes
                            && matches!(msg, IpcServerMsg::Created { drafted: false, .. })
                        {
                            agent.accept(conn_id, 1, Instant::now());
                        }
                        let _=reply.send((self.cur_state_rev(),msg));
                    }
                    IpcClientMsg::ListFiles {url,ftp_login}=>self.inspect_transfer(conn_id,url,ftp_login,false,None,false,reply),
                    IpcClientMsg::ListTorrent{url}=>self.inspect_transfer(conn_id,url,None,false,None,true,reply),
                    IpcClientMsg::ListArchive{url,headers}=>{
                        if let Err(error)=parse_http_url(&url){
                            let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(error)));
                        }else{self.inspect_transfer(conn_id,url,None,false,Some(headers),false,reply);}
                    }
                    IpcClientMsg::Schedule{action,path,delay_seconds}=>{
                        let result=self.set_completion(&action,path,delay_seconds);
                        let _=reply.send((self.cur_state_rev(),result));
                    }
                    IpcClientMsg::CancelSchedule=>{
                        self.cancel_completion(None);
                        let _=reply.send((self.cur_state_rev(),self.completion.state()));
                    }
                    IpcClientMsg::ScheduleStatus=>{
                        let _=reply.send((self.cur_state_rev(),self.completion.state()));
                    }
                    IpcClientMsg::ClipboardHint=>{
                        let _=reply.send((self.cur_state_rev(),IpcServerMsg::ClipboardHint(self.clipboard.is_some())));
                    }
                    IpcClientMsg::UseClipboard=>{
                        let link=self.clipboard.as_ref().filter(|(_,until)|Instant::now()<*until && self.config.clipboard_suggestions).map(|(link,_)|link.clone());
                        self.set_suggestion(None);
                        let _=reply.send((self.cur_state_rev(),IpcServerMsg::ClipboardLink(link)));
                    }
                    IpcClientMsg::Associations{change}=>self.associations(change,reply),
                    IpcClientMsg::Diagnostics{directory}=>self.diagnostics(directory,reply),
                    IpcClientMsg::Upgrade(request)=>self.upgrade_request(request,reply),
                    IpcClientMsg::ToolsStatus=>self.tools_status(reply),
                    IpcClientMsg::StartTool{tool,action}=>{
                        let response=self.install_tool(tool,action);
                        let _=reply.send((self.cur_state_rev(),response));
                    }
                    IpcClientMsg::CancelTool{operation_id}=>{
                        let response=match self.tools().cancel(operation_id).and_then(|_|self.tools().operation(operation_id)){
                            Ok(op)=>IpcServerMsg::ToolOperation(op),
                            Err(err)=>IpcServerMsg::Error(err),
                        };
                        let _=reply.send((self.cur_state_rev(),response));
                    }
                    IpcClientMsg::RuntimeStatus=>{
                        let _=reply.send((self.cur_state_rev(),crate::runtimes::status(&self.storage)));
                    }
                    IpcClientMsg::InspectMedia{url,options}=>{
                        let tools=self.tools().clone();
                        let rev=self.state_revision.clone();
                        let cancel=self.shutdown_token.child_token();
                        tokio::spawn(async move{
                            let mut reply=reply;
                            tokio::select!{
                                _=reply.closed()=>{},
                                _=cancel.cancelled()=>{},
                                result=crate::runtimes::inspect(&tools,&url,&options)=>{
                                    let _=reply.send((rev.load(Ordering::Relaxed),result.unwrap_or_else(IpcServerMsg::Error)));
                                }
                            }
                        });
                    }
                    IpcClientMsg::ProbeFtp {url,ftp_login}=>self.inspect_transfer(conn_id,url,ftp_login,true,None,false,reply),
                    IpcClientMsg::ProbeUrl { url, mut headers } => {
                        let handoff = self.launchers.get_mut(&conn_id).map(|launcher| {
                            let (tx, result) = oneshot::channel();
                            let until = Arc::new(OnceLock::new());
                            launcher.probe = Some(ProbeHandoff { until: until.clone(), result });
                            (tx, until)
                        });
                        if transfers::is_ftp(&url){
                            self.inspect_transfer(conn_id,url,None,true,None,false,reply);
                            return;
                        }
                        let (url,hint)=match self.translate(&url,&mut headers){
                            Ok(value)=>value,
                            Err(err)=>{let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(err)));return;}
                        };
                        if transfers::implicit_torrent(&url){
                            self.inspect_transfer(conn_id,url,None,false,None,true,reply);
                            return;
                        }
                        if transfers::is_ed2k(&url){
                            let result=crate::ed2k_pack::preview(&url).map(IpcServerMsg::ProbeResult).unwrap_or_else(IpcServerMsg::Error);
                            let _=reply.send((self.cur_state_rev(),result));
                            return;
                        }
                        if transfers::is_ftp(&url){self.inspect_transfer(conn_id,url,None,true,None,false,reply);return;}
                        let (cfg, clients) = match self.inspection_network(conn_id) {
                            Ok(network) => network,
                            Err(error) => {
                                let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Error(error)));
                                return;
                            }
                        };
                        let tok = self.hf_token.clone();
                        let rev_ref = self.state_revision.clone();
                        tokio::spawn(async move {
                            let msg = match probe_planned_url(
                                &clients,
                                &url,
                                &headers,
                                &cfg,
                                tok.as_deref(),
                                hint.as_deref(),
                                "probe",
                            )
                            .await
                            {
                                Ok((plan, _, probe)) => {
                                    let info = probe.info.clone();
                                    if let Some((tx, until)) = handoff
                                        && info.provider == ProviderKind::Direct
                                        && headers.is_empty() && plan.configured_headers().is_none()
                                        && parse_http_url(&info.original_url).is_ok_and(|url| url.as_str() == info.final_url)
                                    {
                                        let _ = until.set(Instant::now() + Duration::from_secs(3));
                                        let _ = tx.send((cfg, probe));
                                    }
                                    IpcServerMsg::ProbeResult(info)
                                }
                                Err(err) => IpcServerMsg::Error(err),
                            };
                            let _ = reply.send((rev_ref.load(Ordering::Relaxed), msg));
                        });
                    }
                    IpcClientMsg::ConfirmDraft {
                        draft_id,
                        filename,
                        folder,
                        workers,
                        auto_start,
                        conflict_policy,
                        headers,
                        category_id,
                        torrent_files,
                    } => {
                        let msg = self.handle_confirm_draft(
                            &draft_id,
                            filename,
                            folder,
                            workers,
                            auto_start,
                            conflict_policy,
                            headers,
                            category_id,
                            torrent_files,
                        );
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::PinDraft{draft_id,pinned}=>{
                        let msg=if let Some(mut draft)=self.drafts.get(&draft_id).cloned(){
                            draft.pinned=pinned;
                            match self.save_draft(draft){
                                Ok(())=>{self.broadcast_drafts();IpcServerMsg::Ack}
                                Err(e)=>IpcServerMsg::Error(TaskError::permanent("storage_error",e,None))
                            }
                        }else{IpcServerMsg::Error(TaskError::permanent("draft_not_found","草稿不存在或已处理",None))};
                        let _=reply.send((self.cur_state_rev(),msg));
                    }
                    IpcClientMsg::DismissDraft { draft_id } => {
                        if self.drafts.remove(&draft_id).is_some() {
                            self.storage.delete_draft(&draft_id);
                            self.pending_routes
                                .retain(|r| r.route != UiRoute::Draft(draft_id.clone()));
                            self.broadcast_drafts();
                        }
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
                    }
                    IpcClientMsg::TaskAction { task_id, action } => {
                        let msg = match self.execute_task_action(&task_id, action.into(), false) {
                            Ok(()) => IpcServerMsg::Ack,
                            Err(e) => {
                                IpcServerMsg::Error(TaskError::permanent("task_action_failed", e, None))
                            }
                        };
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::MoveToFront { task_ids } => {
                        self.move_to_front(&task_ids);
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
                    }
                    IpcClientMsg::PauseAll => {
                        self.pause_all();
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
                    }
                    IpcClientMsg::ResumeAll => {
                        self.resume_all();
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
                    }
                    IpcClientMsg::ApprovePair { handle } => {
                        let msg = self.resolve_pair(&handle, true);
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::RejectPair { handle } => {
                        let msg = self.resolve_pair(&handle, false);
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::RpcStatus | IpcClientMsg::ConfigureRpc{..}=>unreachable!("handled by daemon event loop"),
                    IpcClientMsg::RegenerateToken => {
                        let msg = self.regenerate_token();
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::SetHfToken { token } => {
                        let msg = self.set_hf_token(token);
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::SaveConfig {
                        expected_revision,
                        config,
                    } => {
                        let msg = self.save_config(expected_revision, config);
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::ProbeMirrors { provider } => {
                        let clients = match HttpClients::acquire_with_connection(&mut self.clients,&self.config.proxy,&self.config.network.connection) {
                            Ok(clients) => clients,
                            Err(error) => {
                                let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Error(error)));
                                return;
                            }
                        };
                        let hf_cfg = self.config.huggingface.clone();
                        let rev_ref = self.state_revision.clone();
                        tokio::spawn(async move {
                            let results = match provider {
                                ProviderKind::Github => probe_github_mirrors(&clients).await,
                                ProviderKind::HuggingFace => probe_hf_mirrors(&clients, &hf_cfg).await,
                                _ => Vec::new(),
                            };
                            let _ = reply.send((
                                rev_ref.load(Ordering::Relaxed),
                                IpcServerMsg::MirrorResults { provider, results },
                            ));
                        });
                    }
                    IpcClientMsg::ShowOrFocusUi { route } => {
                        self.ensure_ui(route);
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
                    }
                    IpcClientMsg::OpenUrls { urls } => {
                        let msg = match self.open_urls(urls) {
                            Ok(()) => IpcServerMsg::Ack,
                            Err(err) => IpcServerMsg::Error(TaskError::permanent("storage_error", err, None)),
                        };
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::RouteHandled { route_id } => {
                        self.pending_routes.retain(|r| r.route_id != route_id);
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
                    }
                    IpcClientMsg::ShutdownDaemon => {
                        self.send_shutting_down();
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
                        let token = self.shutdown_token.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            token.cancel();
                        });
                    }
                }
            }
        }
    }

    fn handle_ipc_create_task(&mut self, spec: CreateTaskSpec) -> IpcServerMsg {
        self.create_transfer(spec,Default::default(),None)
    }

    fn resolve_category(
        &self,
        category_id: Option<String>,
        filename: &str,
        explicit_folder: bool,
    ) -> Result<(Option<String>, Option<PathBuf>, bool), TaskError> {
        match category_id {
            // Empty string explicitly selects "uncategorized" and skips auto-routing.
            Some(id) if id.trim().is_empty() => Ok((
                None,
                (!explicit_folder).then(|| self.config.download_folder.clone()),
                false,
            )),
            Some(id) => {
                let Some(rule) = self.config.categories.rules.iter().find(|c| c.category_id == id) else {
                    return Err(TaskError::permanent(
                        "invalid_category",
                        "分类已更改，请重新选择。",
                        None,
                    ));
                };
                let route = (!explicit_folder).then(|| {
                    rule.directory(&self.config.download_folder)
                        .unwrap_or_else(|| self.config.download_folder.clone())
                });
                Ok((Some(id), route, false))
            }
            None => {
                let matched = self
                    .config
                    .categories
                    .enabled
                    .then(|| self.config.categories.match_extension(filename))
                    .flatten()
                    .map(|c| c.category_id.clone());
                Ok((matched, None, !explicit_folder))
            }
        }
    }

    fn create_transfer(&mut self, mut spec:CreateTaskSpec,mut options:ghostdl_core::task::TransferOptions,
                       pending: Option<ProbeHandoff>)->IpcServerMsg{
        if let Some(proxy)=&options.proxy&&let Err(msg)=edit_transfer::proxy_valid(proxy){return IpcServerMsg::Error(TaskError::permanent("invalid_proxy",msg,None));}
        options.output_identity=None;
        options.verify_existing=false;
        let explicit_folder=spec.folder.is_some();
        options.auto_directory=!explicit_folder;
        let (url,hint)=if options.media.as_ref().is_some_and(|media|media.local_manifest){
            let stem=Path::new(&spec.url).file_stem().and_then(|s|s.to_str()).map(|s|format!("{s}.mp4"));
            (spec.url.clone(),stem)
        }else{match self.translate(&spec.url,&mut spec.headers){
            Ok(value)=>value,Err(e)=>return IpcServerMsg::Error(e)
        }};
        spec.url=url;
        if spec.filename.as_deref().is_none_or(|s|s.trim().is_empty()) {spec.filename=hint;}
        if !options.media.as_ref().is_some_and(|m|m.local_manifest)&&let Err(err)=transfers::validate_source(&spec.url){
            return IpcServerMsg::Error(err);
        }
        let task_id = win32::generate_id("tsk");
        if transfers::implicit_torrent(&spec.url)&&options.torrent.is_none(){
            options.torrent=Some(self.config.torrent.clone());
        }
        if options.torrent.is_some()&&!self.config.torrent_enabled{return IpcServerMsg::Error(transfers::bt_consent());}
        if let Err(err)=transfers::validate_options(&spec,&options){return IpcServerMsg::Error(err);}
        if let Some(item)=&options.zip_entry && spec.filename.is_none(){spec.filename=item.rsplit('/').next().map(str::to_string);}
        if let Some(media)=&options.media{
            if let Err(e)=crate::runtimes::check_media(&self.storage,&spec.url,media){return IpcServerMsg::Error(e);}
            let ext=if media.format.is_empty(){"mp4"}else{&*media.format};
            let name=spec.filename.clone().or_else(||extract_url_basename(&spec.url)).unwrap_or_else(||format!("media_{task_id}"));
            let stem=Path::new(&name).file_stem().and_then(|s|s.to_str()).unwrap_or("media");
            spec.filename=Some(format!("{stem}.{ext}"));
        }
        let policy = spec.conflict_policy.unwrap_or(self.config.conflict_policy);
        let workers = spec.workers.unwrap_or(self.config.initial_workers);

        let check_name = spec
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| sanitize_windows_filename(s, &task_id))
            .or_else(|| {
                extract_url_basename(&spec.url).map(|s| sanitize_windows_filename(&s, &task_id))
            })
            .unwrap_or_else(|| format!("download_{task_id}"));

        let (category_id, category_folder, auto_directory) =
            match self.resolve_category(options.category_id.take(), &check_name, explicit_folder) {
                Ok(v) => v,
                Err(err) => return IpcServerMsg::Error(err),
            };
        options.category_id = category_id;
        options.auto_directory = auto_directory;

        let folder=spec.folder.or(category_folder).unwrap_or_else(||self.config.categories.output(&self.config.download_folder,&check_name));
        if !folder.is_absolute() || std::fs::create_dir_all(&folder).is_err() {
            return IpcServerMsg::Error(TaskError::permanent(
                "invalid_folder",format!("无效或无法创建的保存目录: {}",folder.display()),None
            ));
        }
        if policy == ConflictPolicy::Ask && folder.join(&check_name).exists() {
            if options.ftp_login.is_some()||options.sha256.is_some()||options.zip_entry.is_some()||options.media.is_some()||options.torrent.is_some(){
                return IpcServerMsg::Error(TaskError::permanent("name_conflict","已有同名文件，请更改名称或选择自动改名。",None));
            }
            let draft_id = spec.draft_id.unwrap_or_else(|| win32::generate_id("drf"));
            let draft = DraftSummary {
                pinned:false,
                draft_id: draft_id.clone(),
                task_id: task_id.clone(),
                url: spec.url,
                suggested_name: check_name,
                output_folder: folder,
                file_size: None,
                supports_range: false,
                workers: workers.clamp(1, self.config.max_workers),
                provider: ProviderKind::Direct,
                source: "ipc".to_string(),
                headers: spec.headers,
                reason: Some("目标目录已存在同名文件，请确认保存名称".to_string()),
                created_at: now_unix_secs(),
            };
            if let Err(err) = self.save_draft(draft) {
                return IpcServerMsg::Error(TaskError::permanent("storage_error", err, None));
            }
            self.broadcast_drafts();
            self.ensure_ui(UiRoute::Draft(draft_id.clone()));
            return IpcServerMsg::Created {
                task_id,
                drafted: true,
                draft_id: Some(draft_id),
            };
        }

        let (mut entry, _) = match self.build_new_task_entry(
            task_id.clone(),
            spec.url,
            spec.filename.as_deref(),
            folder,
            spec.headers,
            workers,
            policy,
            spec.auto_start,
        ) {
            Ok(v) => v,
            Err(err) => return IpcServerMsg::Error(err),
        };
        if options.media.is_some(){entry.record.provider=ProviderKind::Media;}
        if options.zip_entry.is_some(){entry.record.provider=ProviderKind::Zip;}
        if options.torrent.is_some(){entry.record.provider=ProviderKind::Torrent;}
        entry.record.expected_sha256=options.sha256.clone();
        entry.record.options=options;
        if let Err(e) = self.storage.save_task(&entry.record) {
            return IpcServerMsg::Error(TaskError::permanent("storage_error", e, None));
        }
        let probe = pending.and_then(|value| value.take(&self.config, &entry.record));
        self.tasks.insert(task_id.clone(), entry);
        if spec.auto_start {
            self.schedule_queue(Some(task_id.clone()), probe);
        }
        self.broadcast_snapshots_now();
        IpcServerMsg::Created {
            task_id,
            drafted: false,
            draft_id: spec.draft_id,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_confirm_draft(
        &mut self,
        draft_id: &str,
        filename: String,
        folder: PathBuf,
        workers: u16,
        auto_start: bool,
        conflict_policy: Option<ConflictPolicy>,
        headers: Option<BTreeMap<String, String>>,
        category_id: Option<String>,
        torrent_files: Option<Vec<u32>>,
    ) -> IpcServerMsg {
        let Some(draft) = self.drafts.get(draft_id).cloned() else {
            return IpcServerMsg::Error(TaskError::permanent(
                "draft_not_found",
                "草稿不存在或已处理",
                None,
            ));
        };

        let torrent = transfers::implicit_torrent(&draft.url);
        if torrent_files.as_ref().is_some_and(|files| !torrent || files.is_empty()) {
            return IpcServerMsg::Error(TaskError::permanent(
                "invalid_torrent_selection",
                "请选择有效的种子文件。",
                None,
            ));
        }

        let task_id = draft.task_id.clone();
        // Idempotent recovery if the task was already persisted before draft deletion.
        if self.tasks.contains_key(&task_id) {
            self.drafts.remove(draft_id);
            self.storage.delete_draft(draft_id);
            self.pending_routes
                .retain(|r| r.route != UiRoute::Draft(draft_id.to_string()));
            self.broadcast_drafts();
            return IpcServerMsg::Created {
                task_id,
                drafted: false,
                draft_id: Some(draft_id.to_string()),
            };
        }

        if !folder.is_absolute() || std::fs::create_dir_all(&folder).is_err() {
            return IpcServerMsg::Error(TaskError::permanent(
                "invalid_folder",
                format!("无效的保存目录: {}", folder.display()),
                None,
            ));
        }

        let policy = conflict_policy.unwrap_or(self.config.conflict_policy);
        let eff_headers = headers.unwrap_or(draft.headers);
        if torrent&&!self.config.torrent_enabled{return IpcServerMsg::Error(transfers::bt_consent());}
        if torrent&&!eff_headers.is_empty(){return IpcServerMsg::Error(TaskError::permanent("invalid_torrent_headers","种子任务不支持自定义请求头。",None));}
        let (mut entry, _) = match self.build_new_task_entry(
            task_id.clone(),
            draft.url,
            Some(&filename),
            folder,
            eff_headers,
            workers,
            policy,
            auto_start,
        ) {
            Ok(v) => v,
            Err(err) => return IpcServerMsg::Error(err),
        };
        if policy == ConflictPolicy::Ask && entry.record.output_path().exists() {
            return IpcServerMsg::Error(TaskError::permanent(
                "file_conflict",
                format!("目标目录已存在同名文件: {}", entry.record.name),
                None,
            ));
        }
        let (resolved_category, _, _) =
            match self.resolve_category(category_id, &entry.record.name, true) {
                Ok(v) => v,
                Err(err) => return IpcServerMsg::Error(err),
            };
        entry.record.options.category_id = resolved_category;
        entry.record.options.auto_directory = false;
        if torrent {
            let mut options = self.config.torrent.clone();
            if let Some(files) = torrent_files {
                options.files = files;
            }
            entry.record.provider = ProviderKind::Torrent;
            entry.record.options.torrent = Some(options);
        }
        // Commit the task durably BEFORE removing the draft from memory or disk.
        if let Err(e) = self.storage.save_task(&entry.record) {
            return IpcServerMsg::Error(TaskError::permanent("storage_error", e, None));
        }

        self.drafts.remove(draft_id);
        self.storage.delete_draft(draft_id);
        self.pending_routes
            .retain(|r| r.route != UiRoute::Draft(draft_id.to_string()));
        self.broadcast_drafts();

        self.tasks.insert(task_id.clone(), entry);
        if auto_start {
            self.schedule_queue(Some(task_id.clone()), None);
        }
        self.broadcast_snapshots_now();
        IpcServerMsg::Created {
            task_id,
            drafted: false,
            draft_id: Some(draft_id.to_string()),
        }
    }

    fn resolve_pair(&mut self, handle: &str, approved: bool) -> IpcServerMsg {
        let matches = self
            .pending_pair
            .as_ref()
            .is_some_and(|p| p.handle == handle);
        if !matches {
            return IpcServerMsg::Error(TaskError::permanent(
                "pair_not_found",
                "配对请求已失效或不存在",
                None,
            ));
        }
        let mut pair = self.pending_pair.take().unwrap();
        let reply_msg = if approved {
            BrowserServerMsg::PairResult {
                request_id: pair.request_id.clone(),
                ok: true,
                token: Some(self.config.browser.pair_token.clone()),
                message: "配对成功".to_string(),
            }
        } else {
            BrowserServerMsg::PairResult {
                request_id: pair.request_id.clone(),
                ok: false,
                token: None,
                message: "已拒绝配对请求".to_string(),
            }
        };
        if let Some(tx) = pair.reply_tx.take() {
            let _ = tx.send(reply_msg);
        }
        self.pending_routes
            .retain(|r| r.route != UiRoute::Pair(pair.handle.clone()));
        self.broadcast_pair();
        IpcServerMsg::Ack
    }

    fn handle_pair_timeout(&mut self, handle: &str, generation: u64) {
        let expired = self
            .pending_pair
            .as_ref()
            .is_some_and(|p| p.handle == handle && p.generation == generation);
        if !expired {
            return;
        }
        if let Some(mut pair) = self.pending_pair.take() {
            if let Some(tx) = pair.reply_tx.take() {
                let _ = tx.send(BrowserServerMsg::PairResult {
                    request_id: pair.request_id.clone(),
                    ok: false,
                    token: None,
                    message: "配对请求已超时".to_string(),
                });
            }
            self.pending_routes
                .retain(|r| r.route != UiRoute::Pair(pair.handle.clone()));
            self.broadcast_pair();
        }
    }

    fn regenerate_token(&mut self) -> IpcServerMsg {
        let new_token = win32::generate_url_safe_token(24);
        let mut updated = self.config.clone();
        updated.browser.pair_token = new_token.clone();
        if let Err(e) = self.storage.save_config(&updated) {
            return IpcServerMsg::Error(TaskError::permanent("storage_error", e, None));
        }
        self.config = updated;
        self.config_revision = self.config_revision.saturating_add(1);
        self.ws_sessions.disconnect_authenticated();
        self.broadcast_config();
        IpcServerMsg::TokenRegenerated { token: new_token }
    }

    fn set_hf_token(&mut self, token: Option<String>) -> IpcServerMsg {
        if let Err(e) = self.storage.save_hf_token(token) {
            return IpcServerMsg::Error(TaskError::permanent("storage_error", e, None));
        }
        self.hf_token = self.storage.load_hf_token();
        let mut updated = self.config.clone();
        updated.huggingface.has_token = self.hf_token.is_some();
        if let Err(e) = self.storage.save_config(&updated) {
            return IpcServerMsg::Error(TaskError::permanent("storage_error", e, None));
        }
        self.config = updated;
        self.config_revision = self.config_revision.saturating_add(1);
        self.broadcast_config();
        IpcServerMsg::Ack
    }

    fn save_config(&mut self, expected_revision: u64, mut next: AppConfig) -> IpcServerMsg {
        if expected_revision != self.config_revision {
            return IpcServerMsg::Error(TaskError::permanent(
                "config_conflict",
                "配置已被更新，请刷新后重试",
                None,
            ));
        }
        // Keep daemon-managed secrets intact.
        next.browser.pair_token = self.config.browser.pair_token.clone();
        next.huggingface.has_token = self.hf_token.is_some();
        next.normalize();
        if let Err(message)=next.categories.validate(){
            return IpcServerMsg::Error(TaskError::permanent("invalid_category",message,None));
        }
        if next.huggingface.mirror != self.config.huggingface.mirror
            || next.huggingface.custom_mirror != self.config.huggingface.custom_mirror
            || !next.huggingface.enabled {
            // A user's trust decision is scoped to the selected mirror.
            next.huggingface.allow_token_on_mirror = false;
        }

        let proxy_changed = next.proxy != self.config.proxy;
        if proxy_changed && next.proxy.mode==ghostdl_core::config::ProxyMode::Custom{
            if let Err(e)=crate::network_rules::validate_proxy(&next.proxy)
                .and_then(|_|next.network.remember_proxy(next.proxy.custom_url.as_deref().unwrap_or_default())){
                return IpcServerMsg::Error(TaskError::permanent("invalid_proxy",e.to_string(),None));
            }
        }
        if let Err(e)=next.network.validate(){
            return IpcServerMsg::Error(TaskError::permanent("invalid_network",e.to_string(),None));
        }
        if proxy_changed && let Err(e) = HttpClients::validate(&next.proxy) {
            return IpcServerMsg::Error(TaskError::permanent("invalid_proxy", e, None));
        }

        let autostart_changed = next.auto_start != self.config.auto_start && self.enable_autostart_sync;
        if autostart_changed && let Err(e) = win32::set_autostart(next.auto_start) {
            return IpcServerMsg::Error(TaskError::permanent("autostart", e, None));
        }
        if let Err(e) = self.storage.save_config(&next) {
            if autostart_changed {
                let _ = win32::set_autostart(self.config.auto_start);
            }
            return IpcServerMsg::Error(TaskError::permanent("storage_error", e, None));
        }

        if proxy_changed || self.config.network.connection!=next.network.connection {
            self.clients = None;
            self.alternate_clients = None;
        }
        let ws_changed = next.browser.enabled != self.config.browser.enabled
            || next.browser.port != self.config.browser.port
            || next.browser.auto_select_port != self.config.browser.auto_select_port;
        let global_workers_changed = next.max_global_workers != self.config.max_global_workers;

        if let Some(tray) = &self.tray_handle {
            tray.set_theme(next.theme);
            tray.set_visible(!next.hide_tray_icon);
            tray.monitor_clipboard(self.enable_autostart_sync && next.clipboard_suggestions);
        }
        self.limiter.set_rate(next.effective_speed_limit_bps());
        if global_workers_changed {
            self.worker_budget.resize(next.max_global_workers as usize);
        }
        if self.idle_optimized && self.config.efficiency_mode != next.efficiency_mode {
            win32::set_efficiency_mode(next.efficiency_mode);
        }
        if self.idle_optimized && next.trim_idle_working_set && !self.config.trim_idle_working_set {
            win32::trim_working_set();
        }

        ghostdl_core::language::select(&next.language);
        if !next.download_panel && self.config.download_panel{self.revoke_panels();}
        if !next.clipboard_suggestions || next.clipboard_ignore!=self.config.clipboard_ignore{self.set_suggestion(None);}
        self.config = next;
        self.config_revision = self.config_revision.saturating_add(1);

        if ws_changed {
            self.restart_browser_transport();
        }

        self.broadcast_config();
        self.schedule_tasks();
        IpcServerMsg::Ack
    }

    fn handle_ws_command(&mut self, cmd: WsCommand) {
        match cmd {
            WsCommand::SessionConnected { session_id, outbox } => {
                self.ws_sessions.insert(session_id, outbox);
                self.broadcast_listen_state();
            }
            WsCommand::SessionClosed { session_id } => {
                self.ws_sessions.remove(session_id);
                if self
                    .pending_pair
                    .as_ref()
                    .is_some_and(|p| p.session_id == session_id)
                {
                    if let Some(pair) = self.pending_pair.take() {
                        let pair_route = UiRoute::Pair(pair.handle);
                        self.pending_routes.retain(|r| r.route != pair_route);
                    }
                    self.broadcast_pair();
                }
                self.broadcast_listen_state();
            }
            WsCommand::PairRequest {
                session_id,
                request_id,
                peer_address,
                extension_version,
                client_kind,
                reply,
            } => {
                self.daemon_idle_since = None;
                if let Some(existing) = self.pending_pair.as_ref() {
                    if existing.session_id != session_id {
                        let _ = reply.send(BrowserServerMsg::PairResult {
                            request_id,
                            ok: false,
                            token: None,
                            message: "已有配对请求待处理".to_string(),
                        });
                        return;
                    }
                    if let Some(mut old) = self.pending_pair.take() {
                        if let Some(old_tx) = old.reply_tx.take() {
                            let _ = old_tx.send(BrowserServerMsg::PairResult {
                                request_id: old.request_id,
                                ok: false,
                                token: None,
                                message: "已被新的配对请求替换".to_string(),
                            });
                        }
                        let old_route = UiRoute::Pair(old.handle);
                        self.pending_routes.retain(|r| r.route != old_route);
                    }
                }
                let pair_gen = self.next_pair_gen;
                self.next_pair_gen = self.next_pair_gen.saturating_add(1);
                let handle = win32::generate_id("pair");
                self.pending_pair = Some(PendingPairState {
                    handle: handle.clone(),
                    session_id,
                    generation: pair_gen,
                    request_id,
                    peer_address,
                    extension_version,
                    client_kind,
                    reply_tx: Some(reply),
                });
                let timeout_tx = self.pair_timeout_tx.clone();
                let handle_c = handle.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(PAIR_TIMEOUT).await;
                    let _ = timeout_tx.send((handle_c, pair_gen));
                });
                self.broadcast_pair();
                self.ensure_ui(UiRoute::Pair(handle));
            }
            WsCommand::Authenticate {
                session_id,
                token,
                extension_version,
                client_kind,
                install_type,
                reply,
            } => {
                let ok = constant_time_eq(&token, &self.config.browser.pair_token);
                if ok {
                    self.ws_sessions.set_authenticated(
                        session_id,
                        BrowserSessionView {
                            install_type,
                            version: extension_version,
                            client_kind,
                        },
                    );
                    self.broadcast_listen_state();
                }
                let _ = reply.send(ok);
            }
            WsCommand::SubscribeTasks { session_id, reply } => {
                if !self.config.browser.enabled || !self.ws_sessions.is_authenticated(session_id) {
                    return;
                }
                self.ws_sessions.set_subscribed(session_id);
                let _ = reply.send(self.build_browser_summaries());
                if self.may_check_automatically() {
                    let updates = self.updates.clone();
                    let path = self.data_dir.join("updates.json");
                    let proxy = self.config.proxy.clone();
                    let tx = self.update_tx.clone();
                    tokio::spawn(async move {
                        if let Ok((_, Some(latest))) = updates.check(path, proxy, false).await {
                            let _ = tx.send((session_id, latest));
                        }
                    });
                }
            }
            WsCommand::CreateTask {
                session_id,
                request_id,
                source,
                title,
                draft,
                payload,
                reply,
            } => {
                self.daemon_idle_since = None;
                if !self.config.browser.enabled || !self.ws_sessions.is_authenticated(session_id) {
                    let _ = reply.send(BrowserServerMsg::Error {
                        request_id: Some(request_id), code: "unauthorized".into(),
                        message: "浏览器连接已关闭".into(),
                    });
                    return;
                }
                self.idle_exit_since = None;
                let (result_msg, post_action) =
                    self.handle_ws_create_task(request_id, &source, title.as_deref(), draft, payload);
                // CRITICAL ordering: enqueue CreateTaskResult into the session's direct outbox
                // BEFORE broadcasting any updated TaskSnapshot.
                self.ws_sessions.send_direct(session_id, &result_msg);
                if let BrowserServerMsg::CreateTaskResult {
                    status: CreateTaskResultStatus::Rejected,
                    message: Some(message),
                    ..
                } = &result_msg
                    && let Some(tray) = &self.tray_handle
                {
                    // Browser download interception may discard a rejected result.
                    tray.notify_error(message);
                }
                let _ = reply.send(result_msg);
                match post_action {
                    WsCreatePostAction::None => {}
                    WsCreatePostAction::BroadcastCreated => {
                        self.broadcast_snapshots_now();
                    }
                    WsCreatePostAction::BroadcastDraft(draft_id) => {
                        self.broadcast_drafts();
                        self.broadcast_snapshots_now();
                        self.ensure_ui(UiRoute::Draft(draft_id));
                    }
                }
            }
            WsCommand::TaskAction {
                session_id,
                request_id,
                task_id,
                action,
                reply,
            } => {
                if !self.config.browser.enabled || !self.ws_sessions.is_authenticated(session_id) {
                    let _ = reply.send(BrowserServerMsg::TaskActionResult {
                        request_id, ok: false, message: Some("浏览器连接已关闭".into()),
                    });
                    return;
                }
                self.idle_exit_since = None;
                let msg = match self.execute_task_action(&task_id, action, true) {
                    Ok(()) => BrowserServerMsg::TaskActionResult {
                        request_id,
                        ok: true,
                        message: None,
                    },
                    Err(err) => BrowserServerMsg::TaskActionResult {
                        request_id,
                        ok: false,
                        message: Some(err),
                    },
                };
                let _ = reply.send(msg);
            }
        }
    }

    fn handle_ws_create_task(
        &mut self,
        request_id: String,
        source: &str,
        title: Option<&str>,
        draft_opt: Option<bool>,
        payload: BrowserPayload,
    ) -> (BrowserServerMsg, WsCreatePostAction) {
        let reject = |msg: String| {
            (
                BrowserServerMsg::CreateTaskResult {
                    request_id: request_id.clone(),
                    status: CreateTaskResultStatus::Rejected,
                    task_id: None,
                    message: Some(msg),
                },
                WsCreatePostAction::None,
            )
        };

        match source {
            "resource" | "download" | "handoff" => {}
            "resource_merge" => return reject("暂不支持多资源合并下载 (resource_merge)".into()),
            "page_media" => return reject("暂不支持页面流媒体抓取下载 (page_media)".into()),
            _ => return reject(format!("未知的任务来源: {source}")),
        }
        if payload
            .decryption_keys
            .as_ref()
            .is_some_and(|keys| !keys.is_empty())
        {
            return reject("暂不支持加密流媒体解密下载".to_string());
        }
        if payload
            .resources
            .as_ref()
            .is_some_and(|res| res.len() > 1)
        {
            return reject("暂不支持多资源合并下载".to_string());
        }

        let single_res = payload.resources.as_ref().and_then(|r| r.first());
        let raw_url = payload
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| single_res.map(|r| r.url.trim()).filter(|s| !s.is_empty()));
        let Some(url) = raw_url else {
            return reject("缺少有效的下载链接".to_string());
        };
        // GD4B 3.0.3 sends context-menu links as resources. Only accept
        // remote peer URIs, without browser credentials or an output path.
        // Even an explicit draft=false must not start a peer download.
        use crate::associations::{AssociationKind, validate_invocation};
        let peer = if url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("magnet:?")) {
            Some(AssociationKind::Magnet)
        } else if transfers::is_ed2k(url) {
            Some(AssociationKind::Ed2k)
        } else {
            None
        };
        if let Some(kind) = peer {
            if source != "resource" || payload.path.is_some() || payload.media.is_some()
                || single_res.is_some()
            {
                return reject("点对点链接须单独发送并在桌面端确认。".into());
            }
            if let Err(err) = validate_invocation(kind, url.as_ref()) {
                return reject(err.message);
            }
            let (url, name) = match kind {
                AssociationKind::Ed2k => match crate::ed2k_pack::preview(url) {
                    Ok(link) => (link.final_url, Some(link.filename)),
                    Err(err) => return reject(err.message),
                },
                _ => (url.to_string(), None),
            };
            let (draft, task) = match self.save_link_draft(&url, name, source) {
                Ok(ids) => ids,
                Err(message) => return reject(message),
            };
            return (
                BrowserServerMsg::CreateTaskResult {
                    request_id,
                    status: CreateTaskResultStatus::Drafted,
                    task_id: Some(task),
                    message: None,
                },
                WsCreatePostAction::BroadcastDraft(draft),
            );
        }
        let mut headers=payload.headers.or_else(||single_res.and_then(|r|r.headers.clone())).unwrap_or_default();
        let (translated,link_filename)=match self.translate(url,&mut headers){
            Ok(value)=>value,Err(e)=>return reject(e.message),
        };
        let url=translated.as_str();
        let parsed = match parse_http_url(url) {
            Ok(u) => u,
            Err(err) => return reject(err.message),
        };
        let task_id = win32::generate_id("tsk");
        let url_name = extract_url_basename(parsed.as_str());
        let filename = payload
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                single_res
                    .and_then(|r| r.filename.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let manifest_suffix = url_name
            .as_deref()
            .and_then(browser_manifest_suffix)
            .or_else(|| filename.and_then(browser_manifest_suffix));
        let mut base_name = filename
            .or(link_filename.as_deref())
            .or(url_name.as_deref())
            .map(|s| sanitize_windows_filename(s, &task_id))
            .unwrap_or_else(|| format!("download_{task_id}"));
        if let Some(suffix) = manifest_suffix {
            base_name = preserve_title_suffix(&base_name, &format!("playlist.{suffix}"), &task_id);
        }
        let mut final_name = match title.map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => preserve_title_suffix(t, &base_name, &task_id),
            None => base_name,
        };

        if let Some(options)=&payload.media{
            if options.local_manifest||options.audio_url.as_deref().is_some_and(|audio|
                parse_http_url(audio).map_or(true,|u|u.origin()!=parsed.origin())){
                return reject("扩展仅能配对同一来源的网络媒体。".into());
            }
            if source=="handoff"||!headers.is_empty()||payload.path.is_some()||draft_opt==Some(true){
                return reject("媒体处理只接受手动选择的公开链接，请勿同时传入请求头或指定保存位置。".into());
            }
            if let Err(e)=crate::runtimes::check_media(&self.storage,url,options){return reject(e.message);}
            let ext=if options.format.is_empty(){"mp4"}else{options.format.as_str()};
            final_name = browser_media_name(&final_name, ext);
        }

        let workers = payload
            .pre_block_num
            .filter(|&n| n > 0)
            .map(|n| n.min(self.config.max_workers as i64) as u16)
            .unwrap_or(self.config.initial_workers)
            .clamp(1, self.config.max_workers);
        let hint_size = payload
            .size
            .or_else(|| single_res.and_then(|r| r.size))
            .filter(|&n| n > 0)
            .map(|n| n as u64);
        let supports_range = payload
            .supports_range
            .or_else(|| single_res.and_then(|r| r.supports_range))
            .unwrap_or(false);

        let mut folder = self.config.categories.output(&self.config.download_folder, &final_name);
        let mut invalid_folder_reason: Option<String> = None;
        if let Some(raw_path) = payload.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let p = PathBuf::from(raw_path);
            if p.is_absolute() && std::fs::create_dir_all(&p).is_ok() {
                folder = p;
            } else {
                invalid_folder_reason = Some(format!("浏览器指定的保存目录无效: {raw_path}"));
            }
        } else if !folder.is_absolute() || std::fs::create_dir_all(&folder).is_err() {
            invalid_folder_reason = Some("默认保存目录不可用，请重新选择".to_string());
        }

        let ask_conflict =
            self.config.conflict_policy == ConflictPolicy::Ask && folder.join(&final_name).exists();
        let mut reasons = Vec::new();
        if manifest_suffix.is_some() && payload.media.is_none() {
            reasons.push("本次仅保存清单文件。若要导出媒体，请改用「媒体下载」。".to_string());
        }
        reasons.extend(invalid_folder_reason);
        if ask_conflict {
            reasons.push("目标目录已存在同名文件，请确认保存名称".to_string());
        }
        let should_draft =
            draft_opt.unwrap_or(self.config.browser.should_draft_taken_download) || !reasons.is_empty();

        // A live browser download is still available. Don't create a second
        // interactive copy if it needs a decision or has no usable destination.
        if payload.media.is_some()&&should_draft{return reject("请先检查默认保存位置和同名文件设置。".into());}
        if source == "handoff" && should_draft {
            return reject("此下载需要确认，已交由浏览器继续".into());
        }
        if should_draft {
            let draft_id = win32::generate_id("drf");
            let reason = (!reasons.is_empty()).then(|| reasons.join("。"));
            let draft = DraftSummary {
                pinned:false,
                draft_id: draft_id.clone(),
                task_id: task_id.clone(),
                url: url.to_string(),
                suggested_name: final_name,
                output_folder: folder,
                file_size: hint_size,
                supports_range,
                workers,
                provider: detect_provider(url, &self.config.huggingface),
                source: source.to_string(),
                headers,
                reason: reason.clone(),
                created_at: now_unix_secs(),
            };
            if let Err(err) = self.save_draft(draft) {
                return reject(err);
            }
            return (
                BrowserServerMsg::CreateTaskResult {
                    request_id,
                    status: CreateTaskResultStatus::Drafted,
                    task_id: Some(task_id),
                    message: reason,
                },
                WsCreatePostAction::BroadcastDraft(draft_id),
            );
        }

        // Reserve a durable, paused record before allowing the extension to
        // cancel its transfer. Only a separate, idempotent resume starts I/O.
        let handoff = source == "handoff";
        let (mut entry, _) = match self.build_new_task_entry(
            task_id.clone(),
            url.to_string(),
            Some(&final_name),
            folder,
            headers,
            workers,
            self.config.conflict_policy,
            !handoff,
        ) {
            Ok(v) => v,
            Err(err) => return reject(err.message),
        };
        entry.record.options.auto_directory=payload.path.as_deref().is_none_or(|s|s.trim().is_empty());
        if self.config.categories.enabled {
            entry.record.options.category_id = self
                .config
                .categories
                .match_extension(&entry.record.name)
                .map(|c| c.category_id.clone());
        }
        if let Some(media)=payload.media{
            entry.record.provider=ProviderKind::Media;
            entry.record.options.media=Some(media);
        }
        if handoff {
            entry.handoff_at = Some(Instant::now());
        }
        if let Err(e) = self.storage.save_task(&entry.record) {
            return reject(e);
        }
        self.tasks.insert(task_id.clone(), entry);
        if !handoff {
            self.schedule_queue(Some(task_id.clone()), None);
        }

        (
            BrowserServerMsg::CreateTaskResult {
                request_id,
                status: CreateTaskResultStatus::Created,
                task_id: Some(task_id),
                message: None,
            },
            WsCreatePostAction::BroadcastCreated,
        )
    }

    async fn graceful_shutdown(&mut self) {
        self.send_shutting_down();
        self.persist_waiting_order();

        if let Some(mut pair) = self.pending_pair.take() {
            if let Some(tx) = pair.reply_tx.take() {
                let _ = tx.send(BrowserServerMsg::PairResult {
                    request_id: pair.request_id,
                    ok: false,
                    token: None,
                    message: "下载器正在退出".to_string(),
                });
            }
        }

        let mut joins = Vec::new();
        for entry in self.tasks.values_mut() {
            if let Some(cancel) = entry.cancel.take() {
                cancel.cancel();
            }
            if let Some(join) = entry.join.take() {
                joins.push(join);
            }
        }
        if !joins.is_empty() {
            let _ = tokio::time::timeout(Duration::from_secs(5), async move {
                for j in joins {
                    let _ = j.await;
                }
            })
            .await;
        }

        if !self.removals.is_empty(){
            let _=tokio::time::timeout(Duration::from_secs(8),async{while self.removals.join_next().await.is_some(){}}).await;
        }
        if let Some(ws) = self.ws_handle.take() {
            ws.stop();
        }
        self.ui_clients
            .flush_and_close(Duration::from_millis(800))
            .await;
        if let Some(tray) = &self.tray_handle {
            tray.request_close();
        }
        self.sync_keep_awake(false);
    }
}

impl Drop for DaemonCoordinator {
    fn drop(&mut self) {
        if self.keep_awake {
            win32::set_keep_awake(false);
            self.keep_awake = false;
        }
    }
}

fn browser_media_name(name: &str, format: &str) -> String {
    let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("media");
    let stem = if browser_manifest_suffix(name).is_some() &&
        (browser_manifest_suffix(stem).is_some() || Path::new(stem).extension().and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(format)))
    {
        Path::new(stem).file_stem().and_then(|s| s.to_str()).unwrap_or(stem)
    } else {
        stem
    };
    sanitize_windows_filename(&format!("{stem}.{format}"), "media")
}

fn browser_manifest_suffix(filename: &str) -> Option<&str> {
    Path::new(filename)
        .extension()
        .and_then(|suffix| suffix.to_str())
        .filter(|suffix| {
            ["m3u", "m3u8", "mpd"]
                .iter()
                .any(|candidate| suffix.eq_ignore_ascii_case(candidate))
        })
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn launcher_probe_is_limited_to_fresh_matching_direct_requests() {
        let tmp = tempfile::tempdir().unwrap();
        let mut task = crate::tests::make_test_record(
            tmp.path(), "https://example.invalid/data".into(), "data", 1,
        );
        let url = task.source_url.clone();
        let handoff = || {
            let (sender, result) = oneshot::channel();
            let info = ghostdl_core::task::ProbeResult {
                original_url: url.clone(), final_url: url.clone(), filename: "data".into(),
                file_size: Some(12), supports_range: true, provider: ProviderKind::Direct,
                active_route: "direct".into(), strong_etag: None, last_modified: None,
                content_type: None, pinned_revision: None, expected_sha256: None,
            };
            assert!(sender.send((AppConfig::default(), HttpProbe::from(info))).is_ok());
            ProbeHandoff { until: Arc::new(OnceLock::from(Instant::now() + Duration::from_secs(3))), result }
        };
        let cfg = AppConfig::default();
        assert!(handoff().take(&cfg, &task).is_some());
        let mut expired = handoff();
        expired.until = Arc::new(OnceLock::from(Instant::now()));
        assert!(expired.take(&cfg, &task).is_none());
        let mut changed = cfg.clone();
        changed.proxy.bypass_proxy_for_mirrors = !changed.proxy.bypass_proxy_for_mirrors;
        assert!(handoff().take(&changed, &task).is_none());
        task.options.proxy = Some(cfg.proxy.clone());
        assert!(handoff().take(&cfg, &task).is_some());
        task.options.proxy.as_mut().unwrap().mode = ProxyMode::Direct;
        assert!(handoff().take(&cfg, &task).is_none());
        task.options.proxy = None;
        task.headers.insert("x-test".into(), "custom".into());
        assert!(handoff().take(&cfg, &task).is_none());
        task.headers.clear();
        task.source_url.push_str("?other=1");
        assert!(handoff().take(&cfg, &task).is_none());
    }

    #[test]
    fn reopen_while_closing_retries_unhandled_routes_once() {
        let connected = |first_live_route| UiLaunchState::Connected { child: None, first_live_route };
        for route in [UiRoute::Main, UiRoute::Settings, UiRoute::NewTask, UiRoute::Draft("d".into())] {
            let pending = [PendingRoute { route_id: 12, route }];
            assert!(matches!(connected(12).disconnected(&pending),
                UiLaunchState::Closing { relaunch_after_close: true, .. }));
            assert!(matches!(connected(13).disconnected(&pending), UiLaunchState::Absent));
        }
        assert!(matches!(connected(12).disconnected(&[]), UiLaunchState::Absent));
    }

    #[test]
    fn browser_export_uses_one_output_suffix_after_renaming_a_playlist() {
        for name in ["Clip.m3u8", "Clip.MP4.m3u8", "Clip.m3u8.mpd", "Clip.mp4"] {
            assert_eq!(browser_media_name(name, "mp4"), "Clip.mp4");
        }
        assert_eq!(browser_media_name("Episode.02.MPD", "mkv"), "Episode.02.mkv");
    }

    #[test]
    fn only_published_files_reach_one_hundred_percent() {
        let tmp = tempfile::tempdir().unwrap();
        let mut entry = TaskEntry::from_record(crate::tests::make_test_record(
            tmp.path(), "https://example.invalid/data".into(), "data", 1,
        ));
        entry.record.file_size = Some(100_000);
        for status in [TaskStatus::Running, TaskStatus::Finalizing, TaskStatus::Failed] {
            entry.record.status = status;
            for bytes in [99_999, 100_000] {
                entry.record.received_bytes = bytes;
                assert_eq!(entry.to_summary().progress, 99.9);
                assert_eq!(entry.to_browser_summary().progress, 99.9);
                assert_eq!(entry.to_summary().received_bytes, bytes);
            }
        }
        entry.record.status = TaskStatus::Completed;
        assert_eq!(entry.progress(), 100.0);
    }

    #[test]
    fn panel_snapshot_matches_the_desktop_without_private_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let mut record = crate::tests::make_test_record(
            tmp.path(), "https://example.invalid/download?auth=private".into(), "safe.bin", 4,
        );
        record.headers.insert("Authorization".into(), "private".into());
        record.received_bytes = 17;
        let mut entry = TaskEntry::from_record(record);
        entry.segments.push(SegmentView { start: 0, pos: 17, end: 51, active: true });
        for status in [
            TaskStatus::Waiting, TaskStatus::Probing, TaskStatus::Running, TaskStatus::Paused,
            TaskStatus::Pausing, TaskStatus::Failed, TaskStatus::Completed, TaskStatus::Finalizing,
            TaskStatus::Canceling,
        ] {
            entry.record.status = status;
            for size in [None, Some(0), Some(51), Some(u64::MAX)] {
                entry.record.file_size = size;
                let summary = entry.to_browser_summary();
                assert_eq!(summary, BrowserTaskSummary::from(&entry.to_summary()));
                let wire = serde_json::to_string(&summary).unwrap();
                for private in ["private", "headers", "sourceUrl", "outputPath", "segments"] {
                    assert!(!wire.contains(private));
                }
            }
        }
        entry.record.status = TaskStatus::Completed;
        assert!(!entry.to_browser_summary().can_open_file);
        std::fs::write(entry.record.output_path(), b"done").unwrap();
        assert!(entry.to_browser_summary().can_open_file);
    }
}

enum WsCreatePostAction {
    None,
    BroadcastCreated,
    BroadcastDraft(DraftId),
}
