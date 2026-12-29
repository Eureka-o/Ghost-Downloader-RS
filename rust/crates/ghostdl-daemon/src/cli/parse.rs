use super::{CliError, Result};
use ghostdl_core::ipc::AgentKeepAlive;
use ghostdl_core::task::{FtpLogin, TaskStatus};
use reqwest::header::{HeaderName, HeaderValue};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_INPUTS: usize = 256;
const MAX_ARG: usize = 16_384;
const MAX_ARGUMENTS: usize = 512;
const MAX_LOGIN: u64 = 8192;
const MAX_HEADERS: usize = 32;
const MAX_HEADER_BYTES: usize = 16_384;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Verb {
    Add,
    Probe,
    Tasks,
    Task,
    Pause,
    Start,
    Remove,
    Wait,
    RpcStatus,
    AgentStatus,
    AgentRelease,
}

impl Verb {
    fn parse(arg: &str) -> Option<Self> {
        Some(match arg {
            "add" => Self::Add,
            "probe" => Self::Probe,
            "tasks" => Self::Tasks,
            "task" => Self::Task,
            "pause" => Self::Pause,
            "start" => Self::Start,
            "remove" => Self::Remove,
            "wait" => Self::Wait,
            "rpc-status" => Self::RpcStatus,
            "agent-status" => Self::AgentStatus,
            "agent-release" => Self::AgentRelease,
            _ => return None,
        })
    }

    fn is_transfer(self) -> bool {
        matches!(self, Self::Add | Self::Probe)
    }

    pub(super) fn is_agent_control(self) -> bool {
        matches!(self, Self::AgentStatus | Self::AgentRelease)
    }

    fn usage(self) -> &'static str {
        match self {
            Self::Add => {
                "add URL... [-o FOLDER] [--name NAME] [--select INDEXES] [-H HEADER] [--conflict keep|overwrite] [--archive|--files] [--ftp-login-stdin]"
            }
            Self::Probe => "probe URL [-H HEADER] [--archive|--files] [--ftp-login-stdin]",
            Self::Tasks => "tasks [-s STATUS]",
            Self::Task => "task TASK_ID",
            Self::Pause => "pause TASK_ID...",
            Self::Start => "start TASK_ID...",
            Self::Remove => "remove TASK_ID... [--delete-files]",
            Self::Wait => "wait TASK_ID... [--timeout SECONDS]",
            Self::RpcStatus => "rpc-status",
            Self::AgentStatus => "agent-status",
            Self::AgentRelease => "agent-release",
        }
    }
}

pub(super) enum Invocation {
    Text(String),
    Request(Request),
}

#[derive(Default)]
pub(super) struct Endpoint {
    pub pipe: Option<String>,
    pub data_dir: Option<PathBuf>,
    pub no_start: bool,
    pub keep_alive: Option<AgentKeepAlive>,
    pub instance: Option<String>,
    pub force_agent: bool,
}

pub(super) fn keep_alive(value: &str) -> Result<AgentKeepAlive> {
    match value {
        "auto" => Ok(AgentKeepAlive::Auto),
        "session" => Ok(AgentKeepAlive::Session),
        "exit" => Ok(AgentKeepAlive::Exit),
        raw if raw.bytes().all(|b| b.is_ascii_digit()) => {
            if let Ok(secs @ 1..=3600) = raw.parse::<u16>() {
                return Ok(AgentKeepAlive::Seconds(secs));
            }
            Err(CliError::usage("Use 1 to 3600 seconds for Agent keepalive."))
        }
        _ => Err(CliError::usage("Agent keepalive expects auto, session, exit or 1 to 3600 seconds.")),
    }
}

#[derive(Default)]
pub(super) struct Transfer {
    pub direct: Option<bool>,
    pub folder: Option<PathBuf>,
    pub name: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub select: Option<Vec<usize>>,
    pub overwrite: bool,
    pub archive: bool,
    pub files: bool,
    pub ftp_stdin: bool,
    pub ftp_login: Option<FtpLogin>,
}

pub(super) struct Request {
    pub verb: Verb,
    pub operands: Vec<String>,
    pub endpoint: Endpoint,
    pub transfer: Transfer,
    pub status: Option<TaskStatus>,
    pub delete_files: bool,
    pub wait_timeout: Option<Duration>,
}

