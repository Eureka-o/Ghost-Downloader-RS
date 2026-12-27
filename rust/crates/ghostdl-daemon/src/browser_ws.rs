use crate::win32;
use futures_util::{SinkExt, StreamExt};
use ghostdl_core::browser::{
    BrowserCapabilities, BrowserClientMsg, BrowserPayload, BrowserServerMsg, BrowserTaskSummary,
};
use ghostdl_core::ipc::{BrowserSessionView, ListenState, ListenStatus};
use ghostdl_core::{
    APP_VERSION, BROWSER_CANDIDATE_PORTS, BROWSER_PROTOCOL_VERSION, MAX_WS_MESSAGE_BYTES,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_tungstenite::accept_hdr_async_with_config;
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_util::sync::CancellationToken;

const MAX_WS_CONNECTIONS: usize = 16;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
// Closing connections can report back after a replacement listener starts.
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_session_id() -> u64 {
    NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WsTaskAction {
    OpenWhenDone,
    CancelOpen,
    TogglePause,
    Pause,
    Resume,
    Cancel,
    Remove,
    Redownload,
    OpenFile,
    OpenFolder,
}

impl WsTaskAction {
    pub fn parse_wire(raw: &str) -> Option<Self> {
        match raw.trim() {
            "toggle_pause" => Some(Self::TogglePause),
            "pause" => Some(Self::Pause),
            "resume" => Some(Self::Resume),
            "cancel" => Some(Self::Cancel),
            "remove" => Some(Self::Remove),
            "redownload" => Some(Self::Redownload),
            "open_file" => Some(Self::OpenFile),
            "open_folder" => Some(Self::OpenFolder),
            _ => None,
        }
    }
}

pub enum WsCommand {
    PairRequest {
        session_id: u64,
        request_id: String,
        peer_address: String,
        extension_version: String,
        client_kind: String,
        reply: oneshot::Sender<BrowserServerMsg>,
    },
    Authenticate {
        session_id: u64,
        token: String,
        extension_version: String,
        client_kind: String,
        install_type: String,
        reply: oneshot::Sender<bool>,
    },
    SubscribeTasks {
        session_id: u64,
        reply: oneshot::Sender<Vec<BrowserTaskSummary>>,
    },
    CreateTask {
        session_id: u64,
        request_id: String,
        source: String,
        title: Option<String>,
        draft: Option<bool>,
        payload: BrowserPayload,
        reply: oneshot::Sender<BrowserServerMsg>,
    },
    TaskAction {
        session_id: u64,
        request_id: String,
        task_id: String,
        action: WsTaskAction,
        reply: oneshot::Sender<BrowserServerMsg>,
    },
    SessionConnected {
        session_id: u64,
        outbox: WsSessionOutbox,
    },
    SessionClosed {
        session_id: u64,
    },
}

/// Ordered per-session outbox guaranteeing direct RPC replies ALWAYS flush before coalesced snapshots.
#[derive(Clone, Default)]
pub struct WsSessionOutbox {
    inner: Arc<Mutex<OutboxState>>,
    notify: Arc<Notify>,
    closing: CancellationToken,
}

#[derive(Default)]
struct OutboxState {
    direct: VecDeque<String>,
    pending_snapshot: Option<Utf8Bytes>,
}

pub(super) enum NextOutMsg {
    Text(String),
    Snapshot(Utf8Bytes),
    Close,
}

impl WsSessionOutbox {
    pub fn send_direct(&self, msg: &BrowserServerMsg) {
        if let Ok(json) = serde_json::to_string(msg) {
            self.send_direct_raw(json);
        }
    }

    pub fn send_direct_raw(&self, json: String) {
        let mut st = self.inner.lock().unwrap();
        if !self.closing.is_cancelled() {
            st.direct.push_back(json);
        }
        drop(st);
        self.notify.notify_one();
    }

    fn set_snapshot(&self, json: Utf8Bytes) {
        let mut st = self.inner.lock().unwrap();
        if !self.closing.is_cancelled() {
            st.pending_snapshot = Some(json);
        }
        drop(st);
        self.notify.notify_one();
    }

    pub fn request_close(&self) {
        let state = self.inner.lock().unwrap();
        self.closing.cancel();
        drop(state);
        self.notify.notify_one();
    }

    pub(super) async fn next_msg(&self) -> NextOutMsg {
        loop {
            let notified = self.notify.notified();
            {
                let mut st = self.inner.lock().unwrap();
                if let Some(text) = st.direct.pop_front() {
                    return NextOutMsg::Text(text);
                }
                if self.closing.is_cancelled() {
                    return NextOutMsg::Close;
                }
                if let Some(snap) = st.pending_snapshot.take() {
                    return NextOutMsg::Snapshot(snap);
                }
            }
            notified.await;
        }
    }
}

#[derive(Default)]
pub struct WsSessionRegistry {
    sessions: BTreeMap<u64, SessionMeta>,
}

struct SessionMeta {
    outbox: WsSessionOutbox,
    authenticated: bool,
    subscribed: bool,
    session_view: Option<BrowserSessionView>,
}

impl WsSessionRegistry {
    pub fn insert(&mut self, session_id: u64, outbox: WsSessionOutbox) {
        self.sessions.insert(
            session_id,
            SessionMeta {
                outbox,
                authenticated: false,
                subscribed: false,
                session_view: None,
            },
        );
    }

    pub fn remove(&mut self, session_id: u64) {
        self.sessions.remove(&session_id);
    }

    pub fn set_authenticated(&mut self, session_id: u64, view: BrowserSessionView) {
        if let Some(s) = self.sessions.get_mut(&session_id) {
            s.authenticated = true;
            s.session_view = Some(view);
        }
    }

    pub fn is_authenticated(&self, session_id: u64) -> bool {
        self.sessions
            .get(&session_id)
            .is_some_and(|session| session.authenticated && !session.outbox.closing.is_cancelled())
    }

    pub fn authenticated_sessions(&self) -> Vec<BrowserSessionView> {
        self.sessions
            .values()
            .filter(|s| s.authenticated)
            .filter_map(|s| s.session_view.clone())
            .collect()
    }

    pub fn set_subscribed(&mut self, session_id: u64) {
        if let Some(s) = self.sessions.get_mut(&session_id) {
            s.subscribed = true;
        }
    }

    pub fn connected_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn has_subscribers(&self) -> bool {
        self.sessions
            .values()
            .any(|session| session.authenticated && session.subscribed)
    }

    pub fn send_direct(&self, session_id: u64, msg: &BrowserServerMsg) {
        if let Some(s) = self.sessions.get(&session_id) {
            s.outbox.send_direct(msg);
        }
    }

    pub fn broadcast_snapshot(&self, tasks: Vec<BrowserTaskSummary>) {
        let msg = BrowserServerMsg::TaskSnapshot { tasks };
        let Ok(json) = serde_json::to_string(&msg) else {
            return;
        };
        let shared = Utf8Bytes::from(json);
        for s in self.sessions.values() {
            if s.authenticated && s.subscribed {
                s.outbox.set_snapshot(shared.clone());
            }
        }
    }

    pub fn disconnect_authenticated(&mut self) {
        for s in self.sessions.values_mut() {
            if s.authenticated {
                s.authenticated = false;
                s.subscribed = false;
                s.session_view = None;
                s.outbox.send_direct(&BrowserServerMsg::Error {
                    message: "配对令牌已重置，请重新连接".to_string(),
                    code: "unauthorized".to_string(),
                    request_id: None,
                });
                s.outbox.request_close();
            }
        }
    }
}

pub struct BrowserWsHandle {
    cancel: CancellationToken,
    pub state: ListenState,
    join_handles: Vec<tokio::task::JoinHandle<()>>,
}

impl BrowserWsHandle {
    pub fn stop(mut self) {
        self.cancel.cancel();
        for h in self.join_handles.drain(..) {
            h.abort();
        }
    }
}

pub fn start_browser_ws(
    preferred_port: Option<u16>,
    auto_select: bool,
    cmd_tx: mpsc::UnboundedSender<WsCommand>,
    parent_cancel: CancellationToken,
) -> BrowserWsHandle {
    let cancel = parent_cancel.child_token();
    let (port, v4, v6_opt) = match bind_candidate_ports(preferred_port, auto_select) {
        Ok(bound) => bound,
        Err(err) => {
            return BrowserWsHandle {
                cancel,
                state: ListenState {
                    status: ListenStatus::Error,
                    port: None,
                    ipv6_enabled: false,
                    connected_clients: 0,
                    sessions: Vec::new(),
                    error: Some(err),
                },
                join_handles: Vec::new(),
            };
        }
    };

    let ipv6_enabled = v6_opt.is_some();
    let active_count = Arc::new(AtomicU64::new(0));
    let mut join_handles = Vec::new();

    join_handles.push(tokio::spawn(accept_loop(
        v4,
        cmd_tx.clone(),
        cancel.clone(),
        active_count.clone(),
    )));

    if let Some(v6) = v6_opt {
        join_handles.push(tokio::spawn(accept_loop(
            v6,
            cmd_tx,
            cancel.clone(),
            active_count,
        )));
    }

    BrowserWsHandle {
        cancel,
        state: ListenState {
            status: ListenStatus::Listening,
            port: Some(port),
            ipv6_enabled,
            connected_clients: 0,
            sessions: Vec::new(),
            error: None,
        },
        join_handles,
    }
}

/// Bind an ephemeral or specific loopback port for unit/integration tests.
pub fn start_browser_ws_on_port(
    port: u16,
    cmd_tx: mpsc::UnboundedSender<WsCommand>,
    parent_cancel: CancellationToken,
) -> Result<BrowserWsHandle, String> {
    let cancel = parent_cancel.child_token();
    let v4 = bind_ipv4(port).map_err(|e| format!("bind 127.0.0.1:{port} failed: {e}"))?;
    let actual_port = v4
        .local_addr()
        .map_err(|e| format!("local_addr failed: {e}"))?
        .port();
    let active_count = Arc::new(AtomicU64::new(0));
    let h = tokio::spawn(accept_loop(v4, cmd_tx, cancel.clone(), active_count));
    Ok(BrowserWsHandle {
        cancel,
        state: ListenState {
            status: ListenStatus::Listening,
            port: Some(actual_port),
            ipv6_enabled: false,
            connected_clients: 0,
            sessions: Vec::new(),
            error: None,
        },
        join_handles: vec![h],
    })
}

fn candidate_ports(preferred: Option<u16>, auto_select: bool) -> Vec<u16> {
    let mut ports = Vec::new();
    if let Some(p) = preferred.filter(|&p| p > 0) {
        ports.push(p);
    }
    if auto_select || ports.is_empty() {
        for &p in &BROWSER_CANDIDATE_PORTS {
            if !ports.contains(&p) {
                ports.push(p);
            }
        }
    }
    ports
}

fn bind_candidate_ports(
    preferred: Option<u16>,
    auto_select: bool,
) -> Result<(u16, TcpListener, Option<TcpListener>), String> {
    let mut last_err = None;
    for port in candidate_ports(preferred, auto_select) {
        let v4 = match bind_ipv4(port) {
            Ok(l) => l,
            Err(e) => {
                last_err = Some(format!("127.0.0.1:{port} 绑定失败: {e}"));
                continue;
            }
        };
        match bind_ipv6(port) {
            Ok(v6) => return Ok((port, v4, Some(v6))),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                drop(v4);
                last_err = Some(format!("[::1]:{port} 已被占用: {e}"));
                continue;
            }
            Err(_) => {
                // IPv6 unavailable on this host; degrade gracefully to IPv4 loopback.
                return Ok((port, v4, None));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "所有候选端口均不可用".to_string()))
}

fn bind_ipv4(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    win32::set_exclusive_addr_use(&socket)?;
    let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    socket.bind(&addr.into())?;
    socket.listen(64)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

fn bind_ipv6(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    win32::set_exclusive_addr_use(&socket)?;
    socket.set_only_v6(true)?;
    let addr = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0));
    socket.bind(&addr.into())?;
    socket.listen(64)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

async fn accept_loop(
    listener: TcpListener,
    cmd_tx: mpsc::UnboundedSender<WsCommand>,
    cancel: CancellationToken,
    active_count: Arc<AtomicU64>,
) {
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            res = listener.accept() => {
                let Ok((stream, peer)) = res else {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                };
                if active_count.load(Ordering::Relaxed) >= MAX_WS_CONNECTIONS as u64 {
                    drop(stream);
                    continue;
                }
                let sid = next_session_id();
                active_count.fetch_add(1, Ordering::Relaxed);
                let tx = cmd_tx.clone();
                let c = cancel.clone();
                let cnt = active_count.clone();
                tokio::spawn(async move {
                    handle_ws_connection(sid, stream, peer, tx, c).await;
                    cnt.fetch_sub(1, Ordering::Relaxed);
                });
            }
        }
    }
}

