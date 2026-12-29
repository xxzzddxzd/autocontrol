//! Private SQLite storage for card bindings and sanitized display snapshots.
//! Port of `autocontrol/lark/store.py`; both read and write the same database.
//!
//! Nothing here is an execution ledger: workers obtain eligibility, counters and progress from
//! the game server on every connection.

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params_from_iter, types};
use serde_json::{Map, Value};

use crate::board::catalog::{Catalog, TaskKind};
use crate::database;
use crate::protocol::valid_day;

const TEXT_KEYS: &[&str] = &[
    "project",
    "service_day",
    "timezone",
    "reset_at",
    "updated_at",
    "observed_at",
    "next_check_at",
    "next_run_at",
    "next_discovery_at",
    "status",
    "phase",
    "task_id",
    "title",
    "reason",
    "unit",
    "availability",
    "opens_at",
    "ends_at",
    "finished_at",
    "parent_task",
    "done_at",
    "done_how",
    "trouble",
];
const NUMBER_KEYS: &[&str] = &[
    "schema",
    "current",
    "total",
    "generation",
    "sequence",
    "display_revision",
    "fail_streak",
];
const BOOL_KEYS: &[&str] = &["discovered", "running", "seen", "opened"];
const SUMMARY_KEYS: &[&str] = &[
    "completed",
    "running",
    "waiting",
    "failed",
    "not_started",
    "blocked",
    "unavailable",
    "incomplete",
    "total",
    "unsupported",
    "complete",
    "result_unavailable",
    "closed",
];
const SENSITIVE: &[&str] = &[
    "secret",
    "token",
    "password",
    "authorization",
    "session_key",
    "webhook",
];
const HIDDEN_TEXT: &str = "[敏感内容已隐藏]";
const HIDDEN_LINK: &str = "[链接已隐藏]";

const MAX_TEXT: usize = 512;
const MAX_ROWS: usize = 256;
const MAX_COUNTS: usize = 64;
const MAX_PHASES: usize = 16;
const MAX_SLOTS: usize = 48;
const MAX_WAKES: usize = 48;
const MAX_OWNERS: usize = 8;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS boards (
    project TEXT NOT NULL,
    service_day TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    message_id TEXT,
    content_hash TEXT,
    snapshot_json TEXT,
    create_uuid TEXT,
    create_started_at REAL,
    delivery_status TEXT NOT NULL DEFAULT 'not_sent',
    error_code TEXT,
    revision INTEGER NOT NULL DEFAULT 0,
    updated_at REAL NOT NULL,
    PRIMARY KEY (project, service_day, chat_id)
)";

