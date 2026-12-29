use super::parse::{Endpoint, Verb, keep_alive};
use super::{CliError, Result};
use ghostdl_core::IPC_PROTOCOL_VERSION;
use ghostdl_core::ipc::{
    AgentKeepAlive, AgentStatus, ClientFrame, ClientRole, IpcClientMsg, IpcServerMsg, ServerFrame,
    default_ipc_pipe_name, encode_ipc_frame, validate_ipc_frame_len,
};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::time::{Instant, sleep, timeout};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GetLastError, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_TYPE_PIPE, GetFileType, SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CreateMutexW};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const IPC_TIMEOUT: Duration = Duration::from_secs(10);
const INSPECT_TIMEOUT: Duration = Duration::from_secs(100);
const RETRY_INTERVAL: Duration = Duration::from_millis(100);

impl Endpoint {
    pub(super) fn forces_agent(&self) -> bool {
        self.force_agent || self.instance.is_some()
    }

    fn agent_hello(&self, verb: Verb) -> Result<Option<IpcClientMsg>> {
        if verb == Verb::RpcStatus || self.pipe.is_some() || self.data_dir.is_some() {
            return Ok(None);
        }
        if !self.forces_agent() && !verb.is_agent_control() && !crate::agent::use_agent(None) {
            if self.keep_alive.is_some() {
                return Err(CliError::usage(
                    "Set GHOSTDL_MODE=agent for all commands in this script.",
                ));
            }
            return Ok(None);
        }
        let policy = match verb {
            Verb::AgentStatus => None,
            Verb::AgentRelease => Some(AgentKeepAlive::Exit),
            Verb::Add | Verb::Start if self.keep_alive.is_none() => {
                std::env::var("GHOSTDL_AGENT_KEEPALIVE")
                    .ok()
                    .as_deref()
                    .map(keep_alive)
                    .transpose()?
            }
            _ => self.keep_alive,
        };
        let session = match std::env::var("GHOSTDL_AGENT_SESSION") {
            Ok(value) if !value.is_empty() && crate::agent::valid_session(&value) => value,
            Ok(_) | Err(std::env::VarError::NotUnicode(_)) => {
                return Err(CliError::usage(
                    "GHOSTDL_AGENT_SESSION expects 1 to 64 letters, digits, dots, underscores or hyphens.",
                ));
            }
            Err(std::env::VarError::NotPresent) => std::env::var("CODEX_THREAD_ID")
                .ok()
                .filter(|value| crate::agent::valid_session(value))
                .unwrap_or_default(),
        };
        Ok(Some(IpcClientMsg::AgentHello {
            session,
            keep_alive: policy,
            submitting: matches!(verb, Verb::Add | Verb::Start),
        }))
    }

    fn name(&self, agent: bool) -> String {
        if let Some(pipe) = &self.pipe {
            pipe.clone()
        } else if let Some(dir) = &self.data_dir {
            let mut key = DefaultHasher::new();
            dir.hash(&mut key);
            format!(r"\\.\pipe\GhostDownloaderRS.Cli.{:016x}", key.finish())
        } else if agent {
            crate::agent::pipe_name(self.instance.as_deref())
        } else {
            default_ipc_pipe_name()
        }
    }

    fn start(&self, name: &str, agent: bool) -> Result<Child> {
        let error = || CliError::new("daemon_start", "Could not start the background service.");
        let exe = std::env::current_exe().map_err(|_| error())?;
        let mut child = Command::new(exe);
        child.arg(if agent { "--agent-daemon" } else { "--silent" });
        if let Some(instance) = &self.instance {
            child.args(["--instance", instance.as_str()]);
        }
        if let Some(dir) = &self.data_dir {
            child
                .arg("--no-tray")
                .arg("--pipe")
                .arg(name)
                .arg("--data-dir")
                .arg(dir);
        }
        // Stdio::null redirects the daemon's standard streams, but Windows can
        // still inherit the CLI's pipe handles and keep its caller waiting for EOF.
        for handle in [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ] {
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            // SAFETY: the CLI retains ownership of its standard handles. Only
            // inheritance changes, so the CLI can still write its JSON reply.
            if unsafe { GetFileType(handle) } == FILE_TYPE_PIPE
                && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
            {
                return Err(error());
            }
        }
        child
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| error())
    }
}

pub(super) struct Client {
    pipe: NamedPipeClient,
    next_id: u64,
}

pub(super) enum Connection {
    Service(Client),
    Status(AgentStatus),
}

