// SPDX-License-Identifier: GPL-3.0-only

//! Best-effort delivery for terminal download events. The caller supplies the
//! current policy and UI state after committing the task transition.

use std::time::{Duration, Instant};

#[cfg(windows)]
#[path = "notifications/windows.rs"]
mod platform;

/// The upstream desktop completion sound can play at most once per second.
pub const SOUND_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NoticeMode {
    #[default]
    Off,
    InApp,
    System,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NoticeOptions {
    pub mode: NoticeMode,
    pub completed: bool,
    pub failed: bool,
    pub sound: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeKind {
    Completed,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskNotice<'a> {
    pub kind: NoticeKind,
    /// Localized title, such as "Download finished".
    pub title: &'a str,
    /// Display text, normally a task name. Keep URLs and credentials out.
    pub body: &'a str,
}

/// Identifies an already-present notification area icon owned by this process.
/// The caller obtains it from the existing tray owner only while it is visible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SystemTarget {
    hwnd: usize,
    icon_id: u32,
}

impl SystemTarget {
    pub const fn new(hwnd: usize, icon_id: u32) -> Self {
        Self { hwnd, icon_id }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InAppNotice<'a> {
    pub task: TaskNotice<'a>,
    /// The renderer may animate an inline update if this is true.
    pub animate: bool,
    /// Use the high contrast palette and convey the event with its text.
    pub high_contrast: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Suppression {
    Disabled,
    NoVisibleUi,
    NoSystemTarget,
    Quiet,
    SystemUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery<'a> {
    Suppressed(Suppression),
    InApp(InAppNotice<'a>),
    /// The shell accepted the request. Windows decides whether to show it.
    SystemPosted,
}

#[derive(Default)]
pub struct Notifications {
    last_sound: Option<Instant>,
}

impl Notifications {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call once for each new, current-generation terminal transition. A UI
    /// result is for an already visible window and must be discarded if it has
    /// gone away by delivery time. Nothing is queued or retried here.
    #[cfg(windows)]
    pub fn publish<'a>(
        &mut self,
        options: NoticeOptions,
        notice: TaskNotice<'a>,
        ui_visible: bool,
        system_target: Option<SystemTarget>,
    ) -> Delivery<'a> {
        self.publish_with(
            &platform::Windows,
            Instant::now(),
            options,
            notice,
            ui_visible,
            system_target,
        )
    }

    pub(crate) fn publish_with<'a>(
        &mut self,
        backend: &impl Backend,
        now: Instant,
        options: NoticeOptions,
        notice: TaskNotice<'a>,
        ui_visible: bool,
        system_target: Option<SystemTarget>,
    ) -> Delivery<'a> {
        let enabled = match notice.kind {
            NoticeKind::Completed => options.completed,
            NoticeKind::Failed => options.failed,
        };
        if !enabled {
            return Delivery::Suppressed(Suppression::Disabled);
        }

        match options.mode {
            NoticeMode::Off => Delivery::Suppressed(Suppression::Disabled),
            NoticeMode::InApp if !ui_visible => Delivery::Suppressed(Suppression::NoVisibleUi),
            NoticeMode::InApp => {
                if !backend.accepts_notifications() {
                    return Delivery::Suppressed(Suppression::Quiet);
                }
                let accessibility = backend.accessibility();
                Delivery::InApp(InAppNotice {
                    task: notice,
                    animate: accessibility.animate && !accessibility.high_contrast,
                    high_contrast: accessibility.high_contrast,
                })
            }
            NoticeMode::System => {
                let Some(target) = system_target.filter(|target| target.hwnd != 0) else {
                    return Delivery::Suppressed(Suppression::NoSystemTarget);
                };
                if !backend.accepts_notifications() {
                    return Delivery::Suppressed(Suppression::Quiet);
                }
                let sound = options.sound
                    && notice.kind == NoticeKind::Completed
                    && self
                        .last_sound
                        .is_none_or(|last| now.saturating_duration_since(last) >= SOUND_INTERVAL);
                if !backend.post(target, notice, sound) {
                    return Delivery::Suppressed(Suppression::SystemUnavailable);
                }
                if sound {
                    self.last_sound = Some(now);
                }
                Delivery::SystemPosted
            }
        }
    }
}

pub(crate) struct Accessibility {
    pub animate: bool,
    pub high_contrast: bool,
}

pub(crate) trait Backend {
    fn accepts_notifications(&self) -> bool;
    fn accessibility(&self) -> Accessibility;
    fn post(&self, target: SystemTarget, notice: TaskNotice<'_>, sound: bool) -> bool;
}

