//! In-memory, allowlisted projection of one service day's checklist.
//! Port of `autocontrol/board/projection.py`.
//!
//! The projection aggregates worker progress events and phase results into a display snapshot.
//! It has no game, network or file access. A saved snapshot may restore what a person sees, but
//! it never decides what the worker executes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem;

use jiff::{Timestamp, ZonedDateTime};
use serde_json::{Map, Value, json};

use super::catalog::{
    Catalog, Counts, Demand, ERROR_CODE_UNITS, Status, TaskKind, TaskSpec, default_reason,
    idle_phases,
};
use crate::protocol::valid_day;
use crate::schedule::{SAME_TIME, Schedule};

const EVENT_KINDS: &[&str] = &[
    "plan",
    "task_started",
    "task_progress",
    "task_finished",
    "task_failed",
    "phase_started",
    "phase_finished",
    "phase_failed",
];
const RETAINED: &str = "completed_observation_retained";
const HARVESTED: &str = "round_harvested";
/// Owner of the times the ordinary phases report.
const ORDINARY: &str = "*";

const OPEN: &str = "open";
const CLOSED: &str = "closed";
const UNKNOWN: &str = "unknown";
const AVAILABILITY: &[&str] = &[OPEN, CLOSED, UNKNOWN];
/// How a task got done today, when that is worth a note on the card.
const DONE_HOW: &[&str] = &["retry", "confirm", "manual"];
const TROUBLE: &[&str] = &["failed", "unknown"];

const MAX_STREAK: u64 = 100_000;
const MAX_GENERATION: usize = 64;

/// Slotted phases and the moments they ran.
type Marks = BTreeMap<String, BTreeSet<ZonedDateTime>>;
/// Server-reported times and who reported them.
type Owners = BTreeMap<Timestamp, BTreeSet<String>>;

/// A finished phase's facts, as translated by the project.
#[derive(Debug, Clone, Default)]
pub struct PhaseFacts {
    pub phase: String,
    pub game_day: Option<String>,
    /// The state of the day's goals as the phase last read them.
    pub goals: Map<String, Value>,
    /// What the phase's own jobs reported, in order.
    pub updates: Vec<(String, Map<String, Value>)>,
    /// The raw state of the phase.
    pub execution: Option<String>,
    pub reason: Option<String>,
    pub finished_at: Option<Value>,
    /// Future times the worker wants to be woken at.
    pub dynamic_candidates: Vec<Value>,
}

/// Where a task's facts come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// A saved display.
    Saved,
    /// A read of the whole day, not the task's own report.
    Plan,
    /// The task's own report while it may still run.
    Progress,
    /// The task's own final report.
    Final,
}

/// What the board shows of one task.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    status: Status,
    availability: &'static str,
    counts: Counts,
    reason: Option<String>,
    current: Option<u64>,
    total: Option<u64>,
    unit: Option<String>,
    next_run_at: Option<String>,
    done_at: Option<String>,
    done_how: Option<&'static str>,
    trouble: Option<&'static str>,
}

impl Row {
    fn new() -> Self {
        Self {
            status: Status::NotStarted,
            availability: UNKNOWN,
            counts: Counts::new(),
            reason: None,
            current: None,
            total: None,
            unit: None,
            next_run_at: None,
            done_at: None,
            done_how: None,
            trouble: None,
        }
    }

    fn set(&mut self, status: Status, reason: &str) {
        self.status = status;
        self.reason = Some(reason.to_owned());
    }

    fn to_map(&self, spec: &TaskSpec) -> Map<String, Value> {
        let mut result = Map::new();
        let mut put = |key: &str, value: Value| {
            result.insert(key.to_owned(), value);
        };
        put("task_id", json!(spec.key));
        put("title", json!(spec.title));
        put("phase", json!(spec.section));
        put("level", json!(spec.kind.as_str()));
        put("status", json!(self.status.as_str()));
        put("availability", json!(self.availability));
        put("counts", Value::Object(self.counts.clone()));
        if spec.kind == TaskKind::Step {
            put("parent_task", json!(spec.parent));
        }
        for (key, value) in [
            ("reason", self.reason.as_deref()),
            ("unit", self.unit.as_deref()),
            ("next_run_at", self.next_run_at.as_deref()),
            ("done_at", self.done_at.as_deref()),
            ("done_how", self.done_how),
            ("trouble", self.trouble),
        ] {
            if let Some(value) = value {
                put(key, json!(value));
            }
        }
        for (key, value) in [("current", self.current), ("total", self.total)] {
            if let Some(value) = value {
                put(key, json!(value));
            }
        }
        result
    }
}

#[derive(Debug, Clone)]
struct PhaseRow {
    phase: String,
    title: String,
    status: Status,
    reason: Option<String>,
}

/// What this round knows of its service day; another day starts from nothing. Tasks are
/// identified by their position in the catalog.
#[derive(Debug, Default)]
struct Board {
    rows: HashMap<usize, Row>,
    /// The rows' tasks in the order they came onto the board.
    arrived: Vec<usize>,
    phases: Vec<PhaseRow>,
    /// Tasks that reported themselves this round.
    direct: BTreeSet<usize>,
    /// Per-round tasks this round's own job finished.
    harvested: BTreeSet<usize>,
    /// Goals the phase that runs them reported blocked in this round.
    blocked: BTreeSet<usize>,
    dynamic: BTreeSet<Timestamp>,
    /// Who reported a server time in a result: a wake phase, or the ordinary phases. A plan
    /// claims no owner: a time it reports is owned through the tasks due at it.
    dynamic_by: Owners,
    /// When this round's latest phase result came in: a time an earlier phase's result reported
    /// that passed before it is overdue.
    last_result_at: Option<Timestamp>,
    /// Future times earlier rounds of the day reported: kept until they pass or a later
    /// successful result of their owner reports again, so a failed round or one that runs only
    /// some phases never drops them.
    carried: Owners,
    /// Each phase's latest plan times; a newer plan replaces only its own.
    plan_wakes: BTreeMap<Option<String>, BTreeSet<Timestamp>>,
    /// The rows as they were when the current phase started (`keep_known`).
    known: HashMap<usize, Row>,
    known_direct: BTreeSet<usize>,
    /// Rows as they stood before this round started them: while a task runs, how its day stood
    /// decides what a closed window keeps.
    started_from: HashMap<usize, Row>,
}

/// Aggregates worker facts for display; never read by execution policy.
pub struct Projection<'a> {
    catalog: &'a Catalog,
    schedule: &'a Schedule,
    now: ZonedDateTime,
    day: String,
    board: Board,
    /// The newest event of each worker run.
    sequences: HashMap<String, i64>,
    discovered: bool,
    running: bool,
    observed_at: Option<String>,
    finished_at: Option<String>,
    /// The day was named by the server, not guessed from the clock.
    server_day: bool,
    round_phases: Vec<String>,
    /// When each slotted phase ran successfully today, and when a run failed (display only).
    /// Kept as times: a phase on its idle times counts them against fewer, longer windows.
    slot_runs: Marks,
    slot_fails: Marks,
    /// Window tasks the server showed as part of today (open now or later).
    opened: BTreeSet<usize>,
    manual: bool,
    /// How many rounds in a row each task was reported failed. It outlives a day: a daily task
    /// that fails every day is the case worth seeing.
    fail_streaks: HashMap<usize, u64>,
}

impl<'a> Projection<'a> {
    /// `previous` is the saved display of the same day; without one, `earlier` is that of the
    /// day before.
    pub fn new(
        catalog: &'a Catalog,
        schedule: &'a Schedule,
        now: &ZonedDateTime,
        previous: Option<&Value>,
        earlier: Option<&Value>,
    ) -> Self {
        let now = schedule.local(now);
        let mut view = Self {
            catalog,
            schedule,
            day: schedule.service_day(&now),
            now,
            board: Board::default(),
            sequences: HashMap::new(),
            discovered: false,
            running: false,
            observed_at: None,
            finished_at: None,
            server_day: false,
            round_phases: Vec::new(),
            slot_runs: Marks::new(),
            slot_fails: Marks::new(),
            opened: BTreeSet::new(),
            manual: false,
            fail_streaks: HashMap::new(),
        };
        view.clear();
        let previous = previous
            .and_then(Value::as_object)
            .filter(|saved| text(saved, "service_day") == Some(view.day.as_str()));
        let earlier = earlier
            .and_then(Value::as_object)
            .filter(|saved| text(saved, "service_day") != Some(view.day.as_str()));
        if let Some(previous) = previous {
            view.restore(previous);
        } else if let Some(earlier) = earlier {
            for source in list(earlier, "tasks").iter().filter_map(Value::as_object) {
                if text(source, "status") == Some(Status::Failed.as_str()) {
                    if let Some(id) = view.find(source) {
                        view.restore_streak(id, source);
                    }
                }
            }
        }
        view
    }

    pub fn day(&self) -> &str {
        &self.day
    }

    // -- internal state ------------------------------------------------------

    fn clear(&mut self) {
        self.board = Board::default();
        for (id, spec) in self.catalog.tasks().iter().enumerate() {
            if spec.seed {
                self.edit(id, |_, _| {});
            }
        }
    }

