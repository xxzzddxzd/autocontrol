use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use tempfile::TempDir;

use super::*;
use crate::dashboard::config::{Changes, Tunnel};
use crate::schedule::{ScheduleSpec, beijing};

const PROGRAM: &str = "/opt/autocontrol";

#[derive(Default)]
struct Child {
    command: Vec<String>,
    time_zone: Option<String>,
    code: Option<i32>,
    /// An idle scheduler exits at once when asked to stop.
    idle: bool,
    signals: Vec<i32>,
}

#[derive(Clone)]
struct FakeProcess {
    pid: i32,
    child: Rc<RefCell<Child>>,
}

impl Process for FakeProcess {
    fn pid(&self) -> i32 {
        self.pid
    }

    fn poll(&mut self) -> Option<i32> {
        self.child.borrow().code
    }

    fn signal(&mut self, number: i32) -> io::Result<()> {
        let mut child = self.child.borrow_mut();
        child.signals.push(number);
        if child.idle {
            child.code = Some(0);
        }
        Ok(())
    }
}

struct Fake {
    now: f64,
    spawned: Vec<FakeProcess>,
    /// Schedulers running outside the console, and locks that cannot be probed.
    busy: HashSet<PathBuf>,
    unusable: HashSet<PathBuf>,
    schedule: Arc<Schedule>,
    broken: Option<String>,
    loads: Cell<u32>,
    digest: Option<String>,
    passed: Option<String>,
    blocker: Option<String>,
    code: Option<String>,
    works: bool,
    checks: Cell<u32>,
    handover: PathBuf,
    replaced: Vec<(Vec<String>, Value)>,
    /// A child from before the program was replaced.
    earlier: Option<FakeProcess>,
    said: RefCell<Vec<String>>,
}

impl System for Fake {
    type Process = FakeProcess;

    fn clock(&self) -> f64 {
        self.now
    }

    fn sleep(&mut self, time: Duration) {
        self.now += time.as_secs_f64();
    }

    fn spawn(&mut self, launch: Launch<'_>) -> io::Result<FakeProcess> {
        let process = FakeProcess {
            pid: 1000 + self.spawned.len() as i32,
            child: Rc::new(RefCell::new(Child {
                command: launch.command.to_vec(),
                time_zone: launch.time_zone.map(str::to_owned),
                ..Child::default()
            })),
        };
        self.spawned.push(process.clone());
        Ok(process)
    }

    fn adopt(&mut self, pid: i32) -> FakeProcess {
        self.earlier
            .clone()
            .filter(|process| process.pid == pid)
            .unwrap_or_else(|| FakeProcess {
                pid,
                child: Rc::new(RefCell::new(Child {
                    code: Some(-1),
                    ..Child::default()
                })),
            })
    }

    fn lock_free(&self, lock: &Path) -> Result<bool, LockError> {
        if self.unusable.contains(lock) {
            return Err(LockError::Invalid("not a lock"));
        }
        Ok(!self.busy.contains(lock))
    }

    fn load(&self, entry: &Entry) -> Result<View, String> {
        self.loads.set(self.loads.get() + 1);
        if let Some(why) = &self.broken {
            return Err(why.clone());
        }
        Ok(View {
            name: entry.name.clone(),
            coordinator_lock: lock_of(&entry.name),
            round_lock: PathBuf::new(),
            board_db: PathBuf::new(),
            board: entry.name.clone(),
            schedule: Arc::clone(&self.schedule),
        })
    }

    fn digest(&self, entry: &Entry) -> Option<String> {
        entry.manifest.as_ref().and(self.digest.clone())
    }

    fn passed(&self, _: &Entry) -> Option<String> {
        self.passed.clone()
    }

    fn quiet(&self, _: &View) -> Option<String> {
        self.blocker.clone()
    }

    fn code(&self) -> Option<String> {
        self.code.clone()
    }

    fn code_works(&self) -> bool {
        self.checks.set(self.checks.get() + 1);
        self.works
    }

    fn keep_awake(&mut self) -> Option<FakeProcess> {
        None
    }

