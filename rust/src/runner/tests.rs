use std::cell::{Cell, RefCell};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use jiff::SignedDuration;
use tempfile::TempDir;

use super::*;
use crate::board::projection::PhaseFacts;
use crate::lark::publisher::Options as CardOptions;
use crate::lark::store::{BoardStore, Changes};
use crate::projects::manifest::{ManifestProject, demo};
use crate::projects::{OnEvent, OnReport, Options, RoundAborted, UnknownPhase};
use crate::schedule::beijing;

const DAY: &str = "2026-11-17";

fn on(text: &str) -> ZonedDateTime {
    format!("{text}+08:00")
        .parse::<Timestamp>()
        .unwrap()
        .to_zoned_datetime(beijing())
}

/// A time of the test day.
fn at(text: &str) -> ZonedDateTime {
    on(&format!("{DAY}T{text}:00"))
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The example project with its worker, in a folder of its own.
fn open(change: impl FnOnce(&mut Value)) -> (TempDir, ManifestProject) {
    let folder = tempfile::tempdir().unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let target = folder.path().join("demo");
    fs::create_dir(&target).unwrap();
    for file in [
        "sdk/python/autocontrol_worker.py",
        "examples/demo_worker/worker.py",
    ] {
        let name = Path::new(file).file_name().unwrap();
        fs::copy(root.join(file), target.join(name)).unwrap();
    }
    let private = folder.path().join("private");
    DirBuilder::new().mode(0o700).create(&private).unwrap();
    let mut data = demo();
    data["private"] = json!(private.to_str().unwrap());
    change(&mut data);
    let manifest = target.join("autocontrol.json");
    fs::write(&manifest, data.to_string()).unwrap();
    let project = ManifestProject::open(&manifest, &Options::default()).unwrap();
    (folder, project)
}

/// `shop` keeps its own times.
fn slotted(data: &mut Value) {
    data["schedule"]["phases"] = json!({"shop": {"times": ["07:00", "15:00"]}});
}

fn three_phases(data: &mut Value) {
    data["phases"] = json!(["daily", "shop", "extra"]);
}

/// How a phase of a [`Fake`] behaves; `None` when it breaks down.
type Act = Box<dyn Fn(&str, OnEvent<'_>) -> Option<Record>>;

/// The example project with a scripted worker.
struct Fake {
    inner: ManifestProject,
    _folder: TempDir,
    act: Act,
    /// The phases run on their own.
    called: RefCell<Vec<String>>,
    account: Option<PathBuf>,
    /// `Some`: a round shares one worker, which reports this many phases.
    reaches: Option<usize>,
    /// The shared worker then breaks down.
    breaks: bool,
}

impl Fake {
    fn new(
        change: impl FnOnce(&mut Value),
        act: impl Fn(&str, OnEvent<'_>) -> Option<Record> + 'static,
    ) -> Self {
        let (folder, inner) = open(change);
        Self {
            inner,
            _folder: folder,
            act: Box::new(act),
            called: RefCell::default(),
            account: None,
            reaches: None,
            breaks: false,
        }
    }

    fn metrics(&self) -> MetricsStore {
        MetricsStore::open(&self.setup().metrics_db()).unwrap()
    }
}

impl Project for Fake {
    fn setup(&self) -> &Setup {
        self.inner.setup()
    }

    fn account_lock(&self) -> Option<PathBuf> {
        self.account.clone()
    }

    fn observe(
        &self,
        _: &str,
        _: Option<Duration>,
        _: Option<&str>,
        on_event: OnEvent<'_>,
    ) -> (i32, Record) {
        let record = (self.act)("status", on_event).unwrap();
        (self.exit_code(&record), record)
    }

    fn run_phase(
        &self,
        phase: &str,
        _: &str,
        _: Option<&mut RunScope>,
        _: Option<&str>,
        on_event: OnEvent<'_>,
    ) -> Result<Record, UnknownPhase> {
        self.called.borrow_mut().push(phase.to_owned());
        (self.act)(phase, on_event).ok_or_else(|| UnknownPhase(phase.to_owned()))
    }

    fn shares_session(&self) -> bool {
        self.reaches.is_some()
    }

    fn run_round(
        &self,
        phases: &[String],
        _: &str,
        _: Option<&mut RunScope>,
        _: Option<&str>,
        on_report: OnReport<'_>,
    ) -> Result<(), RoundAborted> {
        for phase in phases.iter().take(self.reaches.unwrap()) {
            let record = (self.act)(phase, &mut |event: &Value| on_report(Report::Event(event)));
            on_report(Report::Phase(phase, record.unwrap()));
        }
        if self.breaks {
            Err(RoundAborted)
        } else {
            Ok(())
        }
    }

    fn result_facts(&self, record: &Record) -> PhaseFacts {
        self.inner.result_facts(record)
    }

    fn exit_code(&self, record: &Record) -> i32 {
        self.inner.exit_code(record)
    }
}

fn ended(phase: &str, execution: &str, code: i32) -> Record {
    fields(json!({
        "command": phase,
        "game_day": DAY,
        "execution": execution,
        "exit_code": code,
        "protocol": {"result_valid": true},
    }))
}

fn complete(phase: &str, _: OnEvent<'_>) -> Option<Record> {
    Some(ended(phase, "complete", 0))
}

struct Cards {
    round_lock: PathBuf,
    cards: RefCell<Vec<Value>>,
    local: RefCell<Vec<Value>>,
}

impl Cards {
    fn new(project: &dyn Project) -> Self {
        Self {
            round_lock: project.setup().round_lock(),
            cards: RefCell::default(),
            local: RefCell::default(),
        }
    }

    fn last(&self) -> Value {
        self.cards.borrow().last().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.cards.borrow().len()
    }
}

impl Publisher for Cards {
    fn submit(&self, snapshot: &Value) {
        self.cards.borrow_mut().push(snapshot.clone());
    }

    fn save_local(&self, snapshot: &Value) {
        self.local.borrow_mut().push(snapshot.clone());
    }

    fn flush(&self, _: Duration) {
        // The round has ended and no longer holds its lock.
        drop(locks::acquire(&self.round_lock).unwrap());
    }

    fn status(&self) -> PublisherStatus {
        PublisherStatus {
            status: "sent",
            error_code: None,
            api_code: None,
            pending: 0,
            busy: false,
        }
    }
}

fn runner<'a>(
    project: &'a dyn Project,
    cards: &'a Cards,
    metrics: Option<&'a MetricsStore>,
    now: ZonedDateTime,
) -> RoundRunner<'a> {
    RoundRunner::with_clock(project, cards, metrics, Box::new(move || now.clone()))
}

#[track_caller]
fn row<'v>(snapshot: &'v Value, list: &str, key: &str, name: &str) -> &'v Value {
    snapshot[list]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row[key] == name)
        .unwrap_or_else(|| panic!("no {name} in {list}"))
}

