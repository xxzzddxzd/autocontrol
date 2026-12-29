//! The delivery thread: the bot and its bindings, the card's identity, and the board saves.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde_json::Value;
use uuid::Uuid;

use super::queue::{Attempt, Job, Next, Timing};
use super::{Options, Render, Shared};
use crate::lark::client::{Config, DeliveryError, FeishuClient};
use crate::lark::store::{BoardRow, BoardStore, Changes, Sanitizer, StoreError};
use crate::lark::switch::{
    QUOTA_FILE, epoch, is_older, is_running, next_month, read_pause, switched_off, write_pause,
};
use crate::lark::{assets, digest};
use crate::locks::{self, Lock, LockError};

const LOCK_FILE: &str = ".daily-board-publish.lock";
/// The server replays a create with the same UUID for an hour.
const UUID_WINDOW_SECONDS: f64 = 3500.0;
const ICON_RETRY: Duration = Duration::from_secs(3600);
/// Board only, by design.
const NO_BOT: &[&str] = &["config_missing", "chat_id_missing"];
/// The board's chat key when there is no bot.
const LOCAL_CHAT: &str = "local";
const STORAGE_ERROR: Attempt = Attempt::failed("failed", "storage_error", None);

/// Modification time (seconds, nanoseconds), size and inode.
type FileSignature = Option<(i64, i64, u64, u64)>;

fn file_signature(path: &Path) -> FileSignature {
    let info = fs::metadata(path).ok()?;
    Some((info.mtime(), info.mtime_nsec(), info.size(), info.ino()))
}

/// Everything that decides where cards go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Signature {
    pub config: FileSignature,
    pub switch: FileSignature,
    pub quota: FileSignature,
    pub paused: bool,
}

enum Failure {
    Delivery(DeliveryError),
    Storage,
}

impl From<DeliveryError> for Failure {
    fn from(error: DeliveryError) -> Self {
        Self::Delivery(error)
    }
}

impl From<StoreError> for Failure {
    fn from(_: StoreError) -> Self {
        Self::Storage
    }
}

impl From<LockError> for Failure {
    fn from(_: LockError) -> Self {
        Self::Storage
    }
}

#[derive(Clone)]
struct Backend {
    signature: Signature,
    store: Arc<BoardStore>,
    /// `None` while cards are switched off or paused.
    client: Option<Arc<FeishuClient>>,
    chat_id: String,
}

/// The saved row of one day in one chat.
struct Binding<'a> {
    store: &'a BoardStore,
    project: &'a str,
    day: &'a str,
    chat_id: &'a str,
}

