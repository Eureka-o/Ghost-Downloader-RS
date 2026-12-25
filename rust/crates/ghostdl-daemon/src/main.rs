#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser_ws;
mod coordinator;
mod engine;
mod http;
mod ipc_server;
mod providers;
mod storage;
mod win32;

#[cfg(test)]
mod tests;

use coordinator::{CoordinatorOptions, run_daemon};
use ghostdl_core::IPC_PROTOCOL_VERSION;
use ghostdl_core::ipc::{
    ClientFrame, ClientRole, IpcClientMsg, UiRoute, default_ipc_pipe_name, encode_ipc_frame,
};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use win32::{SingleInstanceGuard, TrayHandle};

struct CliArgs {
    silent: bool,
    no_tray: bool,
    shutdown: bool,
    data_dir: Option<PathBuf>,
    pipe_name: Option<String>,
    urls: Vec<String>,
}

fn is_http_url(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn parse_cli_args() -> CliArgs {
    let mut args = std::env::args().skip(1);
    let mut silent = false;
    let mut no_tray = false;
    let mut shutdown = false;
    let mut data_dir = None;
    let mut pipe_name = None;
    let mut urls = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--silent" | "--tray" => silent = true,
            "--no-tray" => no_tray = true,
            "--shutdown" => shutdown = true,
            "--data-dir" => {
                if let Some(p) = args.next() {
                    data_dir = Some(PathBuf::from(p));
                }
            }
            "--pipe" => {
                if let Some(p) = args.next() {
                    pipe_name = Some(p);
                }
            }
            other if is_http_url(other) => urls.push(other.to_string()),
            _ => {}
        }
    }

    CliArgs {
        silent,
        no_tray,
        shutdown,
        data_dir,
        pipe_name,
        urls,
    }
}

fn build_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .thread_keep_alive(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("init tokio runtime failed: {e}"))
}

async fn read_one_frame(client: &mut tokio::net::windows::named_pipe::NamedPipeClient) -> bool {
    let mut len_buf = [0u8; 4];
    if client.read_exact(&mut len_buf).await.is_err() {
        return false;
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > ghostdl_core::MAX_IPC_FRAME_BYTES {
        return false;
    }
    let mut body = vec![0u8; len];
    client.read_exact(&mut body).await.is_ok()
}

async fn send_launcher_command(pipe_name: &str, command: IpcClientMsg) {
    for _ in 0..5 {
        let Ok(mut client) = ClientOptions::new().open(pipe_name) else {
            tokio::time::sleep(Duration::from_millis(120)).await;
            continue;
        };
        let hello = ClientFrame {
            version: IPC_PROTOCOL_VERSION,
            request_id: 1,
            command: IpcClientMsg::Hello {
                client_id: "launcher".to_string(),
                role: ClientRole::Launcher,
            },
        };
        let Ok(buf) = encode_ipc_frame(&hello) else {
            return;
        };
        if client.write_all(&buf).await.is_err() {
            return;
        }
        let _ = client.flush().await;
        if !read_one_frame(&mut client).await {
            return;
        }
        let req = ClientFrame {
            version: IPC_PROTOCOL_VERSION,
            request_id: 2,
            command,
        };
        if let Ok(buf) = encode_ipc_frame(&req) {
            if client.write_all(&buf).await.is_ok() {
                let _ = client.flush().await;
                let _ = read_one_frame(&mut client).await;
            }
        }
        return;
    }
}

fn main() {
    let cli = parse_cli_args();
    let isolated_mode = cli.data_dir.is_some() || cli.pipe_name.is_some();
    let pipe_name = cli.pipe_name.unwrap_or_else(default_ipc_pipe_name);
    let data_dir = cli.data_dir.unwrap_or_else(storage::Storage::default_data_dir);

    if cli.shutdown {
        if let Ok(rt) = build_runtime() {
            rt.block_on(send_launcher_command(&pipe_name, IpcClientMsg::ShutdownDaemon));
        }
        return;
    }

    let _instance_guard = if !isolated_mode {
        match SingleInstanceGuard::acquire() {
            Ok(Some(g)) => Some(g),
            Ok(None) => {
                if !cli.urls.is_empty() {
                    if let Ok(rt) = build_runtime() {
                        rt.block_on(send_launcher_command(
                            &pipe_name,
                            IpcClientMsg::OpenUrls { urls: cli.urls },
                        ));
                    }
                    return;
                }
                if cli.silent {
                    return;
                }
                if let Ok(rt) = build_runtime() {
                    rt.block_on(send_launcher_command(
                        &pipe_name,
                        IpcClientMsg::ShowOrFocusUi {
                            route: UiRoute::Main,
                        },
                    ));
                }
                return;
            }
            Err(_) => return,
        }
    } else {
        None
    };

    let startup_route = if !cli.silent && !cli.no_tray && cli.urls.is_empty() {
        Some(UiRoute::Main)
    } else {
        None
    };
    let startup_urls = cli.urls;
    let shutdown = CancellationToken::new();

    if cli.no_tray {
        let rt = match build_runtime() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };
        let opts = CoordinatorOptions {
            data_dir,
            pipe_name,
            enable_ui_launch: false,
            enable_autostart_sync: !isolated_mode,
            ws_port_override: None,
            startup_route,
            startup_urls,
            tray_rx: None,
            tray_handle: None,
            shutdown_token: shutdown,
        };
        if let Err(e) = rt.block_on(run_daemon(opts)) {
            eprintln!("daemon error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let (tray_tx, tray_rx) = mpsc::unbounded_channel();
    let tray_handle = TrayHandle::new();
    let daemon_tray_handle = tray_handle.clone();
    let daemon_shutdown = shutdown.clone();

    let bg = std::thread::spawn(move || {
        let Ok(rt) = build_runtime() else {
            daemon_tray_handle.request_close();
            return;
        };
        let opts = CoordinatorOptions {
            data_dir,
            pipe_name,
            enable_ui_launch: true,
            enable_autostart_sync: !isolated_mode,
            ws_port_override: None,
            startup_route,
            startup_urls,
            tray_rx: Some(tray_rx),
            tray_handle: Some(daemon_tray_handle.clone()),
            shutdown_token: daemon_shutdown,
        };
        let _ = rt.block_on(run_daemon(opts));
        daemon_tray_handle.request_close();
    });

    let _ = win32::run_tray_loop(tray_tx, tray_handle);
    shutdown.cancel();
    let _ = bg.join();
}
