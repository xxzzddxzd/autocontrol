use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::projects::manifest::demo;

/// A copy of the example project (or another script in its place) that no check has seen.
struct Demo {
    folder: TempDir,
    manifest: PathBuf,
}

impl Demo {
    fn new(worker: Option<&str>, change: impl FnOnce(&mut Value)) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let target = folder.path().join("demo");
        fs::create_dir(&target).unwrap();
        fs::copy(
            root.join("sdk/python/autocontrol_worker.py"),
            target.join("autocontrol_worker.py"),
        )
        .unwrap();
        let source = worker.map_or_else(
            || fs::read_to_string(root.join("examples/demo_worker/worker.py")).unwrap(),
            str::to_owned,
        );
        fs::write(target.join("worker.py"), source).unwrap();
        let mut data = demo();
        data["private"] = json!(folder.path().join("private").to_str().unwrap());
        change(&mut data);
        let manifest = target.join("autocontrol.json");
        fs::write(&manifest, data.to_string()).unwrap();
        Self { folder, manifest }
    }

    fn check(&self, check: Check) -> Report {
        run_check(&self.manifest, &Options::default(), check).unwrap()
    }

    fn project(&self) -> ManifestProject {
        ManifestProject::open(&self.manifest, &Options::default()).unwrap()
    }
}

fn passed(report: &Report, id: &str) -> bool {
    report
        .criteria
        .iter()
        .find(|item| item.id == id)
        .unwrap_or_else(|| panic!("no {id} in {report:?}"))
        .passed
}

const STATIC: Check = Check {
    live: false,
    repeat: 1,
    save: true,
};

#[test]
fn the_example_worker_passes_and_is_admitted() {
    let demo = Demo::new(None, |_| {});
    assert!(
        admitted(&demo.project())
            .unwrap_err()
            .starts_with("尚未通过准入检查")
    );
    let report = demo.check(Check {
        repeat: 2,
        ..Check::default()
    });
    assert!(report.passed, "{report:#?}");
    let ids: Vec<&str> = report.criteria.iter().map(|item| item.id).collect();
    assert_eq!(
        ids,
        [
            "M1", "M2", "M3", "M4", "M5", "M6", "M7", "M8", "M9", "S1", "S2", "S3", "S4", "S5"
        ]
    );
    assert!(report.criteria.iter().all(|item| item.passed));
    let project = demo.project();
    assert_eq!(admitted(&project), Ok(()));
    let private = &project.setup().private;
    assert_eq!(
        passed_digest(private, "demo").as_deref(),
        Some(project.manifest().digest())
    );
    let text = format_report(&report);
    assert!(text.starts_with("准入检查：demo  通过\n"), "{text}");
    assert!(text.contains("  只读发现：退出码 0，"), "{text}");

    // The first check makes a private directory that scheduling accepts.
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let saved = PathBuf::from(report.saved_to.unwrap());
    assert_eq!(saved, record_file(private, "demo"));
    assert_eq!(mode(&demo.folder.path().join("private")), 0o700);
    assert_eq!(mode(saved.parent().unwrap()), 0o700);
    assert_eq!(mode(&saved), 0o600);
}

#[test]
fn a_changed_manifest_must_be_checked_again() {
    let demo = Demo::new(None, |_| {});
    demo.check(Check::default());
    let mut data: Value = serde_json::from_slice(&fs::read(&demo.manifest).unwrap()).unwrap();
    data["display_name"] = json!("示例脚本二");
    fs::write(&demo.manifest, data.to_string()).unwrap();
    assert_eq!(
        admitted(&demo.project()),
        Err("接入清单已变更，请重新运行准入检查".to_owned())
    );
}

#[test]
fn an_invalid_manifest_fails_the_first_criterion() {
    let demo = Demo::new(None, |data| *data = json!({"protocol": 1}));
    let report = demo.check(Check::default());
    assert!(!report.passed);
    assert_eq!(report.criteria.len(), 1);
    assert!(!passed(&report, "M1"));
    assert_eq!(report.saved_to, None);
}

#[test]
fn a_worker_that_changes_something_while_observing_is_refused() {
    let source = r#"
from autocontrol_worker import Worker
w = Worker()
w.plan({"signin": {"status": "complete"}})
w.count("actions_sent")
w.finish("complete", {"signin": {"status": "complete"}})
"#;
    let demo = Demo::new(Some(source), |_| {});
    let report = demo.check(Check::default());
    assert!(!report.passed);
    assert!(!passed(&report, "M7") && !passed(&report, "M6") && passed(&report, "M3"));
    let why = admitted(&demo.project()).unwrap_err();
    assert!(why.starts_with("最近一次准入检查未通过"), "{why}");
    assert_eq!(passed_digest(&demo.project().setup().private, "demo"), None);
}

