//! Cross-compatibility tests verifying Rust and Python `autocontrol` share identical SQLite
//! databases, JSON state files, HMAC session cookies, manifest digests, admission records, and
//! rendered Feishu Card JSON 2.0 outputs.
//!
//! All tests run offline in isolated `tempfile::tempdir()` homes with `python3 -B` so nothing in
//! the repository or `~/.config/` is ever modified.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use autocontrol::admission::{self, Check};
use autocontrol::board::preview::card_html;
use autocontrol::dashboard::auth::{self, SESSION_SECONDS, Session};
use autocontrol::dashboard::config::{self as dash_config, Notify, Tunnel};
use autocontrol::lark::store::{BoardStore, Changes as BoardChanges, Sanitizer};
use autocontrol::lark::switch::{self, CardsState, QUOTA_FILE};
use autocontrol::metrics::{MetricsStore, TaskDay};
use autocontrol::projects::manifest::{Manifest, ManifestProject, manifest_digest};
use autocontrol::projects::yslzm::demo::{Stage, demo_snapshot};
use autocontrol::projects::{self, Options, Project};
use autocontrol::registry::{self, Entry};
use jiff::Timestamp;
use jiff::civil::date;
use serde_json::{Map, Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/ sits in the repository root")
        .to_path_buf()
}

