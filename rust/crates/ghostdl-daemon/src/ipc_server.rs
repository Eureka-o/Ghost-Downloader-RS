use crate::win32::PipeSecurity;
use ghostdl_core::IPC_PROTOCOL_VERSION;
use ghostdl_core::ipc::{
    AgentKeepAlive, AgentStatus, AppState, ClientFrame, ClientRole, IpcClientMsg, IpcServerMsg, ServerFrame, encode_ipc_frame,
    validate_ipc_frame_len,
};
use ghostdl_core::task::TaskError;
use std::collections::{BTreeMap, VecDeque};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const PIPE_BUFFER_BYTES: u32 = 16 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

pub enum IpcCommand {
    LauncherConnected { conn_id: u64 },
    LauncherDisconnected { conn_id: u64 },
    AgentConnected {
        owner: crate::agent::Owner,
        host: Option<crate::agent::Host>,
        keep_alive: Option<AgentKeepAlive>,
        reply: oneshot::Sender<AgentStatus>,
    },
    AgentAccepted { owner: crate::agent::Owner, count: usize },
    PanelConnected {conn_id:u64,outbox:IpcOutbox},
    PanelDisconnected {conn_id:u64},
    PanelAction {conn_id:u64,request_id:u64,action:ghostdl_core::ipc::PanelAction},
    UiConnected {
        conn_id: u64,
        outbox: IpcOutbox,
        reply: oneshot::Sender<(u64, AppState)>,
    },
    UiDisconnected {
        conn_id: u64,
    },
    Request {
        command: IpcClientMsg,
        reply: oneshot::Sender<(u64, IpcServerMsg)>,
    },
}

/// Ordered per-UI-pipe outbox: RPC replies and discrete events never drop; task snapshots coalesce.
#[derive(Clone, Default)]
pub struct IpcOutbox {
    inner: Arc<Mutex<IpcOutboxState>>,
    notify: Arc<Notify>,
    finished: Arc<AtomicBool>,
    done_notify: Arc<Notify>,
}

#[derive(Default)]
struct IpcOutboxState {
    direct: VecDeque<Vec<u8>>,
    pending_snapshot: Option<Arc<Vec<u8>>>,
    closed: bool,
}

enum NextIpcBytes {
    Frame(Vec<u8>),
    Snapshot(Arc<Vec<u8>>),
    Close,
}

impl IpcOutbox {
    pub fn send_frame(&self, frame: &ServerFrame) {
        if let Ok(bytes) = encode_ipc_frame(frame) {
            self.send_raw(bytes);
        }
    }

    pub fn send_raw(&self, bytes: Vec<u8>) {
        let mut st = self.inner.lock().unwrap();
        if !st.closed {
            st.direct.push_back(bytes);
        }
        drop(st);
        self.notify.notify_one();
    }

    pub fn set_snapshot(&self, bytes: Arc<Vec<u8>>) {
        let mut st = self.inner.lock().unwrap();
        if !st.closed {
            st.pending_snapshot = Some(bytes);
        }
        drop(st);
        self.notify.notify_one();
    }

    pub fn close(&self) {
        let mut st = self.inner.lock().unwrap();
        st.closed = true;
        drop(st);
        self.notify.notify_one();
    }

    fn mark_finished(&self) {
        self.finished.store(true, Ordering::SeqCst);
        self.done_notify.notify_waiters();
    }