    fn replace(&mut self, command: &[String]) -> io::Error {
        let handover = serde_json::from_slice(&fs::read(&self.handover).unwrap()).unwrap();
        self.replaced.push((command.to_vec(), handover));
        io::ErrorKind::PermissionDenied.into()
    }

    fn say(&self, text: &str) {
        self.said.borrow_mut().push(text.to_owned());
    }
}

fn lock_of(name: &str) -> PathBuf {
    Path::new("/locks").join(name)
}

fn item(name: &str) -> Entry {
    Entry {
        name: name.to_owned(),
        project: None,
        manifest: Some(format!("/work/{name}/autocontrol.json")),
        workdir: None,
        private: format!("/cfg/{name}"),
        python: None,
        enabled: true,
    }
}

fn disabled(name: &str) -> Entry {
    Entry {
        enabled: false,
        ..item(name)
    }
}

fn some(text: &str) -> Option<String> {
    Some(text.to_owned())
}

struct Harness {
    _folder: TempDir,
    path: PathBuf,
    console: Console<Fake>,
}

impl Harness {
    fn new(entries: &[Entry]) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("console/projects.json");
        registry::save(&path, entries).unwrap();
        let spec = ScheduleSpec {
            times: vec!["04:30".to_owned()],
            ..ScheduleSpec::default()
        };
        let fake = Fake {
            now: 0.0,
            spawned: Vec::new(),
            busy: HashSet::new(),
            unusable: HashSet::new(),
            schedule: Arc::new(Schedule::new(spec).unwrap()),
            broken: None,
            loads: Cell::new(0),
            digest: None,
            passed: None,
            blocker: None,
            code: None,
            works: true,
            checks: Cell::new(0),
            handover: path.with_file_name("handover.json"),
            replaced: Vec::new(),
            earlier: None,
            said: RefCell::new(Vec::new()),
        };
        let console = Console::on(fake, &path, Path::new(PROGRAM));
        Self {
            _folder: folder,
            path,
            console,
        }
    }

    fn step(&mut self, seconds: f64) {
        self.console.system.now += seconds;
        let now = self.console.system.now;
        self.console.reload(now, false);
        self.console.refresh(now);
        self.console.tend(now);
    }

    fn step_helpers(&mut self, seconds: f64) {
        self.console.system.now += seconds;
        self.console.tend_helpers(self.console.system.now);
    }

    fn started(&self) -> usize {
        self.console.system.spawned.len()
    }

    fn child(&self, index: usize) -> std::cell::RefMut<'_, Child> {
        self.console.system.spawned[index].child.borrow_mut()
    }

    fn end(&self, index: usize, code: i32) {
        self.child(index).code = Some(code);
    }

    fn end_last(&self, code: i32) {
        self.end(self.started() - 1, code);
    }

    fn signals(&self, index: usize) -> Vec<i32> {
        self.child(index).signals.clone()
    }

    /// The start reason of a scheduler and how it begins.
    fn how(&self, index: usize) -> (String, String) {
        let child = self.child(index);
        assert_eq!(child.command[..3], [PROGRAM, "serve", "--reason"]);
        (
            child.command[3].clone(),
            child.command.last().unwrap().clone(),
        )
    }

    fn slot(&mut self, name: &str) -> &mut Slot<FakeProcess> {
        self.console
            .slots
            .iter_mut()
            .find(|slot| slot.entry.name == name)
            .unwrap()
    }

    fn state(&mut self, name: &str) -> State {
        self.slot(name).kept.state
    }

    fn pending(&mut self, name: &str) -> String {
        self.slot(name).pending.clone().unwrap_or_default()
    }

    fn helper(&self, name: &str) -> &Helper<FakeProcess> {
        self.console
            .helpers
            .iter()
            .find(|helper| helper.name == name)
            .unwrap()
    }

    fn set_board(&self, changes: Changes) {
        let path = board::path_for(self.path.parent().unwrap());
        board::setup(&path, changes, 0.0).unwrap();
    }
}

fn how(reason: &str, start: &str) -> (String, String) {
    (reason.to_owned(), start.to_owned())
}