impl Request {
    pub fn read_login(&mut self) -> Result<()> {
        if !self.transfer.ftp_stdin {
            return Ok(());
        }
        let input = io::stdin();
        if input.is_terminal() {
            return Err(CliError::usage("Redirect a JSON FTP login into stdin."));
        }
        let mut bytes = Vec::new();
        input
            .lock()
            .take(MAX_LOGIN + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| CliError::usage("Could not read an FTP login from stdin."))?;
        let login = decode_login(&bytes);
        bytes.fill(0);
        self.transfer.ftp_login = Some(login?);
        Ok(())
    }
}

fn decode_login(bytes: &[u8]) -> Result<FtpLogin> {
    let invalid =
        || CliError::usage("Expected an FTP username and password as a JSON object on stdin.");
    if bytes.len() as u64 > MAX_LOGIN {
        return Err(invalid());
    }
    let login: FtpLogin =
        serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .map_err(|_| invalid())?;
    if login.username.trim().is_empty()
        || login.username.len() + login.password.len() > 2048
        || login
            .username
            .chars()
            .chain(login.password.chars())
            .any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(login)
}

pub(super) fn parse(args: &[String]) -> Option<Result<Invocation>> {
    let (first, tail) = args.split_first()?;
    match first.as_str() {
        "help" | "--help" | "-h" => Some(match tail {
            [] => Ok(Invocation::Text(help(None))),
            [verb] => Verb::parse(verb)
                .map(|verb| Invocation::Text(help(Some(verb))))
                .ok_or_else(|| CliError::usage("Unknown help topic. Run Ghost-Downloader-RS.exe help.")),
            _ => Err(CliError::usage("Use Ghost-Downloader-RS.exe help [COMMAND].")),
        }),
        "version" | "--version" => Some(if tail.is_empty() {
            Ok(Invocation::Text(format!(
                "Ghost Downloader RS {}",
                ghostdl_core::APP_VERSION
            )))
        } else {
            Err(CliError::usage("Use Ghost-Downloader-RS.exe version."))
        }),
        first => Verb::parse(first).map(|verb| parse_request(verb, tail)),
    }
}

