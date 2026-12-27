// SPDX-License-Identifier: GPL-3.0-only
//! Desktop-only update operations owned by the coordinator.

use super::DaemonCoordinator;
use crate::upgrade::{
    self, ApplyApproval, ApplyPlan, InstalledTarget, PublisherTrust, Release, StagedUpdate,
    UpgradeError,
};
#[cfg(not(test))]
use ghostdl_core::APP_VERSION;
use ghostdl_core::ipc::IpcServerMsg;
use ghostdl_core::upgrade::{
    UpgradeAccess, UpgradeOffer, UpgradeOperation, UpgradeOutcome, UpgradePhase, UpgradeProgress,
    UpgradePublisher, UpgradeReply, UpgradeRequest, UpgradeSnapshot, UpgradeStaged,
};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

struct Offer {
    release: Release,
    installed: InstalledTarget,
}

pub(super) struct UpgradeState {
    manual_only: bool,
    snapshot: UpgradeSnapshot,
    offer: Option<Offer>,
    staged: Option<Arc<StagedUpdate>>,
    cancellation: Option<CancellationToken>,
    launching: bool,
    next_id: u64,
    tx: mpsc::Sender<UpgradeEvent>,
    rx: mpsc::Receiver<UpgradeEvent>,
}

pub(super) enum UpgradeEvent {
    Progress(UpgradeProgress),
    Finished {
        id: u64,
        result: Result<Finished, UpgradeError>,
    },
}

pub(super) enum Finished {
    Checked {
        release: Option<Release>,
        installed: InstalledTarget,
    },
    ManualOnly,
    Staged(StagedUpdate),
    Prepared(ApplyPlan),
    Discarded,
}

impl UpgradeState {
    pub(super) fn new(portable_or_isolated: bool) -> Self {
        let (tx, rx) = mpsc::channel(8);
        let access = if portable_or_isolated {
            UpgradeAccess::ManualOnly
        } else {
            UpgradeAccess::Unknown
        };
        Self {
            manual_only: portable_or_isolated,
            snapshot: UpgradeSnapshot {
                access,
                ..UpgradeSnapshot::default()
            },
            offer: None,
            staged: None,
            cancellation: None,
            launching: false,
            next_id: 0,
            tx,
            rx,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.launching || self.snapshot.operation.is_some()
    }

    /// This can stay armed in the coordinator select without polling while idle.
    pub(super) async fn recv(&mut self) -> Option<UpgradeEvent> {
        self.rx.recv().await
    }

    fn begin(
        &mut self,
        phase: UpgradePhase,
        shutdown: &CancellationToken,
        can_cancel: bool,
    ) -> (u64, CancellationToken) {
        self.next_id += 1;
        let id = self.next_id;
        let token = shutdown.child_token();
        self.cancellation = Some(token.clone());
        self.snapshot.operation = Some(UpgradeOperation {
            id,
            phase,
            can_cancel,
        });
        self.snapshot.progress = None;
        self.snapshot.outcome = None;
        (id, token)
    }

    fn current(&self, id: u64) -> bool {
        self.snapshot
            .operation
            .is_some_and(|operation| operation.id == id)
    }

    fn cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    fn stop(&mut self, id: u64) -> Result<(), &'static str> {
        let Some(operation) = self
            .snapshot
            .operation
            .as_mut()
            .filter(|op| op.id == id && op.can_cancel)
        else {
            return Err("update_stale");
        };
        operation.can_cancel = false;
        if let Some(token) = &self.cancellation {
            token.cancel();
        }
        Ok(())
    }

    fn settle(&mut self, outcome: UpgradeOutcome) {
        self.cancellation = None;
        self.snapshot.progress = None;
        self.snapshot.operation = None;
        self.snapshot.outcome = Some(outcome);
    }

    fn progress(&mut self, progress: UpgradeProgress) -> bool {
        if !self.snapshot.operation.is_some_and(|op| {
            op.id == progress.operation_id && op.phase == UpgradePhase::Downloading && op.can_cancel
        }) || progress.total == 0
            || progress.downloaded > progress.total
            || self.snapshot.progress.is_some_and(|previous| {
                previous.total != progress.total || previous.downloaded >= progress.downloaded
            })
        {
            return false;
        }
        self.snapshot.progress = Some(progress);
        true
    }
}

type Reply = oneshot::Sender<(u64, IpcServerMsg)>;