/// Run a Python snippet against the repository's `autocontrol` package in an isolated `HOME`
/// without writing `.pyc` files, and parse its stdout as JSON.
fn run_python(home: &Path, script: &str, args: &[&str]) -> Value {
    let output = Command::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(script)
        .args(args)
        .env("HOME", home)
        .env("PYTHONPATH", repo_root())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(home)
        .output()
        .expect("python3 must be available");
    assert!(
        output.status.success(),
        "python3 failed ({:?}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "python3 did not emit valid JSON ({error}):\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn copy_demo_worker(home: &Path) -> (PathBuf, PathBuf) {
    let root = repo_root();
    let worker_dir = home.join("demo_worker");
    fs::create_dir_all(&worker_dir).unwrap();
    for file in ["autocontrol.json", "worker.py"] {
        fs::copy(
            root.join("examples/demo_worker").join(file),
            worker_dir.join(file),
        )
        .unwrap();
    }
    fs::copy(
        root.join("sdk/python/autocontrol_worker.py"),
        worker_dir.join("autocontrol_worker.py"),
    )
    .unwrap();
    let private_dir = home.join("private_demo");
    fs::create_dir_all(&private_dir).unwrap();
    fs::set_permissions(&private_dir, Permissions::from_mode(0o700)).unwrap();
    (worker_dir.join("autocontrol.json"), private_dir)
}

fn sanitizer(count_keys: &[&str], phases: &[&str]) -> Sanitizer {
    Sanitizer {
        count_keys: count_keys.iter().map(|s| (*s).to_owned()).collect(),
        phases: phases.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("expected JSON object, got {other}"),
    }
}

#[test]
fn board_store_sqlite_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("private/daily_board.sqlite3");
    let db_str = db.to_str().unwrap();

    // 1. Python writes a full snapshot + binding metadata (including secrets/URLs to test sanitizer).
    let py_written = run_python(
        home.path(),
        r#"
from functools import partial
import json, sys
from autocontrol.lark.store import BoardStore, sanitize_snapshot

db_path = sys.argv[1]
san = partial(
    sanitize_snapshot,
    count_keys=frozenset({'claimed', 'unsupported'}),
    phases=frozenset({'daily', 'shop'}),
)
store = BoardStore(db_path, sanitize=san)
raw_snapshot = {
    'schema': 1,
    'project': 'demo',
    'service_day': '2026-11-17',
    'timezone': 'Asia/Shanghai',
    'observed_at': '2026-11-17T09:15:00+08:00',
    'running': True,
    'discovered': True,
    'display_revision': 4,
    'round_phases': ['daily', 'shop', 'ghost'],
    'slot_runs': {'daily': [2, 0], 'ghost': [1]},
    'slot_fails': {'shop': [1]},
    'dynamic_candidates': ['2026-11-17T12:00:00+08:00', 'bad-time'],
    'dynamic_owners': {'2026-11-17T12:00:00+08:00': ['daily', '*', 'ghost']},
    'phases': [{'phase': 'daily', 'status': 'running'}, 'shop', 'ghost'],
    'tasks': [
        {
            'task_id': 'mail',
            'title': '查看 https://example.com/x',
            'level': 'goal',
            'status': 'incomplete',
            'current': 1,
            'total': 2,
            'fail_streak': 1,
            'counts': {'claimed': 1, 'secret_key': 9, 'ignored': 5},
            'raw_secret': 'must-drop',
        },
        {
            'task_id': 'signin',
            'title': 'my_token=abc',
            'level': 'goal',
            'status': 'complete',
            'seen': True,
        },
    ],
    'summary': {'complete': 1, 'incomplete': 1, 'total': 2, 'extra_ignored': 99},
    'raw_response': {'password': 'hidden'},
}
store.save(
    'demo',
    '2026-11-17',
    'oc_chat_01',
    snapshot=raw_snapshot,
    message_id='om_msg_001',
    content_hash='abc123def456',
    create_uuid='uuid-demo-01',
    create_started_at=1700000123.5,
    delivery_status='failed',
    error_code='timeout',
    revision=4,
)
row = store.get('demo', '2026-11-17', 'oc_chat_01')
print(json.dumps(row, ensure_ascii=False))
"#,
        &[db_str],
    );

    // 2. Rust reads the Python-created DB and checks every column + sanitized snapshot.
    let rs_store = BoardStore::open(
        &db,
        sanitizer(&["claimed", "unsupported"], &["daily", "shop"]),
    )
    .unwrap();
    let rs_row = rs_store
        .get("demo", "2026-11-17", "oc_chat_01")
        .unwrap()
        .expect("row written by Python");
    assert_eq!(rs_row.message_id.as_deref(), Some("om_msg_001"));
    assert_eq!(rs_row.content_hash.as_deref(), Some("abc123def456"));
    assert_eq!(rs_row.create_uuid.as_deref(), Some("uuid-demo-01"));
    assert_eq!(rs_row.create_started_at, Some(1_700_000_123.5));
    assert_eq!(rs_row.delivery_status, "failed");
    assert_eq!(rs_row.error_code.as_deref(), Some("timeout"));
    assert_eq!(rs_row.revision, 4);
    assert_eq!(rs_row.snapshot.as_ref().unwrap(), &py_written["snapshot"]);
    assert_eq!(
        BoardStore::latest_snapshot(&db, "demo", "2026-11-17").as_ref(),
        Some(&py_written["snapshot"])
    );

    // 3. Rust updates the snapshot, bumps revision, clears error_code, marks delivery_status="sent".
    let updated_snapshot = json!({
        "schema": 1,
        "project": "demo",
        "service_day": "2026-11-17",
        "timezone": "Asia/Shanghai",
        "observed_at": "2026-11-17T09:20:00+08:00",
        "running": false,
        "discovered": true,
        "display_revision": 5,
        "phases": [{"phase": "daily", "status": "complete"}],
        "tasks": [
            {
                "task_id": "mail",
                "title": "邮件 https://secret.example/a",
                "level": "goal",
                "status": "complete",
                "current": 2,
                "total": 2,
                "counts": {"claimed": 2},
            }
        ],
        "summary": {"complete": 1, "total": 1},
    });
    rs_store
        .save(
            "demo",
            "2026-11-17",
            "oc_chat_01",
            &BoardChanges {
                snapshot: Some(&updated_snapshot),
                content_hash: Some("fedcba987654"),
                delivery_status: Some("sent"),
                error_code: Some(None),
                revision: Some(5),
                ..BoardChanges::default()
            },
        )
        .unwrap();

    // 4. Python reads back the Rust-updated row and verifies exact field preservation & snapshot.
    let py_read_back = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol.lark.store import BoardStore

db_path = sys.argv[1]
store = BoardStore(db_path)
row = store.get('demo', '2026-11-17', 'oc_chat_01')
latest = BoardStore.latest_snapshot(db_path, 'demo', '2026-11-17')
print(json.dumps({'row': row, 'latest': latest}, ensure_ascii=False))
"#,
        &[db_str],
    );
    let rs_after = rs_store
        .get("demo", "2026-11-17", "oc_chat_01")
        .unwrap()
        .unwrap();
    assert_eq!(py_read_back["row"]["message_id"], json!("om_msg_001"));
    assert_eq!(py_read_back["row"]["content_hash"], json!("fedcba987654"));
    assert_eq!(py_read_back["row"]["create_uuid"], json!("uuid-demo-01"));
    assert_eq!(
        py_read_back["row"]["create_started_at"],
        json!(1_700_000_123.5)
    );
    assert_eq!(py_read_back["row"]["delivery_status"], json!("sent"));
    assert_eq!(py_read_back["row"]["error_code"], Value::Null);
    assert_eq!(py_read_back["row"]["revision"], json!(5));
    assert_eq!(
        &py_read_back["row"]["snapshot"],
        rs_after.snapshot.as_ref().unwrap()
    );
    assert_eq!(&py_read_back["latest"], rs_after.snapshot.as_ref().unwrap());
    assert_eq!(
        py_read_back["row"]["snapshot"]["tasks"][0]["title"],
        json!("[敏感内容已隐藏]")
    );

    // 5. Reverse fresh creation: Rust creates a brand-new DB, Python reads it cleanly.
    let db2 = home.path().join("private2/daily_board.sqlite3");
    let rs_store2 = BoardStore::open(&db2, sanitizer(&["claimed"], &["daily"])).unwrap();
    let snap2 = json!({
        "schema": 1,
        "project": "demo",
        "service_day": "2026-11-18",
        "running": false,
        "tasks": [{"task_id": "signin", "title": "签到", "status": "complete"}],
    });
    rs_store2
        .save(
            "demo",
            "2026-11-18",
            "oc_chat_02",
            &BoardChanges {
                snapshot: Some(&snap2),
                message_id: Some("om_rust_01"),
                delivery_status: Some("local"),
                revision: Some(1),
                ..BoardChanges::default()
            },
        )
        .unwrap();
    let py_fresh = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol.lark.store import BoardStore
store = BoardStore(sys.argv[1])
print(json.dumps(store.get('demo', '2026-11-18', 'oc_chat_02'), ensure_ascii=False))
"#,
        &[db2.to_str().unwrap()],
    );
    assert_eq!(py_fresh["message_id"], json!("om_rust_01"));
    assert_eq!(py_fresh["delivery_status"], json!("local"));
    assert_eq!(py_fresh["revision"], json!(1));
    assert_eq!(py_fresh["snapshot"], snap2);
}

