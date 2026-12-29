//! Port of the publisher cases in `tests/test_publisher.py`. Feishu is a fake transport and every
//! file is in a temporary directory.

use std::collections::BTreeSet;
use std::fs::{self, Permissions};
use std::mem::discriminant;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{CardPublisher, Options};
use crate::lark::client::{Body, DeliveryError, FeishuClient, Method, Request, Transport};
use crate::lark::replace_private;
use crate::lark::store::{BoardRow, BoardStore, Changes, Sanitizer};
use crate::lark::switch::{cards_state, cards_switch_path, epoch, next_month, set_cards};

const DAY: &str = "2026-11-17";
const WAIT: Duration = Duration::from_secs(10);

/// A request other than a login; `text` is what the card shows.
#[derive(Debug, Clone, PartialEq)]
enum Call {
    Send {
        chat_id: String,
        text: String,
        uuid: String,
    },
    Update {
        message_id: String,
        text: String,
    },
    Find,
    Upload,
}

impl Call {
    fn read(request: &Request<'_>) -> Self {
        let field = |body: &Value, name: &str| body[name].as_str().unwrap().to_owned();
        let text = |body: &Value| {
            let card: Value = serde_json::from_str(&field(body, "content")).unwrap();
            field(&card["elements"][0], "content")
        };
        match (request.method, &request.body) {
            (Method::Get, _) => Self::Find,
            (Method::Post, Body::Json(body)) => Self::Send {
                chat_id: field(body, "receive_id"),
                text: text(body),
                uuid: field(body, "uuid"),
            },
            (Method::Patch, Body::Json(body)) => Self::Update {
                message_id: request.url.rsplit('/').next().unwrap().to_owned(),
                text: text(body),
            },
            _ => Self::Upload,
        }
    }
}

type Answer = Result<Value, DeliveryError>;
/// Gets the call and how many of its kind there were, itself included; `None` means success.
type Answers = Box<dyn Fn(&Call, usize) -> Option<Answer> + Send + Sync>;

struct Feishu {
    calls: Mutex<Vec<Call>>,
    answers: Answers,
}

impl Feishu {
    fn new(answers: impl Fn(&Call, usize) -> Option<Answer> + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::default(),
            answers: Box::new(answers),
        })
    }

    fn working() -> Arc<Self> {
        Self::new(|_, _| None)
    }

    /// The first send waits: it reports on the receiver and goes on once the sender is used.
    fn slow() -> (Arc<Self>, Receiver<()>, Sender<()>) {
        let (enter, entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let released = Mutex::new(released);
        let feishu = Self::new(move |call, nth| {
            if matches!(call, Call::Send { .. }) && nth == 1 {
                enter.send(()).unwrap();
                released.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            None
        });
        (feishu, entered, release)
    }

    fn answer(&self, call: &Call) -> Answer {
        let nth = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(call.clone());
            let same = |other: &&Call| discriminant(*other) == discriminant(call);
            calls.iter().filter(same).count()
        };
        (self.answers)(call, nth).unwrap_or_else(|| {
            let data = match call {
                Call::Find => json!({"items": [], "has_more": false}),
                Call::Upload => json!({"image_key": "img_v3_spinner"}),
                Call::Send { .. } | Call::Update { .. } => json!({"message_id": "om_test"}),
            };
            Ok(json!({"code": 0, "data": data}))
        })
    }

    fn transport(self: &Arc<Self>) -> Transport {
        let feishu = Arc::clone(self);
        Box::new(move |request: &Request<'_>| {
            if request.url.contains("/auth/") {
                return Ok(json!({"code": 0, "tenant_access_token": "t-1", "expire": 7200}));
            }
            feishu.answer(&Call::read(request))
        })
    }

    /// Every attempted send as (chat, text, uuid), refused ones included.
    fn sent(&self) -> Vec<(String, String, String)> {
        let calls = self.calls.lock().unwrap();
        let sent = calls.iter().filter_map(|call| match call {
            Call::Send {
                chat_id,
                text,
                uuid,
            } => Some((chat_id.clone(), text.clone(), uuid.clone())),
            _ => None,
        });
        sent.collect()
    }

    /// Every attempted update as (message, text).
    fn updated(&self) -> Vec<(String, String)> {
        let calls = self.calls.lock().unwrap();
        let updated = calls.iter().filter_map(|call| match call {
            Call::Update { message_id, text } => Some((message_id.clone(), text.clone())),
            _ => None,
        });
        updated.collect()
    }

    fn uploads(&self) -> usize {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| **call == Call::Upload).count()
    }
}

