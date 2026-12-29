#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod associations;
mod agent;
mod clipboard;
mod browser_ws;
mod catalog;
mod cli;
mod ftp_pack;
mod ftp_engine;
mod zip_pack;
mod media_pack;
mod ed2k_pack;
mod torrent_pack;
mod runtimes;
mod tool_manager;
mod network_rules;
mod notifications;
mod aria_rpc;
mod after_queue;
mod coordinator;
mod engine;
mod http;
mod ipc_server;
mod link_packs;
mod providers;
mod portable;
static RESTART_REQUESTED:std::sync::atomic::AtomicBool=std::sync::atomic::AtomicBool::new(false);
mod outputs;
mod scheduler;
mod storage;
mod tray_menu;
mod updates;
mod upgrade;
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
    auto_exit_override: Option<bool>,
    idle_exit_secs: Option<u64>,
    data_dir: Option<PathBuf>,
    pipe_name: Option<String>,
    urls: Vec<String>,
}

fn is_download_url(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    ["http://","https://","ftp://","ftps://","thunder://","flashget://","qqdl://","arxiv:","ed2k://","magnet:?"].iter().any(|scheme| lower.starts_with(scheme)) || lower.ends_with(".torrent") && torrent_pack::accepts(&lower)
}

fn parse_cli_args(arguments: Vec<String>) -> Option<CliArgs> {
    // A handler registered as "exe" "%1" receives exactly one URI. Never
    // interpret extra arguments in a browser invocation as daemon switches.
    const SCHEME: &str = "ghostdownloader:";
    if let Some(uri) = arguments.iter().find(|arg| {
        arg.get(..SCHEME.len()).is_some_and(|s| s.eq_ignore_ascii_case(SCHEME))
    }) {
        if arguments.len() != 1 {
            return None;
        }
        let route = uri.strip_suffix('/').unwrap_or(uri);
        let silent = route.eq_ignore_ascii_case("ghostdownloader://wake");
        if !silent && !route.eq_ignore_ascii_case("ghostdownloader://launch") {
            return None;
        }
        return Some(CliArgs {
            silent, no_tray: false, shutdown: false,
            auto_exit_override: None, idle_exit_secs: None,
            data_dir: None, pipe_name: None, urls: Vec::new(),
        });
    }
    let mut args = arguments.into_iter();
    let mut silent = false;
    let mut no_tray = false;
    let mut shutdown = false;
    let mut auto_exit_override = None;
    let mut idle_exit_secs = None;
    let mut data_dir = None;
    let mut pipe_name = None;
    let mut urls = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--silent" | "--tray" => silent = true,
            "--no-tray" => no_tray = true,
            "--shutdown" => shutdown = true,
            "--auto-exit" => auto_exit_override = Some(true),
            "--no-auto-exit" => auto_exit_override = Some(false),
            "--idle-exit-secs" => {
                if let Some(secs) = args.next().and_then(|v| v.parse::<u64>().ok()) {
                    idle_exit_secs = Some(secs.clamp(1, 3600));
                }
            }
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
            other if is_download_url(other) => urls.push(other.to_string()),
            _ => {}
        }
    }

    Some(CliArgs {
        silent,
        no_tray,
        shutdown,
        auto_exit_override,
        idle_exit_secs,
        data_dir,
        pipe_name,
        urls,
    })
}

#[cfg(test)]
mod launcher_tests {
    use super::*;

