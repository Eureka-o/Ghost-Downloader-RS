//! Opt-in aria2-compatible transport for authenticated local clients.

mod options;
mod protocol;
mod transport;

use ghostdl_core::task::{CreateTaskSpec, TaskId, TaskStatus, TaskSummary};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

pub(super) const DEFAULT_PORT: u16 = 16800;
pub(super) const QUEUE_CAPACITY: usize = 16;
const CONNECTION_LIMIT: usize = 8;

/// A task request from an authenticated RPC client. Skip closed calls before mutating state.
pub(super) struct RpcCall {
    pub request: RpcRequest,
    pub reply: oneshot::Sender<Result<RpcReply, RpcFailure>>,
}

pub(super) enum RpcRequest {
    /// `folder` is absent, a drive-absolute path, or relative to the default download directory.
    Add(CreateTaskSpec),
    GlobalOptions,
    GlobalStat,
    Task {
        gid: String,
    },
    List {
        group: RpcGroup,
        offset: i32,
        limit: usize,
    },
    Control {
        gid: String,
        action: RpcAction,
    },
    ControlAll {
        action: RpcAllAction,
    },
}

pub(super) enum RpcReply {
    Added(TaskId),
    GlobalOptions(RpcGlobalOptions),
    GlobalStat(RpcGlobalStat),
    Task(RpcTask),
    List(Vec<RpcTask>),
    Ok,
}

/// Stable failures can be returned without forwarding paths, secrets or engine error details.
pub(super) enum RpcFailure {
    UnknownTask,
    InvalidState,
    InvalidInput,
    Busy,
    Internal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RpcAction {
    Pause,
    Unpause,
    Remove,
    RemoveResult,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RpcAllAction {
    Pause,
    Unpause,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RpcGroup {
    Active,
    Waiting,
    Stopped,
}

impl RpcGroup {
    pub fn for_status(status: TaskStatus) -> Self {
        match status {
            TaskStatus::Waiting | TaskStatus::Paused => Self::Waiting,
            TaskStatus::Completed | TaskStatus::Failed => Self::Stopped,
            TaskStatus::Probing
            | TaskStatus::Running
            | TaskStatus::Pausing
            | TaskStatus::Finalizing
            | TaskStatus::Canceling => Self::Active,
        }
    }
}

pub(super) struct RpcGlobalOptions {
    pub dir: PathBuf,
    pub max_concurrent_downloads: u16,
    pub max_overall_download_limit: Option<u64>,
}

pub(super) struct RpcGlobalStat {
    pub download_speed: u64,
    pub num_active: usize,
    pub num_waiting: usize,
    pub num_stopped: usize,
}

/// A deliberately small view that does not include request headers, URLs or engine errors.
pub(super) struct RpcTask {
    pub id: TaskId,
    pub status: TaskStatus,
    pub total_length: u64,
    pub completed_length: u64,
    pub download_speed: u64,
    pub connections: u16,
    pub path: PathBuf,
}

impl From<&TaskSummary> for RpcTask {
    fn from(task: &TaskSummary) -> Self {
        Self {
            id: task.task_id.clone(),
            status: task.status,
            total_length: task.file_size.unwrap_or(0),
            completed_length: task.received_bytes,
            download_speed: task.speed_bps,
            connections: task.active_workers,
            path: task.output_path.clone(),
        }
    }
}

/// Derive the same 16-digit GID for a persisted task on every launch.
/// When resolving a GID, reject an ambiguous match instead of selecting an arbitrary task.
pub(super) fn task_gid(task_id: &str) -> String {
    let digest = Sha256::digest(task_id.as_bytes());
    let mut prefix = [0; 8];
    prefix.copy_from_slice(&digest[..8]);
    format!("{:016x}", u64::from_be_bytes(prefix))
}

pub(super) struct RpcServer {
    address: SocketAddrV4,
    shutdown: CancellationToken,
    worker: Option<JoinHandle<()>>,
}

impl RpcServer {
    pub fn local_addr(&self) -> SocketAddrV4 {
        self.address
    }

    /// Close the listener and join all accepted connections before reconfiguring.
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for RpcServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Call only after the persisted user opt-in has been checked. `secret` is the raw token.
/// Port zero selects an ephemeral port for isolated fixtures.
pub(super) fn bind(
    port: u16,
    secret: &str,
    commands: mpsc::Sender<RpcCall>,
) -> io::Result<RpcServer> {
    if !(port == 0 || port >= 1024) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid RPC port",
        ));
    }
    if !(16..=128).contains(&secret.len()) || !secret.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid RPC secret",
        ));
    }

    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(windows)]
    crate::win32::set_exclusive_addr_use(&socket)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into())?;
    socket.listen(16)?;
    socket.set_nonblocking(true)?;
    let address = socket
        .local_addr()?
        .as_socket_ipv4()
        .ok_or_else(|| io::Error::other("invalid RPC socket address"))?;
    let listener = TcpListener::from_std(socket.into())?;

    let shutdown = CancellationToken::new();
    let service = Arc::new(protocol::Service::new(address.port(), secret, commands));
    let worker = tokio::spawn(listen(listener, service, shutdown.clone()));
    Ok(RpcServer {
        address,
        shutdown,
        worker: Some(worker),
    })
}

async fn listen(
    listener: TcpListener,
    service: Arc<protocol::Service>,
    shutdown: CancellationToken,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            result = listener.accept(), if connections.len() < CONNECTION_LIMIT => {
                let Ok((stream, peer)) = result else {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = sleep(Duration::from_millis(100)) => {},
                    }
                    continue;
                };
                if peer.ip() != Ipv4Addr::LOCALHOST {
                    continue;
                }
                let service = service.clone();
                connections.spawn(async move {
                    let _ = timeout(Duration::from_secs(180), service.connection(stream)).await;
                });
            }
        }
    }
    drop(listener);
    connections.shutdown().await;
}
