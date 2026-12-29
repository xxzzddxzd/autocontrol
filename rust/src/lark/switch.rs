//! The console-wide card switch, the shared quota pause, and what a snapshot says about its own
//! age. Port of the helpers in `autocontrol/lark/publisher.py`; both use the same files.
//!
//! `cards.json` (`{"lark": false}`) turns Lark cards off for every project. When the tenant's
//! monthly API quota is used up, `lark_quota.json` next to it pauses them until shortly after
//! the 1st of next month (Beijing time).

use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::civil::date;
use serde_json::{Value, json};

use super::replace_private;
use crate::schedule::beijing;

pub const CARDS_FILE: &str = "cards.json";
pub const QUOTA_FILE: &str = "lark_quota.json";
/// Resume this many seconds after midnight on the 1st (Beijing).
const QUOTA_RESUME: i64 = 300;
const MAX_FILE_BYTES: u64 = 4096;

/// The time now in epoch seconds.
pub fn epoch() -> f64 {
    Timestamp::now().as_microsecond() as f64 / 1e6
}

/// Shortly after 00:00 on the 1st of next month, Beijing time (the quota refresh), in epoch
/// seconds.
pub fn next_month(now: Timestamp) -> f64 {
    let today = now.to_zoned_datetime(beijing()).date();
    let (year, month) = if today.month() == 12 {
        (today.year() + 1, 1)
    } else {
        (today.year(), today.month() + 1)
    };
    let first = date(year, month, 1)
        .at(0, 0, 0, 0)
        .to_zoned_datetime(beijing())
        .expect("next month is inside the calendar");
    (first.timestamp().as_second() + QUOTA_RESUME) as f64
}

fn read(path: &Path) -> Option<Value> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES).read_to_end(&mut data))
        .ok()?;
    serde_json::from_slice(&data).ok()
}

fn write(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
    }
    replace_private(path, value)
}

/// Until when a quota file pauses cards, in epoch seconds (it may have passed).
pub fn read_pause(path: &Path) -> Option<f64> {
    read(path)?.get("paused_until")?.as_f64()
}

pub fn write_pause(path: &Path, until: f64) -> io::Result<()> {
    let pause = json!({"paused_until": until, "since": epoch(), "reason": "quota_exhausted"});
    write(path, &pause)
}

/// Whether a switch file turns cards off. A missing or damaged one leaves them on.
pub fn switched_off(path: &Path) -> bool {
    read(path).is_some_and(|switch| switch.get("lark") == Some(&Value::Bool(false)))
}

/// The card switch in the console's directory, next to the project list.
pub fn cards_switch_path(console: &Path) -> PathBuf {
    console.join(CARDS_FILE)
}

/// The state of cards for status lines and the board.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardsState {
    pub on: bool,
    /// Epoch seconds; `None` when cards are not paused.
    pub paused_until: Option<f64>,
}

pub fn cards_state(console: &Path, now: f64) -> CardsState {
    CardsState {
        on: !switched_off(&cards_switch_path(console)),
        paused_until: read_pause(&console.join(QUOTA_FILE)).filter(|until| *until > now),
    }
}

