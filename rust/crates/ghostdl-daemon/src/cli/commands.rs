use super::client::{Client, protocol_error};
use super::parse::{Endpoint, Request, Transfer, Verb, absolute_path, valid_task_id};
use super::{CliError, Output, Result};
use ghostdl_core::config::ConflictPolicy;
use ghostdl_core::filename::sanitize_windows_filename;
use ghostdl_core::ipc::{AppState, IpcClientMsg, IpcServerMsg};
use ghostdl_core::task::{
    CatalogItem, CreateTaskSpec, ProviderKind, TaskAction, TaskStatus, TaskSummary, TransferOptions,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout_at};
use url::Url;

const MAX_CREATED: usize = 256;
const MAX_WAIT_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Web,
    Ftp,
    Torrent,
    Other,
}

struct Source {
    raw: String,
    locator: Url,
    kind: Kind,
}

impl Source {
    fn parse(raw: &str) -> Result<Self> {
        let invalid = || {
            CliError::new(
                "parseFailed",
                "The transfer source is invalid or unsupported.",
            )
        };
        let raw = raw.trim();
        if raw.is_empty() || raw.chars().any(char::is_control) {
            return Err(invalid());
        }
        let hash = (raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit()))
            || (raw.len() == 32
                && raw
                    .bytes()
                    .all(|b| matches!(b.to_ascii_uppercase(), b'A'..=b'Z' | b'2'..=b'7')));
        let locator = if hash {
            Url::parse(&format!("magnet:?xt=urn:btih:{raw}")).map_err(|_| invalid())?
        } else if Path::new(raw)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("torrent"))
            && !raw.contains("://")
            && !raw.starts_with("magnet:")
        {
            Url::from_file_path(absolute_path(raw)?).map_err(|_| invalid())?
        } else {
            Url::parse(raw).map_err(|_| invalid())?
        };
        if !locator.username().is_empty() || locator.password().is_some() {
            return Err(CliError::new(
                "parseFailed",
                "Supply credentials separately from the URL.",
            ));
        }
        let extension = locator.path().to_ascii_lowercase();
        let kind = match locator.scheme() {
            "http" | "https" if locator.host().is_some() => {
                if extension.ends_with(".torrent") {
                    Kind::Torrent
                } else {
                    Kind::Web
                }
            }
            "ftp" | "ftps" if locator.host().is_some() => Kind::Ftp,
            "file"
                if locator.host().is_none()
                    && locator.query().is_none()
                    && locator.fragment().is_none()
                    && extension.ends_with(".torrent")
                    && locator
                        .to_file_path()
                        .is_ok_and(|path| safe_torrent_path(&path)) =>
            {
                Kind::Torrent
            }
            "magnet"
                if locator.host().is_none()
                    && locator.path().is_empty()
                    && locator.query().is_some()
                    && locator.fragment().is_none() =>
            {
                Kind::Torrent
            }
            "ed2k" | "arxiv" | "thunder" | "flashget" | "qqdl" => Kind::Other,
            _ => return Err(invalid()),
        };
        let raw = if hash || locator.scheme() == "file" {
            locator.to_string()
        } else {
            raw.to_owned()
        };
        Ok(Self { raw, locator, kind })
    }

    fn is_zip(&self) -> bool {
        self.kind == Kind::Web && self.locator.path().to_ascii_lowercase().ends_with(".zip")
    }

    fn name(&self) -> String {
        if self.locator.scheme() == "magnet" {
            return "BitTorrent".into();
        }
        ghostdl_core::filename::extract_url_basename(&self.raw)
            .map(|name| sanitize_windows_filename(&name, "download"))
            .unwrap_or_else(|| {
                if self.kind == Kind::Torrent {
                    "BitTorrent".into()
                } else {
                    "download".into()
                }
            })
    }
}

