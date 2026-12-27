// SPDX-License-Identifier: GPL-3.0-only

#[path = "upgrade/disk.rs"]
mod disk;
#[path = "upgrade/network.rs"]
mod network;
#[path = "upgrade/release.rs"]
mod release;
#[path = "upgrade/trust.rs"]
mod trust;

#[cfg(not(test))]
pub use self::disk::{InstallRecord, verify_installation};
pub use self::disk::InstalledTarget;
pub use self::release::Release;

use self::disk::{Pending, PinnedFile};
use self::network::Transport;
use self::release::{Asset, Version};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fmt, io};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Eq, PartialEq)]
pub enum UpgradeError {
    ApprovalRequired,
    UnsignedApprovalRequired,
    Busy,
    Cancelled,
    Timeout,
    Network,
    InvalidRedirect,
    InvalidRelease,
    InvalidChecksums,
    Size,
    Digest,
    Publisher,
    ManualOnly,
    InstallChanged,
    UnsafePath,
    Io(io::ErrorKind),
}

impl UpgradeError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ApprovalRequired => "update_approval_required",
            Self::UnsignedApprovalRequired => "update_unsigned_approval_required",
            Self::Busy => "update_busy",
            Self::Cancelled => "update_cancelled",
            Self::Timeout => "update_timeout",
            Self::Network => "update_network",
            Self::InvalidRedirect => "update_redirect",
            Self::InvalidRelease => "update_release",
            Self::InvalidChecksums => "update_checksums",
            Self::Size => "update_size",
            Self::Digest => "update_digest",
            Self::Publisher => "update_publisher",
            Self::ManualOnly => "update_manual_only",
            Self::InstallChanged => "update_install_changed",
            Self::UnsafePath => "update_unsafe_path",
            Self::Io(_) => "update_io",
        }
    }
}

impl fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ApprovalRequired => "请先确认此更新操作",
            Self::UnsignedApprovalRequired => "安装包未签名，请确认发布者身份风险后继续",
            Self::Busy => "请在下载和其他后台操作停止后应用更新",
            Self::Cancelled => "更新已取消",
            Self::Timeout => "更新下载超时",
            Self::Network => "无法连接官方发布服务",
            Self::InvalidRedirect => "更新链接指向未获允许的地址",
            Self::InvalidRelease => "官方发布信息不完整或格式无效",
            Self::InvalidChecksums => "官方校验清单格式无效",
            Self::Size => "更新文件大小超限或与发布信息不符",
            Self::Digest => "更新文件与官方 SHA-256 校验值不符",
            Self::Publisher => "Windows 无法信任安装包的签名",
            Self::ManualOnly => "此实例仅支持从官方发布页手动更新",
            Self::InstallChanged => "当前安装已更改，需重新检查更新",
            Self::UnsafePath => "更新文件或安装路径不安全",
            Self::Io(_) => "无法读写更新暂存文件",
        })
    }
}

impl std::error::Error for UpgradeError {}

impl From<io::Error> for UpgradeError {
    fn from(value: io::Error) -> Self {
        Self::Io(value.kind())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublisherTrust {
    Trusted,
    Unsigned,
    Untrusted,
}

#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub downloaded: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct ApplyApproval {
    pub idle: bool,
    pub confirmed: bool,
    pub accept_unsigned: bool,
}

#[derive(Debug)]
pub struct StagedUpdate {
    path: PathBuf,
    installed: InstalledTarget,
    version: Version,
    size: u64,
    sha256: [u8; 32],
    publisher: PublisherTrust,
}

impl StagedUpdate {
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn publisher(&self) -> PublisherTrust {
        self.publisher
    }

    pub fn version(&self) -> String {
        self.version.to_string()
    }

    pub fn install_dir(&self) -> &Path {
        self.installed.directory()
    }

    /// Delete this exact staged file after checking that its contents still match.
    pub fn discard(self) -> Result<(), UpgradeError> {
        self.discard_checked()
    }

    pub(crate) fn discard_checked(&self) -> Result<(), UpgradeError> {
        disk::discard(&self.path, self.size, &self.sha256)
    }
}

/// The handoff for the caller that coordinates a visible installer launch.
/// The file stays pinned while this object is alive. There is no process launch in this module.
pub struct ApplyPlan {
    installer: PinnedFile,
    #[cfg(test)]
    install_dir: PathBuf,
    #[cfg(test)]
    size: u64,
    #[cfg(test)]
    sha256: [u8; 32],
}

impl ApplyPlan {
    pub fn installer_path(&self) -> &Path {
        self.installer.path()
    }
    #[cfg(test)]
    pub fn install_dir(&self) -> &Path {
        &self.install_dir
    }

    #[cfg(test)]
    pub fn size(&self) -> u64 {
        self.size
    }

    #[cfg(test)]
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }
}

pub async fn check(
    current: &str,
    cancel: &CancellationToken,
) -> Result<Option<Release>, UpgradeError> {
    if cancel.is_cancelled() {
        return Err(UpgradeError::Cancelled);
    }
    check_with(&Transport::live()?, current, cancel).await
}

async fn check_with(
    transport: &Transport,
    current: &str,
    cancel: &CancellationToken,
) -> Result<Option<Release>, UpgradeError> {
    let current = Version::parse(current).ok_or(UpgradeError::InvalidRelease)?;
    let request = async {
        let body = network::release_metadata(transport).await?;
        let release = release::parse(&body)?;
        Ok((release.version > current).then_some(release))
    };
    network::bounded(cancel, Duration::from_secs(20), request).await
}