struct OriginCheckCallback;

impl Callback for OriginCheckCallback {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        let origins = request.headers().get_all("origin");
        let mut origins = origins.iter();
        let allowed = match origins.next() {
            None => is_allowed_origin(None),
            Some(origin) => {
                origins.next().is_none()
                    && origin
                        .to_str()
                        .is_ok_and(|value| is_allowed_origin(Some(value)))
            }
        };
        if allowed {
            Ok(response)
        } else {
            let mut resp = ErrorResponse::new(Some("Forbidden origin".to_string()));
            *resp.status_mut() = StatusCode::FORBIDDEN;
            Err(resp)
        }
    }
}

pub fn is_allowed_origin(origin: Option<&str>) -> bool {
    let Some(raw) = origin else {
        // Missing Origin is permitted for local CLI / integration tests.
        return true;
    };
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("chrome-extension://")
        || lower.starts_with("moz-extension://")
        || lower.starts_with("extension://")
        || lower.starts_with("safari-web-extension://")
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Extension 3.x first probes each candidate with a no-cors HTTP GET. A
/// WebSocket-only server would just drop that request, so the extension
/// would never try the authenticated connection. Return no data or cookies.
async fn read_upgrade_or_answer_probe(stream: &mut TcpStream) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = Vec::with_capacity(1024);
    let mut chunk = [0; 2048];
    while prefix.len() < MAX_HTTP_HEADER_BYTES {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let start = prefix.len().saturating_sub(3);
        prefix.extend_from_slice(&chunk[..n]);
        let Some(end) = prefix[start..].windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let end = start + end;
        if end + 4 > MAX_HTTP_HEADER_BYTES {
            break;
        }
        let head = String::from_utf8_lossy(&prefix[..end]);
        let mut lines = head.lines();
        let mut parts = lines.next().unwrap_or_default().split(' ');
        let is_probe = matches!(
            (parts.next(), parts.next(), parts.next(), parts.next()),
            (Some("GET"), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None)
                if target.starts_with('/')
        );
        let mut origin = None;
        let mut valid_origin = true;
        for (key, value) in lines.filter_map(|line| line.split_once(':')) {
            if key.eq_ignore_ascii_case("upgrade") || key.eq_ignore_ascii_case("sec-websocket-key")
            {
                // Hand the complete original request to Tungstenite, including
                // any bytes read past the header. It enforces Origin and framing.
                return Ok(Some(prefix));
            }
            if key.eq_ignore_ascii_case("origin") {
                valid_origin &= origin.replace(value).is_none() && value.is_ascii();
            }
        }
        if is_probe && valid_origin && is_allowed_origin(origin) {
            stream.write_all(b"HTTP/1.1 204 No Content\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n").await?;
        }
        break;
    }
    Ok(None)
}