impl DaemonCoordinator {
    pub(super) fn upgrade_request(&mut self, request: UpgradeRequest, reply: Reply) {
        let result = self.start_upgrade_request(request);
        let payload = match result {
            Ok(changed) => {
                if changed {
                    self.publish_upgrade();
                }
                UpgradeReply::State(self.upgrade.snapshot.clone())
            }
            Err(code) => UpgradeReply::Rejected { code: code.into() },
        };
        let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Upgrade(payload)));
    }

    fn start_upgrade_request(&mut self, request: UpgradeRequest) -> Result<bool, &'static str> {
        match request {
            UpgradeRequest::Status => return Ok(false),
            UpgradeRequest::Cancel { operation_id } => {
                self.upgrade.stop(operation_id)?;
                return Ok(true);
            }
            _ if self.upgrade.busy() || self.shutdown_token.is_cancelled() => {
                return Err("update_busy");
            }
            _ => {}
        }
        match request {
            UpgradeRequest::Check => self.start_upgrade_check(),
            UpgradeRequest::Download { offer_id } => self.start_upgrade_download(offer_id)?,
            UpgradeRequest::Apply {
                staged_id,
                accept_unsigned,
            } => self.start_upgrade_apply(staged_id, accept_unsigned)?,
            UpgradeRequest::Discard { staged_id } => self.start_upgrade_discard(staged_id)?,
            UpgradeRequest::Status | UpgradeRequest::Cancel { .. } => unreachable!(),
        }
        Ok(true)
    }

    fn start_upgrade_check(&mut self) {
        self.upgrade.offer = None;
        self.upgrade.snapshot.offer = None;
        if self.upgrade.manual_only {
            self.upgrade.settle(UpgradeOutcome::ManualOnly);
            return;
        }
        let (id, token) = self
            .upgrade
            .begin(UpgradePhase::Checking, &self.shutdown_token, true);
        let events = self.upgrade.tx.clone();
        tokio::spawn(async move {
            let result = check_installation_and_release(&token).await;
            let _ = events.send(UpgradeEvent::Finished { id, result }).await;
        });
    }

    fn start_upgrade_download(&mut self, offer_id: u64) -> Result<(), &'static str> {
        if self.upgrade.snapshot.access != UpgradeAccess::Installed {
            return Err("update_manual_only");
        }
        if self.upgrade.staged.is_some() {
            return Err("update_already_staged");
        }
        let Some(offer) = self.upgrade.offer.as_ref().filter(|_| {
            self.upgrade
                .snapshot
                .offer
                .as_ref()
                .is_some_and(|visible| visible.id == offer_id)
        }) else {
            return Err("update_stale");
        };
        let (release, installed) = (offer.release.clone(), offer.installed.clone());
        let (id, token) = self
            .upgrade
            .begin(UpgradePhase::Downloading, &self.shutdown_token, true);
        let events = self.upgrade.tx.clone();
        let data_dir = self.data_dir.clone();
        tokio::spawn(async move {
            let progress_events = events.clone();
            let result = stage_setup(
                data_dir,
                &release,
                &installed,
                &token,
                move |progress| {
                    let _ = progress_events.try_send(UpgradeEvent::Progress(UpgradeProgress {
                        operation_id: id,
                        downloaded: progress.downloaded,
                        total: progress.total,
                    }));
                },
            )
            .await;
            let _ = events
                .send(UpgradeEvent::Finished {
                    id,
                    result: result.map(Finished::Staged),
                })
                .await;
        });
        Ok(())
    }

    fn start_upgrade_apply(
        &mut self,
        staged_id: u64,
        accept_unsigned: bool,
    ) -> Result<(), &'static str> {
        if self.upgrade.snapshot.access != UpgradeAccess::Installed {
            return Err("update_manual_only");
        }
        if !self.profile_idle() {
            return Err("update_busy");
        }
        let staged = self.upgrade_staged(staged_id)?;
        let accept_unsigned = match staged.publisher() {
            PublisherTrust::Trusted => false,
            PublisherTrust::Unsigned if accept_unsigned => true,
            PublisherTrust::Unsigned => return Err("update_unsigned_approval_required"),
            _ => return Err("update_publisher"),
        };
        let (id, signal) = self
            .upgrade
            .begin(UpgradePhase::Preparing, &self.shutdown_token, true);
        let events = self.upgrade.tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                if signal.is_cancelled() {
                    return Err(UpgradeError::Cancelled);
                }
                let installed = platform::installed()?;
                upgrade::prepare_apply(
                    &staged,
                    &installed,
                    ApplyApproval {
                        idle: true,
                        confirmed: true,
                        accept_unsigned,
                    },
                )
                .map(Finished::Prepared)
            })
            .await
            .unwrap_or(Err(UpgradeError::InstallChanged));
            let _ = events.send(UpgradeEvent::Finished { id, result }).await;
        });
        Ok(())
    }

    fn start_upgrade_discard(&mut self, staged_id: u64) -> Result<(), &'static str> {
        let staged = self.upgrade_staged(staged_id)?;
        let (id, _) = self
            .upgrade
            .begin(UpgradePhase::Discarding, &self.shutdown_token, false);
        let events = self.upgrade.tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || staged.discard_checked())
                .await
                .unwrap_or(Err(UpgradeError::UnsafePath))
                .map(|()| Finished::Discarded);
            let _ = events.send(UpgradeEvent::Finished { id, result }).await;
        });
        Ok(())
    }

    fn upgrade_staged(&self, id: u64) -> Result<Arc<StagedUpdate>, &'static str> {
        self.upgrade
            .staged
            .as_ref()
            .filter(|_| {
                self.upgrade
                    .snapshot
                    .staged
                    .as_ref()
                    .is_some_and(|staged| staged.id == id)
            })
            .cloned()
            .ok_or("update_stale")
    }

    pub(super) fn upgrade_event(&mut self, event: UpgradeEvent) {
        match event {
            UpgradeEvent::Progress(value) if self.upgrade.progress(value) => {
                self.push_upgrade(UpgradeReply::Progress(value));
            }
            UpgradeEvent::Finished { id, result } if self.upgrade.current(id) => {
                self.finish_upgrade(id, result);
            }
            _ => {}
        }
    }

    fn finish_upgrade(&mut self, id: u64, result: Result<Finished, UpgradeError>) {
        let cancelled = self.upgrade.cancelled();
        let outcome = match result {
            Ok(Finished::Staged(staged)) if cancelled => {
                let events = self.upgrade.tx.clone();
                tokio::spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || staged.discard()).await;
                    let _ = events
                        .send(UpgradeEvent::Finished {
                            id,
                            result: Err(UpgradeError::Cancelled),
                        })
                        .await;
                });
                return;
            }
            _ if cancelled => UpgradeOutcome::Cancelled,
            Ok(Finished::ManualOnly) | Err(UpgradeError::ManualOnly) => {
                self.upgrade.snapshot.access = UpgradeAccess::ManualOnly;
                self.upgrade.snapshot.offer = None;
                self.upgrade.offer = None;
                UpgradeOutcome::ManualOnly
            }
            Ok(Finished::Checked { release, installed }) => {
                self.upgrade.snapshot.access = UpgradeAccess::Installed;
                if let Some(release) = release {
                    self.upgrade.snapshot.offer = Some(UpgradeOffer {
                        id,
                        version: release.version(),
                        notes: release.notes().to_owned(),
                        setup_size: release.setup_size(),
                    });
                    self.upgrade.offer = Some(Offer { release, installed });
                    UpgradeOutcome::Available
                } else {
                    UpgradeOutcome::UpToDate
                }
            }
            Ok(Finished::Staged(staged)) => {
                self.upgrade.snapshot.staged = Some(staged_view(id, &staged));
                self.upgrade.staged = Some(Arc::new(staged));
                UpgradeOutcome::Ready
            }
            Ok(Finished::Prepared(plan)) => {
                if !self.profile_idle() {
                    failure(UpgradeError::Busy)
                } else {
                    match platform::launch(&plan) {
                        Ok(()) => {
                            self.upgrade.launching = true;
                            UpgradeOutcome::WizardOpened
                        }
                        Err(()) => UpgradeOutcome::Failed {
                            code: "update_launch".into(),
                        },
                    }
                }
            }
            Ok(Finished::Discarded) => {
                self.upgrade.snapshot.staged = None;
                self.upgrade.staged = None;
                UpgradeOutcome::Discarded
            }
            Err(UpgradeError::Cancelled) => UpgradeOutcome::Cancelled,
            Err(error) => failure(error),
        };
        self.upgrade.settle(outcome);
        self.publish_upgrade();
        if self.upgrade.launching {
            self.send_shutting_down();
            self.shutdown_token.cancel();
        }
    }

    fn publish_upgrade(&mut self) {
        self.upgrade.snapshot.revision += 1;
        self.push_upgrade(UpgradeReply::State(self.upgrade.snapshot.clone()));
    }

    fn push_upgrade(&self, reply: UpgradeReply) {
        self.ui_clients
            .broadcast_event(self.next_state_rev(), IpcServerMsg::Upgrade(reply));
    }
}