/// Build the client on demand. Use a freshly verified installed instance from trusted local state.
/// The caller explicitly confirms the exact release before invoking this function.
pub async fn stage(
    data_dir: &Path,
    release: &Release,
    installed: &InstalledTarget,
    confirmed: bool,
    cancel: &CancellationToken,
    progress: impl FnMut(Progress),
) -> Result<StagedUpdate, UpgradeError> {
    if !confirmed {
        return Err(UpgradeError::ApprovalRequired);
    }
    if cancel.is_cancelled() {
        return Err(UpgradeError::Cancelled);
    }
    stage_with(
        &Transport::live()?,
        data_dir,
        release,
        installed,
        cancel,
        progress,
    )
    .await
}

async fn stage_with(
    transport: &Transport,
    data_dir: &Path,
    release: &Release,
    installed: &InstalledTarget,
    cancel: &CancellationToken,
    mut progress: impl FnMut(Progress),
) -> Result<StagedUpdate, UpgradeError> {
    if release.version <= installed.version {
        return Err(UpgradeError::InstallChanged);
    }
    let checksums = network::bounded(cancel, Duration::from_secs(30), async {
        network::checksums(transport, &release.checksums).await
    })
    .await?;
    release.verify_checksums(&checksums)?;
    let asset = release.setup();
    let mut stage = Pending::create(data_dir)?;
    progress(Progress {
        downloaded: 0,
        total: asset.size,
    });
    network::bounded(cancel, Duration::from_secs(15 * 60), async {
        transfer(transport, asset, cancel, &mut stage, &mut progress).await
    })
    .await?;
    if cancel.is_cancelled() {
        return Err(UpgradeError::Cancelled);
    }
    let verify_publisher = transport.publisher();
    let asset_copy = asset.clone();
    let signal = cancel.clone();
    let (stage, staged_file, publisher) = tokio::task::spawn_blocking(move || {
        if signal.is_cancelled() {
            return Err(UpgradeError::Cancelled);
        }
        let staged_file = stage.finish(&asset_copy.name)?;
        staged_file.verify_digest(asset_copy.size, &asset_copy.sha256)?;
        if signal.is_cancelled() {
            return Err(UpgradeError::Cancelled);
        }
        let publisher = verify_publisher(&staged_file);
        Ok((stage, staged_file, publisher))
    })
    .await
    .map_err(|_| UpgradeError::Io(io::ErrorKind::Other))??;
    if cancel.is_cancelled() {
        return Err(UpgradeError::Cancelled);
    }
    progress(Progress {
        downloaded: asset.size,
        total: asset.size,
    });
    let path = stage.commit(staged_file);
    Ok(StagedUpdate {
        path,
        installed: installed.clone(),
        version: release.version,
        size: asset.size,
        sha256: asset.sha256,
        publisher,
    })
}

async fn transfer(
    transport: &Transport,
    asset: &Asset,
    cancel: &CancellationToken,
    pending: &mut Pending,
    progress: &mut impl FnMut(Progress),
) -> Result<(), UpgradeError> {
    let mut body = network::asset(transport, asset).await?;
    let mut hash = Sha256::new();
    let mut downloaded = 0;
    let mut last = Instant::now();
    while let Some(chunk) = body.chunk().await? {
        let next = downloaded + chunk.len() as u64;
        if next > asset.size {
            return Err(UpgradeError::Size);
        }
        for block in chunk.chunks(128 * 1024) {
            if cancel.is_cancelled() {
                return Err(UpgradeError::Cancelled);
            }
            pending.append(block)?;
            hash.update(block);
        }
        downloaded = next;
        if downloaded < asset.size && last.elapsed() >= Duration::from_millis(200) {
            progress(Progress {
                downloaded,
                total: asset.size,
            });
            last = Instant::now();
        }
    }
    if downloaded != asset.size {
        return Err(UpgradeError::Size);
    }
    if <[u8; 32]>::from(hash.finalize()) != asset.sha256 {
        return Err(UpgradeError::Digest);
    }
    Ok(())
}

/// Run after the coordinator freezes scheduling and confirms that the installation and the
/// user's approval still match the displayed operation. Perform on a blocking worker.
pub fn prepare_apply(
    staged: &StagedUpdate,
    installed: &InstalledTarget,
    approval: ApplyApproval,
) -> Result<ApplyPlan, UpgradeError> {
    prepare_apply_with(staged, installed, approval, trust::publisher)
}

fn prepare_apply_with(
    staged: &StagedUpdate,
    installed: &InstalledTarget,
    approval: ApplyApproval,
    publisher: impl FnOnce(&PinnedFile) -> PublisherTrust,
) -> Result<ApplyPlan, UpgradeError> {
    if !approval.confirmed {
        return Err(UpgradeError::ApprovalRequired);
    }
    if !approval.idle {
        return Err(UpgradeError::Busy);
    }
    if staged.installed != *installed || staged.version <= installed.version {
        return Err(UpgradeError::InstallChanged);
    }
    installed.revalidate()?;
    let installer = PinnedFile::open(&staged.path)?;
    installer.verify_digest(staged.size, &staged.sha256)?;
    match publisher(&installer) {
        PublisherTrust::Trusted => {}
        PublisherTrust::Unsigned if approval.accept_unsigned => {}
        PublisherTrust::Unsigned => return Err(UpgradeError::UnsignedApprovalRequired),
        _ => return Err(UpgradeError::Publisher),
    }
    Ok(ApplyPlan {
        installer,
        #[cfg(test)]
        install_dir: installed.dir.clone(),
        #[cfg(test)]
        size: staged.size,
        #[cfg(test)]
        sha256: staged.sha256,
    })
}