    #[test]
    fn extension_wake_is_silent_and_launch_opens_the_window() {
        for uri in ["ghostdownloader://wake", "GHOSTDOWNLOADER://WAKE/"] {
            let cli = parse_cli_args(vec![uri.into()]).unwrap();
            assert!(cli.silent && !cli.shutdown && cli.urls.is_empty());
        }
        let launch = parse_cli_args(vec!["ghostdownloader://launch/".into()]).unwrap();
        assert!(!launch.silent && !launch.shutdown && launch.urls.is_empty());
        assert!(parse_cli_args(vec!["ghostdownloader://other".into()]).is_none());
        assert!(parse_cli_args(vec!["ghostdownloader://wake?open=x".into()]).is_none());
        assert!(parse_cli_args(vec!["ghostdownloader://wake".into(), "--shutdown".into()]).is_none());
        assert!(parse_cli_args(vec!["ghostdownloader://wake".into(), "--auto-exit".into()]).is_none());
        let manual = parse_cli_args(vec!["--silent".into(), "https://example.invalid/a".into()]).unwrap();
        assert!(manual.silent && manual.urls.len() == 1);
        let auto = parse_cli_args(vec![
            "--silent".into(), "--no-tray".into(), "--auto-exit".into(), "--idle-exit-secs".into(), "5".into(),
        ]).unwrap();
        assert!(auto.silent && auto.no_tray && auto.auto_exit_override == Some(true) && auto.idle_exit_secs == Some(5));
        let no_auto = parse_cli_args(vec!["--no-auto-exit".into(), "--idle-exit-secs".into(), "0".into()]).unwrap();
        assert_eq!(no_auto.auto_exit_override, Some(false));
        assert_eq!(no_auto.idle_exit_secs, Some(1));
    }
}

fn build_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        // Mio allocates and clears a Windows completion buffer sized for this batch.
        // A full batch leaves further completions queued for the next poll.
        .max_io_events_per_tick(256)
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
    use associations::AssociationInvocation;
    let raw=std::env::args_os().skip(1).collect::<Vec<_>>();
    let agent_mode = raw.len() == 1 && raw[0] == "--agent-daemon";
    let associated=associations::parse_invocation(&raw);
    let cli=match &associated{
        Some(Err(_))=>return,
        Some(Ok(source))=>{
            let urls=if let AssociationInvocation::Open(source)=source{vec![source.as_str().to_string()]}else{Vec::new()};
            CliArgs{silent:!matches!(source,AssociationInvocation::Launch),no_tray:false,shutdown:false,auto_exit_override:None,idle_exit_secs:None,data_dir:None,pipe_name:None,urls}
        }
        None=>{
            let Ok(args)=raw.into_iter().map(|s|s.into_string()).collect::<Result<Vec<_>,_>>() else{return};
            if let Some(code)=cli::dispatch(&args){std::process::exit(code);}
            let Some(args)=parse_cli_args(args)else{return};
            args
        }
    };
    let isolated_mode = cli.data_dir.is_some() || cli.pipe_name.is_some();
    let auto_exit_override = if agent_mode {
        Some(true)
    } else {
        cli.auto_exit_override.or(isolated_mode.then_some(false))
    };
    let idle_exit_delay = Duration::from_secs(if agent_mode { 60 } else { cli.idle_exit_secs.unwrap_or(15) });
    let (pipe_name, data_dir) = if agent_mode {
        (ghostdl_core::ipc::agent_ipc_pipe_name(), storage::Storage::default_data_dir().join("Agent"))
    } else {
        (cli.pipe_name.unwrap_or_else(default_ipc_pipe_name),
         cli.data_dir.unwrap_or_else(storage::Storage::default_data_dir))
    };

    if cli.shutdown {
        if let Ok(rt) = build_runtime() {
            rt.block_on(send_launcher_command(&pipe_name, IpcClientMsg::ShutdownDaemon));
        }
        return;
    }

    let _instance_guard = if !isolated_mode {
        match SingleInstanceGuard::acquire(agent_mode) {
            Ok(Some(g)) => Some(g),
            Ok(None) if agent_mode => return,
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

    let startup_route = if !agent_mode && !cli.silent && !cli.no_tray && cli.urls.is_empty() {
        Some(UiRoute::Main)
    } else {
        None
    };
    let startup_urls = cli.urls;
    // The receiving coordinator validates local sources again before creating a draft.
    drop(associated);
    let shutdown = CancellationToken::new();

    if cli.no_tray || agent_mode {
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
            enable_ui_launch: !isolated_mode && !agent_mode,
            enable_autostart_sync: !isolated_mode && !agent_mode,
            agent_mode,
            auto_exit_override,
            idle_exit_delay,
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
            agent_mode: false,
            auto_exit_override,
            idle_exit_delay,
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
    let normal_exit = bg.join().is_ok();
    drop(_instance_guard);
    if normal_exit && !isolated_mode && RESTART_REQUESTED.load(std::sync::atomic::Ordering::Acquire)
        && let Ok(exe)=std::env::current_exe(){
        let _=std::process::Command::new(exe).spawn();
    }
}