fn uncertain(code: &'static str) -> Option<Answer> {
    Some(Err(DeliveryError {
        uncertain: true,
        ..DeliveryError::new(code)
    }))
}

fn refused(code: &'static str, api_code: i64) -> Option<Answer> {
    Some(Err(DeliveryError {
        api_code: Some(api_code),
        ..DeliveryError::new(code)
    }))
}

fn on(day: &str, current: i64) -> Value {
    json!({
        "schema": 1, "project": "yslzm", "service_day": day, "discovered": true, "running": true,
        "tasks": [{
            "task_id": "cardbook", "title": "事件簿", "phase": "cardbook", "status": "running",
            "current": current, "total": 12, "unit": "次",
        }],
        "summary": {"completed": 0, "running": 1},
    })
}

fn snapshot(current: i64) -> Value {
    on(DAY, current)
}

fn title() -> String {
    format!("yslzm · {DAY}")
}

fn render(snapshot: &Value, _spinner: Option<&str>) -> Option<Value> {
    let title = format!("yslzm · {}", snapshot["service_day"].as_str()?);
    Some(json!({
        "config": {"update_multi": true},
        "header": {"title": {"tag": "plain_text", "content": title}},
        "elements": [{
            "tag": "markdown", "content": snapshot["tasks"][0]["current"].to_string(),
        }],
    }))
}

fn sanitizer() -> Sanitizer {
    Sanitizer {
        phases: BTreeSet::from(["cardbook".to_owned()]),
        ..Sanitizer::default()
    }
}

/// A private directory without a bot.
fn no_bot() -> TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
    root
}

fn write_config(private: &Path, chat_id: Option<&str>) {
    let config =
        json!({"app_id": "cli_test", "app_secret": "test_only_secret", "chat_id": chat_id});
    replace_private(&private.join("lark_app.json"), &config).unwrap();
}

/// A private directory with a bot for the chat `oc_test`.
fn private() -> TempDir {
    let root = no_bot();
    write_config(root.path(), Some("oc_test"));
    root
}

fn options(private: &TempDir, feishu: &Arc<Feishu>) -> Options {
    let feishu = Arc::clone(feishu);
    Options {
        min_interval: Duration::ZERO,
        client_factory: Box::new(move |config| {
            FeishuClient::with_transport(config, feishu.transport(), Box::new(Instant::now))
        }),
        ..Options::new(private.path())
    }
}

fn start(options: Options) -> CardPublisher {
    CardPublisher::start(options, Box::new(render), sanitizer()).unwrap()
}

fn publisher(private: &TempDir, feishu: &Arc<Feishu>) -> CardPublisher {
    start(options(private, feishu))
}

/// Submit and wait for the attempt.
fn show(card: &CardPublisher, snapshot: &Value) {
    assert!(card.submit(snapshot));
    assert!(card.flush(WAIT));
}

fn store(private: &TempDir) -> BoardStore {
    BoardStore::open(&private.path().join("daily_board.sqlite3"), sanitizer()).unwrap()
}

fn row(private: &TempDir, chat_id: &str) -> BoardRow {
    store(private).get("yslzm", DAY, chat_id).unwrap().unwrap()
}

fn saved_progress(row: &BoardRow) -> i64 {
    row.snapshot.as_ref().unwrap()["tasks"][0]["current"]
        .as_i64()
        .unwrap()
}

fn wait_for(done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "nothing happened in time");
        thread::sleep(Duration::from_millis(10));
    }
}

fn pair(message_id: &str, text: &str) -> (String, String) {
    (message_id.to_owned(), text.to_owned())
}

#[test]
fn the_daily_message_is_reused_across_a_restart() {
    let (private, feishu) = (private(), Feishu::working());
    for current in [1, 2] {
        let card = publisher(&private, &feishu);
        assert!(card.submit(&snapshot(current)));
        assert!(card.close(WAIT));
    }
    assert_eq!(feishu.sent().len(), 1);
    assert_eq!(feishu.updated(), [pair("om_test", "2")]);
    let row = row(&private, "oc_test");
    assert_eq!((saved_progress(&row), row.revision), (2, 2));
}