impl Client {
    pub(super) async fn connect(endpoint: &Endpoint, verb: Verb) -> Result<Connection> {
        let greeting = endpoint.agent_hello(verb)?;
        let agent = greeting.is_some();
        let hello = greeting.unwrap_or_else(|| IpcClientMsg::Hello {
            client_id: "cli".into(),
            role: ClientRole::Launcher,
        });
        let name = endpoint.name(agent);
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut startup: Option<(OwnedHandle, Child)> = None;
        let mut starts = 0;
        let mut handshakes = 0;
        let mut previous_missing = false;
        loop {
            match ClientOptions::new()
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(&name)
            {
                Ok(pipe) => {
                    let mut client = Self { pipe, next_id: 1 };
                    handshakes += 1;
                    match client.request(hello.clone()).await {
                        Ok(IpcServerMsg::AgentStatus(status)) if verb.is_agent_control() => {
                            return Ok(Connection::Status(status));
                        }
                        Ok(IpcServerMsg::AgentStatus(_)) if agent => {
                            return Ok(Connection::Service(client));
                        }
                        Ok(IpcServerMsg::HelloAck { .. }) if !agent => {
                            return Ok(Connection::Service(client));
                        }
                        // A just-released pipe may close before the next hello.
                        // Never retry a transfer command or replay submitted URLs.
                        Err(err) if err.code == "daemon_connection" && handshakes < 3 => {
                            previous_missing = false;
                        }
                        Err(err) => return Err(err),
                        _ => return Err(protocol_error()),
                    }
                }
                Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                    if verb.is_agent_control() {
                        return Ok(Connection::Status(AgentStatus {
                            running: false,
                            host_detected: crate::agent::caller(std::process::id()).is_some(),
                            policy: "exit".into(),
                            idle_seconds: Some(0),
                            remaining_seconds: Some(0),
                            busy: false,
                            other_holds: 0,
                        }));
                    }
                    // During a graceful exit the pipe disappears just before
                    // the instance mutex. A new child can lose that race.
                    if starts < 3 && startup.as_mut().is_some_and(|(_, child)| {
                        matches!(child.try_wait(), Ok(Some(status)) if status.success())
                    }) {
                        startup = None;
                    }
                    if startup.is_none() && previous_missing {
                        if endpoint.no_start {
                            return Err(CliError::new(
                                "daemon_unavailable",
                                "The background service is not running.",
                            ));
                        }
                        if endpoint.pipe.is_some() && endpoint.data_dir.is_none() {
                            return Err(CliError::new(
                                "daemon_unavailable",
                                "Provide --data-dir to start an isolated background service.",
                            ));
                        }
                        if let Some(guard) = startup_guard(&name)? {
                            startup = Some((guard, endpoint.start(&name, agent)?));
                            starts += 1;
                        }
                    }
                    previous_missing = true;
                }
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    previous_missing = false;
                }
                Err(_) => {
                    return Err(CliError::new(
                        "daemon_connection",
                        "Could not open the local IPC pipe.",
                    ));
                }
            }
            if Instant::now() >= deadline {
                return Err(CliError::new(
                    "daemon_unavailable",
                    "The background service did not respond in time.",
                ));
            }
            sleep(RETRY_INTERVAL).await;
        }
    }

    pub(super) async fn request(&mut self, command: IpcClientMsg) -> Result<IpcServerMsg> {
        let limit = match command {
            IpcClientMsg::ProbeUrl { .. }
            | IpcClientMsg::ProbeFtp { .. }
            | IpcClientMsg::ListFiles { .. }
            | IpcClientMsg::ListArchive { .. }
            | IpcClientMsg::ListTorrent { .. } => INSPECT_TIMEOUT,
            _ => IPC_TIMEOUT,
        };
        let request_id = self.next_id;
        self.next_id += 1;
        let frame = ClientFrame {
            request_id,
            version: IPC_PROTOCOL_VERSION,
            command,
        };
        let request = async {
            let bytes = encode_ipc_frame(&frame).map_err(|_| protocol_error())?;
            self.pipe
                .write_all(&bytes)
                .await
                .map_err(|_| disconnected())?;
            self.pipe.flush().await.map_err(|_| disconnected())?;
            loop {
                let len = self.pipe.read_u32_le().await.map_err(|_| disconnected())?;
                let len = validate_ipc_frame_len(len).map_err(|_| protocol_error())?;
                let mut body = vec![0; len];
                self.pipe
                    .read_exact(&mut body)
                    .await
                    .map_err(|_| disconnected())?;
                let frame: ServerFrame =
                    serde_json::from_slice(&body).map_err(|_| protocol_error())?;
                if frame.version != IPC_PROTOCOL_VERSION {
                    return Err(protocol_error());
                }
                if frame.request_id == Some(request_id) {
                    return Ok(frame.message);
                }
                if frame.request_id.is_some() {
                    return Err(protocol_error());
                }
                if matches!(frame.message, IpcServerMsg::ShuttingDown) {
                    return Err(disconnected());
                }
            }
        };
        timeout(limit, request).await.map_err(|_| {
            CliError::new(
                "daemon_timeout",
                "The background service did not finish this request in time.",
            )
        })?
    }
}

fn startup_guard(pipe: &str) -> Result<Option<OwnedHandle>> {
    let mut key = DefaultHasher::new();
    pipe.to_ascii_lowercase().hash(&mut key);
    let name: Vec<_> = format!(r"Local\GhostDownloaderRS.Cli.Start.{:016x}", key.finish())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // Hold a named handle until the daemon is listening. Other CLI processes
    // racing to start the same endpoint can wait on the pipe instead.
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if handle.is_null() {
            return Err(CliError::new(
                "daemon_start",
                "Could not reserve the local background service startup.",
            ));
        }
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let guard = OwnedHandle::from_raw_handle(handle);
        Ok((!exists).then_some(guard))
    }
}

pub(super) fn protocol_error() -> CliError {
    CliError::new(
        "protocol",
        "The background service sent an unexpected IPC reply.",
    )
}

fn disconnected() -> CliError {
    CliError::new("daemon_connection", "The local IPC connection closed.")
}