fn task<'v>(snapshot: &'v Value, name: &str) -> &'v Value {
    row(snapshot, "tasks", "task_id", name)
}

fn phase<'v>(snapshot: &'v Value, name: &str) -> &'v Value {
    row(snapshot, "phases", "phase", name)
}

#[test]
fn a_failed_or_broken_phase_neither_skips_nor_replays_the_others() {
    for breaks in [false, true] {
        let project = Fake::new(three_phases, move |phase, _| {
            if phase != "shop" {
                return Some(ended(phase, "complete", 0));
            }
            (!breaks).then(|| ended(phase, "failed", 1))
        });
        let cards = Cards::new(&project);
        let result = runner(&project, &cards, None, at("09:00"))
            .run_once(&Round::default())
            .unwrap();
        assert_eq!(*project.called.borrow(), ["daily", "shop", "extra"]);
        assert_eq!(
            (result.status, result.code, result.phases),
            ("finished", 1, 3)
        );
        assert_eq!(result.delivery.status, "sent");
        assert_eq!(cards.count(), 1);
        let card = cards.last();
        assert_eq!(phase(&card, "shop")["status"], "failed");
        assert_eq!(phase(&card, "extra")["status"], "complete");
        assert_eq!(card["running"], false);
    }
}

#[test]
fn the_card_is_refreshed_once_and_progress_is_saved_locally() {
    let project = Fake::new(
        |_| {},
        |phase, on_event| {
            on_event(&json!({"kind": "plan", "phase": phase, "plan": {
                "game_day": DAY,
                "full_checklist_summary": {"goals": {"signin": {"status": "complete"}}},
            }}));
            Some(ended(phase, "complete", 0))
        },
    );
    let cards = Cards::new(&project);
    let round = Round {
        observe_only: true,
        ..Round::default()
    };
    let result = runner(&project, &cards, None, at("10:00"))
        .run_once(&round)
        .unwrap();
    assert_eq!(
        (result.status, result.code, result.phases),
        ("observed", 0, 1)
    );
    assert_eq!(result.service_day, DAY);
    assert_eq!(cards.count(), 1);
    assert_eq!(task(&cards.last(), "signin")["status"], "complete");
    assert_eq!(cards.last()["running"], false);
    let local = cards.local.borrow();
    assert_eq!(task(&local[0], "signin")["status"], "not_started");
    let revisions: Vec<i64> = local
        .iter()
        .chain(cards.cards.borrow().iter())
        .map(|snapshot| snapshot["display_revision"].as_i64().unwrap())
        .collect();
    assert!(
        revisions.is_sorted_by(|one, next| one < next),
        "{revisions:?}"
    );
}

