// SPDX-License-Identifier: GPL-3.0-only

//! Explicit, per-user management of optional portable executables.

mod archive;
mod catalog;
mod disk;
mod fetch;
#[path = "zip_pack/format.rs"]
mod zip_format;

use crate::storage::Storage;
use ghostdl_core::{config::ProxyConfig, task::TaskError};
pub use ghostdl_core::tools::*;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};
use tokio_util::sync::CancellationToken;

const HISTORY: usize = 24;
const MIB: u64 = 1024 * 1024;
const MAX_EXE: u64 = 320 * MIB;

struct Job {
    view: Mutex<ToolOperation>,
    cancel: CancellationToken,
}

impl Job {
    fn view(&self) -> std::sync::MutexGuard<'_, ToolOperation> {
        self.view
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn phase(&self, phase: ToolPhase, total: Option<u64>) {
        let mut view = self.view();
        view.phase = phase;
        view.bytes_done = 0;
        view.bytes_total = total;
    }

    fn progress(&self, bytes: u64) {
        self.view().bytes_done = bytes;
    }

    fn check(&self) -> Result<(), TaskError> {
        if self.cancel.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    }

    fn commit(&self) -> Result<(), TaskError> {
        let mut view = self.view();
        self.check()?;
        view.phase = ToolPhase::Committing;
        Ok(())
    }

    fn finish(&self, result: Result<bool, TaskError>) {
        let mut view = self.view();
        match result {
            Ok(changed) => {
                view.phase = ToolPhase::Succeeded;
                view.changed = Some(changed);
            }
            Err(error) if error.code == "tool_cancelled" => {
                view.phase = ToolPhase::Cancelled;
            }
            Err(error) => {
                view.phase = ToolPhase::Failed;
                view.error = Some(error);
            }
        }
    }
}

struct Jobs {
    next: u64,
    history: VecDeque<Arc<Job>>,
}

struct Inner {
    directory: PathBuf,
    source: fetch::Source,
    jobs: Mutex<Jobs>,
    gates: [Arc<RwLock<()>>; ToolId::ALL.len()],
}

#[derive(Clone)]
pub struct ToolManager(Arc<Inner>);

/// Hold this for as long as the managed executable can be in use.
pub struct ToolRuntime {
    #[cfg(test)]
    directory: PathBuf,
    #[cfg(test)]
    tool: ToolId,
    _guard: OwnedRwLockReadGuard<()>,
    _files:Vec<std::fs::File>,
}

#[cfg(test)]
impl ToolRuntime {
    pub fn path(&self, filename: &str) -> Option<PathBuf> {
        self.tool
            .files()
            .contains(&filename)
            .then(|| self.directory.join(filename))
    }
}

impl ToolManager {
    /// Construction does not inspect files, create directories or start work.
    pub fn new(storage: &Storage) -> Self {
        Self::at(
            storage.config_path().with_file_name("tools"),
            fetch::Source::Official,
        )
    }

    fn at(directory: PathBuf, source: fetch::Source) -> Self {
        Self(Arc::new(Inner {
            directory,
            source,
            jobs: Mutex::new(Jobs {
                next: 1,
                history: VecDeque::new(),
            }),
            gates: std::array::from_fn(|_| Arc::new(RwLock::new(()))),
        }))
    }

    pub fn directory(&self) -> &Path {
        &self.0.directory
    }

    /// Offline and read-only. The installed version is release metadata from
    /// the receipt, shown only when the on-disk file hashes still match.
    pub async fn status(&self) -> Result<ToolStatus, TaskError> {
        let manager = self.clone();
        blocking(move || {
            let directory = manager.directory().to_owned();
            let tools = ToolId::ALL
                .into_iter()
                .map(|tool| {
                    let guard = manager.0.gates[tool.slot()].try_read();
                    if guard.is_err() {
                        Ok(disk::info(tool, ToolState::Busy))
                    } else {
                        disk::status(&directory, tool)
                    }
                })
                .collect::<Result<_, _>>()?;
            Ok(ToolStatus { directory, tools })
        })
        .await
    }

    /// Use at the point of an explicitly started transfer, never during idle
    /// startup. Existing adapters can keep using the same flat data paths.
    pub async fn verified_runtime(&self, tool: ToolId) -> Result<ToolRuntime, TaskError> {
        let guard = self.0.gates[tool.slot()]
            .clone()
            .try_read_owned()
            .map_err(|_| busy())?;
        let directory = self.directory().to_owned();
        blocking(move || {
            let handles=disk::hold_runtime(&directory,tool)
                .map_err(|_|error("tool_not_verified", "工具缺失或无法验证其文件"))?;
            if disk::status(&directory, tool)?.state != ToolState::Ready {
                return Err(error("tool_not_verified", "工具缺失或无法验证其文件"));
            }
            Ok(ToolRuntime {
                #[cfg(test)]
                directory,
                #[cfg(test)]
                tool,
                _guard: guard,_files:handles,
            })
        })
        .await
    }

