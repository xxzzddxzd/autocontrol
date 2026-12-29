//! The adapter with real child processes, and how its records settle steps on the board.
//!
//! Cases of `tests/yslzm/{test_project,test_round,test_settled_steps}.py`.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::json;
use tempfile::TempDir;

use super::summary::summarize;
use super::*;
use crate::board::projection::Projection;
use crate::projects::Report;

const DAY: &str = "2026-11-23";
const MORNING: &str = "2026-11-23T06:04:00+08:00";
const NOON: &str = "2026-11-23T13:17:00+08:00";

/// Runs one phase, or reads the plan.
const PHASE_WORKER: &str = r"
import json, os, sys, time
phase, day = sys.argv[1], sys.argv[3]
if '--invocation-scope' in sys.argv:
    assert json.loads(sys.stdin.read()) == {'uncertain_targets': []}
event = {'kind': 'plan', 'phase': phase, 'observed_at': time.time(), 'plan': {'game_day': day}}
os.write(int(os.environ['YSLZM_PROGRESS_FD']), (json.dumps(event) + '\n').encode())
print('private noise that must not be kept')
summary = {'game_day': day, 'execution': 'complete' if phase == 'status' else 'partial'}
if phase == 'cardbook':
    summary.update(kind='cardbook_daily', status='awaiting_completion', ordinary_sent=5,
                   ordinary_limit=13, running_tasks=5)
print(json.dumps(summary))
";

/// Runs a whole round. The file `behaviour` names what a phase does instead of ending well.
const ROUND_WORKER: &str = r"
import json, os, sys, time
args = sys.argv[1:]
if args[:1] != ['run']:
    sys.exit(2)
phases, day = args[2].split(','), args[4]
assert args[3] == '--not-before-game-day' and args[5] == '--scheduled-result', args
behaviour = json.load(open('behaviour'))
fd = int(os.environ['YSLZM_PROGRESS_FD'])
for phase in phases:
    event = {'kind': 'task_started', 'phase': phase, 'task_id': 'arena'}
    os.write(fd, (json.dumps(event) + '\n').encode())
    if behaviour.get(phase) == 'hang':
        time.sleep(30)
    if behaviour.get(phase) == 'crash':
        sys.exit(1)
    result = {'game_day': day, 'execution': 'complete', 'policy_jobs': {},
              'run_scope': {'uncertain_targets': [[phase, 1]]}}
    print(json.dumps({'phase': phase, 'exit_code': 0, 'logins': int(phase == phases[0]),
                      'result': result}), flush=True)
";

fn place(worker: &str) -> (TempDir, Yslzm) {
    let folder = tempfile::tempdir().unwrap();
    let new = |name: &str| {
        let path = folder.path().join(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
        path
    };
    let (workdir, private) = (new("workdir"), new("private"));
    fs::write(workdir.join("main.py"), worker).unwrap();
    let project = Yslzm::new(&Options {
        workdir: Some(workdir),
        private: Some(private),
        python: None,
    });
    (folder, project)
}

fn archived(project: &Yslzm) -> Vec<PathBuf> {
    let Ok(days) = fs::read_dir(project.setup.private.join("results")) else {
        return Vec::new();
    };
    days.flat_map(|day| fs::read_dir(day.unwrap().path()).unwrap())
        .map(|file| file.unwrap().path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "json"))
        .collect()
}

// -- workers -------------------------------------------------------------------

#[test]
fn a_phase_runs_in_its_own_worker_and_keeps_only_known_fields() {
    let (_folder, project) = place(PHASE_WORKER);
    let mut scope = project.new_run_scope().unwrap();
    let mut events = Vec::new();
    let record = project
        .run_phase(
            "cardbook",
            DAY,
            Some(&mut scope),
            None,
            &mut |event: &Value| {
                events.push(event["kind"].clone());
            },
        )
        .unwrap();
    assert_eq!(events, ["plan"]);
    assert_eq!(record["command"], "cardbook");
    assert_eq!(record["cardbook_status"], "awaiting_completion");
    assert_eq!(record["ordinary_sent"], 5);
    let [saved] = &archived(&project)[..] else {
        panic!("one record");
    };
    let saved = fs::read_to_string(saved).unwrap();
    assert!(saved.contains("awaiting_completion") && !saved.contains("private noise"));
    let refused = project.run_phase("status", DAY, None, None, &mut |_: &Value| {});
    assert_eq!(refused, Err(UnknownPhase("status".to_owned())));
}

