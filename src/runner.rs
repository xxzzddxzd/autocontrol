//! One round for one project: run the phases, keep the local board current, refresh the card once.
//!
//! Port of `autocontrol/runner.py`. Display state never authorizes or skips a game action.
//! Progress during the round is saved locally for the web board without calling Feishu; once the
//! entire round is finished, the card is refreshed once with the final state. A notification or
//! metrics outage can never prevent authorized execution.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::mem;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::{Timestamp, ZonedDateTime};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::board::projection::{Projection, iso};
use crate::lark::publisher::{CardPublisher, PublisherStatus};
use crate::locks::{self, LockError};
use crate::metrics::{MetricsStore, TaskDay};
use crate::projects::{Project, Record, Report, RunScope, Setup};
use crate::protocol::{FAILURE_STAGES, is_error_type, valid_day};
use crate::schedule::{SAME_TIME, Schedule};

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CODE: usize = 48;

pub type Clock<'a> = Box<dyn Fn() -> ZonedDateTime + 'a>;

/// Where a round shows its board. Nothing here can fail a round.
pub trait Publisher {
    /// Refresh the day's card.
    fn submit(&self, snapshot: &Value);
    /// Save progress for the web board only.
    fn save_local(&self, snapshot: &Value);
    /// Deliver what is queued, within the timeout.
    fn flush(&self, timeout: Duration);
    fn status(&self) -> PublisherStatus;
}

impl Publisher for CardPublisher {
    fn submit(&self, snapshot: &Value) {
        CardPublisher::submit(self, snapshot);
    }

    fn save_local(&self, snapshot: &Value) {
        CardPublisher::save_local(self, snapshot);
    }

    fn flush(&self, timeout: Duration) {
        CardPublisher::flush(self, timeout);
    }

    fn status(&self) -> PublisherStatus {
        CardPublisher::status(self)
    }
}

/// What to run.
#[derive(Debug, Clone, Default)]
pub struct Round {
    /// Read today's plan and change nothing.
    pub observe_only: bool,
    /// `None`: every phase of the project.
    pub phases: Option<Vec<String>>,
    /// `None`: the runner's clock.
    pub now: Option<ZonedDateTime>,
    /// Started by hand (`once`), not by the schedule.
    pub manual: bool,
}

/// How a round ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundResult {
    /// `finished`, `observed` or `busy`.
    pub status: &'static str,
    pub code: i32,
    pub service_day: String,
    /// How many phases ran.
    pub phases: usize,
    pub delivery: PublisherStatus,
}

/// How far a round has come.
#[derive(Debug, Default)]
struct Progress {
    /// The first exit code that was not 0.
    code: i32,
    count: usize,
    /// Another program took the account: run nothing more.
    busy: bool,
}

pub struct RoundRunner<'a> {
    project: &'a dyn Project,
    publisher: &'a dyn Publisher,
    metrics: Option<&'a MetricsStore>,
    clock: Clock<'a>,
    pub delivery_timeout: Duration,
    /// `None`: the project's own.
    pub observe_timeout: Option<Duration>,
    /// The boards of this round: a task that spans the reset keeps its day.
    views: BTreeMap<String, Projection<'a>>,
    /// The key of the newest day's board.
    current: String,
    /// Server times the last round reported, and who reported them.
    dynamic_candidates: BTreeSet<Timestamp>,
    dynamic_owners: BTreeMap<Timestamp, BTreeSet<String>>,
    /// Those that passed while it ran (see [`Self::take_overdue`]).
    overdue: BTreeSet<Timestamp>,
    round: Vec<String>,
    manual: bool,
    round_id: Option<String>,
    events: u64,
    revision: i64,
}

impl<'a> RoundRunner<'a> {
    pub fn new(
        project: &'a dyn Project,
        publisher: &'a dyn Publisher,
        metrics: Option<&'a MetricsStore>,
    ) -> Self {
        let schedule = &project.setup().schedule;
        Self::with_clock(project, publisher, metrics, Box::new(|| schedule.now()))
    }

