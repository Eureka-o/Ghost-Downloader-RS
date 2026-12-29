//! Connection quotas are shared by all active downloads. Byte ranges and
//! connection counts are independent: a paused range may have no owner.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use url::Url;

const OBSERVATION: Duration = Duration::from_secs(2);
const HOST_TTL: Duration = Duration::from_secs(20 * 60);
const MAX_HOSTS: usize = 128;

#[cfg(test)]
#[path = "scheduler_tests.rs"]
mod tests;

struct Host {
    until: Instant,
    start: usize,
    limit: Option<usize>,
}

struct Demand {
    origin: String,
    wanted: usize,
    // Includes retiring workers until their last acknowledged write.
    held: usize,
    grant: watch::Sender<usize>,
}

struct Book {
    capacity: usize,
    next_id: u64,
    requests: BTreeMap<u64, Demand>,
    hosts: BTreeMap<String, Host>,
}

impl Book {
    // Max-min fairness: first give everyone one slot, then share spare
    // capacity. A small or sequential transfer never strands a large share.
    fn distribute(&mut self) {
        let now = Instant::now();
        self.hosts.retain(|_, h| h.until > now);
        let mut targets = vec![0usize; self.requests.len()];
        let mut remaining = self.capacity;
        let mut per_origin: BTreeMap<&str, usize> = BTreeMap::new();
        while remaining > 0 {
            let before = remaining;
            for (req, target) in self.requests.values().zip(&mut targets) {
                if remaining == 0 {
                    break;
                }
                if *target >= req.wanted {
                    continue;
                }
                if let Some(limit) = self.hosts.get(&req.origin).and_then(|h| h.limit) {
                    let used = per_origin.entry(&req.origin).or_default();
                    if *used >= limit {
                        continue;
                    }
                    *used += 1;
                }
                *target += 1;
                remaining -= 1;
            }
            if remaining == before {
                break;
            }
        }

        // A lower grant asks a transfer to retire workers. Their slots cannot
        // be handed to another transfer until it reports the actual count.
        let mut free = self
            .capacity
            .saturating_sub(self.requests.values().map(|r| r.held).sum());
        // A host may have a tighter cap than the global one. Do not give
        // away its outgoing connections during the retirement handshake.
        for (origin, left) in &mut per_origin {
            let cap = self.hosts[*origin].limit.unwrap();
            let held: usize = self
                .requests
                .values()
                .filter(|r| r.origin == *origin)
                .map(|r| r.held)
                .sum();
            *left = cap.saturating_sub(held);
        }
        for (req, target) in self.requests.values().zip(targets) {
            let mut extra = target.saturating_sub(req.held).min(free);
            if let Some(room) = per_origin.get_mut(req.origin.as_str()) {
                extra = extra.min(*room);
                *room -= extra;
            }
            free -= extra;
            let limit = target.min(req.held + extra);
            req.grant.send_if_modified(|old| {
                if *old == limit {
                    return false;
                }
                *old = limit;
                true
            });
        }
    }

    fn remember(&mut self, origin: &str, start: usize, limit: Option<usize>) {
        if origin.is_empty() {
            return;
        }
        let now = Instant::now();
        self.hosts.retain(|_, h| h.until > now);
        if self.hosts.len() >= MAX_HOSTS && !self.hosts.contains_key(origin) {
            if let Some(oldest) = self
                .hosts
                .iter()
                .min_by_key(|(_, h)| h.until)
                .map(|(k, _)| k.clone())
            {
                self.hosts.remove(&oldest);
            }
        }
        let limit = match (self.hosts.get(origin).and_then(|h| h.limit), limit) {
            (Some(_), None) => return,
            (Some(old), Some(new)) => Some(old.min(new)),
            (_, v) => v,
        };
        self.hosts.insert(
            origin.to_owned(),
            Host {
                until: now + HOST_TTL,
                start: start.min(limit.unwrap_or(usize::MAX)).max(1),
                limit,
            },
        );
    }
}

pub(crate) struct ConnectionPool(Mutex<Book>);