pub(super) fn validate_request(request: &Request) -> Result<()> {
    let transfer = &request.transfer;
    if request.verb == Verb::Probe {
        Source::parse(&request.operands[0])?;
    }
    if !transfer.headers.is_empty() {
        let mut origin = None;
        for raw in &request.operands {
            let source = Source::parse(raw)?;
            if source.kind != Kind::Web || transfer.files {
                return Err(CliError::usage(
                    "HTTP headers apply only to direct Web or ZIP requests.",
                ));
            }
            let this = source.locator.origin();
            if origin.as_ref().is_some_and(|first| first != &this) {
                return Err(CliError::usage(
                    "URLs sharing HTTP headers must have the same origin.",
                ));
            }
            origin = Some(this);
        }
    }
    if transfer.ftp_stdin && Source::parse(&request.operands[0])?.kind != Kind::Ftp {
        return Err(CliError::usage(
            "--ftp-login-stdin requires an FTP or FTPS URL.",
        ));
    }
    Ok(())
}

async fn state(client: &mut Client) -> Result<AppState> {
    match client.request(IpcClientMsg::GetState).await? {
        IpcServerMsg::State(state) => Ok(state),
        IpcServerMsg::Error(_) => Err(CliError::new("taskState", "Could not read the task list.")),
        _ => Err(protocol_error()),
    }
}

pub(super) fn status_output(endpoint: &Endpoint, state: Option<&AppState>, released: bool) -> Output {
    let mode = if endpoint.instance.is_some() { "instance" } else { "desktop" };
    let mut result = match state {
        None => json!({
            "running": false,
            "busy": false,
            "autoExitIdle": null,
            "idleSeconds": null,
            "remainingSeconds": 0,
            "policy": "exit",
            "mode": mode,
        }),
        Some(app) => {
            let busy = app.idle_secs.is_none();
            let auto_exit_idle = endpoint.instance.is_some() || app.config.auto_exit_idle;
            let idle_seconds = app.config.idle_exit_secs;
            let remaining = if busy || !auto_exit_idle {
                Value::Null
            } else if released {
                json!(0)
            } else {
                json!(idle_seconds.saturating_sub(app.idle_secs.unwrap_or(0)))
            };
            let policy = if released {
                "exit"
            } else if auto_exit_idle {
                "auto"
            } else {
                "off"
            };
            json!({
                "running": true,
                "busy": busy,
                "autoExitIdle": auto_exit_idle,
                "idleSeconds": idle_seconds,
                "remainingSeconds": remaining,
                "policy": policy,
                "mode": mode,
            })
        }
    };
    if let Some(instance) = &endpoint.instance {
        result["instance"] = json!(instance);
    }
    Output::result(result, 0)
}

pub(super) async fn agent_control(client: &mut Client, request: &Request) -> Result<Output> {
    let released = request.verb == Verb::AgentRelease;
    if released && !matches!(client.request(IpcClientMsg::ReleaseIdle).await?, IpcServerMsg::Ack) {
        return Err(protocol_error());
    }
    let app = state(client).await?;
    Ok(status_output(&request.endpoint, Some(&app), released))
}

pub(super) async fn execute(client: &mut Client, request: Request) -> Result<Output> {
    if let Some(direct) = request.transfer.direct {
        // Require acknowledgement before any URL or credential is sent.
        if !matches!(client.request(IpcClientMsg::LauncherProxy { direct }).await?, IpcServerMsg::Ack) {
            return Err(CliError::new("proxy_mode", "The service did not accept the requested proxy mode."));
        }
    }
    match request.verb {
        Verb::AgentStatus | Verb::AgentRelease => unreachable!("handled by agent_control"),
        Verb::Add => add(client, &request).await,
        Verb::Probe => {
            let source = Source::parse(&request.operands[0])?;
            let info = inspect(client, &source, &request.transfer, true).await?;
            Ok(Output::result(info.json(), 0))
        }
        Verb::Tasks => {
            let output = state(client)
                .await?
                .tasks
                .iter()
                .filter(|task| request.status.is_none_or(|status| task.status == status))
                .map(summary)
                .collect::<Vec<_>>();
            Ok(Output::result(json!(output), 0))
        }
        Verb::Task => {
            let app = state(client).await?;
            let task = find(&app.tasks, &request.operands[0]).ok_or_else(missing_task)?;
            let files = if task.provider == ProviderKind::Torrent {
                json!([])
            } else {
                json!([{ "index": 0, "path": task.name, "fileSize": task.file_size, "isSelected": true }])
            };
            let mut output = summary(task);
            output["files"] = files;
            Ok(Output::result(output, 0))
        }
        Verb::Pause | Verb::Start | Verb::Remove => control(client, &request).await,
        Verb::Wait => {
            let wait = wait(client, &request.operands);
            if let Some(limit) = request.wait_timeout {
                timeout_at(Instant::now() + limit, wait)
                    .await
                    .map_err(|_| {
                        CliError::new("waitTimeout", "The tasks did not stop before the timeout.")
                    })?
            } else {
                wait.await
            }
        }
        Verb::RpcStatus => match client.request(IpcClientMsg::RpcStatus).await? {
            IpcServerMsg::RpcStatus {
                enabled,
                port,
                running,
            } => Ok(Output::result(
                json!({ "enabled": enabled, "port": port, "running": running }),
                0,
            )),
            IpcServerMsg::Error(_) => Err(CliError::new(
                "rpcStatus",
                "Could not read the aria2 RPC service state.",
            )),
            _ => Err(protocol_error()),
        },
    }
}