    pub async fn wait_finished(&self) {
        loop {
            let notified = self.done_notify.notified();
            if self.finished.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    async fn next_item(&self) -> NextIpcBytes {
        loop {
            let notified = self.notify.notified();
            {
                let mut st = self.inner.lock().unwrap();
                if let Some(frame) = st.direct.pop_front() {
                    return NextIpcBytes::Frame(frame);
                }
                if st.closed {
                    return NextIpcBytes::Close;
                }
                if let Some(snap) = st.pending_snapshot.take() {
                    return NextIpcBytes::Snapshot(snap);
                }
            }
            notified.await;
        }
    }
}

#[derive(Clone,Default)]
pub struct IpcUiRegistry {
    clients: BTreeMap<u64, IpcOutbox>,
}

impl IpcUiRegistry {
    pub fn insert(&mut self, conn_id: u64, outbox: IpcOutbox) {
        self.clients.insert(conn_id, outbox);
    }

    pub fn remove(&mut self, conn_id: u64) {
        self.clients.remove(&conn_id);
    }

    pub fn get(&self,id:u64)->Option<&IpcOutbox>{self.clients.get(&id)}
    pub fn count(&self)->usize{self.clients.len()}
    pub fn revoke(&mut self,revision:u64,msg:IpcServerMsg){
        self.broadcast_event(revision,msg);
        for (_,outbox) in std::mem::take(&mut self.clients){outbox.close();}
    }
    pub fn has_ui(&self) -> bool {
        !self.clients.is_empty()
    }

    pub fn broadcast_event(&self, revision: u64, msg: IpcServerMsg) {
        let frame = ServerFrame {
            version: IPC_PROTOCOL_VERSION,
            request_id: None,
            revision,
            message: msg,
        };
        let Ok(bytes) = encode_ipc_frame(&frame) else {
            return;
        };
        for outbox in self.clients.values() {
            outbox.send_raw(bytes.clone());
        }
    }

    pub fn broadcast_snapshot(&self, revision: u64, msg: IpcServerMsg) {
        let frame = ServerFrame {
            version: IPC_PROTOCOL_VERSION,
            request_id: None,
            revision,
            message: msg,
        };
        let Ok(bytes) = encode_ipc_frame(&frame) else {
            return;
        };
        let shared = Arc::new(bytes);
        for outbox in self.clients.values() {
            outbox.set_snapshot(shared.clone());
        }
    }

    /// Marks all UI outboxes closed and waits until queued frames (e.g. ShuttingDown) finish flushing.
    pub async fn flush_and_close(&self, timeout: Duration) {
        let outboxes: Vec<IpcOutbox> = self.clients.values().cloned().collect();
        for outbox in &outboxes {
            outbox.close();
        }
        let _ = tokio::time::timeout(timeout, async move {
            for outbox in outboxes {
                outbox.wait_finished().await;
            }
        })
        .await;
    }
}

fn create_pipe_instance(pipe_name: &str, first: bool) -> Result<NamedPipeServer, String> {
    let security = PipeSecurity::current_user_only()?;
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first)
        .reject_remote_clients(true)
        .in_buffer_size(PIPE_BUFFER_BYTES)
        .out_buffer_size(PIPE_BUFFER_BYTES);
    let mut sa = security.security_attributes();
    // SAFETY: `sa` points to `security`'s live SECURITY_DESCRIPTOR for the duration of this call.
    unsafe {
        opts.create_with_security_attributes_raw(
            pipe_name,
            (&mut sa as *mut windows_sys::Win32::Security::SECURITY_ATTRIBUTES).cast(),
        )
    }
    .map_err(|e| format!("create named pipe {pipe_name} failed: {e}"))
}

pub async fn run_ipc_server(
    pipe_name: String,
    daemon_id: String,
    agent_mode: bool,
    cmd_tx: mpsc::UnboundedSender<IpcCommand>,
    accept_cancel: CancellationToken,
    force_close_cancel: CancellationToken,
) -> Result<(), String> {
    let mut server = create_pipe_instance(&pipe_name, true)?;
    let next_conn_id = Arc::new(AtomicU64::new(1));

    loop {
        tokio::select! {
            biased;
            _ = accept_cancel.cancelled() => break,
            res = server.connect() => {
                if let Err(_) = res {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                let connected = server;
                // Create next listening instance BEFORE dispatching connected client.
                match create_pipe_instance(&pipe_name, false) {
                    Ok(next) => server = next,
                    Err(_) => {
                        drop(connected);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        match create_pipe_instance(&pipe_name, false) {
                            Ok(next) => {
                                server = next;
                                continue;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                }
                let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                let tx = cmd_tx.clone();
                let did = daemon_id.clone();
                let c = force_close_cancel.clone();
                tokio::spawn(async move {
                    handle_pipe_client(conn_id, connected, did, agent_mode, tx, c).await;
                });
            }
        }
    }
    Ok(())
}

async fn read_frame<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<ClientFrame, String> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("read frame len: {e}"))?;
    let len = validate_ipc_frame_len(u32::from_le_bytes(len_buf))?;
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|e| format!("read frame body: {e}"))?;
    serde_json::from_slice(&payload).map_err(|e| format!("decode frame json: {e}"))
}

async fn handle_pipe_client(
    conn_id: u64,
    pipe: NamedPipeServer,
    daemon_id: String,
    agent_mode: bool,
    cmd_tx: mpsc::UnboundedSender<IpcCommand>,
    cancel: CancellationToken,
) {
    // Use the kernel's pipe peer PID. Never trust a process ID from the wire.
    let mut peer = 0;
    if agent_mode {
        unsafe {
            windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut peer);
        }
    }
    let (mut reader, mut writer) = tokio::io::split(pipe);

    // 3-second initial handshake expecting ClientFrame with Hello.
    let first = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_frame(&mut reader)) => match res {
            Ok(Ok(f)) => f,
            _ => return,
        }
    };

    if first.version != IPC_PROTOCOL_VERSION {
        let err_frame = ServerFrame {
            version: IPC_PROTOCOL_VERSION,
            request_id: Some(first.request_id),
            revision: 0,
            message: IpcServerMsg::Error(TaskError::permanent(
                "protocol_mismatch",
                format!("IPC 协议版本不匹配: {}", first.version),
                None,
            )),
        };
        if let Ok(bytes) = encode_ipc_frame(&err_frame) {
            let _ = writer.write_all(&bytes).await;
        }
        return;
    }

    let (role, agent_hello) = match first.command {
        IpcClientMsg::Hello { role, .. } => (role, None),
        IpcClientMsg::AgentHello { session, keep_alive }
            if agent_mode && crate::agent::valid_session(&session)
                && !matches!(keep_alive, Some(AgentKeepAlive::Seconds(0 | 3601..))) =>
        {
            (ClientRole::Launcher, Some((session, keep_alive)))
        }
        _ => {
            let err_frame = ServerFrame {
                version: IPC_PROTOCOL_VERSION,
                request_id: Some(first.request_id),
                revision: 0,
                message: IpcServerMsg::Error(TaskError::permanent(
                    "handshake_required",
                    "首条 IPC 消息必须为 Hello",
                    None,
                )),
            };
            if let Ok(bytes) = encode_ipc_frame(&err_frame) {
                let _ = writer.write_all(&bytes).await;
            }
            return;
        }
    };

    let is_launcher = role == ClientRole::Launcher;
    if agent_mode && !is_launcher {
        return;
    }
    if is_launcher {
        let _ = cmd_tx.send(IpcCommand::LauncherConnected { conn_id });
    }
    let mut track = None;
    let greeting = if let Some((session, keep_alive)) = agent_hello {
        let (owner, host) = crate::agent::Owner::identify(peer, session);
        if keep_alive != Some(AgentKeepAlive::Exit) {
            track = Some(owner.clone());
        }
        let (reply, response) = oneshot::channel();
        let _ = cmd_tx.send(IpcCommand::AgentConnected { owner, host, keep_alive, reply });
        let Ok(status) = response.await else {
            let _ = cmd_tx.send(IpcCommand::LauncherDisconnected { conn_id });
            return;
        };
        IpcServerMsg::AgentStatus(status)
    } else {
        IpcServerMsg::HelloAck {
            daemon_id: daemon_id.clone(),
            app_version: ghostdl_core::APP_VERSION.to_string(),
        }
    };
    let outbox = IpcOutbox::default();
    let writer_cancel = cancel.child_token();
    let writer_cancel_task = writer_cancel.clone();
    let writer_outbox = outbox.clone();
    let writer_done = outbox.clone();
    let mut writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = writer_cancel_task.cancelled() => break,
                item = writer_outbox.next_item() => {
                    let write_res = match item {
                        NextIpcBytes::Frame(bytes) => writer.write_all(&bytes).await,
                        NextIpcBytes::Snapshot(bytes) => writer.write_all(&bytes).await,
                        NextIpcBytes::Close => break,
                    };
                    if write_res.is_err() {
                        break;
                    }
                    let _ = writer.flush().await;
                }
            }
        }
        writer_done.mark_finished();
    });

    outbox.send_frame(&ServerFrame {
        version: IPC_PROTOCOL_VERSION,
        request_id: Some(first.request_id),
        revision: 0,
        message: greeting,
    });

    let is_panel=role==ClientRole::Panel;
    if is_panel{
        let _=cmd_tx.send(IpcCommand::PanelConnected{conn_id,outbox:outbox.clone()});
    }
    let is_ui = role == ClientRole::Ui;
    if is_ui {
        let (rtx, rrx) = oneshot::channel();
        if cmd_tx
            .send(IpcCommand::UiConnected {
                conn_id,
                outbox: outbox.clone(),
                reply: rtx,
            })
            .is_ok()
        {
            if let Ok((state_rev, initial_state)) = rrx.await {
                outbox.send_frame(&ServerFrame {
                    version: IPC_PROTOCOL_VERSION,
                    request_id: None,
                    revision: state_rev,
                    message: IpcServerMsg::State(initial_state),
                });
            }
        }
    }

    loop {
        let frame = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = outbox.wait_finished() => break,
            res = read_frame(&mut reader) => match res {
                Ok(f) => f,
                Err(_) => break,
            }
        };

        if frame.version != IPC_PROTOCOL_VERSION {
            outbox.send_frame(&ServerFrame {
                version: IPC_PROTOCOL_VERSION,
                request_id: Some(frame.request_id),
                revision: 0,
                message: IpcServerMsg::Error(TaskError::permanent(
                    "protocol_mismatch",
                    format!("IPC 协议版本不匹配: {}", frame.version),
                    None,
                )),
            });
            continue;
        }

        // An agent process has no desktop, browser bridge or configurable RPC listener.
        if agent_mode && !matches!(frame.command,
            IpcClientMsg::GetState | IpcClientMsg::ProbeUrl { .. } | IpcClientMsg::ProbeFtp { .. }
            | IpcClientMsg::ListArchive { .. } | IpcClientMsg::ListFiles { .. }
            | IpcClientMsg::ListTorrent { .. } | IpcClientMsg::CreateTransfer { .. }
            | IpcClientMsg::BatchAction { .. } | IpcClientMsg::RpcStatus | IpcClientMsg::ShutdownDaemon
        ) {
            break;
        }
        if is_panel {
            let IpcClientMsg::Panel(action)=frame.command else {
                outbox.send_frame(&ServerFrame{version:IPC_PROTOCOL_VERSION,request_id:Some(frame.request_id),revision:0,
                    message:IpcServerMsg::Error(TaskError::permanent("panel_denied","Unavailable to download panels.",None))});
                break;
            };
            if cmd_tx.send(IpcCommand::PanelAction{conn_id,request_id:frame.request_id,action}).is_err(){break;}
            continue;
        }
        if let IpcClientMsg::Hello { .. } = frame.command {
            outbox.send_frame(&ServerFrame {
                version: IPC_PROTOCOL_VERSION,
                request_id: Some(frame.request_id),
                revision: 0,
                message: IpcServerMsg::HelloAck {
                    daemon_id: daemon_id.clone(),
                    app_version: ghostdl_core::APP_VERSION.to_string(),
                },
            });
            continue;
        }

        if !is_ui && matches!(frame.command, IpcClientMsg::Schedule{..} | IpcClientMsg::CancelSchedule | IpcClientMsg::ScheduleStatus | IpcClientMsg::StorageStatus | IpcClientMsg::SwitchStorage{..} | IpcClientMsg::Site(_) | IpcClientMsg::StartTool{..} | IpcClientMsg::CancelTool{..} | IpcClientMsg::PinDraft{..} | IpcClientMsg::UseClipboard | IpcClientMsg::ClipboardHint | IpcClientMsg::Associations{..} | IpcClientMsg::Diagnostics{..} | IpcClientMsg::Upgrade(_) | IpcClientMsg::ToolsStatus) {
            outbox.send_frame(&ServerFrame {
                version: IPC_PROTOCOL_VERSION,
                request_id: Some(frame.request_id),
                revision: 0,
                message: IpcServerMsg::Error(TaskError::permanent(
                    "desktop_only", ghostdl_core::language::ui("此操作仅在桌面端可用。"), None,
                )),
            });
            continue;
        }
        let is_concurrent_probe = matches!(
            frame.command,
            IpcClientMsg::ProbeUrl { .. } | IpcClientMsg::ProbeMirrors { .. }
                | IpcClientMsg::ListArchive{..} | IpcClientMsg::InspectMedia{..} | IpcClientMsg::Site(_)
                | IpcClientMsg::ListFiles{..} | IpcClientMsg::ProbeFtp{..} | IpcClientMsg::ListTorrent{..}
                | IpcClientMsg::HashFile { .. } | IpcClientMsg::Checksums {..} | IpcClientMsg::CheckUpdate { .. } | IpcClientMsg::ToolsStatus
        );
        let is_shutdown = matches!(frame.command, IpcClientMsg::ShutdownDaemon);
        let resumed = match &frame.command {
            IpcClientMsg::BatchAction { action: ghostdl_core::task::TaskAction::Resume, task_ids } => task_ids.len(),
            _ => 0,
        };
        let req_id = frame.request_id;
        let (rtx, rrx) = oneshot::channel();
        if cmd_tx
            .send(IpcCommand::Request {
                command: frame.command,
                reply: rtx,
            })
            .is_err()
        {
            break;
        }
        if is_concurrent_probe {
            // Allow pause, state reads and shutdown while a probe, hash or update check is pending.
            let reply_outbox = outbox.clone();
            tokio::spawn(async move {
                if let Ok((rev, msg)) = rrx.await {
                    reply_outbox.send_frame(&ServerFrame {
                        version: IPC_PROTOCOL_VERSION,
                        request_id: Some(req_id),
                        revision: rev,
                        message: msg,
                    });
                }
            });
            continue;
        }
        if let Ok((rev, msg)) = rrx.await {
            if let Some(owner) = &track {
                let count = match &msg {
                    IpcServerMsg::Created { drafted: false, .. } => 1,
                    IpcServerMsg::Ack => resumed,
                    _ => 0,
                };
                if count > 0 {
                    let _ = cmd_tx.send(IpcCommand::AgentAccepted { owner: owner.clone(), count });
                }
            }
            outbox.send_frame(&ServerFrame {
                version: IPC_PROTOCOL_VERSION,
                request_id: Some(req_id),
                revision: rev,
                message: msg,
            });
        }
        if is_shutdown {
            break;
        }
    }

    outbox.close();
    if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
        .await
        .is_err()
    {
        writer_cancel.cancel();
        let _ = writer_task.await;
    }
    if is_launcher {
        let _ = cmd_tx.send(IpcCommand::LauncherDisconnected { conn_id });
    }
    if is_panel{let _=cmd_tx.send(IpcCommand::PanelDisconnected{conn_id});}
    if is_ui {
        let _ = cmd_tx.send(IpcCommand::UiDisconnected { conn_id });
    }
}
