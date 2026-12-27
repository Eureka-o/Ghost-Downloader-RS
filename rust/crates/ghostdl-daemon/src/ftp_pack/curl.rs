use std::ffi::OsString;
use std::io::{self, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::{FtpError, FtpSource, FtpTlsMode};

#[derive(Clone, Copy)]
pub(super) enum Request {
    Head,
    Mlsd,
    List,
    Get(u64),
}

pub(super) fn run(
    source: &FtpSource,
    request: Request,
    sink: &mut (impl Write + Send),
    cancel: &CancellationToken,
    mut tick: impl FnMut(),
) -> Result<(), FtpError> {
    if cancel.is_cancelled() {
        return Err(FtpError::Cancelled);
    }
    let directory = system_directory()?;
    let windows = directory.parent().ok_or(FtpError::Unavailable)?;
    let mut command = Command::new(directory.join("curl.exe"));
    command
        .current_dir(&directory)
        .env_clear()
        .env("SystemRoot", windows)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args([
            "-q", // Must be first to disable curlrc.
            "--silent",
            "--globoff",
            "--noproxy",
            "*",
            "--ftp-skip-pasv-ip",
            "--connect-timeout",
            "12",
            "--speed-limit",
            "1",
            "--speed-time",
            "30",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    match source.tls {
        Some(FtpTlsMode::Implicit) => command.args(["--proto", "=ftps", "--ssl-reqd"]),
        Some(FtpTlsMode::Explicit) => command.args(["--proto", "=ftp", "--ssl-reqd"]),
        None => command.args(["--proto", "=ftp"]),
    };
    match request {
        Request::Head => command.args(["--max-time", "30", "--head"]),
        Request::Mlsd => command.args(["--max-time", "30", "--request", "MLSD"]),
        Request::List => command.args(["--max-time", "30"]),
        Request::Get(0) => &mut command,
        Request::Get(offset) => command.args(["--continue-at", &offset.to_string()]),
    };

    thread::scope(|scope| {
        let mut child = CurlChild(command.spawn().map_err(|_| FtpError::Unavailable)?);
        let mut input = child.0.stdin.take().ok_or(FtpError::Process)?;
        let url = match source.tls {
            Some(FtpTlsMode::Explicit) => format!("ftp:{}", &source.url["ftps:".len()..]),
            _ => source.url.clone(),
        };
        write_config(&mut input, "url", &url).map_err(|_| FtpError::Process)?;
        if let Some(credentials) = &source.credentials {
            write_config(
                &mut input,
                "user",
                &format!("{}:{}", credentials.username, credentials.password),
            )
            .map_err(|_| FtpError::Process)?;
        }
        drop(input);

        let mut output = child.0.stdout.take().ok_or(FtpError::Process)?;
        let mut reader = Some(scope.spawn(move || io::copy(&mut output, sink)));
        let result = loop {
            if cancel.is_cancelled() {
                child.stop();
                break Err(FtpError::Cancelled);
            }
            if let Some(status) = child.0.try_wait().map_err(|_| FtpError::Process)? {
                break status_result(status);
            }
            if reader
                .as_ref()
                .is_some_and(thread::ScopedJoinHandle::is_finished)
            {
                let joined = reader.take().ok_or(FtpError::Process)?;
                if let Err(err) = join_reader(joined) {
                    child.stop();
                    return Err(err);
                }
            }
            tick();
            thread::sleep(Duration::from_millis(40));
        };
        if let Some(reader) = reader {
            join_reader(reader)?;
        }
        result
    })
}

fn write_config(input: &mut impl Write, key: &str, value: &str) -> io::Result<()> {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    writeln!(input, "{key} = \"{escaped}\"")
}

fn join_reader(reader: thread::ScopedJoinHandle<'_, io::Result<u64>>) -> Result<(), FtpError> {
    match reader.join().map_err(|_| FtpError::Process)? {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => Err(FtpError::UnexpectedData),
        Err(_) => Err(FtpError::Io),
    }
}

fn status_result(status: ExitStatus) -> Result<(), FtpError> {
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => Err(FtpError::Client(code)),
        None => Err(FtpError::Process),
    }
}

struct CurlChild(Child);

impl CurlChild {
    fn stop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

impl Drop for CurlChild {
    fn drop(&mut self) {
        self.stop();
    }
}

fn system_directory() -> Result<PathBuf, FtpError> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let mut buffer = [0u16; 260];
    // Windows returns the required buffer size on overflow.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(FtpError::Unavailable);
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..len])))
}