fn summary(task: &TaskSummary) -> Value {
    let error = (task.status == TaskStatus::Failed).then(|| {
        let (code, message) = match task.last_error.as_ref().map(|error| error.code.as_str()) {
            Some("file_exists" | "file_conflict") => {
                ("fileConflict", "The output file already exists.")
            }
            Some("invalid_folder") => ("invalidFolder", "The output directory is unavailable."),
            _ => (
                "downloadFailed",
                "The transfer failed. See the task in Ghost Downloader RS for details.",
            ),
        };
        json!({ "code": code, "message": message })
    });
    json!({
        "taskId": task.task_id,
        "name": task.name,
        "status": task.status,
        "progress": (task.progress.clamp(0.0, 100.0) * 10.0).round() / 10.0,
        "fileSize": task.file_size,
        "outputFolder": task.output_folder,
        "error": error,
    })
}

fn find<'a>(tasks: &'a [TaskSummary], id: &str) -> Option<&'a TaskSummary> {
    tasks.iter().find(|task| task.task_id == id)
}

fn missing_task() -> CliError {
    CliError::new(
        "taskNotFound",
        "A task ID was not found. Run Ghost-Downloader-RS.exe tasks.",
    )
}

async fn control(client: &mut Client, request: &Request) -> Result<Output> {
    let app = state(client).await?;
    let tasks = request
        .operands
        .iter()
        .map(|id| find(&app.tasks, id).ok_or_else(missing_task))
        .collect::<Result<Vec<_>>>()?;
    let action = match request.verb {
        Verb::Pause => TaskAction::Pause,
        Verb::Start => TaskAction::Resume,
        Verb::Remove if request.delete_files => TaskAction::Cancel,
        Verb::Remove => TaskAction::Remove,
        _ => unreachable!(),
    };
    let mut selected = Vec::new();
    for task in tasks {
        if action == TaskAction::Pause
            && matches!(
                task.status,
                TaskStatus::Waiting | TaskStatus::Probing | TaskStatus::Running
            )
        {
            if !task.can_pause && task.status != TaskStatus::Waiting {
                return Err(CliError::new(
                    "cannotPause",
                    "A selected task cannot currently be paused.",
                ));
            }
            selected.push(task.task_id.clone());
        } else if matches!(action, TaskAction::Remove | TaskAction::Cancel)
            || (action == TaskAction::Resume
                && matches!(task.status, TaskStatus::Paused | TaskStatus::Failed))
        {
            selected.push(task.task_id.clone());
        }
    }
    let app = if selected.is_empty() {
        app
    } else {
        match client
            .request(IpcClientMsg::BatchAction {
                task_ids: selected,
                action,
            })
            .await?
        {
            IpcServerMsg::Ack => {}
            IpcServerMsg::Error(_) => {
                return Err(CliError::new(
                    "taskActionFailed",
                    "The task action could not be completed.",
                ));
            }
            _ => return Err(protocol_error()),
        }
        if request.verb == Verb::Remove {
            return Ok(Output::result(json!(request.operands), 0));
        }
        state(client).await?
    };
    let results = request
        .operands
        .iter()
        .map(|id| find(&app.tasks, id).map_or_else(|| removed(id), summary));
    Ok(Output::result(json!(results.collect::<Vec<_>>()), 0))
}