#[test]
fn an_unchanged_card_is_not_sent_again_and_days_are_separate() {
    let (private, feishu) = (private(), Feishu::working());
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    show(&card, &snapshot(1));
    assert_eq!(card.status().status, "unchanged");
    assert!(card.submit(&on("2026-11-18", 1)));
    assert!(card.close(WAIT));
    let sent = feishu.sent();
    assert_eq!(sent.len(), 2);
    assert_ne!(sent[0].2, sent[1].2);
    assert!(feishu.updated().is_empty());
}

#[test]
fn the_latest_progress_replaces_queued_updates() {
    let private = private();
    let (feishu, entered, release) = Feishu::slow();
    let card = publisher(&private, &feishu);
    assert!(card.submit(&snapshot(1)));
    entered.recv_timeout(WAIT).unwrap();
    for current in 2..10 {
        assert!(card.submit(&snapshot(current)));
    }
    release.send(()).unwrap();
    assert!(card.close(WAIT));
    assert_eq!(feishu.sent().len(), 1);
    assert_eq!(feishu.updated(), [pair("om_test", "9")]);
}

#[test]
fn an_uncertain_create_is_found_in_the_history() {
    let private = private();
    let feishu = Feishu::new(|call, _| match call {
        Call::Send { .. } => uncertain("timeout"),
        Call::Find => Some(found("om_recovered")),
        _ => None,
    });
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    assert_eq!(card.status().status, "uncertain");
    assert!(card.submit(&snapshot(2)));
    assert!(card.close(WAIT));
    assert_eq!(feishu.sent().len(), 1);
    assert_eq!(feishu.updated(), [pair("om_recovered", "2")]);
}

#[test]
fn an_uncertain_create_is_retried_with_the_same_uuid() {
    let private = private();
    let feishu = Feishu::new(|call, nth| match call {
        Call::Send { .. } if nth == 1 => uncertain("timeout"),
        _ => None,
    });
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    assert!(card.submit(&snapshot(2)));
    assert!(card.close(WAIT));
    let sent = feishu.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].2, sent[1].2);
}

#[test]
fn a_replayed_create_is_updated_before_its_hash_is_saved() {
    let private = private();
    let feishu = Feishu::new(|call, nth| match call {
        Call::Find => refused("permission_denied", 230_027),
        Call::Send { .. } if nth == 1 => uncertain("timeout"),
        _ => None,
    });
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    show(&card, &snapshot(9));
    let sent = feishu.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].2, sent[1].2);
    assert_eq!(feishu.updated(), [pair("om_test", "9")]);
    show(&card, &snapshot(9));
    assert_eq!(feishu.updated().len(), 1);
    assert!(card.close(WAIT));
}

#[test]
fn a_failed_update_after_a_replay_keeps_the_message() {
    let private = private();
    let feishu = Feishu::new(|call, nth| match call {
        Call::Find => refused("permission_denied", 230_027),
        Call::Send { .. } if nth == 1 => uncertain("timeout"),
        Call::Update { .. } if nth == 1 => uncertain("network_error"),
        _ => None,
    });
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    show(&card, &snapshot(9));
    let saved = row(&private, "oc_test");
    assert_eq!(saved.message_id.as_deref(), Some("om_test"));
    assert_eq!(saved.content_hash, None);
    assert_eq!(card.status().status, "uncertain");

    show(&card, &snapshot(9));
    assert_eq!((feishu.sent().len(), feishu.updated().len()), (2, 2));
    assert!(row(&private, "oc_test").content_hash.is_some());
    assert!(card.close(WAIT));
}

#[test]
fn an_expired_uncertain_create_is_not_sent_again() {
    let (private, feishu) = (private(), Feishu::working());
    let started = Changes {
        create_uuid: Some("existing-uuid"),
        create_started_at: Some(epoch() - 4000.0),
        delivery_status: Some("create_uncertain"),
        ..Changes::default()
    };
    store(&private)
        .save("yslzm", DAY, "oc_test", &started)
        .unwrap();
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    let status = card.status();
    assert_eq!(status.status, "uncertain");
    assert_eq!(status.error_code, Some("create_result_unavailable"));
    assert!(feishu.sent().is_empty());
    assert!(card.close(WAIT));
}