    /// Start only from the trusted desktop IPC path after an explicit action.
    pub fn start(
        &self,
        tool: ToolId,
        action: ToolAction,
        proxy: ProxyConfig,
    ) -> Result<ToolOperation, TaskError> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| worker_error())?;
        if let ToolAction::Import { directory, sha256 } = &action {
            disk::validate_path(directory)?;
            disk::check_hashes(tool, sha256)?;
        }
        let mut jobs = self
            .0
            .jobs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if jobs
            .history
            .back()
            .is_some_and(|job| !job.view().phase.finished())
        {
            return Err(busy());
        }
        let id = jobs.next;
        jobs.next = id.checked_add(1).ok_or_else(worker_error)?;
        let snapshot = ToolOperation {
            operation_id: id,
            tool,
            phase: ToolPhase::Queued,
            bytes_done: 0,
            bytes_total: None,
            version: None,
            changed: None,
            error: None,
        };
        let job = Arc::new(Job {
            view: Mutex::new(snapshot.clone()),
            cancel: CancellationToken::new(),
        });
        jobs.history.push_back(job.clone());
        if jobs.history.len() > HISTORY {
            jobs.history.pop_front();
        }
        drop(jobs);
        let manager = self.clone();
        runtime.spawn(async move {
            let result = manager.run(tool, action, proxy, job.clone()).await;
            job.finish(result);
        });
        Ok(snapshot)
    }

    fn find(&self, id: u64) -> Result<Arc<Job>, TaskError> {
        self.0
            .jobs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .history
            .iter()
            .find(|job| job.view().operation_id == id)
            .cloned()
            .ok_or_else(|| error("tool_operation_missing", "找不到组件操作"))
    }

    pub fn latest(&self)->Option<ToolOperation>{
        let jobs=self.0.jobs.lock().unwrap_or_else(|p|p.into_inner());
        jobs.history.back().map(|j|j.view().clone())
    }
    pub fn busy(&self)->bool{self.latest().is_some_and(|op|!op.phase.finished())}

    pub fn operation(&self, id: u64) -> Result<ToolOperation, TaskError> {
        Ok(self.find(id)?.view().clone())
    }

    pub fn cancel(&self, id: u64) -> Result<bool, TaskError> {
        let job = self.find(id)?;
        let view = job.view();
        if view.phase.finished() || view.phase == ToolPhase::Committing {
            return Ok(false);
        }
        job.cancel.cancel();
        Ok(true)
    }

    async fn run(
        &self,
        tool: ToolId,
        action: ToolAction,
        proxy: ProxyConfig,
        job: Arc<Job>,
    ) -> Result<bool, TaskError> {
        job.check()?;
        let directory = self.directory().to_owned();
        let open_job = job.clone();
        let gate = self.0.gates[tool.slot()].clone();
        let (store, old) = blocking(move || {
            let store = Arc::new(disk::Store::open(&directory)?);
            if store.has_pending(tool)? {
                let _guard = gate.try_write_owned().map_err(|_| busy())?;
                open_job.check()?;
                store.recover(tool)?;
            }
            let old = store.baseline(tool, &open_job)?;
            Ok((store, old))
        })
        .await?;
        if matches!(action, ToolAction::Download) && old.is_some() {
            return Err(error("tool_use_update", "组件已存在，请使用更新"));
        }
        if matches!(action, ToolAction::Update) && old.is_none() {
            return Err(error("tool_use_download", "组件尚未安装，请先下载或导入"));
        }

        let stage_store = store.clone();
        let stage = blocking(move || disk::Stage::new(stage_store, tool).map(Arc::new)).await?;
        let receipt = match action {
            ToolAction::Import { directory, sha256 } => {
                let staged = stage.clone();
                let import_job = job.clone();
                blocking(move || disk::import(&staged, tool, &directory, sha256, &import_job))
                    .await?
            }
            ToolAction::Download | ToolAction::Update => {
                job.phase(ToolPhase::Resolving, None);
                let client = fetch::client(&proxy)?;
                let asset = self
                    .0
                    .source
                    .resolve(&client, tool, old.is_some(), &job)
                    .await?;
                job.view().version = Some(asset.version.clone());
                if let Some(previous) = &old {
                    if previous.asset_sha256.as_deref() == Some(asset.sha256.as_str())
                        && previous.version.as_deref() == Some(asset.version.as_str())
                    {
                        return Ok(false);
                    }
                    if previous.version.as_deref().is_some_and(|version| {
                        catalog::compare_versions(&asset.version, version)
                            != Some(std::cmp::Ordering::Greater)
                    }) {
                        return Err(error(
                            "tool_version_conflict",
                            "拒绝降级或替换同版本的不同组件",
                        ));
                    }
                }
                let payload = self
                    .0
                    .source
                    .download(&client, &asset, stage.clone(), job.clone())
                    .await?;
                let staged = stage.clone();
                let extract_job = job.clone();
                blocking(move || archive::prepare(&staged, tool, asset, payload, &extract_job))
                    .await?
            }
        };
        job.view().version = receipt.version.clone();
        job.check()?;
        let gate = self.0.gates[tool.slot()].clone();
        blocking(move || {
            let _guard = gate.try_write_owned().map_err(|_| busy())?;
            store.install(&stage, tool, old, receipt, &job)?;
            Ok(true)
        })
        .await
    }
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, TaskError> + Send + 'static,
) -> Result<T, TaskError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|_| worker_error())?
}

fn error(code: &str, message: &str) -> TaskError {
    TaskError::permanent(code, message, None)
}

fn busy() -> TaskError {
    TaskError::retryable("tool_busy", "组件正在使用或已有组件操作进行中", None)
}

fn worker_error() -> TaskError {
    error("tool_worker", "组件操作未能正常启动或完成")
}

fn cancelled() -> TaskError {
    error("tool_cancelled", "组件操作已取消")
}

fn invalid() -> TaskError {
    error("tool_zip_invalid", "组件 ZIP 无效或已损坏")
}

fn limit() -> TaskError {
    error("tool_zip_limit", "组件 ZIP 超出允许的大小或数量")
}

fn unsafe_path() -> TaskError {
    error("tool_zip_path", "组件 ZIP 含有不安全的文件名、链接或冲突项")
}