fn staged_view(id: u64, staged: &StagedUpdate) -> UpgradeStaged {
    let publisher = match staged.publisher() {
        PublisherTrust::Trusted => UpgradePublisher::Trusted,
        PublisherTrust::Unsigned => UpgradePublisher::Unsigned,
        PublisherTrust::Untrusted => UpgradePublisher::Untrusted,
    };
    UpgradeStaged {
        id,
        publisher,
        version: staged.version(),
        install_dir: staged.install_dir().to_owned(),
    }
}

fn failure(error: UpgradeError) -> UpgradeOutcome {
    UpgradeOutcome::Failed {
        code: error.code().into(),
    }
}

async fn check_installation_and_release(
    token: &CancellationToken,
) -> Result<Finished, UpgradeError> {
    let installed = tokio::task::spawn_blocking(platform::installed)
        .await
        .unwrap_or(Err(UpgradeError::ManualOnly));
    if token.is_cancelled() {
        return Err(UpgradeError::Cancelled);
    }
    let Ok(installed) = installed else {
        return Ok(Finished::ManualOnly);
    };
    let release = load_release(token).await?;
    Ok(Finished::Checked { release, installed })
}

#[cfg(not(test))]
async fn load_release(token: &CancellationToken) -> Result<Option<Release>, UpgradeError> {
    upgrade::check(APP_VERSION, token).await
}