#[test]
fn a_refused_card_is_a_status_and_the_board_is_saved() {
    let private = private();
    let feishu = Feishu::new(|call, _| match call {
        Call::Send { .. } => refused("permission_denied", 230_027),
        _ => None,
    });
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    let status = card.status();
    assert_eq!(status.status, "failed");
    assert_eq!(status.error_code, Some("permission_denied"));
    assert_eq!(status.api_code, Some(230_027));
    assert!(!card.delivered());
    assert_eq!(saved_progress(&row(&private, "oc_test")), 1);
    assert!(card.close(WAIT));
}

#[test]
fn a_config_written_later_sends_only_the_latest_snapshot() {
    let (private, feishu) = (no_bot(), Feishu::working());
    let card = start(Options {
        retry_interval: Duration::from_millis(50),
        ..options(&private, &feishu)
    });
    for current in [1, 2, 3] {
        assert!(card.submit(&snapshot(current)));
    }
    card.flush(WAIT);
    assert_eq!(card.status().error_code, Some("config_missing"));
    write_config(private.path(), Some("oc_test"));
    wait_for(|| !feishu.sent().is_empty());
    assert!(card.flush(WAIT));
    let sent = feishu.sent();
    assert_eq!((sent.len(), sent[0].1.as_str()), (1, "3"));
    assert!(card.delivered());
    assert!(card.close(WAIT));
}

#[test]
fn a_missing_chat_is_only_a_status() {
    let (private, feishu) = (no_bot(), Feishu::working());
    write_config(private.path(), None);
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    let status = card.status();
    assert_eq!(status.status, "local");
    assert_eq!(status.error_code, Some("chat_id_missing"));
    assert!(card.close(WAIT));
}

#[test]
fn a_changed_chat_moves_the_card() {
    let (private, feishu) = (private(), Feishu::working());
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(1));
    write_config(private.path(), Some("oc_other"));
    show(&card, &snapshot(2));
    let sent = feishu.sent();
    let chats: Vec<&str> = sent.iter().map(|sent| sent.0.as_str()).collect();
    assert_eq!(chats, ["oc_test", "oc_other"]);
    assert!(card.close(WAIT));
}

#[test]
fn network_failures_are_retried_without_another_submit() {
    let private = private();
    let feishu = Feishu::new(|call, nth| match call {
        Call::Send { .. } if nth <= 2 => Some(Err(DeliveryError::new("network_error"))),
        _ => None,
    });
    let card = start(Options {
        retry_interval: Duration::from_millis(50),
        max_retry_interval: Duration::from_millis(100),
        ..options(&private, &feishu)
    });
    assert!(card.submit(&snapshot(5)));
    wait_for(|| card.delivered());
    let sent = feishu.sent();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|sent| sent.1 == "5"));
    assert!(card.close(WAIT));
}

#[test]
fn two_publishers_share_one_message() {
    let private = private();
    let (feishu, entered, release) = Feishu::slow();
    let first = publisher(&private, &feishu);
    let second = publisher(&private, &feishu);
    assert!(first.submit(&snapshot(1)));
    entered.recv_timeout(WAIT).unwrap();
    assert!(second.submit(&snapshot(2)));
    thread::sleep(Duration::from_millis(100));
    release.send(()).unwrap();
    assert!(first.flush(WAIT) && second.flush(WAIT));
    assert_eq!(feishu.sent().len(), 1);
    assert_eq!(feishu.updated(), [pair("om_test", "2")]);
    assert!(first.close(WAIT) && second.close(WAIT));
}

#[test]
fn invalid_snapshots_are_refused() {
    let card = publisher(&private(), &Feishu::working());
    for invalid in [json!(null), json!({"project": "yslzm"})] {
        assert!(!card.submit(&invalid));
        assert!(!card.save_local(&invalid));
    }
    assert!(card.close(WAIT));
}