fn parse_request(verb: Verb, args: &[String]) -> Result<Invocation> {
    if args.len() > MAX_ARGUMENTS
        || args
            .iter()
            .any(|arg| arg.len() > MAX_ARG || arg.contains('\0'))
    {
        return Err(CliError::usage(
            "The command line exceeds the argument limits.",
        ));
    }
    let mut request = Request {
        verb,
        operands: Vec::new(),
        endpoint: Endpoint::default(),
        transfer: Transfer::default(),
        status: None,
        delete_files: false,
        wait_timeout: None,
    };
    let mut args = args.iter().map(String::as_str);
    let mut options = true;
    let mut seen = BTreeSet::new();
    while let Some(arg) = args.next() {
        if options && arg == "--" {
            options = false;
            continue;
        }
        if !options || !arg.starts_with('-') {
            request.operands.push(arg.to_owned());
            continue;
        }
        let (name, joined) = arg
            .split_once('=')
            .map_or((arg, None), |(name, value)| (name, Some(value)));
        let name = match name {
            "-o" => "--folder",
            "-H" => "--header",
            "-s" => "--status",
            "-h" => "--help",
            name => name,
        };
        if name != "--header" && !seen.insert(name) {
            return Err(CliError::usage("An option was specified more than once."));
        }
        let mut value = || {
            joined
                .or_else(|| args.next().filter(|value| !value.starts_with('-')))
                .filter(|value| !value.is_empty())
                .ok_or_else(|| CliError::usage("An option is missing its value."))
        };
        match name {
            "--help" if joined.is_none() => return Ok(Invocation::Text(help(Some(verb)))),
            "--instance" if verb != Verb::RpcStatus => {
                request.endpoint.instance = Some(crate::agent::instance_name(value()?).ok_or_else(||
                    CliError::usage("Use 1 to 32 letters, digits, '-' or '_' for --instance, starting with a letter or digit.")
                )?);
            }
            "--no-proxy" if verb.is_transfer() && joined.is_none() => request.transfer.direct = Some(true),
            "--proxy" if verb.is_transfer() => {
                request.transfer.direct = Some(match value()? {
                    "system" => false,
                    "direct" => true,
                    _ => return Err(CliError::usage("--proxy accepts system or direct.")),
                });
            }
            "--pipe" => request.endpoint.pipe = Some(pipe_name(value()?)?),
            "--data-dir" => request.endpoint.data_dir = Some(absolute_path(value()?)?),
            "--no-start" if joined.is_none() => request.endpoint.no_start = true,
            "--agent-keepalive" if !verb.is_agent_control() && verb != Verb::RpcStatus => {
                request.endpoint.keep_alive = Some(keep_alive(value()?)?);
            }
            "--folder" if verb == Verb::Add => {
                request.transfer.folder = Some(absolute_path(value()?)?)
            }
            "--name" if verb == Verb::Add => {
                let name = value()?.trim();
                if name.is_empty()
                    || name.chars().any(char::is_control)
                    || name.contains(['/', '\\', ':'])
                {
                    return Err(CliError::usage("Use a plain file name with --name."));
                }
                request.transfer.name = Some(name.to_owned());
            }
            "--select" if verb == Verb::Add => request.transfer.select = Some(selection(value()?)?),
            "--conflict" if verb == Verb::Add => {
                request.transfer.overwrite = match value()? {
                    "keep" => false,
                    "overwrite" => true,
                    _ => return Err(CliError::usage("Use keep or overwrite with --conflict.")),
                };
            }
            "--header" if verb.is_transfer() => header(&mut request.transfer.headers, value()?)?,
            "--archive" if verb.is_transfer() && joined.is_none() => {
                request.transfer.archive = true
            }
            "--files" if verb.is_transfer() && joined.is_none() => request.transfer.files = true,
            "--ftp-login-stdin" if verb.is_transfer() && joined.is_none() => {
                request.transfer.ftp_stdin = true
            }
            "--status" if verb == Verb::Tasks => {
                request.status = Some(
                    serde_json::from_value(serde_json::Value::String(value()?.to_owned()))
                        .map_err(|_| {
                            CliError::usage("Unknown task status. Run Ghost-Downloader-RS.exe tasks --help.")
                        })?,
                );
            }
            "--delete-files" if verb == Verb::Remove && joined.is_none() => {
                request.delete_files = true
            }
            "--timeout" if verb == Verb::Wait => {
                let seconds = value()?
                    .parse::<u64>()
                    .ok()
                    .filter(|seconds| (1..=604_800).contains(seconds))
                    .ok_or_else(|| {
                        CliError::usage("Provide a timeout in seconds from 1 to 604800.")
                    })?;
                request.wait_timeout = Some(Duration::from_secs(seconds));
            }
            _ => {
                return Err(CliError::usage(
                    "Unknown option for this command. Run Ghost-Downloader-RS.exe help.",
                ));
            }
        }
    }
    if seen.contains("--proxy") && seen.contains("--no-proxy") {
        return Err(CliError::usage("Choose either --no-proxy or --proxy."));
    }
    validate(&request)?;
    Ok(Invocation::Request(request))
}

fn validate(request: &Request) -> Result<()> {
    if (request.verb.is_agent_control() || request.endpoint.keep_alive.is_some() || request.endpoint.instance.is_some())
        && (request.endpoint.pipe.is_some() || request.endpoint.data_dir.is_some())
    {
        return Err(CliError::usage("Agent controls and --instance cannot be combined with --pipe or --data-dir."));
    }
    let count = request.operands.len();
    let valid_count = match request.verb {
        Verb::Probe | Verb::Task => count == 1,
        Verb::Tasks | Verb::RpcStatus | Verb::AgentStatus | Verb::AgentRelease => count == 0,
        _ => (1..=MAX_INPUTS).contains(&count),
    };
    if !valid_count {
        return Err(CliError::usage(
            "Incorrect number of arguments. Run Ghost-Downloader-RS.exe help.",
        ));
    }
    if request.verb.is_transfer() {
        let t = &request.transfer;
        if count > 1 && (t.name.is_some() || t.select.is_some() || t.ftp_stdin) {
            return Err(CliError::usage(
                "--name, --select, and --ftp-login-stdin require one URL.",
            ));
        }
        if t.archive && t.files {
            return Err(CliError::usage("Choose either --archive or --files."));
        }
    } else if request.operands.iter().any(|id| !valid_task_id(id)) {
        return Err(CliError::usage("Provide task IDs returned by Ghost Downloader RS."));
    }
    Ok(())
}