#[cfg(test)]
async fn load_release(_: &CancellationToken) -> Result<Option<Release>, UpgradeError> {
    panic!("mock tests must supply their release outcome")
}

#[cfg(not(test))]
async fn stage_setup(
    data_dir: PathBuf,
    release: &Release,
    installed: &InstalledTarget,
    token: &CancellationToken,
    progress: impl FnMut(upgrade::Progress),
) -> Result<StagedUpdate, UpgradeError> {
    upgrade::stage(&data_dir, release, installed, true, token, progress).await
}

#[cfg(test)]
async fn stage_setup(
    _: PathBuf,
    _: &Release,
    _: &InstalledTarget,
    _: &CancellationToken,
    _: impl FnMut(upgrade::Progress),
) -> Result<StagedUpdate, UpgradeError> {
    panic!("mock tests must supply their staging outcome")
}

#[cfg(not(test))]
mod platform {
    use super::{APP_VERSION, ApplyPlan, InstalledTarget, UpgradeError, upgrade};
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_WOW64_64KEY, REG_BINARY, REG_SZ, RegCloseKey,
        RegOpenKeyExW, RegQueryValueExW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const INSTALLER_KEY: &str = r"Software\GhostDownloaderRS\Installer";
    const MAX_MANIFEST: usize = 256 * 1024;

    pub(super) fn installed() -> Result<InstalledTarget, UpgradeError> {
        if !normal_token() {
            return Err(UpgradeError::ManualOnly);
        }
        let exe = std::env::current_exe().map_err(|_| UpgradeError::ManualOnly)?;
        let key = Key::open().ok_or(UpgradeError::ManualOnly)?;
        let record = key.record().ok_or(UpgradeError::ManualOnly)?;
        upgrade::verify_installation(&exe, APP_VERSION, false, &record)
            .map_err(|_| UpgradeError::ManualOnly)
    }

    pub(super) fn launch(plan: &ApplyPlan) -> Result<(), ()> {
        if !normal_token() {
            return Err(());
        }
        let installer = plan.installer_path();
        let directory = installer.parent().ok_or(())?;
        // Start the verified file directly with the current token and no arguments.
        // CreateProcess fails rather than asking the shell to elevate an executable.
        Command::new(installer)
            .current_dir(directory)
            .spawn()
            .map(|_| ())
            .map_err(|_| ())
    }

    struct Key(HKEY);