#[test]
fn metrics_store_sqlite_round_trip_and_legacy_migration() {
    let home = tempfile::tempdir().unwrap();

    // Part A: Legacy DB without `done`/`fail_streak` columns in `task_days`.
    let legacy_db = home.path().join("legacy/metrics.sqlite3");
    run_python(
        home.path(),
        r#"
import json, os, sqlite3, sys
from pathlib import Path
from autocontrol.metrics import PHASE_COLUMNS, ROUND_COLUMNS, INTEGER_COLUMNS

path = Path(sys.argv[1])
path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
with sqlite3.connect(path) as db:
    for table, columns in (('phase_runs', PHASE_COLUMNS), ('rounds', ROUND_COLUMNS)):
        spec = ', '.join(
            f'{name} {"INTEGER" if name in INTEGER_COLUMNS else "TEXT"}' for name in columns
        )
        db.execute(f'CREATE TABLE {table} ({spec})')
    # Legacy task_days schema: missing `done` and `fail_streak`.
    db.execute(
        'CREATE TABLE task_days (project TEXT NOT NULL, service_day TEXT NOT NULL, '
        'task_id TEXT NOT NULL, status TEXT NOT NULL, updated_at TEXT NOT NULL, '
        'PRIMARY KEY (project, service_day, task_id))'
    )
    db.executemany(
        'INSERT INTO task_days (project, service_day, task_id, status, updated_at) VALUES (?,?,?,?,?)',
        [
            ('demo', '2026-11-15', 'signin', 'complete', '2026-11-15T10:00:00+08:00'),
            ('demo', '2026-11-15', 'mail', 'incomplete', '2026-11-15T10:00:00+08:00'),
            ('demo', '2026-11-15', 'limited_event', 'closed', '2026-11-15T10:00:00+08:00'),
            ('demo', '2026-11-15', 'discovery', 'unsupported', '2026-11-15T10:00:00+08:00'),
        ],
    )
os.chmod(path, 0o600)
print(json.dumps({'ok': True}))
"#,
        &[legacy_db.to_str().unwrap()],
    );

    // Rust opens and migrates the legacy DB, then records new phases, rounds, and task_days.
    let rs_legacy = MetricsStore::open(&legacy_db).unwrap();
    rs_legacy
        .record_phase(&object(json!({
            "project": "demo",
            "round_id": "r1",
            "service_day": "2026-11-16",
            "phase": "daily",
            "mode": "execute",
            "started_at": "2026-11-16T08:00:00+08:00",
            "finished_at": "2026-11-16T08:00:02+08:00",
            "duration_ms": 2000,
            "exit_code": 0,
            "execution": "complete",
            "timed_out": false,
            "busy": false,
            "actions_sent": 10,
            "actions_confirmed": 10,
            "actions_failed": 0,
            "actions_unconfirmed": 0,
            "events": 5,
            "events_rejected": 0,
            "protocol_violations": 0,
            "result_valid": true,
        })))
        .unwrap();
    rs_legacy
        .record_round(&object(json!({
            "project": "demo",
            "round_id": "r1",
            "service_day": "2026-11-16",
            "mode": "execute",
            "started_at": "2026-11-16T08:00:00+08:00",
            "finished_at": "2026-11-16T08:00:02+08:00",
            "duration_ms": 2000,
            "code": 0,
            "status": "complete",
            "phases": 1,
            "delivery_status": "sent",
        })))
        .unwrap();
    let mut rs_task_days = BTreeMap::new();
    rs_task_days.insert(
        "signin".to_owned(),
        TaskDay {
            status: "complete".to_owned(),
            done: Some(1),
            fail_streak: Some(0),
        },
    );
    rs_task_days.insert(
        "mail".to_owned(),
        TaskDay {
            status: "failed".to_owned(),
            done: Some(0),
            fail_streak: Some(2),
        },
    );
    rs_task_days.insert(
        "limited_event".to_owned(),
        TaskDay {
            status: "closed".to_owned(),
            done: Some(-1),
            fail_streak: Some(0),
        },
    );
    rs_legacy
        .record_task_days(
            "demo",
            "2026-11-17",
            &rs_task_days,
            "2026-11-17T09:00:00+08:00",
        )
        .unwrap();

    let rs_legacy_report = serde_json::to_value(
        rs_legacy
            .report("demo", 7, date(2026, 11, 17), Some(300.0))
            .unwrap(),
    )
    .unwrap();
    let py_legacy_report = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol.metrics import MetricsStore
store = MetricsStore(sys.argv[1])
report = store.report('demo', days=7, today='2026-11-17', phase_timeout=300.0)
print(json.dumps(report, ensure_ascii=False))
"#,
        &[legacy_db.to_str().unwrap()],
    );
    assert_eq!(rs_legacy_report, py_legacy_report);

    // Part B: Rich cross-write scenario — Python populates phases/rounds/task_days (failures,
    // timeouts, streaks, observe, busy, receipts), Rust appends more, and both reports match 100%.
    let rich_db = home.path().join("rich/metrics.sqlite3");
    let rich_db_str = rich_db.to_str().unwrap();
    run_python(
        home.path(),
        r#"
import json, sys
from autocontrol.metrics import MetricsStore

store = MetricsStore(sys.argv[1])
store.record_phase({
    'project': 'demo', 'round_id': 'r1', 'service_day': '2026-11-15',
    'phase': 'status', 'mode': 'observe', 'started_at': '2026-11-15T06:00:00+08:00',
    'finished_at': '2026-11-15T06:00:01+08:00', 'duration_ms': 1100,
    'exit_code': 0, 'execution': 'complete', 'timed_out': False, 'busy': False,
    'actions_sent': 0, 'reads': 1, 'events': 2, 'events_rejected': 0,
    'protocol_violations': 0, 'result_valid': True,
})
store.record_phase({
    'project': 'demo', 'round_id': 'r2', 'service_day': '2026-11-15',
    'phase': 'daily', 'mode': 'execute', 'started_at': '2026-11-15T06:05:00+08:00',
    'finished_at': '2026-11-15T06:05:10+08:00', 'duration_ms': 10000,
    'exit_code': 0, 'execution': 'complete', 'timed_out': False, 'busy': False,
    'actions_sent': 20, 'actions_confirmed': 19, 'actions_failed': 1,
    'events': 6, 'events_rejected': 0, 'protocol_violations': 0, 'result_valid': True,
})
store.record_phase({
    'project': 'demo', 'round_id': 'r3', 'service_day': '2026-11-16',
    'phase': 'shop', 'mode': 'execute', 'started_at': '2026-11-16T07:00:00+08:00',
    'finished_at': '2026-11-16T07:05:00+08:00', 'duration_ms': 300000,
    'exit_code': 1, 'execution': 'timeout', 'failure_stage': 'execute',
    'timed_out': True, 'busy': False, 'actions_sent': 10, 'actions_confirmed': 8,
    'actions_unconfirmed': 2, 'events': 3, 'events_rejected': 1,
    'protocol_violations': 2, 'result_valid': False,
})
store.record_phase({
    'project': 'demo', 'round_id': 'r4', 'service_day': '2026-11-16',
    'phase': 'daily', 'mode': 'execute', 'started_at': '2026-11-16T08:00:00+08:00',
    'duration_ms': 50, 'exit_code': 2, 'execution': 'busy', 'timed_out': False, 'busy': True,
})
store.record_round({
    'project': 'demo', 'round_id': 'r1', 'service_day': '2026-11-15', 'mode': 'observe',
    'started_at': '2026-11-15T06:00:00+08:00', 'finished_at': '2026-11-15T06:00:01+08:00',
    'duration_ms': 1100, 'code': 0, 'status': 'observed', 'phases': 1, 'delivery_status': 'local',
})
store.record_round({
    'project': 'demo', 'round_id': 'r2', 'service_day': '2026-11-15', 'mode': 'execute',
    'started_at': '2026-11-15T06:05:00+08:00', 'finished_at': '2026-11-15T06:05:10+08:00',
    'duration_ms': 10000, 'code': 0, 'status': 'complete', 'phases': 1, 'delivery_status': 'quota_paused',
})
store.record_round({
    'project': 'demo', 'round_id': 'r3', 'service_day': '2026-11-16', 'mode': 'execute',
    'started_at': '2026-11-16T07:00:00+08:00', 'finished_at': '2026-11-16T07:05:00+08:00',
    'duration_ms': 300000, 'code': 1, 'status': 'failed', 'phases': 1, 'delivery_status': 'failed',
})
store.record_round({
    'project': 'demo', 'round_id': 'r4', 'service_day': '2026-11-16', 'mode': 'execute',
    'started_at': '2026-11-16T08:00:00+08:00', 'finished_at': '2026-11-16T08:00:01+08:00',
    'duration_ms': 50, 'code': 2, 'status': 'busy', 'phases': 0, 'delivery_status': None,
})
store.record_task_days(
    'demo',
    '2026-11-16',
    {
        'signin': {'status': 'complete', 'done': 1, 'fail_streak': 0},
        'weekly_pack': {'status': 'failed', 'done': 0, 'fail_streak': 1},
    },
    '2026-11-16T07:05:00+08:00',
)
print(json.dumps({'ok': True}))
"#,
        &[rich_db_str],
    );

    // Rust appends another execute phase, failed round (making 2 consecutive failed rounds
    // ignoring the busy round), and today's task_days (streak=3 on weekly_pack, open_today on mail).
    let rs_rich = MetricsStore::open(&rich_db).unwrap();
    rs_rich
        .record_phase(&object(json!({
            "project": "demo",
            "round_id": "r5",
            "service_day": "2026-11-17",
            "phase": "daily",
            "mode": "execute",
            "started_at": "2026-11-17T06:00:00+08:00",
            "finished_at": "2026-11-17T06:00:05+08:00",
            "duration_ms": 5000,
            "exit_code": 0,
            "execution": "complete",
            "timed_out": false,
            "busy": false,
            "actions_sent": 15,
            "actions_confirmed": 15,
            "actions_failed": 0,
            "actions_unconfirmed": 0,
            "events": 4,
            "events_rejected": 0,
            "protocol_violations": 0,
            "result_valid": true,
        })))
        .unwrap();
    rs_rich
        .record_phase(&object(json!({
            "project": "demo",
            "round_id": "r5",
            "service_day": "2026-11-17",
            "phase": "shop",
            "mode": "execute",
            "started_at": "2026-11-17T06:00:06+08:00",
            "finished_at": "2026-11-17T06:00:09+08:00",
            "duration_ms": 3000,
            "exit_code": 1,
            "execution": "failed",
            "failure_stage": "connect",
            "timed_out": false,
            "busy": false,
            "actions_sent": 0,
            "events": 1,
            "events_rejected": 0,
            "protocol_violations": 0,
            "result_valid": true,
        })))
        .unwrap();
    rs_rich
        .record_round(&object(json!({
            "project": "demo",
            "round_id": "r5",
            "service_day": "2026-11-17",
            "mode": "execute",
            "started_at": "2026-11-17T06:00:00+08:00",
            "finished_at": "2026-11-17T06:00:09+08:00",
            "duration_ms": 9000,
            "code": 1,
            "status": "failed",
            "phases": 2,
            "delivery_status": "sent",
        })))
        .unwrap();
    let mut today_tasks = BTreeMap::new();
    today_tasks.insert(
        "signin".to_owned(),
        TaskDay {
            status: "complete".to_owned(),
            done: Some(1),
            fail_streak: Some(0),
        },
    );
    today_tasks.insert(
        "mail".to_owned(),
        TaskDay {
            status: "waiting".to_owned(),
            done: Some(0),
            fail_streak: Some(0),
        },
    );
    today_tasks.insert(
        "weekly_pack".to_owned(),
        TaskDay {
            status: "failed".to_owned(),
            done: Some(0),
            fail_streak: Some(3),
        },
    );
    rs_rich
        .record_task_days(
            "demo",
            "2026-11-17",
            &today_tasks,
            "2026-11-17T06:00:09+08:00",
        )
        .unwrap();

    let rs_report = serde_json::to_value(
        rs_rich
            .report("demo", 7, date(2026, 11, 17), Some(300.0))
            .unwrap(),
    )
    .unwrap();
    let rs_starts = rs_rich
        .successful_starts("demo", "2026-11-17", &["daily", "shop"])
        .unwrap();

    let py_check = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol.metrics import MetricsStore
