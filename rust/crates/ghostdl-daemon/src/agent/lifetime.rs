// SPDX-License-Identifier: GPL-3.0-only
//! Only accepted transfers or an explicit request can renew a caller's hold.
//! Keep this state in the Agent process. Nothing is written to either profile.

use super::{Host, find_host};
use ghostdl_core::ipc::{AgentKeepAlive, AgentStatus};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
const SESSION_GRACE: u16 = 60;
const MAX_RECENT: usize = 5;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Owner {
    process: Option<(u32, u64)>,
    detected: bool,
    session: String,
}

impl Owner {
    pub fn identify(peer: u32, session: String) -> (Self, Option<Host>) {
        let mut parent = None;
        let host = find_host(peer, &mut parent);
        let process = match &host {
            Some(host) => Some((host.pid, host.created)),
            // An explicit script session can span multiple short-lived shells.
            None if session.is_empty() => parent,
            None => None,
        };
        (
            Self {
                process,
                detected: host.is_some(),
                session,
            },
            host,
        )
    }
}

struct Hold {
    policy: AgentKeepAlive,
    host: Option<Host>,
    recent: VecDeque<Instant>,
    until: Option<Instant>,
}

impl Hold {
    fn new(policy: AgentKeepAlive, host: Option<Host>) -> Self {
        Self {
            policy,
            host,
            recent: VecDeque::new(),
            until: None,
        }
    }

    fn accepted(&mut self, count: usize, now: Instant) {
        self.until = None;
        if self.policy != AgentKeepAlive::Auto {
            return;
        }
        self.recent.retain(|&at| now.duration_since(at) <= WINDOW);
        for _ in 0..count.min(MAX_RECENT) {
            if self.recent.len() == MAX_RECENT {
                self.recent.pop_front();
            }
            self.recent.push_back(now);
        }
    }

    fn seconds(&self) -> Option<u64> {
        match self.policy {
            AgentKeepAlive::Auto => Some(match self.recent.len() {
                0 | 1 => 15,
                2..=4 => 120,
                _ => 300,
            }),
            AgentKeepAlive::Session => None,
            AgentKeepAlive::Seconds(seconds) => Some(seconds.into()),
            AgentKeepAlive::Exit => Some(0),
        }
    }
}

#[derive(Default)]
pub struct Lifetimes {
    holds: BTreeMap<Owner, Hold>,
}

impl Lifetimes {
    pub fn configure(&mut self, owner: &Owner, policy: AgentKeepAlive, host: Option<Host>) {
        match policy {
            AgentKeepAlive::Exit => {
                self.holds.remove(owner);
            }
            AgentKeepAlive::Session => {
                // An unrecognized script cannot pin the service indefinitely.
                let effective = if host.is_some() {
                    policy
                } else {
                    AgentKeepAlive::Seconds(SESSION_GRACE)
                };
                self.holds.insert(owner.clone(), Hold::new(effective, host));
            }
            _ => {
                let hold = self
                    .holds
                    .entry(owner.clone())
                    .or_insert_with(|| Hold::new(policy, None));
                if hold.policy != policy {
                    *hold = Hold::new(policy, None);
                }
                hold.until = None;
            }
        }
    }

    pub fn accepted(&mut self, owner: Owner, count: usize, now: Instant) {
        self.holds
            .entry(owner)
            .or_insert_with(|| Hold::new(AgentKeepAlive::Auto, None))
            .accepted(count, now);
    }

    pub fn watches_hosts(&self) -> bool {
        self.holds.values().any(|hold| hold.host.is_some())
    }

    pub fn check_hosts(&mut self) {
        for hold in self.holds.values_mut() {
            if hold.host.as_ref().is_some_and(|host| !host.running()) {
                *hold = Hold::new(AgentKeepAlive::Seconds(SESSION_GRACE), None);
            }
        }
    }