    /// Restore what was displayed, plus the wake times earlier rounds reported. A claim that an
    /// earlier worker is still running is never restored.
    fn restore(&mut self, previous: &Map<String, Value>) {
        let tasks = list(previous, "tasks");
        // Saved windows index the slots that applied when it was saved.
        let idle = idle_phases(self.catalog, &self.schedule.idle_reasons(), tasks);
        let then = self.schedule.with_idle(&idle);
        self.slot_runs = self.saved_marks(previous.get("slot_runs"), &then);
        self.slot_fails = self.saved_marks(previous.get("slot_fails"), &then);
        self.carry(previous);

        for source in tasks.iter().filter_map(Value::as_object) {
            let Some(id) = self.find(source) else {
                continue;
            };
            let window = self.catalog.tasks()[id].demand == Some(Demand::Window);
            if window && source.get("opened") == Some(&Value::Bool(true)) {
                self.opened.insert(id);
            }
            self.update(id, source, Origin::Saved);
            self.restore_streak(id, source);
            self.edit(id, |view, row| {
                if text(source, "reason").is_none_or(str::is_empty) {
                    // A saved row holds an already normalized status; never guess a specific
                    // reason from it.
                    row.reason = None;
                }
                if let Some(done_at) = text(source, "done_at") {
                    if let Some(stamp) = view.schedule.local_iso(done_at) {
                        row.done_at = Some(iso(&stamp));
                    }
                }
                row.done_how = word(source, "done_how", DONE_HOW).or(row.done_how);
                row.trouble = word(source, "trouble", TROUBLE).or(row.trouble);
                if row.status == Status::Running {
                    row.set(Status::ResultUnavailable, "worker_unavailable");
                }
            });
        }
        self.observed_at = self.time(previous.get("observed_at"));
    }

