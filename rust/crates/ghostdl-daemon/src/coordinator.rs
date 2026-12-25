use crate::browser_ws::{
    BrowserWsHandle, WsCommand, WsSessionRegistry, WsTaskAction, constant_time_eq, start_browser_ws,
    start_browser_ws_on_port,
};
use crate::engine::{EngineEvent, GlobalLimiter, TaskRunContext, run_download_task};
use crate::http::{HttpClients, parse_http_url};
use crate::ipc_server::{IpcCommand, IpcUiRegistry, run_ipc_server};
use crate::providers::{detect_provider, probe_github_mirrors, probe_hf_mirrors, probe_planned_url};
use crate::storage::{Storage, now_unix_secs};
use crate::win32::{self, TrayCommand, TrayHandle};
use ghostdl_core::browser::{
    BrowserPayload, BrowserServerMsg, BrowserTaskSummary, CreateTaskResultStatus,
};
use ghostdl_core::config::{AppConfig, ConflictPolicy, GITHUB_SITES};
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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const IDLE_OPTIMIZE_DELAY: Duration = Duration::from_secs(15);
const SNAPSHOT_THROTTLE: Duration = Duration::from_millis(200);
const PAIR_TIMEOUT: Duration = Duration::from_secs(120);
const TASK_SCHEMA_VERSION: u32 = 1;

pub struct CoordinatorOptions {
    pub data_dir: PathBuf,
    pub pipe_name: String,
    pub enable_ui_launch: bool,
    pub enable_autostart_sync: bool,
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
    },
    Closing {
        child: Option<std::process::Child>,
        started_at: Instant,
        relaunch_after_close: bool,
    },
}

struct TaskEntry {
    record: TaskRecord,
    output_owned_flag: Arc<AtomicBool>,
    pending_redownload: bool,
    cancel: Option<CancellationToken>,
    join: Option<tokio::task::JoinHandle<()>>,
    speed_bps: u64,
    active_workers: u16,
    segments: Vec<SegmentView>,
}

impl TaskEntry {
    fn from_record(record: TaskRecord) -> Self {
        let owned = record.output_owned;
        Self {
            record,
            output_owned_flag: Arc::new(AtomicBool::new(owned)),
            pending_redownload: false,
            cancel: None,
            join: None,
            speed_bps: 0,
            active_workers: 0,
            segments: Vec::new(),
        }
    }