#[derive(Debug)]
pub enum StoreError {
    /// The snapshot is not a JSON object.
    Snapshot,
    Project,
    ServiceDay,
    ChatId,
    /// A card binding holds something that is never one.
    Metadata,
    Io(io::Error),
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapshot => f.write_str("invalid_snapshot"),
            Self::Project => f.write_str("invalid_project"),
            Self::ServiceDay => f.write_str("invalid_service_day"),
            Self::ChatId => f.write_str("invalid_chat_id"),
            Self::Metadata => f.write_str("invalid_metadata"),
            Self::Io(error) => write!(f, "board file: {error}"),
            Self::Sqlite(error) => write!(f, "board database: {error}"),
            Self::Json(error) => write!(f, "saved board: {error}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// Keeps only bounded display fields, never reports, responses or secrets.
#[derive(Debug, Clone, Default)]
pub struct Sanitizer {
    pub count_keys: BTreeSet<String>,
    pub phases: BTreeSet<String>,
}

impl Sanitizer {
    pub fn for_catalog(catalog: &Catalog) -> Self {
        Self {
            count_keys: catalog.count_keys.clone(),
            phases: catalog
                .phases
                .iter()
                .map(|(phase, _)| phase.clone())
                .collect(),
        }
    }

    pub fn clean(&self, snapshot: &Value) -> Result<Value, StoreError> {
        let source = snapshot.as_object().ok_or(StoreError::Snapshot)?;
        let mut result = self.fields(source, false);

        for key in ["tasks", "phases"] {
            if let Some(Value::Array(rows)) = source.get(key) {
                let rows = rows.iter().take(MAX_ROWS).filter_map(|row| match row {
                    Value::Object(row) => Some(Value::Object(self.fields(row, true))),
                    Value::String(phase) if key == "phases" && self.phases.contains(phase) => {
                        Some(row.clone())
                    }
                    _ => None,
                });
                result.insert(key.to_owned(), rows.collect());
            }
        }
        if let Some(Value::Array(order)) = source.get("round_phases") {
            let order = order
                .iter()
                .take(MAX_PHASES)
                .filter(|phase| self.is_phase(phase));
            result.insert("round_phases".to_owned(), order.cloned().collect());
        }
        for key in ["slot_runs", "slot_fails"] {
            if let Some(Value::Object(runs)) = source.get(key) {
                let runs: Map<String, Value> = runs
                    .iter()
                    .take(MAX_PHASES)
                    .filter(|(phase, _)| self.phases.contains(*phase))
                    .filter_map(|(phase, indexes)| {
                        let indexes: BTreeSet<u64> = indexes
                            .as_array()?
                            .iter()
                            .take(MAX_SLOTS)
                            .filter_map(Value::as_u64)
                            .filter(|index| *index < MAX_SLOTS as u64)
                            .collect();
                        Some((phase.clone(), indexes.into_iter().collect()))
                    })
                    .collect();
                result.insert(key.to_owned(), Value::Object(runs));
            }
        }
        if let Some(Value::Array(wakes)) = source.get("dynamic_candidates") {
            let wakes = wakes
                .iter()
                .take(MAX_WAKES)
                .filter(|wake| wake.as_str().is_some_and(is_stamp));
            result.insert("dynamic_candidates".to_owned(), wakes.cloned().collect());
        }
        if let Some(Value::Object(owners)) = source.get("dynamic_owners") {
            let owners: Map<String, Value> = owners
                .iter()
                .take(MAX_WAKES)
                .filter(|(stamp, _)| is_stamp(stamp))
                .filter_map(|(stamp, found)| {
                    let found = found
                        .as_array()?
                        .iter()
                        .take(MAX_OWNERS)
                        .filter(|name| name.as_str() == Some("*") || self.is_phase(name));
                    Some((stamp.clone(), found.cloned().collect()))
                })
                .collect();
            result.insert("dynamic_owners".to_owned(), Value::Object(owners));
        }
        if let Some(Value::Object(summary)) = source.get("summary") {
            let summary: Map<String, Value> = summary
                .iter()
                .filter(|(key, value)| SUMMARY_KEYS.contains(&key.as_str()) && value.is_number())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            result.insert("summary".to_owned(), Value::Object(summary));
        }
        Ok(Value::Object(result))
    }

    fn is_phase(&self, value: &Value) -> bool {
        value
            .as_str()
            .is_some_and(|phase| self.phases.contains(phase))
    }

    /// The plain fields of a snapshot or, with `row`, of one of its rows.
    fn fields(&self, source: &Map<String, Value>, row: bool) -> Map<String, Value> {
        let mut result = Map::new();
        for (key, value) in source {
            let name = key.as_str();
            let kept = match value {
                Value::String(text) if TEXT_KEYS.contains(&name) => Value::String(clean_text(text)),
                Value::String(level)
                    if row && name == "level" && TaskKind::parse(level).is_some() =>
                {
                    value.clone()
                }
                Value::Number(_) if NUMBER_KEYS.contains(&name) => value.clone(),
                Value::Bool(_) if BOOL_KEYS.contains(&name) => value.clone(),
                Value::Object(counts) if row && name == "counts" => {
                    let counts = counts.iter().take(MAX_COUNTS).filter(|(key, count)| {
                        self.count_keys.contains(*key) && !is_sensitive(key) && count.is_number()
                    });
                    Value::Object(
                        counts
                            .map(|(key, count)| (key.clone(), count.clone()))
                            .collect(),
                    )
                }
                _ => continue,
            };
            result.insert(key.clone(), kept);
        }
        result
    }
}

fn is_sensitive(text: &str) -> bool {
    let text = text.to_lowercase();
    SENSITIVE.iter().any(|word| text.contains(word))
}

fn clean_text(text: &str) -> String {
    if is_sensitive(text) {
        HIDDEN_TEXT.to_owned()
    } else {
        hide_links(text).chars().take(MAX_TEXT).collect()
    }
}

/// Replaces every `http://…` and `https://…` up to the next white space.
fn hide_links(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("http") {
        let after = &rest[at + 4..];
        let address = after
            .strip_prefix('s')
            .unwrap_or(after)
            .strip_prefix("://")
            .filter(|address| address.starts_with(|c: char| !c.is_whitespace()));
        if let Some(address) = address {
            result.push_str(&rest[..at]);
            result.push_str(HIDDEN_LINK);
            let end = address.find(char::is_whitespace).unwrap_or(address.len());
            rest = &address[end..];
        } else {
            result.push_str(&rest[..at + 4]);
            rest = after;
        }
    }
    result.push_str(rest);
    result
}

/// `2026-11-17T09:00:00` followed by `Z` or an offset such as `+08:00`.
fn is_stamp(text: &str) -> bool {
    // d: a digit, s: a sign; anything else stands for itself.
    let shape = match text.len() {
        20 => "dddd-dd-ddTdd:dd:ddZ",
        25 => "dddd-dd-ddTdd:dd:ddsdd:dd",
        _ => return false,
    };
    text.bytes()
        .zip(shape.bytes())
        .all(|(byte, expected)| match expected {
            b'd' => byte.is_ascii_digit(),
            b's' => matches!(byte, b'+' | b'-'),
            _ => byte == expected,
        })
}

/// 1 to `limit` ASCII letters, digits or characters of `extra`.
fn is_word(text: &str, limit: usize, extra: &str) -> bool {
    (1..=limit).contains(&text.len())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

fn check_identity(project: &str, service_day: &str, chat_id: &str) -> Result<(), StoreError> {
    if !is_word(project, 64, "_-") {
        return Err(StoreError::Project);
    }
    if !valid_day(service_day) {
        return Err(StoreError::ServiceDay);
    }
    if !is_word(chat_id, 128, "_-") {
        return Err(StoreError::ChatId);
    }
    Ok(())
}

/// One day's card in one chat, as saved.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoardRow {
    pub message_id: Option<String>,
    pub content_hash: Option<String>,
    pub snapshot: Option<Value>,
    pub create_uuid: Option<String>,
    pub create_started_at: Option<f64>,
    pub delivery_status: String,
    pub error_code: Option<String>,
    pub revision: i64,
    pub updated_at: f64,
}

/// What to save. A field left at `None` keeps its saved value.
#[derive(Debug, Clone, Copy, Default)]
pub struct Changes<'a> {
    pub snapshot: Option<&'a Value>,
    pub message_id: Option<&'a str>,
    pub content_hash: Option<&'a str>,
    pub create_uuid: Option<&'a str>,
    pub create_started_at: Option<f64>,
    pub delivery_status: Option<&'a str>,
    /// `Some(None)` clears the saved code.
    pub error_code: Option<Option<&'a str>>,
    pub revision: Option<i64>,
}

/// Thread-safe card bindings and the latest sanitized snapshot per day.
#[derive(Debug)]
pub struct BoardStore {
    path: PathBuf,
    sanitizer: Sanitizer,
    /// One connection at a time.
    turn: Mutex<()>,
}

impl BoardStore {
    /// Open the database, creating it for its owner only.
    pub fn open(path: &Path, sanitizer: Sanitizer) -> Result<Self, StoreError> {
        database::prepare(path)?;

        let store = Self {
            path: path.to_owned(),
            sanitizer,
            turn: Mutex::new(()),
        };
        store.connect()?.execute(SCHEMA, ())?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn connect(&self) -> Result<Connection, StoreError> {
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        Ok(connection)
    }

    pub fn get(
        &self,
        project: &str,
        service_day: &str,
        chat_id: &str,
    ) -> Result<Option<BoardRow>, StoreError> {
        check_identity(project, service_day, chat_id)?;
        let found = {
            let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
            self.connect()?
                .query_row(
                    "SELECT * FROM boards WHERE project=?1 AND service_day=?2 AND chat_id=?3",
                    (project, service_day, chat_id),
                    |row| {
                        let document: Option<String> = row.get("snapshot_json")?;
                        let board = BoardRow {
                            message_id: row.get("message_id")?,
                            content_hash: row.get("content_hash")?,
                            snapshot: None,
                            create_uuid: row.get("create_uuid")?,
                            create_started_at: row.get("create_started_at")?,
                            delivery_status: row.get("delivery_status")?,
                            error_code: row.get("error_code")?,
                            revision: row.get("revision")?,
                            updated_at: row.get("updated_at")?,
                        };
                        Ok((board, document))
                    },
                )
                .optional()?
        };
        let Some((mut board, document)) = found else {
            return Ok(None);
        };
        if let Some(document) = document.filter(|document| !document.is_empty()) {
            board.snapshot = Some(serde_json::from_str(&document)?);
        }
        Ok(Some(board))
    }

    pub fn save(
        &self,
        project: &str,
        service_day: &str,
        chat_id: &str,
        changes: &Changes<'_>,
    ) -> Result<(), StoreError> {
        check_identity(project, service_day, chat_id)?;
        let text = |value: &str| types::Value::Text(value.to_owned());
        let mut columns = vec![
            ("project", text(project)),
            ("service_day", text(service_day)),
            ("chat_id", text(chat_id)),
        ];
        let identity = columns.len();

        for (column, value) in [
            ("message_id", changes.message_id),
            ("content_hash", changes.content_hash),
            ("create_uuid", changes.create_uuid),
            ("delivery_status", changes.delivery_status),
            ("error_code", changes.error_code.flatten()),
        ] {
            if let Some(value) = value {
                if !is_word(value, 128, "_.:-") {
                    return Err(StoreError::Metadata);
                }
                columns.push((column, text(value)));
            }
        }
        if changes.error_code == Some(None) {
            columns.push(("error_code", types::Value::Null));
        }
        if let Some(started) = changes.create_started_at {
            if !started.is_finite() {
                return Err(StoreError::Metadata);
            }
            columns.push(("create_started_at", types::Value::Real(started)));
        }
        if let Some(revision) = changes.revision {
            columns.push(("revision", types::Value::Integer(revision)));
        }
        if let Some(snapshot) = changes.snapshot {
            let document = serde_json::to_string(&self.sanitizer.clean(snapshot)?)?;
            columns.push(("snapshot_json", types::Value::Text(document)));
        }
        columns.push(("updated_at", types::Value::Real(epoch_seconds())));

        let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
        let updates: Vec<String> = names[identity..]
            .iter()
            .map(|name| format!("{name}=excluded.{name}"))
            .collect();
        let sql = format!(
            "INSERT INTO boards ({}) VALUES ({}) ON CONFLICT(project,service_day,chat_id) DO UPDATE SET {}",
            names.join(","),
            vec!["?"; names.len()].join(","),
            updates.join(","),
        );
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        self.connect()?.execute(
            &sql,
            params_from_iter(columns.into_iter().map(|(_, value)| value)),
        )?;
        Ok(())
    }

    /// Read-only lookup of the newest saved display for a day.
    pub fn latest_snapshot(path: &Path, project: &str, service_day: &str) -> Option<Value> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = Connection::open_with_flags(path, flags).ok()?;
        connection.busy_timeout(Duration::from_millis(100)).ok()?;
        let document: Option<String> = connection
            .query_row(
                "SELECT snapshot_json FROM boards WHERE project=?1 AND service_day=?2 ORDER BY updated_at DESC LIMIT 1",
                (project, service_day),
                |row| row.get(0),
            )
            .ok()?;
        serde_json::from_str(&document?).ok()
    }
}

fn epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const DAY: &str = "2026-11-17";