pub(super) fn valid_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(super) fn absolute_path(raw: impl AsRef<Path>) -> Result<PathBuf> {
    let path = std::path::absolute(raw)
        .map_err(|_| CliError::usage("Could not resolve an absolute path."))?;
    if path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|&byte| byte < 0x20)
    {
        return Err(CliError::usage("The path contains invalid characters."));
    }
    Ok(path)
}

const PIPE_PREFIX: &str = r"\\.\pipe\";

fn pipe_name(value: &str) -> Result<String> {
    let local = value.strip_prefix(PIPE_PREFIX).unwrap_or(value);
    if local.is_empty()
        || local.len() > 200
        || !local
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(CliError::usage(
            "Use a local Windows named pipe with --pipe.",
        ));
    }
    Ok(format!("{PIPE_PREFIX}{local}"))
}

fn header(headers: &mut BTreeMap<String, String>, line: &str) -> Result<()> {
    let invalid = || CliError::usage("Use -H with a valid HTTP header in NAME: VALUE form.");
    let (name, value) = line.split_once(':').ok_or_else(invalid)?;
    let name = HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| invalid())?;
    let name = name.as_str();
    let value = value.trim();
    HeaderValue::from_str(value).map_err(|_| invalid())?;
    if matches!(
        name,
        "host"
            | "proxy-authorization"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "range"
            | "if-range"
            | "accept-encoding"
    ) {
        return Err(CliError::usage("This HTTP header is managed by Ghost Downloader RS."));
    }
    headers.insert(name.to_owned(), value.to_owned());
    if headers.len() > MAX_HEADERS
        || headers
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
            > MAX_HEADER_BYTES
    {
        return Err(CliError::usage(
            "The request headers exceed the size limit.",
        ));
    }
    Ok(())
}

fn selection(raw: &str) -> Result<Vec<usize>> {
    let invalid =
        || CliError::usage("Use comma-separated zero-based indexes from probe with --select.");
    let mut indexes = BTreeSet::new();
    let mut order = Vec::new();
    for field in raw.split(',') {
        if field.is_empty() || !field.trim().bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let index = field.trim().parse::<usize>().map_err(|_| invalid())?;
        if indexes.insert(index) {
            order.push(index);
        }
        if order.len() > MAX_INPUTS {
            return Err(CliError::usage("Select at most 256 files per command."));
        }
    }
    Ok(order)
}