    fn to_summary(&self) -> TaskSummary {
        let progress = match self.record.file_size {
            Some(0) if self.record.status == TaskStatus::Completed => 100.0,
            Some(total) if total > 0 => {
                ((self.record.received_bytes as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
            }
            _ if self.record.status == TaskStatus::Completed => 100.0,
            _ => 0.0,
        };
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
        let can_pause = matches!(
            self.record.status,
            TaskStatus::Waiting | TaskStatus::Probing | TaskStatus::Running | TaskStatus::Paused | TaskStatus::Failed
        );
        let can_open_file = self.record.status == TaskStatus::Completed && output_path.exists();
        let can_open_folder = output_path.exists() || self.record.output_folder.exists();

        TaskSummary {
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
    clients: HttpClients,
    hf_token: Option<String>,
    limiter: Arc<GlobalLimiter>,
    worker_budget: Arc<Semaphore>,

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
    snapshot_dirty: bool,
    last_snapshot_at: Instant,
    pair_timeout_tx: mpsc::UnboundedSender<(String, u64)>,
}

pub async fn run_daemon(opts: CoordinatorOptions) -> Result<Option<u16>, String> {
    let storage = Storage::open(opts.data_dir.clone())?;
    let config = storage.load_or_init_config()?;
    let hf_token = storage.load_hf_token();
    let clients = HttpClients::build(&config.proxy)?;
    let limiter = Arc::new(GlobalLimiter::new(config.effective_speed_limit_bps()));
    let worker_budget = Arc::new(Semaphore::new(config.max_global_workers as usize));

    let daemon_id = win32::generate_id("dmn");
    let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel::<IpcCommand>();
    let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<WsCommand>();
    let (engine_tx, mut engine_rx) = mpsc::unbounded_channel::<EngineEvent>();
    let (pair_timeout_tx, mut pair_timeout_rx) = mpsc::unbounded_channel::<(String, u64)>();

    let mut tasks = BTreeMap::new();
    for rec in storage.load_and_recover_tasks() {
        tasks.insert(rec.task_id.clone(), TaskEntry::from_record(rec));
    }
    let mut drafts = BTreeMap::new();
    for d in storage.load_drafts() {
        // Idempotent recovery: drop drafts whose task was already committed before a crash.
        if tasks.contains_key(&d.task_id) {
            storage.delete_draft(&d.draft_id);
            continue;
        }
        drafts.insert(d.draft_id.clone(), d);
    }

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

    let mut coord = DaemonCoordinator {
        daemon_id: daemon_id.clone(),
        pipe_name: opts.pipe_name.clone(),
        data_dir: opts.data_dir.clone(),
        storage,
        config,
        config_revision: 1,
        state_revision: Arc::new(AtomicU64::new(1)),
        clients,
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
        ui_clients: IpcUiRegistry::default(),
        ui_launch_state: UiLaunchState::Absent,
        pending_routes: Vec::new(),
        next_route_id: 1,
        engine_tx,
        shutdown_token: opts.shutdown_token.clone(),
        shutting_down_sent: false,
        enable_ui_launch: opts.enable_ui_launch,
        enable_autostart_sync: opts.enable_autostart_sync,
        tray_handle: opts.tray_handle,
        idle_since: Some(Instant::now()),
        idle_optimized: false,
        snapshot_dirty: false,
        last_snapshot_at: Instant::now(),
        pair_timeout_tx,
    };

    // Start browser WS listener if enabled.
    coord.restart_ws_listener();
    let bound_ws_port = coord.listen_state.port;

    // Start Windows named-pipe IPC listener with separate accept vs force-close tokens so
    // ShuttingDown and final Ack frames flush cleanly before pipes disconnect.
    let ipc_accept_cancel = opts.shutdown_token.child_token();
    let ipc_force_close = CancellationToken::new();
    let ipc_task = tokio::spawn(run_ipc_server(
        opts.pipe_name.clone(),
        daemon_id,
        ipc_tx,
        ipc_accept_cancel,
        ipc_force_close.clone(),
    ));

    if !opts.startup_urls.is_empty() {
        coord.open_urls(opts.startup_urls);
    } else if let Some(route) = opts.startup_route {
        coord.ensure_ui(route);
    }

    let mut tray_rx = opts.tray_rx;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = opts.shutdown_token.cancelled() => break,
            Some(ev) = engine_rx.recv() => {
                coord.handle_engine_event(ev);
            }
            Some(cmd) = ipc_rx.recv() => {
                coord.handle_ipc_command(cmd);
            }
            Some(cmd) = ws_rx.recv() => {
                coord.handle_ws_command(cmd);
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
            _ = tick.tick() => {
                coord.on_tick();
            }
        }
    }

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
        let order: Vec<String> = self.pending_queue.iter().cloned().collect();
        let _ = self.storage.save_waiting_order(&order);
    }

    fn send_shutting_down(&mut self) {
        if self.shutting_down_sent {
            return;
        }
        self.shutting_down_sent = true;
        let rev = self.next_state_rev();
        self.ui_clients
            .broadcast_event(rev, IpcServerMsg::ShuttingDown);
    }

    fn restart_ws_listener(&mut self) {
        if let Some(old) = self.ws_handle.take() {
            old.stop();
        }
        if !self.config.browser.enabled {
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
        self.build_sorted_summaries()
            .iter()
            .map(BrowserTaskSummary::from)
            .collect()
    }

    fn build_drafts_vec(&self) -> Vec<DraftSummary> {
        let mut out: Vec<DraftSummary> = self.drafts.values().cloned().collect();
        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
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
        }
    }

    fn broadcast_snapshots_now(&mut self) {
        self.snapshot_dirty = false;
        self.last_snapshot_at = Instant::now();
        let tasks = self.build_sorted_summaries();
        let waiting_order: Vec<TaskId> = self.pending_queue.iter().cloned().collect();
        let total_speed_bps = tasks.iter().map(|t| t.speed_bps).sum();
        let active_count = tasks.iter().filter(|t| t.status.is_transferring()).count();
        let browser_tasks: Vec<BrowserTaskSummary> =
            tasks.iter().map(BrowserTaskSummary::from).collect();
        let rev = self.next_state_rev();
        self.ui_clients.broadcast_snapshot(
            rev,
            IpcServerMsg::TaskSnapshot {
                tasks,
                waiting_order,
                total_speed_bps,
                active_count,
            },
        );
        self.ws_sessions.broadcast_snapshot(&browser_tasks);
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
            UiLaunchState::Connected { child } => {
                self.ui_launch_state = UiLaunchState::Connected { child };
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
            UiLaunchState::Connected { mut child } => {
                if child
                    .as_mut()
                    .is_some_and(|c| !matches!(c.try_wait(), Ok(None)))
                {
                    child = None;
                }
                UiLaunchState::Connected { child }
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

    fn open_urls(&mut self, urls: Vec<String>) {
        let mut first_draft_id: Option<DraftId> = None;
        for raw in urls {
            let trimmed = raw.trim();
            if trimmed.is_empty() || parse_http_url(trimmed).is_err() {
                continue;
            }
            let task_id = win32::generate_id("tsk");
            let draft_id = win32::generate_id("drf");
            let suggested_name = extract_url_basename(trimmed)
                .map(|s| sanitize_windows_filename(&s, &task_id))
                .unwrap_or_else(|| format!("download_{task_id}"));
            let draft = DraftSummary {
                draft_id: draft_id.clone(),
                task_id,
                url: trimmed.to_string(),
                suggested_name,
                output_folder: self.config.download_folder.clone(),
                file_size: None,
                supports_range: false,
                workers: self.config.initial_workers,
                provider: detect_provider(trimmed, &self.config.huggingface),
                source: "cli".to_string(),
                headers: BTreeMap::new(),
                reason: None,
                created_at: now_unix_secs(),
            };
            let _ = self.storage.save_draft(&draft);
            self.drafts.insert(draft_id.clone(), draft);
            if first_draft_id.is_none() {
                first_draft_id = Some(draft_id);
            }
        }
        if let Some(first_id) = first_draft_id {
            self.broadcast_drafts();
            self.ensure_ui(UiRoute::Draft(first_id));
        }
    }

    fn update_idle_state(&mut self) {
        let has_transferring = self.tasks.values().any(|t| t.record.status.is_transferring());
        if has_transferring {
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
        if self.snapshot_dirty && self.last_snapshot_at.elapsed() >= SNAPSHOT_THROTTLE {
            self.broadcast_snapshots_now();
        }
        self.update_idle_state();
        if !self.idle_optimized
            && self
                .idle_since
                .is_some_and(|t| t.elapsed() >= IDLE_OPTIMIZE_DELAY)
        {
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
        let max_active = self.config.max_active_tasks as usize;
        let mut active = self
            .tasks
            .values()
            .filter(|t| t.record.status.is_transferring())
            .count();
        let mut queue_changed = false;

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
            let _ = self.storage.save_task(&entry.record);

            let ctx = TaskRunContext {
                record: entry.record.clone(),
                output_owned_flag: entry.output_owned_flag.clone(),
                config: self.config.clone(),
                clients: self.clients.clone(),
                hf_token: self.hf_token.clone(),
                storage: self.storage.clone(),
                limiter: self.limiter.clone(),
                worker_budget: self.worker_budget.clone(),
                cancel,
                events_tx: self.engine_tx.clone(),
            };
            entry.join = Some(tokio::spawn(run_download_task(ctx)));
            active += 1;
        }
        if queue_changed {
            self.persist_waiting_order();
        }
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
                entry.record = record;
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
                self.snapshot_dirty = true;
            }
            EngineEvent::Paused {
                task_id,
                generation,
                record,
                segments,
            } => {
                if let Some(entry) = self.tasks.get_mut(&task_id) {
                    if entry.record.generation == generation {
                        entry.record = record;
                        entry.cancel = None;
                        entry.join = None;
                        entry.speed_bps = 0;
                        entry.active_workers = 0;
                        entry.segments = segments;
                    }
                }
                self.schedule_tasks();
                self.update_idle_state();
                self.broadcast_snapshots_now();
            }
            EngineEvent::Completed {
                task_id,
                generation,
                record,
            } => {
                if let Some(entry) = self.tasks.get_mut(&task_id) {
                    if entry.record.generation == generation {
                        entry.record = record;
                        entry.cancel = None;
                        entry.join = None;
                        entry.speed_bps = 0;
                        entry.active_workers = 0;
                        entry.segments.clear();
                    }
                }
                self.schedule_tasks();
                self.update_idle_state();
                self.broadcast_snapshots_now();
            }
            EngineEvent::Failed {
                task_id,
                generation,
                record,
            } => {
                if let Some(entry) = self.tasks.get_mut(&task_id) {
                    if entry.record.generation == generation {
                        entry.record = record;
                        entry.cancel = None;
                        entry.join = None;
                        entry.speed_bps = 0;
                        entry.active_workers = 0;
                    }
                }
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
                        let _ = std::fs::remove_file(&entry.record.partial_path);
                        let _ = std::fs::remove_file(&entry.record.progress_path);
                        entry.cancel = None;
                        entry.join = None;
                        entry.pending_redownload = false;
                        entry.record.status = TaskStatus::Waiting;
                        entry.record.updated_at = now_unix_secs();
                        let _ = self.storage.save_task(&entry.record);
                        should_enqueue = true;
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
            }
        }
    }

    fn handle_tray_command(&mut self, cmd: TrayCommand) {
        match cmd {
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
            .filter(|t| matches!(t.record.status, TaskStatus::Paused | TaskStatus::Failed))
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
            entry.pending_redownload = false;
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
        if entry.cancel.is_some() || entry.pending_redownload {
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

    fn execute_task_action(&mut self, task_id: &str, action: WsTaskAction) -> Result<(), String> {
        match action {
            WsTaskAction::TogglePause => {
                let Some(entry) = self.tasks.get(task_id) else {
                    return Err("任务不存在".to_string());
                };
                match entry.record.status {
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
            WsTaskAction::Cancel => {
                let before = self.pending_queue.len();
                self.pending_queue.retain(|id| id != task_id);
                if self.pending_queue.len() != before {
                    self.persist_waiting_order();
                }
                let Some(mut entry) = self.tasks.remove(task_id) else {
                    return Err("任务不存在".to_string());
                };
                if let Some(cancel) = entry.cancel.take() {
                    cancel.cancel();
                }
                self.storage.delete_task(task_id);
                let partial = entry.record.partial_path.clone();
                let progress = entry.record.progress_path.clone();
                let output = entry.record.output_path();
                let output_owned_flag = entry.output_owned_flag.clone();
                let join = entry.join.take();
                tokio::spawn(async move {
                    if let Some(j) = join {
                        let _ = tokio::time::timeout(Duration::from_secs(5), j).await;
                    }
                    let _ = std::fs::remove_file(partial);
                    let _ = std::fs::remove_file(progress);
                    if output_owned_flag.load(Ordering::SeqCst) {
                        let _ = std::fs::remove_file(output);
                    }
                });
                self.schedule_tasks();
                self.update_idle_state();
                self.broadcast_snapshots_now();
                Ok(())
            }
            WsTaskAction::Remove => {
                let before = self.pending_queue.len();
                self.pending_queue.retain(|id| id != task_id);
                if self.pending_queue.len() != before {
                    self.persist_waiting_order();
                }
                let Some(mut entry) = self.tasks.remove(task_id) else {
                    return Err("任务不存在".to_string());
                };
                if let Some(cancel) = entry.cancel.take() {
                    cancel.cancel();
                }
                self.storage.delete_task(task_id);
                self.schedule_tasks();
                self.update_idle_state();
                self.broadcast_snapshots_now();
                Ok(())
            }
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
                entry.output_owned_flag = Arc::new(AtomicBool::new(false));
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
                        let _ = tokio::time::timeout(Duration::from_secs(5), j).await;
                        let _ = ev_tx.send(EngineEvent::RedownloadReady {
                            task_id: tid,
                            generation: new_gen,
                        });
                    }));
                } else {
                    entry.pending_redownload = false;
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

    fn handle_ipc_command(&mut self, cmd: IpcCommand) {
        match cmd {
            IpcCommand::UiConnected {
                conn_id,
                outbox,
                reply,
            } => {
                self.ui_clients.insert(conn_id, outbox);
                let prev = std::mem::replace(&mut self.ui_launch_state, UiLaunchState::Absent);
                let child = match prev {
                    UiLaunchState::Starting { child } => Some(child),
                    UiLaunchState::Connected { child } => child,
                    UiLaunchState::Closing { child, .. } => child,
                    UiLaunchState::Absent => None,
                };
                self.ui_launch_state = UiLaunchState::Connected { child };
                let _ = reply.send((self.cur_state_rev(), self.build_app_state()));
            }
            IpcCommand::UiDisconnected { conn_id } => {
                self.ui_clients.remove(conn_id);
                if !self.ui_clients.has_ui() {
                    let prev = std::mem::replace(&mut self.ui_launch_state, UiLaunchState::Absent);
                    self.ui_launch_state = match prev {
                        UiLaunchState::Connected { mut child } => {
                            if child
                                .as_mut()
                                .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
                            {
                                UiLaunchState::Closing {
                                    child,
                                    started_at: Instant::now(),
                                    relaunch_after_close: false,
                                }
                            } else {
                                UiLaunchState::Absent
                            }
                        }
                        other => other,
                    };
                }
            }
            IpcCommand::Request { command, reply } => {
                match command {
                    IpcClientMsg::Hello { .. } => {
                        let _ = reply.send((
                            self.cur_state_rev(),
                            IpcServerMsg::HelloAck {
                                daemon_id: self.daemon_id.clone(),
                                app_version: ghostdl_core::APP_VERSION.to_string(),
                            },
                        ));
                    }
                    IpcClientMsg::GetState => {
                        let _ = reply.send((
                            self.cur_state_rev(),
                            IpcServerMsg::State(self.build_app_state()),
                        ));
                    }
                    IpcClientMsg::CreateTask(spec) => {
                        let msg = self.handle_ipc_create_task(spec);
                        let _ = reply.send((self.cur_state_rev(), msg));
                    }
                    IpcClientMsg::ProbeUrl { url, headers } => {
                        let clients = self.clients.clone();
                        let cfg = self.config.clone();
                        let tok = self.hf_token.clone();
                        let rev_ref = self.state_revision.clone();
                        tokio::spawn(async move {
                            let msg = match probe_planned_url(
                                &clients,
                                &url,
                                &headers,
                                &cfg,
                                tok.as_deref(),
                                None,
                                "probe",
                            )
                            .await
                            {
                                Ok((_, _, probe)) => IpcServerMsg::ProbeResult(probe),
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
                    } => {
                        let msg = self.handle_confirm_draft(
                            &draft_id,
                            filename,
                            folder,
                            workers,
                            auto_start,
                            conflict_policy,
                            headers,
                        );
                        let _ = reply.send((self.cur_state_rev(), msg));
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
                        let ws_act = match action {
                            TaskAction::TogglePause => WsTaskAction::TogglePause,
                            TaskAction::Pause => WsTaskAction::Pause,
                            TaskAction::Resume => WsTaskAction::Resume,
                            TaskAction::Cancel => WsTaskAction::Cancel,
                            TaskAction::Remove => WsTaskAction::Remove,
                            TaskAction::Redownload => WsTaskAction::Redownload,
                            TaskAction::OpenFile => WsTaskAction::OpenFile,
                            TaskAction::OpenFolder => WsTaskAction::OpenFolder,
                        };
                        let msg = match self.execute_task_action(&task_id, ws_act) {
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
                        let clients = self.clients.clone();
                        let hf_cfg = self.config.huggingface.clone();
                        let rev_ref = self.state_revision.clone();
                        tokio::spawn(async move {
                            let results = match provider {
                                ProviderKind::Github => probe_github_mirrors(&clients).await,
                                ProviderKind::HuggingFace => probe_hf_mirrors(&clients, &hf_cfg).await,
                                ProviderKind::Direct => Vec::new(),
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
                        self.open_urls(urls);
                        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Ack));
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
        if let Err(err) = parse_http_url(&spec.url) {
            return IpcServerMsg::Error(err);
        }
        let folder = spec
            .folder
            .unwrap_or_else(|| self.config.download_folder.clone());
        if !folder.is_absolute() || std::fs::create_dir_all(&folder).is_err() {
            return IpcServerMsg::Error(TaskError::permanent(
                "invalid_folder",
                format!("无效或无法创建的保存目录: {}", folder.display()),
                None,
            ));
        }

        let task_id = win32::generate_id("tsk");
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

        if policy == ConflictPolicy::Ask && folder.join(&check_name).exists() {
            let draft_id = spec.draft_id.unwrap_or_else(|| win32::generate_id("drf"));
            let draft = DraftSummary {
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
            let _ = self.storage.save_draft(&draft);
            self.drafts.insert(draft_id.clone(), draft);
            self.broadcast_drafts();
            self.ensure_ui(UiRoute::Draft(draft_id.clone()));
            return IpcServerMsg::Created {
                task_id,
                drafted: true,
                draft_id: Some(draft_id),
            };
        }

        let (entry, _) = match self.build_new_task_entry(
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
        if let Err(e) = self.storage.save_task(&entry.record) {
            return IpcServerMsg::Error(TaskError::permanent("storage_error", e, None));
        }
        self.tasks.insert(task_id.clone(), entry);
        if spec.auto_start {
            self.pending_queue.push_back(task_id.clone());
            self.persist_waiting_order();
            self.schedule_tasks();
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
    ) -> IpcServerMsg {
        let Some(draft) = self.drafts.get(draft_id).cloned() else {
            return IpcServerMsg::Error(TaskError::permanent(
                "draft_not_found",
                "草稿不存在或已处理",
                None,
            ));
        };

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
        let (entry, _) = match self.build_new_task_entry(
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
            self.pending_queue.push_back(task_id.clone());
            self.persist_waiting_order();
            self.schedule_tasks();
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

        let proxy_changed = next.proxy != self.config.proxy;
        if proxy_changed {
            match HttpClients::build(&next.proxy) {
                Ok(c) => self.clients = c,
                Err(e) => {
                    return IpcServerMsg::Error(TaskError::permanent("invalid_proxy", e, None));
                }
            }
        }

        if let Err(e) = self.storage.save_config(&next) {
            return IpcServerMsg::Error(TaskError::permanent("storage_error", e, None));
        }

        let ws_changed = next.browser.enabled != self.config.browser.enabled
            || next.browser.port != self.config.browser.port
            || next.browser.auto_select_port != self.config.browser.auto_select_port;
        let autostart_changed = next.auto_start != self.config.auto_start;
        let global_workers_changed = next.max_global_workers != self.config.max_global_workers;

        self.limiter.set_rate(next.effective_speed_limit_bps());
        if global_workers_changed {
            self.worker_budget = Arc::new(Semaphore::new(next.max_global_workers as usize));
        }
        if !next.efficiency_mode && self.idle_optimized {
            win32::set_efficiency_mode(false);
        }

        self.config = next;
        self.config_revision = self.config_revision.saturating_add(1);

        if autostart_changed && self.enable_autostart_sync {
            let _ = win32::set_autostart(self.config.auto_start);
        }
        if ws_changed {
            self.restart_ws_listener();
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
                self.ws_sessions.set_subscribed(session_id);
                let _ = reply.send(self.build_browser_summaries());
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
                let (result_msg, post_action) =
                    self.handle_ws_create_task(request_id, &source, title.as_deref(), draft, payload);
                // CRITICAL ordering: enqueue CreateTaskResult into the session's direct outbox
                // BEFORE broadcasting any updated TaskSnapshot.
                self.ws_sessions.send_direct(session_id, &result_msg);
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
                request_id,
                task_id,
                action,
                reply,
            } => {
                let msg = match self.execute_task_action(&task_id, action) {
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

        // Strictly reject unsupported modes instead of faking success.
        if source == "resource_merge" {
            return reject("暂不支持多资源合并下载 (resource_merge)".to_string());
        }
        if source == "page_media" {
            return reject("暂不支持页面流媒体抓取下载 (page_media)".to_string());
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
            .or_else(|| single_res.map(|r| r.url.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(url) = raw_url else {
            return reject("缺少有效的下载链接".to_string());
        };
        let parsed = match parse_http_url(url) {
            Ok(u) => u,
            Err(err) => return reject(err.message),
        };
        let path_lower = parsed.path().to_ascii_lowercase();
        if path_lower.ends_with(".m3u8") || path_lower.ends_with(".mpd") {
            return reject("暂不支持 HLS/DASH 流媒体清单下载".to_string());
        }

        let task_id = win32::generate_id("tsk");
        let base_raw_name = payload
            .filename
            .as_deref()
            .or_else(|| single_res.and_then(|r| r.filename.as_deref()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| sanitize_windows_filename(s, &task_id))
            .or_else(|| {
                extract_url_basename(url).map(|s| sanitize_windows_filename(&s, &task_id))
            })
            .unwrap_or_else(|| format!("download_{task_id}"));
        let final_name = match title.map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => preserve_title_suffix(t, &base_raw_name, &task_id),
            None => base_raw_name,
        };

        let headers = payload
            .headers
            .or_else(|| single_res.and_then(|r| r.headers.clone()))
            .unwrap_or_default();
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

        let mut folder = self.config.download_folder.clone();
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
        let should_draft = draft_opt.unwrap_or(self.config.browser.should_draft_taken_download)
            || invalid_folder_reason.is_some()
            || ask_conflict;

        if should_draft {
            let draft_id = win32::generate_id("drf");
            let reason = invalid_folder_reason.or_else(|| {
                ask_conflict.then(|| "目标目录已存在同名文件，请确认保存名称".to_string())
            });
            let draft = DraftSummary {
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
                reason,
                created_at: now_unix_secs(),
            };
            let _ = self.storage.save_draft(&draft);
            self.drafts.insert(draft_id.clone(), draft);
            return (
                BrowserServerMsg::CreateTaskResult {
                    request_id,
                    status: CreateTaskResultStatus::Drafted,
                    task_id: Some(task_id),
                    message: None,
                },
                WsCreatePostAction::BroadcastDraft(draft_id),
            );
        }

        let (entry, _) = match self.build_new_task_entry(
            task_id.clone(),
            url.to_string(),
            Some(&final_name),
            folder,
            headers,
            workers,
            self.config.conflict_policy,
            true,
        ) {
            Ok(v) => v,
            Err(err) => return reject(err.message),
        };
        if let Err(e) = self.storage.save_task(&entry.record) {
            return reject(e);
        }
        self.tasks.insert(task_id.clone(), entry);
        self.pending_queue.push_back(task_id.clone());
        self.persist_waiting_order();
        self.schedule_tasks();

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

        if let Some(ws) = self.ws_handle.take() {
            ws.stop();
        }
        self.ui_clients
            .flush_and_close(Duration::from_millis(800))
            .await;
        if let Some(tray) = &self.tray_handle {
            tray.request_close();
        }
    }
}

enum WsCreatePostAction {
    None,
    BroadcastCreated,
    BroadcastDraft(DraftId),
}