#[test]
fn every_enabled_project_gets_one_scheduler_that_reads_first() {
    let mut harness = Harness::new(&[item("alpha"), disabled("beta")]);
    harness.step(0.0);
    assert_eq!(harness.started(), 1);
    assert_eq!(
        harness.child(0).command,
        [
            PROGRAM,
            "serve",
            "--reason",
            "boot",
            "--manifest",
            "/work/alpha/autocontrol.json",
            "--private",
            "/cfg/alpha",
            "--observe-first"
        ]
    );
    assert_eq!(harness.child(0).time_zone.as_deref(), Some("Asia/Shanghai"));
    assert_eq!(harness.state("beta"), State::Disabled);
    harness.step(60.0);
    assert_eq!(harness.started(), 1); // a running scheduler is left alone
}

#[test]
fn a_scheduler_that_exits_is_restarted_after_a_growing_pause() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.step(0.0);
    harness.end_last(1);
    harness.step(1.0);
    assert_eq!(harness.state("alpha"), State::Restarting);
    harness.step(FIRST_RETRY - 2.0);
    assert_eq!(harness.started(), 1);
    harness.step(2.0);
    assert_eq!(harness.started(), 2);
    assert_eq!(harness.how(1), how("crash", "--observe-first"));
    harness.end_last(1);
    harness.step(1.0);
    harness.step(FIRST_RETRY);
    assert_eq!(harness.started(), 2); // the second pause is twice as long
    harness.step(FIRST_RETRY);
    assert_eq!(harness.started(), 3);
    harness.step(HEALTHY); // a long healthy run ...
    harness.end_last(9);
    harness.step(1.0);
    harness.step(FIRST_RETRY);
    assert_eq!(harness.started(), 4); // ... starts the back-off afresh
    assert_eq!(harness.slot("alpha").kept.restarts, 3);
}

#[test]
fn the_pause_is_limited() {
    let pauses = [0, 1, 2, 5, 6, 1000].map(retry_after);
    assert_eq!(pauses, [30.0, 30.0, 60.0, 480.0, 600.0, 600.0]);
}

#[test]
fn a_clean_stop_from_outside_is_no_failure() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.step(0.0);
    harness.end_last(0);
    harness.step(1.0);
    assert_eq!(harness.state("alpha"), State::Restarting);
    assert_eq!(harness.slot("alpha").kept.restarts, 0);
    harness.step(FIRST_RETRY);
    assert_eq!(harness.how(1), how("restart", "--observe-first"));
}

#[test]
fn a_scheduler_outside_the_console_is_taken_over_when_it_ends() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.console.system.busy.insert(lock_of("alpha"));
    harness.step(0.0);
    assert_eq!(harness.started(), 0);
    assert_eq!(harness.state("alpha"), State::Elsewhere);
    harness.console.system.busy.clear();
    harness.step(ELSEWHERE_RETRY - 1.0);
    assert_eq!(harness.started(), 0);
    harness.step(1.0);
    assert_eq!(harness.started(), 1);
}

#[test]
fn one_unusable_lock_leaves_the_other_projects_running() {
    let mut harness = Harness::new(&[item("alpha"), item("beta")]);
    harness.console.system.unusable.insert(lock_of("alpha"));
    harness.step(0.0);
    assert_eq!(harness.state("alpha"), State::Invalid);
    assert_eq!(harness.state("beta"), State::Running);
    harness.console.system.unusable.clear();
    harness.step(INVALID_RETRY);
    assert_eq!(harness.state("alpha"), State::Running);
    assert_eq!(harness.slot("alpha").kept.problem, None);
}

#[test]
fn list_changes_stop_schedulers_after_their_round() {
    let mut harness = Harness::new(&[item("alpha"), item("beta"), item("gamma")]);
    harness.step(0.0);
    let moved = Entry {
        workdir: some("/work/alpha"),
        ..item("alpha")
    };
    registry::save(&harness.path, &[moved, disabled("beta")]).unwrap();
    harness.console.reload(1.0, true);
    harness.step(1.0);
    for index in 0..3 {
        assert_eq!(harness.signals(index), [libc::SIGTERM]);
    }
    assert_eq!(harness.started(), 3); // nothing starts while the old ones finish their round
    for index in 0..3 {
        harness.end(index, 0);
    }
    harness.step(1.0);
    assert_eq!(harness.started(), 4);
    assert!(harness.child(3).command.contains(&"--workdir".to_owned()));
    assert_eq!(harness.how(3), how("settings", "--observe-first"));
    assert_eq!(harness.console.slots.len(), 2);
    assert_eq!(harness.state("beta"), State::Disabled);
    assert_eq!(harness.slot("alpha").kept.restarts, 0);
}

