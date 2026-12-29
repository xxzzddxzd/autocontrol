//! What the delivery thread does next. Nothing here touches a file or the network.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::SUCCESS;
use super::worker::Signature;

/// Files are looked at again at least this often while something waits.
const MAX_WAIT: Duration = Duration::from_secs(5);
const MIN_WAIT: Duration = Duration::from_millis(50);

/// A project and one of its service days.
pub type Key = (String, String);

/// Snapshots by day, oldest first.
#[derive(Default)]
pub struct Days(VecDeque<(Key, Arc<Value>)>);

impl Days {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn position(&self, key: &Key) -> Option<usize> {
        self.0.iter().position(|(day, _)| day == key)
    }

    fn contains(&self, key: &Key) -> bool {
        self.position(key).is_some()
    }

    fn remove(&mut self, key: &Key) {
        if let Some(at) = self.position(key) {
            self.0.remove(at);
        }
    }

    /// Replace the day's snapshot where it stands, or add the day at the end.
    fn set(&mut self, key: Key, snapshot: Arc<Value>) {
        match self.position(&key) {
            Some(at) => self.0[at].1 = snapshot,
            None => self.0.push_back((key, snapshot)),
        }
    }

    /// Put the day at the end with this snapshot.
    fn renew(&mut self, key: Key, snapshot: Arc<Value>) {
        self.remove(&key);
        self.0.push_back((key, snapshot));
    }
}

/// How an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub status: &'static str,
    pub error_code: Option<&'static str>,
    pub api_code: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt {
    pub outcome: Outcome,
    /// Whether the day needs no other attempt.
    pub delivered: bool,
}

impl Attempt {
    pub const fn done(status: &'static str) -> Self {
        Self {
            outcome: Outcome {
                status,
                error_code: None,
                api_code: None,
            },
            delivered: true,
        }
    }

    pub const fn failed(status: &'static str, code: &'static str, api_code: Option<i64>) -> Self {
        Self {
            outcome: Outcome {
                status,
                error_code: Some(code),
                api_code,
            },
            delivered: false,
        }
    }
}

pub struct Timing {
    pub min_interval: Duration,
    pub retry_interval: Duration,
    pub max_retry_interval: Duration,
}

pub struct Job {
    pub key: Key,
    pub snapshot: Arc<Value>,
    /// For Feishu; otherwise only for the web board.
    pub remote: bool,
}

pub enum Next {
    Job(Job),
    /// Until something changes, or at most this long.
    Wait(Option<Duration>),
    Stop,
}

pub struct State {
    /// The newest snapshot per day, offered again on a retry.
    latest: Days,
    /// Days awaiting an attempt at Feishu.
    pub pending: Days,
    /// Days awaiting a save for the board only.
    local: Days,
    /// Days whose newest snapshot is not delivered yet.
    failed: BTreeSet<Key>,
    last_attempt: HashMap<Key, Instant>,
    failures: u32,
    retry_at: Option<Instant>,
    failed_signature: Option<Signature>,
    pub force: bool,
    pub busy: bool,
    pub stopping: bool,
    pub finished: bool,
    pub outcome: Outcome,
}

impl Default for State {
    fn default() -> Self {
        Self {
            latest: Days::default(),
            pending: Days::default(),
            local: Days::default(),
            failed: BTreeSet::new(),
            last_attempt: HashMap::new(),
            failures: 0,
            retry_at: None,
            failed_signature: None,
            force: false,
            busy: false,
            stopping: false,
            finished: false,
            outcome: Attempt::done("initializing").outcome,
        }
    }
}

impl State {
    pub fn submit(&mut self, key: Key, snapshot: Arc<Value>, max_days: usize) -> bool {
        if self.stopping {
            return false;
        }
        self.local.remove(&key);
        self.pending.set(key.clone(), Arc::clone(&snapshot));
        self.latest.renew(key, snapshot);
        // A long outage must not grow memory: this is a display cache, not a recovery queue.
        while self.latest.len() > max_days {
            if let Some((oldest, _)) = self.latest.0.pop_front() {
                self.pending.remove(&oldest);
                self.failed.remove(&oldest);
            }
        }
        true
    }

    pub fn save_local(&mut self, key: Key, snapshot: Arc<Value>, max_days: usize) -> bool {
        if self.stopping {
            return false;
        }
        self.local.renew(key, snapshot);
        while self.local.len() > max_days {
            self.local.0.pop_front();
        }
        true
    }

