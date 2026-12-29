//! What the board shows, read from local files only, never from the network.
//!
//! Port of `autocontrol/dashboard/data.py`: the project list, the console's status file, each
//! project's newest saved card (drawn by the card's own code, so the board says what the card
//! says), its metrics database and its scheduling log.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use rusqlite::{Connection, OpenFlags, Params, Row};
use serde_json::{Map, Value};

use super::pages::{Board, Round};
use super::server::Source;
use crate::board::card::CardRenderer;
use crate::board::catalog::Catalog;
use crate::lark::store::BoardStore;
use crate::lark::switch::{CardsState, cards_state, epoch};
use crate::locks;
use crate::registry::{self, Entry};
use crate::schedule::Schedule;

const LOG_TAIL_BYTES: u64 = 128 * 1024;
const LOG_LINES: usize = 80;
const ROUNDS: i64 = 12;
const DAYS: i64 = 14;

/// The parts of a project that the board needs.
struct Local {
    catalog: Arc<Catalog>,
    schedule: Arc<Schedule>,
    board_db: PathBuf,
    metrics_db: PathBuf,
}

/// Which manifest a project was loaded from: inode, size and time of the last change.
type Stamp = Option<(u64, u64, i64, i64)>;

struct Known {
    entry: Entry,
    stamp: Stamp,
    local: Arc<Local>,
}

/// Reads the console's files. Safe to share between request threads.
pub struct Files {
    registry: PathBuf,
    dir: PathBuf,
    known: Mutex<HashMap<String, Known>>,
}

impl Files {
    pub fn new(registry: &Path) -> Self {
        Self {
            registry: registry.to_owned(),
            dir: registry.parent().unwrap_or(Path::new(".")).to_owned(),
            known: Mutex::default(),
        }
    }

    fn known(&self) -> MutexGuard<'_, HashMap<String, Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The project an entry names, loaded once and again when the entry or its manifest changes.
    fn project(&self, entry: &Entry) -> Result<Arc<Local>, String> {
        let stamp = entry
            .manifest
            .as_ref()
            .and_then(|manifest| fs::metadata(manifest).ok())
            .map(|info| (info.ino(), info.size(), info.mtime(), info.mtime_nsec()));
        let cached = self
            .known()
            .get(&entry.name)
            .filter(|known| known.entry == *entry && known.stamp == stamp)
            .map(|known| Arc::clone(&known.local));
        if let Some(local) = cached {
            return Ok(local);
        }
        let project = entry.open()?;
        let setup = project.setup();
        let local = Arc::new(Local {
            catalog: Arc::clone(&setup.catalog),
            schedule: Arc::clone(&setup.schedule),
            board_db: setup.board_db(),
            metrics_db: setup.metrics_db(),
        });
        let known = Known {
            entry: entry.clone(),
            stamp,
            local: Arc::clone(&local),
        };
        self.known().insert(entry.name.clone(), known);
        Ok(local)
    }
}

impl Source for Files {
    fn entries(&self) -> Result<Vec<Entry>, String> {
        registry::load(&self.registry).map_err(|error| error.to_string())
    }

