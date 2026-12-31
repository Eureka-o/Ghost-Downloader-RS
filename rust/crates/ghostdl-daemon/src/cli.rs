// SPDX-License-Identifier: GPL-3.0-only

mod client;
mod commands;
mod mcp;
mod parse;

use ghostdl_core::ipc::IpcClientMsg;
use serde_json::{Value, json};
use std::io::{self, Write};

struct CliError {
    code: &'static str,
    message: &'static str,
}

type Result<T> = std::result::Result<T, CliError>;

impl CliError {
    const fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }

    const fn usage(message: &'static str) -> Self {
        Self::new("usage", message)
    }

    fn json(&self) -> Value {
        json!({ "code": self.code, "message": self.message })
    }
}

struct Output {
    bytes: Vec<u8>,
    code: i32,
}

impl Output {
    fn result(data: Value, code: i32) -> Self {
        Self::line(json!({ "result": data }).to_string(), code)
    }

    fn error(err: CliError) -> Self {
        let code = if err.code == "usage" { 2 } else { 1 };
        Self::line(json!({ "error": err.json() }).to_string(), code)
    }

    fn line(text: String, code: i32) -> Self {
        let mut bytes = text.into_bytes();
        bytes.push(b'\n');
        Self { bytes, code }
    }
}

/// Call before any GUI initialization or launcher argument parsing.
/// A non-command invocation is left to the existing launcher.
pub fn dispatch(args: &[String]) -> Option<i32> {
    if args == ["mcp"] {
        attach_parent_if_needed();
        return Some(mcp::run());
    }
    let output = run_once(args)?;
    attach_parent_if_needed();
    let mut stdout = io::stdout().lock();
    if stdout
        .write_all(&output.bytes)
        .and_then(|()| stdout.flush())
        .is_err()
    {
        return Some(1);
    }
    Some(output.code)
}

fn run_once(args: &[String]) -> Option<Output> {
    let parsed = parse::parse(args)?.and_then(|invocation| match invocation {
        parse::Invocation::Request(mut request) => {
            commands::validate_request(&request)?;
            request.read_login()?;
            Ok(parse::Invocation::Request(request))
        }
        text => Ok(text),
    });
    Some(match parsed {
        Ok(parse::Invocation::Text(text)) => Output::line(text, 0),
        Ok(parse::Invocation::Request(request)) => {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| CliError::new("runtime", "Could not initialize the CLI."))
                .and_then(|runtime| {
                    runtime.block_on(async {
                        let no_start = request.endpoint.no_start || request.verb.is_agent_control();
                        let mut client = match client::Client::connect(&request.endpoint, no_start).await {
                            Ok(client) => client,
                            Err(err) if request.verb.is_agent_control() && err.code == "daemon_unavailable" => {
                                return Ok(commands::status_output(&request.endpoint, None, false));
                            }
                            Err(err) => return Err(err),
                        };
                        if request.verb.is_agent_control() {
                            return commands::agent_control(&mut client, &request).await;
                        }
                        let exit_on_idle = request.endpoint.exit_on_idle;
                        let result = commands::execute(&mut client, request).await;
                        if exit_on_idle {
                            let _ = client.request(IpcClientMsg::ReleaseIdle).await;
                        }
                        result
                    })
                });
            result.unwrap_or_else(Output::error)
        }
        Err(err) => Output::error(err),
    })
}

fn attach_parent_if_needed() {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};

    // These stable kernel32 entry points keep the console feature out of the
    // daemon's dependency graph. Do not replace inherited file/pipe stdout.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(kind: u32) -> *mut c_void;
        fn AttachConsole(process_id: u32) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

    unsafe {
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        if stdout.is_null()
            || stdout == INVALID_HANDLE_VALUE
            || GetFileType(stdout) == FILE_TYPE_UNKNOWN
        {
            // AttachConsole connects to an existing console. It never creates a window.
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}
