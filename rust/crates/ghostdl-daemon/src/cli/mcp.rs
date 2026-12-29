// SPDX-License-Identifier: GPL-3.0-only

use serde_json::{Map, Value, json};
use std::io::{self, BufRead, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use url::Url;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForMultipleObjects};

#[path = "../mcp_exit_event.rs"]
mod mcp_exit_event;

const MAX_LINE: usize = 64 * 1024;
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const TOOLS: [(&str, &str, &str, &[&str]); 6] = [
    (
        "ghost_add",
        "add",
        "Submit one HTTP(S) download. Existing files are kept. Save the returned taskId. For mainland China mirrors, use no_proxy=true.",
        &["url", "folder", "name", "no_proxy", "instance", "keepalive"],
    ),
    (
        "ghost_probe",
        "probe",
        "Inspect one HTTP(S) URL using an already running Agent. For mainland China mirrors, use no_proxy=true.",
        &["url", "no_proxy", "instance"],
    ),
    (
        "ghost_wait",
        "wait",
        "Wait up to timeout seconds (default 20). After a timeout, wait again with the same task_id and instance. Never submit the download again. On the final wait you can use keepalive=exit.",
        &["task_id", "timeout", "instance", "keepalive"],
    ),
    (
        "ghost_task",
        "task",
        "Read an existing task by ID.",
        &["task_id", "instance"],
    ),
    (
        "ghost_agent_status",
        "agent-status",
        "Read Agent status without starting the backend.",
        &["instance"],
    ),
    (
        "ghost_agent_release",
        "agent-release",
        "Release this client's Agent hold without starting the backend or stopping active tasks.",
        &["instance"],
    ),
];

fn required(key: &str) -> bool {
    matches!(key, "url" | "folder" | "task_id")
}

fn tools_list() -> Value {
    let tools: Vec<_> = TOOLS.iter().map(|(name, _, description, fields)| {
        let properties: Map<_, _> = fields.iter().map(|&key| {
            let schema = match key {
                "no_proxy" => json!({"type": "boolean", "default": false}),
                "timeout" => json!({"type": "integer", "minimum": 1, "maximum": 604800, "default": 20}),
                "keepalive" => json!({"oneOf": [
                    {"enum": ["auto", "session", "exit"]},
                    {"type": "integer", "minimum": 1, "maximum": 3600},
                    {"type": "string", "pattern": "^[0-9]{1,4}$"}
                ]}),
                "folder" => json!({"type": "string", "description": "Absolute destination folder."}),
                "instance" => json!({"type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9_-]{0,31}$"}),
                _ => json!({"type": "string", "minLength": 1}),
            };
            (key.to_owned(), schema)
        }).collect();
        json!({"name": name, "description": description, "inputSchema": {
            "type": "object", "properties": properties, "additionalProperties": false,
            "required": fields.iter().filter(|key| required(key)).collect::<Vec<_>>()
        }})
    }).collect();
    json!({"tools": tools})
}

fn valid_url(raw: &str) -> bool {
    let Some(rest) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty()
        && !authority.contains('@')
        && !raw.contains('\\')
        && !raw.chars().any(|c| c.is_control() || c.is_whitespace())
        && Url::parse(raw).is_ok_and(|url| {
            url.host().is_some() && !url.path().to_ascii_lowercase().ends_with(".torrent")
        })
}

fn keepalive(value: &Value) -> Option<String> {
    if let Some(policy @ ("auto" | "session" | "exit")) = value.as_str() {
        return Some(policy.to_owned());
    }
    let seconds = value.as_u64().or_else(|| {
        let raw = value.as_str()?;
        (raw.len() <= 4 && raw.bytes().all(|c| c.is_ascii_digit()))
            .then(|| raw.parse().ok())
            .flatten()
    })?;
    (1..=3600).contains(&seconds).then(|| seconds.to_string())
}

