use super::options::parse_add;
use super::{
    RpcAction, RpcAllAction, RpcCall, RpcFailure, RpcGroup, RpcReply, RpcRequest, RpcTask, task_gid,
};
use ghostdl_core::APP_VERSION;
use ghostdl_core::task::TaskStatus;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

const MAX_BATCH: usize = 8;
const MAX_STATUS_KEYS: usize = 32;
const MAX_PAGE: usize = 32;
const MAX_RESULT_BYTES: usize = 32 * 1024;
const BACKEND_TIMEOUT: Duration = Duration::from_secs(3);

const METHODS: &[&str] = &[
    "aria2.addUri",
    "aria2.getVersion",
    "aria2.getGlobalOption",
    "aria2.getGlobalStat",
    "aria2.getSessionInfo",
    "aria2.tellStatus",
    "aria2.tellActive",
    "aria2.tellWaiting",
    "aria2.tellStopped",
    "aria2.getFiles",
    "aria2.pause",
    "aria2.forcePause",
    "aria2.unpause",
    "aria2.remove",
    "aria2.forceRemove",
    "aria2.removeDownloadResult",
    "aria2.pauseAll",
    "aria2.forcePauseAll",
    "aria2.unpauseAll",
    "system.listMethods",
    "system.listNotifications",
    "system.multicall",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Error(i32, &'static str);

const PARSE_ERROR: Error = Error(-32700, "Parse error");
const INVALID_REQUEST: Error = Error(-32600, "Invalid Request");
const UNKNOWN_METHOD: Error = Error(-32601, "Method not found");
pub(super) const INVALID_PARAMS: Error = Error(-32602, "Invalid or unsupported parameters");
const INTERNAL: Error = Error(-32603, "Internal error");
const UNAUTHORIZED: Error = Error(1, "Unauthorized");
const UNKNOWN_TASK: Error = Error(1, "GID not found");
const INVALID_STATE: Error = Error(1, "Operation unavailable in the current task state");
const BUSY: Error = Error(-32000, "RPC service busy");
const DEADLINE: Error = Error(-32001, "Task service did not confirm the operation");
const RESPONSE_LIMIT: Error = Error(-32002, "Result exceeds RPC response limit");

impl Error {
    fn json(self) -> Value {
        json!({"code": self.0, "message": self.1})
    }

    fn response(self, id: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "error": self.json()})
    }
}

impl From<RpcFailure> for Error {
    fn from(failure: RpcFailure) -> Self {
        match failure {
            RpcFailure::UnknownTask => UNKNOWN_TASK,
            RpcFailure::InvalidState => INVALID_STATE,
            RpcFailure::InvalidInput => INVALID_PARAMS,
            RpcFailure::Busy => BUSY,
            RpcFailure::Internal => INTERNAL,
        }
    }
}

pub(super) struct Service {
    pub port: u16,
    token_digest: [u8; 32],
    session_id: String,
    commands: mpsc::Sender<RpcCall>,
}

impl Service {
    pub fn new(port: u16, secret: &str, commands: mpsc::Sender<RpcCall>) -> Self {
        static SESSION: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let sequence = SESSION.fetch_add(1, Ordering::Relaxed);
        Self {
            port,
            token_digest: Sha256::digest(secret.as_bytes()).into(),
            session_id: task_gid(&format!("{now}-{sequence}")),
            commands,
        }
    }

    fn matches_token(&self, candidate: &str) -> bool {
        if candidate.len() > 128 {
            return false;
        }
        let digest = Sha256::digest(candidate.as_bytes());
        digest
            .iter()
            .zip(self.token_digest)
            .fold(0, |different, (a, b)| different | (a ^ b))
            == 0
    }