    impl Key {
        fn open() -> Option<Self> {
            let name: Vec<_> = INSTALLER_KEY.encode_utf16().chain([0]).collect();
            let mut handle = null_mut();
            // SAFETY: the key name is terminated and handle is valid writable storage.
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    name.as_ptr(),
                    0,
                    KEY_QUERY_VALUE | KEY_WOW64_64KEY,
                    &mut handle,
                )
            };
            (status == ERROR_SUCCESS).then(|| Self(handle))
        }

        fn record(&self) -> Option<upgrade::InstallRecord> {
            Some(upgrade::InstallRecord {
                format: self.string("Format", 128)?,
                install_location: PathBuf::from(self.text("InstallLocation", 65_536)?),
                version: self.string("Version", 64)?,
                payload: self.bytes("Payload", REG_BINARY, MAX_MANIFEST)?,
                payload_sha256: self.string("PayloadSHA256", 130)?,
                uninstaller_sha256: self.string("UninstallerSHA256", 130)?,
            })
        }

        fn string(&self, value: &str, limit: usize) -> Option<String> {
            self.text(value, limit)?.into_string().ok()
        }

        fn text(&self, value: &str, limit: usize) -> Option<OsString> {
            let raw = self.bytes(value, REG_SZ, limit)?;
            if raw.len() % 2 != 0 {
                return None;
            }
            let units: Vec<_> = raw
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            let units = units.strip_suffix(&[0])?;
            (!units.is_empty() && !units.contains(&0)).then(|| OsString::from_wide(units))
        }

        fn bytes(&self, value: &str, expected_type: u32, limit: usize) -> Option<Vec<u8>> {
            let name: Vec<_> = value.encode_utf16().chain([0]).collect();
            let mut kind = 0;
            let mut size = 0;
            // SAFETY: name and output buffers are valid for each bounded query.
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    null(),
                    &mut kind,
                    null_mut(),
                    &mut size,
                )
            };
            if status != ERROR_SUCCESS
                || kind != expected_type
                || size == 0
                || size as usize > limit
            {
                return None;
            }
            let mut buffer = vec![0; size as usize];
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    null(),
                    &mut kind,
                    buffer.as_mut_ptr(),
                    &mut size,
                )
            };
            if status != ERROR_SUCCESS || kind != expected_type || size as usize > buffer.len() {
                return None;
            }
            buffer.truncate(size as usize);
            Some(buffer)
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: this key came from RegOpenKeyExW and is owned by this wrapper.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn normal_token() -> bool {
        let mut token = null_mut();
        // SAFETY: token is writable storage for a handle owned on success.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned = 0;
        let size = std::mem::size_of_val(&elevation) as u32;
        // SAFETY: the handle is valid and elevation has the size required by TokenElevation.
        let success = unsafe {
            let result = GetTokenInformation(
                token,
                TokenElevation,
                (&raw mut elevation).cast(),
                size,
                &mut returned,
            );
            CloseHandle(token);
            result != 0
        };
        success && returned == size && elevation.TokenIsElevated == 0
    }
}

#[cfg(test)]
mod platform {
    use super::{ApplyPlan, InstalledTarget, UpgradeError};

    pub(super) fn installed() -> Result<InstalledTarget, UpgradeError> {
        Err(UpgradeError::ManualOnly)
    }

    pub(super) fn launch(_: &ApplyPlan) -> Result<(), ()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_scoped_to_a_live_download_and_stops_on_cancel() {
        let mut state = UpgradeState::new(false);
        let shutdown = CancellationToken::new();
        assert!(!state.busy());
        let (id, token) = state.begin(UpgradePhase::Downloading, &shutdown, true);
        assert!(state.busy());
        let value = |operation_id, downloaded, total| UpgradeProgress {
            operation_id,
            downloaded,
            total,
        };
        assert!(!state.progress(value(id + 1, 1, 10)));
        assert!(!state.progress(value(id, 11, 10)));
        assert!(state.progress(value(id, 2, 10)));
        assert!(!state.progress(value(id, 1, 10)));
        assert!(!state.progress(value(id, 3, 11)));
        assert!(state.stop(id + 1).is_err());
        assert!(state.stop(id).is_ok());
        assert!(token.is_cancelled());
        assert!(!state.progress(value(id, 3, 10)));
        state.settle(UpgradeOutcome::Cancelled);
        assert!(!state.busy());
        assert_eq!(state.snapshot.progress, None);
        assert!(!state.progress(value(id, 4, 10)));
    }

    #[tokio::test]
    async fn unknown_installation_never_checks_a_release() {
        let result = check_installation_and_release(&CancellationToken::new()).await;
        assert!(matches!(result, Ok(Finished::ManualOnly)));
        let isolated = UpgradeState::new(true);
        assert_eq!(isolated.snapshot.access, UpgradeAccess::ManualOnly);
    }
}