#[test]
fn a_broken_list_keeps_what_runs() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.step(0.0);
    fs::write(&harness.path, "{").unwrap();
    harness.console.reload(1.0, true);
    harness.step(1.0);
    assert_eq!(harness.state("alpha"), State::Running);
    assert!(harness.console.status()["registry_error"].is_string());
}

#[test]
fn a_project_that_cannot_load_waits_and_is_retried() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.console.system.broken = some("bad manifest");
    harness.step(0.0);
    assert_eq!(harness.state("alpha"), State::Invalid);
    assert_eq!(
        harness.slot("alpha").kept.problem.as_deref(),
        Some("bad manifest")
    );
    harness.step(INVALID_RETRY);
    assert_eq!(harness.console.system.loads.get(), 2);
    assert_eq!(harness.started(), 0);
}

#[test]
fn shutdown_never_cuts_a_round_short() {
    let mut harness = Harness::new(&[item("alpha"), item("beta")]);
    harness.step(0.0);
    harness.child(0).idle = true;
    let before = harness.console.system.now;
    harness.console.shutdown();
    assert_eq!(harness.signals(0), [libc::SIGTERM]);
    assert_eq!(harness.signals(1), [libc::SIGTERM]);
    assert_eq!(harness.state("alpha"), State::Stopped);
    assert_eq!(harness.state("beta"), State::Stopping); // finishes its round, then exits
    assert!(harness.console.system.now - before <= QUIT_GRACE + 1.0);
}

#[test]
fn run_keeps_a_private_status_and_lock() {
    let mut harness = Harness::new(&[item("alpha")]);
    let mut rounds = 0;
    harness
        .console
        .run(|time| {
            rounds += u32::from(time.is_zero());
            rounds > 1
        })
        .unwrap();
    let path = harness.console.status_path();
    let status: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(status["projects"]["alpha"]["state"], "stopping");
    assert_eq!(status["projects"]["alpha"]["enabled"], true);
    assert_eq!(status["projects"]["alpha"]["pid"], 1000);
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // A second console does not start.
    let _held = locks::acquire(&harness.path.with_file_name("console.lock")).unwrap();
    assert!(matches!(
        harness.console.run(|_| true),
        Err(LockError::AlreadyRunning(_))
    ));
}

#[test]
fn an_admitted_manifest_change_loads_between_rounds() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.console.system.digest = some("one");
    harness.console.system.passed = some("one");
    harness.console.system.blocker = some("正在跑一轮");
    harness.step(0.0);
    assert_eq!(harness.slot("alpha").digest, some("one"));
    harness.console.system.digest = some("two"); // not admitted: the old manifest keeps running
    harness.step(RELOAD);
    assert!(harness.signals(0).is_empty());
    assert!(harness.pending("alpha").contains("autocontrol check"));
    harness.console.system.passed = some("two"); // admitted, but a round is running
    harness.step(RELOAD);
    assert!(harness.signals(0).is_empty());
    assert!(harness.pending("alpha").contains("正在跑一轮"));
    harness.console.system.blocker = None;
    harness.step(RELOAD);
    assert_eq!(harness.signals(0), [libc::SIGTERM]);
    assert_eq!(harness.state("alpha"), State::Reloading);
    harness.end(0, 0);
    harness.step(1.0);
    assert_eq!(harness.started(), 2);
    assert_eq!(harness.how(1), how("manifest", "--observe-first"));
    let slot = harness.slot("alpha");
    assert_eq!(slot.digest, some("two"));
    assert_eq!((slot.reloads, slot.kept.restarts), (1, 0));
    harness.step(RELOAD);
    assert_eq!(harness.started(), 2); // nothing more to load
    let status = harness.console.status();
    assert_eq!(status["projects"]["alpha"]["reloads"], 1);
    assert_eq!(status["projects"]["alpha"]["pending"], Value::Null);
}