    fn authenticated_params<'a>(&self, params: &'a [Value]) -> Result<&'a [Value], Error> {
        let Some((token, rest)) = params.split_first() else {
            return Err(UNAUTHORIZED);
        };
        let Some(secret) = token.as_str().and_then(|s| s.strip_prefix("token:")) else {
            return Err(UNAUTHORIZED);
        };
        if !self.matches_token(secret) {
            return Err(UNAUTHORIZED);
        }
        Ok(rest)
    }

    pub async fn handle(&self, bytes: &[u8]) -> Value {
        match serde_json::from_slice::<Value>(bytes) {
            Err(_) => PARSE_ERROR.response(Value::Null),
            Ok(Value::Array(calls)) => {
                if calls.is_empty() || calls.len() > MAX_BATCH {
                    return INVALID_REQUEST.response(Value::Null);
                }
                let mut replies = Vec::with_capacity(calls.len());
                for call in &calls {
                    replies.push(self.handle_call(call, false).await);
                }
                Value::Array(replies)
            }
            Ok(call) => self.handle_call(&call, true).await,
        }
    }

    async fn handle_call(&self, call: &Value, allow_multicall: bool) -> Value {
        let Some(id) = call.get("id").filter(|id| self.valid_id(id)).cloned() else {
            return INVALID_REQUEST.response(Value::Null);
        };
        if call.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return INVALID_REQUEST.response(id);
        }
        let Some(method) = call
            .get("method")
            .and_then(Value::as_str)
            .filter(|m| m.len() <= 64)
        else {
            return INVALID_REQUEST.response(id);
        };
        let params = match call.get("params") {
            Some(Value::Array(params)) => params.as_slice(),
            None => &[],
            _ => return INVALID_PARAMS.response(id),
        };
        let result = if allow_multicall && method == "system.multicall" {
            self.multicall(params).await
        } else {
            self.authenticated_call(method, params).await
        };
        match result {
            Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
            Err(error) => error.response(id),
        }
    }

    fn valid_id(&self, id: &Value) -> bool {
        if let Some(text) = id.as_str() {
            return text.len() <= 128
                && !self.matches_token(text.strip_prefix("token:").unwrap_or(text));
        }
        id.is_i64() || id.is_u64() || id.is_null()
    }

    async fn multicall(&self, params: &[Value]) -> Result<Value, Error> {
        // Native aria2 clients conventionally authenticate individual entries.
        let calls = match params {
            [Value::Array(calls)] => calls,
            _ => match self.authenticated_params(params)? {
                [Value::Array(calls)] => calls,
                _ => return Err(INVALID_PARAMS),
            },
        };
        if calls.is_empty() || calls.len() > MAX_BATCH {
            return Err(INVALID_PARAMS);
        }
        let mut replies = Vec::with_capacity(calls.len());
        for call in calls {
            let result = match (
                call.get("methodName").and_then(Value::as_str),
                call.get("params"),
            ) {
                (Some(method), Some(Value::Array(params))) if method.len() <= 64 => {
                    self.authenticated_call(method, params).await
                }
                _ => Err(INVALID_PARAMS),
            };
            replies.push(match result {
                Ok(value) => Value::Array(vec![value]),
                Err(error) => error.json(),
            });
        }
        Ok(Value::Array(replies))
    }

    async fn authenticated_call(&self, method: &str, params: &[Value]) -> Result<Value, Error> {
        let params = self.authenticated_params(params)?;
        let value = self.dispatch(method, params).await?;
        if serde_json::to_vec(&value).map_err(|_| INTERNAL)?.len() > MAX_RESULT_BYTES {
            return Err(RESPONSE_LIMIT);
        }
        Ok(value)
    }

    async fn dispatch(&self, method: &str, params: &[Value]) -> Result<Value, Error> {
        match method {
            "system.listMethods"
            | "system.listNotifications"
            | "aria2.getVersion"
            | "aria2.getSessionInfo" => {
                empty(params)?;
                Ok(match method {
                    "system.listMethods" => json!(METHODS),
                    "system.listNotifications" => json!([]),
                    "aria2.getVersion" => {
                        json!({"version": APP_VERSION, "enabledFeatures": ["HTTPS"]})
                    }
                    _ => json!({"sessionId": self.session_id}),
                })
            }
            "aria2.addUri" => match self.call(RpcRequest::Add(parse_add(params)?)).await? {
                RpcReply::Added(id) => Ok(json!(task_gid(&id))),
                _ => Err(INTERNAL),
            },
            "aria2.getGlobalOption" => {
                empty(params)?;
                match self.call(RpcRequest::GlobalOptions).await? {
                    RpcReply::GlobalOptions(options) => Ok(json!({
                        "dir": bounded_path(&options.dir),
                        "max-concurrent-downloads": options.max_concurrent_downloads.to_string(),
                        "max-overall-download-limit": options.max_overall_download_limit.unwrap_or(0).to_string(),
                    })),
                    _ => Err(INTERNAL),
                }
            }
            "aria2.getGlobalStat" => {
                empty(params)?;
                match self.call(RpcRequest::GlobalStat).await? {
                    RpcReply::GlobalStat(stat) => Ok(json!({
                        "downloadSpeed": stat.download_speed.to_string(),
                        "uploadSpeed": "0",
                        "numActive": stat.num_active.to_string(),
                        "numWaiting": stat.num_waiting.to_string(),
                        "numStopped": stat.num_stopped.to_string(),
                        "numStoppedTotal": stat.num_stopped.to_string(),
                    })),
                    _ => Err(INTERNAL),
                }
            }
            "aria2.tellStatus" | "aria2.getFiles" => self.task(method, params).await,
            "aria2.tellActive" | "aria2.tellWaiting" | "aria2.tellStopped" => {
                self.list(method, params).await
            }
            "aria2.pause"
            | "aria2.forcePause"
            | "aria2.unpause"
            | "aria2.remove"
            | "aria2.forceRemove"
            | "aria2.removeDownloadResult" => self.control(method, params).await,
            "aria2.pauseAll" | "aria2.forcePauseAll" | "aria2.unpauseAll" => {
                empty(params)?;
                let action = if method == "aria2.unpauseAll" {
                    RpcAllAction::Unpause
                } else {
                    RpcAllAction::Pause
                };
                match self.call(RpcRequest::ControlAll { action }).await? {
                    RpcReply::Ok => Ok(json!("OK")),
                    _ => Err(INTERNAL),
                }
            }
            _ => Err(UNKNOWN_METHOD),
        }
    }

    async fn task(&self, method: &str, params: &[Value]) -> Result<Value, Error> {
        let (id, keys) = match params {
            [id] => (gid(id)?, None),
            [id, keys] if method == "aria2.tellStatus" => (gid(id)?, status_keys(Some(keys))?),
            _ => return Err(INVALID_PARAMS),
        };
        match self.call(RpcRequest::Task { gid: id }).await? {
            RpcReply::Task(task) if method == "aria2.getFiles" => Ok(files(&task)),
            RpcReply::Task(task) => Ok(status(&task, keys)),
            _ => Err(INTERNAL),
        }
    }

    async fn list(&self, method: &str, params: &[Value]) -> Result<Value, Error> {
        let (group, offset, limit, keys) = if method == "aria2.tellActive" {
            let keys = match params {
                [] => None,
                [keys] => status_keys(Some(keys))?,
                _ => return Err(INVALID_PARAMS),
            };
            (RpcGroup::Active, 0, MAX_PAGE, keys)
        } else {
            let ([offset, limit], rest) = params.split_at_checked(2).ok_or(INVALID_PARAMS)? else {
                return Err(INVALID_PARAMS);
            };
            let offset = i32::try_from(offset.as_i64().ok_or(INVALID_PARAMS)?)
                .map_err(|_| INVALID_PARAMS)?;
            let limit = usize::try_from(limit.as_u64().ok_or(INVALID_PARAMS)?)
                .map_err(|_| INVALID_PARAMS)?;
            let keys = match rest {
                [] => None,
                [keys] => status_keys(Some(keys))?,
                _ => return Err(INVALID_PARAMS),
            };
            let group = if method == "aria2.tellWaiting" {
                RpcGroup::Waiting
            } else {
                RpcGroup::Stopped
            };
            (group, offset, limit.min(MAX_PAGE), keys)
        };
        if limit == 0 {
            return Ok(json!([]));
        }
        match self
            .call(RpcRequest::List {
                group,
                offset,
                limit,
            })
            .await?
        {
            RpcReply::List(tasks) => Ok(Value::Array(
                tasks
                    .iter()
                    .take(limit)
                    .map(|task| status(task, keys))
                    .collect(),
            )),
            _ => Err(INTERNAL),
        }
    }

    async fn control(&self, method: &str, params: &[Value]) -> Result<Value, Error> {
        let [id] = params else {
            return Err(INVALID_PARAMS);
        };
        let gid = gid(id)?;
        let action = match method {
            "aria2.pause" | "aria2.forcePause" => RpcAction::Pause,
            "aria2.unpause" => RpcAction::Unpause,
            "aria2.removeDownloadResult" => RpcAction::RemoveResult,
            _ => RpcAction::Remove,
        };
        match self
            .call(RpcRequest::Control {
                gid: gid.clone(),
                action,
            })
            .await?
        {
            RpcReply::Ok if action == RpcAction::RemoveResult => Ok(json!("OK")),
            RpcReply::Ok => Ok(json!(gid)),
            _ => Err(INTERNAL),
        }
    }

    async fn call(&self, request: RpcRequest) -> Result<RpcReply, Error> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .try_send(RpcCall { request, reply })
            .map_err(|_| BUSY)?;
        timeout(BACKEND_TIMEOUT, receiver)
            .await
            .map_err(|_| DEADLINE)?
            .map_err(|_| BUSY)?
            .map_err(Into::into)
    }
}