    fn saved_marks(&self, saved: Option<&Value>, then: &Schedule) -> Marks {
        let mut marks = Marks::new();
        for (phase, indexes) in saved.and_then(Value::as_object).into_iter().flatten() {
            let stamps = then.slot_stamps(phase, &self.day).unwrap_or_default();
            let found: BTreeSet<ZonedDateTime> = indexes
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|index| stamps.get(usize::try_from(index.as_u64()?).ok()?))
                .cloned()
                .collect();
            if !found.is_empty() {
                marks.insert(phase.clone(), found);
            }
        }
        marks
    }

    fn carry(&mut self, previous: &Map<String, Value>) {
        let owners = previous.get("dynamic_owners").and_then(Value::as_object);
        let seen = text(previous, "observed_at").and_then(|seen| self.schedule.local_iso(seen));
        let mut floor = self.now.timestamp();
        if let Some(seen) = seen {
            floor = floor.max(seen.timestamp());
        }
        for value in list(previous, "dynamic_candidates")
            .iter()
            .filter_map(Value::as_str)
        {
            let Some(stamp) = self
                .schedule
                .local_iso(value)
                .map(|stamp| stamp.timestamp())
            else {
                continue;
            };
            if stamp <= floor {
                continue; // already passed when it was saved
            }
            let mut names: BTreeSet<String> = owners
                .and_then(|owners| owners.get(value))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect();
            if names.is_empty() {
                names.insert(ORDINARY.to_owned());
            }
            self.board.carried.insert(stamp, names);
        }
    }

    fn restore_streak(&mut self, id: usize, source: &Map<String, Value>) {
        let streak = number(source.get("fail_streak"));
        if let Some(streak) = streak.filter(|streak| (1..=MAX_STREAK).contains(streak)) {
            if self.catalog.tasks()[id].kind != TaskKind::Step {
                self.fail_streaks.insert(id, streak);
            }
        }
    }

    /// The task a report names.
    fn find(&self, source: &Map<String, Value>) -> Option<usize> {
        self.resolve(text(source, "task_id")?)
    }

    fn resolve(&self, name: &str) -> Option<usize> {
        self.catalog.order(self.catalog.task_id(name)?)
    }

    fn phase_title(&self, phase: &str) -> Option<&'a str> {
        self.catalog
            .phases
            .iter()
            .find(|(key, _)| key == phase)
            .map(|(_, title)| title.as_str())
    }

    /// Change one row, bringing it onto the board first. The row is taken out meanwhile, so
    /// `change` may use the rest of the projection.
    fn edit(&mut self, id: usize, change: impl FnOnce(&mut Self, &mut Row)) {
        let mut row = self.board.rows.remove(&id).unwrap_or_else(|| {
            self.board.arrived.push(id);
            Row::new()
        });
        change(self, &mut row);
        self.board.rows.insert(id, row);
    }

    fn status(&self, id: usize) -> Option<Status> {
        self.board.rows.get(&id).map(|row| row.status)
    }

    fn time(&self, value: Option<&Value>) -> Option<String> {
        self.schedule.local_value(value?).map(|stamp| iso(&stamp))
    }

    fn observe(&mut self, stamp: Option<ZonedDateTime>) {
        if let Some(stamp) = stamp {
            self.observed_at = Some(iso(&stamp));
            if stamp > self.now {
                self.now = stamp;
            }
        }
    }

    fn observe_value(&mut self, value: Option<&Value>) {
        self.observe(value.and_then(|value| self.schedule.local_value(value)));
    }

    /// A reported time that is still to come.
    fn future(&self, value: &Value) -> Option<Timestamp> {
        self.schedule
            .local_value(value)
            .filter(|stamp| *stamp > self.now)
            .map(|stamp| stamp.timestamp())
    }

    /// The known counts of a report: its `counts`, or its own fields when it has none.
    fn counts(&self, source: &Map<String, Value>) -> Counts {
        let source = match source.get("counts") {
            Some(Value::Object(counts)) => counts,
            Some(_) => return Counts::new(),
            None => source,
        };
        self.catalog
            .count_keys
            .iter()
            .filter_map(|key| Some((key.clone(), Value::from(number(source.get(key))?))))
            .collect()
    }

    /// When a report says the task is due next. A count that names the next batch wins: a later
    /// login can observe a new one.
    fn next_run(
        &self,
        spec: &TaskSpec,
        source: &Map<String, Value>,
        counts: &Counts,
    ) -> Option<String> {
        let batch = spec
            .next_run_count
            .as_ref()
            .and_then(|key| counts.get(key))
            .filter(|count| number(Some(count)).is_some_and(|count| count > 0));
        self.time(batch.or_else(|| source.get("next_run_at")))
    }

    fn is_problem(&self, reason: Option<&str>) -> bool {
        reason.is_some_and(|reason| self.catalog.request_problems.contains(reason))
    }

    /// Done today: complete, or nothing more can happen before the next day.
    fn finished(&self, row: &Row) -> bool {
        match row.status {
            Status::Complete => true,
            Status::Incomplete | Status::Waiting | Status::Blocked => row
                .reason
                .as_ref()
                .is_some_and(|reason| self.catalog.day_done_reasons.contains(reason)),
            _ => false,
        }
    }

    /// How the day stands for a row: while it runs, as it was before it started.
    fn standing<'r>(&'r self, id: usize, row: &'r Row) -> &'r Row {
        if row.status == Status::Running {
            self.board.started_from.get(&id).unwrap_or(row)
        } else {
            row
        }
    }

    fn update(&mut self, id: usize, source: &Map<String, Value>, origin: Origin) {
        self.edit(id, |view, row| view.revise(id, row, source, origin));
    }

    fn revise(&mut self, id: usize, row: &mut Row, source: &Map<String, Value>, origin: Origin) {
        let catalog = self.catalog;
        let spec = &catalog.tasks()[id];
        let baseline = origin == Origin::Plan;
        let direct = self.board.direct.contains(&id);
        if baseline && spec.kind != TaskKind::Goal && direct {
            return;
        }
        let window = spec.demand == Some(Demand::Window);
        let available = word(source, "availability", AVAILABILITY);
        let raw = text(source, "status");
        let counts = self.counts(source);
        // What the report says by itself.
        let reported = catalog.normalize(raw, Some(&counts));

        // A window activity the server showed today and has now closed keeps the day's outcome:
        // done (or done for today) stays done, an unknown or unsupported row stays as it was,
        // otherwise today's chance passed. A task that started this round and then found the
        // window closed is judged by how it stood before it started; a start alone proves nothing.
        if window
            && self.opened.contains(&id)
            && (available == Some(CLOSED) || reported == Status::Closed)
        {
            if row.status == Status::Running {
                if let Some(before) = self.board.started_from.remove(&id) {
                    *row = before;
                }
            }
            let kept = matches!(
                row.status,
                Status::ResultUnavailable | Status::Unsupported | Status::Running
            );
            if !kept && !self.finished(row) {
                row.set(Status::Incomplete, "window_ended");
                row.availability = OPEN;
                row.next_run_at = None;
            }
            return;
        }
        if baseline && reported != Status::Complete {
            // A per-round task this round's own job already harvested stays done for the round; a
            // later re-read of its regenerated state does not reopen it. The next round decides
            // afresh.
            if self.board.harvested.contains(&id) {
                return;
            }
            // A failure observed in this round stays visible until the server shows the goal
            // complete; a later aggregate must not silently replace the concrete reason.
            if direct && (row.status == Status::Failed || self.is_problem(row.reason.as_deref())) {
                return;
            }
        }
        let bare_open = matches!(reported, Status::Incomplete | Status::NotStarted);
        // Likewise a concrete block observed in this round is more specific than a later bare
        // "incomplete" or "not started".
        if baseline
            && bare_open
            && row.status == Status::Blocked
            && (direct || self.board.blocked.contains(&id))
        {
            return;
        }
        // A later session lacking a provider snapshot is absence of evidence, not evidence that a
        // state observed earlier today was undone. A bare "unknown" (no request problem) never
        // replaces a concrete state; it may only carry a fresh due time.
        let bare_unknown = raw.is_some()
            && reported == Status::ResultUnavailable
            && !self.is_problem(catalog.reason(source, Status::ResultUnavailable));
        // Work done earlier today that this round started again is judged by how it stood before
        // it started, so such an unknown keeps the day's work done. Per-round work is left to
        // this round's own outcome.
        if bare_unknown
            && row.status == Status::Running
            && spec.demand != Some(Demand::Round)
            && !catalog.round_tasks.contains_key(&spec.key)
        {
            let started_from = &self.board.started_from;
            if started_from
                .get(&id)
                .is_some_and(|before| self.finished(before))
            {
                if let Some(before) = self.board.started_from.remove(&id) {
                    *row = before;
                }
            }
        }
        if bare_unknown
            && matches!(
                row.status,
                Status::Complete
                    | Status::Waiting
                    | Status::Blocked
                    | Status::Incomplete
                    | Status::Failed
                    | Status::Unsupported
            )
        {
            if row.status == Status::Complete {
                row.reason = Some(RETAINED.to_owned());
            } else if let Some(when) = self.next_run(spec, source, &counts) {
                row.next_run_at = Some(when);
            }
            return;
        }
        // A phase that deliberately defers a target must not erase a fact another phase already
        // observed for the same day.
        if baseline && raw == Some(Status::NotStarted.as_str()) && row.status != Status::NotStarted
        {
            return;
        }
        // A window activity done today stays done: a later read-only plan that cannot see today's
        // participation does not undo it. (A new window of the same activity later today is
        // reported as waiting.)
        if baseline && window && bare_open && self.standing(id, row).status == Status::Complete {
            return;
        }

        let state = raw.map(|raw| {
            let counts = if counts.is_empty() {
                &row.counts
            } else {
                &counts
            };
            catalog.normalize(Some(raw), Some(counts))
        });
        if state == Some(Status::Running)
            && row.status != Status::Running
            && origin != Origin::Saved
        {
            self.board.started_from.insert(id, row.clone());
        }
        if !counts.is_empty() {
            row.counts.clone_from(&counts);
        }
        let before = (row.status, row.reason.clone());
        if let Some(mut state) = state {
            let was_done = self.finished(row);
            if number(row.counts.get("unsupported")).is_some_and(|count| count > 0) {
                state = Status::Unsupported;
            }
            if state != Status::Running {
                self.board.started_from.remove(&id);
            }
            row.status = state;
            row.reason = catalog.reason(source, state).map(str::to_owned);
            if origin != Origin::Saved {
                self.track(id, row, was_done);
            }
        }
        if let Some(available) = available {
            row.availability = available;
        }
        if row.status == Status::Closed {
            row.availability = CLOSED;
        } else if window && origin != Origin::Saved && row.availability != CLOSED {
            // Only a known state shows the window is part of today; an unknown status or
            // availability is no evidence either way, and neither is a task that has only
            // started (it may find the activity closed).
            let known = !matches!(row.status, Status::ResultUnavailable | Status::Running);
            if available == Some(OPEN) || known && available != Some(UNKNOWN) {
                self.opened.insert(id);
            }
        }

        // An error code is an outcome, not persistent task progress. A new final result must not
        // inherit a code (or attach an old progress number to a newly supplied code).
        let unit = text(source, "unit");
        let is_code =
            |unit: Option<&str>| unit.is_some_and(|unit| ERROR_CODE_UNITS.contains(&unit));
        if origin == Origin::Final && (is_code(row.unit.as_deref()) || is_code(unit)) {
            (row.current, row.total, row.unit) = (None, None, None);
        }
        row.current = number(source.get("current")).or(row.current);
        row.total = number(source.get("total"))
            .or(row.total)
            .filter(|total| *total != 0);
        if let Some(unit) = unit.filter(|unit| catalog.units.contains(*unit)) {
            row.unit = Some(unit.to_owned());
        }

        if let Some(when) = self.next_run(spec, source, &counts) {
            row.next_run_at = Some(when);
        } else if raw.is_some()
            && row.status != Status::Running
            // A plan's bare read may lack the reason; only the task's own report changes the
            // state by its reason alone.
            && (row.status != before.0 || !baseline && row.reason != before.1)
        {
            // A new state brings its own time or none: the old time belonged to the old state.
            row.next_run_at = None;
        }
        if !source.contains_key("current") {
            let found = spec.progress.iter().find_map(|(current, total)| {
                let current = number(row.counts.get(current))?;
                let total = number(row.counts.get(total)).filter(|total| *total > 0)?;
                Some((current, total))
            });
            if let Some((current, total)) = found {
                row.current = Some(current);
                row.total = Some(total);
                if let Some(unit) = spec.unit.as_deref().filter(|unit| !unit.is_empty()) {
                    row.unit = Some(unit.to_owned());
                }
            }
        }
    }

    /// Mark a per-round task harvested by this round's own direct observation.
    fn harvest(&mut self, id: usize, source: &Map<String, Value>) {
        let catalog = self.catalog;
        let spec = &catalog.tasks()[id];
        let Some(extra) = catalog.round_tasks.get(&spec.key) else {
            return;
        };
        let Some(status) = self.status(id) else {
            return;
        };
        let target = match (spec.kind, &spec.parent) {
            (TaskKind::Step, Some(parent)) => catalog.order(parent).unwrap_or(id),
            _ => id,
        };
        let settled = matches!(
            status,
            Status::Incomplete | Status::Waiting | Status::Blocked
        );
        let named = ["status", "reason"]
            .into_iter()
            .filter_map(|field| text(source, field))
            .any(|word| extra.contains(word));
        if status == Status::Complete || settled && named {
            // A step reporting under its parent's job harvests the parent too.
            for done in BTreeSet::from([target, id]) {
                self.edit(done, |view, row| {
                    let was_done = view.finished(row);
                    row.set(Status::Complete, HARVESTED);
                    view.track(done, row, was_done);
                });
            }
            self.board.harvested.insert(target);
        } else {
            self.board.harvested.remove(&target);
        }
    }

    /// Take over a read of the whole day. `owner` is the section of the phase that read it after
    /// its own jobs. Goals new to the board come in board order.
    fn merge_goals(&mut self, goals: &Map<String, Value>, owner: Option<&str>) {
        let catalog = self.catalog;
        for (id, spec) in catalog.tasks().iter().enumerate() {
            let Some(Value::Object(source)) = goals.get(&spec.key) else {
                continue;
            };
            if !catalog.plan_kinds.contains(&spec.kind) {
                continue;
            }
            // The phase that runs this goal may lift its block; later sessions may lack that
            // evidence (e.g. a loaded wardrobe), so only it pins a block.
            let owned = owner.is_some() && catalog.run_section(&spec.key) == owner;
            if owned {
                self.board.blocked.remove(&id);
            }
            self.update(id, source, Origin::Plan);
            if owned && self.status(id) == Some(Status::Blocked) {
                self.board.blocked.insert(id);
            }
        }
    }

    fn set_phase(&mut self, phase: &str, status: Status, reason: Option<&str>) {
        let row = PhaseRow {
            phase: phase.to_owned(),
            title: self.phase_title(phase).unwrap_or(phase).to_owned(),
            status,
            reason: reason.map(str::to_owned),
        };
        let phases = &mut self.board.phases;
        match phases.iter_mut().find(|known| known.phase == phase) {
            Some(known) => *known = row,
            None => phases.push(row),
        }
        self.running = phases.iter().any(|row| row.status == Status::Running);
    }

    /// Remember when and how a task got done today (display only).
    fn track(&self, id: usize, row: &mut Row, was_done: bool) {
        if row.status == Status::Failed {
            row.trouble = Some("failed");
        } else if row.status == Status::ResultUnavailable
            && row.trouble != Some("failed")
            && self.is_problem(row.reason.as_deref())
        {
            row.trouble = Some("unknown");
        }
        let spec = &self.catalog.tasks()[id];
        let per_round =
            spec.demand == Some(Demand::Round) || self.catalog.round_tasks.contains_key(&spec.key);
        let done = self.finished(row);
        if done && !was_done {
            let trouble = row.trouble.take();
            // The card shows when the day's work was first done; reopening and finishing again
            // keeps that time. Per-round work shows this round's harvest.
            if per_round || row.done_at.is_none() {
                row.done_at = Some(iso(&self.now));
                row.done_how = match trouble {
                    Some("failed") => Some("retry"),
                    Some(_) => Some("confirm"),
                    None => self.manual.then_some("manual"),
                };
            }
        } else if was_done && !done && per_round {
            row.done_at = None;
            row.done_how = None;
        }
    }

    // -- slots and wakes -----------------------------------------------------

    /// A successful run of a slotted phase covers the window it started in. A failed run only
    /// marks its window for display; the window stays due.
    pub fn mark_slot(&mut self, phase: &str, when: &ZonedDateTime, failed: bool) {
        let stamp = self.schedule.local(when);
        let slotted = self
            .schedule
            .spec()
            .slots
            .iter()
            .any(|(slotted, _)| slotted == phase);
        if !slotted || self.schedule.service_day(&stamp) != self.day {
            return;
        }
        let marks = if failed {
            &mut self.slot_fails
        } else {
            &mut self.slot_runs
        };
        marks.entry(phase.to_owned()).or_default().insert(stamp);
    }

    /// The schedule in force: phases whose work is out run at their idle times.
    pub fn effective_schedule(&self) -> Schedule {
        let reasons = self.schedule.idle_reasons();
        if reasons.is_empty() {
            return self.schedule.clone();
        }
        let tasks = self.catalog.tasks();
        let rows: Vec<Value> = self
            .board
            .rows
            .iter()
            .map(|(id, row)| {
                json!({
                    "task_id": tasks[*id].key,
                    "status": row.status.as_str(),
                    "reason": row.reason,
                })
            })
            .collect();
        self.schedule
            .with_idle(&idle_phases(self.catalog, &reasons, &rows))
    }

    fn windows(&self, marks: &Marks) -> BTreeMap<String, BTreeSet<usize>> {
        let schedule = self.effective_schedule();
        marks
            .iter()
            .map(|(phase, stamps)| {
                let found: BTreeSet<usize> = stamps
                    .iter()
                    .filter_map(|stamp| schedule.slot_window(phase, stamp))
                    .collect();
                (phase.clone(), found)
            })
            .filter(|(_, found)| !found.is_empty())
            .collect()
    }

    /// Each slotted phase's windows of the day that had a successful run.
    pub fn slot_runs(&self) -> BTreeMap<String, BTreeSet<usize>> {
        self.windows(&self.slot_runs)
    }

    /// This round was started by hand (`once`), not by the schedule.
    pub fn set_manual(&mut self, manual: bool) {
        self.manual = manual;
    }

    /// The phases this round will run, in order (display only).
    pub fn set_round(&mut self, phases: &[String]) {
        self.round_phases = phases
            .iter()
            .filter(|phase| self.phase_title(phase).is_some())
            .cloned()
            .collect();
    }

    /// Future times the worker reported today: this round's, and earlier ones still due.
    pub fn dynamic_candidates(&self) -> BTreeSet<Timestamp> {
        let now = self.now.timestamp();
        let board = &self.board;
        board
            .dynamic
            .iter()
            .chain(board.carried.keys())
            .filter(|stamp| **stamp > now)
            .copied()
            .collect()
    }

    /// Who each server time belongs to, when the schedule has wake phases.
    ///
    /// A wake phase owns a time its own result reported, or one a task of its section is due at;
    /// anything else belongs to the ordinary phases (`*`). Times without any evidence are left
    /// out (the ordinary phases run).
    pub fn dynamic_owners(&self) -> Owners {
        self.owners_for(&self.dynamic_candidates())
    }

    /// Times this round's phase results reported that passed during the round.
    ///
    /// A time counts when it passed before the round's latest phase result came in: a later phase
    /// still ran when it was due. Each maps to its owners (empty when unknown). The board keeps
    /// only future times; the service runs these right after the round.
    pub fn overdue_wakes(&self) -> Owners {
        let Some(limit) = self.board.last_result_at else {
            return Owners::new();
        };
        let stamps: BTreeSet<Timestamp> = self
            .board
            .dynamic_by
            .keys()
            .filter(|stamp| **stamp <= limit)
            .copied()
            .collect();
        let mut owners = self.owners_for(&stamps);
        for stamp in stamps {
            owners.entry(stamp).or_default();
        }
        owners
    }

    fn owners_for(&self, stamps: &BTreeSet<Timestamp>) -> Owners {
        let wake = &self.schedule.spec().wake_phases;
        if wake.is_empty() {
            return Owners::new();
        }
        let catalog = self.catalog;
        let sections: HashMap<&str, &str> = catalog
            .phases
            .iter()
            .map(|(phase, _)| (catalog.phase_section(phase), phase.as_str()))
            .collect();
        let due: Vec<(Timestamp, &str)> = self
            .board
            .rows
            .iter()
            .filter_map(|(id, row)| {
                let stamp = self.schedule.local_iso(row.next_run_at.as_deref()?)?;
                let spec = &catalog.tasks()[*id];
                let owner = spec
                    .phase
                    .as_deref()
                    .filter(|phase| !phase.is_empty())
                    .or_else(|| sections.get(spec.section.as_str()).copied())
                    .filter(|phase| wake.iter().any(|known| known == phase));
                Some((stamp.timestamp(), owner.unwrap_or(ORDINARY)))
            })
            .collect();
        let mut owners = Owners::new();
        for stamp in stamps {
            let mut found = BTreeSet::new();
            for known in [&self.board.dynamic_by, &self.board.carried] {
                found.extend(known.get(stamp).into_iter().flatten().cloned());
            }
            for (when, owner) in &due {
                if when.duration_since(*stamp).abs() < SAME_TIME {
                    found.insert((*owner).to_owned());
                }
            }
            if !found.is_empty() {
                owners.insert(*stamp, found);
            }
        }
        owners
    }

    // -- inputs --------------------------------------------------------------

    /// Apply one streamed worker event (`plan`, `task_*` or `phase_*`).
    pub fn apply_event(&mut self, event: &Value) {
        let Some(event) = event.as_object() else {
            return;
        };
        let Some(kind) = word(event, "kind", EVENT_KINDS) else {
            return;
        };
        let phase = text(event, "phase").filter(|phase| self.phase_title(phase).is_some());
        let plan = event
            .get("plan")
            .and_then(Value::as_object)
            .filter(|_| kind == "plan");
        let day = plan
            .and_then(|plan| plan.get("game_day").or_else(|| plan.get("service_day")))
            .or_else(|| event.get("game_day"))
            .and_then(Value::as_str)
            .filter(|day| valid_day(day));
        if let Some(day) = day {
            if kind == "plan" && !self.server_day {
                // The first live server day supersedes the computer's guess.
                if day != self.day {
                    self.day = day.to_owned();
                    // Slot windows and openings belong to a day.
                    self.slot_runs.clear();
                    self.slot_fails.clear();
                    self.opened.clear();
                    self.clear();
                }
                self.server_day = true;
            } else if day != self.day {
                return;
            }
        }
        let generation = text(event, "generation")
            .filter(|generation| generation.chars().count() <= MAX_GENERATION);
        let sequence = event
            .get("sequence")
            .or_else(|| event.get("seq"))
            .and_then(Value::as_i64);
        if let (Some(generation), Some(sequence)) = (generation, sequence) {
            if sequence <= self.sequences.get(generation).copied().unwrap_or(-1) {
                return;
            }
            self.sequences.insert(generation.to_owned(), sequence);
        }
        self.observe_value(event.get("observed_at"));

        if kind == "plan" {
            if let Some(plan) = plan {
                self.apply_plan(phase, plan);
            }
        } else if kind.starts_with("phase_") {
            if kind == "phase_started" {
                self.board.known.clone_from(&self.board.rows);
                self.board.known_direct.clone_from(&self.board.direct);
            }
            let Some(phase) = phase else {
                return;
            };
            let state = match kind {
                "phase_started" => Status::Running,
                "phase_failed" => Status::Failed,
                _ => self.catalog.normalize(text(event, "status"), None),
            };
            self.set_phase(phase, state, self.catalog.reason(event, state));
        } else if let Some(id) = self.find(event) {
            self.apply_task(kind, id, event);
        }
    }

    fn apply_plan(&mut self, phase: Option<&str>, plan: &Map<String, Value>) {
        self.discovered = true;
        let goals = match plan.get("full_checklist_summary") {
            Some(summary) => summary.get("goals"),
            None => plan.get("goals"),
        };
        if let Some(Value::Object(goals)) = goals {
            self.merge_goals(goals, None);
        }
        if let Some(Value::Array(candidates)) = plan.get("dynamic_candidates") {
            // A phase's newer plan replaces only what its own earlier plan reported; times other
            // phases reported this round stay.
            let stamps = candidates
                .iter()
                .filter_map(|value| self.future(value))
                .collect();
            let board = &mut self.board;
            board.plan_wakes.insert(phase.map(str::to_owned), stamps);
            board.dynamic = board
                .dynamic_by
                .keys()
                .chain(board.plan_wakes.values().flatten())
                .copied()
                .collect();
        }
    }

    fn apply_task(&mut self, kind: &str, id: usize, event: &Map<String, Value>) {
        let mut source = event.clone();
        let status = match kind {
            "task_started" => {
                self.running = true;
                Some("running")
            }
            "task_failed" if !matches!(text(event, "status"), Some("uncertain" | "timeout")) => {
                Some("failed")
            }
            "task_progress" if !event.contains_key("status") => Some("running"),
            _ => None,
        };
        if let Some(status) = status {
            source.insert("status".to_owned(), Value::from(status));
        }
        let origin = if matches!(kind, "task_finished" | "task_failed") {
            Origin::Final
        } else {
            Origin::Progress
        };
        self.update(id, &source, origin);
        self.harvest(id, &source);
        if kind != "task_started" {
            self.board.direct.insert(id);
        }
    }

    /// Apply a finished phase's facts.
    pub fn apply_result(&mut self, facts: &PhaseFacts) {
        let catalog = self.catalog;
        let phase = facts.phase.as_str();
        if self.phase_title(phase).is_none()
            || facts.game_day.as_ref().is_some_and(|day| *day != self.day)
        {
            return;
        }
        self.observe_value(facts.finished_at.as_ref());
        let section = catalog.phase_section(phase);
        let section = catalog
            .sections
            .iter()
            .any(|known| known.key == section)
            .then_some(section);
        self.merge_goals(&facts.goals, section);
        for (task, source) in &facts.updates {
            let Some(id) = self.resolve(task) else {
                continue;
            };
            let origin = match text(source, "status") {
                Some(status) if status != "running" => Origin::Final,
                _ => Origin::Progress,
            };
            self.update(id, source, origin);
            self.harvest(id, source);
            self.board.direct.insert(id);
        }
        let state = catalog.normalize(facts.execution.as_deref(), None);
        let reason = matches!(state, Status::Failed | Status::ResultUnavailable)
            .then(|| {
                facts
                    .reason
                    .as_deref()
                    .filter(|reason| catalog.reasons.contains_key(*reason))
                    .or(default_reason(state))
            })
            .flatten();
        self.set_phase(phase, state, reason);

        let wakes = &self.schedule.spec().wake_phases;
        let owner = if wakes.iter().any(|wake| wake == phase) {
            phase
        } else {
            ORDINARY
        };
        if matches!(
            state,
            Status::Complete | Status::Incomplete | Status::Waiting
        ) {
            // A phase that ran reports all of its own times again.
            self.board.carried.retain(|_, owners| {
                owners.remove(owner);
                !owners.is_empty()
            });
        }
        for value in &facts.dynamic_candidates {
            if let Some(stamp) = self.future(value) {
                self.board.dynamic.insert(stamp);
                self.board
                    .dynamic_by
                    .entry(stamp)
                    .or_default()
                    .insert(owner.to_owned());
            }
        }
        self.board.last_result_at = Some(self.now.timestamp());
    }

    /// Undo the unknowns of a phase that provably sent no request.
    ///
    /// Such a phase cannot have changed anything on the server, so an unknown it produced is
    /// absence of evidence: each row it left unknown, running or marked with a request problem is
    /// shown as it was when the phase started, and the failure shows on the phase row only. New
    /// concrete facts the phase did observe are kept.
    pub fn keep_known(&mut self) {
        let known = mem::take(&mut self.board.known);
        for (id, before) in &known {
            let undo = self.board.rows.get(id).is_some_and(|row| {
                row != before
                    && (matches!(row.status, Status::ResultUnavailable | Status::Running)
                        || self.is_problem(row.reason.as_deref()))
            });
            if !undo {
                continue;
            }
            let board = &mut self.board;
            board.rows.insert(*id, before.clone());
            if before.status != Status::Running {
                board.started_from.remove(id);
            }
            if board.known_direct.contains(id) {
                board.direct.insert(*id);
            } else {
                board.direct.remove(id);
            }
        }
        self.board.known = known;
    }

    /// Close the round: anything still running ended without a result.
    pub fn finish_run(&mut self, now: &ZonedDateTime) {
        const ENDED: &str = "ended_without_result";
        for id in self.board.arrived.clone() {
            if self.status(id) == Some(Status::Running) {
                self.edit(id, |view, row| {
                    row.set(Status::ResultUnavailable, ENDED);
                    view.track(id, row, false);
                });
            }
        }
        for row in &mut self.board.phases {
            if row.status == Status::Running {
                row.status = Status::ResultUnavailable;
                row.reason = Some(ENDED.to_owned());
            }
        }
        self.board.started_from.clear();
        for id in &self.board.direct {
            let Some(row) = self.board.rows.get(id) else {
                continue;
            };
            if self.catalog.tasks()[*id].kind == TaskKind::Step {
                continue;
            }
            if row.status == Status::Failed {
                *self.fail_streaks.entry(*id).or_default() += 1;
            } else {
                self.fail_streaks.remove(id);
            }
        }
        self.running = false;
        self.observe(Some(self.schedule.local(now)));
        self.finished_at.clone_from(&self.observed_at);
    }

    // -- output --------------------------------------------------------------

    fn local_text(&self, stamp: Timestamp) -> String {
        iso(&stamp.to_zoned_datetime(self.schedule.spec().tz.clone()))
    }

    /// The display as saved, rendered and served.
    pub fn snapshot(&self) -> Value {
        let catalog = self.catalog;
        let specs = catalog.tasks();
        let board = &self.board;
        let rows = || board.arrived.iter().map(|id| (*id, &board.rows[id]));

        let tasks: Vec<Value> = rows()
            .map(|(id, row)| {
                let mut task = row.to_map(&specs[id]);
                // A worker reported this task during the current round.
                task.insert("seen".to_owned(), Value::Bool(board.direct.contains(&id)));
                if self.opened.contains(&id) {
                    task.insert("opened".to_owned(), Value::Bool(true));
                }
                if let Some(streak) = self.fail_streaks.get(&id) {
                    task.insert("fail_streak".to_owned(), json!(streak));
                }
                Value::Object(task)
            })
            .collect();
        let phases: Vec<Value> = board
            .phases
            .iter()
            .map(|row| {
                let mut phase = json!({
                    "phase": row.phase,
                    "title": row.title,
                    "status": row.status.as_str(),
                });
                if let Some(reason) = &row.reason {
                    phase["reason"] = json!(reason);
                }
                phase
            })
            .collect();

        // A section's aggregate gives way to the section's jobs once they are listed.
        let with_jobs: BTreeSet<&str> = rows()
            .filter(|(id, _)| specs[*id].kind == TaskKind::Job)
            .map(|(id, _)| specs[id].section.as_str())
            .collect();
        let replaced: BTreeSet<&str> = catalog
            .sections
            .iter()
            .filter(|section| with_jobs.contains(section.key.as_str()))
            .filter_map(|section| section.aggregate.as_deref())
            .collect();
        let counted: Vec<Status> = rows()
            .filter(|(id, row)| {
                specs[*id].kind != TaskKind::Step
                    && !replaced.contains(specs[*id].key.as_str())
                    && row.availability != CLOSED
            })
            .map(|(_, row)| row.status)
            .collect();
        let count = |state: Status| counted.iter().filter(|status| **status == state).count();
        let mut summary: Map<String, Value> = Status::ALL
            .iter()
            .map(|state| (state.as_str().to_owned(), json!(count(*state))))
            .collect();
        summary.insert("completed".to_owned(), json!(count(Status::Complete)));
        summary.insert(
            "unavailable".to_owned(),
            json!(count(Status::ResultUnavailable)),
        );
        summary.insert("total".to_owned(), json!(counted.len()));

        let wakes = self.dynamic_candidates();
        let wake_texts: Vec<String> = wakes.iter().map(|stamp| self.local_text(*stamp)).collect();
        let mut result = json!({
            "schema": 1,
            "project": catalog.project,
            "service_day": self.day,
            "timezone": self.schedule.spec().tz_name,
            "reset_at": self.schedule.spec().reset,
            "discovered": self.discovered,
            "running": self.running,
            "tasks": tasks,
            "phases": phases,
            "summary": summary,
            "dynamic_candidates": wake_texts,
            "dynamic_source": (!board.dynamic.is_empty()).then_some("server_observation"),
        });
        let reported: Vec<Value> = wakes
            .iter()
            .map(|stamp| Value::String(stamp.to_string()))
            .collect();
        // It fails only at the end of the calendar.
        if let Ok(next) = self.effective_schedule().next_check(&self.now, &reported) {
            result["next_check_at"] = json!(iso(&next));
        }
        let owners: Map<String, Value> = self
            .owners_for(&wakes)
            .into_iter()
            .map(|(stamp, found)| (self.local_text(stamp), json!(found)))
            .collect();
        if !owners.is_empty() {
            result["dynamic_owners"] = Value::Object(owners);
        }
        if !self.round_phases.is_empty() {
            result["round_phases"] = json!(self.round_phases);
        }
        for (key, marks) in [
            ("slot_runs", &self.slot_runs),
            ("slot_fails", &self.slot_fails),
        ] {
            let windows = self.windows(marks);
            if !windows.is_empty() {
                result[key] = json!(windows);
            }
        }
        for (key, stamp) in [
            ("observed_at", &self.observed_at),
            ("finished_at", &self.finished_at),
        ] {
            if let Some(stamp) = stamp {
                result[key] = json!(stamp);
            }
        }
        result
    }
}