fn build_args(
    verb: &str,
    fields: &[&str],
    arguments: &Map<String, Value>,
) -> Result<Vec<String>, String> {
    if let Some(key) = arguments.keys().find(|key| !fields.contains(&key.as_str())) {
        return Err(format!("Unknown argument: {key}"));
    }
    let mut args = vec![verb.to_owned()];
    let mut operand = None;
    for &key in fields {
        let invalid = || format!("Missing or invalid argument: {key}");
        let Some(value) = arguments.get(key) else {
            if required(key) {
                return Err(invalid());
            }
            continue;
        };
        let string = || {
            value
                .as_str()
                .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                .ok_or_else(invalid)
        };
        match key {
            "url" => {
                let raw = string()?;
                if !valid_url(raw) {
                    return Err(invalid());
                }
                operand = Some(raw);
            }
            "task_id" => operand = Some(string()?),
            "folder" => {
                let folder = string()?;
                if !Path::new(folder).is_absolute() {
                    return Err(invalid());
                }
                args.push(format!("--folder={folder}"));
            }
            "name" => {
                let name = string()?.trim();
                if matches!(name, "." | "..") || name.contains(['/', '\\', ':']) {
                    return Err(invalid());
                }
                args.push(format!("--name={name}"));
            }
            "instance" => {
                let instance = crate::agent::instance_name(string()?).ok_or_else(invalid)?;
                args.push(format!("--instance={instance}"));
            }
            "no_proxy" => {
                if value.as_bool().ok_or_else(invalid)? {
                    args.push("--no-proxy".into());
                }
            }
            "timeout" => {
                let seconds = value
                    .as_u64()
                    .filter(|s| (1..=604_800).contains(s))
                    .ok_or_else(invalid)?;
                args.push(format!("--timeout={seconds}"));
            }
            "keepalive" => {
                let policy = keepalive(value).ok_or_else(invalid)?;
                args.push(format!("--agent-keepalive={policy}"));
            }
            _ => unreachable!(),
        }
    }
    if verb == "add" {
        args.push("--conflict=keep".into());
        if !arguments.contains_key("keepalive") {
            args.push("--agent-keepalive=auto".into());
        }
    } else {
        args.push("--no-start".into());
    }
    if verb == "wait" && !arguments.contains_key("timeout") {
        args.push("--timeout=20".into());
    }
    if let Some(operand) = operand {
        args.extend(["--".to_owned(), operand.to_owned()]);
    }
    Ok(args)
}

fn tool_result(payload: Value, is_error: bool, structured: bool) -> Value {
    let mut result = json!({
        "content": [{"type": "text", "text": payload.to_string()}],
        "isError": is_error
    });
    if structured {
        result["structuredContent"] = payload;
    }
    result
}

fn tool_error(code: &str, message: &str, structured: bool) -> Value {
    tool_result(
        json!({"error": {"code": code, "message": message}}),
        true,
        structured,
    )
}