store = MetricsStore(sys.argv[1])
print(json.dumps({
    'report': store.report('demo', days=7, today='2026-11-17', phase_timeout=300.0),
    'starts': store.successful_starts('demo', '2026-11-17', ['daily', 'shop']),
}, ensure_ascii=False))
"#,
        &[rich_db_str],
    );
    assert_eq!(rs_report, py_check["report"]);
    assert_eq!(rs_report["healthy"], json!(false));
    assert_eq!(rs_report["task_streaks"], json!({"weekly_pack": 3}));
    assert_eq!(
        serde_json::to_value(&rs_starts).unwrap(),
        py_check["starts"]
    );
}

#[test]
fn projects_registry_json_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let reg = home.path().join("console/projects.json");
    let reg_str = reg.to_str().unwrap();

    // Python writes projects.json -> Rust loads it.
    let py_entries = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol import registry

path = sys.argv[1]
entries = [
    {
        'name': 'demo',
        'manifest': '/work/演示/autocontrol.json',
        'workdir': '/work/演示',
        'private': '/private/demo',
        'python': '/usr/bin/python3',
        'enabled': True,
    },
    {
        'name': 'yslzm',
        'project': 'yslzm',
        'workdir': '/work/yslzm',
        'private': '/private/yslzm',
        'enabled': False,
    },
]
registry.save(path, entries)
print(json.dumps(registry.load(path), ensure_ascii=False))
"#,
        &[reg_str],
    );

    let rs_loaded = registry::load(&reg).unwrap();
    assert_eq!(serde_json::to_value(&rs_loaded).unwrap(), py_entries);

    // Rust upserts an entry and saves -> Python reads it back identically.
    let extra = Entry {
        name: "beta_2".to_owned(),
        project: None,
        manifest: Some("/work/beta/autocontrol.json".to_owned()),
        workdir: Some("/work/beta".to_owned()),
        private: "/private/beta".to_owned(),
        python: None,
        enabled: true,
    };
    let rs_after = registry::upsert(&reg, &extra).unwrap();
    let py_loaded = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol import registry