    fn sanitizer() -> Sanitizer {
        let words = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
        Sanitizer {
            count_keys: words(&["confirmed_actions", "access_token"]),
            phases: words(&["auto", "cardbook"]),
        }
    }

    fn clean(snapshot: Value) -> Value {
        sanitizer().clean(&snapshot).unwrap()
    }

    fn snapshot(current: u64) -> Value {
        json!({
            "schema": 1,
            "project": "yslzm",
            "service_day": DAY,
            "tasks": [{"task_id": "cardbook", "title": "事件簿", "current": current}],
        })
    }

    fn store(directory: &TempDir) -> BoardStore {
        let path = directory.path().join("private").join("board.sqlite3");
        BoardStore::open(&path, sanitizer()).unwrap()
    }

    #[test]
    fn only_display_fields_are_kept() {
        let cleaned = clean(json!({
            "schema": 1,
            "running": true,
            "discovered": "yes",
            "level": "goal",
            "raw_response": {"session_key": "x"},
            "tasks": [
                {
                    "task_id": "cardbook",
                    "level": "goal",
                    "current": 1,
                    "total": "12",
                    "session_key": "x",
                    "counts": {"confirmed_actions": 1, "access_token": 23, "role_id": 1234},
                },
                {"level": "boss"},
                "cardbook",
                3,
            ],
            "phases": [{"phase": "auto", "status": "complete"}, "auto", "ghost"],
            "summary": {"completed": 1, "other": 2, "total": "3"},
        }));
        assert_eq!(
            cleaned,
            json!({
                "schema": 1,
                "running": true,
                "tasks": [
                    {
                        "task_id": "cardbook",
                        "level": "goal",
                        "current": 1,
                        "counts": {"confirmed_actions": 1},
                    },
                    {},
                ],
                "phases": [{"phase": "auto", "status": "complete"}, "auto"],
                "summary": {"completed": 1},
            })
        );
        assert!(matches!(
            sanitizer().clean(&json!([])),
            Err(StoreError::Snapshot)
        ));
    }