impl<'a> Binding<'a> {
    fn new(store: &'a BoardStore, chat_id: &'a str, snapshot: &'a Value) -> Self {
        let text = |field: &str| {
            snapshot
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        Self {
            store,
            project: text("project"),
            day: text("service_day"),
            chat_id,
        }
    }

    /// An empty row when nothing is saved yet.
    fn row(&self) -> Result<BoardRow, StoreError> {
        let row = self.store.get(self.project, self.day, self.chat_id)?;
        Ok(row.unwrap_or_default())
    }

    fn save(&self, changes: &Changes<'_>) -> Result<(), StoreError> {
        self.store
            .save(self.project, self.day, self.chat_id, changes)
    }
}

fn is_stale(snapshot: &Value, row: &BoardRow) -> bool {
    row.snapshot
        .as_ref()
        .is_some_and(|saved| is_older(snapshot, saved))
}

/// Serialize card delivery across daemon and manual processes.
fn delivery_lock(store: &BoardStore) -> Result<Lock, LockError> {
    locks::wait(&store.path().with_file_name(LOCK_FILE))
}

fn stable_uuid(namespace: &str, binding: &Binding<'_>) -> String {
    let Binding {
        project,
        day,
        chat_id,
        ..
    } = binding;
    let name = format!("{namespace}/{project}/{day}/{chat_id}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

/// How far a delivery got before it failed.
#[derive(Default)]
struct Progress {
    message_id: Option<String>,
    recovering: bool,
}

/// The uploaded image of the current bot.
enum Spinner {
    Unknown,
    Ready(String),
    RetryAt(Instant),
}

pub struct Worker {
    options: Options,
    timing: Timing,
    quota_path: Option<PathBuf>,
    render: Render,
    sanitizer: Sanitizer,
    shared: Arc<Shared>,
    quota_until: f64,
    /// The shared quota file could not be written, or there is none.
    quota_in_memory: bool,
    backend: Option<Backend>,
    /// For board saves that need no bot.
    board: Option<Arc<BoardStore>>,
    local_chat: Option<(Signature, String)>,
    spinner: Spinner,
}

impl Worker {
    pub fn new(
        options: Options,
        render: Render,
        sanitizer: Sanitizer,
        shared: Arc<Shared>,
    ) -> Self {
        let quota_path = options
            .switch_path
            .as_ref()
            .map(|switch| switch.with_file_name(QUOTA_FILE));
        Self {
            timing: options.timing(),
            quota_in_memory: quota_path.is_none(),
            quota_path,
            options,
            render,
            sanitizer,
            shared,
            quota_until: 0.0,
            backend: None,
            board: None,
            local_chat: None,
            spinner: Spinner::Unknown,
        }
    }

    pub fn run(mut self) {
        while let Some(job) = self.next_job() {
            // Nothing from rendering, SQLite or the network may end this thread.
            if job.remote {
                let attempt = catch_unwind(AssertUnwindSafe(|| self.deliver(&job.snapshot)))
                    .unwrap_or(Attempt::failed("failed", "publisher_error", None));
                let signature = self.signature();
                self.shared.lock().record(
                    job.key,
                    attempt,
                    signature,
                    Instant::now(),
                    &self.timing,
                );
            } else {
                // A board save has no status of its own; the next one replaces it.
                let _ = catch_unwind(AssertUnwindSafe(|| self.deliver_local(&job.snapshot)));
                self.shared.lock().busy = false;
            }
            self.shared.changed.notify_all();
        }
        self.shared.lock().finished = true;
        self.shared.changed.notify_all();
    }

    /// Wait for the next job; `None` when stopping.
    fn next_job(&self) -> Option<Job> {
        let changed = &self.shared.changed;
        let mut state = self.shared.lock();
        loop {
            let now = Instant::now();
            if state.is_backing_off(now) {
                state.notice(self.signature());
            }
            state = match state.next(now, &self.timing) {
                Next::Job(job) => return Some(job),
                Next::Stop => return None,
                Next::Wait(None) => changed.wait(state).unwrap_or_else(PoisonError::into_inner),
                Next::Wait(Some(time)) => {
                    changed
                        .wait_timeout(state, time)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }

    // -- where cards go ------------------------------------------------------

    fn signature(&self) -> Signature {
        let signature = |path: &Option<PathBuf>| path.as_deref().and_then(file_signature);
        Signature {
            config: file_signature(&self.options.config_path),
            switch: signature(&self.options.switch_path),
            quota: signature(&self.quota_path),
            paused: self.is_paused(),
        }
    }

    /// Whether cards wait for next month's quota.
    ///
    /// The shared file decides, so switching cards on (which deletes it) lifts the pause in every
    /// scheduler; memory is used only when the file cannot be written.
    fn is_paused(&self) -> bool {
        let until = match &self.quota_path {
            Some(path) if !self.quota_in_memory => read_pause(path).unwrap_or(0.0),
            _ => self.quota_until,
        };
        until > epoch()
    }

    fn pause_for_quota(&mut self) {
        self.quota_until = next_month(Timestamp::now());
        // When the file cannot be written, this project still pauses.
        self.quota_in_memory = self
            .quota_path
            .as_ref()
            .is_none_or(|path| write_pause(path, self.quota_until).is_err());
    }

    fn is_switched_off(&self) -> bool {
        self.options
            .switch_path
            .as_deref()
            .is_some_and(switched_off)
    }

    /// The usual chat key, so turning cards back on finds the same card.
    fn board_chat(&self) -> String {
        Config::load(&self.options.config_path)
            .ok()
            .and_then(|config| config.chat_id().map(str::to_owned))
            .unwrap_or_else(|| LOCAL_CHAT.to_owned())
    }

    fn open_store(&self) -> Result<Arc<BoardStore>, StoreError> {
        BoardStore::open(&self.options.db_path, self.sanitizer.clone()).map(Arc::new)
    }

    fn board(&mut self) -> Result<Arc<BoardStore>, StoreError> {
        if let Some(store) = &self.board {
            return Ok(Arc::clone(store));
        }
        let store = self.open_store()?;
        self.board = Some(Arc::clone(&store));
        Ok(store)
    }

    fn current_backend(&self, signature: Signature) -> Option<&Backend> {
        self.backend
            .as_ref()
            .filter(|backend| backend.signature == signature)
    }

    fn backend(&mut self) -> Result<Backend, Failure> {
        let signature = self.signature();
        if let Some(backend) = self.current_backend(signature) {
            return Ok(backend.clone());
        }
        let replaced = self.backend.take().is_some();
        let (client, chat_id) = if self.is_switched_off() || self.is_paused() {
            (None, self.board_chat())
        } else {
            let config = Config::load(&self.options.config_path)?;
            let chat_id = config
                .chat_id()
                .ok_or(DeliveryError::new("chat_id_missing"))?
                .to_owned();
            let client = (self.options.client_factory)(config);
            (Some(Arc::new(client)), chat_id)
        };
        let backend = Backend {
            signature,
            store: self.open_store()?,
            client,
            chat_id,
        };
        self.backend = Some(backend.clone());
        if backend.client.is_some() {
            // A new bot needs its own uploads.
            self.spinner = Spinner::Unknown;
        }
        if replaced {
            // Bring every remembered day to the new target.
            self.shared.lock().requeue_latest();
        }
        Ok(backend)
    }

    // -- the web board -------------------------------------------------------

    /// The store and chat key for board saves, without contacting Feishu.
    fn local_target(&mut self) -> Result<(Arc<BoardStore>, String), StoreError> {
        let signature = self.signature();
        if let Some(backend) = self.current_backend(signature) {
            return Ok((Arc::clone(&backend.store), backend.chat_id.clone()));
        }
        let store = self.board()?;
        let chat_id = match &self.local_chat {
            Some((known, chat_id)) if *known == signature => chat_id.clone(),
            _ => self.board_chat(),
        };
        self.local_chat = Some((signature, chat_id.clone()));
        Ok((store, chat_id))
    }

    /// Save in-round progress without touching the card's binding.
    ///
    /// As in Python, this makes a card update that is still waiting for its retry look stale: the
    /// retry then ends as `stale_ignored` and the card waits for the next submitted snapshot.
    fn deliver_local(&mut self, snapshot: &Value) -> Result<(), Failure> {
        let (store, chat_id) = self.local_target()?;
        let _lock = delivery_lock(&store)?;
        let mut binding = Binding::new(&store, &chat_id, snapshot);
        let row = match binding.row() {
            Err(StoreError::ChatId) => {
                binding.chat_id = LOCAL_CHAT;
                binding.row()?
            }
            row => row?,
        };
        if !is_stale(snapshot, &row) {
            binding.save(&Changes {
                snapshot: Some(snapshot),
                ..Changes::default()
            })?;
        }
        Ok(())
    }

    /// Save the display without any bot (no config, or a broken one).
    fn save_for_board(&mut self, snapshot: &Value) -> Result<(), StoreError> {
        let store = self.board()?;
        let binding = Binding::new(&store, LOCAL_CHAT, snapshot);
        if is_stale(snapshot, &binding.row()?) {
            return Ok(());
        }
        binding.save(&Changes {
            snapshot: Some(snapshot),
            delivery_status: Some("local"),
            ..Changes::default()
        })
    }

    /// Cards are off or paused: save the newest display and call nothing.
    fn keep_local(&self, binding: &Binding<'_>, snapshot: &Value) -> Result<Attempt, StoreError> {
        if is_stale(snapshot, &binding.row()?) {
            return Ok(Attempt::done("stale_ignored"));
        }
        let mut attempt = Attempt::done("local");
        if !self.is_switched_off() && self.is_paused() {
            attempt.outcome.status = "quota_paused";
            attempt.outcome.error_code = Some("quota_exhausted");
        }
        binding.save(&Changes {
            snapshot: Some(snapshot),
            delivery_status: Some(attempt.outcome.status),
            error_code: Some(attempt.outcome.error_code),
            ..Changes::default()
        })?;
        Ok(attempt)
    }

    // -- the card ------------------------------------------------------------

    fn deliver(&mut self, snapshot: &Value) -> Attempt {
        let backend = match self.backend() {
            Ok(backend) => backend,
            Err(Failure::Delivery(error)) => {
                // No usable bot: the board still gets the display. Keep retrying, so a config
                // written later sends the newest display to its card.
                let _ = self.save_for_board(snapshot);
                let status = if NO_BOT.contains(&error.code) {
                    "local"
                } else {
                    "failed"
                };
                return Attempt::failed(status, error.code, error.api_code);
            }
            Err(Failure::Storage) => return STORAGE_ERROR,
        };
        let Ok(_lock) = delivery_lock(&backend.store) else {
            return STORAGE_ERROR;
        };
        let binding = Binding::new(&backend.store, &backend.chat_id, snapshot);
        match &backend.client {
            Some(client) => self.publish(client, &binding, snapshot),
            None => self.keep_local(&binding, snapshot).unwrap_or(STORAGE_ERROR),
        }
    }

    /// The uploaded spinner; while it cannot be uploaded, cards use static icons.
    fn spinner(&mut self, client: &FeishuClient) -> Option<String> {
        match &self.spinner {
            Spinner::Ready(key) => return Some(key.clone()),
            Spinner::RetryAt(at) if Instant::now() < *at => return None,
            _ => {}
        }
        let key = assets::spinner_key(&self.options.private, client).ok();
        self.spinner = match &key {
            Some(key) => Spinner::Ready(key.clone()),
            None => Spinner::RetryAt(Instant::now() + ICON_RETRY),
        };
        key
    }

    fn publish(
        &mut self,
        client: &FeishuClient,
        binding: &Binding<'_>,
        snapshot: &Value,
    ) -> Attempt {
        let spinner = if is_running(snapshot) {
            self.spinner(client)
        } else {
            None
        };
        let Some(card) = (self.render)(snapshot, spinner.as_deref()) else {
            // Trying the same snapshot again cannot help; the next one may.
            return Attempt {
                delivered: true,
                ..Attempt::failed("failed", "invalid_card", None)
            };
        };
        let mut progress = Progress::default();
        let error = match self.send(client, binding, snapshot, &card, &mut progress) {
            Ok(attempt) => return attempt,
            Err(Failure::Storage) => return STORAGE_ERROR,
            Err(Failure::Delivery(error)) => error,
        };

        let uncertain = error.uncertain || (progress.message_id.is_none() && progress.recovering);
        let exhausted = error.code == "quota_exhausted";
        let state = if exhausted {
            // Nothing helps before the 1st: pause every project's cards until then and keep the
            // display for the board. Not retried.
            self.pause_for_quota();
            "quota_paused"
        } else if !uncertain {
            "failed"
        } else if progress.message_id.is_some() {
            "update_uncertain"
        } else {
            "create_uncertain"
        };
        // The delivery's own error is what the status reports.
        let _ = binding.save(&Changes {
            snapshot: Some(snapshot),
            delivery_status: Some(state),
            error_code: Some(Some(error.code)),
            ..Changes::default()
        });
        let status = if exhausted {
            "quota_paused"
        } else if uncertain {
            "uncertain"
        } else {
            "failed"
        };
        Attempt {
            delivered: exhausted,
            ..Attempt::failed(status, error.code, error.api_code)
        }
    }

    fn send(
        &self,
        client: &FeishuClient,
        binding: &Binding<'_>,
        snapshot: &Value,
        card: &Value,
        progress: &mut Progress,
    ) -> Result<Attempt, Failure> {
        let content_hash = digest(card.to_string().as_bytes());
        let row = binding.row()?;
        if is_stale(snapshot, &row) {
            return Ok(Attempt::done("stale_ignored"));
        }
        let shown = Changes {
            snapshot: Some(snapshot),
            error_code: Some(None),
            ..Changes::default()
        };
        if row.message_id.is_some() && row.content_hash.as_ref() == Some(&content_hash) {
            binding.save(&Changes {
                delivery_status: Some("unchanged"),
                ..shown
            })?;
            return Ok(Attempt::done("unchanged"));
        }

        let uuid = row
            .create_uuid
            .unwrap_or_else(|| stable_uuid(&self.options.uuid_namespace, binding));
        let mut started = row.create_started_at;
        let status = row.delivery_status.as_str();
        progress.message_id = row.message_id;
        progress.recovering = progress.message_id.is_none()
            && started.is_some()
            && matches!(status, "creating" | "create_uncertain");
        if let Some(since) = started.filter(|_| progress.recovering) {
            let mut lookup_error = None;
            match client.find_card(binding.chat_id, card, since) {
                Ok(found) => progress.message_id = found,
                Err(error) => lookup_error = Some(error),
            }
            if let Some(message_id) = &progress.message_id {
                binding.save(&recovered(message_id))?;
            } else if epoch() - since >= UUID_WINDOW_SECONDS {
                // The UUID window has passed and the history did not show the card: never risk a
                // duplicate by creating another one.
                let error = lookup_error.unwrap_or(DeliveryError::new("create_result_unavailable"));
                binding.save(&Changes {
                    delivery_status: Some("create_uncertain"),
                    error_code: Some(Some(error.code)),
                    ..shown
                })?;
                return Ok(Attempt::failed("uncertain", error.code, error.api_code));
            }
        }

        if let Some(message_id) = &progress.message_id {
            binding.save(&Changes {
                delivery_status: Some("updating"),
                ..shown
            })?;
            client.update_card(message_id, card)?;
        } else {
            if matches!(status, "failed" | "quota_paused") {
                started = None; // refused outright: nothing was created
            }
            // Save the stable identity before the network call, so a crash can recover from the
            // history or replay this exact UUID.
            binding.save(&Changes {
                create_uuid: Some(&uuid),
                create_started_at: Some(*started.get_or_insert_with(epoch)),
                delivery_status: Some("creating"),
                ..shown
            })?;
            let message_id = client.send_card(binding.chat_id, card, &uuid)?;
            let message_id = progress.message_id.insert(message_id);
            if progress.recovering {
                // A replay may return the original message without this newer content: save the
                // identity, then update. If that fails, later attempts only update.
                binding.save(&recovered(message_id))?;
                client.update_card(message_id, card)?;
            }
        }
        binding.save(&Changes {
            message_id: progress.message_id.as_deref(),
            create_uuid: Some(&uuid),
            create_started_at: started,
            content_hash: Some(&content_hash),
            delivery_status: Some("sent"),
            revision: Some(row.revision + 1),
            ..shown
        })?;
        Ok(Attempt::done("sent"))
    }
}

fn recovered(message_id: &str) -> Changes<'_> {
    Changes {
        message_id: Some(message_id),
        delivery_status: Some("recovered"),
        error_code: Some(None),
        ..Changes::default()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_uuid_is_the_one_python_uses() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private/board.sqlite3");
        let store = BoardStore::open(&path, Sanitizer::default()).unwrap();
        let snapshot = json!({"project": "yslzm", "service_day": "2026-11-17"});
        let binding = Binding::new(&store, "oc_test", &snapshot);
        assert_eq!(
            stable_uuid("yslzm-daily-board", &binding),
            "7ad5d265-1554-57e2-9c76-158e3ad40037"
        );
    }

    #[test]
    fn switching_to_local_only_preserves_the_cached_spinner() {
        use std::os::unix::fs::PermissionsExt;

        use crate::lark::switch::{cards_switch_path, set_cards};

        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        let console = root.path().join("console");
        fs::create_dir(&private).unwrap();
        let config = private.join("lark_app.json");
        fs::write(
            &config,
            json!({"app_id": "cli_test", "app_secret": "s", "chat_id": "oc_test"}).to_string(),
        )
        .unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();

        let options = Options {
            switch_path: Some(cards_switch_path(&console)),
            ..Options::new(&private)
        };
        let mut worker = Worker::new(
            options,
            Box::new(|_, _| None),
            Sanitizer::default(),
            Arc::new(Shared::default()),
        );
        worker.spinner = Spinner::Ready("img_cached".to_owned());
        set_cards(false, &console).unwrap();
        let local = worker.backend().ok().unwrap();
        assert!(local.client.is_none());
        assert!(matches!(&worker.spinner, Spinner::Ready(key) if key == "img_cached"));

        set_cards(true, &console).unwrap();
        let live = worker.backend().ok().unwrap();
        assert!(live.client.is_some());
        assert!(matches!(worker.spinner, Spinner::Unknown));
    }
}