#[test]
fn unknown_tasks_and_a_missing_plan_are_reported() {
    let source = r#"
import json
print(json.dumps({"v": 1, "phase": "status", "day": "2026-11-17", "outcome": "complete",
                  "tasks": {"ghost": {"status": "complete"}},
                  "metrics": {"actions_sent": 0, "reads": 1}}))
"#;
    let report = Demo::new(Some(source), |_| {}).check(Check::default());
    assert!(!report.passed && !passed(&report, "M4") && !passed(&report, "M5"));
    assert!(format_report(&report).contains("缺少 plan 事件"));
}

#[test]
fn a_static_check_admits_nothing() {
    let demo = Demo::new(None, |_| {});
    let report = demo.check(STATIC);
    assert!(passed(&report, "M1") && passed(&report, "M2") && !report.passed);
    assert!(admitted(&demo.project()).is_err());
}

#[test]
fn a_command_that_cannot_be_found_is_named() {
    for (program, why) in [
        ("./missing", "找不到可执行文件：./missing"),
        (
            "no-such-program-here",
            "PATH 中找不到命令：no-such-program-here",
        ),
    ] {
        let demo = Demo::new(None, |data| data["command"] = json!([program, "{phase}"]));
        let report = demo.check(Check::default());
        assert!(!report.passed && !passed(&report, "M2"));
        assert!(format_report(&report).contains(why), "{report:#?}");
    }
}

fn window_check(wake: &str, keys: &str, tasks: usize) -> Report {
    let source = r"
from autocontrol_worker import Worker

OPENS = 2_000_000_000
worker = Worker()
tasks = {'signin': {'status': 'complete'},
         'event': {'status': 'waiting', 'reason': 'not_open', 'next_run_at': OPENS},
         'radar': {'status': 'complete', 'counts': {'unsupported': 0}}}
tasks = {key: value for key, value in tasks.items() if key in KEYS}
worker.plan(tasks)
worker.count('actions_sent', 0).count('reads')
worker.finish('complete', tasks, next_wake=WAKE)
"
    .replace("WAKE", wake)
    .replace("KEYS", keys);
    let all = [
        json!({"id": "signin", "title": "每日签到", "section": "daily"}),
        json!({"id": "event", "title": "限时活动", "section": "daily",
               "demand": "window", "endpoint": "once"}),
        json!({"id": "radar", "title": "开放活动", "section": "daily", "discovery": true}),
    ];
    let demo = Demo::new(Some(&source), |data| {
        data["tasks"] = json!(all[..tasks]);
        data["count_keys"] = json!(["claimed", "unsupported"]);
    });
    demo.check(Check {
        save: false,
        ..Check::default()
    })
}

#[test]
fn a_waiting_window_task_needs_its_opening_time_in_next_wake() {
    let keys = "('signin', 'event', 'radar')";
    let good = window_check("[OPENS]", keys, 3);
    assert!(good.criteria.iter().all(|item| item.passed), "{good:#?}");
    let late = window_check("[]", keys, 3);
    assert!(!passed(&late, "M8") && passed(&late, "S5"));
}

#[test]
fn window_tasks_without_a_discovery_task_are_flagged() {
    let report = window_check("[OPENS]", "('signin', 'event')", 2);
    assert!(passed(&report, "M8") && !passed(&report, "S5"));
}

#[test]
fn the_declared_account_lock_must_be_probeable() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("main-account.lock");
    fs::write(&file, "").unwrap();
    fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
    for (path, probed) in [(file.as_path(), true), (folder.path(), false)] {
        let demo = Demo::new(None, |data| {
            data["account_lock"] = json!(path.to_str().unwrap());
        });
        assert_eq!(passed(&demo.check(STATIC), "M9"), probed);
    }
}

#[test]
fn an_adapter_is_graded_by_its_read_only_run() {
    let demo = Demo::new(None, |_| {});
    let report = run_adapter_check(&demo.project(), true, false).unwrap();
    let ids: Vec<&str> = report.criteria.iter().map(|item| item.id).collect();
    assert_eq!(ids, ["L1", "L2", "L3", "L4"]);
    assert!(report.passed, "{report:#?}");

    let broken = Demo::new(Some("raise SystemExit(5)"), |_| {});
    let report = run_adapter_check(&broken.project(), true, false).unwrap();
    assert!(!report.passed && !passed(&report, "L1") && !passed(&report, "L2"));
    assert!(format_report(&report).contains("退出码 5，阶段 process"));
}

#[test]
fn an_adapter_whose_account_is_in_use_is_not_read() {
    let folder = tempfile::tempdir().unwrap();
    fs::set_permissions(folder.path(), Permissions::from_mode(0o700)).unwrap();
    let account = folder.path().join("account.lock");
    let _held = locks::acquire(&account).unwrap();
    let demo = Demo::new(None, |data| {
        data["account_lock"] = json!(account.to_str().unwrap());
    });
    let report = run_adapter_check(&demo.project(), true, false).unwrap();
    assert_eq!(report.criteria.len(), 1);
    assert!(!report.passed && !passed(&report, "L1"));
}
