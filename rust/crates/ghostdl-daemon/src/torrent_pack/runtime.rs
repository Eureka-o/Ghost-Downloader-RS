use ghostdl_core::task::{TaskError, TorrentOptions};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

use super::{error, metadata, stage};

pub(super) fn executable(data_dir: &Path) -> Result<PathBuf, TaskError> {
    let fallback = crate::storage::Storage::default_data_dir();
    for root in [data_dir, fallback.as_path()] {
        if !root.is_absolute() {
            continue;
        }
        let tools = root.join("tools");
        let exe = tools.join("aria2c.exe");
        if stage::plain_directory(&tools).is_ok() && stage::plain_file(&exe).is_ok() {
            return Ok(exe);
        }
    }
    Err(error(
        "torrent_runtime_missing",
        "请在 Ghost Downloader RS 数据目录的 tools 子目录中提供 aria2c.exe",
        false,
    ))
}

pub(super) struct Aria {
    child: Child,
    _job: Job,
    client: reqwest::Client,
    endpoint: String,
    secret: String,
}

impl Aria {
    pub(super) async fn start(
        exe: &Path,
        directory: &Path,
        options: &TorrentOptions,
        cancel: &CancellationToken,
    ) -> Result<Self, TaskError> {
        let rpc_listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| runtime_error())?;
        let rpc_port = rpc_listener
            .local_addr()
            .map_err(|_| runtime_error())?
            .port();
        let peer_port = match options.listen_port {
            Some(port) if port >= 1024 && port != rpc_port => port,
            Some(_) => {
                return Err(error(
                    "torrent_port",
                    "BT 监听端口无效或与本地 RPC 冲突",
                    false,
                ));
            }
            None => {
                let peer_listener =
                    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| runtime_error())?;
                peer_listener
                    .local_addr()
                    .map_err(|_| runtime_error())?
                    .port()
            }
        };
        drop(rpc_listener);

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| runtime_error())?;
        let secret = crate::win32::generate_url_safe_token(32);
        if secret.len() < 32
            || !secret
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        {
            return Err(runtime_error());
        }
        let mut job = Job::new()?;
        let config_name = format!("rpc-{}.conf", crate::win32::generate_url_safe_token(12));
        let config = directory.join(config_name);
        let config = StartConfig::new(config, &secret)?;
        let mut cmd = Command::new(exe);
        cmd.current_dir(directory)
            .env_clear()
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(windows) = windows_directory() {
            cmd.env("SystemRoot", windows);
        }
        cmd.arg(format!("--conf-path={}", config.0.display()))
            .args([
                "--enable-rpc=true",
                "--rpc-listen-all=false",
                "--rpc-allow-origin-all=false",
                "--rpc-save-upload-metadata=false",
                "--rpc-max-request-size=6M",
                "--max-concurrent-downloads=1",
                "--continue=true",
                "--allow-overwrite=false",
                "--auto-file-renaming=false",
                "--auto-save-interval=2",
                "--file-allocation=none",
                "--check-integrity=true",
                "--bt-enable-lpd=false",
                "--enable-dht6=false",
                "--bt-enable-peer-exchange=false",
                "--bt-detach-seed-only=false",
                "--bt-remove-unselected-file=false",
                "--bt-hash-check-seed=true",
                "--bt-seed-unverified=false",
                "--seed-time=0",
                "--follow-torrent=false",
                "--follow-metalink=false",
                "--enable-color=false",
                "--summary-interval=0",
                "--check-certificate=true",
            ])
            .arg(format!("--enable-dht={}", options.dht))
            .arg(format!("--rpc-listen-port={rpc_port}"))
            .arg(format!("--listen-port={peer_port}"))
            .arg(format!("--dht-listen-port={peer_port}"))
            .arg(format!(
                "--dht-file-path={}",
                directory.join("dht-v4.dat").display()
            ))
            .arg(format!(
                "--dht-file-path6={}",
                directory.join("dht-v6.dat").display()
            ))
            .arg(format!("--stop-with-process={}", std::process::id()));
        let mut child = cmd.spawn().map_err(|_| runtime_error())?;
        if let Err(err) = job.attach(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        let mut aria = Self {
            child,
            _job: job,
            client,
            secret,
            endpoint: format!("http://127.0.0.1:{rpc_port}/jsonrpc"),
        };
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            if aria
                .child
                .try_wait()
                .map_err(|_| runtime_error())?
                .is_some()
            {
                return Err(runtime_error());
            }
            if let Ok(version) = aria.rpc("aria2.getVersion", Vec::new()).await {
                let supports_bt = version
                    .get("enabledFeatures")
                    .and_then(Value::as_array)
                    .is_some_and(|features| {
                        features
                            .iter()
                            .any(|feature| feature.as_str() == Some("BitTorrent"))
                    });
                if !supports_bt {
                    return Err(error(
                        "torrent_runtime_feature",
                        "aria2 运行时缺少 BitTorrent 支持",
                        false,
                    ));
                }
                return Ok(aria);
            }
            if Instant::now() >= deadline {
                return Err(runtime_error());
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(cancelled()),
                _ = tokio::time::sleep(Duration::from_millis(100)) => (),
            }
        }
    }

    pub(super) async fn rpc(
        &mut self,
        method: &'static str,
        args: Vec<Value>,
    ) -> Result<Value, TaskError> {
        if self
            .child
            .try_wait()
            .map_err(|_| runtime_error())?
            .is_some()
        {
            return Err(runtime_error());
        }
        let mut params = vec![Value::String(format!("token:{}", self.secret))];
        params.extend(args);
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let mut response = self
            .client
            .post(&self.endpoint)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|_| runtime_error())?;
        if !response.status().is_success() {
            return Err(runtime_error());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| runtime_error())? {
            if chunk.len() > 2 * 1024 * 1024 - bytes.len() {
                return Err(runtime_error());
            }
            bytes.extend_from_slice(&chunk);
        }
        let envelope: Value = serde_json::from_slice(&bytes).map_err(|_| runtime_error())?;
        if envelope.get("id").and_then(Value::as_u64) != Some(1) {
            return Err(runtime_error());
        }
        envelope
            .get("result")
            .cloned()
            .ok_or_else(|| error("torrent_runtime_request", "aria2 拒绝了 BT 请求", true))
    }

    pub(super) async fn add(
        &mut self,
        method: &'static str,
        args: Vec<Value>,
    ) -> Result<String, TaskError> {
        let result = self.rpc(method, args).await?;
        let gid = result.as_str().ok_or_else(runtime_error)?;
        if gid.len() != 16 || !gid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(runtime_error());
        }
        Ok(gid.to_owned())
    }

    pub(super) async fn status(&mut self, gid: &str, fields: &[&str]) -> Result<Value, TaskError> {
        self.rpc("aria2.tellStatus", vec![json!(gid), json!(fields)])
            .await
    }

    pub(super) async fn stop(&mut self, gid: Option<&str>) {
        if let Some(gid) = gid {
            let _ = self.rpc("aria2.forcePause", vec![json!(gid)]).await;
        }
        let _ = self.rpc("aria2.shutdown", Vec::new()).await;
        let deadline = Instant::now() + Duration::from_secs(4);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.kill_if_running();
    }

    fn kill_if_running(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for Aria {
    fn drop(&mut self) {
        self.kill_if_running();
    }
}

pub(super) async fn resolve(
    aria: &mut Aria,
    directory: &Path,
    hash: &[u8; 20],
    trackers: &[String],
    dht: bool,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, TaskError> {
    let uri = metadata::magnet_url(hash, trackers);
    let gid = aria
        .add(
            "aria2.addUri",
            vec![
                json!([uri]),
                json!({
                    "dir": directory, "bt-metadata-only": "true", "bt-save-metadata": "true",
                    "bt-load-saved-metadata": "false", "enable-dht": dht.to_string(),
                    "seed-time": "0", "bt-stop-timeout": "45"
                }),
            ],
        )
        .await?;
    let deadline = Instant::now() + Duration::from_secs(65);
    let path = directory.join(format!("{}.torrent", metadata::hex(hash)));
    loop {
        if cancel.is_cancelled() {
            aria.stop(Some(&gid)).await;
            return Err(cancelled());
        }
        let status = aria.status(&gid, &["status"]).await?;
        match status.get("status").and_then(Value::as_str) {
            Some("complete") => {
                let bytes = stage::read_bounded(&path, metadata::MAX_METADATA)?;
                if &metadata::Metainfo::parse(&bytes)?.hash != hash {
                    return Err(error(
                        "torrent_info_hash",
                        "磁力元数据与 BTIH 不匹配",
                        false,
                    ));
                }
                return Ok(bytes);
            }
            Some("error" | "removed" | "paused") => break,
            Some("active" | "waiting") if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            _ => break,
        }
    }
    aria.stop(Some(&gid)).await;
    Err(error(
        "torrent_magnet_metadata",
        "获取磁力元数据失败，请检查 Tracker 或 DHT 设置",
        true,
    ))
}

fn windows_directory() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let mut buf = [0u16; 260];
    // Windows excludes the terminating NUL from a successful length.
    let size = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    (size > 0 && size < buf.len())
        .then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..size])))
}