fn empty(params: &[Value]) -> Result<(), Error> {
    if params.is_empty() {
        Ok(())
    } else {
        Err(INVALID_PARAMS)
    }
}

fn gid(value: &Value) -> Result<String, Error> {
    let text = value.as_str().ok_or(INVALID_PARAMS)?;
    if text.len() != 16 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(INVALID_PARAMS);
    }
    Ok(text.to_ascii_lowercase())
}

fn status_keys(keys: Option<&Value>) -> Result<Option<&[Value]>, Error> {
    let Some(keys) = keys else { return Ok(None) };
    let list = keys.as_array().ok_or(INVALID_PARAMS)?;
    if list.len() > MAX_STATUS_KEYS
        || !list
            .iter()
            .all(|k| k.as_str().is_some_and(|s| s.len() <= 64))
    {
        return Err(INVALID_PARAMS);
    }
    Ok((!list.is_empty()).then_some(list.as_slice()))
}

fn files(task: &RpcTask) -> Value {
    json!([{
        "index": "1",
        "path": bounded_path(&task.path),
        "length": task.total_length.to_string(),
        "completedLength": task.completed_length.to_string(),
        "selected": "true",
        "uris": [],
    }])
}

fn bounded_path(path: &Path) -> String {
    let display = path.to_string_lossy();
    if display.len() <= 4096 {
        display.into_owned()
    } else {
        String::new()
    }
}

fn status(task: &RpcTask, keys: Option<&[Value]>) -> Value {
    let state = match task.status {
        TaskStatus::Waiting => "waiting",
        TaskStatus::Paused => "paused",
        TaskStatus::Completed => "complete",
        TaskStatus::Failed => "error",
        _ => "active",
    };
    let mut result = serde_json::Map::new();
    let dir = task.path.parent().map(bounded_path).unwrap_or_default();
    let fields = [
        ("gid", json!(task_gid(&task.id))),
        ("status", json!(state)),
        ("totalLength", json!(task.total_length.to_string())),
        ("completedLength", json!(task.completed_length.to_string())),
        ("downloadSpeed", json!(task.download_speed.to_string())),
        ("uploadLength", json!("0")),
        ("uploadSpeed", json!("0")),
        ("connections", json!(task.connections.to_string())),
        ("dir", json!(dir)),
        ("files", files(task)),
        ("errorCode", json!(if state == "error" { "1" } else { "0" })),
    ];
    for (key, value) in fields {
        if keys.is_none_or(|keys| keys.iter().any(|item| item.as_str() == Some(key))) {
            result.insert(key.into(), value);
        }
    }
    Value::Object(result)
}