async fn handle_ws_connection(
    session_id: u64,
    mut stream: TcpStream,
    peer: SocketAddr,
    cmd_tx: mpsc::UnboundedSender<WsCommand>,
    cancel: CancellationToken,
) {
    let ws_cfg = WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        .write_buffer_size(16 * 1024)
        .max_write_buffer_size(2 * 1024 * 1024)
        .max_frame_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES));

    let header = tokio::select! {
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            read_upgrade_or_answer_probe(&mut stream)
        ) => match res {
            Ok(Ok(Some(prefix))) => prefix,
            _ => return,
        }
    };
    let (reader, writer) = stream.into_split();
    let prefixed = tokio::io::join(std::io::Cursor::new(header).chain(reader), writer);
    let ws_stream =
        match accept_hdr_async_with_config(prefixed, OriginCheckCallback, Some(ws_cfg)).await {
            Ok(ws) => ws,
            Err(_) => return,
        };

    let (mut sink, mut source) = ws_stream.split();
    let outbox = WsSessionOutbox::default();
    if cmd_tx
        .send(WsCommand::SessionConnected {
            session_id,
            outbox: outbox.clone(),
        })
        .is_err()
    {
        return;
    }

    let mut authenticated = false;
    let writer_outbox = outbox.clone();
    let mut writer_task = tokio::spawn(async move {
        loop {
            let text = match writer_outbox.next_msg().await {
                NextOutMsg::Text(text) => text.into(),
                NextOutMsg::Snapshot(text) => text,
                NextOutMsg::Close => {
                    let _ = sink.close().await;
                    break;
                }
            };
            if sink.send(Message::Text(text)).await.is_err() {
                break;
            }
        }
    });

    let peer_addr = peer.to_string();
    let mut writer_finished = false;
    loop {
        let msg = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = outbox.closing.cancelled() => break,
            _ = &mut writer_task => {
                writer_finished = true;
                break;
            }
            item = source.next() => match item {
                Some(Ok(m)) => m,
                _ => break,
            }
        };

        let text = match msg {
            Message::Text(t) => t,
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => break,
            Message::Binary(_) => {
                outbox.send_direct(&BrowserServerMsg::Error {
                    message: "仅支持 JSON 文本消息".to_string(),
                    code: "bad_request".to_string(),
                    request_id: None,
                });
                continue;
            }
            _ => continue,
        };

        if text.len() > MAX_WS_MESSAGE_BYTES {
            outbox.send_direct(&BrowserServerMsg::Error {
                message: "消息体积超过限制".to_string(),
                code: "message_too_large".to_string(),
                request_id: None,
            });
            outbox.request_close();
            break;
        }

        let parsed: BrowserClientMsg = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => {
                outbox.send_direct(&BrowserServerMsg::Error {
                    message: format!("消息格式错误: {e}"),
                    code: "bad_request".to_string(),
                    request_id: None,
                });
                continue;
            }
        };

        let rpc_id = match &parsed {
            BrowserClientMsg::CreateTask { request_id, .. }
            | BrowserClientMsg::TaskAction { request_id, .. } => Some(request_id),
            _ => None,
        };
        if !authenticated
            && !matches!(
                &parsed,
                BrowserClientMsg::PairRequest { .. } | BrowserClientMsg::Hello { .. }
            )
        {
            outbox.send_direct(&BrowserServerMsg::Error {
                message: "请先完成握手认证".to_string(),
                code: "unauthorized".to_string(),
                request_id: rpc_id.filter(|id| !id.is_empty()).cloned(),
            });
            break;
        }
        if rpc_id.is_some_and(|id| id.is_empty()) {
            outbox.send_direct(&BrowserServerMsg::Error {
                message: "缺少 requestId".to_string(),
                code: "bad_request".to_string(),
                request_id: None,
            });
            continue;
        }

        match parsed {
            BrowserClientMsg::PairRequest {
                request_id,
                protocol_version,
                extension_version,
                client_kind,
            } => {
                if let Some(pv) = protocol_version {
                    if pv != BROWSER_PROTOCOL_VERSION {
                        outbox.send_direct(&BrowserServerMsg::PairResult {
                            request_id,
                            ok: false,
                            token: None,
                            message: "协议版本不匹配".to_string(),
                        });
                        continue;
                    }
                }
                let (rtx, rrx) = oneshot::channel();
                if cmd_tx
                    .send(WsCommand::PairRequest {
                        session_id,
                        request_id: request_id.clone(),
                        peer_address: peer_addr.clone(),
                        extension_version: extension_version.unwrap_or_default(),
                        client_kind: client_kind.unwrap_or_else(|| "browser_extension".to_string()),
                        reply: rtx,
                    })
                    .is_err()
                {
                    break;
                }
                let outbox_wait = outbox.clone();
                let wait_cancel = outbox.closing.clone();
                // Wait asynchronously so this session can still receive disconnects/pings/cancel.
                tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = wait_cancel.cancelled() => {}
                        res = rrx => {
                            if let Ok(reply_msg) = res {
                                outbox_wait.send_direct(&reply_msg);
                            }
                        }
                    }
                });
            }
            BrowserClientMsg::Hello {
                request_id,
                protocol_version,
                token,
                extension_version,
                client_kind,
                install_type,
            } => {
                let req_id_opt = request_id.filter(|s| !s.is_empty());
                if protocol_version.as_u64() != Some(BROWSER_PROTOCOL_VERSION as u64) {
                    outbox.send_direct(&BrowserServerMsg::Error {
                        message: "协议版本不匹配".to_string(),
                        code: "protocol_mismatch".to_string(),
                        request_id: req_id_opt,
                    });
                    break;
                }
                authenticated = if let serde_json::Value::String(token) = token
                    && !token.is_empty()
                {
                    let (rtx, rrx) = oneshot::channel();
                    if cmd_tx
                        .send(WsCommand::Authenticate {
                            session_id,
                            token,
                            extension_version: extension_version.unwrap_or_default(),
                            client_kind: client_kind.unwrap_or_default(),
                            install_type: install_type.unwrap_or_default(),
                            reply: rtx,
                        })
                        .is_err()
                    {
                        break;
                    }
                    matches!(rrx.await, Ok(true))
                } else {
                    false
                };
                if !authenticated {
                    outbox.send_direct(&BrowserServerMsg::Error {
                        message: "配对令牌无效".to_string(),
                        code: "unauthorized".to_string(),
                        request_id: req_id_opt,
                    });
                    break;
                }
                outbox.send_direct(&BrowserServerMsg::HelloAck {
                    protocol_version: BROWSER_PROTOCOL_VERSION,
                    app_version: APP_VERSION.to_string(),
                    capabilities: BrowserCapabilities::default(),
                });
            }
            BrowserClientMsg::SubscribeTasks => {
                let (rtx, rrx) = oneshot::channel();
                if cmd_tx
                    .send(WsCommand::SubscribeTasks {
                        session_id,
                        reply: rtx,
                    })
                    .is_err()
                {
                    break;
                }
                if let Ok(tasks) = rrx.await {
                    outbox.send_direct(&BrowserServerMsg::TaskSnapshot { tasks });
                }
            }
            BrowserClientMsg::CreateTask {
                request_id,
                source,
                title,
                draft,
                payload,
            } => {
                let parsed_payload: BrowserPayload = match serde_json::from_value(payload) {
                    Ok(p) => p,
                    Err(e) => {
                        outbox.send_direct(&BrowserServerMsg::CreateTaskResult {
                            request_id,
                            status: ghostdl_core::browser::CreateTaskResultStatus::Rejected,
                            task_id: None,
                            message: Some(format!("无效的任务载荷: {e}")),
                        });
                        continue;
                    }
                };
                let src = source
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("resource")
                    .to_ascii_lowercase();
                let (rtx, rrx) = oneshot::channel();
                if cmd_tx
                    .send(WsCommand::CreateTask {
                        session_id,
                        request_id,
                        source: src,
                        title,
                        draft,
                        payload: parsed_payload,
                        reply: rtx,
                    })
                    .is_err()
                {
                    break;
                }
                // Wait for coordinator acknowledgment (note coordinator already enqueued direct result before snapshot).
                let _ = rrx.await;
            }
            BrowserClientMsg::TaskAction {
                request_id,
                task_id,
                action,
            } => {
                let Some(tid) = task_id.filter(|s| !s.trim().is_empty()) else {
                    outbox.send_direct(&BrowserServerMsg::TaskActionResult {
                        request_id,
                        ok: false,
                        message: Some("缺少 taskId".to_string()),
                    });
                    continue;
                };
                let Some(parsed_action) = action.as_deref().and_then(WsTaskAction::parse_wire)
                else {
                    outbox.send_direct(&BrowserServerMsg::TaskActionResult {
                        request_id,
                        ok: false,
                        message: Some("不支持的任务操作".to_string()),
                    });
                    continue;
                };
                let (rtx, rrx) = oneshot::channel();
                if cmd_tx
                    .send(WsCommand::TaskAction {
                        session_id,
                        request_id,
                        task_id: tid,
                        action: parsed_action,
                        reply: rtx,
                    })
                    .is_err()
                {
                    break;
                }
                if let Ok(reply_msg) = rrx.await {
                    outbox.send_direct(&reply_msg);
                }
            }
        }
    }

    outbox.request_close();
    if !writer_finished
        && tokio::time::timeout(std::time::Duration::from_secs(1), &mut writer_task)
            .await
            .is_err()
    {
        writer_task.abort();
        let _ = writer_task.await;
    }
    let _ = cmd_tx.send(WsCommand::SessionClosed { session_id });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::time::timeout;
    use tokio_tungstenite::{WebSocketStream, client_async};

    const TEST_TIMEOUT: Duration = Duration::from_secs(2);

    async fn connect(port: u16) -> WebSocketStream<TcpStream> {
        let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        timeout(
            TEST_TIMEOUT,
            client_async(format!("ws://127.0.0.1:{port}/bridge?profile=test"), tcp),
        )
        .await
        .unwrap()
        .unwrap()
        .0
    }

    async fn receive(ws: &mut WebSocketStream<TcpStream>) -> Message {
        timeout(TEST_TIMEOUT, ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn command(rx: &mut mpsc::UnboundedReceiver<WsCommand>) -> WsCommand {
        timeout(TEST_TIMEOUT, rx.recv()).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn extension_probe_accepts_configured_path_without_creating_a_session() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let listener = start_browser_ws_on_port(0, tx, CancellationToken::new()).unwrap();
        let port = listener.state.port.unwrap();
        let mut tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        tcp.write_all(b"GET /bridge?profile=test HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://testext\r\n\r\n")
            .await.unwrap();
        let mut reply = String::new();
        timeout(TEST_TIMEOUT, tcp.read_to_string(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reply,
            "HTTP/1.1 204 No Content\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        listener.stop();
    }

    #[tokio::test]
    async fn failed_authentication_flushes_the_error_and_closes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let listener = start_browser_ws_on_port(0, tx, CancellationToken::new()).unwrap();
        for (request, expected_code) in [
            (
                json!({"type": "hello", "requestId": "version", "token": "test-token"}),
                "protocol_mismatch",
            ),
            (
                json!({"type": "hello", "requestId": "token", "protocolVersion": 2, "token": null}),
                "unauthorized",
            ),
            (
                json!({"type": "task_action", "requestId": "action", "taskId": "test-task", "action": "toggle_pause"}),
                "unauthorized",
            ),
        ] {
            let mut ws = connect(listener.state.port.unwrap()).await;
            let WsCommand::SessionConnected { session_id, .. } = command(&mut rx).await else {
                panic!("expected session registration");
            };
            ws.send(Message::Text(request.to_string().into()))
                .await
                .unwrap();
            let response: Value =
                serde_json::from_str(receive(&mut ws).await.into_text().unwrap().as_str()).unwrap();
            assert_eq!(response["type"], "error");
            assert_eq!(response["code"], expected_code);
            assert_eq!(response["requestId"], request["requestId"]);
            assert!(matches!(receive(&mut ws).await, Message::Close(_)));
            assert!(
                matches!(command(&mut rx).await, WsCommand::SessionClosed { session_id: id } if id == session_id)
            );
        }
        listener.stop();
    }

    #[tokio::test]
    async fn revoked_session_closes_and_replacement_listener_uses_a_new_id() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let listener = start_browser_ws_on_port(0, tx.clone(), CancellationToken::new()).unwrap();
        let mut ws = connect(listener.state.port.unwrap()).await;
        let WsCommand::SessionConnected { session_id, outbox } = command(&mut rx).await else {
            panic!("expected session registration");
        };
        let mut sessions = WsSessionRegistry::default();
        sessions.insert(session_id, outbox);
        ws.send(Message::Text(json!({
            "type": "hello", "protocolVersion": 2, "token": "test-token",
            "extensionVersion": "3.0.2", "clientKind": "browser_extension", "installType": "normal"
        }).to_string().into())).await.unwrap();
        let WsCommand::Authenticate {
            session_id: id,
            token,
            extension_version,
            client_kind,
            install_type,
            reply,
        } = command(&mut rx).await
        else {
            panic!("expected hello authentication");
        };
        assert_eq!(id, session_id);
        assert_eq!(token, "test-token");
        sessions.set_authenticated(
            id,
            BrowserSessionView {
                version: extension_version,
                client_kind,
                install_type,
            },
        );
        reply.send(true).unwrap();
        let response = receive(&mut ws).await.into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(response.as_str()).unwrap()["type"],
            "hello_ack"
        );

        ws.send(Message::Text(
            json!({"type": "task_action", "taskId": "test-task", "action": "toggle_pause"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let response = receive(&mut ws).await.into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(response.as_str()).unwrap()["code"],
            "bad_request"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        sessions.disconnect_authenticated();
        let response = receive(&mut ws).await.into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(response.as_str()).unwrap()["code"],
            "unauthorized"
        );
        assert!(matches!(receive(&mut ws).await, Message::Close(_)));
        assert!(
            matches!(command(&mut rx).await, WsCommand::SessionClosed { session_id: id } if id == session_id)
        );
        listener.stop();

        let replacement = start_browser_ws_on_port(0, tx, CancellationToken::new()).unwrap();
        let _ws = connect(replacement.state.port.unwrap()).await;
        assert!(
            matches!(command(&mut rx).await, WsCommand::SessionConnected { session_id: id, .. } if id != session_id)
        );
        replacement.stop();
    }
}