print(json.dumps(registry.load(sys.argv[1]), ensure_ascii=False))
"#,
        &[reg_str],
    );
    assert_eq!(serde_json::to_value(&rs_after).unwrap(), py_loaded);
}

#[test]
fn cards_switch_and_lark_quota_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let console_dir = home.path().join("console");
    let console_str = console_dir.to_str().unwrap();

    // Python turns cards off and writes a quota pause -> Rust reads both.
    run_python(
        home.path(),
        r#"
import json, sys
from pathlib import Path
from autocontrol.lark import publisher

console = Path(sys.argv[1])
publisher.set_cards(False, console)
publisher._write_pause(console / publisher.QUOTA_FILE, 2000000000.5)
print(json.dumps(publisher.cards_state(console, now=1900000000.0)))
"#,
        &[console_str],
    );
    assert_eq!(
        switch::cards_state(&console_dir, 1_900_000_000.0),
        CardsState {
            on: false,
            paused_until: Some(2_000_000_000.5),
        }
    );
    assert_eq!(
        switch::cards_state(&console_dir, 2_000_000_001.0),
        CardsState {
            on: false,
            paused_until: None,
        }
    );

    // Rust turns cards on -> clears Python's lark_quota.json; Python sees on + unpaused.
    switch::set_cards(true, &console_dir).unwrap();
    let py_state = run_python(
        home.path(),
        r#"
import json, sys
from pathlib import Path
from autocontrol.lark import publisher

console = Path(sys.argv[1])
print(json.dumps({
    'state': publisher.cards_state(console, now=1900000000.0),
    'off': publisher.cards_off(console),
    'quota_exists': (console / publisher.QUOTA_FILE).exists(),
}))
"#,
        &[console_str],
    );
    assert_eq!(
        py_state,
        json!({
            "state": {"on": true, "paused_until": null},
            "off": false,
            "quota_exists": false,
        })
    );

    // Rust writes quota pause + turns cards off -> Python reads both, then Python turns cards on.
    switch::write_pause(&console_dir.join(QUOTA_FILE), 2_500_000_000.25).unwrap();
    switch::set_cards(false, &console_dir).unwrap();
    let py_read_rust = run_python(
        home.path(),
        r#"
import json, sys
from pathlib import Path
from autocontrol.lark import publisher

console = Path(sys.argv[1])
before = publisher.cards_state(console, now=2000000000.0)
off = publisher.cards_off(console)
publisher.set_cards(True, console)
print(json.dumps({
    'before': before,
    'off': off,
    'next_months': [
        publisher.next_month(1795518000.0),  # 2026-11-25 19:00 +08:00
        publisher.next_month(1798732740.0),  # 2026-12-31 23:59 +08:00
        publisher.next_month(1801411200.0),  # 2027-02-01 00:00 +08:00 (still Jan 31 UTC)
    ],
}))
"#,
        &[console_str],
    );
    assert_eq!(
        py_read_rust["before"],
        json!({"on": false, "paused_until": 2_500_000_000.25})
    );
    assert_eq!(py_read_rust["off"], json!(true));
    assert_eq!(
        switch::cards_state(&console_dir, 2_000_000_000.0),
        CardsState {
            on: true,
            paused_until: None,
        }
    );

    // `next_month` parity across normal, year-end, and Beijing/UTC midnight boundaries.
    let rs_next_months: Vec<f64> = [1_795_518_000_i64, 1_798_732_740, 1_801_411_200]
        .into_iter()
        .map(|sec| switch::next_month(Timestamp::from_second(sec).unwrap()))
        .collect();
    assert_eq!(json!(rs_next_months), py_read_rust["next_months"]);
}

#[test]
fn dashboard_config_and_session_cookie_hmac_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let cfg_path = dash_config::path_for(&home.path().join("console"));
    let cfg_str = cfg_path.to_str().unwrap();

    // 1. Python sets up and saves dashboard.json, and creates a signed session cookie.
    let py_out = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol.dashboard import auth, config