impl ConnectionPool {
    pub(crate) fn new(capacity: usize) -> Self {
        Self(Mutex::new(Book {
            capacity: capacity.max(1),
            next_id: 0,
            requests: BTreeMap::new(),
            hosts: BTreeMap::new(),
        }))
    }

    pub(crate) fn resize(&self, capacity: usize) {
        let mut book = self.0.lock().unwrap();
        book.capacity = capacity.max(1);
        book.distribute();
    }

    pub(crate) fn join(self: &Arc<Self>, url: &str) -> Allocation {
        let origin = Url::parse(url)
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_default();
        let mut book = self.0.lock().unwrap();
        book.next_id += 1;
        let id = book.next_id;
        let (tx, rx) = watch::channel(0);
        let hint = book
            .hosts
            .get(&origin)
            .filter(|h| h.until > Instant::now())
            .map(|h| h.start);
        book.requests.insert(
            id,
            Demand {
                origin,
                wanted: 0,
                held: 0,
                grant: tx,
            },
        );
        Allocation {
            pool: self.clone(),
            id,
            rx,
            hint,
        }
    }
}

pub(crate) struct Allocation {
    pool: Arc<ConnectionPool>,
    id: u64,
    rx: watch::Receiver<usize>,
    pub(crate) hint: Option<usize>,
}

impl Allocation {
    /// Claim returned slots before spawning. Only the transfer supervisor can
    /// reduce its reservation, once the outgoing workers have stopped.
    pub(crate) fn sync(&mut self, wanted: usize, running: usize) -> usize {
        let mut book = self.pool.0.lock().unwrap();
        let entry = book.requests.get_mut(&self.id).unwrap();
        entry.wanted = wanted;
        entry.held = running;
        book.distribute();
        let granted = *self.rx.borrow_and_update();
        book.requests.get_mut(&self.id).unwrap().held = granted.max(running);
        granted
    }

    pub(crate) async fn changed(&mut self) {
        let _ = self.rx.changed().await;
    }

    pub(crate) async fn acquire_one(&mut self) {
        while self.sync(1, 0) == 0 {
            self.changed().await;
        }
    }

    pub(crate) fn learn(&self, start: usize, penalized: bool) {
        let mut book = self.pool.0.lock().unwrap();
        let origin = book.requests[&self.id].origin.clone();
        book.remember(&origin, start, penalized.then_some(start));
        if penalized {
            book.distribute();
        }
    }
}

impl Drop for Allocation {
    fn drop(&mut self) {
        let mut book = self.pool.0.lock().unwrap();
        book.requests.remove(&self.id);
        book.distribute();
    }
}

/// Measurements use bytes acknowledged by the disk writer. The setting in
/// automatic mode is a starting preference; a fixed mode never probes.
pub(crate) struct Adaptive {
    automatic: bool,
    max: usize,
    desired: usize,
    window_start: Instant,
    window_bytes: u64,
    trial: Option<(usize, u64)>,
    cooldown: u8,
    probes_left: u8,
    peak: u64,
    low_windows: u8,
    last_rejection: Option<Instant>,
    retry_at: Option<Instant>,
    proven: Option<usize>,
    rejected: bool,
}

impl Adaptive {
    pub(crate) fn new(
        automatic: bool,
        requested: usize,
        maximum: usize,
        size_slots: usize,
        hint: Option<usize>,
    ) -> Self {
        let max = maximum.min(size_slots).max(1);
        let start = if automatic {
            // Short transfers can finish before the first observation window.
            let width = match size_slots {
                0..=1 => 1,
                2..=3 => 2,
                4..=7 => 4,
                _ => 8,
            };
            hint.unwrap_or(width).min(width).min(requested)
        } else {
            requested
        };
        Self {
            automatic,
            max,
            desired: start.clamp(1, max),
            window_start: Instant::now(),
            window_bytes: 0,
            trial: None,
            cooldown: 0,
            probes_left: 2,
            peak: 0,
            low_windows: 0,
            last_rejection: None,
            retry_at: None,
            proven: None,
            rejected: false,
        }
    }