#[test]
fn a_reload_that_ends_in_an_error_backs_off_like_any_failure() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.console.system.digest = some("one");
    harness.console.system.passed = some("two");
    harness.step(0.0);
    harness.console.system.digest = some("two");
    harness.step(RELOAD);
    harness.end(0, 1);
    harness.step(1.0);
    let slot = harness.slot("alpha");
    assert_eq!((slot.kept.restarts, slot.reloads), (1, 0));
    assert_eq!(harness.started(), 1);
    harness.step(FIRST_RETRY);
    assert_eq!(harness.started(), 2);
}

#[test]
fn nothing_loads_during_a_round_or_right_around_a_wake() {
    let at = |text: &str| -> ZonedDateTime {
        text.parse::<Timestamp>()
            .unwrap()
            .to_zoned_datetime(beijing())
    };
    let now = at("2026-11-19T11:00:00+08:00");
    assert_eq!(
        restart_blocker(&now, true, &[]).as_deref(),
        Some("正在跑一轮")
    );
    let soon = restart_blocker(&now, false, &[at("2026-11-19T11:09:00+08:00")]);
    assert_eq!(soon.as_deref(), Some("11:09 的一轮离现在不到 10 分钟"));
    // A wake that has just passed may still be starting its round.
    let passed = restart_blocker(&now, false, &[at("2026-11-19T10:58:00+08:00")]);
    assert!(passed.unwrap().contains("10:58"));
    let far = [
        at("2026-11-19T11:11:00+08:00"),
        at("2026-11-19T10:30:00+08:00"),
    ];
    assert_eq!(restart_blocker(&now, false, &far), None);
}

#[test]
fn a_new_program_restarts_each_scheduler_between_rounds() {
    let adapter = Entry {
        project: some("beta"),
        manifest: None,
        ..item("beta")
    };
    let mut harness = Harness::new(&[item("alpha"), adapter]);
    harness.console.system.code = some("v1");
    harness.console.system.digest = some("one");
    harness.console.system.passed = some("one");
    harness.console.system.blocker = some("正在跑一轮");
    harness.step(0.0);
    harness.console.system.code = some("v2"); // the file may still be changing
    harness.step(RELOAD);
    assert!(harness.signals(0).is_empty() && harness.signals(1).is_empty());
    assert_eq!(harness.pending("alpha"), "");
    harness.step(CODE_SETTLE); // settled, but a round is running
    assert!(harness.signals(0).is_empty());
    assert!(harness.pending("alpha").contains("总控代码已更新"));
    assert!(harness.pending("beta").contains("正在跑一轮"));
    harness.console.system.blocker = None;
    harness.step(RELOAD);
    for index in 0..2 {
        assert_eq!(harness.signals(index), [libc::SIGTERM]);
        harness.end(index, 0);
    }
    harness.step(1.0);
    assert_eq!(harness.started(), 4);
    for name in ["alpha", "beta"] {
        let slot = harness.slot(name);
        assert_eq!(slot.code, some("v2"));
        assert_eq!((slot.reloads, slot.kept.restarts), (1, 0));
    }
    // The new schedulers take up the saved card without a login.
    assert_eq!(harness.how(2), how("code", "--resume"));
    assert_eq!(harness.how(3), how("code", "--resume"));
    assert_eq!(harness.console.system.checks.get(), 1); // asked once per program
}

#[test]
fn an_unadmitted_manifest_holds_back_a_new_program() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.console.system.code = some("v1");
    harness.console.system.digest = some("one");
    harness.console.system.passed = some("one");
    harness.step(0.0);
    harness.console.system.code = some("v2");
    harness.console.system.digest = some("two"); // a restart now would be refused
    harness.step(RELOAD);
    harness.step(CODE_SETTLE);
    assert!(harness.signals(0).is_empty());
    assert!(harness.pending("alpha").contains("autocontrol check"));
}

#[test]
fn a_new_program_that_does_not_run_is_never_loaded() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.console.system.code = some("v1");
    harness.console.system.works = false;
    harness.console.own_code = some("v1");
    harness.step(0.0);
    harness.console.system.code = some("broken");
    harness.step(RELOAD);
    harness.step(CODE_SETTLE);
    assert!(harness.signals(0).is_empty());
    assert!(harness.pending("alpha").contains("无法运行"));
    assert!(!harness.console.upgrade(harness.console.system.now));
    assert_eq!(harness.console.system.checks.get(), 1);
}