path = sys.argv[1]
cfg = config.setup(
    path,
    public_url='https://Board.Example.COM:8443/',
    app='/private/lark_app.json',
    port=9123,
    tunnel={'config': '/etc/cf.yml', 'name': 'board-1', 'extra_field': 'keep-me'},
    now=1700000000.0,
)
cfg['owner'] = 'ou_owner_000001'
cfg['owner_name'] = '管理员·张三'
cfg['allow'] = ['ou_member_00001', 'ou_member_00002']
cfg['claim_until'] = None
cfg['notify'] = {
    'webhook': 'https://open.feishu.cn/open-apis/bot/v2/hook/test-1234',
    'secret': 'webhook-secret-xyz',
}
config.save(path, cfg)
loaded = config.load(path)
cookie = auth.make_session(
    {'open_id': 'ou_owner_000001', 'name': '管理员·张三'},
    loaded['secret'],
    now=1700000000.0,
)
print(json.dumps({'config': loaded, 'cookie': cookie}, ensure_ascii=False))
"#,
        &[cfg_str],
    );

    // 2. Rust loads dashboard.json and verifies the Python-signed session cookie.
    let mut rs_cfg = dash_config::load(&cfg_path).unwrap();
    assert!(rs_cfg.enabled);
    assert_eq!(rs_cfg.port, 9123);
    assert_eq!(rs_cfg.public_url, "https://board.example.com:8443");
    assert_eq!(rs_cfg.app, "/private/lark_app.json");
    assert_eq!(rs_cfg.owner.as_deref(), Some("ou_owner_000001"));
    assert_eq!(rs_cfg.owner_name.as_deref(), Some("管理员·张三"));
    assert_eq!(rs_cfg.allow, ["ou_member_00001", "ou_member_00002"]);
    assert_eq!(rs_cfg.claim_until, None);
    assert_eq!(rs_cfg.secret, py_out["config"]["secret"].as_str().unwrap());
    let tunnel = rs_cfg.tunnel.as_ref().unwrap();
    assert_eq!(tunnel.config, "/etc/cf.yml");
    assert_eq!(tunnel.name.as_deref(), Some("board-1"));
    assert_eq!(tunnel.other.get("extra_field"), Some(&json!("keep-me")));
    let notify = rs_cfg.notify.as_ref().unwrap();
    assert_eq!(
        notify.webhook,
        "https://open.feishu.cn/open-apis/bot/v2/hook/test-1234"
    );
    assert_eq!(notify.secret.as_deref(), Some("webhook-secret-xyz"));

    let py_cookie = py_out["cookie"].as_str().unwrap();
    let expected_exp = 1_700_000_000_i64 + SESSION_SECONDS;
    let verified_by_rust = auth::read_session(py_cookie, &rs_cfg.secret, 1_700_000_100.0)
        .expect("Rust must accept Python's HMAC session cookie");
    assert_eq!(
        verified_by_rust,
        Session {
            sub: "ou_owner_000001".to_owned(),
            name: "管理员·张三".to_owned(),
            exp: expected_exp,
        }
    );
    // Exact byte-for-byte cookie determinism for identical inputs.
    let rs_same_cookie = auth::make_session(
        "ou_owner_000001",
        "管理员·张三",
        &rs_cfg.secret,
        1_700_000_000.0,
    );
    assert_eq!(rs_same_cookie, py_cookie);
    // Expired and wrong-secret rejection in Rust.
    assert_eq!(
        auth::read_session(py_cookie, &rs_cfg.secret, expected_exp as f64),
        None
    );
    assert_eq!(
        auth::read_session(py_cookie, "wrong-secret", 1_700_000_100.0),
        None
    );

    // 3. Rust mutates and saves dashboard.json, and generates a new session cookie for Python.
    rs_cfg.allow.push("ou_member_00003".to_owned());
    rs_cfg.tunnel = Some(Tunnel {
        config: "/etc/cf2.yml".to_owned(),
        binary: Some("/opt/homebrew/bin/cloudflared".to_owned()),
        name: Some("board-2".to_owned()),
        other: object(json!({"custom": 42})),
    });
    rs_cfg.notify = Some(Notify {
        webhook: "https://open.feishu.cn/open-apis/bot/v2/hook/test-5678".to_owned(),
        secret: None,
    });
    dash_config::save(&cfg_path, &rs_cfg).unwrap();
    let rs_cookie = auth::make_session(
        "ou_member_00003",
        "测试同事",
        &rs_cfg.secret,
        1_700_000_000.0,
    );

    // 4. Python loads Rust's dashboard.json and verifies Rust's HMAC session cookie.
    let py_verify = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol.dashboard import auth, config

cfg = config.load(sys.argv[1])
cookie = sys.argv[2]
secret = cfg['secret']
exp = 1700000000 + 14 * 86400
print(json.dumps({
    'config': cfg,
    'valid': auth.read_session(cookie, secret, now=1700000100.0),
    'expired': auth.read_session(cookie, secret, now=float(exp)),
    'wrong_secret': auth.read_session(cookie, 'wrong-secret', now=1700000100.0),
}, ensure_ascii=False))
"#,
        &[cfg_str, &rs_cookie],
    );
    assert_eq!(
        py_verify["config"]["allow"],
        json!(["ou_member_00001", "ou_member_00002", "ou_member_00003"])
    );
    assert_eq!(
        py_verify["config"]["tunnel"],
        json!({
            "config": "/etc/cf2.yml",
            "binary": "/opt/homebrew/bin/cloudflared",
            "name": "board-2",
            "custom": 42,
        })
    );
    assert_eq!(
        py_verify["config"]["notify"],
        json!({
            "webhook": "https://open.feishu.cn/open-apis/bot/v2/hook/test-5678",
            "secret": null,
        })
    );
    assert_eq!(
        py_verify["valid"],
        json!({"sub": "ou_member_00003", "name": "测试同事", "exp": expected_exp})
    );
    assert_eq!(py_verify["expired"], Value::Null);
    assert_eq!(py_verify["wrong_secret"], Value::Null);
}