    #[test]
    fn secrets_links_and_long_texts_are_cut() {
        let title = |text: &str| clean(json!({"title": text}))["title"].clone();
        assert_eq!(title("my Access_TOKEN is 1"), HIDDEN_TEXT);
        assert_eq!(
            title("看 https://example.com/a?b=1 和 http://x"),
            "看 [链接已隐藏] 和 [链接已隐藏]"
        );
        assert_eq!(
            title("http https:// httphttps://x"),
            "http https:// http[链接已隐藏]"
        );
        assert_eq!(title(&"字".repeat(600)), "字".repeat(512));
    }

    #[test]
    fn schedule_fields_name_known_phases_and_real_times() {
        let wake = "2026-11-17T09:00:00+08:00";
        let cleaned = clean(json!({
            "round_phases": ["auto", "ghost", 1, "cardbook"],
            "slot_runs": {"cardbook": [2, 0, 2, 48, -1, 1.0, "1"], "ghost": [1], "auto": 1},
            "slot_fails": [],
            "dynamic_candidates": [wake, "2026-11-17T01:00:00Z", "2026-11-17T09:00:00", "soon", 1],
            "dynamic_owners": {wake: ["*", "auto", "ghost", 1], "soon": ["*"], "2026-11-17T01:00:00Z": 1},
        }));
        assert_eq!(
            cleaned,
            json!({
                "round_phases": ["auto", "cardbook"],
                "slot_runs": {"cardbook": [0, 2]},
                "dynamic_candidates": [wake, "2026-11-17T01:00:00Z"],
                "dynamic_owners": {wake: ["*", "auto"]},
            })
        );
    }

