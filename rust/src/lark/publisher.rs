//! Best-effort, latest-only delivery of one card per (project, service day, chat).
//! Port of `CardPublisher` in `autocontrol/lark/publisher.py`; both share the same files.
//!
//! Execution never waits on, or fails because of, notifications: [`CardPublisher::submit`] only
//! keeps the newest snapshot per day in memory for Feishu, while [`CardPublisher::save_local`]
//! saves in-round progress for the web board without calling Feishu. One thread loads the bot
//! config and the bindings (again when the config file changes), renders, and creates or updates
//! the day's card. After a failure only the newest submitted snapshot of each day is retried,
//! with backoff.
//!
//! A stable UUID per day makes the card's identity idempotent: an uncertain create is resolved
//! from the chat history or with the same UUID inside the server's one-hour window, never by
//! sending a second card.
//!
//! While cards are switched off, paused for the monthly quota or without a usable bot, snapshots
//! are still saved: the web board never depends on Lark.

mod queue;
mod worker;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::client::{Config, FeishuClient};
use super::store::Sanitizer;
use queue::{Key, State, Timing};
use worker::Worker;

/// Outcomes that need no further attempt.
pub const SUCCESS: &[&str] = &[
    "sent",
    "unchanged",
    "stale_ignored",
    "local",
    "quota_paused",
];

/// Draws a snapshot with an uploaded spinner image, if there is one; `None` when it cannot.
pub type Render = Box<dyn Fn(&Value, Option<&str>) -> Option<Value> + Send>;
pub type ClientFactory = Box<dyn Fn(Config) -> FeishuClient + Send>;

pub struct Options {
    /// The project's private directory.
    pub private: PathBuf,
    pub config_path: PathBuf,
    pub db_path: PathBuf,
    /// The console-wide card switch; `None` means cards always go to Lark. The shared quota pause
    /// sits next to it; without a switch the pause lives in memory.
    pub switch_path: Option<PathBuf>,
    /// Between two attempts for the same day.
    pub min_interval: Duration,
    /// After the first failure; doubles up to `max_retry_interval`.
    pub retry_interval: Duration,
    pub max_retry_interval: Duration,
    /// How many days are remembered.
    pub max_days: usize,
    pub uuid_namespace: String,
    pub client_factory: ClientFactory,
}

impl Options {
    pub fn new(private: &Path) -> Self {
        Self {
            private: private.to_owned(),
            config_path: private.join("lark_app.json"),
            db_path: private.join("daily_board.sqlite3"),
            switch_path: None,
            min_interval: Duration::from_secs(3),
            retry_interval: Duration::from_secs(30),
            max_retry_interval: Duration::from_secs(900),
            max_days: 32,
            uuid_namespace: "yslzm-daily-board".to_owned(),
            client_factory: Box::new(FeishuClient::new),
        }
    }

    fn timing(&self) -> Timing {
        let retry_interval = self.retry_interval.max(Duration::from_millis(10));
        Timing {
            min_interval: self.min_interval,
            retry_interval,
            max_retry_interval: self.max_retry_interval.max(retry_interval),
        }
    }
}

/// How the last attempt ended, and what is still queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublisherStatus {
    pub status: &'static str,
    pub error_code: Option<&'static str>,
    pub api_code: Option<i64>,
    pub pending: usize,
    pub busy: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until `done`; false when the time is up first.
    fn wait_until(
        &self,
        state: MutexGuard<'_, State>,
        deadline: Instant,
        done: impl Fn(&State) -> bool,
    ) -> bool {
        let timeout = deadline.saturating_duration_since(Instant::now());
        let (_state, result) = self
            .changed
            .wait_timeout_while(state, timeout, |state| !done(state))
            .unwrap_or_else(PoisonError::into_inner);
        !result.timed_out()
    }
}

pub struct CardPublisher {
    shared: Arc<Shared>,
    sanitizer: Sanitizer,
    max_days: usize,
}

impl CardPublisher {
    /// Start the delivery thread. It fails only when the system refuses a new thread.
    pub fn start(options: Options, render: Render, sanitizer: Sanitizer) -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let publisher = Self {
            shared: Arc::clone(&shared),
            sanitizer: sanitizer.clone(),
            max_days: options.max_days.max(1),
        };
        let worker = Worker::new(options, render, sanitizer, shared);
        thread::Builder::new()
            .name("autocontrol-card".to_owned())
            .spawn(move || worker.run())?;
        Ok(publisher)
    }

    pub fn status(&self) -> PublisherStatus {
        let state = self.shared.lock();
        PublisherStatus {
            status: state.outcome.status,
            error_code: state.outcome.error_code,
            api_code: state.outcome.api_code,
            pending: state.pending.len(),
            busy: state.busy,
        }
    }

    fn clean(&self, snapshot: &Value) -> Option<(Key, Arc<Value>)> {
        let clean = self.sanitizer.clean(snapshot).ok()?;
        let text = |field: &str| {
            let text = clean.get(field)?.as_str()?;
            (!text.is_empty()).then(|| text.to_owned())
        };
        let key = (text("project")?, text("service_day")?);
        Some((key, Arc::new(clean)))
    }

    /// Remember the newest display for its day and queue a card refresh. Never waits for the
    /// delivery; false when the snapshot is invalid or the publisher is closing.
    pub fn submit(&self, snapshot: &Value) -> bool {
        let Some((key, clean)) = self.clean(snapshot) else {
            return false;
        };
        let accepted = self.shared.lock().submit(key, clean, self.max_days);
        self.shared.changed.notify_all();
        accepted
    }

    /// Save the newest display for the web board only, without calling Feishu.
    pub fn save_local(&self, snapshot: &Value) -> bool {
        let Some((key, clean)) = self.clean(snapshot) else {
            return false;
        };
        let accepted = self.shared.lock().save_local(key, clean, self.max_days);
        self.shared.changed.notify_all();
        accepted
    }

    /// Attempt everything queued now, bypassing throttle and backoff.
    ///
    /// True once every queued day has been attempted within the timeout; [`Self::status`] tells
    /// whether the last attempt succeeded.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        state.force = true;
        self.shared.changed.notify_all();
        self.shared.wait_until(state, deadline, State::is_idle)
    }

    /// Whether the newest display of every remembered day is on its card.
    pub fn delivered(&self) -> bool {
        self.shared.lock().delivered()
    }

    /// Flush and stop; true when both were done within the timeout.
    pub fn close(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let flushed = self.flush(timeout);
        self.stop();
        let state = self.shared.lock();
        self.shared
            .wait_until(state, deadline, |state| state.finished)
            && flushed
    }

    fn stop(&self) {
        self.shared.lock().stopping = true;
        self.shared.changed.notify_all();
    }
}

impl Drop for CardPublisher {
    /// The thread attempts what is queued and ends by itself.
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests;