struct StartConfig(PathBuf);

impl StartConfig {
    fn new(path: PathBuf, secret: &str) -> Result<Self, TaskError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|_| runtime_error())?;
        let config = Self(path);
        writeln!(file, "rpc-secret={secret}").map_err(|_| runtime_error())?;
        file.sync_data().map_err(|_| runtime_error())?;
        Ok(config)
    }
}

impl Drop for StartConfig {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct Job(HANDLE);

// The job handle has no thread affinity and is closed once by its owner.
unsafe impl Send for Job {}

impl Job {
    fn new() -> Result<Self, TaskError> {
        // No inherited handle and no named job visible to other applications.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(runtime_error());
        }
        let job = Job(handle);
        let mut settings = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        settings.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&settings as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&settings) as u32,
            )
        };
        if ok == 0 {
            Err(runtime_error())
        } else {
            Ok(job)
        }
    }

    fn attach(&mut self, child: &Child) -> Result<(), TaskError> {
        let ok = unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle()) };
        if ok == 0 {
            Err(runtime_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // This job owns only the child started by this adapter.
        unsafe { CloseHandle(self.0) };
    }
}

pub(super) fn cancelled() -> TaskError {
    error("torrent_cancelled", "BT 操作已取消", false)
}

fn runtime_error() -> TaskError {
    error("torrent_runtime", "aria2 运行时启动或通信失败", true)
}