/// `2026-11-17T09:00:00+08:00`, as Python writes it.
pub(crate) fn iso(stamp: &ZonedDateTime) -> String {
    stamp.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

fn text<'v>(source: &'v Map<String, Value>, field: &str) -> Option<&'v str> {
    source.get(field).and_then(Value::as_str)
}

/// The field's text when it is one of `words`.
fn word(source: &Map<String, Value>, field: &str, words: &[&'static str]) -> Option<&'static str> {
    let value = text(source, field)?;
    words.iter().copied().find(|word| *word == value)
}

fn list<'v>(source: &'v Map<String, Value>, field: &str) -> &'v [Value] {
    source
        .get(field)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// A whole number from 0 to 2^63 - 1.
fn number(value: Option<&Value>) -> Option<u64> {
    value?
        .as_u64()
        .filter(|value| i64::try_from(*value).is_ok())
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;
    use crate::board::catalog::{CatalogConfig, Section};
    use crate::lark::store::Sanitizer;
    use crate::schedule::{Idle, ScheduleSpec, beijing};

    const DAY: &str = "2026-11-17";

    struct Setup {
        catalog: Catalog,
        schedule: Schedule,
    }

    impl Setup {
        fn new() -> Self {
            Self {
                catalog: Catalog::new(config()).unwrap(),
                schedule: schedule(),
            }
        }

        fn view(&self) -> Projection<'_> {
            self.view_at(&at(9, 0), None)
        }

        fn view_at(&self, now: &ZonedDateTime, previous: Option<&Value>) -> Projection<'_> {
            Projection::new(&self.catalog, &self.schedule, now, previous, None)
        }

        /// The snapshot as the board database keeps it.
        fn saved(&self, view: &Projection<'_>) -> Value {
            Sanitizer::for_catalog(&self.catalog)
                .clean(&view.snapshot())
                .unwrap()
        }
    }

    fn set(words: &[&str]) -> BTreeSet<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    fn texts(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    fn config() -> CatalogConfig {
        let goal = |key: &str, section: &str| TaskSpec {
            section: section.to_owned(),
            seed: true,
            ..TaskSpec::new(key, key)
        };
        let step = |key: &str| TaskSpec {
            kind: TaskKind::Step,
            parent: Some("guild".to_owned()),
            ..TaskSpec::new(key, key)
        };
        let window = |key: &str| TaskSpec {
            seed: false,
            demand: Some(Demand::Window),
            ..goal(key, "daily")
        };
        let section = |key: &str, aggregate: Option<&str>| Section {
            key: key.to_owned(),
            title: key.to_owned(),
            aggregate: aggregate.map(str::to_owned),
        };
        CatalogConfig {
            project: "x".to_owned(),
            display_name: "x".to_owned(),
            sections: vec![section("daily", None), section("shop", Some("cardbook"))],
            tasks: vec![
                TaskSpec {
                    progress: vec![("obtained".to_owned(), "limit".to_owned())],
                    unit: Some("次".to_owned()),
                    ..goal("arena", "daily")
                },
                goal("pets", "daily"),
                goal("guild", "daily"),
                step("mail"),
                step("upkeep"),
                window("fair"),
                window("expo"),
                TaskSpec {
                    next_run_count: Some("next_completion".to_owned()),
                    ..goal("cardbook", "shop")
                },
                TaskSpec {
                    kind: TaskKind::Job,
                    seed: false,
                    ..goal("stamina", "shop")
                },
            ],
            phases: ["daily", "shop"]
                .map(|phase| (phase.to_owned(), phase.to_owned()))
                .to_vec(),
            aliases: BTreeMap::from([("pet_care".to_owned(), "pets".to_owned())]),
            status_groups: BTreeMap::from([
                (Status::Complete, texts(&["cleared"])),
                (Status::Incomplete, texts(&["partial", "confirmed"])),
            ]),
            reasons: [
                "action_exception",
                "request_result_missing",
                "insufficient_materials",
                "insufficient_stamina",
                "not_open",
                "done_for_today",
                "timeout",
            ]
            .map(|reason| (reason.to_owned(), reason.to_owned()))
            .into(),
            request_problems: set(&["action_exception", "request_result_missing"]),
            count_keys: set(&["obtained", "limit", "next_completion", "unsupported"]),
            units: set(&["次", "个", "错误码"]),
            day_done_reasons: set(&["done_for_today"]),
            round_tasks: BTreeMap::from([
                ("pets".to_owned(), BTreeSet::new()),
                ("upkeep".to_owned(), BTreeSet::new()),
                ("stamina".to_owned(), set(&["insufficient_stamina"])),
            ]),
            ..CatalogConfig::default()
        }
    }

    fn schedule() -> Schedule {
        Schedule::new(ScheduleSpec {
            times: texts(&["04:30", "06:00", "13:15", "21:15"]),
            slots: vec![("shop".to_owned(), texts(&["06:00", "14:00", "22:00"]))],
            wake_phases: texts(&["shop"]),
            idle: vec![Idle {
                phase: "shop".to_owned(),
                reason: "insufficient_materials".to_owned(),
                times: texts(&["06:00"]),
            }],
            ..ScheduleSpec::default()
        })
        .unwrap()
    }

    fn on(day: i8, hour: i8, minute: i8) -> ZonedDateTime {
        date(2026, 11, day)
            .at(hour, minute, 0, 0)
            .to_zoned_datetime(beijing())
            .unwrap()
    }

    fn at(hour: i8, minute: i8) -> ZonedDateTime {
        on(17, hour, minute)
    }

    fn seconds(stamp: &ZonedDateTime) -> Value {
        json!(stamp.timestamp().as_second())
    }

    fn plan(view: &mut Projection<'_>, goals: Value) {
        view.apply_event(&json!({"kind": "plan", "plan": {"goals": goals}}));
    }

    fn start(view: &mut Projection<'_>, task: &str) {
        view.apply_event(&json!({"kind": "task_started", "task_id": task}));
    }

    fn finish(view: &mut Projection<'_>, task: &str, status: &str) {
        view.apply_event(&json!({"kind": "task_finished", "task_id": task, "status": status}));
    }

    fn fail(view: &mut Projection<'_>, task: &str) {
        view.apply_event(
            &json!({"kind": "task_failed", "task_id": task, "reason": "action_exception"}),
        );
    }

    fn facts(phase: &str, execution: &str, updates: &[(&str, Value)]) -> PhaseFacts {
        PhaseFacts {
            phase: phase.to_owned(),
            execution: Some(execution.to_owned()),
            updates: updates
                .iter()
                .map(|(task, source)| ((*task).to_owned(), source.as_object().unwrap().clone()))
                .collect(),
            ..PhaseFacts::default()
        }
    }

    fn row(view: &Projection<'_>, task: &str) -> Value {
        let snapshot = view.snapshot();
        let rows = snapshot["tasks"].as_array().unwrap();
        rows.iter()
            .find(|row| row["task_id"] == task)
            .unwrap_or_else(|| panic!("{task} is not on the board"))
            .clone()
    }

    fn state(view: &Projection<'_>, task: &str) -> (String, Option<String>) {
        let row = row(view, task);
        let field = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
        (field("status").unwrap(), field("reason"))
    }

    fn known(status: &str, reason: &str) -> (String, Option<String>) {
        (status.to_owned(), Some(reason.to_owned()))
    }

    fn keys(view: &Projection<'_>) -> Vec<String> {
        let snapshot = view.snapshot();
        let rows = snapshot["tasks"].as_array().unwrap();
        rows.iter()
            .map(|row| row["task_id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn seeded_tasks_come_first_and_others_as_they_arrive() {
        let setup = Setup::new();
        let mut view = setup.view();
        assert_eq!(keys(&view), ["arena", "pets", "guild", "cardbook"]);
        finish(&mut view, "stamina", "partial");
        plan(
            &mut view,
            json!({"expo": {"status": "waiting"}, "fair": {"status": "waiting"}}),
        );
        assert_eq!(keys(&view)[4..], ["stamina", "fair", "expo"]);
        // The section's aggregate is not counted beside its jobs.
        assert_eq!(view.snapshot()["summary"]["total"], 6);
    }

    #[test]
    fn the_live_server_day_supersedes_the_clock() {
        let setup = Setup::new();
        let mut view = setup.view();
        view.mark_slot("shop", &at(6, 0), false);
        view.apply_event(&json!({
            "kind": "plan",
            "plan": {
                "game_day": "2026-11-16",
                "full_checklist_summary": {
                    "goals": {"arena": {"status": "complete", "counts": {"obtained": 12, "limit": 12}}},
                },
            },
        }));
        assert_eq!(view.day(), "2026-11-16");
        assert!(view.slot_runs().is_empty());
        view.apply_event(&json!({"kind": "task_started", "task_id": "arena", "game_day": DAY}));
        let arena = row(&view, "arena");
        assert_eq!(arena["status"], "complete");
        assert_eq!(
            (&arena["current"], &arena["total"], &arena["unit"]),
            (&json!(12), &json!(12), &json!("次"))
        );
    }

    #[test]
    fn progress_steps_and_phases_do_not_complete_a_goal() {
        let setup = Setup::new();
        let mut view = setup.view();
        view.apply_event(
            &json!({"kind": "task_progress", "task_id": "cardbook", "current": 12, "total": 12}),
        );
        view.apply_event(&json!({"kind": "phase_finished", "phase": "shop", "status": "complete"}));
        finish(&mut view, "mail", "complete");
        assert_eq!(state(&view, "cardbook").0, "running");
        assert_eq!(state(&view, "guild").0, "not_started");
        assert_eq!(row(&view, "mail")["parent_task"], "guild");
        assert_eq!(view.snapshot()["summary"]["completed"], 0);
    }

    #[test]
    fn per_round_work_stays_done_for_the_round_that_harvested_it() {
        let setup = Setup::new();
        let mut view = setup.view();
        finish(&mut view, "pet_care_actions", "cleared");
        finish(&mut view, "upkeep", "complete");
        let used = json!({"status": "waiting", "reason": "insufficient_stamina"});
        view.apply_result(&facts("shop", "waiting", &[("stamina", used)]));
        let regrown = json!({"pets": {"status": "incomplete"}, "guild": {"status": "incomplete"}});
        plan(&mut view, regrown.clone());
        for task in ["pets", "guild", "upkeep", "stamina"] {
            assert_eq!(state(&view, task), known("complete", HARVESTED), "{task}");
        }
        // The next round decides afresh.
        let mut later = setup.view_at(&at(10, 0), Some(&setup.saved(&view)));
        assert_eq!(state(&later, "pets").0, "complete");
        plan(&mut later, regrown);
        assert_eq!(state(&later, "pets").0, "incomplete");
        assert!(row(&later, "pets").get("done_at").is_none());
        // A later failure in the round reopens a harvest.
        fail(&mut view, "pet_care");
        plan(&mut view, json!({"pets": {"status": "incomplete"}}));
        assert_eq!(state(&view, "pets"), known("failed", "action_exception"));
    }

    #[test]
    fn a_bare_unknown_never_replaces_a_known_state() {
        let setup = Setup::new();
        let mut view = setup.view();
        finish(&mut view, "arena", "complete");
        finish(&mut view, "cardbook", "waiting");
        plan(
            &mut view,
            json!({
                "arena": {"status": "unknown"},
                "cardbook": {"status": "unknown", "counts": {"next_completion": seconds(&at(15, 0))}},
                "pets": {"status": "unknown"},
            }),
        );
        assert_eq!(state(&view, "arena"), known("complete", RETAINED));
        assert_eq!(state(&view, "cardbook").0, "waiting");
        assert_eq!(
            row(&view, "cardbook")["next_run_at"],
            "2026-11-17T15:00:00+08:00"
        );
        assert_eq!(
            state(&view, "pets"),
            known("result_unavailable", "state_unavailable")
        );
        // A real later observation may revise the board.
        plan(&mut view, json!({"arena": {"status": "incomplete"}}));
        assert_eq!(state(&view, "arena").0, "incomplete");
    }

    #[test]
    fn failures_and_blocks_survive_a_later_aggregate_of_the_round() {
        let setup = Setup::new();
        let mut view = setup.view();
        fail(&mut view, "arena");
        finish(&mut view, "guild", "blocked");
        let bare = json!({"arena": {"status": "incomplete"}, "guild": {"status": "incomplete"}});
        plan(&mut view, bare.clone());
        assert_eq!(state(&view, "arena"), known("failed", "action_exception"));
        assert_eq!(state(&view, "guild").0, "blocked");
        // Restored, they are history.
        let mut later = setup.view_at(&at(10, 0), Some(&view.snapshot()));
        plan(&mut later, bare);
        assert_eq!(state(&later, "arena").0, "incomplete");
        assert_eq!(state(&later, "guild").0, "incomplete");
        plan(&mut view, json!({"arena": {"status": "complete"}}));
        assert_eq!(state(&view, "arena").0, "complete");
    }

    #[test]
    fn only_the_phase_that_runs_a_goal_pins_its_block() {
        let setup = Setup::new();
        let goal = |phase: &str, status: &str| PhaseFacts {
            goals: json!({"arena": {"status": status}})
                .as_object()
                .unwrap()
                .clone(),
            ..facts(phase, "partial", &[])
        };
        let mut view = setup.view();
        view.apply_result(&goal("daily", "blocked"));
        view.apply_result(&goal("shop", "incomplete"));
        assert_eq!(state(&view, "arena").0, "blocked");
        view.apply_result(&goal("daily", "incomplete"));
        assert_eq!(state(&view, "arena").0, "incomplete");
        view.apply_result(&goal("shop", "blocked"));
        plan(&mut view, json!({"arena": {"status": "incomplete"}}));
        assert_eq!(state(&view, "arena").0, "incomplete");
    }

    #[test]
    fn a_closed_window_keeps_the_days_outcome() {
        let setup = Setup::new();
        let mut view = setup.view();
        let closed = json!({"fair": {"status": "closed"}, "expo": {"status": "closed"}});
        plan(
            &mut view,
            json!({"fair": {"status": "incomplete"}, "expo": {"status": "closed"}}),
        );
        plan(&mut view, closed.clone());
        assert_eq!(state(&view, "fair"), known("incomplete", "window_ended"));
        assert_eq!(row(&view, "fair")["opened"], true);
        assert_eq!(state(&view, "expo").0, "closed"); // never opened today
        assert!(row(&view, "expo").get("opened").is_none());
        // The opening survives a restart.
        let mut later = setup.view_at(&at(21, 0), Some(&setup.saved(&view)));
        plan(&mut later, closed);
        assert_eq!(state(&later, "fair"), known("incomplete", "window_ended"));
    }

    #[test]
    fn a_window_done_today_is_not_undone_by_a_read_or_a_restart() {
        let setup = Setup::new();
        let mut view = setup.view();
        plan(&mut view, json!({"fair": {"status": "incomplete"}}));
        finish(&mut view, "fair", "complete");
        plan(&mut view, json!({"fair": {"status": "incomplete"}}));
        assert_eq!(state(&view, "fair").0, "complete");
        start(&mut view, "fair");
        plan(&mut view, json!({"fair": {"status": "incomplete"}}));
        assert_eq!(state(&view, "fair").0, "running");
        plan(&mut view, json!({"fair": {"status": "closed"}}));
        assert_eq!(state(&view, "fair").0, "complete");
        assert_eq!(row(&view, "fair")["done_at"], "2026-11-17T09:00:00+08:00");
        // A second window today is still shown.
        plan(
            &mut view,
            json!({"fair": {"status": "waiting", "reason": "not_open"}}),
        );
        assert_eq!(state(&view, "fair").0, "waiting");
        // A task that only started and then found its window closed was never open.
        start(&mut view, "expo");
        finish(&mut view, "expo", "closed");
        assert_eq!(state(&view, "expo").0, "closed");
        assert!(row(&view, "expo").get("opened").is_none());
    }

    #[test]
    fn work_done_today_survives_a_restart_that_returns_only_unknown() {
        let setup = Setup::new();
        for (task, earlier, expected) in [
            ("arena", "complete", "complete"),
            ("arena", "partial", "result_unavailable"),
            ("pets", "complete", "result_unavailable"), // this round's own outcome decides
        ] {
            let mut first = setup.view();
            finish(&mut first, task, earlier);
            let mut view = setup.view_at(&at(13, 0), Some(&first.snapshot()));
            start(&mut view, task);
            finish(&mut view, task, "unknown");
            assert_eq!(state(&view, task).0, expected, "{task} {earlier}");
        }
    }

    #[test]
    fn a_phase_that_sent_no_request_keeps_what_was_known() {
        let setup = Setup::new();
        let mut first = setup.view();
        finish(&mut first, "arena", "complete");
        finish(&mut first, "guild", "waiting");
        let mut view = setup.view_at(&at(10, 0), Some(&first.snapshot()));
        view.apply_event(&json!({"kind": "phase_started", "phase": "daily"}));
        let unknown = json!({"status": "result_unavailable", "reason": "action_exception"});
        let updates = ["arena", "guild", "pets"].map(|task| (task, unknown.clone()));
        view.apply_result(&facts("daily", "failed", &updates));
        finish(&mut view, "cardbook", "blocked");
        assert_eq!(state(&view, "arena").0, "result_unavailable");
        view.keep_known();
        let states = ["arena", "guild", "pets", "cardbook"].map(|task| state(&view, task).0);
        assert_eq!(states, ["complete", "waiting", "not_started", "blocked"]);
        assert_eq!(row(&view, "arena")["seen"], false);
        assert_eq!(row(&view, "cardbook")["seen"], true);
        assert_eq!(
            view.snapshot()["phases"],
            json!([{"phase": "daily", "title": "daily", "status": "failed", "reason": "failure"}])
        );
    }

    #[test]
    fn a_completion_keeps_its_first_time_and_how_it_came() {
        let setup = Setup::new();
        let mut view = setup.view();
        view.apply_event(&json!({
            "kind": "task_finished", "task_id": "arena", "status": "complete",
            "observed_at": seconds(&at(9, 5)),
        }));
        fail(&mut view, "guild");
        view.apply_event(&json!({
            "kind": "task_failed", "task_id": "pets", "status": "uncertain",
            "reason": "request_result_missing",
        }));
        assert_eq!(row(&view, "guild")["trouble"], "failed");
        assert_eq!(row(&view, "pets")["trouble"], "unknown");
        let done = json!({"status": "complete"});
        view.apply_result(&PhaseFacts {
            finished_at: Some(json!("2026-11-17T09:30:00+08:00")),
            ..facts(
                "daily",
                "complete",
                &[("guild", done.clone()), ("pets", done)],
            )
        });
        let history = |view: &Projection<'_>, task: &str| {
            let row = row(view, task);
            (
                row["done_at"].as_str().unwrap().to_owned(),
                row.get("done_how")
                    .map(|how| how.as_str().unwrap().to_owned()),
                row.get("trouble").is_some(),
            )
        };
        let first = "2026-11-17T09:05:00+08:00".to_owned();
        let later = "2026-11-17T09:30:00+08:00".to_owned();
        assert_eq!(history(&view, "arena"), (first.clone(), None, false));
        assert_eq!(
            history(&view, "guild"),
            (later.clone(), Some("retry".to_owned()), false)
        );
        assert_eq!(
            history(&view, "pets"),
            (later.clone(), Some("confirm".to_owned()), false)
        );
        // Restored, reopened and finished again it keeps the day's first time.
        let mut restored = setup.view_at(&at(10, 0), Some(&setup.saved(&view)));
        restored.set_manual(true);
        plan(&mut restored, json!({"arena": {"status": "incomplete"}}));
        finish(&mut restored, "arena", "complete");
        finish(&mut restored, "cardbook", "complete");
        assert_eq!(history(&restored, "arena"), (first, None, false));
        assert_eq!(
            history(&restored, "guild"),
            (later, Some("retry".to_owned()), false)
        );
        assert_eq!(history(&restored, "cardbook").1, Some("manual".to_owned()));
    }

    #[test]
    fn failure_streaks_continue_into_the_next_day() {
        let setup = Setup::new();
        let streak = |view: &Projection<'_>| {
            row(view, "guild")
                .get("fail_streak")
                .and_then(Value::as_u64)
        };
        let mut first = setup.view();
        fail(&mut first, "guild");
        first.finish_run(&at(9, 5));
        assert_eq!(streak(&first), Some(1));
        // A round that does not report the task neither extends nor ends it.
        let mut second = setup.view_at(&at(11, 0), Some(&setup.saved(&first)));
        finish(&mut second, "arena", "complete");
        second.finish_run(&at(11, 5));
        assert_eq!(streak(&second), Some(1));
        let saved = second.snapshot();
        let mut third = Projection::new(
            &setup.catalog,
            &setup.schedule,
            &on(18, 9, 0),
            None,
            Some(&saved),
        );
        assert_eq!((third.day(), streak(&third)), ("2026-11-18", Some(1)));
        assert_eq!(state(&third, "guild").0, "not_started");
        fail(&mut third, "guild");
        third.finish_run(&on(18, 9, 5));
        assert_eq!(streak(&third), Some(2));
        finish(&mut third, "guild", "complete");
        third.finish_run(&on(18, 9, 10));
        assert_eq!(streak(&third), None);
    }

    #[test]
    fn wakes_survive_a_failed_or_partial_round_and_keep_their_owner() {
        let setup = Setup::new();
        let report = |phase: &str, execution: &str, at: &ZonedDateTime, wakes: &[ZonedDateTime]| {
            PhaseFacts {
                finished_at: Some(json!(iso(at))),
                dynamic_candidates: wakes.iter().map(seconds).collect(),
                ..facts(phase, execution, &[])
            }
        };
        let stamps =
            |view: &Projection<'_>| view.dynamic_candidates().into_iter().collect::<Vec<_>>();
        let (shop, daily) = (at(10, 0), at(11, 0));
        let mut first = setup.view();
        first.apply_result(&report("shop", "waiting", &at(9, 0), &[shop.clone()]));
        first.apply_result(&report("daily", "partial", &at(9, 0), &[daily.clone()]));
        assert_eq!(
            first.snapshot()["next_check_at"],
            "2026-11-17T10:00:00+08:00"
        );

        let mut failed = setup.view_at(&at(9, 20), Some(&setup.saved(&first)));
        failed.apply_result(&report("daily", "failed", &at(9, 20), &[]));
        assert_eq!(stamps(&failed), [shop.timestamp(), daily.timestamp()]);
        let owners = failed.dynamic_owners();
        assert_eq!(owners[&shop.timestamp()], set(&["shop"]));
        assert_eq!(owners[&daily.timestamp()], set(&[ORDINARY]));

        // The shop phase ran: its new time replaces its old one.
        let newer = at(10, 30);
        let mut again = setup.view_at(&at(9, 20), Some(&setup.saved(&failed)));
        again.apply_result(&report("shop", "waiting", &at(9, 20), &[newer.clone()]));
        assert_eq!(stamps(&again), [newer.timestamp(), daily.timestamp()]);
        let gone = setup.view_at(&at(11, 1), Some(&setup.saved(&again)));
        assert!(stamps(&gone).is_empty());

        // A time that passed while a later phase still ran is overdue, not planned.
        let mut round = setup.view();
        round.apply_result(&report("shop", "waiting", &at(9, 0), &[at(9, 10)]));
        assert!(round.overdue_wakes().is_empty());
        round.apply_result(&report("daily", "partial", &at(9, 30), &[]));
        assert!(stamps(&round).is_empty());
        assert_eq!(
            round.overdue_wakes(),
            Owners::from([(at(9, 10).timestamp(), set(&["shop"]))])
        );
    }

    #[test]
    fn slot_windows_follow_the_schedule_in_force() {
        let setup = Setup::new();
        let mut view = setup.view_at(&at(14, 30), None);
        view.mark_slot("shop", &at(14, 5), false);
        view.mark_slot("shop", &at(6, 5), true);
        view.mark_slot("daily", &at(6, 5), false); // has no slots
        view.mark_slot("shop", &on(18, 6, 5), false); // another day
        let windows = |index| BTreeMap::from([("shop".to_owned(), BTreeSet::from([index]))]);
        assert_eq!(view.slot_runs(), windows(1));
        assert_eq!(view.snapshot()["slot_fails"], json!({"shop": [0]}));
        let restored = setup.view_at(&at(15, 0), Some(&setup.saved(&view)));
        assert_eq!(restored.slot_runs(), windows(1));
        assert_eq!(
            restored.snapshot()["next_check_at"],
            "2026-11-17T21:15:00+08:00"
        );
        // Out of materials the phase keeps one slot; its window is longer.
        view.apply_event(&json!({
            "kind": "task_finished", "task_id": "cardbook", "status": "blocked",
            "reason": "insufficient_materials",
        }));
        assert_eq!(view.slot_runs(), windows(0));
    }

    #[test]
    fn error_codes_do_not_outlive_their_result() {
        let setup = Setup::new();
        let mut view = setup.view();
        let report = |view: &mut Projection<'_>, fields: Value| {
            let mut event =
                json!({"kind": "task_finished", "task_id": "arena", "status": "failed"});
            let extra = fields.as_object().unwrap().clone();
            event.as_object_mut().unwrap().extend(extra);
            view.apply_event(&event);
            row(view, "arena")
        };
        let code = json!({"current": 77, "unit": "错误码"});
        assert_eq!(report(&mut view, code.clone())["current"], 77);
        start(&mut view, "arena");
        assert_eq!(row(&view, "arena")["current"], 77);
        let bare = report(&mut view, json!({}));
        assert!(bare.get("current").is_none() && bare.get("unit").is_none());
        report(&mut view, json!({"current": 8, "total": 10, "unit": "个"}));
        let replaced = report(&mut view, code);
        assert_eq!(replaced["unit"], "错误码");
        assert!(replaced.get("total").is_none());
    }

    #[test]
    fn a_new_state_drops_the_time_of_the_old_one() {
        let setup = Setup::new();
        let mut view = setup.view();
        let soon = "2026-11-17T11:00:00+08:00";
        view.apply_event(&json!({
            "kind": "task_finished", "task_id": "arena", "status": "waiting",
            "reason": "not_open", "next_run_at": soon,
        }));
        // The same wait read again without its reason or time keeps it.
        plan(&mut view, json!({"arena": {"status": "waiting"}}));
        assert_eq!(row(&view, "arena")["next_run_at"], soon);
        start(&mut view, "arena");
        assert_eq!(row(&view, "arena")["next_run_at"], soon);
        fail(&mut view, "arena");
        assert!(row(&view, "arena").get("next_run_at").is_none());
    }

    #[test]
    fn unfinished_work_ends_without_a_result() {
        let setup = Setup::new();
        let mut view = setup.view();
        view.apply_event(&json!({"kind": "phase_started", "phase": "daily"}));
        start(&mut view, "pets");
        assert_eq!(view.snapshot()["running"], true);
        let saved = view.snapshot();
        view.finish_run(&at(9, 30));
        let snapshot = view.snapshot();
        assert_eq!(snapshot["running"], false);
        assert_eq!(snapshot["finished_at"], "2026-11-17T09:30:00+08:00");
        assert_eq!(snapshot["phases"][0]["reason"], "ended_without_result");
        assert_eq!(
            state(&view, "pets"),
            known("result_unavailable", "ended_without_result")
        );
        // A saved claim that a worker runs is never restored.
        let restored = setup.view_at(&at(10, 0), Some(&saved));
        assert_eq!(
            state(&restored, "pets"),
            known("result_unavailable", "worker_unavailable")
        );
    }

    #[test]
    fn repeated_and_malformed_events_change_nothing() {
        let setup = Setup::new();
        let mut view = setup.view();
        view.apply_event(&json!({
            "kind": "task_finished", "task_id": "arena", "status": "complete",
            "generation": "worker1", "sequence": 5,
        }));
        let before = view.snapshot();
        for event in [
            json!({"kind": "task_started", "task_id": "arena", "generation": "worker1", "seq": 4}),
            json!(null),
            json!([]),
            json!({}),
            json!({"kind": "phase_finished", "phase": [], "status": {}}),
            json!({"kind": "task_finished", "task_id": "ghost", "status": "complete"}),
            json!({"kind": "boom", "task_id": "arena", "status": "failed"}),
        ] {
            view.apply_event(&event);
            assert_eq!(view.snapshot(), before, "{event}");
        }
    }

    #[test]
    fn only_allowed_fields_reach_the_snapshot() {
        let setup = Setup::new();
        let mut view = setup.view();
        plan(
            &mut view,
            json!({
                "arena": {
                    "status": "complete",
                    "counts": {"obtained": 12, "token": 99, "limit": -1},
                    "session_key": "private-session",
                },
                "private-task": {"status": "complete"},
            }),
        );
        view.apply_event(&json!({
            "kind": "task_failed", "task_id": "pets", "reason": "private-reason",
            "title": "private-title", "unit": "private-unit",
        }));
        assert_eq!(row(&view, "arena")["counts"], json!({"obtained": 12}));
        assert_eq!(state(&view, "pets"), known("failed", "failure"));
        assert!(!view.snapshot().to_string().contains("private"));
    }

    #[test]
    fn a_missing_handler_is_explicit() {
        let setup = Setup::new();
        let mut view = setup.view();
        plan(
            &mut view,
            json!({"arena": {"status": "unknown", "counts": {"unsupported": 1}}}),
        );
        assert_eq!(state(&view, "arena").0, "unsupported");
    }

    #[test]
    fn empty_spec_unit_is_ignored_when_deriving_progress() {
        let catalog = Catalog::new(CatalogConfig {
            sections: vec![Section {
                key: "auto".to_owned(),
                title: "日常".to_owned(),
                aggregate: None,
            }],
            tasks: vec![TaskSpec {
                section: "auto".to_owned(),
                seed: true,
                progress: vec![("used".to_owned(), "target".to_owned())],
                unit: Some(String::new()),
                ..TaskSpec::new("quota", "额度")
            }],
            count_keys: ["used", "target"].into_iter().map(str::to_owned).collect(),
            ..CatalogConfig::default()
        })
        .unwrap();
        let schedule = Schedule::new(ScheduleSpec {
            times: vec!["06:00".to_owned()],
            ..ScheduleSpec::default()
        })
        .unwrap();
        let now = schedule.local_iso("2026-11-17T09:00:00+08:00").unwrap();
        let mut view = Projection::new(&catalog, &schedule, &now, None, None);
        view.apply_event(&json!({
            "kind": "plan",
            "plan": {"full_checklist_summary": {"goals": {
                "quota": {"status": "incomplete", "counts": {"used": 3, "target": 5}},
            }}},
        }));
        let quota = row(&view, "quota");
        assert_eq!((&quota["current"], &quota["total"]), (&json!(3), &json!(5)));
        assert!(quota.get("unit").is_none());
    }
}