#[test]
fn the_plan_is_read_without_a_record() {
    let (_folder, project) = place(PHASE_WORKER);
    let mut events = 0;
    let (code, record) = project.observe(DAY, None, None, &mut |_: &Value| events += 1);
    assert_eq!((code, events), (0, 1));
    assert_eq!(record["execution"], "complete");
    assert!(archived(&project).is_empty());
}

#[test]
fn a_worker_that_does_not_answer_is_a_failed_connection() {
    let (_folder, mut project) = place("import time\ntime.sleep(30)\n");
    let failed = json!({"execution": "failed", "failure_stage": "connect"});
    let short = Some(Duration::from_millis(200));
    let (code, record) = project.observe(DAY, short, None, &mut |_: &Value| {});
    assert_eq!((code, Value::Object(record)), (1, failed.clone()));

    project.setup.workdir.push("missing");
    let (code, record) = project.observe(DAY, None, None, &mut |_: &Value| {});
    assert_eq!((code, Value::Object(record)), (1, failed));
    let record = project
        .run_phase("craft", DAY, None, None, &mut |_: &Value| {})
        .unwrap();
    assert_eq!(record["failure_stage"], "project_cwd");
    assert_eq!(archived(&project).len(), 1);
}

/// What a check's read-only run finds.
fn live_checks(worker: &str) -> Vec<Criterion> {
    let (_folder, project) = place(worker);
    let state = project.setup.private.join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, Permissions::from_mode(0o700)).unwrap();
    let report = crate::admission::run_adapter_check(&project, true, false).unwrap();
    let live = |item: &Criterion| item.id.starts_with('L');
    report.criteria.into_iter().filter(live).collect()
}

#[test]
fn a_check_grades_the_read_only_run() {
    let items = live_checks(PHASE_WORKER);
    let ids: Vec<&str> = items.iter().map(|item| item.id).collect();
    assert_eq!(ids, ["L1", "L2", "L3", "L4"]);
    assert!(items.iter().all(|item| item.passed), "{items:?}");

    let noisy = PHASE_WORKER.replace(
        "print('private noise that must not be kept')\n",
        "for task, status in (('mystery_task', 'complete'), ('arena', 'weird_state')):\n    \
         event = {'kind': 'task_finished', 'task_id': task, 'status': status}\n    \
         os.write(int(os.environ['YSLZM_PROGRESS_FD']), (json.dumps(event) + '\\n').encode())\n",
    );
    assert_ne!(noisy, PHASE_WORKER);
    let items = live_checks(&noisy);
    let passed: Vec<bool> = items.iter().map(|item| item.passed).collect();
    assert_eq!(passed, [true, true, false, true]);
    assert_eq!(items[2].detail, "mystery_task；weird_state");
}

type Finished = Vec<(String, Record)>;

fn round(
    project: &Yslzm,
    phases: &[&str],
    behaviour: &Value,
    scope: Option<&mut RunScope>,
) -> (Result<(), RoundAborted>, Finished, Vec<Value>) {
    if project.setup.workdir.is_dir() {
        fs::write(
            project.setup.workdir.join("behaviour"),
            behaviour.to_string(),
        )
        .unwrap();
    }
    let phases: Vec<String> = phases.iter().map(|phase| (*phase).to_owned()).collect();
    let (mut finished, mut events) = (Vec::new(), Vec::new());
    let ended = project.run_round(
        &phases,
        DAY,
        scope,
        None,
        &mut |report: Report<'_>| match report {
            Report::Event(event) => events.push(event["phase"].clone()),
            Report::Phase(name, record) => finished.push((name.to_owned(), record)),
        },
    );
    (ended, finished, events)
}