fn call_tool(params: &Value, structured: bool) -> Result<Value, &'static str> {
    let invalid = "Invalid tool call parameters";
    let name = params.get("name").and_then(Value::as_str).ok_or(invalid)?;
    let empty = Map::new();
    let arguments = match params.get("arguments") {
        None => &empty,
        Some(value) => value.as_object().ok_or(invalid)?,
    };
    let Some((_, verb, _, fields)) = TOOLS.iter().find(|tool| tool.0 == name) else {
        return Err("Unknown tool");
    };
    let args = match build_args(verb, fields, arguments) {
        Ok(args) => args,
        Err(message) => return Ok(tool_error("usage", &message, structured)),
    };
    if let Some(output) = super::run_once(&args, true) {
        if let Ok(payload) = serde_json::from_slice::<Value>(&output.bytes) {
            if payload.is_object() {
                let is_error = output.code != 0 || payload.get("error").is_some();
                return Ok(tool_result(payload, is_error, structured));
            }
        }
    }
    Ok(tool_error(
        "cliOutput",
        "The CLI returned no JSON result.",
        structured,
    ))
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn respond(line: &[u8], version: &mut Option<&'static str>) -> Option<Value> {
    let Ok(request) = serde_json::from_slice::<Value>(line) else {
        return Some(rpc_error(Value::Null, -32700, "Parse error"));
    };
    let id = request.get("id");
    let method = request.get("method").and_then(Value::as_str);
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !(id.is_null() || id.is_string() || id.is_number()))
    {
        return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
    }
    let id = id?.clone();
    let params = &request["params"];
    let result = match method? {
        "initialize" => {
            let Some(requested) = params.get("protocolVersion").and_then(Value::as_str) else {
                return Some(rpc_error(id, -32602, "Invalid initialize parameters"));
            };
            let negotiated = VERSIONS
                .iter()
                .copied()
                .find(|v| *v == requested)
                .unwrap_or(VERSIONS[0]);
            *version = Some(negotiated);
            json!({
                "protocolVersion": negotiated,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "ghostdl", "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" | "tools/call" if version.is_none() => {
            return Some(rpc_error(id, -32002, "Server not initialized"));
        }
        "tools/list" => tools_list(),
        "tools/call" => match call_tool(
            params,
            *version != Some("2024-11-05") && *version != Some("2025-03-26"),
        ) {
            Ok(result) => result,
            Err(message) => return Some(rpc_error(id, -32602, message)),
        },
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

pub(super) fn run() -> i32 {
    let name = mcp_exit_event::name(std::process::id());
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if event.is_null() {
        return run_stdio();
    }
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    // A preexisting object may have been created and signaled by another process.
    if already_exists {
        drop(event);
        return run_stdio();
    }
    let Ok(stdio) = std::thread::Builder::new().spawn(run_stdio) else {
        drop(event);
        return run_stdio();
    };
    // The stdio worker can block even while the client is idle. Main can exit
    // independently, and the separate agent handles queue persistence.
    let handles = [stdio.as_raw_handle(), event.as_raw_handle()];
    match unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE) } {
        WAIT_OBJECT_0 => stdio.join().unwrap_or(1),
        result if result == WAIT_OBJECT_0 + 1 => 0,
        _ => 1,
    }
}

fn run_stdio() -> i32 {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    let mut oversized = false;
    let mut version = None;
    loop {
        let Ok(chunk) = input.fill_buf() else {
            return 1;
        };
        let eof = chunk.is_empty();
        let newline = chunk.iter().position(|&b| b == b'\n');
        let len = newline.unwrap_or(chunk.len());
        oversized |= line.len() + len > MAX_LINE;
        if !oversized {
            line.extend_from_slice(&chunk[..len]);
        }
        input.consume(len + usize::from(newline.is_some()));
        if eof || newline.is_some() {
            let response = if oversized {
                Some(rpc_error(Value::Null, -32700, "Message exceeds 64 KiB"))
            } else if line.iter().all(u8::is_ascii_whitespace) {
                None
            } else {
                respond(&line, &mut version)
            };
            if let Some(response) = response {
                if serde_json::to_writer(&mut output, &response).is_err()
                    || output
                        .write_all(b"\n")
                        .and_then(|()| output.flush())
                        .is_err()
                {
                    return 1;
                }
            }
            if eof {
                return 0;
            }
            line.clear();
            oversized = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_with_default_timeout_and_literal_operand() {
        let args = json!({"task_id": "--help", "keepalive": "exit"});
        assert_eq!(
            build_args("wait", TOOLS[2].3, args.as_object().unwrap()).unwrap(),
            [
                "wait",
                "--agent-keepalive=exit",
                "--no-start",
                "--timeout=20",
                "--",
                "--help"
            ]
        );
    }

    #[test]
    fn validates_url_and_rejects_unknown_arguments() {
        assert!(valid_url("https://example.org/file"));
        for url in [
            "ftp://example.org/file",
            "https://",
            "https://user@example.org/file",
        ] {
            assert!(!valid_url(url));
        }
        let args = json!({"url": "https://example.org/file", "header": "X-Test: 1"});
        assert!(build_args("probe", TOOLS[1].3, args.as_object().unwrap()).is_err());
    }

    #[test]
    fn negotiates_versions_and_ignores_notifications() {
        let mut version = None;
        assert!(
            respond(
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                &mut version
            )
            .is_none()
        );
        for (requested, expected) in [("2025-03-26", "2025-03-26"), ("unknown", VERSIONS[0])] {
            let request = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": requested}});
            let response = respond(&serde_json::to_vec(&request).unwrap(), &mut version).unwrap();
            assert_eq!(response["result"]["protocolVersion"], expected);
        }
    }
}