#[test]
fn a_failed_discovery_is_visible() {
    let project = Fake::new(
        |_| {},
        |phase, _| {
            let mut record = ended(phase, "failed", 1);
            record.insert("failure_stage".to_owned(), json!("connect"));
            Some(record)
        },
    );
    let cards = Cards::new(&project);
    let round = Round {
        observe_only: true,
        ..Round::default()
    };
    let result = runner(&project, &cards, None, at("10:00"))
        .run_once(&round)
        .unwrap();
    assert_eq!((result.status, result.code), ("observed", 1));
    let card = cards.last();
    assert_eq!(phase(&card, "status")["status"], "failed");
    assert_eq!(phase(&card, "status")["reason"], "connect");
}

#[test]
fn a_busy_account_is_left_alone() {
    let mut project = Fake::new(|_| {}, complete);
    let account = project.setup().private.join("account.lock");
    project.account = Some(account.clone());
    let cards = Cards::new(&project);
    let held = locks::acquire(&account).unwrap();
    let result = runner(&project, &cards, None, at("09:00"))
        .run_once(&Round::default())
        .unwrap();
    assert_eq!((result.status, result.code, result.phases), ("busy", 2, 0));
    assert!(project.called.borrow().is_empty());
    assert_eq!(cards.count(), 0);
    drop(held);

    // Taken after the probe: the first phase says so and the round stops.
    let project = Fake::new(|_| {}, |phase, _| Some(ended(phase, "busy", 2)));
    let cards = Cards::new(&project);
    let result = runner(&project, &cards, None, at("09:00"))
        .run_once(&Round::default())
        .unwrap();
    assert_eq!(*project.called.borrow(), ["daily"]);
    assert_eq!((result.status, result.code), ("finished", 2));
}

#[test]
fn a_second_round_is_refused_while_one_runs() {
    let project = Fake::new(|_| {}, complete);
    let cards = Cards::new(&project);
    let mut runner = runner(&project, &cards, None, at("09:00"));
    let _held = locks::acquire(&project.setup().round_lock()).unwrap();
    assert!(matches!(
        runner.run_once(&Round::default()),
        Err(LockError::AlreadyRunning(_))
    ));
}

#[test]
fn a_task_that_ends_after_the_reset_updates_its_own_day() {
    let project = Fake::new(|_| {}, complete);
    let cards = Cards::new(&project);
    let mut runner = runner(&project, &cards, None, at("04:50"));
    let before = "2026-11-16";
    let plan = |day: &str| {
        json!({"kind": "plan", "phase": "daily", "plan": {
            "game_day": day, "full_checklist_summary": {"goals": {}},
        }})
    };
    runner.event(&plan(before));
    runner.event(&json!({"kind": "task_started", "task_id": "signin", "game_day": before}));
    runner.event(&plan(DAY));
    runner.event(&json!({
        "kind": "task_finished", "task_id": "signin", "status": "complete", "game_day": before,
    }));
    let status = |day: &str| {
        let snapshot = runner.views[day].snapshot();
        task(&snapshot, "signin")["status"].clone()
    };
    assert_eq!(status(before), "complete");
    assert_eq!(status(DAY), "not_started");
    assert_eq!(runner.projection().day(), DAY);
}

// -- one worker for the whole round ----------------------------------------------