#[test]
fn the_console_runs_its_own_new_program_and_hands_over_its_schedulers() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.console.system.code = some("v1");
    harness.console.system.blocker = some("正在跑一轮");
    harness.console.own_code = some("v1"); // as run() records it
    harness.step(0.0);
    harness.console.system.code = some("v2");
    harness.step(RELOAD);
    assert!(!harness.console.upgrade(harness.console.system.now)); // may still be changing
    harness.step(CODE_SETTLE);
    harness.slot("alpha").reloading = Some(Reload::Code);
    assert!(!harness.console.upgrade(harness.console.system.now)); // never amid a stop
    harness.slot("alpha").reloading = None;
    assert!(harness.console.upgrade(harness.console.system.now));
    let (command, handover) = &harness.console.system.replaced[0];
    let registry = harness.path.to_str().unwrap();
    assert_eq!(*command, [PROGRAM, "console", "--registry", registry]);
    assert_eq!(handover["pid"], process::id());
    assert_eq!(handover["slots"]["alpha"]["pid"], 1000);
    assert_eq!(handover["slots"]["alpha"]["code"], "v1");
    assert!(!harness.console.handover_path().exists()); // it failed: nothing left behind
    // Tried again only much later.
    assert!(!harness.console.upgrade(harness.console.system.now + 1.0));
}

#[test]
fn the_new_program_takes_back_the_schedulers_this_process_started() {
    let mut harness = Harness::new(&[item("alpha"), item("beta")]);
    harness.console.system.earlier = Some(FakeProcess {
        pid: 4242,
        child: Rc::default(),
    });
    let saved = |pid: i32| {
        json!({"pid": pid, "started": 0.0, "started_at": "then", "digest": "one", "code": "old",
               "failures": 0, "restarts": 2, "reloads": 1, "last_exit": null})
    };
    let slots = json!({"alpha": saved(4242), "beta": saved(999_999), "gone": saved(4242)});
    let path = harness.console.handover_path();
    harness.console.reload(0.0, true);
    // Left by another process: ignored, and removed.
    let other = json!({"pid": process::id() + 1, "slots": slots});
    storage::replace_json(&path, &other).unwrap();
    harness.console.adopt();
    assert!(harness.slot("alpha").kept.process.is_none() && !path.exists());

    let own = json!({"pid": process::id(), "slots": slots});
    storage::replace_json(&path, &own).unwrap();
    harness.console.adopt();
    assert_eq!(harness.state("alpha"), State::Running);
    let slot = harness.slot("alpha");
    assert_eq!((slot.kept.restarts, slot.reloads), (2, 1));
    assert_eq!((&slot.code, &slot.digest), (&some("old"), &some("one")));
    assert!(harness.slot("beta").kept.process.is_none()); // not this process's child
    harness.step(0.0);
    assert_eq!(harness.started(), 1);
    assert!(harness.child(0).command.contains(&"/cfg/beta".to_owned()));
    let earlier = harness.console.system.earlier.clone().unwrap();
    earlier.child.borrow_mut().code = Some(-15);
    harness.step(1.0);
    assert_eq!(harness.state("alpha"), State::Restarting);
}

#[test]
fn the_board_runs_once_it_is_set_up() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.step_helpers(0.0);
    assert!(harness.console.helpers.is_empty()); // no dashboard.json: nothing to run
    harness.set_board(Changes::default());
    harness.step_helpers(0.0);
    let registry = harness.path.to_str().unwrap().to_owned();
    assert_eq!(
        harness.child(0).command,
        [PROGRAM, "dashboard", "--registry", registry.as_str()]
    );
    let status = harness.console.status();
    assert_eq!(status["helpers"]["dashboard"]["state"], "running");
    harness.end(0, 1);
    harness.step_helpers(1.0);
    assert_eq!(harness.helper("dashboard").kept.state, State::Restarting);
    harness.step_helpers(FIRST_RETRY);
    assert_eq!(harness.started(), 2);
    assert_eq!(harness.helper("dashboard").kept.restarts, 1);

    // Settings that cannot be read stop the board and are reported.
    fs::write(board::path_for(harness.path.parent().unwrap()), "{").unwrap();
    harness.step_helpers(1.0);
    assert_eq!(harness.signals(1), [libc::SIGTERM]);
    let error = harness.console.status()["helper_error"].to_string();
    assert!(error.contains("看板设置无效"), "{error}");
    harness.end(1, 0);
    harness.step_helpers(1.0);
    assert!(harness.console.helpers.is_empty());
}