    #[test]
    fn the_database_is_private_and_drops_raw_reports() {
        let directory = TempDir::new().unwrap();
        let store = store(&directory);
        let mut value = snapshot(1);
        value["raw_response"] = json!({"session_key": "sensitive-value"});
        value["tasks"][0]["session_key"] = json!("sensitive-value");
        let changes = Changes {
            snapshot: Some(&value),
            message_id: Some("om_test"),
            ..Changes::default()
        };
        store.save("yslzm", DAY, "oc_test", &changes).unwrap();

        let row = store.get("yslzm", DAY, "oc_test").unwrap().unwrap();
        assert_eq!(row.message_id.as_deref(), Some("om_test"));
        assert_eq!(row.snapshot, Some(snapshot(1)));
        assert_eq!(
            (row.delivery_status.as_str(), row.revision),
            ("not_sent", 0)
        );

        let bytes = fs::read(store.path()).unwrap();
        let marker = b"sensitive-value";
        assert!(!bytes.windows(marker.len()).any(|part| part == marker));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.path()), 0o600);
        assert_eq!(mode(store.path().parent().unwrap()), 0o700);
    }

    #[test]
    fn saving_changes_only_the_named_fields() {
        let directory = TempDir::new().unwrap();
        let store = store(&directory);
        let first = Changes {
            create_uuid: Some("uuid-1"),
            create_started_at: Some(1.5),
            delivery_status: Some("failed"),
            error_code: Some(Some("timeout")),
            revision: Some(3),
            ..Changes::default()
        };
        store.save("yslzm", DAY, "oc_test", &first).unwrap();
        let progress = snapshot(2);
        let second = Changes {
            snapshot: Some(&progress),
            ..Changes::default()
        };
        store.save("yslzm", DAY, "oc_test", &second).unwrap();
        let row = store.get("yslzm", DAY, "oc_test").unwrap().unwrap();
        assert_eq!(row.snapshot, Some(progress));
        assert_eq!(row.create_uuid.as_deref(), Some("uuid-1"));
        assert_eq!(row.create_started_at, Some(1.5));
        assert_eq!(row.delivery_status, "failed");
        assert_eq!(row.error_code.as_deref(), Some("timeout"));
        assert_eq!(row.revision, 3);

        let cleared = Changes {
            error_code: Some(None),
            ..Changes::default()
        };
        store.save("yslzm", DAY, "oc_test", &cleared).unwrap();
        let row = store.get("yslzm", DAY, "oc_test").unwrap().unwrap();
        assert_eq!(row.error_code, None);
        assert_eq!(store.get("yslzm", DAY, "oc_other").unwrap(), None);
    }

    #[test]
    fn the_newest_display_of_a_day_is_found_in_any_chat() {
        let directory = TempDir::new().unwrap();
        let store = store(&directory);
        for (chat, current) in [("oc_one", 1), ("oc_two", 2)] {
            let value = snapshot(current);
            let changes = Changes {
                snapshot: Some(&value),
                ..Changes::default()
            };
            store.save("yslzm", DAY, chat, &changes).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        let latest = |path: &Path, day| BoardStore::latest_snapshot(path, "yslzm", day);
        assert_eq!(latest(store.path(), DAY), Some(snapshot(2)));
        assert_eq!(latest(store.path(), "2026-11-16"), None);
        let missing = directory.path().join("missing.sqlite3");
        assert_eq!(latest(&missing, DAY), None);
        assert!(!missing.exists());
    }

    #[test]
    fn bad_names_and_bindings_are_refused() {
        let directory = TempDir::new().unwrap();
        let store = store(&directory);
        assert!(matches!(
            store.get("a b", DAY, "oc"),
            Err(StoreError::Project)
        ));
        assert!(matches!(
            store.get("a", "20261117", "oc"),
            Err(StoreError::ServiceDay)
        ));
        assert!(matches!(store.get("a", DAY, ""), Err(StoreError::ChatId)));
        for changes in [
            Changes {
                message_id: Some("om test"),
                ..Changes::default()
            },
            Changes {
                error_code: Some(Some("")),
                ..Changes::default()
            },
            Changes {
                create_started_at: Some(f64::NAN),
                ..Changes::default()
            },
        ] {
            assert!(matches!(
                store.save("a", DAY, "oc", &changes),
                Err(StoreError::Metadata)
            ));
        }
        assert_eq!(store.get("a", DAY, "oc").unwrap(), None);
    }

    #[test]
    fn a_linked_database_is_refused() {
        let directory = TempDir::new().unwrap();
        let target = directory.path().join("target");
        fs::write(&target, "").unwrap();
        let link = directory.path().join("board.sqlite3");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(
            BoardStore::open(&link, sanitizer()),
            Err(StoreError::Io(_))
        ));
    }
}