/// Runs a shared round of three phases; returns the result and the phases run on their own.
fn shared(
    reaches: usize,
    breaks: bool,
    phases: Option<&[&str]>,
    act: impl Fn(&str, OnEvent<'_>) -> Option<Record> + 'static,
) -> (RoundResult, Vec<String>) {
    let mut project = Fake::new(three_phases, act);
    project.reaches = Some(reaches);
    project.breaks = breaks;
    let cards = Cards::new(&project);
    let round = Round {
        phases: phases.map(owned),
        ..Round::default()
    };
    let result = runner(&project, &cards, None, at("09:00"))
        .run_once(&round)
        .unwrap();
    assert_eq!(cards.count(), 1);
    assert_eq!(cards.last()["running"], false);
    (result, project.called.into_inner())
}

#[test]
fn a_shared_worker_runs_the_whole_round() {
    let (result, called) = shared(3, false, None, complete);
    assert!(called.is_empty());
    assert_eq!((result.code, result.phases), (0, 3));
}

#[test]
fn phases_a_shared_worker_never_reached_run_on_their_own() {
    let (result, called) = shared(1, false, None, complete);
    assert_eq!(called, ["shop", "extra"]);
    assert_eq!((result.code, result.phases), (0, 3));
}

#[test]
fn the_phase_in_flight_is_never_run_again_after_a_shared_worker_broke_down() {
    let (result, called) = shared(1, true, None, complete);
    assert_eq!(called, ["extra"]);
    assert_eq!((result.code, result.phases), (1, 3));
}

#[test]
fn a_busy_account_stops_a_shared_round() {
    let (result, called) = shared(3, false, None, |phase, _| Some(ended(phase, "busy", 2)));
    assert!(called.is_empty());
    assert_eq!((result.code, result.phases), (2, 1));
}

#[test]
fn a_single_phase_never_uses_the_shared_worker() {
    let (result, called) = shared(3, false, Some(&["shop"]), complete);
    assert_eq!(called, ["shop"]);
    assert_eq!(result.phases, 1);
}

// -- which phases a wake runs ------------------------------------------------------

fn shop_ran(metrics: &MetricsStore, times: &[&str]) {
    for time in times {
        metrics
            .record_phase(&fields(json!({
                "project": "demo", "service_day": DAY, "phase": "shop", "mode": "execute",
                "exit_code": 0, "started_at": format!("{DAY}T{time}:30+08:00"),
            })))
            .unwrap();
    }
}

#[test]
fn each_wake_runs_the_phases_due_at_it() {
    let project = Fake::new(slotted, complete);
    let cards = Cards::new(&project);
    let unrun = runner(&project, &cards, None, at("09:00"));
    // The 07:00 window still lacks a run: caught up at the start and at any wake.
    assert_eq!(unrun.phases_for(&at("10:00"), None), ["daily", "shop"]);
    let noon = at("12:00");
    assert_eq!(unrun.phases_for(&noon, Some(&noon)), ["daily", "shop"]);

    let metrics = project.metrics();
    shop_ran(&metrics, &["07:00"]);
    let mut ran = runner(&project, &cards, Some(&metrics), at("09:00"));
    assert_eq!(ran.phases_for(&noon, Some(&noon)), ["daily"]);
    let slot = at("15:00");
    assert_eq!(ran.phases_for(&slot, Some(&slot)), ["shop"]);

    // A server time runs the phases that reported it.
    let wake = at("10:23");
    ran.dynamic_candidates = BTreeSet::from([wake.timestamp()]);
    for (owners, phases) in [
        (&["shop"][..], &["shop"][..]),
        (&["*"], &["daily"]),
        (&["*", "shop"], &["daily", "shop"]),
        // Nobody is known: the ordinary phases.
        (&[], &["daily"]),
    ] {
        let found: BTreeSet<String> = owned(owners).into_iter().collect();
        ran.dynamic_owners = BTreeMap::from([(wake.timestamp(), found)]);
        assert_eq!(ran.phases_for(&wake, Some(&wake)), phases, "{owners:?}");
    }
}

#[test]
fn a_phase_out_of_work_follows_its_idle_times() {
    let project = Fake::new(
        |data| {
            data["schedule"]["phases"] = json!({"shop": {
                "times": ["06:00", "08:00", "10:00", "12:00", "14:00"],
                "idle": {"reason": "insufficient_materials", "times": ["06:00", "14:00"]},
            }});
        },
        complete,
    );
    let setup = project.setup();
    let metrics = project.metrics();
    shop_ran(&metrics, &["06:00", "10:00"]);
    let cards = Cards::new(&project);
    let runner = runner(&project, &cards, Some(&metrics), at("11:00"));
    let (noon, slot) = (at("12:00"), at("14:00"));
    assert_eq!(runner.phases_for(&noon, Some(&noon)), ["daily", "shop"]);

    let mut view = setup.new_projection(&at("11:00"), false);
    view.apply_event(&json!({"kind": "plan", "plan": {"goals": {
        "weekly_pack": {"status": "blocked", "reason": "insufficient_materials"},
    }}}));
    save(setup, &view.snapshot());
    assert_eq!(runner.phases_for(&noon, Some(&noon)), ["daily"]);
    assert_eq!(runner.phases_for(&slot, Some(&slot)), ["shop"]);
    let (due, _) = runner
        .effective_schedule(&at("12:30"))
        .next_wake(&at("12:30"), &[])
        .unwrap();
    assert_eq!(due, slot);
}

#[test]
fn only_a_successful_run_covers_its_slot_window() {
    let code = Rc::new(Cell::new(1));
    let next = Rc::clone(&code);
    let project = Fake::new(slotted, move |phase, _| {
        let code = next.get();
        let execution = if code == 0 { "complete" } else { "failed" };
        let mut record = ended(phase, execution, code);
        record.insert(
            "started_at".to_owned(),
            json!(format!("{DAY}T15:00:05+08:00")),
        );
        Some(record)
    });
    let cards = Cards::new(&project);
    let round = Round {
        phases: Some(owned(&["shop"])),
        ..Round::default()
    };
    let mut runner = runner(&project, &cards, None, at("15:01"));
    runner.run_once(&round).unwrap();
    assert_eq!(cards.last().get("slot_runs"), None);
    assert_eq!(cards.last()["slot_fails"], json!({"shop": [1]}));
    code.set(0);
    runner.run_once(&round).unwrap();
    assert_eq!(cards.last()["slot_runs"], json!({"shop": [1]}));
}

#[test]
fn a_slot_time_that_passed_during_a_round_is_missed() {
    let project = Fake::new(slotted, complete);
    let cards = Cards::new(&project);
    let metrics = project.metrics();
    shop_ran(&metrics, &["07:00"]);
    let runner = runner(&project, &cards, Some(&metrics), at("09:00"));
    let missed = |since: &str, now: &str| runner.missed_slots(&at(since), &at(now));
    assert_eq!(missed("13:15", "15:14"), ["shop"]);
    assert!(missed("15:20", "15:30").is_empty()); // no slot time inside the round
    assert!(missed("15:00", "15:10").is_empty()); // the round began at the slot
    shop_ran(&metrics, &["15:05"]);
    assert!(missed("13:15", "15:14").is_empty());
}

#[test]
fn a_server_time_that_passed_during_the_round_waits_for_its_owner() {
    let start = at("15:00").timestamp();
    let retry = start + SignedDuration::from_mins(3);
    let now = Rc::new(Cell::new(start));
    let time = Rc::clone(&now);
    let project = Fake::new(slotted, move |phase, _| {
        let zoned = || time.get().to_zoned_datetime(beijing());
        let shop = phase == "shop";
        let mut record = ended(phase, if shop { "waiting" } else { "complete" }, 0);
        record.insert("started_at".to_owned(), json!(iso(&zoned())));
        time.set(time.get() + SignedDuration::from_mins(if shop { 1 } else { 4 }));
        record.insert("finished_at".to_owned(), json!(iso(&zoned())));
        if shop {
            record.insert("next_wake".to_owned(), json!([retry.as_second()]));
        }
        Some(record)
    });
    let cards = Cards::new(&project);
    let clock = Rc::clone(&now);
    let mut runner = RoundRunner::with_clock(
        &project,
        &cards,
        None,
        Box::new(move || clock.get().to_zoned_datetime(beijing())),
    );
    let round = Round {
        phases: Some(owned(&["shop", "daily"])),
        ..Round::default()
    };
    runner.run_once(&round).unwrap();
    let shop = BTreeSet::from(["shop".to_owned()]);
    assert_eq!(runner.dynamic_owners.get(&retry), Some(&shop));
    let due = retry.to_zoned_datetime(beijing());
    let ended = now.get().to_zoned_datetime(beijing());
    assert_eq!(runner.phases_for(&ended, Some(&due)), ["shop"]);
    assert_eq!(runner.take_overdue(), BTreeSet::from([retry]));
    assert!(runner.take_overdue().is_empty());
}

// -- a day drawn without a login ---------------------------------------------------

fn save(setup: &Setup, snapshot: &Value) {
    BoardStore::open(&setup.board_db(), setup.sanitizer())
        .unwrap()
        .save(
            &setup.name,
            DAY,
            "oc_test",
            &Changes {
                snapshot: Some(snapshot),
                ..Changes::default()
            },
        )
        .unwrap();
}

#[test]
fn resuming_takes_up_the_saved_day() {
    let project = Fake::new(|_| {}, complete);
    let wake = at("10:00").timestamp();
    let mut view = project.setup().new_projection(&at("09:00"), false);
    view.apply_event(&json!({"kind": "plan", "plan": {
        "goals": {}, "dynamic_candidates": [wake.as_second()],
    }}));
    view.apply_event(&json!({"kind": "task_finished", "task_id": "signin", "status": "complete"}));
    save(project.setup(), &view.snapshot());

    let cards = Cards::new(&project);
    let mut runner = runner(&project, &cards, None, at("09:10"));
    assert!(runner.draw_day(&at("09:10")).unwrap());
    assert_eq!(runner.dynamic_candidates, BTreeSet::from([wake]));
    assert_eq!(runner.candidates(), [json!(wake.as_second() as f64)]);
    let card = cards.last();
    assert_eq!(card["discovered"], true);
    assert_eq!(task(&card, "signin")["status"], "complete");
    assert!(project.called.borrow().is_empty());
}

#[test]
fn a_new_day_is_drawn_as_planned_unless_a_round_runs() {
    let project = Fake::new(|_| {}, complete);
    let cards = Cards::new(&project);
    let mut runner = runner(&project, &cards, None, at("09:00"));
    let reset = on("2026-11-18T05:00:05");
    assert!(runner.draw_day(&reset).unwrap());
    let card = cards.last();
    assert_eq!(card["service_day"], "2026-11-18");
    for row in card["tasks"].as_array().unwrap() {
        assert_eq!(row["status"], "not_started", "{row}");
    }
    let _held = locks::acquire(&project.setup().round_lock()).unwrap();
    assert!(!runner.draw_day(&reset).unwrap());
    assert_eq!(cards.count(), 1);
}

// -- the real worker, publisher and metrics ------------------------------------------

#[test]
fn a_round_of_the_example_worker_is_saved_and_measured() {
    let (_folder, project) = open(|_| {});
    let setup = project.setup();
    let metrics = MetricsStore::open(&setup.metrics_db()).unwrap();
    let publisher = CardPublisher::start(
        CardOptions::new(&setup.private),
        setup.card_drawer(),
        setup.sanitizer(),
    )
    .unwrap();
    let mut runner = RoundRunner::new(&project, &publisher, Some(&metrics));
    let result = runner.run_once(&Round::default()).unwrap();
    assert_eq!(
        (result.status, result.code, result.phases),
        ("finished", 0, 2)
    );
    let day = result.service_day.as_str();
    let saved = BoardStore::latest_snapshot(&setup.board_db(), "demo", day).unwrap();
    assert_eq!(saved["running"], false);
    assert_eq!(task(&saved, "signin")["status"], "complete");
    let energy = task(&saved, "energy");
    assert_eq!(
        (&energy["status"], &energy["current"], &energy["total"]),
        (&json!("waiting"), &json!(1), &json!(3))
    );
    assert_eq!(
        task(&saved, "weekly_pack")["reason"],
        "insufficient_currency"
    );
    let starts = metrics
        .successful_starts("demo", day, &["daily", "shop"])
        .unwrap();
    assert_eq!(starts.len(), 2);
    assert!(publisher.close(Duration::from_secs(10)));
}

#[test]
fn only_fixed_codes_reach_the_metrics() {
    for (value, kept) in [
        (json!("already_running"), true),
        (json!("Free text"), false),
        (json!("code1"), false),
        (json!("___"), false),
        (json!("a".repeat(49)), false),
        (json!(3), false),
    ] {
        assert_eq!(code_word(Some(&value)).is_some(), kept, "{value}");
    }
}

#[test]
fn missing_empty_or_unparseable_started_at_falls_back_to_clock_for_slot_marking() {
    for started_at in [
        None,
        Some(json!(null)),
        Some(json!("")),
        Some(json!("not-a-time")),
        Some(json!(0)),
    ] {
        let started_at_clone = started_at.clone();
        let project = Fake::new(slotted, move |phase, _| {
            let mut record = ended(phase, "complete", 0);
            if let Some(value) = &started_at_clone {
                record.insert("started_at".to_owned(), value.clone());
            }
            Some(record)
        });
        let cards = Cards::new(&project);
        let round = Round {
            phases: Some(owned(&["shop"])),
            ..Round::default()
        };
        runner(&project, &cards, None, at("15:05"))
            .run_once(&round)
            .unwrap();
        assert_eq!(
            cards.last()["slot_runs"],
            json!({"shop": [1]}),
            "started_at={started_at:?}"
        );
    }
}

#[test]
fn failed_observe_distinguishes_null_failure_stage_from_missing_key() {
    // Key absent: defaults to "connect".
    let absent = Fake::new(|_| {}, |phase, _| Some(ended(phase, "failed", 1)));
    let cards = Cards::new(&absent);
    let observe = Round {
        observe_only: true,
        ..Round::default()
    };
    runner(&absent, &cards, None, at("10:00"))
        .run_once(&observe)
        .unwrap();
    assert_eq!(phase(&cards.last(), "status")["reason"], "connect");

    // Explicit null: keeps None so projection applies default "failure".
    let explicit_null = Fake::new(
        |_| {},
        |phase, _| {
            let mut record = ended(phase, "failed", 1);
            record.insert("failure_stage".to_owned(), json!(null));
            Some(record)
        },
    );
    let cards = Cards::new(&explicit_null);
    runner(&explicit_null, &cards, None, at("10:00"))
        .run_once(&observe)
        .unwrap();
    assert_eq!(phase(&cards.last(), "status")["reason"], "failure");
}

#[test]
fn real_publisher_updates_feishu_once_per_round_while_keeping_local_board_live() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Instant;

    use crate::lark::client::{Body, FeishuClient, Method, Request};

    #[derive(Default)]
    struct Counts {
        sent: usize,
        updated: usize,
        uploads: usize,
    }

    let counts = Arc::new(Mutex::new(Counts::default()));
    let mid_round_seen = Arc::new(Mutex::new(Vec::<(bool, usize, usize)>::new()));
    let round_num = Rc::new(Cell::new(0_u32));
    let db_path: Arc<Mutex<PathBuf>> = Arc::new(Mutex::new(PathBuf::new()));

    let counts_for_phase = Arc::clone(&counts);
    let seen_for_phase = Arc::clone(&mid_round_seen);
    let round_for_phase = Rc::clone(&round_num);
    let db_for_phase = Arc::clone(&db_path);

    let project = Fake::new(
        |_| {},
        move |phase, on_event| {
            if phase == "daily" {
                on_event(&json!({"kind": "task_started", "phase": phase, "task_id": "energy"}));
                on_event(&json!({
                    "kind": "task_progress",
                    "phase": phase,
                    "task_id": "energy",
                    "current": 1,
                    "total": 3,
                    "unit": "次",
                }));
                on_event(&json!({
                    "kind": "task_finished",
                    "phase": phase,
                    "task_id": "energy",
                    "status": "waiting",
                    "current": 1,
                    "total": 3,
                    "unit": "次",
                }));
            } else if phase == "shop" {
                on_event(
                    &json!({"kind": "task_started", "phase": phase, "task_id": "weekly_pack"}),
                );
                let db = db_for_phase.lock().unwrap().clone();
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut saw_running = false;
                while Instant::now() < deadline {
                    if let Some(saved) = BoardStore::latest_snapshot(&db, "demo", DAY) {
                        if saved["running"] == true {
                            saw_running = true;
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                let snap = counts_for_phase.lock().unwrap();
                seen_for_phase
                    .lock()
                    .unwrap()
                    .push((saw_running, snap.sent, snap.updated));
                let status = if round_for_phase.get() == 2 {
                    "complete"
                } else {
                    "incomplete"
                };
                on_event(&json!({
                    "kind": "task_finished",
                    "phase": phase,
                    "task_id": "weekly_pack",
                    "status": status,
                }));
            }
            Some(ended(phase, "partial", 0))
        },
    );

    let setup = project.setup();
    *db_path.lock().unwrap() = setup.board_db();
    let config = setup.private.join("lark_app.json");
    fs::write(
        &config,
        json!({"app_id": "cli_test", "app_secret": "test_only_secret", "chat_id": "oc_test"})
            .to_string(),
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();

    let counts_for_feishu = Arc::clone(&counts);
    let options = CardOptions {
        min_interval: Duration::ZERO,
        client_factory: Box::new(move |config| {
            let counts = Arc::clone(&counts_for_feishu);
            FeishuClient::with_transport(
                config,
                Box::new(move |request: &Request<'_>| {
                    if request.url.contains("/auth/") {
                        return Ok(
                            json!({"code": 0, "tenant_access_token": "t-1", "expire": 7200}),
                        );
                    }
                    let mut counts = counts.lock().unwrap();
                    match (request.method, &request.body) {
                        (Method::Post, Body::Json(_)) => {
                            counts.sent += 1;
                            Ok(json!({"code": 0, "data": {"message_id": "om_test"}}))
                        }
                        (Method::Patch, Body::Json(_)) => {
                            counts.updated += 1;
                            Ok(json!({"code": 0, "data": {"message_id": "om_test"}}))
                        }
                        (Method::Post, Body::Bytes(_)) => {
                            counts.uploads += 1;
                            Ok(json!({"code": 0, "data": {"image_key": "img_spinner"}}))
                        }
                        _ => Ok(json!({"code": 0, "data": {"items": [], "has_more": false}})),
                    }
                }),
                Box::new(Instant::now),
            )
        }),
        ..CardOptions::new(&setup.private)
    };
    let publisher = CardPublisher::start(options, setup.card_drawer(), setup.sanitizer()).unwrap();

    round_num.set(1);
    let first = RoundRunner::with_clock(&project, &publisher, None, Box::new(|| at("09:00")))
        .run_once(&Round {
            now: Some(at("09:00")),
            ..Round::default()
        })
        .unwrap();
    assert_eq!(first.delivery.status, "sent");
    {
        let counts = counts.lock().unwrap();
        assert_eq!((counts.sent, counts.updated), (1, 0));
    }
    assert_eq!(
        BoardStore::latest_snapshot(&setup.board_db(), "demo", DAY).unwrap()["running"],
        false
    );

    round_num.set(2);
    let second = RoundRunner::with_clock(&project, &publisher, None, Box::new(|| at("13:15")))
        .run_once(&Round {
            now: Some(at("13:15")),
            ..Round::default()
        })
        .unwrap();
    assert_eq!(second.delivery.status, "sent");
    {
        let counts = counts.lock().unwrap();
        assert_eq!((counts.sent, counts.updated, counts.uploads), (1, 1, 0));
    }
    assert_eq!(
        *mid_round_seen.lock().unwrap(),
        vec![(true, 0, 0), (true, 1, 0)]
    );
    assert!(publisher.close(Duration::from_secs(10)));
}

#[test]
fn broken_local_save_and_failed_delivery_never_block_execution() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use crate::lark::client::{DeliveryError, FeishuClient};

    let project = Fake::new(three_phases, complete);
    let setup = project.setup();
    let config = setup.private.join("lark_app.json");
    fs::write(
        &config,
        json!({"app_id": "cli_test", "app_secret": "test_only_secret", "chat_id": "oc_test"})
            .to_string(),
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    // Putting a directory where daily_board.sqlite3 belongs forces local save & store open to fail.
    fs::create_dir(setup.board_db()).unwrap();

    let options = CardOptions {
        min_interval: Duration::ZERO,
        client_factory: Box::new(|config| {
            FeishuClient::with_transport(
                config,
                Box::new(|_| Err(DeliveryError::new("network_error"))),
                Box::new(Instant::now),
            )
        }),
        ..CardOptions::new(&setup.private)
    };
    let publisher = CardPublisher::start(options, setup.card_drawer(), setup.sanitizer()).unwrap();
    let mut runner = RoundRunner::with_clock(&project, &publisher, None, Box::new(|| at("09:00")));
    let result = runner.run_once(&Round::default()).unwrap();
    assert_eq!(*project.called.borrow(), ["daily", "shop", "extra"]);
    assert_eq!(
        (result.status, result.code, result.phases),
        ("finished", 0, 3)
    );
    assert_eq!(result.delivery.status, "failed");
    assert!(publisher.close(Duration::from_secs(10)));
}