fn names(finished: &Finished) -> Vec<&str> {
    finished.iter().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn a_shared_round_reports_each_phase_in_order() {
    let (_folder, project) = place(ROUND_WORKER);
    let mut scope = project.new_run_scope().unwrap();
    let phases = ["cardbook", "auto", "craft"];
    let (ended, finished, events) = round(&project, &phases, &json!({}), Some(&mut scope));
    assert_eq!(ended, Ok(()));
    assert_eq!(names(&finished), phases);
    assert_eq!(events, phases);
    for ((name, record), logins) in finished.iter().zip([1, 0, 0]) {
        assert_eq!(record["command"], **name);
        assert_eq!(record["exit_code"], 0);
        assert_eq!(record["session_logins"], logins);
        assert!(record.contains_key("started_at") && record.contains_key("finished_at"));
    }
    assert_eq!(project.phase_metrics(&finished[0].1)["sessions"], 1);
    assert_eq!(scope["uncertain_targets"].as_array().unwrap().len(), 3);
    assert_eq!(archived(&project).len(), 3);
}

#[test]
fn a_phase_that_hangs_or_crashes_is_reported_and_later_ones_are_left() {
    let (_folder, mut project) = place(ROUND_WORKER);
    project.setup.phase_timeout = Some(Duration::from_secs(4));
    let phases = ["cardbook", "auto", "craft"];
    let (_, finished, _) = round(&project, &phases, &json!({"auto": "hang"}), None);
    assert_eq!(names(&finished), ["cardbook", "auto"]);
    assert_eq!(finished[1].1["execution"], "timeout");

    let (_, finished, _) = round(&project, &phases, &json!({"auto": "crash"}), None);
    assert_eq!(names(&finished), ["cardbook", "auto"]);
    assert_ne!(finished[1].1["execution"], "complete");
    assert!(finished[1].1.get("game_day").is_none_or(Value::is_null));
}

#[test]
fn a_round_that_cannot_start_reports_nothing() {
    let (_folder, mut project) = place("import sys\nsys.exit(2)\n");
    let nothing = json!({});
    let (ended, finished, _) = round(&project, &["cardbook", "auto"], &nothing, None);
    assert_eq!((ended, finished), (Ok(()), Vec::new()));
    for phases in [&[][..], &["auto", "auto"], &["status"]] {
        let (ended, finished, _) = round(&project, phases, &nothing, None);
        assert_eq!((ended, finished), (Err(RoundAborted), Vec::new()));
    }
    project.setup.workdir.push("missing");
    let (ended, finished, _) = round(&project, &["cardbook"], &nothing, None);
    assert_eq!((ended, finished), (Ok(()), Vec::new()));
}

#[test]
fn one_worker_per_round_only_when_the_operator_asks() {
    let (_folder, project) = place("");
    assert!(!project.shares_session());
    for (settings, shared) in [
        (r#"{"shared_session": true}"#, true),
        ("{not json", false),
        (r#"{"shared_session": "yes"}"#, false),
    ] {
        fs::write(project.setup.private.join("autocontrol.json"), settings).unwrap();
        assert_eq!(project.shares_session(), shared, "{settings}");
    }
}

// -- records -------------------------------------------------------------------

fn record(value: Value) -> Record {
    match value {
        Value::Object(record) => record,
        other => panic!("not an object: {other}"),
    }
}

#[test]
fn facts_keep_only_the_jobs_of_the_phase_and_the_event_books_state() {
    let (_folder, project) = place("");
    let facts = project.result_facts(&record(json!({
        "command": "craft", "game_day": DAY, "execution": "partial",
        "policy_jobs": {
            "gold_purchase": {"status": "complete"},
            "qianhuan": {"status": "complete"},
            "unknown_job": {"status": "complete"},
        },
    })));
    let done = record(json!({"status": "complete"}));
    assert_eq!(facts.updates, [("gold_purchase".to_owned(), done)]);

    let book = project.result_facts(&record(json!({
        "command": "cardbook", "cardbook_status": "awaiting_completion",
        "failure_stage": "summary", "ordinary_sent": 5, "execution": "partial",
    })));
    assert_eq!(names(&book.updates), ["cardbook", "cardbook"]);
    assert_eq!(book.updates[0].1["status"], "awaiting_completion");
    let lost = json!({"status": "result_unavailable", "reason": "ended_without_result"});
    assert_eq!(book.updates[1].1, record(lost));
    assert_eq!(book.reason.as_deref(), Some("summary"));
}

#[test]
fn metrics_add_up_what_the_record_counts() {
    let (_folder, project) = place("");
    let metrics = project.phase_metrics(&record(json!({
        "confirmed_reward_counts": {"mail": 2, "odd": true},
        "confirmed_pet_counts": {"feed": 3},
        "policy_jobs": {"gold_purchase": {"confirmed_actions": 4}, "odd": 1},
        "action_issues": [
            {"status": "failed", "count": 2}, {"status": "failed"}, {"status": "uncertain"}, 7,
        ],
        "sent_actions": 12,
    })));
    let expected = json!({
        "actions_confirmed": 9, "actions_failed": 3, "actions_unconfirmed": 1, "actions_sent": 12,
    });
    assert_eq!(Value::Object(metrics), expected);
}

// -- settled steps ---------------------------------------------------------------

/// The worker's last read of the round of 2026-11-23, 06:00.
fn red_dots() -> Value {
    json!({
        "status": "partial_scope_observed",
        "ui_coin_buttons": {"status": "cleared", "claimable": 0, "unknown": 0, "unsupported": 0},
        "lottery_sign_ins": {"status": "cleared", "claimable": 0, "unknown": 0},
        "blind_box_workshop": {"status": "cleared"},
        "blind_box_draws": {"status": "outside_draw_window"},
        "lottery_red_envelopes": {"status": "closed"},
        "vvanna_rewards": {"status": "cleared", "claimable_count": 0},
        "vvanna_quiz": {"status": "complete"},
        "discount_packages": {"status": "cleared", "claimable": 0, "unknown": 0},
        "monthly_sign": {"status": "cleared"},
        "social_topic_coins": {"status": "unknown", "claimable": 0, "unknown": 0,
            "unsupported": 1, "reason": "task_template_unsupported",
            "failure_stage": "task_eligibility"},
        "lottery_sign_coins": {"status": "cleared", "claimable": 0, "unknown": 0,
            "unsupported": 0},
    })
}

fn goals() -> Value {
    json!({
        "arena": {"status": "complete", "attempted": true, "availability": "open",
            "counts": {"obtained": 12, "limit": 12, "remaining": 0, "scheme_slots": 4}},
        "guild": {"status": "complete", "attempted": true, "availability": "open",
            "counts": {"support_used": 3, "support_target": 3,
                "inspiration_used": 5, "inspiration_target": 5}},
    })
}

/// The record the console gets of a round with this last read.
fn auto_record(red_dots: Value, more: Value) -> Record {
    let mut native = record(json!({
        "game_day": DAY, "execution": "partial", "red_dot_sources": red_dots,
        "full_checklist_summary": {"scope": "full_daily", "attempted": true, "complete": false,
            "goals": goals()},
    }));
    native.extend(record(more));
    let mut ended = summarize("auto", DAY, 0, Some(&native));
    set(&mut ended, "command", "auto");
    ended
}

fn finished(board: &mut Projection<'_>, project: &Yslzm, task: &str, status: &str, when: &str) {
    let when = project.setup.schedule.local_iso(when).unwrap();
    board.apply_event(&json!({
        "kind": "task_finished", "phase": "auto", "task_id": task, "status": status,
        "game_day": DAY, "observed_at": when.timestamp().as_second(),
    }));
}

fn board<'a>(project: &'a Yslzm, when: &str) -> Projection<'a> {
    let when = project.setup.schedule.local_iso(when).unwrap();
    project.setup.new_projection(&when, false)
}

fn row(board: &Projection<'_>, task: &str) -> Value {
    let snapshot = board.snapshot();
    let rows = snapshot["tasks"].as_array().unwrap();
    rows.iter()
        .find(|row| row["task_id"] == task)
        .unwrap_or_else(|| panic!("no row {task}"))
        .clone()
}

#[test]
fn the_last_read_settles_every_source_with_nothing_left() {
    let (_folder, project) = place("");
    let facts = project.result_facts(&auto_record(red_dots(), json!({})));
    let steps = [
        "lottery_sign_coins",
        "lottery_sign",
        "ui_coin_rewards",
        "vvanna_reward",
        "vvanna_quiz",
        "blind_box",
        "monthly_sign",
        "discount_package_reward",
        "arena_daily",
        "guild_daily",
    ];
    assert_eq!(names(&facts.updates), steps);
    let state = record(json!({"status": "cleared"}));
    assert!(facts.updates.iter().all(|(_, given)| *given == state));

    for command in ["cardbook", "craft", "wardrobe", "activities", "daily"] {
        let mut other = auto_record(red_dots(), json!({}));
        set(&mut other, "command", command);
        assert!(settled_steps(&other).is_empty(), "{command}");
    }
}

#[test]
fn claimed_steps_are_complete_on_the_card_of_the_same_round() {
    let (_folder, project) = place("");
    let mut board = board(&project, MORNING);
    let claimed = [
        "guild_daily",
        "lottery_sign_coins",
        "ui_coin_rewards",
        "vvanna_reward",
        "blind_box",
    ];
    for task in claimed {
        finished(&mut board, &project, task, "confirmed", MORNING);
    }
    // On Monday the daily job only saves the schemes.
    finished(&mut board, &project, "arena_daily", "prepared", MORNING);
    let tasks = || claimed.into_iter().chain(["arena_daily"]);
    for task in tasks() {
        assert_eq!(row(&board, task)["status"], "incomplete", "{task}");
    }
    board.apply_result(&project.result_facts(&auto_record(red_dots(), json!({}))));
    for task in tasks() {
        let row = row(&board, task);
        assert_eq!(row["status"], "complete", "{task}");
        assert_eq!(row["done_at"], MORNING, "{task}");
        assert_eq!(row["level"], "step", "{task}");
    }
    // Steps never prove their goal complete.
    assert_eq!(row(&board, "free_lottery")["status"], "not_started");
}

#[test]
fn a_source_with_anything_left_or_unknown_settles_nothing() {
    for state in [
        json!({"status": "cleared", "claimable": 1, "unknown": 0, "unsupported": 0}),
        json!({"status": "cleared", "claimable": 0, "unknown": 1, "unsupported": 0}),
        json!({"status": "cleared", "claimable": 0, "unknown": 0, "unsupported": 1}),
        json!({"status": "cleared", "claimable": true}),
        json!({"status": "cleared", "claimable": "0"}),
        json!({"status": "needs_claim", "claimable": 2}),
        json!({"status": "unknown", "reason": "provider_unavailable"}),
        json!({"status": "partial"}),
        json!("cleared"),
    ] {
        let details = json!({"red_dot_sources": {"sources": {"lottery_sign_coins": state}}});
        let record = record(json!({"command": "auto", "feature_details": details}));
        assert!(settled_steps(&record).is_empty(), "{state}");
    }
}

#[test]
fn goals_short_of_their_target_settle_no_step() {
    let guild = |support: [i64; 2], inspiration: [i64; 2]| {
        json!({"guild": {"status": "incomplete", "counts": {
            "support_used": support[0], "support_target": support[1],
            "inspiration_used": inspiration[0], "inspiration_target": inspiration[1]}}})
    };
    for goals in [
        json!({"arena": {"status": "incomplete"}}),
        json!({"arena": {"status": "unknown"}}),
        guild([3, 3], [4, 5]),
        guild([2, 3], [5, 5]),
        guild([0, 0], [0, 0]),
        json!({"guild": {"counts": {"support_used": 3, "support_target": 3}}}),
    ] {
        let list = json!({"goals": goals});
        let record = record(json!({"command": "auto", "full_checklist_summary": list}));
        assert!(settled_steps(&record).is_empty(), "{goals}");
    }
}

#[test]
fn a_climb_that_cannot_be_won_settles_the_arena() {
    let (_folder, project) = place("");
    let mut board = board(&project, MORNING);
    let when = project.setup.schedule.local_iso(MORNING).unwrap();
    board.apply_event(&json!({
        "kind": "task_failed", "phase": "auto", "task_id": "arena_daily", "status": "failed",
        "game_day": DAY, "observed_at": when.timestamp().as_second(),
    }));
    finished(&mut board, &project, "arena_daily", "prepared", NOON);
    finished(&mut board, &project, "arena_climb", "unwinnable", NOON);
    assert_eq!(row(&board, "arena_daily")["trouble"], "failed");
    assert_eq!(row(&board, "arena_climb")["status"], "blocked");
    let climb = json!({"arena_climb": {"kind": "arena_climb", "status": "unwinnable",
        "reason": "higher_opponent_score"}});
    board.apply_result(&project.result_facts(&auto_record(red_dots(), climb)));
    for task in ["arena", "arena_daily", "arena_climb"] {
        let row = row(&board, task);
        assert_eq!(row["status"], "complete", "{task}");
        assert!(
            row.get("reason").is_none() && row.get("trouble").is_none(),
            "{row}"
        );
    }
}

#[test]
fn the_wardrobe_is_harvested_when_only_blocked_fashions_remain() {
    let (_folder, project) = place("");
    let run = |jobs: Value| {
        let mut board = board(&project, NOON);
        board.apply_result(&project.result_facts(&record(json!({
            "command": "wardrobe", "game_day": DAY, "execution": "partial",
            "finished_at": NOON, "policy_jobs": jobs,
        }))));
        ["palette_unlock", "qianhuan"].map(|task| row(&board, task)["status"].clone())
    };
    let blocked = run(json!({
        "palette_unlock": {"status": "blocked", "reason": "insufficient_materials",
            "remaining_fashions": 400},
        "qianhuan": {"status": "blocked", "remaining_fashions": 411,
            "blocked_by_ordinary_palettes": 411},
    }));
    assert_eq!(blocked, ["complete", "complete"]);
    let open = run(json!({
        "palette_unlock": {"status": "partial", "remaining_fashions": 5},
        "qianhuan": {"status": "uncertain"},
    }));
    assert_eq!(open, ["incomplete", "result_unavailable"]);
}

// -- demo, requested lines, bear/astrology, cardbook resume --------------------

#[test]
fn demo_snapshots_render_valid_cards_and_survive_sanitizing() {
    use super::demo::{Stage, demo_snapshot};
    use crate::board::card::elements::{CARD_LIMIT, TAG_LIMIT, size, tags};

    let (_folder, project) = place("");
    let renderer = project.setup.renderer();
    let sanitizer = project.setup.sanitizer();
    for (stage, expected_template) in [
        (Stage::Running, "blue"),
        (Stage::Finished, "orange"),
        (Stage::Done, "green"),
    ] {
        let snap = demo_snapshot(&project.setup, stage);
        let card = renderer.render(&snap, None).unwrap();
        assert!(tags(&card) <= TAG_LIMIT && size(&card) <= CARD_LIMIT);
        assert_eq!(card["header"]["template"], expected_template, "{stage:?}");
        let full = renderer.render_full(&snap).unwrap();
        assert_eq!(full["header"]["template"], expected_template, "{stage:?}");
        let cleaned = sanitizer.clean(&snap).unwrap();
        assert_eq!(renderer.render(&cleaned, None).unwrap(), card);
    }
}

#[test]
fn requested_lines_and_new_activities_match_catalog_and_summary() {
    use super::states::{PHASE_JOBS, PLACEHOLDER_JOBS};
    use crate::board::catalog::{Demand, Status};

    let (_folder, project) = place("");
    let catalog = &project.setup.catalog;
    let requested = [
        ("collection_fashion", "收集时装奖励", None),
        ("activity_sign", "活动签到", Some(Demand::Window)),
        ("heart_gift", "心意赠礼", Some(Demand::Window)),
        ("balloon_gift", "砰砰寻礼", Some(Demand::Window)),
        ("youth_mystery", "青春迷局", Some(Demand::Window)),
        ("dress_story", "变装物语", Some(Demand::Window)),
        ("avatar_title_dots", "头像称号红点", None),
        ("curious_blind_box", "奇趣盲盒", Some(Demand::Window)),
        ("travel_cat", "灵狐游虹野", Some(Demand::Window)),
        ("hunt_treasure", "碧海心愿瓶", Some(Demand::Window)),
        ("vvanna_gift", "玩呐礼包", None),
        ("friend_requests", "好友申请", None),
        ("fashion_monthly", "时尚月刊", None),
    ];
    let activity_jobs = PHASE_JOBS
        .iter()
        .find(|(phase, _)| *phase == "activities")
        .unwrap()
        .1;
    for (key, title, demand) in requested {
        let spec = catalog.task(key).unwrap_or_else(|| panic!("missing {key}"));
        assert_eq!(
            (
                spec.title.as_str(),
                spec.section.as_str(),
                spec.kind,
                spec.seed,
                spec.demand
            ),
            (title, "activities", TaskKind::Job, false, demand),
            "{key}"
        );
        assert!(activity_jobs.contains(&key), "{key}");
    }
    assert_eq!(
        catalog.normalize(Some("unsupported"), None),
        Status::Unsupported
    );

    let mut policy_jobs = Record::new();
    for name in activity_jobs {
        set(&mut policy_jobs, name, json!([{"status": "closed"}]));
    }
    for name in PLACEHOLDER_JOBS {
        set(
            &mut policy_jobs,
            name,
            json!([{"kind": name, "status": "unsupported"}]),
        );
    }
    set(
        &mut policy_jobs,
        "friend_requests",
        json!([
            {"kind": "friend_requests", "status": "confirmed", "operation": "ignore"},
            {"kind": "friend_requests", "status": "cleared"},
        ]),
    );
    set(
        &mut policy_jobs,
        "activity_sign",
        json!([
            {"kind": "activity_checkin", "status": "confirmed", "day": 7},
            {"kind": "activity_checkin", "status": "cleared", "cleared": 7},
        ]),
    );
    set(
        &mut policy_jobs,
        "travel_cat",
        json!([{"kind": "travel_cat", "status": "waiting", "arrives_in_minutes": 12}]),
    );
    set(
        &mut policy_jobs,
        "hunt_treasure",
        json!([{"kind": "hunt_treasure", "status": "daily_limit_complete"}]),
    );
    let summary = record(json!({
        "game_day": DAY,
        "execution": "complete",
        "policy_jobs": policy_jobs,
    }));
    let mut rec = summarize("activities", DAY, 0, Some(&summary));
    set(&mut rec, "command", "activities");
    assert_eq!(rec["execution"], "waiting");
    assert!(!rec.contains_key("feature_problems"));
    assert_eq!(
        rec["policy_jobs"]["friend_requests"]["confirmed_actions"],
        1
    );
    assert_eq!(rec["policy_jobs"]["travel_cat"]["status"], "waiting");
    assert_eq!(
        rec["policy_jobs"]["hunt_treasure"]["status"],
        "daily_limit_complete"
    );
    for name in PLACEHOLDER_JOBS {
        assert_eq!(rec["policy_jobs"][*name]["status"], "unsupported", "{name}");
    }
    let mut view = board(&project, NOON);
    view.apply_result(&project.result_facts(&rec));
    assert_eq!(row(&view, "collection_fashion")["status"], "unsupported");
    assert_eq!(row(&view, "travel_cat")["status"], "waiting");
    assert_eq!(row(&view, "hunt_treasure")["status"], "complete");
    let card = project
        .setup
        .renderer()
        .render(&view.snapshot(), None)
        .unwrap();
    let text = card.to_string();
    assert!(text.contains("灵狐游虹野") && text.contains("碧海心愿瓶"));
    assert!(text.contains("暂无流程") && text.contains("发现活动，但尚无处理流程"));
}

#[test]
fn bear_and_astrology_typed_increments_and_states_survive_pipeline() {
    use super::states::PHASE_JOBS;

    let (_folder, project) = place("");
    let activity_jobs = PHASE_JOBS
        .iter()
        .find(|(phase, _)| *phase == "activities")
        .unwrap()
        .1;

    // Bear states survive summarize -> result_facts -> projection -> card.
    for (native, expected) in [
        ("insufficient_resources", "blocked"),
        ("available", "incomplete"),
        ("daily_trade_complete", "complete"),
        ("daily_sale_limit_complete", "complete"),
        ("outside_trade_window", "complete"),
        ("uncertain", "result_unavailable"),
    ] {
        let mut jobs = Record::new();
        for name in activity_jobs {
            set(&mut jobs, name, json!([{"status": "closed"}]));
        }
        set(
            &mut jobs,
            "bear",
            json!([{"kind": "bear", "status": native, "score": 140, "buy_used": 0, "buy_target": 3}]),
        );
        let summary = record(json!({"game_day": DAY, "policy_jobs": jobs}));
        let mut rec = summarize("activities", DAY, 0, Some(&summary));
        set(&mut rec, "command", "activities");
        assert_eq!(rec["policy_jobs"]["bear"]["status"], native);
        let mut view = board(&project, NOON);
        view.apply_result(&project.result_facts(&rec));
        assert_eq!(row(&view, "bear")["status"], expected, "{native}");
        let rendered = project
            .setup
            .renderer()
            .render(&view.snapshot(), None)
            .unwrap()
            .to_string();
        if native != "uncertain" {
            assert!(!rendered.contains("服务器尚未提供该项状态"), "{native}");
        }
        if native == "insufficient_resources" {
            assert!(rendered.contains("资源不足"));
        }
    }

    // Bear + astrology typed increments stay in counts without inflating actions_confirmed.
    let mut jobs = Record::new();
    for name in activity_jobs {
        set(&mut jobs, name, json!([{"status": "closed"}]));
    }
    set(
        &mut jobs,
        "bear",
        json!([
            {"kind": "bear_welcome", "status": "confirmed", "reward_claimed": true, "coupons": 450},
            {"kind": "bear_store", "status": "confirmed", "quantity": 2, "currency": 116, "spent": 300},
            {"kind": "bear_store", "status": "confirmed", "quantity": 1, "currency": 120, "spent": 90},
            {"kind": "bear_buy", "status": "confirmed", "count": 3, "score_delta": -450},
            {"kind": "bear_sell", "status": "confirmed", "count": 3, "score_delta": 720, "jars": 30},
            {"kind": "bear", "status": "daily_trade_complete", "owner": 123456789},
        ]),
    );
    set(
        &mut jobs,
        "astrology",
        json!([
            {"kind": "astrology_spin", "status": "confirmed", "points": 25, "gold": 1200},
            {"kind": "astrology_reward", "status": "confirmed", "reward_claimed": true},
            {"kind": "astrology_attempt_reward", "status": "confirmed", "gain": 2},
            {"kind": "astrology", "status": "daily_limit_complete"},
        ]),
    );
    let summary = record(json!({"game_day": DAY, "sent_actions": 8, "policy_jobs": jobs}));
    let mut rec = summarize("activities", DAY, 0, Some(&summary));
    set(&mut rec, "command", "activities");
    let mut view = board(&project, NOON);
    view.apply_result(&project.result_facts(&rec));
    let bear = row(&view, "bear");
    assert_eq!(
        bear["counts"],
        json!({
            "confirmed_actions": 5,
            "confirmed_bear_welcome_rewards": 1,
            "confirmed_bear_welcome_coupons": 450,
            "confirmed_bear_store_purchases": 3,
            "confirmed_bear_store_score_spent": 300,
            "confirmed_bear_store_jars_spent": 90,
            "confirmed_bear_buys": 3,
            "confirmed_bear_sells": 3,
            "confirmed_bear_score_gained": 720,
            "confirmed_bear_score_spent": 450,
            "confirmed_bear_jars": 30,
        })
    );
    let astro = row(&view, "astrology");
    assert_eq!(
        astro["counts"],
        json!({
            "confirmed_actions": 3,
            "confirmed_spins": 1,
            "confirmed_astrology_points": 25,
            "confirmed_astrology_gold": 1200,
            "confirmed_score_rewards": 1,
            "confirmed_attempt_rewards": 1,
            "confirmed_attempts_gained": 2,
        })
    );
    let metrics = project.phase_metrics(&rec);
    assert_eq!(metrics["actions_confirmed"], 8);
    assert_eq!(metrics["actions_sent"], 8);
}

#[test]
fn cardbook_resume_and_failure_matrix_is_summarized_accurately() {
    use super::summary::{needs_fresh_session, result_exit_code};

    // Failed cardbook action + activity_resume failures + uncertain daily_reward_resume.
    let summary = record(json!({
        "game_day": DAY,
        "cardbook_actions": [
            {"kind": "cardbook_reward", "status": "confirmed"},
            {"kind": "cardbook_dispatch", "status": "uncertain", "error_type": "TimeoutError"},
        ],
        "activity_resume_actions": [
            {"feature": "ring_toss", "status": "confirmed", "remaining": 2, "score": 500},
            {"feature": "open_shop", "status": "pending_reconciliation"},
        ],
        "timed_free_reward_actions": [{"status": "confirmed"}],
        "friend_energy_resume_actions": [{"status": "session_refresh_required"}],
        "daily_reward_resume": {
            "status": "uncertain",
            "daily_activity": 90,
            "claimed_daily_chests": 4,
            "task_rewards_confirmed": 2,
            "chests_confirmed": 1,
        },
    }));
    let rec = summarize("cardbook", DAY, 1, Some(&summary));
    assert_eq!(rec["execution"], "failed");
    assert_eq!(rec["cardbook_status"], "uncertain");
    assert_eq!(rec["cardbook_action_kind"], "cardbook_dispatch");
    assert_eq!(rec["failure_stage"], "execute");
    assert_eq!(rec["error_type"], "TimeoutError");
    assert_eq!(
        rec["confirmed_cardbook_counts"],
        json!({"cardbook_dispatch": 0, "cardbook_refresh": 0, "cardbook_reward": 1})
    );
    assert_eq!(
        rec["confirmed_activity_counts"],
        json!({"activity_rewards": 0, "open_shop": 0, "ring_toss": 1})
    );
    assert_eq!(
        rec["activity_resume_state"]["ring_toss"],
        json!({"status": "confirmed", "remaining": 2, "score": 500})
    );
    assert_eq!(
        rec["cardbook_group_failures"],
        json!({
            "activity_resume": "pending_reconciliation",
            "friend_energy_resume": "session_refresh_required",
        })
    );
    assert_eq!(
        rec["activity_resume_problems"],
        json!({"open_shop": "pending_reconciliation"})
    );
    assert_eq!(
        rec["daily_reward_resume"],
        json!({
            "status": "uncertain",
            "daily_activity": 90,
            "claimed_daily_chests": 4,
            "task_rewards_confirmed": 2,
            "chests_confirmed": 1,
        })
    );
    assert_eq!(
        rec["feature_problems"],
        json!({"daily_reward_resume": "uncertain"})
    );
    assert!(needs_fresh_session(&rec));
    assert_eq!(result_exit_code(&rec), 1);
}