#[test]
fn admission_record_and_manifest_digest_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let (manifest_path, private_py) = copy_demo_worker(home.path());
    let manifest_str = manifest_path.to_str().unwrap();
    let private_py_str = private_py.to_str().unwrap();

    // 1. Exact SHA-256 `digest_of` / `manifest_digest` parity on `examples/demo_worker/autocontrol.json`.
    let repo_manifest = repo_root().join("examples/demo_worker/autocontrol.json");
    let rs_repo_manifest = Manifest::load(&repo_manifest).unwrap();
    let py_digests = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol.projects import manifest
from autocontrol import admission

repo_manifest = sys.argv[1]
temp_manifest = sys.argv[2]
private_py = sys.argv[3]

data, loaded_digest = manifest.load_manifest(repo_manifest)
file_digest = manifest.manifest_digest(repo_manifest)
report = admission.run_check(temp_manifest, private=private_py, live=True, save=True)
print(json.dumps({
    'loaded_digest': loaded_digest,
    'file_digest': file_digest,
    'passed': report['passed'],
    'report_digest': report['digest'],
    'record_file': str(admission.record_file(private_py, 'demo')),
}, ensure_ascii=False))
"#,
        &[
            repo_manifest.to_str().unwrap(),
            manifest_str,
            private_py_str,
        ],
    );
    assert_eq!(
        rs_repo_manifest.digest(),
        py_digests["loaded_digest"].as_str().unwrap()
    );
    assert_eq!(
        manifest_digest(&repo_manifest).as_deref(),
        py_digests["file_digest"].as_str()
    );
    assert_eq!(py_digests["passed"], json!(true));
    assert_eq!(
        admission::record_file(&private_py, "demo")
            .to_str()
            .unwrap(),
        py_digests["record_file"].as_str().unwrap()
    );

    // 2. Rust recognizes the admission record written by Python.
    let rs_project_py = ManifestProject::open(
        &manifest_path,
        &Options {
            private: Some(private_py.clone()),
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(
        admission::passed_digest(&private_py, "demo").as_deref(),
        Some(rs_repo_manifest.digest())
    );
    assert_eq!(admission::admitted(&rs_project_py), Ok(()));

    // 3. Rust runs admission check and writes `<private_rs>/admission/demo.json` -> Python accepts it.
    let private_rs = home.path().join("private_rs");
    let rs_options = Options {
        private: Some(private_rs.clone()),
        ..Options::default()
    };
    let rs_report = admission::run_check(&manifest_path, &rs_options, Check::default()).unwrap();
    assert!(rs_report.passed);
    assert_eq!(rs_report.digest.as_deref(), Some(rs_repo_manifest.digest()));

    let py_admitted = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol import admission
from autocontrol.projects.manifest import ManifestProject

manifest_path, private_rs = sys.argv[1], sys.argv[2]
project = ManifestProject(manifest_path, private=private_rs)
ok, reason = admission.admitted(project)
print(json.dumps({
    'passed_digest': admission.passed_digest(private_rs, 'demo'),
    'ok': ok,
    'reason': reason,
}, ensure_ascii=False))
"#,
        &[manifest_str, private_rs.to_str().unwrap()],
    );
    assert_eq!(
        py_admitted["passed_digest"].as_str(),
        Some(rs_repo_manifest.digest())
    );
    assert_eq!(py_admitted["ok"], json!(true));
    assert_eq!(py_admitted["reason"], json!(""));

    // 4. Mutating the manifest causes BOTH Rust and Python to reject the old admission record
    // with the exact same reason.
    let mut mutated: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    mutated["display_name"] = json!("修改后的示例脚本");
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&mutated).unwrap(),
    )
    .unwrap();

    let rs_mutated = ManifestProject::open(
        &manifest_path,
        &Options {
            private: Some(private_py.clone()),
            ..Options::default()
        },
    )
    .unwrap();
    let rs_err = admission::admitted(&rs_mutated).unwrap_err();
    let py_mutated = run_python(
        home.path(),
        r#"
import json, sys
from autocontrol import admission
from autocontrol.projects.manifest import ManifestProject

project = ManifestProject(sys.argv[1], private=sys.argv[2])
ok, reason = admission.admitted(project)
print(json.dumps({'ok': ok, 'reason': reason}, ensure_ascii=False))
"#,
        &[manifest_str, private_rs.to_str().unwrap()],
    );
    assert_eq!(py_mutated["ok"], json!(false));
    assert_eq!(rs_err, py_mutated["reason"].as_str().unwrap());
    assert_eq!(rs_err, "接入清单已变更，请重新运行准入检查");
}