fn help(verb: Option<Verb>) -> String {
    let shared = "Endpoint options (after the command)\n  --pipe NAME  --data-dir DIRECTORY  --no-start\n  --instance NAME  isolated Agent queue, repeat this option for every call\n\nHTTP routing for add and probe\n  --no-proxy (alias --proxy direct)  --proxy system\n  Overrides this request only. New profiles follow the system proxy.\n\nAgent downloads\n  --agent-keepalive auto|session|exit|SECONDS (1..3600)\n  auto keeps the service for 15s, 120s or 300s based on accepted downloads in 60s.\n  session follows a detected host. Use exit on the final wait to release your hold.\n  GHOSTDL_MODE=agent selects the Agent queue for scripts. Use it consistently.\n  GHOSTDL_AGENT_KEEPALIVE sets the default for add/start. GHOSTDL_AGENT_SESSION separates callers.\n  agent-status and agent-release never start a service or stop active work.\n\nJSON output has a result or an error object. Exit 0 succeeds, 1 fails, 2 indicates invalid usage.";
    if let Some(verb) = verb {
        if verb.is_agent_control() {
            return format!("Ghost-Downloader-RS.exe {}\n\nUse --instance NAME for a named queue.\nReads the Agent service without starting it. agent-release drops only your hold.\ndefaultMode is the queue add/wait will use. For scripts set GHOSTDL_MODE=agent on both.\npolicy and idleSeconds describe this caller. otherHolds counts other callers.\nremainingSeconds is the shared idle countdown, null during work or a live session.\nUse --agent-keepalive auto for unknown workloads, 1..3600 for a known gap,\nsession to follow a host or exit on the final wait.", verb.usage());
        }
        let details = match verb {
            Verb::Add | Verb::Probe => {
                "\n\n--archive opens a remote ZIP file tree. --files opens a download collection.\nRepeat -H for HTTP headers. Feed FTP credentials as redirected JSON with --ftp-login-stdin.\nIndexes from probe are zero-based. Default name conflict policy is keep."
            }
            Verb::Tasks => {
                "\n\nStatuses: waiting, probing, running, pausing, paused, finalizing, completed, failed, canceling."
            }
            Verb::Remove => {
                "\n\nDefault removes only task records. --delete-files also removes task-owned files."
            }
            Verb::Wait => "\n\nExit 0 only when all specified tasks complete.",
            _ => "",
        };
        return format!("Ghost-Downloader-RS.exe {}\n\n{shared}{details}", verb.usage());
    }
    format!(
        "Ghost Downloader RS terminal commands\n\n  add            Create and start transfers\n  probe          Inspect a URL or file list\n  tasks          List tasks\n  task           Show a task\n  pause          Pause tasks\n  start          Resume paused or failed tasks\n  remove         Remove tasks\n  wait           Wait for terminal task states\n  rpc-status     Show aria2 RPC state\n  agent-status   Inspect Agent holds and shared idle countdown\n  agent-release  Release only this caller's hold after work\n  mcp            Serve MCP over stdio for an Agent client\n  help           Show help for a command\n  version        Print the version\n\n{shared}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_selection_and_per_transfer_routing_are_independent() {
        let parse_args = |args: &[&str]| parse(&args.iter().map(|v| v.to_string()).collect::<Vec<_>>()).unwrap();
        for (args, direct) in [
            (vec!["add", "https://example.test", "--instance", "Job_1", "--no-proxy"], Some(true)),
            (vec!["probe", "https://example.test", "--instance=job_1", "--proxy=system"], Some(false)),
            (vec!["agent-status", "--instance", "JOB_1"], None),
        ] {
            let Ok(Invocation::Request(req)) = parse_args(&args) else { panic!() };
            assert_eq!(req.endpoint.instance.as_deref(), Some("job_1"));
            assert_eq!(req.transfer.direct, direct);
        }
        for args in [
            vec!["agent-status", "--instance", "../bad"],
            vec!["tasks", "--instance", "x", "--data-dir", "tmp"],
            vec!["tasks", "--instance", "x", "--pipe", "demo"],
            vec!["rpc-status", "--instance", "x"],
            vec!["add", "https://example.test", "--proxy", "system", "--no-proxy"],
            vec!["add", "https://example.test", "--proxy", "other"],
            vec!["tasks", "--no-proxy"],
        ] {
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn discovery_flags_cannot_fall_back_to_the_desktop_launcher() {
        for arg in ["--help", "-h", "--version"] {
            assert!(matches!(parse(&[arg.into()]), Some(Ok(Invocation::Text(_)))));
        }
        assert!(matches!(parse(&["--version".into(), "extra".into()]), Some(Err(_))));
        assert!(parse(&["--silent".into()]).is_none());
        assert!(parse(&["ghostdownloader://wake".into()]).is_none());
    }

    #[test]
    fn agent_policy_options_are_bounded_and_unambiguous() {
        assert_eq!(keep_alive("1").ok(), Some(AgentKeepAlive::Seconds(1)));
        assert_eq!(keep_alive("3600").ok(), Some(AgentKeepAlive::Seconds(3600)));
        for invalid in ["", "0", "3601", "65536", "-1", "+5", "never", "1h"] {
            assert!(keep_alive(invalid).is_err());
        }
        for policy in ["auto", "session", "exit", "90"] {
            let args = ["wait".into(), "id".into(), format!("--agent-keepalive={policy}")];
            let Some(Ok(Invocation::Request(request))) = parse(&args) else { panic!("expected wait") };
            assert_eq!(request.endpoint.keep_alive, keep_alive(policy).ok());
        }
    }

    #[test]
    fn reject_ambiguous_endpoint_and_control_options_before_connecting() {
        for input in [
            "rpc-status --agent-keepalive exit",
            "tasks --agent-keepalive auto --agent-keepalive exit",
            "agent-release --data-dir profile",
            "agent-status --agent-keepalive session",
            "agent-status extra",
            "task id --agent-keepalive 1 --data-dir profile",
        ] {
            let args = input.split_whitespace().map(String::from).collect::<Vec<_>>();
            assert!(matches!(parse(&args), Some(Err(_))), "{input}");
        }
        assert!(crate::agent::valid_session("01.codex_12-test"));
        for invalid in ["a/b", "a b", "a:b", &"x".repeat(65)] {
            assert!(!crate::agent::valid_session(invalid));
        }
    }
}