#[test]
fn the_card_shows_the_uploaded_spinner_or_none() {
    for works in [true, false] {
        let private = private();
        let feishu = Feishu::new(move |call, _| match call {
            Call::Upload if !works => refused("permission_denied", 99_991_672),
            _ => None,
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let draw = move |snapshot: &Value, spinner: Option<&str>| {
            record.lock().unwrap().push(spinner.map(str::to_owned));
            render(snapshot, spinner)
        };
        let card =
            CardPublisher::start(options(&private, &feishu), Box::new(draw), sanitizer()).unwrap();
        show(&card, &snapshot(1));
        show(&card, &snapshot(2));
        assert!(card.close(WAIT));
        let expected = works.then(|| "img_v3_spinner".to_owned());
        assert_eq!(*seen.lock().unwrap(), [expected.clone(), expected]);
        // A failed upload is not tried again right away; the card goes out without it.
        assert_eq!((feishu.uploads(), feishu.sent().len()), (1, 1));
    }
}

#[test]
fn a_used_up_quota_pauses_every_card_until_next_month() {
    let (private, console) = (private(), no_bot());
    let with_switch = |feishu: &Arc<Feishu>| {
        start(Options {
            switch_path: Some(cards_switch_path(console.path())),
            ..options(&private, feishu)
        })
    };
    let exhausted = Feishu::new(|call, _| match call {
        Call::Send { .. } => refused("quota_exhausted", 99_991_403),
        _ => None,
    });
    let card = with_switch(&exhausted);
    show(&card, &snapshot(1));
    assert_eq!(card.status().status, "quota_paused");
    assert!(card.delivered());
    let state = cards_state(console.path(), epoch());
    assert!(state.on);
    assert_eq!(state.paused_until, Some(next_month(Timestamp::now())));

    show(&card, &snapshot(2));
    let saved = row(&private, "oc_test");
    assert_eq!(saved.delivery_status, "quota_paused");
    assert_eq!(saved_progress(&saved), 2);
    assert!(card.close(WAIT));

    // A second scheduler sees the shared pause and does not call Feishu either.
    let other = with_switch(&exhausted);
    show(&other, &snapshot(3));
    assert_eq!(other.status().status, "quota_paused");
    assert!(other.close(WAIT));
    assert_eq!(exhausted.sent().len(), 1);

    // Someone switched cards on: the newest display goes out.
    set_cards(true, console.path()).unwrap();
    let feishu = Feishu::working();
    let resumed = with_switch(&feishu);
    show(&resumed, &snapshot(4));
    assert_eq!(resumed.status().status, "sent");
    assert_eq!(feishu.sent().len(), 1);
    assert!(resumed.close(WAIT));
}

#[test]
fn without_a_bot_the_board_still_gets_every_display() {
    let (private, feishu) = (no_bot(), Feishu::working());
    let card = publisher(&private, &feishu);
    show(&card, &snapshot(5));
    let status = card.status();
    assert_eq!(status.status, "local");
    assert_eq!(status.error_code, Some("config_missing"));
    assert_eq!(saved_progress(&row(&private, "local")), 5);
    assert!(card.close(WAIT));
}

/// The chat history holds this day's card under that message id.
fn found(message_id: &str) -> Answer {
    let card = json!({"header": {"title": {"content": title()}}});
    let message = json!({
        "message_id": message_id, "msg_type": "interactive",
        "sender": {"id": "cli_test"}, "body": {"content": card.to_string()},
    });
    Ok(json!({"code": 0, "data": {"items": [message], "has_more": false}}))
}

fn revised(current: i64, revision: i64) -> Value {
    let mut snapshot = snapshot(current);
    snapshot["display_revision"] = json!(revision);
    snapshot
}

/// The display after a round: nothing is running.
fn settled(current: i64, revision: i64) -> Value {
    let mut snapshot = revised(current, revision);
    snapshot["running"] = json!(false);
    snapshot["tasks"][0]["status"] = json!("waiting");
    snapshot
}

/// Save for the board only and wait until it is written.
fn keep(card: &CardPublisher, snapshot: &Value) {
    assert!(card.save_local(snapshot));
    assert!(card.flush(WAIT));
}

#[test]
fn local_saves_update_the_board_and_keep_the_binding() {
    let (private, feishu) = (private(), Feishu::working());
    let card = publisher(&private, &feishu);
    keep(&card, &revised(1, 1));
    keep(&card, &revised(2, 2));
    assert!(feishu.calls.lock().unwrap().is_empty());
    let saved = row(&private, "oc_test");
    assert_eq!((saved_progress(&saved), saved.message_id), (2, None));

    // The end of the round creates the card once.
    show(&card, &settled(3, 3));
    assert_eq!((feishu.sent().len(), feishu.updated().len()), (1, 0));
    let sent = row(&private, "oc_test");
    assert_eq!(sent.message_id.as_deref(), Some("om_test"));
    assert_eq!(sent.delivery_status, "sent");
    assert!(sent.content_hash.is_some());

    // The next round's progress changes the board, not the binding.
    keep(&card, &revised(4, 4));
    let saved = row(&private, "oc_test");
    assert_eq!(saved_progress(&saved), 4);
    assert_eq!(saved.message_id, sent.message_id);
    assert_eq!(saved.content_hash, sent.content_hash);
    assert_eq!(saved.delivery_status, "sent");

    // The same content needs no update; other content needs one.
    show(&card, &settled(3, 5));
    assert_eq!(card.status().status, "unchanged");
    assert!(feishu.updated().is_empty());
    show(&card, &settled(9, 6));
    assert_eq!(feishu.sent().len(), 1);
    assert_eq!(feishu.updated(), [pair("om_test", "9")]);
    assert!(card.close(WAIT));
}

#[test]
fn a_local_save_keeps_an_uncertain_create_recoverable() {
    let private = private();
    let feishu = Feishu::new(|call, _| match call {
        Call::Send { .. } => uncertain("timeout"),
        Call::Find => Some(found("om_recovered")),
        _ => None,
    });
    let card = publisher(&private, &feishu);
    show(&card, &revised(1, 1));
    assert_eq!(card.status().status, "uncertain");
    keep(&card, &revised(2, 2));
    let saved = row(&private, "oc_test");
    assert_eq!(saved.delivery_status, "create_uncertain");
    assert!(saved.create_uuid.is_some());
    assert_eq!((feishu.sent().len(), feishu.updated().len()), (1, 0));

    show(&card, &revised(3, 3));
    assert_eq!(feishu.sent().len(), 1);
    assert_eq!(feishu.updated(), [pair("om_recovered", "3")]);
    assert!(card.close(WAIT));
}

#[test]
fn a_local_save_is_never_pushed() {
    let (private, console, feishu) = (private(), no_bot(), Feishu::working());
    set_cards(false, console.path()).unwrap();
    let card = start(Options {
        switch_path: Some(cards_switch_path(console.path())),
        ..options(&private, &feishu)
    });
    keep(&card, &revised(1, 1));
    set_cards(true, console.path()).unwrap();
    keep(&card, &revised(2, 2));
    assert!(feishu.sent().is_empty());
    show(&card, &revised(3, 3));
    let sent = feishu.sent();
    assert_eq!((sent.len(), sent[0].1.as_str()), (1, "3"));
    assert!(card.close(WAIT));
}

#[test]
fn a_finished_card_uploads_no_spinner() {
    let (private, feishu) = (private(), Feishu::working());
    let card = publisher(&private, &feishu);
    show(&card, &settled(12, 1));
    assert_eq!((feishu.sent().len(), feishu.uploads()), (1, 0));
    assert!(card.close(WAIT));
}

/// A known gap shared with Python: the board save makes the waiting update look stale, so the
/// card keeps its old content until the next submitted snapshot.
#[test]
fn a_local_save_drops_a_waiting_retry_as_in_python() {
    let private = private();
    let feishu = Feishu::new(|call, nth| match call {
        Call::Update { .. } if nth == 1 => Some(Err(DeliveryError::new("network_error"))),
        _ => None,
    });
    let card = start(Options {
        retry_interval: Duration::from_secs(1),
        ..options(&private, &feishu)
    });
    show(&card, &settled(1, 1));
    show(&card, &settled(2, 2));
    assert_eq!(card.status().error_code, Some("network_error"));
    keep(&card, &revised(3, 3));
    wait_for(|| card.delivered());
    assert_eq!(card.status().status, "stale_ignored");
    assert_eq!(feishu.updated(), [pair("om_test", "2")]);
    assert!(card.close(WAIT));
}