    pub(crate) fn target(&self) -> usize {
        self.desired
    }

    pub(crate) fn can_launch(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|at| now >= at)
    }

    pub(crate) fn learned_start(&self) -> Option<usize> {
        self.proven.filter(|_| !self.rejected)
    }

    /// If the first writers already feed the disk faster than it can commit
    /// their bytes, defer the next expansion. This is local to the transfer,
    /// not a site penalty. Long downloads can probe for more capacity later.
    pub(crate) fn observe_first_sync(
        &mut self,
        now: Instant,
        running: usize,
        receiving: Duration,
        syncing: Duration,
    ) {
        if !self.automatic || self.rejected || running == 0 || running >= self.desired
            || syncing <= receiving
        {
            return;
        }
        self.desired = running;
        self.reset_sample(now);
        self.cooldown = 2;
    }

    /// Multiple concurrent 429 replies from one burst count as a single
    /// backoff. Let a surviving worker retry; do not replace retirees on cooldown.
    pub(crate) fn reject(&mut self, now: Instant, running: usize, wait: Duration) -> Option<usize> {
        self.retry_at = Some(self.retry_at.unwrap_or(now).max(now + wait));
        if self
            .last_rejection
            .is_some_and(|at| now.duration_since(at) < OBSERVATION)
        {
            return None;
        }
        self.last_rejection = Some(now);
        self.rejected = true;
        self.desired = (running.min(self.desired) / 2).max(1);
        self.reset_sample(now);
        self.probes_left = 0;
        self.cooldown = 1;
        Some(self.desired)
    }

    fn reset_sample(&mut self, now: Instant) {
        self.trial = None;
        self.window_start = now;
        self.window_bytes = 0;
        self.peak = 0;
        self.low_windows = 0;
    }

    pub(crate) fn observe(
        &mut self,
        now: Instant,
        bytes: u64,
        running: usize,
        remaining: u64,
        limited: bool,
        min_segment_bytes: u64,
    ) {
        if !self.automatic || self.rejected {
            return;
        }
        // Do not attribute a competing download, the configured speed limit,
        // or a draining tail to a change in the server's throughput.
        if limited || running != self.desired {
            if limited && let Some((previous, _)) = self.trial {
                self.desired = previous;
            }
            self.reset_sample(now);
            return;
        }
        self.window_bytes = self.window_bytes.saturating_add(bytes);
        let elapsed = now.duration_since(self.window_start);
        if elapsed < OBSERVATION {
            return;
        }
        let bps = (self.window_bytes as f64 / elapsed.as_secs_f64()) as u64;
        self.window_start = now;
        self.window_bytes = 0;
        if remaining <= bps.saturating_mul(2) {
            self.trial = None;
            return;
        }

        if let Some((old_count, baseline)) = self.trial.take() {
            if bps < baseline.saturating_add((baseline / 12).max(1)) {
                // Spare connections also have a cost. Return the extra slots
                // instead of keeping an unproductive expansion until EOF.
                self.desired = old_count;
                self.cooldown = 6;
                self.peak = baseline;
                self.low_windows = 0;
                return;
            }
            self.proven = Some(running);
        }
        self.peak = bps.max(self.peak.saturating_mul(97) / 100);
        if running > 1 && bps < self.peak / 2 {
            self.low_windows += 1;
            if self.low_windows >= 2 {
                self.desired = running.div_ceil(2);
                self.cooldown = 6;
                self.proven = None;
                self.reset_sample(now);
            }
            return;
        }
        self.low_windows = 0;
        let remaining_slots = (remaining / min_segment_bytes.max(1)).max(1) as usize;
        let cap = self.max.min(remaining_slots);
        if running >= cap || bps == 0 {
            return;
        }
        let step = if self.cooldown > 0 {
            if self.probes_left == 0 {
                return;
            }
            self.cooldown -= 1;
            if self.cooldown > 0 {
                return;
            }
            self.probes_left -= 1;
            1
        } else {
            running.min(4)
        };
        self.trial = Some((running, bps));
        self.desired = (running + step).min(cap);
    }
}