#[test]
fn golden_yslzm_card_json_and_verdicts_parity() {
    let home = tempfile::tempdir().unwrap();

    // Ask Python to generate all 3 demo snapshots and render card, spinner card, full card,
    // verdicts, and HTML preview.
    let py_golden = run_python(
        home.path(),
        r#"
import json
from autocontrol.board.preview import card_html
from autocontrol.projects import load
from autocontrol.projects.yslzm.demo import demo_snapshot

project = load('yslzm')
out = {}
for stage in ('running', 'finished', 'done'):
    snap = demo_snapshot(project, stage)
    card = project.render(snap)
    out[stage] = {
        'snapshot': snap,
        'card': card,
        'card_spinner': project.render(snap, icons={'spinner': 'img_v3_test_spinner'}),
        'card_full': project.render_full(snap),
        'verdicts': project.task_verdicts(snap),
        'html': card_html(card),
    }
print(json.dumps(out, ensure_ascii=False))
"#,
        &[],
    );

    let rs_project = projects::load("yslzm", &Options::default()).unwrap();
    let setup = rs_project.setup();
    let renderer = setup.renderer();

    for (name, stage) in [
        ("running", Stage::Running),
        ("finished", Stage::Finished),
        ("done", Stage::Done),
    ] {
        let entry = &py_golden[name];
        let py_snap = &entry["snapshot"];

        // Rust's own demo_snapshot matches Python's demo_snapshot identically.
        let rs_snap = demo_snapshot(setup, stage);
        assert_eq!(
            rs_snap, *py_snap,
            "yslzm demo_snapshot mismatch for stage '{name}'"
        );

        // Render the exact Python snapshot with Rust and assert 100% JSON equality on every output.
        let rs_card = renderer.render(py_snap, None).unwrap();
        assert_eq!(
            rs_card, entry["card"],
            "CardRenderer::render mismatch for stage '{name}'"
        );

        let rs_card_spinner = renderer
            .render(py_snap, Some("img_v3_test_spinner"))
            .unwrap();
        assert_eq!(
            rs_card_spinner, entry["card_spinner"],
            "CardRenderer::render(spinner) mismatch for stage '{name}'"
        );

        let rs_card_full = renderer.render_full(py_snap).unwrap();
        assert_eq!(
            rs_card_full, entry["card_full"],
            "CardRenderer::render_full mismatch for stage '{name}'"
        );

        let rs_verdicts = serde_json::to_value(renderer.verdicts(py_snap)).unwrap();
        assert_eq!(
            rs_verdicts, entry["verdicts"],
            "CardRenderer::verdicts mismatch for stage '{name}'"
        );

        let rs_html = card_html(&rs_card);
        assert_eq!(
            rs_html,
            entry["html"].as_str().unwrap(),
            "card_html mismatch for stage '{name}'"
        );
    }

    // Sanity-check that verdicts cover a broad set of real tasks with all three verdict values.
    let finished_verdicts: BTreeSet<i64> = py_golden["finished"]["verdicts"]
        .as_object()
        .unwrap()
        .values()
        .filter_map(Value::as_i64)
        .collect();
    assert_eq!(finished_verdicts, BTreeSet::from([-1, 0, 1]));
}

#[test]
fn golden_manifest_demo_worker_card_and_verdicts_parity() {
    let home = tempfile::tempdir().unwrap();
    let (manifest_path, private_dir) = copy_demo_worker(home.path());
    let manifest_str = manifest_path.to_str().unwrap();
    let private_str = private_dir.to_str().unwrap();

    // Python builds a realistic projection snapshot for the manifest-driven demo_worker and
    // renders its Card JSON 2.0, render_full, verdicts, and HTML preview.
    let py_golden = run_python(
        home.path(),
        r#"
from datetime import datetime
import json, sys
from autocontrol.board.preview import card_html
from autocontrol.projects.manifest import ManifestProject

project = ManifestProject(sys.argv[1], private=sys.argv[2])
day = '2026-11-17'
ts = lambda clock: datetime.fromisoformat(f'{day}T{clock}:00+08:00').timestamp()

proj = project.new_projection(f'{day}T09:15:00+08:00', restore=False)
proj.set_round(project.phases)
proj.apply_event({
    'kind': 'plan',
    'phase': 'status',
    'observed_at': ts('09:15'),
    'plan': {
        'game_day': day,
        'full_checklist_summary': {
            'goals': {
                'signin': {'status': 'not_started'},
                'mail': {'status': 'incomplete', 'counts': {'claimed': 0}},
                'energy': {'status': 'not_started', 'current': 0, 'total': 3},
                'limited_event': {'status': 'closed', 'reason': 'not_open'},
                'open_activities': {'status': 'complete', 'counts': {'unsupported': 0}},
                'weekly_pack': {'status': 'blocked', 'reason': 'insufficient_currency'},
            }
        },
        'dynamic_candidates': [ts('10:15')],
    },
})
proj.apply_event({'kind': 'phase_started', 'phase': 'daily', 'observed_at': ts('09:16')})
proj.apply_event({'kind': 'task_finished', 'task_id': 'signin', 'status': 'complete'})
proj.apply_event({'kind': 'task_finished', 'task_id': 'mail_read', 'status': 'complete'})
proj.apply_event({'kind': 'task_finished', 'task_id': 'mail', 'status': 'complete', 'counts': {'claimed': 2}})
proj.apply_event({'kind': 'task_progress', 'task_id': 'energy', 'status': 'waiting', 'current': 1, 'total': 3, 'next_run_at': ts('10:15')})
proj.apply_event({'kind': 'phase_finished', 'phase': 'daily', 'status': 'waiting'})
proj.apply_result({
    'phase': 'shop',
    'game_day': day,
    'execution': 'partial',
    'updates': [('weekly_pack', {'status': 'blocked', 'reason': 'pack_sold_out'})],
    'finished_at': f'{day}T09:18:00+08:00',
})
proj.finish_run(f'{day}T09:18:00+08:00')
snap = proj.snapshot()
card = project.render(snap)
print(json.dumps({
    'snapshot': snap,
    'card': card,
    'card_full': project.render_full(snap),
    'verdicts': project.task_verdicts(snap),
    'html': card_html(card),
}, ensure_ascii=False))
"#,
        &[manifest_str, private_str],
    );

    let rs_project = ManifestProject::open(
        &manifest_path,
        &Options {
            private: Some(private_dir),
            ..Options::default()
        },
    )
    .unwrap();
    let renderer = rs_project.setup().renderer();
    let py_snap = &py_golden["snapshot"];

    let rs_card = renderer.render(py_snap, None).unwrap();
    assert_eq!(rs_card, py_golden["card"]);
    assert_eq!(
        renderer.render_full(py_snap).unwrap(),
        py_golden["card_full"]
    );
    assert_eq!(
        serde_json::to_value(renderer.verdicts(py_snap)).unwrap(),
        py_golden["verdicts"]
    );
    assert_eq!(card_html(&rs_card), py_golden["html"].as_str().unwrap());
}