    pub fn is_idle(&self) -> bool {
        self.pending.is_empty() && self.local.is_empty() && !self.busy
    }

    pub fn delivered(&self) -> bool {
        self.failed.is_empty() && self.pending.is_empty() && SUCCESS.contains(&self.outcome.status)
    }

    /// Queue every remembered day that is not queued already.
    pub fn requeue_latest(&mut self) {
        for (key, snapshot) in &self.latest.0 {
            if !self.pending.contains(key) {
                self.pending.set(key.clone(), Arc::clone(snapshot));
            }
        }
    }

    pub fn is_backing_off(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|at| at > now)
    }

    /// End a backoff at once when the files are no longer those of the last failure.
    pub fn notice(&mut self, signature: Signature) {
        if self.failed_signature != Some(signature) {
            self.retry_at = None;
            self.failures = 0;
        }
    }

    pub fn next(&mut self, now: Instant, timing: &Timing) -> Next {
        if self.stopping && self.pending.is_empty() && self.local.is_empty() {
            return Next::Stop;
        }
        let backoff = self
            .retry_at
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now));
        if self.pending.is_empty() && backoff.is_zero() {
            // Offer only each day's newest display again, never old progress.
            let latest = &self.latest;
            self.failed.retain(|key| latest.contains(key));
            for (key, snapshot) in &latest.0 {
                if self.failed.contains(key) {
                    self.pending.set(key.clone(), Arc::clone(snapshot));
                }
            }
        }

        let mut wait = Duration::ZERO;
        if let Some((key, _)) = self.pending.0.front() {
            if !self.force && !self.stopping {
                let paced = self.last_attempt.get(key).map_or(Duration::ZERO, |last| {
                    (*last + timing.min_interval).saturating_duration_since(now)
                });
                wait = backoff.max(paced);
            }
        }
        if wait.is_zero() {
            if let Some((key, snapshot)) = self.pending.0.pop_front() {
                self.busy = true;
                if self.pending.is_empty() {
                    self.force = false;
                }
                return Next::Job(Job {
                    key,
                    snapshot,
                    remote: true,
                });
            }
        }

        // A day waiting for its card keeps its order: the board save comes after it.
        let pending = &self.pending;
        let local = self
            .local
            .0
            .iter()
            .position(|(key, _)| !pending.contains(key));
        if let Some((key, snapshot)) = local.and_then(|at| self.local.0.remove(at)) {
            self.busy = true;
            return Next::Job(Job {
                key,
                snapshot,
                remote: false,
            });
        }
        if !self.pending.is_empty() {
            return Next::Wait(Some(wait.min(MAX_WAIT)));
        }
        self.force = false;
        Next::Wait((!self.failed.is_empty()).then(|| backoff.clamp(MIN_WAIT, MAX_WAIT)))
    }

    /// Note how the attempt for a day ended.
    pub fn record(
        &mut self,
        key: Key,
        attempt: Attempt,
        signature: Signature,
        now: Instant,
        timing: &Timing,
    ) {
        self.busy = false;
        self.outcome = attempt.outcome;
        self.last_attempt.insert(key.clone(), now);
        if attempt.delivered {
            self.failed.remove(&key);
            if self.failed.is_empty() {
                self.failures = 0;
            }
            return;
        }
        self.failed.insert(key);
        self.failed_signature = Some(signature);
        let backoff = timing
            .retry_interval
            .saturating_mul(1 << self.failures.min(6));
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now + backoff.min(timing.max_retry_interval));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const TIMING: Timing = Timing {
        min_interval: Duration::from_secs(3),
        retry_interval: Duration::from_secs(30),
        max_retry_interval: Duration::from_secs(900),
    };
    const FAILED: Attempt = Attempt::failed("failed", "network_error", None);

    fn day(name: &str) -> Key {
        ("yslzm".to_owned(), name.to_owned())
    }

    fn shown(revision: i64) -> Arc<Value> {
        Arc::new(json!(revision))
    }

    /// The next job as (day, revision, remote).
    fn take(state: &mut State, now: Instant) -> Option<(String, i64, bool)> {
        match state.next(now, &TIMING) {
            Next::Job(job) => Some((job.key.1, job.snapshot.as_i64().unwrap(), job.remote)),
            Next::Wait(_) | Next::Stop => None,
        }
    }

    fn job(name: &str, revision: i64, remote: bool) -> Option<(String, i64, bool)> {
        Some((name.to_owned(), revision, remote))
    }

    #[test]
    fn cards_go_first_and_a_board_save_waits_for_its_own_day() {
        let now = Instant::now();
        let mut state = State::default();
        state.save_local(day("1"), shown(1), 32);
        state.save_local(day("2"), shown(2), 32);
        state.submit(day("3"), shown(3), 32);
        assert_eq!(take(&mut state, now), job("3", 3, true));
        state.record(
            day("3"),
            Attempt::done("sent"),
            Signature::default(),
            now,
            &TIMING,
        );

        // The same day is not attempted again for three seconds; other days need not wait.
        state.submit(day("3"), shown(4), 32);
        state.save_local(day("3"), shown(5), 32);
        assert_eq!(take(&mut state, now), job("1", 1, false));
        assert_eq!(take(&mut state, now), job("2", 2, false));
        assert_eq!(take(&mut state, now), None);
        let later = now + TIMING.min_interval;
        assert_eq!(take(&mut state, later), job("3", 4, true));
        assert_eq!(take(&mut state, later), job("3", 5, false));
    }

    #[test]
    fn a_new_snapshot_replaces_what_is_queued_and_old_days_are_forgotten() {
        let now = Instant::now();
        let mut state = State::default();
        state.submit(day("1"), shown(1), 2);
        state.save_local(day("2"), shown(2), 2);
        state.submit(day("2"), shown(3), 2);
        state.submit(day("2"), shown(4), 2);
        state.submit(day("3"), shown(5), 2);
        assert_eq!(take(&mut state, now), job("2", 4, true));
        assert_eq!(take(&mut state, now), job("3", 5, true));
        assert_eq!(take(&mut state, now), None);
    }

    #[test]
    fn failures_back_off_until_the_newest_snapshot_is_delivered() {
        let mut now = Instant::now();
        let mut state = State::default();
        state.submit(day("1"), shown(1), 32);
        for seconds in [30, 60, 120, 240, 480, 900, 900] {
            assert_eq!(take(&mut state, now), job("1", 1, true));
            state.record(day("1"), FAILED, Signature::default(), now, &TIMING);
            assert!(!state.delivered());
            now += Duration::from_secs(seconds);
            assert_eq!(take(&mut state, now - Duration::from_secs(1)), None);
        }
        assert_eq!(take(&mut state, now), job("1", 1, true));
        state.record(
            day("1"),
            Attempt::done("sent"),
            Signature::default(),
            now,
            &TIMING,
        );
        assert!(state.delivered());
        assert!(matches!(state.next(now, &TIMING), Next::Wait(None)));
    }

    #[test]
    fn a_flush_or_a_changed_file_ends_the_wait() {
        let now = Instant::now();
        let mut state = State::default();
        let fail = |state: &mut State| {
            state.record(day("1"), FAILED, Signature::default(), now, &TIMING);
        };
        state.submit(day("1"), shown(1), 32);
        assert!(take(&mut state, now).is_some());
        fail(&mut state);

        state.submit(day("1"), shown(2), 32);
        assert_eq!(take(&mut state, now), None);
        state.force = true;
        assert_eq!(take(&mut state, now), job("1", 2, true));
        assert!(!state.force);
        fail(&mut state);

        let later = now + TIMING.min_interval;
        state.notice(Signature::default());
        assert_eq!(take(&mut state, later), None);
        let changed = Signature {
            paused: true,
            ..Signature::default()
        };
        state.notice(changed);
        assert_eq!(take(&mut state, later), job("1", 2, true));
    }

    #[test]
    fn stopping_attempts_what_is_queued_once() {
        let now = Instant::now();
        let mut state = State::default();
        state.submit(day("1"), shown(1), 32);
        state.stopping = true;
        assert!(!state.submit(day("2"), shown(2), 32));
        assert!(!state.save_local(day("2"), shown(2), 32));
        assert_eq!(take(&mut state, now), job("1", 1, true));
        state.record(day("1"), FAILED, Signature::default(), now, &TIMING);
        assert!(matches!(state.next(now, &TIMING), Next::Stop));
    }
}