/// Switch Lark cards on or off for every project; schedulers notice within seconds.
///
/// Switching on also lifts a quota pause (e.g. after a plan upgrade); if the quota is still used
/// up, the first card attempt pauses them again.
pub fn set_cards(on: bool, console: &Path) -> io::Result<PathBuf> {
    let path = cards_switch_path(console);
    if on {
        match fs::remove_file(console.join(QUOTA_FILE)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    write(&path, &json!({"lark": on}))?;
    Ok(path)
}

fn observed_at(snapshot: &Value) -> Option<Timestamp> {
    let text = snapshot.get("observed_at")?.as_str()?;
    // Python knows no `[Zone/Name]` suffix.
    if text.contains('[') {
        return None;
    }
    text.parse().ok()
}

/// Whether `snapshot` is an out-of-order older display than `previous`.
pub fn is_older(snapshot: &Value, previous: &Value) -> bool {
    let revision = |value: &Value| value.get("display_revision").and_then(Value::as_i64);
    if let Some((incoming, existing)) = revision(snapshot).zip(revision(previous)) {
        return incoming < existing;
    }
    observed_at(snapshot)
        .zip(observed_at(previous))
        .is_some_and(|(incoming, existing)| incoming < existing)
}

/// Whether the snapshot still shows an active round, phase or task.
pub fn is_running(snapshot: &Value) -> bool {
    let active = |field: &str| {
        let rows = snapshot.get(field).and_then(Value::as_array);
        rows.into_iter()
            .flatten()
            .any(|row| row.get("status").and_then(Value::as_str) == Some("running"))
    };
    snapshot.get("running").and_then(Value::as_bool) == Some(true)
        || active("phases")
        || active("tasks")
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn at(year: i16, month: i8, day: i8, hour: i8, minute: i8) -> Timestamp {
        date(year, month, day)
            .at(hour, minute, 0, 0)
            .to_zoned_datetime(beijing())
            .unwrap()
            .timestamp()
    }

    #[test]
    fn next_month_is_just_after_midnight_on_the_first_in_beijing() {
        for (now, expected) in [
            (at(2026, 11, 25, 19, 0), at(2026, 12, 1, 0, 5)),
            (at(2026, 12, 31, 23, 59), at(2027, 1, 1, 0, 5)),
            // Still the 31st in UTC, already February in Beijing.
            (at(2027, 2, 1, 0, 0), at(2027, 3, 1, 0, 5)),
        ] {
            assert_eq!(next_month(now), expected.as_second() as f64);
        }
    }

    #[test]
    fn the_switch_is_private_and_on_by_default() {
        let root = tempfile::tempdir().unwrap();
        let console = root.path().join("console");
        let on = CardsState {
            on: true,
            paused_until: None,
        };
        assert_eq!(cards_state(&console, 0.0), on);

        let path = set_cards(false, &console).unwrap();
        assert!(!cards_state(&console, 0.0).on);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&console), mode(&path)), (0o700, 0o600));
        assert_eq!(fs::read_dir(&console).unwrap().count(), 1);

        fs::write(&path, "{").unwrap();
        assert_eq!(cards_state(&console, 0.0), on);
        fs::write(&path, r#"{"lark": 0}"#).unwrap();
        assert_eq!(cards_state(&console, 0.0), on);
    }

    #[test]
    fn switching_on_lifts_a_quota_pause() {
        let console = tempfile::tempdir().unwrap();
        let quota = console.path().join(QUOTA_FILE);
        write_pause(&quota, 1000.5).unwrap();
        let paused = |now| cards_state(console.path(), now).paused_until;
        assert_eq!((paused(1000.0), paused(1000.5)), (Some(1000.5), None));
        set_cards(false, console.path()).unwrap();
        assert_eq!(paused(1000.0), Some(1000.5));
        for _ in 0..2 {
            set_cards(true, console.path()).unwrap();
            assert_eq!(paused(1000.0), None);
        }
        fs::write(&quota, r#"{"paused_until": "soon"}"#).unwrap();
        assert_eq!(read_pause(&quota), None);
    }

    #[test]
    fn revisions_decide_the_order_before_times() {
        let shown = |revision: Value, time: &str| json!({"display_revision": revision, "observed_at": time});
        let (early, late) = ("2026-11-17T09:00:00+08:00", "2026-11-17T01:00:01+00:00");
        assert!(is_older(&shown(json!(1), late), &shown(json!(2), early)));
        assert!(!is_older(&shown(json!(2), early), &shown(json!(2), late)));
        assert!(is_older(&shown(json!(null), early), &shown(json!(2), late)));
        assert!(!is_older(
            &shown(json!(null), late),
            &shown(json!(null), early)
        ));
        // A time without an offset names no moment.
        let vague = shown(json!(null), "2026-11-17T08:00:00");
        assert!(!is_older(&vague, &shown(json!(null), late)));
        assert!(!is_older(&vague, &json!(null)));
    }

    #[test]
    fn a_snapshot_runs_while_its_round_a_phase_or_a_task_does() {
        let rows = json!([{"status": "complete"}, {"status": "running"}]);
        assert!(is_running(&json!({"running": true})));
        assert!(is_running(&json!({"running": false, "phases": rows})));
        assert!(is_running(&json!({"tasks": rows})));
        assert!(!is_running(&json!({"tasks": [{"status": "failed"}, 3]})));
    }
}