    // A connected CLI blocks shutdown while it receives its reply, but a read
    // must not move an existing deadline. Only actual work restarts idle time.
    pub fn sync(&mut self, idle: bool, now: Instant) {
        self.holds.retain(|_, hold| {
            if hold.until.is_some_and(|at| at <= now) {
                return false;
            }
            if !idle {
                hold.until = None;
            } else if hold.until.is_none() {
                hold.until = hold.seconds().map(|secs| now + Duration::from_secs(secs));
            }
            true
        });
    }

    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        self.holds
            .values()
            .try_fold(now, |at, hold| Some(at.max(hold.until?)))
    }

    pub fn status(&self, owner: &Owner, idle: bool, now: Instant) -> AgentStatus {
        let own = self.holds.get(owner);
        let policy = match own.map(|hold| hold.policy) {
            Some(AgentKeepAlive::Auto) => "auto".into(),
            Some(AgentKeepAlive::Session) => "session".into(),
            Some(AgentKeepAlive::Seconds(secs)) => secs.to_string(),
            _ => "exit".into(),
        };
        let remaining_seconds = if idle {
            self.deadline(now).map(|at| {
                let left = at.saturating_duration_since(now);
                left.as_secs() + u64::from(left.subsec_nanos() != 0)
            })
        } else {
            None
        };
        AgentStatus {
            running: true,
            host_detected: owner.detected,
            policy,
            idle_seconds: own.map_or(Some(0), Hold::seconds),
            remaining_seconds,
            busy: !idle,
            other_holds: self.holds.len() - usize::from(own.is_some()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(session: &str) -> Owner {
        Owner {
            process: Some((10, 42)),
            detected: true,
            session: session.into(),
        }
    }

    #[test]
    fn automatic_holds_count_only_recent_accepted_work() {
        let key = owner("thread");
        let mut service = Lifetimes::default();
        let now = Instant::now();
        service.accepted(key.clone(), 1, now);
        service.sync(true, now);
        assert_eq!(service.status(&key, true, now).idle_seconds, Some(15));
        service.accepted(key.clone(), 1, now);
        service.sync(true, now);
        assert_eq!(service.status(&key, true, now).idle_seconds, Some(120));
        service.accepted(key.clone(), 3, now);
        service.sync(true, now);
        assert_eq!(service.status(&key, true, now).idle_seconds, Some(300));
        let later = now + Duration::from_secs(61);
        service.accepted(key.clone(), 1, later);
        service.sync(true, later);
        assert_eq!(
            service.status(&key, true, later).remaining_seconds,
            Some(15)
        );
    }

    #[test]
    fn overlapping_sessions_release_only_their_own_holds() {
        let first = owner("a");
        let second = owner("b");
        let now = Instant::now();
        let mut service = Lifetimes::default();
        service.configure(&first, AgentKeepAlive::Seconds(7), None);
        service.configure(&second, AgentKeepAlive::Seconds(300), None);
        service.sync(true, now);
        let status = service.status(&first, true, now);
        assert_eq!(
            (
                status.idle_seconds,
                status.remaining_seconds,
                status.other_holds
            ),
            (Some(7), Some(300), 1)
        );
        let later = now + Duration::from_millis(2500);
        service.sync(true, later);
        service.configure(&second, AgentKeepAlive::Exit, None);
        assert_eq!(
            service.status(&first, true, later).remaining_seconds,
            Some(5)
        );
        service.sync(true, now + Duration::from_secs(7));
        assert!(service.holds.is_empty());
    }

    #[test]
    fn pid_reuse_does_not_transfer_a_hold() {
        let original = owner("same-label");
        let replacement = Owner {
            process: Some((10, 43)),
            ..original.clone()
        };
        let mut service = Lifetimes::default();
        service.configure(&original, AgentKeepAlive::Seconds(30), None);
        service.configure(&replacement, AgentKeepAlive::Exit, None);
        assert!(service.holds.contains_key(&original));
        assert!(!service.holds.contains_key(&replacement));
    }

    #[test]
    fn active_work_resets_a_timeout_but_observation_does_not() {
        let key = owner("task");
        let mut service = Lifetimes::default();
        let now = Instant::now();
        service.configure(&key, AgentKeepAlive::Seconds(3), None);
        service.sync(true, now);
        service.sync(false, now + Duration::from_secs(2));
        assert_eq!(service.status(&key, false, now).remaining_seconds, None);
        let done = now + Duration::from_secs(99);
        service.sync(true, done);
        let query = done + Duration::from_secs(1);
        service.sync(true, query);
        assert_eq!(service.status(&key, true, query).remaining_seconds, Some(2));
        service.configure(&key, AgentKeepAlive::Exit, None);
        assert_eq!(service.deadline(query), Some(query));
    }

    #[test]
    fn session_requires_a_verified_host_and_falls_back_after_its_exit() {
        let key = owner("task");
        let mut service = Lifetimes::default();
        let now = Instant::now();
        service.configure(&key, AgentKeepAlive::Session, None);
        service.sync(true, now);
        assert!(!service.watches_hosts());
        assert_eq!(service.status(&key, true, now).remaining_seconds, Some(60));
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/q", "/c", "set /p x="])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        service.configure(&key, AgentKeepAlive::Session, Host::open(child.id()));
        service.sync(true, now);
        assert!(service.watches_hosts());
        assert_eq!(service.deadline(now), None);
        drop(child.stdin.take());
        child.wait().unwrap();
        service.check_hosts();
        service.sync(true, now);
        assert!(!service.watches_hosts());
        assert_eq!(service.status(&key, true, now).remaining_seconds, Some(60));
    }
}