    fn console(&self) -> Value {
        let mut status: Map<String, Value> = fs::read(self.dir.join("status.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        let running = locks::is_free(&self.dir.join("console.lock")).is_ok_and(|free| !free);
        status.insert("running".to_owned(), Value::Bool(running));
        Value::Object(status)
    }

    fn cards(&self) -> CardsState {
        cards_state(&self.dir, epoch())
    }

    fn board(&self, entry: &Entry, day: Option<&str>, now: &ZonedDateTime) -> Board {
        let mut board = Board {
            name: entry.name.clone(),
            title: entry.name.clone(),
            day: day.map(str::to_owned),
            ..Board::default()
        };
        let local = match self.project(entry) {
            Ok(local) => local,
            Err(why) => {
                // What follows the kind of error may name private paths.
                let kind = why.split(": ").next().unwrap_or_default();
                board.error = Some(format!("项目加载失败：{kind}"));
                return board;
            }
        };
        let project = &local.catalog.project;
        if !local.catalog.display_name.is_empty() {
            board.title.clone_from(&local.catalog.display_name);
        }
        let today = local.schedule.service_day(now);
        let day = day.unwrap_or(&today).to_owned();
        board.days = days(&local.board_db, project);
        let snapshot = BoardStore::latest_snapshot(&local.board_db, project, &day);
        board.today = Some(today);
        board.day = Some(day);
        let Some(snapshot) = snapshot else {
            return board;
        };
        let renderer = || CardRenderer::new(&local.catalog, &local.schedule);
        match renderer().render_full(&snapshot) {
            Ok(card) => board.card = Some(card),
            Err(_) => {
                board.error = Some("卡片渲染失败：ScheduleError".to_owned());
                return board;
            }
        }
        let verdicts = renderer().verdicts(&snapshot);
        let count = |wanted: fn(i8) -> bool| verdicts.values().filter(|v| wanted(**v)).count();
        board.progress = Some((count(|v| v == 1), count(|v| v >= 0)));
        board
    }

    fn rounds(&self, entry: &Entry, tz: &TimeZone) -> Vec<Round> {
        self.project(entry)
            .map(|local| rounds(&local.metrics_db, tz))
            .unwrap_or_default()
    }

    fn log_tail(&self, name: &str) -> Vec<String> {
        tail(&self.dir.join("logs").join(format!("{name}.log"))).unwrap_or_default()
    }
}

/// The rows of a database that may be missing; it is never created or changed.
fn read<T>(
    path: &Path,
    sql: &str,
    params: impl Params,
    row: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = Connection::open_with_flags(path, flags)?;
    db.busy_timeout(Duration::from_millis(500))?;
    let mut statement = db.prepare(sql)?;
    let rows = statement.query_map(params, row)?;
    rows.collect()
}

/// The days that have a card, newest first.
fn days(path: &Path, project: &str) -> Vec<String> {
    let sql = "SELECT DISTINCT service_day FROM boards WHERE project=?1 \
               ORDER BY service_day DESC LIMIT ?2";
    read(path, sql, (project, DAYS), |row| row.get(0)).unwrap_or_default()
}

fn rounds(path: &Path, tz: &TimeZone) -> Vec<Round> {
    let sql = "SELECT started_at, mode, status, code, duration_ms, phases FROM rounds \
               ORDER BY started_at DESC LIMIT ?1";
    read(path, sql, (ROUNDS,), |row| {
        // The columns have no fixed type; an odd value counts as missing.
        let text = |index: usize| row.get::<_, String>(index).unwrap_or_default();
        let number = |index: usize| row.get::<_, i64>(index).ok();
        Ok(Round {
            when: stamp(&text(0), tz),
            mode: text(1),
            status: text(2),
            code: number(3),
            duration_ms: number(4).unwrap_or_default(),
            phases: number(5).unwrap_or_default(),
        })
    })
    .unwrap_or_default()
}

/// `MM-DD HH:MM` of an ISO time in this zone; one without an offset is shown as written, and an
/// unreadable one is empty.
fn stamp(text: &str, tz: &TimeZone) -> String {
    const SHAPE: &str = "%m-%d %H:%M";
    if let Ok(time) = text.parse::<Timestamp>() {
        let time = time.to_zoned_datetime(tz.clone());
        return time.strftime(SHAPE).to_string();
    }
    text.parse::<DateTime>()
        .map(|time| time.strftime(SHAPE).to_string())
        .unwrap_or_default()
}

/// The newest lines of a log, oldest first.
fn tail(path: &Path) -> io::Result<Vec<String>> {
    let mut file = File::open(path)?;
    let size = file.seek(SeekFrom::End(0))?;
    let start = size.saturating_sub(LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut raw = Vec::new();
    file.take(LOG_TAIL_BYTES).read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    // The first line of a part was cut in the middle.
    let lines: Vec<&str> = text.lines().skip(usize::from(start > 0)).collect();
    let first = lines.len().saturating_sub(LOG_LINES);
    Ok(lines[first..]
        .iter()
        .map(|line| (*line).to_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::metrics::MetricsStore;
    use crate::schedule::beijing;

    /// The example project, registered with a manifest of its own.
    fn example() -> (TempDir, Files, Entry) {
        let folder = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/demo_worker");
        let source = source.canonicalize().unwrap();
        let manifest = folder.path().join("autocontrol.json");
        fs::copy(source.join("autocontrol.json"), &manifest).unwrap();
        let entry = Entry::parse(&json!({
            "name": "demo", "manifest": manifest, "workdir": source,
            "private": folder.path().join("private"),
        }))
        .unwrap();
        let files = Files::new(&folder.path().join("projects.json"));
        (folder, files, entry)
    }

    fn afternoon() -> ZonedDateTime {
        let time: Timestamp = "2026-11-25T07:00:00Z".parse().unwrap();
        time.to_zoned_datetime(beijing())
    }

    #[test]
    fn a_saved_day_is_drawn_with_its_progress() {
        let (_folder, files, entry) = example();
        let now = afternoon();
        let empty = files.board(&entry, None, &now);
        assert!(empty.card.is_none() && empty.error.is_none() && empty.days.is_empty());

        let project = entry.open().unwrap();
        let setup = project.setup();
        let day = setup.schedule.service_day(&now);
        let snapshot = setup.new_projection(&now, false).snapshot();
        fs::create_dir_all(&setup.private).unwrap();
        let db = Connection::open(setup.board_db()).unwrap();
        db.execute_batch(
            "CREATE TABLE boards (project TEXT, service_day TEXT, snapshot_json TEXT, updated_at REAL)",
        )
        .unwrap();
        db.execute(
            "INSERT INTO boards VALUES (?1, ?2, ?3, 1)",
            (&setup.catalog.project, &day, snapshot.to_string()),
        )
        .unwrap();

        let board = files.board(&entry, None, &now);
        assert_eq!(board.error, None);
        assert_eq!(board.title, setup.catalog.display_name);
        assert_eq!(board.day.as_ref(), Some(&day));
        assert_eq!((&board.today, &board.days), (&board.day, &vec![day]));
        let title = &board.card.unwrap()["header"]["title"]["content"];
        assert!(title.as_str().unwrap().starts_with(&board.title));
        assert!(board.progress.unwrap().1 > 0);
        let other = files.board(&entry, Some("2026-11-20"), &now);
        assert!(other.card.is_none() && other.days.len() == 1);
    }

    #[test]
    fn a_changed_manifest_is_loaded_again() {
        let (_folder, files, entry) = example();
        let first = files.project(&entry).unwrap();
        assert!(Arc::ptr_eq(&first, &files.project(&entry).unwrap()));
        let manifest = entry.manifest.as_ref().unwrap();
        let mut data: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
        data["display_name"] = json!("改过名的示例脚本");
        fs::write(manifest, data.to_string()).unwrap();
        let board = files.board(&entry, None, &afternoon());
        assert_eq!(board.title, "改过名的示例脚本");
        fs::write(manifest, "{").unwrap();
        let broken = files.board(&entry, None, &afternoon());
        assert_eq!(broken.error.as_deref(), Some("项目加载失败：ManifestError"));
        assert_eq!(broken.title, "demo");
    }

    #[test]
    fn the_latest_rounds_come_first() {
        let (_folder, files, entry) = example();
        assert!(files.rounds(&entry, &beijing()).is_empty());
        let path = entry.open().unwrap().setup().metrics_db();
        let store = MetricsStore::open(&path).unwrap();
        for hour in 0..14 {
            let row = json!({
                "started_at": format!("2026-11-25T{hour:02}:05:00+08:00"), "mode": "execute",
                "status": "finished", "code": 0, "duration_ms": 1500, "phases": 2,
            });
            store.record_round(row.as_object().unwrap()).unwrap();
        }
        let rounds = files.rounds(&entry, &beijing());
        assert_eq!(rounds.len(), 12);
        let latest = Round {
            when: "11-25 13:05".to_owned(),
            mode: "execute".to_owned(),
            status: "finished".to_owned(),
            code: Some(0),
            duration_ms: 1500,
            phases: 2,
        };
        assert_eq!(rounds[0], latest);
    }

    #[test]
    fn times_are_shown_in_the_boards_zone() {
        let shown = |text: &str| stamp(text, &beijing());
        assert_eq!(shown("2026-11-25T02:05:09.123456+00:00"), "11-25 10:05");
        assert_eq!(shown("2026-11-25T02:05:09"), "11-25 02:05");
        assert_eq!(shown("later"), "");
    }

    #[test]
    fn a_log_shows_its_last_whole_lines() {
        let (folder, files, _) = example();
        assert!(files.log_tail("demo").is_empty());
        fs::create_dir(folder.path().join("logs")).unwrap();
        let path = folder.path().join("logs/demo.log");
        fs::write(&path, "one\ntwo\n").unwrap();
        assert_eq!(files.log_tail("demo"), ["one", "two"]);
        fs::write(&path, format!("{}\nlast\n", "x".repeat(200_000))).unwrap();
        assert_eq!(files.log_tail("demo"), ["last"]);
        let many: String = (0..100).map(|line| format!("{line}\n")).collect();
        fs::write(&path, many).unwrap();
        let lines = files.log_tail("demo");
        assert_eq!((lines.len(), lines[0].as_str()), (LOG_LINES, "20"));
    }

    #[test]
    fn the_console_runs_while_its_lock_is_held() {
        let (folder, files, _) = example();
        assert_eq!(files.console(), json!({"running": false}));
        let status = json!({"pid": 7, "projects": {}});
        fs::write(folder.path().join("status.json"), status.to_string()).unwrap();
        fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let _lock = locks::acquire(&folder.path().join("console.lock")).unwrap();
        let expected = json!({"pid": 7, "projects": {}, "running": true});
        assert_eq!(files.console(), expected);
    }
}
