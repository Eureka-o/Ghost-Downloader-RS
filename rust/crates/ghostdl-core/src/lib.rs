pub mod browser;
pub mod config;
pub mod filename;
pub mod format;
pub mod ipc;
pub mod segment;
pub mod task;

pub const APP_NAME: &str = "Ghost-Downloader-RS";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const IPC_PROTOCOL_VERSION: u16 = 2;
pub const BROWSER_PROTOCOL_VERSION: u16 = 2;
pub const BROWSER_CANDIDATE_PORTS: [u16; 5] = [14370, 24370, 34370, 44370, 38370];
pub const MAX_WS_MESSAGE_BYTES: usize = 1_048_576;
pub const MAX_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