#[test]
fn a_second_copy_waits_while_another_board_runs() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.set_board(Changes::default());
    harness.step_helpers(0.0);
    harness.end(0, HELPER_ELSEWHERE);
    harness.step_helpers(1.0);
    assert_eq!(harness.helper("dashboard").kept.state, State::Elsewhere);
    assert_eq!(harness.helper("dashboard").kept.restarts, 0);
}

#[test]
fn a_tunnel_starts_with_its_own_config_and_restarts_on_change() {
    let mut harness = Harness::new(&[item("alpha")]);
    let tunnel = |config: &str| Changes {
        tunnel: Some(Some(Tunnel {
            config: config.to_owned(),
            binary: some("/bin/cloudflared"),
            name: None,
            other: Map::new(),
        })),
        ..Changes::default()
    };
    harness.set_board(tunnel("/cfg/tunnel.yml"));
    harness.step_helpers(0.0);
    assert_eq!(
        harness.child(1).command,
        [
            "/bin/cloudflared",
            "tunnel",
            "--no-autoupdate",
            "--config",
            "/cfg/tunnel.yml",
            "run"
        ]
    );
    harness.child(1).idle = true;
    harness.set_board(tunnel("/cfg/other.yml"));
    harness.step_helpers(1.0);
    assert_eq!(harness.signals(1), [libc::SIGTERM]);
    harness.step_helpers(1.0);
    assert_eq!(harness.child(2).command[4], "/cfg/other.yml");
    assert!(harness.signals(0).is_empty()); // the board itself is left alone
}

#[test]
fn shutdown_stops_the_helpers() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.set_board(Changes::default());
    harness.step_helpers(0.0);
    harness.console.shutdown(); // it does not listen
    assert_eq!(harness.signals(0), [libc::SIGTERM, libc::SIGKILL]);
    harness.child(0).idle = true;
    harness.console.shutdown();
    assert_eq!(harness.helper("dashboard").kept.state, State::Stopped);
}

#[test]
fn a_long_log_is_moved_aside() {
    let folder = tempfile::tempdir().unwrap();
    let log = folder.path().join("logs/alpha.log");
    drop(open_log(folder.path(), "alpha").unwrap());
    let mode = fs::metadata(&log).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    File::options()
        .write(true)
        .open(&log)
        .unwrap()
        .set_len(LOG_LIMIT + 1)
        .unwrap();
    drop(open_log(folder.path(), "alpha").unwrap());
    assert_eq!(fs::metadata(&log).unwrap().len(), 0);
    assert!(folder.path().join("logs/alpha.log.1").exists());
}

#[test]
fn every_reason_parses_back() {
    for reason in Reason::ALL {
        assert_eq!(Reason::parse(reason.as_str()), Some(reason));
    }
    assert_eq!(Reason::parse("other"), None);
}

#[test]
fn crash_logs_truncate_runtime_seconds_like_python() {
    let mut harness = Harness::new(&[item("alpha")]);
    harness.set_board(Changes::default());
    harness.step(0.0);
    harness.step_helpers(0.0);
    harness.end(0, 1);
    harness.end(1, 1);
    // 12.9 s must be logged as "运行 12 秒" (truncated), not rounded to 13.
    harness.step(12.9);
    harness.step_helpers(0.0);
    let said = harness.console.system.said.borrow();
    assert!(
        said.iter()
            .any(|line| line.contains("alpha：调度异常退出（退出码 1，运行 12 秒），30 秒后重启")),
        "{said:#?}"
    );
    assert!(
        said.iter()
            .any(|line| line.contains("看板：异常退出（退出码 1，运行 12 秒），30 秒后重启")),
        "{said:#?}"
    );
}
