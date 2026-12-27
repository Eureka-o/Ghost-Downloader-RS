// SPDX-License-Identifier: GPL-3.0-only

use super::protocol::{Command, Message, RUN, engine_exited, protocol_error};
use ghostdl_core::task::TaskError;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command as OsCommand, Stdio};
use std::thread;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const MAX_FRAME: usize = 4 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const EXIT_TIMEOUT: Duration = Duration::from_secs(15);

type Inbox = mpsc::Receiver<Result<Message, TaskError>>;
type Outbox = mpsc::Sender<(Vec<u8>, oneshot::Sender<io::Result<()>>)>;

pub(super) struct Process {
    child: Child,
    job: Option<OwnedHandle>,
    input: Option<Outbox>,
    output: Inbox,
}

impl Process {
    pub(super) fn start(executable: &Path, data: &Path) -> Result<Self, TaskError> {
        // The job ends the helper even if the daemon runtime is dropped. The
        // backend receives no hello until after it is assigned to this job.
        let job = new_job().map_err(|_| start_failed())?;
        let child = OsCommand::new(executable)
            .current_dir(data)
            .env_clear()
            .env("SystemRoot", system_root()?)
            .env("TEMP", data)
            .env("TMP", data)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| start_failed())?;
        let (output, inbox) = mpsc::channel(8);
        let mut process = Self {
            child,
            job: Some(job),
            input: None,
            output: inbox,
        };
        let attached = unsafe {
            // Both handles are owned by the supervisor for the duration of this call.
            AssignProcessToJobObject(
                process.job.as_ref().unwrap().as_raw_handle(),
                process.child.as_raw_handle(),
            )
        };
        if attached == 0 {
            return Err(start_failed());
        }
        let stdin = process.child.stdin.take().ok_or_else(start_failed)?;
        let stdout = process.child.stdout.take().ok_or_else(start_failed)?;
        let (input, mut messages) = mpsc::channel::<(Vec<u8>, oneshot::Sender<io::Result<()>>)>(1);
        thread::Builder::new()
            .name("kelpie-stdin".into())
            .spawn(move || {
                let mut stdin = stdin;
                while let Some((bytes, done)) = messages.blocking_recv() {
                    let result = stdin.write_all(&bytes);
                    let failed = result.is_err();
                    let _ = done.send(result);
                    if failed {
                        return;
                    }
                }
            })
            .map_err(|_| start_failed())?;
        thread::Builder::new()
            .name("kelpie-stdout".into())
            .spawn(move || {
                let mut stdout = BufReader::new(stdout);
                loop {
                    let message = match read_frame(&mut stdout) {
                        Ok(Some(frame)) => {
                            serde_json::from_slice(&frame).map_err(|_| protocol_error())
                        }
                        Ok(None) => return,
                        Err(error) => Err(error),
                    };
                    let failed = message.is_err();
                    if output.blocking_send(message).is_err() || failed {
                        return;
                    }
                }
            })
            .map_err(|_| start_failed())?;
        process.input = Some(input);
        Ok(process)
    }

    pub(super) async fn send(&self, message: Command<'_>) -> Result<(), TaskError> {
        let mut bytes = serde_json::to_vec(&message).map_err(|_| protocol_error())?;
        if bytes.len() >= MAX_FRAME {
            return Err(protocol_error());
        }
        bytes.push(b'\n');
        let input = self.input.as_ref().ok_or_else(engine_exited)?;
        let (done, ready) = oneshot::channel();
        tokio::time::timeout(WRITE_TIMEOUT, async {
            input
                .send((bytes, done))
                .await
                .map_err(|_| engine_exited())?;
            ready
                .await
                .map_err(|_| engine_exited())?
                .map_err(|_| engine_exited())
        })
        .await
        .map_err(|_| TaskError::retryable("ed2k_command_timeout", "Kelpie 未接收控制消息", None))?
    }

    pub(super) async fn next(&mut self) -> Result<Message, TaskError> {
        self.output.recv().await.ok_or_else(engine_exited)?
    }

    pub(super) async fn close(mut self, stop: bool) -> Result<(), TaskError> {
        if stop {
            let _ = self.send(Command::Stop { run: RUN }).await;
        }
        self.input.take();
        let result = tokio::time::timeout(EXIT_TIMEOUT, async {
            let mut stdout_open = true;
            loop {
                if let Some(status) = self.child.try_wait().map_err(|_| engine_exited())? {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(engine_exited())
                    };
                }
                tokio::select! {
                    frame = self.output.recv(), if stdout_open => stdout_open = frame.is_some(),
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {},
                }
            }
        })
        .await;
        result.unwrap_or_else(|_| {
            Err(TaskError::retryable(
                "ed2k_stop_timeout",
                "Kelpie 未及时退出，已停止该子进程",
                None,
            ))
        })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.input.take();
        self.output.close();
        // Closing the job also ends any children of this session. If attaching
        // failed, the directly spawned process is still ours to close.
        drop(self.job.take());
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub(super) fn read_frame(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, TaskError> {
    let mut frame = Vec::new();
    let mut limit = reader.take(MAX_FRAME as u64 + 1);
    let n = limit
        .read_until(b'\n', &mut frame)
        .map_err(|_| engine_exited())?;
    if n == 0 {
        return Ok(None);
    }
    if n > MAX_FRAME || frame.pop() != Some(b'\n') {
        return Err(protocol_error());
    }
    Ok(Some(frame))
}

fn start_failed() -> TaskError {
    TaskError::retryable("ed2k_start_failed", "无法启动或管理 Kelpie 子进程", None)
}

fn system_root() -> Result<OsString, TaskError> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    // Some Windows runtimes require SystemRoot. Use the OS path without
    // inheriting the daemon's environment or adding a search path.
    let mut buffer = [0u16; 260];
    let len =
        unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(start_failed());
    }
    Ok(OsString::from_wide(&buffer[..len]))
}

fn new_job() -> io::Result<OwnedHandle> {
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // CreateJobObjectW returned a non-inheritable handle that we now own.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}