    pub fn with_clock(
        project: &'a dyn Project,
        publisher: &'a dyn Publisher,
        metrics: Option<&'a MetricsStore>,
        clock: Clock<'a>,
    ) -> Self {
        let view = project.setup().new_projection(&clock(), true);
        let current = view.day().to_owned();
        Self {
            project,
            publisher,
            metrics,
            clock,
            delivery_timeout: DELIVERY_TIMEOUT,
            observe_timeout: None,
            views: BTreeMap::from([(current.clone(), view)]),
            current,
            dynamic_candidates: BTreeSet::new(),
            dynamic_owners: BTreeMap::new(),
            overdue: BTreeSet::new(),
            round: Vec::new(),
            manual: false,
            round_id: None,
            events: 0,
            revision: 0,
        }
    }

    pub fn project(&self) -> &'a dyn Project {
        self.project
    }

    fn setup(&self) -> &'a Setup {
        self.project.setup()
    }

    /// The newest day's board.
    pub fn projection(&self) -> &Projection<'a> {
        &self.views[&self.current]
    }

    // -- board ---------------------------------------------------------------

    fn hold_only(&mut self, view: Projection<'a>) {
        self.current = view.day().to_owned();
        self.views = BTreeMap::from([(self.current.clone(), view)]);
    }

    fn publish(&mut self, day: &str, lark: bool) {
        let Some(view) = self.views.get(day) else {
            return;
        };
        let mut snapshot = view.snapshot();
        let troubled = snapshot["phases"].as_array().is_some_and(|phases| {
            phases.iter().any(|row| {
                matches!(
                    row["status"].as_str(),
                    Some("failed" | "result_unavailable")
                )
            })
        });
        if snapshot["discovered"] != true && !troubled {
            return;
        }
        // Newer than every display before it, also when the clock steps back.
        self.revision = nanoseconds().max(self.revision + 1);
        snapshot["display_revision"] = json!(self.revision);
        if lark {
            self.publisher.submit(&snapshot);
        } else {
            self.publisher.save_local(&snapshot);
        }
    }

    fn deliver(&self) -> PublisherStatus {
        self.publisher.flush(self.delivery_timeout);
        self.publisher.status()
    }

    /// The key of a service day's board; without a valid day, that of the newest.
    fn view_of(&mut self, day: Option<&str>) -> String {
        let Some(day) = day.filter(|day| valid_day(day)) else {
            return self.current.clone();
        };
        if !self.views.contains_key(day) {
            let setup = self.setup();
            let Ok(anchor) = setup.schedule.day_anchor(day) else {
                return self.current.clone();
            };
            let mut view = setup.new_projection(&anchor, true);
            view.set_round(&self.round);
            view.set_manual(self.manual);
            self.views.insert(day.to_owned(), view);
        }
        if day >= self.projection().day() {
            self.current = day.to_owned();
        }
        day.to_owned()
    }

    fn event(&mut self, event: &Value) {
        self.events += 1;
        let plan = event
            .get("plan")
            .filter(|plan| plan.is_object() && event["kind"] == "plan");
        let day = plan.unwrap_or(event).get("game_day");
        let day = self.view_of(day.and_then(Value::as_str));
        if let Some(view) = self.views.get_mut(&day) {
            view.apply_event(event);
        }
        self.publish(&day, false);
    }

    // -- metrics (they never affect a round) -----------------------------------

    fn record_phase(&self, phase: &str, record: &Record, mode: &str, day: &str) {
        if let (Some(metrics), Some(view)) = (self.metrics, self.views.get(day)) {
            let _ = metrics.record_phase(&self.phase_row(phase, record, mode, view));
        }
    }

    fn phase_row(&self, phase: &str, record: &Record, mode: &str, view: &Projection<'_>) -> Record {
        let setup = self.setup();
        let catalog = &setup.catalog;
        let own = catalog.phase_section(phase);
        let section = catalog
            .sections
            .iter()
            .any(|section| section.key == own)
            .then_some(own);
        let snapshot = view.snapshot();
        let rows: Vec<&Value> = snapshot["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["level"] != "step" && row["availability"] != "closed")
            .filter(|row| {
                let task = row["task_id"].as_str().unwrap_or_default();
                section.is_none() || catalog.run_section(task) == section
            })
            .collect();
        let count = |states: &[&str]| {
            rows.iter()
                .filter(|row| states.contains(&row["status"].as_str().unwrap_or_default()))
                .count()
        };
        let stage = code_word(record.get("failure_stage")).filter(|stage| {
            FAILURE_STAGES.iter().any(|(known, _)| known == stage)
                || catalog.reasons.contains_key(*stage)
        });
        let error = record
            .get("error_type")
            .and_then(Value::as_str)
            .filter(|error| is_error_type(error));
        let duration = record.get("duration_ms").cloned().or_else(|| {
            let time = |key: &str| setup.schedule.local_value(record.get(key)?);
            let (start, end) = (time("started_at")?, time("finished_at")?);
            milliseconds(&start, &end).map(Value::from)
        });
        let row = json!({
            "project": setup.name,
            "round_id": self.round_id,
            "service_day": view.day(),
            "phase": phase,
            "mode": mode,
            "started_at": record.get("started_at"),
            "finished_at": record.get("finished_at"),
            "duration_ms": duration,
            "exit_code": record.get("exit_code"),
            "execution": code_word(record.get("execution")),
            "failure_stage": stage,
            "error_type": error,
            "timed_out": word(record, "execution") == Some("timeout"),
            "busy": self.project.is_busy(record),
            "tasks_total": rows.len(),
            "tasks_complete": count(&["complete"]),
            "tasks_failed": count(&["failed"]),
            "tasks_unavailable": count(&["result_unavailable"]),
            "tasks_blocked": count(&["blocked", "unsupported"]),
            "tasks_waiting": count(&["waiting"]),
            "events": self.events,
        });
        let mut row = fields(row);
        row.extend(self.project.phase_metrics(record));
        row.extend(self.project.protocol_metrics(record));
        row
    }

    fn record_task_days(&self, day: &str) {
        let (Some(metrics), Some(view)) = (self.metrics, self.views.get(day)) else {
            return;
        };
        let setup = self.setup();
        let snapshot = view.snapshot();
        // The card's own count of the day.
        let verdicts = setup.renderer().verdicts(&snapshot);
        let rows: BTreeMap<String, TaskDay> = snapshot["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["level"] != "step")
            .filter_map(|row| {
                let task = row["task_id"].as_str()?;
                let day = TaskDay {
                    status: row["status"].as_str()?.to_owned(),
                    done: Some(verdicts.get(task).copied().map_or(-1, i64::from)),
                    fail_streak: row["fail_streak"].as_u64(),
                };
                Some((task.to_owned(), day))
            })
            .collect();
        let when = snapshot["observed_at"]
            .as_str()
            .map_or_else(|| iso(&(self.clock)()), str::to_owned);
        let _ = metrics.record_task_days(&setup.name, view.day(), &rows, &when);
    }

    // -- which phases a wake runs ------------------------------------------------

    /// The phases a wake runs, in round order.
    ///
    /// A fixed wake (or a start-up catch-up, when `scheduled_at` is `None`) runs every phase
    /// without slots; a server-reported time runs the schedule's `dynamic_phases` (every phase
    /// without slots when unset). A slotted phase runs at its own slots, and at any wake while
    /// the window of its latest slot still lacks a successful run.
    pub fn phases_for(
        &self,
        now: &ZonedDateTime,
        scheduled_at: Option<&ZonedDateTime>,
    ) -> Vec<String> {
        let view = self.slot_view(now);
        // A phase whose work is out keeps its idle times.
        let schedule = view.effective_schedule();
        let spec = schedule.spec();
        let (done, none) = (view.slot_runs(), BTreeSet::new());
        let fixed = scheduled_at.is_none_or(|when| schedule.is_fixed(when));
        let dynamic = scheduled_at.filter(|when| schedule.is_dynamic(when, &self.candidates()));
        let owners = dynamic.and_then(|when| self.owners(when));
        let wakes = |phase: &String| spec.wake_phases.contains(phase);
        // A server time that only wake phases reported runs only them.
        let exclusive = owners
            .as_ref()
            .is_some_and(|owners| owners.iter().all(wakes));
        let due = |phase: &String| {
            if !spec.slots.iter().any(|(slotted, _)| slotted == phase) {
                let woken = dynamic.is_some()
                    && !exclusive
                    && spec
                        .dynamic_phases
                        .as_ref()
                        .is_none_or(|phases| phases.contains(phase));
                return fixed || woken;
            }
            scheduled_at.is_some_and(|when| schedule.is_slot(phase, when))
                || schedule.slot_due(phase, now, done.get(phase).unwrap_or(&none))
                || (wakes(phase) && owners.as_ref().is_some_and(|owners| owners.contains(phase)))
        };
        self.setup()
            .phases
            .iter()
            .filter(|phase| due(phase))
            .cloned()
            .collect()
    }

    /// Who reported the server time `when`; `None` when nobody is known.
    fn owners(&self, when: &ZonedDateTime) -> Option<BTreeSet<String>> {
        let stamp = when.timestamp();
        let mut found = BTreeSet::new();
        for candidate in &self.dynamic_candidates {
            if candidate.duration_since(stamp).abs() < SAME_TIME {
                let owners = self.dynamic_owners.get(candidate);
                found.extend(owners.filter(|owners| !owners.is_empty())?.iter().cloned());
            }
        }
        (!found.is_empty()).then_some(found)
    }

    /// The server times the last round reported, as the schedule reads them.
    pub fn candidates(&self) -> Vec<Value> {
        self.dynamic_candidates
            .iter()
            .map(|stamp| Value::from(stamp.as_microsecond() as f64 / 1e6))
            .collect()
    }

    /// The service day as saved, with its successful slot runs.
    fn slot_view(&self, now: &ZonedDateTime) -> Projection<'a> {
        let mut view = self.setup().new_projection(now, true);
        self.backfill_slots(&mut view);
        view
    }

    /// The schedule the next wake follows (idle times while a phase's work is out).
    pub fn effective_schedule(&self, now: &ZonedDateTime) -> Schedule {
        self.slot_view(now).effective_schedule()
    }

    fn backfill_slots(&self, view: &mut Projection<'_>) {
        let setup = self.setup();
        let phases: Vec<&str> = setup
            .schedule
            .spec()
            .slots
            .iter()
            .map(|(phase, _)| phase.as_str())
            .collect();
        let starts = self
            .metrics
            .and_then(|metrics| {
                metrics
                    .successful_starts(&setup.name, view.day(), &phases)
                    .ok()
            })
            .unwrap_or_default();
        for (phase, started) in starts {
            if let Some(started) = setup.schedule.local_iso(&started) {
                view.mark_slot(&phase, &started, false);
            }
        }
    }

    /// Slotted phases whose slot time passed while the last round ran, still unrun.
    ///
    /// The service runs them right after the round instead of leaving them to the next wake,
    /// which may be hours away.
    pub fn missed_slots(&self, since: &ZonedDateTime, now: &ZonedDateTime) -> Vec<String> {
        let setup = self.setup();
        if setup.schedule.spec().slots.is_empty() {
            return Vec::new();
        }
        let view = self.slot_view(now);
        let (plan, done, none) = (view.effective_schedule(), view.slot_runs(), BTreeSet::new());
        let day = plan.service_day(now);
        let since = plan.local(since).datetime().saturating_add(SAME_TIME);
        let until = plan.local(now).datetime();
        setup
            .phases
            .iter()
            .filter(|phase| {
                let passed = plan.slot_stamps(phase, &day).is_ok_and(|stamps| {
                    stamps
                        .iter()
                        .any(|stamp| since < stamp.datetime() && stamp.datetime() <= until)
                });
                passed && plan.slot_due(phase, now, done.get(*phase).unwrap_or(&none))
            })
            .cloned()
            .collect()
    }

    /// Times the last round's phases reported that passed during it, once. The service runs the
    /// earliest right after the round.
    pub fn take_overdue(&mut self) -> BTreeSet<Timestamp> {
        mem::take(&mut self.overdue)
    }

    // -- rounds ------------------------------------------------------------------

    /// Take up the saved day after a restart that needs no login, or show a new day from the
    /// manifest alone when a round follows soon.
    ///
    /// The wakes earlier rounds reported come back from the saved card, which is drawn again.
    /// Nothing runs and nobody logs in. False when a round holds the project: it draws the card
    /// itself.
    pub fn draw_day(&mut self, now: &ZonedDateTime) -> Result<bool, LockError> {
        let mut view = self.slot_view(now);
        // Shown as planned, not as being read; nothing is read or claimed.
        view.apply_event(&empty_plan());
        self.dynamic_candidates = view.dynamic_candidates();
        self.dynamic_owners = view.dynamic_owners();
        self.overdue.clear();
        self.hold_only(view);
        let lock = match locks::acquire(&self.setup().round_lock()) {
            Ok(lock) => lock,
            Err(LockError::AlreadyRunning(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        self.publish(&self.current.clone(), true);
        drop(lock);
        self.deliver();
        Ok(true)
    }

    /// Run one round. It fails only when a lock cannot be taken or probed.
    pub fn run_once(&mut self, round: &Round) -> Result<RoundResult, LockError> {
        let now = round.now.clone().unwrap_or_else(|| (self.clock)());
        let started = (self.clock)();
        self.manual = round.manual;
        let lock = locks::acquire(&self.setup().round_lock())?;
        let ended = self.run_locked(round, &now);
        // Network delivery does not keep the round lock.
        drop(lock);
        let (status, code, phases) = ended?;
        let result = RoundResult {
            status,
            code,
            service_day: self.projection().day().to_owned(),
            phases,
            delivery: self.deliver(),
        };
        let finished = (self.clock)();
        if let Some(metrics) = self.metrics {
            let _ = metrics.record_round(&fields(json!({
                "project": self.setup().name,
                "round_id": self.round_id,
                "service_day": result.service_day,
                "mode": if round.observe_only { "observe" } else { "execute" },
                "started_at": iso(&started),
                "finished_at": iso(&finished),
                "duration_ms": milliseconds(&started, &finished),
                "code": result.code,
                "status": result.status,
                "phases": result.phases,
                "delivery_status": result.delivery.status,
                "delivery_error": result.delivery.error_code,
            })));
        }
        Ok(result)
    }

    /// The status, the code and the number of phases that ran.
    fn run_locked(
        &mut self,
        round: &Round,
        now: &ZonedDateTime,
    ) -> Result<(&'static str, i32, usize), LockError> {
        if let Some(account) = self.project.account_lock() {
            if !locks::is_free(&account)? {
                // Another program uses the account: never open a second session.
                return Ok(("busy", 2, 0));
            }
        }
        let setup = self.setup();
        self.round_id = Some(Uuid::new_v4().simple().to_string());
        self.round = if round.observe_only {
            Vec::new()
        } else {
            round.phases.clone().unwrap_or_else(|| setup.phases.clone())
        };
        // Same-day history may decorate the display. It never changes the phase list,
        // authorization, quotas or the server reads below.
        let mut view = self.slot_view(now);
        view.set_manual(self.manual);
        view.set_round(&self.round);
        view.apply_event(&empty_plan());
        if round.observe_only {
            view.apply_event(&json!({"kind": "phase_started", "phase": setup.status_phase}));
        }
        self.dynamic_candidates.clear();
        self.dynamic_owners.clear();
        self.overdue.clear();
        self.hold_only(view);
        let day = self.current.clone();
        self.publish(&day, false);

        let ended = if round.observe_only {
            let (status, code) = self.observe(&day);
            (status, code, 1)
        } else {
            let progress = self.run_phases(&day, self.round.clone());
            ("finished", progress.code, progress.count)
        };

        let days: Vec<String> = self.views.keys().cloned().collect();
        for day in &days {
            if let Some(view) = self.views.get_mut(day) {
                view.finish_run(&(self.clock)());
            }
            self.publish(day, true);
            self.record_task_days(day);
        }
        let view = self.projection();
        let (candidates, owners) = (view.dynamic_candidates(), view.dynamic_owners());
        let late = if round.observe_only {
            BTreeMap::new()
        } else {
            view.overdue_wakes()
        };
        self.dynamic_candidates = candidates;
        self.dynamic_owners = owners;
        // Kept among the candidates so that phases_for knows who owns them.
        self.overdue = late.keys().copied().collect();
        self.dynamic_candidates.extend(&self.overdue);
        self.dynamic_owners
            .extend(late.into_iter().filter(|(_, owners)| !owners.is_empty()));
        Ok(ended)
    }

    fn observe(&mut self, day: &str) -> (&'static str, i32) {
        let project = self.project;
        let phase = self.setup().status_phase.as_str();
        let (id, timeout) = (self.round_id.clone(), self.observe_timeout);
        self.events = 0;
        let (code, record) = project.observe(day, timeout, id.as_deref(), &mut |event: &Value| {
            self.event(event);
        });
        // Discovery is read-only: an unknown it reports is never evidence that a state observed
        // earlier today was undone.
        for view in self.views.values_mut() {
            view.keep_known();
        }
        self.record_phase(phase, &record, "observe", &self.current);
        if project.is_busy(&record) {
            // A manual command took the account after our probe: yield.
            self.event(&json!({
                "kind": "phase_finished",
                "phase": phase,
                "status": "not_executed",
                "reason": "runtime_lock",
            }));
            return ("busy", 2);
        }
        let failed = code != 0;
        let reason = if !failed {
            None
        } else if let Some(stage) = record.get("failure_stage") {
            stage.as_str()
        } else {
            Some("connect")
        };
        self.event(&json!({
            "kind": "phase_finished",
            "phase": phase,
            "status": if failed { "failed" } else { "complete" },
            "reason": reason,
        }));
        ("observed", code)
    }

    fn run_phases(&mut self, day: &str, names: Vec<String>) -> Progress {
        let project = self.project;
        let mut scope = project.new_run_scope();
        let mut progress = Progress::default();
        let names = if names.len() > 1 && project.shares_session() {
            self.run_shared(day, &names, scope.as_mut(), &mut progress)
        } else {
            names
        };
        let id = self.round_id.clone();
        for name in &names {
            if progress.busy {
                break;
            }
            self.start_phase(name, &mut progress);
            let record = project
                .run_phase(
                    name,
                    day,
                    scope.as_mut(),
                    id.as_deref(),
                    &mut |event: &Value| self.event(event),
                )
                // One broken phase never skips or replays the independent ones.
                .unwrap_or_else(|_| broken(name));
            self.finish_phase(name, &record, &mut progress);
        }
        progress
    }

    /// Run the round in one worker that shares its logins.
    ///
    /// Each phase is recorded on the local board and in the metrics as soon as the worker reports
    /// it. Returns the phases it never reached; they then run on their own. A phase that may have
    /// started is always reported by the worker side, so nothing is replayed.
    fn run_shared(
        &mut self,
        day: &str,
        names: &[String],
        scope: Option<&mut RunScope>,
        progress: &mut Progress,
    ) -> Vec<String> {
        let project = self.project;
        let id = self.round_id.clone();
        let mut pending: VecDeque<String> = names.iter().cloned().collect();
        if let Some(first) = pending.front() {
            self.start_phase(first, progress);
        }
        let ended = project.run_round(names, day, scope, id.as_deref(), &mut |report: Report<
            '_,
        >| match report
        {
            Report::Event(event) => self.event(event),
            Report::Phase(name, record) => {
                self.next_phase(name, &record, &mut pending, progress);
            }
        });
        if ended.is_err() {
            // The phase in flight may have sent requests: report it, never run it again.
            if let Some(name) = pending.front().cloned() {
                self.next_phase(&name, &broken(&name), &mut pending, progress);
            }
        }
        if progress.busy {
            return Vec::new();
        }
        if !pending.is_empty() {
            // The worker reports every phase it began, so these never started there; the first
            // was only marked started here.
            progress.count -= 1;
        }
        pending.into()
    }

    /// A shared worker ended the phase in flight and goes on with the next one.
    fn next_phase(
        &mut self,
        name: &str,
        record: &Record,
        pending: &mut VecDeque<String>,
        progress: &mut Progress,
    ) {
        if progress.busy || pending.front().is_none_or(|current| current != name) {
            return;
        }
        pending.pop_front();
        self.finish_phase(name, record, progress);
        if let Some(next) = pending.front().filter(|_| !progress.busy) {
            self.start_phase(next, progress);
        }
    }

    fn start_phase(&mut self, name: &str, progress: &mut Progress) {
        self.event(&json!({"kind": "phase_started", "phase": name}));
        self.events = 0;
        progress.count += 1;
    }

    fn finish_phase(&mut self, name: &str, record: &Record, progress: &mut Progress) {
        let project = self.project;
        let schedule = &self.setup().schedule;
        let day = self.view_of(word(record, "game_day"));
        // The phase's own metrics show that it sent no request, so it changed nothing.
        let sent = project.phase_metrics(record);
        let sent_nothing = sent.get("actions_sent").and_then(Value::as_i64) == Some(0);
        if let Some(view) = self.views.get_mut(&day) {
            view.apply_result(&project.result_facts(record));
            if sent_nothing {
                view.keep_known();
            }
        }
        self.record_phase(name, record, "execute", &day);

        let code = project.exit_code(record);
        let busy = project.is_busy(record);
        if progress.code == 0 {
            progress.code = code;
        }
        let marked = if code == 0 {
            // A successful run covers the slot window it started in.
            !matches!(
                word(record, "execution"),
                Some("awaiting_refresh" | "already_running")
            )
        } else {
            !busy
        };
        let started = record
            .get("started_at")
            .filter(|value| !matches!(value, Value::Number(n) if n.as_f64() == Some(0.0)))
            .and_then(|value| schedule.local_value(value))
            .unwrap_or_else(|| (self.clock)());
        if marked {
            if let Some(view) = self.views.get_mut(&day) {
                view.mark_slot(name, &started, code != 0);
            }
        }
        self.publish(&day, false);
        // Yield to a manual command instead of competing for the account.
        progress.busy |= busy;
    }
}

/// The fixed plan, before any worker has reported.
fn empty_plan() -> Value {
    json!({"kind": "plan", "plan": {"full_checklist_summary": {"goals": {}}}})
}

/// The record of a phase the project could not run to its end.
fn broken(phase: &str) -> Record {
    fields(json!({
        "command": phase,
        "execution": "failed",
        "failure_stage": "execute",
        "error_type": "RunnerError",
        "exit_code": null,
    }))
}

fn fields(value: Value) -> Record {
    match value {
        Value::Object(fields) => fields,
        _ => Record::new(),
    }
}

fn word<'r>(record: &'r Record, key: &str) -> Option<&'r str> {
    record.get(key).and_then(Value::as_str)
}

/// A fixed lower-case code: no free text gets into the metrics.
fn code_word(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|text| {
        text.len() <= MAX_CODE
            && text.bytes().any(|byte| byte != b'_')
            && text
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    })
}

fn milliseconds(start: &ZonedDateTime, end: &ZonedDateTime) -> Option<i64> {
    let elapsed = end.timestamp().duration_since(start.timestamp());
    i64::try_from(elapsed.as_millis()).ok()
}

fn nanoseconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
