// SPDX-License-Identifier: GPL-3.0-only

//! In-memory one-shot actions for a queue that has completed successfully.

#[cfg(not(test))]
mod native;
mod target;

use ghostdl_core::task::{TaskError, TaskStatus};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEFAULT_SECONDS: u16 = 60;
const MAX_SECONDS: u16 = 3600;
const EXPIRY_GRACE: Duration = Duration::from_secs(2);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Eq, PartialEq)]
enum Action {
    Quit,
    Logoff,
    Shutdown,
    Restart,
    Sleep,
    OpenFile(PathBuf),
}

impl Action {
    fn parse(name: &str, path: Option<PathBuf>) -> Result<Self, TaskError> {
        let invalid = || error("schedule_action", "Invalid after-download action or file.");
        if name == "open_file" {
            let path = path.ok_or_else(invalid)?;
            target::validate_path(&path)?;
            return Ok(Self::OpenFile(path));
        }
        if path.is_some() {
            return Err(invalid());
        }
        match name {
            "quit" => Ok(Self::Quit),
            "logoff" => Ok(Self::Logoff),
            "shutdown" => Ok(Self::Shutdown),
            "restart" => Ok(Self::Restart),
            "sleep" => Ok(Self::Sleep),
            _ => Err(invalid()),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Logoff => "logoff",
            Self::Shutdown => "shutdown",
            Self::Restart => "restart",
            Self::Sleep => "sleep",
            Self::OpenFile(_) => "open_file",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PromptLanguage {
    #[default]
    English,
    SimplifiedChinese,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlanStatus {
    pub action: &'static str,
    pub path: Option<PathBuf>,
    pub remaining: Option<u16>,
}

#[derive(Clone)]
pub struct Countdown {
    generation: u64,
    deadline: Instant,
    action: Action,
}

impl Countdown {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }
}

struct Armed {
    action: Action,
    seconds: u16,
    tracked: BTreeSet<String>,
    countdown: Option<Countdown>,
}

#[derive(Default)]
pub struct QueuePlan {
    armed: Option<Armed>,
}

impl QueuePlan {
    /// Replaces a plan after validating the new action and minimum grace period.
    pub fn arm<'a>(
        &mut self,
        action: &str,
        path: Option<PathBuf>,
        delay_seconds: u16,
        tasks: impl IntoIterator<Item = (&'a str, TaskStatus)>,
        now: Instant,
    ) -> Result<(), TaskError> {
        let action = Action::parse(action, path)?;
        let seconds = match delay_seconds {
            0 => DEFAULT_SECONDS,
            DEFAULT_SECONDS..=MAX_SECONDS => delay_seconds,
            _ => {
                return Err(error(
                    "schedule_delay",
                    "Use a countdown from 60 to 3600 seconds.",
                ));
            }
        };
        self.armed = Some(Armed {
            action,
            seconds,
            tracked: BTreeSet::new(),
            countdown: None,
        });
        self.observe(tasks, now);
        Ok(())
    }

    /// Pass the full queue after each membership or status change.
    /// Returns true when the countdown is created, invalidated, or canceled.
    pub fn observe<'a>(
        &mut self,
        tasks: impl IntoIterator<Item = (&'a str, TaskStatus)>,
        now: Instant,
    ) -> bool {
        let Some(armed) = self.armed.as_mut() else {
            return false;
        };
        let tasks: BTreeMap<_, _> = tasks.into_iter().collect();
        if armed
            .tracked
            .iter()
            .any(|id| !tasks.contains_key(id.as_str()))
        {
            self.armed = None;
            return true;
        }
        for (&id, &status) in &tasks {
            if status != TaskStatus::Completed && !armed.tracked.contains(id) {
                armed.tracked.insert(id.to_owned());
            }
        }
        let complete = !armed.tracked.is_empty()
            && tasks
                .values()
                .all(|&status| status == TaskStatus::Completed);
        match (complete, armed.countdown.is_some()) {
            (true, false) => {
                armed.countdown = Some(Countdown {
                    generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
                    deadline: now + Duration::from_secs(u64::from(armed.seconds)),
                    action: armed.action.clone(),
                });
                true
            }
            (false, true) => {
                armed.countdown = None;
                true
            }
            _ => false,
        }
    }

    pub fn cancel(&mut self) -> bool {
        self.armed.take().is_some()
    }

    /// Window callbacks carry the timer generation, so an old window cannot cancel a newer plan.
    pub fn cancel_countdown(&mut self, generation: u64) -> bool {
        if self
            .countdown()
            .is_some_and(|countdown| countdown.generation == generation)
        {
            self.cancel()
        } else {
            false
        }
    }

    pub fn countdown(&self) -> Option<&Countdown> {
        self.armed.as_ref()?.countdown.as_ref()
    }

    pub fn status(&self, now: Instant) -> Option<PlanStatus> {
        let armed = self.armed.as_ref()?;
        Some(PlanStatus {
            action: armed.action.name(),
            path: match &armed.action {
                Action::OpenFile(path) => Some(path.clone()),
                _ => None,
            },
            remaining: armed
                .countdown
                .as_ref()
                .map(|countdown| seconds_left(countdown.deadline, now)),
        })
    }

    /// After observing the current queue, consume the due generation and its prompt.
    /// A due timer expires even if the prompt is absent, unseen, or unapproved.
    pub fn finish(
        &mut self,
        generation: u64,
        now: Instant,
        prompt: &mut Option<NativePrompt>,
    ) -> Option<AuthorizedAction> {
        let countdown = self.countdown()?;
        if countdown.generation != generation || now < countdown.deadline {
            return None;
        }
        let action = countdown.action.clone();
        let timely = now.saturating_duration_since(countdown.deadline) <= EXPIRY_GRACE;
        self.armed = None;
        let prompt = prompt.take()?;
        if !timely || prompt.generation != generation || !prompt.approved_and_visible() {
            return None;
        }
        Some(AuthorizedAction { action, prompt })
    }
}

fn seconds_left(deadline: Instant, now: Instant) -> u16 {
    let delay = deadline.saturating_duration_since(now);
    (delay.as_secs() + u64::from(delay.subsec_nanos() != 0)) as u16
}

const UNANSWERED: u8 = 0;
const APPROVED: u8 = 1;
const CANCELED: u8 = 2;
const COMMITTED: u8 = 3;

struct PromptSignal {
    decision: AtomicU8,
    close_requested: AtomicBool,
    #[cfg(not(test))]
    window: std::sync::atomic::AtomicUsize,
    #[cfg(not(test))]
    cancel_button: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    visible: AtomicBool,
}

impl Default for PromptSignal {
    fn default() -> Self {
        Self {
            decision: AtomicU8::new(UNANSWERED),
            close_requested: AtomicBool::new(false),
            #[cfg(not(test))]
            window: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(not(test))]
            cancel_button: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            visible: AtomicBool::new(false),
        }
    }
}

pub struct NativePrompt {
    generation: u64,
    deadline: Instant,
    signal: Arc<PromptSignal>,
}

impl NativePrompt {
    pub fn show(
        countdown: &Countdown,
        language: PromptLanguage,
        closed: mpsc::UnboundedSender<u64>,
    ) -> Result<Self, TaskError> {
        let signal = Arc::new(PromptSignal::default());
        #[cfg(not(test))]
        native::show_prompt(countdown.clone(), language, closed, signal.clone())?;
        #[cfg(test)]
        let _ = (language, closed);
        Ok(Self {
            generation: countdown.generation,
            deadline: countdown.deadline,
            signal,
        })
    }

    fn approved_and_visible(&self) -> bool {
        if self.signal.decision.load(Ordering::Acquire) != APPROVED
            || self.signal.close_requested.load(Ordering::Acquire)
        {
            return false;
        }
        #[cfg(not(test))]
        let visible = native::prompt_visible_for_action(&self.signal);
        #[cfg(test)]
        let visible = self.signal.visible.load(Ordering::Acquire);
        visible && self.signal.decision.load(Ordering::Acquire) == APPROVED
    }

    fn commit(&self) -> Result<(), TaskError> {
        if Instant::now().saturating_duration_since(self.deadline) <= EXPIRY_GRACE
            && self.approved_and_visible()
            && self
                .signal
                .decision
                .compare_exchange(APPROVED, COMMITTED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            Ok(())
        } else {
            Err(error(
                "schedule_confirmation",
                "The confirmation window is no longer visible or approved.",
            ))
        }
    }
}

impl Drop for NativePrompt {
    fn drop(&mut self) {
        self.signal.close_requested.store(true, Ordering::Release);
        #[cfg(not(test))]
        native::close_prompt(&self.signal);
    }
}

pub struct AuthorizedAction {
    action: Action,
    prompt: NativePrompt,
}

impl AuthorizedAction {
    /// Run inline with the final coordinator queue check. The prompt is rechecked
    /// immediately before the platform action and is closed after the call.
    pub fn execute(self, graceful_exit: &CancellationToken) -> Result<(), TaskError> {
        #[cfg(not(test))]
        return self.run_with(|action, prompt| native::execute(action, prompt, graceful_exit));
        #[cfg(test)]
        {
            let _ = graceful_exit;
            self.run_with(|_, _| {
                Err(error(
                    "schedule_mock",
                    "System actions are disabled in tests.",
                ))
            })
        }
    }

    fn run_with(
        self,
        action: impl FnOnce(&Action, &NativePrompt) -> Result<(), TaskError>,
    ) -> Result<(), TaskError> {
        if !self.prompt.approved_and_visible() {
            return Err(error(
                "schedule_confirmation",
                "The confirmation window is no longer visible or approved.",
            ));
        }
        action(&self.action, &self.prompt)
    }
}

fn error(code: &'static str, message: &'static str) -> TaskError {
    TaskError::permanent(code, message, None)
}