fn removed(id: &str) -> Value {
    json!({ "taskId": id, "error": { "code": "taskRemoved", "message": "The task was removed." } })
}

async fn wait(client: &mut Client, ids: &[String]) -> Result<Output> {
    let mut app = state(client).await?;
    if ids.iter().any(|id| find(&app.tasks, id).is_none()) {
        return Err(missing_task());
    }
    // Small transfers often finish just after the first snapshot. Avoid an
    // extra half-second wait without continuously polling a large queue.
    let mut interval = Duration::from_millis(40);
    loop {
        let observed: Vec<_> = ids.iter().map(|id| find(&app.tasks, id)).collect();
        if !observed
            .iter()
            .flatten()
            .any(|task| task.status.is_active() || task.status == TaskStatus::Canceling)
        {
            let ok = observed
                .iter()
                .all(|task| task.is_some_and(|task| task.status == TaskStatus::Completed));
            let values: Vec<_> = ids
                .iter()
                .zip(observed)
                .map(|(id, task)| task.map_or_else(|| removed(id), summary))
                .collect();
            return Ok(Output::result(json!(values), i32::from(!ok)));
        }
        sleep(interval).await;
        interval = (interval * 2).min(MAX_WAIT_INTERVAL);
        app = state(client).await?;
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Collection {
    Archive,
    Files,
    Torrent,
}

struct Inspection {
    name: String,
    size: Option<u64>,
    collection: Option<Collection>,
    items: Vec<CatalogItem>,
}

impl Inspection {
    fn json(&self) -> Value {
        let files: Vec<_> = self.items.iter().enumerate().map(|(index, item)| {
            json!({ "index": index, "path": item.relative_path, "fileSize": item.size, "isSelected": true })
        }).collect();
        json!({ "name": self.name, "fileSize": self.size, "files": files })
    }
}

async fn inspect(
    client: &mut Client,
    source: &Source,
    transfer: &Transfer,
    preview: bool,
) -> Result<Inspection> {
    let explicit = transfer.archive || transfer.files || transfer.select.is_some();
    let collection = match source.kind {
        Kind::Torrent if !transfer.archive => Some(Collection::Torrent),
        _ if transfer.archive
            || (!transfer.files && source.is_zip() && (preview || transfer.select.is_some())) =>
        {
            if source.kind != Kind::Web {
                return Err(CliError::usage("--archive requires an HTTP or HTTPS link."));
            }
            Some(Collection::Archive)
        }
        Kind::Ftp => Some(Collection::Files),
        Kind::Web | Kind::Other if explicit || (preview && transfer.headers.is_empty()) => {
            Some(Collection::Files)
        }
        _ => None,
    };
    if let Some(collection) = collection {
        if collection == Collection::Files && !transfer.headers.is_empty() {
            return Err(CliError::usage(
                "HTTP headers for file selection are supported with ZIP sources.",
            ));
        }
        let url = source.raw.clone();
        let request = match collection {
            Collection::Archive => IpcClientMsg::ListArchive {
                url,
                headers: transfer.headers.clone(),
            },
            Collection::Files => IpcClientMsg::ListFiles {
                url,
                ftp_login: transfer.ftp_login.clone(),
            },
            Collection::Torrent => IpcClientMsg::ListTorrent { url },
        };
        match client.request(request).await? {
            IpcServerMsg::FileCatalog(items) if !items.is_empty() => {
                for item in &items {
                    item_path(&item.relative_path)?;
                }
                let size = items
                    .iter()
                    .try_fold(0u64, |sum, item| sum.checked_add(item.size?));
                return Ok(Inspection {
                    name: source.name(),
                    size,
                    collection: Some(collection),
                    items,
                });
            }
            IpcServerMsg::Error(error)
                if !explicit
                    && (error.code == "unsupported_collection"
                        || collection == Collection::Archive) => {}
            IpcServerMsg::Error(error) if error.code == "torrent_disabled" => {
                return Err(CliError::new(
                    "parseFailed",
                    "BitTorrent is disabled in Ghost Downloader RS settings.",
                ));
            }
            IpcServerMsg::Error(_) | IpcServerMsg::FileCatalog(_) => {
                return Err(CliError::new(
                    "parseFailed",
                    "Could not inspect the requested file collection.",
                ));
            }
            _ => return Err(protocol_error()),
        }
    }
    if explicit {
        return Err(CliError::usage(
            "File selection requires a ZIP, FTP, BitTorrent, or supported Web collection.",
        ));
    }
    let url = source.raw.clone();
    let request = if source.kind == Kind::Ftp {
        IpcClientMsg::ProbeFtp {
            url,
            ftp_login: transfer.ftp_login.clone(),
        }
    } else {
        IpcClientMsg::ProbeUrl {
            url,
            headers: transfer.headers.clone(),
        }
    };
    match client.request(request).await? {
        IpcServerMsg::ProbeResult(probe) => Ok(Inspection {
            name: probe.filename,
            size: probe.file_size,
            collection: None,
            items: Vec::new(),
        }),
        IpcServerMsg::Error(_) => Err(CliError::new(
            "parseFailed",
            "Could not inspect the transfer source.",
        )),
        _ => Err(protocol_error()),
    }
}

fn safe_leaf(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    !device
        && !name.is_empty()
        && !name.contains(['\\', ':'])
        && sanitize_windows_filename(name, "download") == name
}

fn safe_torrent_path(path: &Path) -> bool {
    let mut components = path.components();
    matches!(components.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        && components.next() == Some(Component::RootDir)
        && components.all(
            |part| matches!(part, Component::Normal(name) if name.to_str().is_some_and(safe_leaf)),
        )
}

fn item_path(path: &str) -> Result<PathBuf> {
    let valid = path.len() <= 4096 && path.split('/').all(safe_leaf);
    if !valid {
        return Err(CliError::new(
            "parseFailed",
            "The file collection contains an unsafe path.",
        ));
    }
    Ok(path.split('/').collect())
}

fn pick(transfer: &Transfer, count: usize) -> Result<Vec<usize>> {
    if let Some(indexes) = &transfer.select {
        if indexes.iter().any(|&index| index >= count) {
            return Err(CliError::usage(
                "A selected index does not exist in the file list.",
            ));
        }
        return Ok(indexes.clone());
    }
    if count > MAX_CREATED {
        return Err(CliError::usage("Use --select to choose up to 256 files."));
    }
    Ok((0..count).collect())
}

struct Job {
    spec: CreateTaskSpec,
    options: TransferOptions,
    name: String,
}

async fn jobs(
    client: &mut Client,
    source: Source,
    transfer: &Transfer,
    remaining: usize,
) -> Result<Vec<Job>> {
    if remaining == 0 {
        return Err(CliError::usage("Submit at most 256 tasks per invocation."));
    }
    let info = inspect(client, &source, transfer, false).await?;
    let make = |url, name: String, folder, options, headers| Job {
        spec: CreateTaskSpec {
            url,
            filename: Some(name.clone()),
            folder,
            headers,
            workers: None,
            draft_id: None,
            conflict_policy: Some(if transfer.overwrite {
                ConflictPolicy::Overwrite
            } else {
                ConflictPolicy::Rename
            }),
            auto_start: true,
        },
        options,
        name,
    };
    let name = |fallback: &str| {
        sanitize_windows_filename(transfer.name.as_deref().unwrap_or(fallback), "download")
    };
    if info.collection == Some(Collection::Torrent) {
        let files = if transfer.select.is_some() {
            pick(transfer, info.items.len())?
                .into_iter()
                .map(|index| (index + 1) as u32)
                .collect()
        } else {
            Vec::new()
        };
        let mut torrent = state(client).await?.config.torrent;
        torrent.files = files;
        let options = TransferOptions {
            torrent: Some(torrent),
            ..Default::default()
        };
        return Ok(vec![make(
            source.raw,
            name(&info.name),
            transfer.folder.clone(),
            options,
            BTreeMap::new(),
        )]);
    }
    let Some(collection) = info.collection else {
        let options = TransferOptions {
            ftp_login: transfer.ftp_login.clone(),
            ..Default::default()
        };
        return Ok(vec![make(
            source.raw,
            name(&info.name),
            transfer.folder.clone(),
            options,
            transfer.headers.clone(),
        )]);
    };
    let selected = pick(transfer, info.items.len())?;
    if selected.len() > remaining {
        return Err(CliError::usage("Create at most 256 tasks per invocation."));
    }
    if transfer.name.is_some() && selected.len() != 1 {
        return Err(CliError::usage(
            "--name requires a single output file for this collection.",
        ));
    }
    let mut base_folder = transfer.folder.clone();
    let mut output = Vec::with_capacity(selected.len());
    for index in selected {
        let item = &info.items[index];
        let path = item_path(&item.relative_path)?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        if parent.is_some() && base_folder.is_none() {
            base_folder = Some(state(client).await?.config.download_folder);
        }
        let folder = match (parent, &base_folder) {
            (Some(parent), Some(root)) => Some(root.join(parent)),
            _ => transfer.folder.clone(),
        };
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(protocol_error)?;
        let mut options = TransferOptions {
            sha256: item.sha256.clone(),
            ..Default::default()
        };
        let (url, headers) = if collection == Collection::Archive {
            options.zip_entry = Some(item.relative_path.clone());
            (source.raw.clone(), transfer.headers.clone())
        } else {
            let child = Source::parse(&item.url)?;
            if source.kind == Kind::Ftp {
                if child.kind != Kind::Ftp
                    || child.locator.scheme() != source.locator.scheme()
                    || child.locator.host() != source.locator.host()
                    || child.locator.port_or_known_default()
                        != source.locator.port_or_known_default()
                {
                    return Err(CliError::new(
                        "parseFailed",
                        "An FTP file belongs to a different origin.",
                    ));
                }
                options.ftp_login = transfer.ftp_login.clone();
            } else if child.kind != Kind::Web {
                return Err(CliError::new(
                    "parseFailed",
                    "A Web collection pointed to an unsupported file source.",
                ));
            }
            (child.raw, BTreeMap::new())
        };
        output.push(make(url, name(filename), folder, options, headers));
    }
    Ok(output)
}

async fn add(client: &mut Client, request: &Request) -> Result<Output> {
    let mut entries = Vec::new();
    let mut failed = false;
    let mut submitted = 0;
    for (input_index, raw) in request.operands.iter().enumerate() {
        let planned = match Source::parse(raw) {
            Ok(source) => jobs(client, source, &request.transfer, MAX_CREATED - submitted).await,
            Err(err) => Err(err),
        };
        let pending = match planned {
            Ok(pending) => pending,
            Err(err) if err.code == "usage" && request.operands.len() == 1 => return Err(err),
            Err(err) => {
                failed = true;
                entries.push(json!({ "inputIndex": input_index, "error": err.json() }));
                if err.code.starts_with("daemon_") || err.code == "protocol" {
                    break;
                }
                continue;
            }
        };
        for job in pending {
            submitted += 1;
            let reply = client
                .request(IpcClientMsg::CreateTransfer {
                    spec: job.spec,
                    options: job.options,
                })
                .await;
            match reply {
                Ok(IpcServerMsg::Created {
                    task_id,
                    drafted: false,
                    ..
                }) if valid_task_id(&task_id) => {
                    entries.push(
                        json!({ "inputIndex": input_index, "taskId": task_id, "name": job.name }),
                    );
                }
                Ok(IpcServerMsg::Error(error)) => {
                    let message = match error.code.as_str() {
                        "invalid_folder" => "The output directory could not be created.",
                        "file_exists" | "name_conflict" => {
                            "An output file with this name already exists."
                        }
                        _ => "Could not create the task.",
                    };
                    failed = true;
                    entries.push(json!({ "inputIndex": input_index, "error": CliError::new("addFailed", message).json() }));
                }
                reply => {
                    let error = reply.err().unwrap_or_else(protocol_error);
                    entries.push(json!({ "inputIndex": input_index, "error": error.json() }));
                    return Ok(Output::result(json!(entries), 1));
                }
            }
        }
    }
    Ok(Output::result(json!(entries), i32::from(failed)))
}
