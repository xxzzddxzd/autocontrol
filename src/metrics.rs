//! Operational metrics: what happened in each phase and round, and how healthy a project is.
//! Port of `autocontrol/metrics.py`; both read and write the same database.
//!
//! Recorded with fixed numeric or enumerated columns only. Metrics are for people and for
//! admission review; execution never reads them.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use jiff::SignedDuration;
use jiff::civil::Date;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, Row, params_from_iter};
use serde::{Serialize, Serializer};
use serde_json::{Map, Number, Value};

use crate::database;

/// Standard operational metrics recorded per phase run.
pub const ACTION_METRICS: &[&str] = &[
    "actions_sent",
    "actions_confirmed",
    "actions_failed",
    "actions_unconfirmed",
    "reads",
    "retries",
    "sessions",
];

const PHASE_COLUMNS: &[&str] = &[
    "project",
    "round_id",
    "service_day",
    "phase",
    "mode",
    "started_at",
    "finished_at",
    "duration_ms",
    "exit_code",
    "execution",
    "failure_stage",
    "error_type",
    "timed_out",
    "busy",
    "tasks_total",
    "tasks_complete",
    "tasks_failed",
    "tasks_unavailable",
    "tasks_blocked",
    "tasks_waiting",
    "actions_sent",
    "actions_confirmed",
    "actions_failed",
    "actions_unconfirmed",
    "reads",
    "retries",
    "sessions",
    "events",
    "events_rejected",
    "protocol_violations",
    "result_valid",
];
const ROUND_COLUMNS: &[&str] = &[
    "project",
    "round_id",
    "service_day",
    "mode",
    "started_at",
    "finished_at",
    "duration_ms",
    "code",
    "status",
    "phases",
    "delivery_status",
    "delivery_error",
    "initial_delivery_ms",
];
/// Every other column holds whole numbers.
const TEXT_COLUMNS: &[&str] = &[
    "project",
    "round_id",
    "service_day",
    "phase",
    "mode",
    "started_at",
    "finished_at",
    "execution",
    "failure_stage",
    "error_type",
    "status",
    "delivery_status",
    "delivery_error",
];
/// Columns added to `task_days` after it first shipped (older rows hold NULL).
const TASK_DAY_EXTRAS: &[&str] = &["done", "fail_streak"];
const MAX_TEXT: usize = 64;

const FAILED_EXECUTIONS: &[&str] = &["failed", "timeout", "unverified"];
const DELIVERED: &[&str] = &[
    "sent",
    "unchanged",
    "stale_ignored",
    "local",
    "quota_paused",
];

/// What an indicator must hold.
#[derive(Debug, Clone, Copy)]
enum Rule {
    AtLeast(f64),
    AtMost(f64),
    Below(f64),
}

impl Rule {
    fn holds(self, value: f64) -> bool {
        match self {
            Self::AtLeast(target) => value >= target,
            Self::AtMost(target) => value <= target,
            Self::Below(target) => value < target,
        }
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AtLeast(target) => write!(f, ">= {target}"),
            Self::AtMost(target) => write!(f, "<= {target}"),
            Self::Below(target) => write!(f, "< {target}"),
        }
    }
}

/// Admission and operation targets, see `docs/接入规范.md`.
const THRESHOLDS: [(&str, Rule, &str); 8] = [
    ("phase_success_rate", Rule::AtLeast(0.95), "阶段成功率"),
    ("timeout_rate", Rule::AtMost(0.02), "阶段超时率"),
    ("protocol_violations", Rule::AtMost(0.0), "协议违规次数"),
    (
        "p95_duration_ratio",
        Rule::AtMost(0.8),
        "P95 耗时 / 超时上限",
    ),
    (
        "unconfirmed_action_rate",
        Rule::AtMost(0.01),
        "未确认请求占比",
    ),
    ("delivery_success_rate", Rule::AtLeast(0.99), "卡片送达率"),
    (
        "consecutive_failed_rounds",
        Rule::Below(3.0),
        "连续失败轮次",
    ),
    ("task_failure_streak", Rule::Below(3.0), "任务连续失败轮次"),
];

#[derive(Debug)]
pub enum MetricsError {
    Io(io::Error),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for MetricsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "metrics file: {error}"),
            Self::Sqlite(error) => write!(f, "metrics database: {error}"),
        }
    }
}

impl std::error::Error for MetricsError {}

impl From<io::Error> for MetricsError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for MetricsError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// A task's latest state of a day.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskDay {
    pub status: String,
    /// The card's verdict: 1 done, 0 not done, -1 not counted.
    pub done: Option<i64>,
    pub fail_streak: Option<u64>,
}

/// Indicators of a set of phase runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhaseStats {
    pub runs: usize,
    pub success_rate: Option<f64>,
    pub timeout_rate: Option<f64>,
    pub avg_ms: Option<i64>,
    pub p95_ms: Option<i64>,
    pub p95_duration_ratio: Option<f64>,
    pub protocol_violations: Option<i64>,
    pub actions_sent: i64,
    pub actions_confirmed: Option<i64>,
    pub actions_unconfirmed: Option<i64>,
    pub unconfirmed_action_rate: Option<f64>,
    /// Most frequent first.
    #[serde(serialize_with = "as_map")]
    pub failure_stages: Vec<(String, usize)>,
}

/// How often a task got done.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TaskStats {
    pub days: i64,
    pub complete: i64,
    pub completion_rate: Option<f64>,
    /// Today is not over yet: not a missed day.
    #[serde(skip_serializing_if = "is_false")]
    pub open_today: bool,
}

/// An indicator against its target; `ok` is `None` without data.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Check {
    pub indicator: &'static str,
    pub title: &'static str,
    pub value: Option<Number>,
    pub target: String,
    pub ok: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub project: String,
    pub days: u32,
    pub since: String,
    pub rounds: usize,
    pub last_success_at: Option<String>,
    /// In the order the phases first ran.
    #[serde(serialize_with = "as_map")]
    pub phases: Vec<(String, PhaseStats)>,
    pub overall: PhaseStats,
    pub observe: PhaseStats,
    pub tasks: BTreeMap<String, TaskStats>,
    /// Rounds in a row each task is failing now, longest first.
    #[serde(serialize_with = "as_map")]
    pub task_streaks: Vec<(String, i64)>,
    #[serde(serialize_with = "as_map")]
    pub indicators: Vec<(&'static str, Option<Number>)>,
    pub checks: Vec<Check>,
    pub healthy: bool,
}

fn as_map<K, V, S>(rows: &[(K, V)], serializer: S) -> Result<S::Ok, S::Error>
where
    K: Serialize,
    V: Serialize,
    S: Serializer,
{
    serializer.collect_map(rows.iter().map(|(key, value)| (key, value)))
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Thread-safe access to one project's metrics.
#[derive(Debug)]
pub struct MetricsStore {
    path: PathBuf,
    /// One connection at a time.
    turn: Mutex<()>,
}

impl MetricsStore {
    /// Open the database, creating it for its owner only.
    pub fn open(path: &Path) -> Result<Self, MetricsError> {
        database::prepare(path)?;
        let store = Self {
            path: path.to_owned(),
            turn: Mutex::new(()),
        };
        store.with(|db| {
            for (table, columns) in [("phase_runs", PHASE_COLUMNS), ("rounds", ROUND_COLUMNS)] {
                let columns: Vec<String> = columns
                    .iter()
                    .map(|name| {
                        let text = TEXT_COLUMNS.contains(name);
                        format!("{name} {}", if text { "TEXT" } else { "INTEGER" })
                    })
                    .collect();
                let columns = columns.join(", ");
                db.execute(
                    &format!("CREATE TABLE IF NOT EXISTS {table} ({columns})"),
                    (),
                )?;
            }
            db.execute(
                "CREATE TABLE IF NOT EXISTS task_days (project TEXT NOT NULL, \
                 service_day TEXT NOT NULL, task_id TEXT NOT NULL, status TEXT NOT NULL, \
                 updated_at TEXT NOT NULL, PRIMARY KEY (project, service_day, task_id))",
                (),
            )?;
            let present: Vec<String> = {
                let mut statement = db.prepare("PRAGMA table_info(task_days)")?;
                let names = statement.query_map((), |row| row.get(1))?;
                names.collect::<rusqlite::Result<_>>()?
            };
            for name in TASK_DAY_EXTRAS {
                if !present.iter().any(|known| known == name) {
                    db.execute(
                        &format!("ALTER TABLE task_days ADD COLUMN {name} INTEGER"),
                        (),
                    )?;
                }
            }
            Ok(())
        })?;
        Ok(store)
    }

    fn with<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, MetricsError> {
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let mut db = Connection::open(&self.path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(work(&mut db)?)
    }

    fn insert(
        &self,
        table: &str,
        columns: &[&str],
        row: &Map<String, Value>,
    ) -> Result<(), MetricsError> {
        let sql = format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            columns.join(","),
            vec!["?"; columns.len()].join(","),
        );
        let values = columns.iter().map(|name| clean(row.get(*name)));
        self.with(|db| db.execute(&sql, params_from_iter(values)).map(drop))
    }

    /// Record a phase run. Fields that are no column are left out.
    pub fn record_phase(&self, row: &Map<String, Value>) -> Result<(), MetricsError> {
        self.insert("phase_runs", PHASE_COLUMNS, row)
    }

    /// Record a round. Fields that are no column are left out.
    pub fn record_round(&self, row: &Map<String, Value>) -> Result<(), MetricsError> {
        self.insert("rounds", ROUND_COLUMNS, row)
    }

    /// Record each task's latest state of the day.
    pub fn record_task_days(
        &self,
        project: &str,
        service_day: &str,
        tasks: &BTreeMap<String, TaskDay>,
        when: &str,
    ) -> Result<(), MetricsError> {
        self.with(|db| {
            let change = db.transaction()?;
            {
                let mut statement = change.prepare(
                    "INSERT INTO task_days (project, service_day, task_id, status, updated_at, \
                     done, fail_streak) VALUES (?1,?2,?3,?4,?5,?6,?7) \
                     ON CONFLICT(project,service_day,task_id) DO UPDATE SET \
                     status=excluded.status, updated_at=excluded.updated_at, \
                     done=excluded.done, fail_streak=excluded.fail_streak",
                )?;
                for (task, day) in tasks {
                    let done = day.done.filter(|done| (-1..=1).contains(done));
                    let streak = day
                        .fail_streak
                        .and_then(|streak| i64::try_from(streak).ok());
                    statement.execute((
                        project,
                        service_day,
                        task,
                        &day.status,
                        when,
                        done,
                        streak,
                    ))?;
                }
            }
            change.commit()
        })
    }

    /// `(phase, started_at)` of the day's execute runs of `phases` that exited with 0.
    pub fn successful_starts(
        &self,
        project: &str,
        service_day: &str,
        phases: &[&str],
    ) -> Result<Vec<(String, String)>, MetricsError> {
        if phases.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT phase, started_at FROM phase_runs WHERE project=? AND service_day=? \
             AND mode='execute' AND exit_code=0 AND phase IN ({})",
            vec!["?"; phases.len()].join(","),
        );
        let values = [project, service_day]
            .into_iter()
            .chain(phases.iter().copied());
        self.with(|db| {
            let mut statement = db.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(values), |row| {
                Ok(text(row, "phase")?.zip(text(row, "started_at")?))
            })?;
            let found: rusqlite::Result<Vec<_>> = rows.collect();
            Ok(found?.into_iter().flatten().collect())
        })
    }

    fn rows<T>(
        &self,
        table: &str,
        project: &str,
        since: &str,
        read: fn(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, MetricsError> {
        let sql =
            format!("SELECT * FROM {table} WHERE project=?1 AND service_day>=?2 ORDER BY rowid");
        self.with(|db| {
            let mut statement = db.prepare(&sql)?;
            let rows = statement.query_map((project, since), read)?;
            rows.collect()
        })
    }

    /// Indicators over the last `days` service days, with threshold checks. `phase_timeout` is
    /// in seconds.
    pub fn report(
        &self,
        project: &str,
        days: u32,
        today: Date,
        phase_timeout: Option<f64>,
    ) -> Result<Report, MetricsError> {
        let back = SignedDuration::from_hours(24 * (i64::from(days) - 1));
        let since = today.saturating_sub(back).to_string();
        let today = today.to_string();
        let runs = self.rows("phase_runs", project, &since, PhaseRun::read)?;
        let rounds = self.rows("rounds", project, &since, Round::read)?;
        let recorded = self.rows("task_days", project, &since, Recorded::read)?;

        let of_mode = |mode: &str| -> Vec<&PhaseRun> {
            runs.iter()
                .filter(|run| run.mode.as_deref() == Some(mode) && !run.busy)
                .collect()
        };
        let executed = of_mode("execute");
        let mut by_phase: Vec<(String, Vec<&PhaseRun>)> = Vec::new();
        for run in &executed {
            match by_phase.iter_mut().find(|(phase, _)| *phase == run.phase) {
                Some((_, found)) => found.push(run),
                None => by_phase.push((run.phase.clone(), vec![run])),
            }
        }
        let phases = by_phase
            .into_iter()
            .map(|(phase, runs)| (phase, phase_stats(&runs, phase_timeout)))
            .collect();
        let overall = phase_stats(&executed, phase_timeout);
        let observe = phase_stats(&of_mode("observe"), None);

        let failed_rounds = rounds
            .iter()
            .rev()
            .filter(|round| !round.is_busy())
            .take_while(|round| round.failed())
            .count();
        let deliveries: Vec<&str> = rounds
            .iter()
            .filter_map(|round| round.delivery_status.as_deref())
            .collect();
        let delivered = deliveries
            .iter()
            .filter(|status| DELIVERED.contains(status))
            .count();
        let last_success_at = rounds
            .iter()
            .rev()
            .find(|round| !round.is_busy() && !round.failed())
            .and_then(|round| round.finished_at.clone());
        let (tasks, task_streaks) = task_stats(&recorded, &today);
        let longest = task_streaks.first().map_or(0, |(_, streak)| *streak);

        let real = |value: Option<f64>| value.and_then(Number::from_f64);
        // In the order of the thresholds.
        let values: [Option<Number>; THRESHOLDS.len()] = [
            real(overall.success_rate),
            real(overall.timeout_rate),
            overall.protocol_violations.map(Number::from),
            real(overall.p95_duration_ratio),
            real(overall.unconfirmed_action_rate),
            real(rate(delivered as i64, deliveries.len() as i64)),
            Some(Number::from(failed_rounds)),
            (!recorded.is_empty()).then(|| Number::from(longest)),
        ];
        let checks: Vec<Check> = THRESHOLDS
            .iter()
            .zip(&values)
            .map(|((indicator, rule, title), value)| Check {
                indicator,
                title,
                value: value.clone(),
                target: rule.to_string(),
                ok: value
                    .as_ref()
                    .and_then(Number::as_f64)
                    .map(|value| rule.holds(value)),
            })
            .collect();
        let indicators = THRESHOLDS
            .iter()
            .zip(values)
            .map(|((indicator, _, _), value)| (*indicator, value))
            .collect();
        Ok(Report {
            project: project.to_owned(),
            days,
            since,
            rounds: rounds.len(),
            last_success_at,
            phases,
            overall,
            observe,
            tasks,
            task_streaks,
            indicators,
            healthy: checks.iter().all(|check| check.ok != Some(false)),
            checks,
        })
    }
}

/// A field as it is stored: whole or finite numbers, flags as 0 or 1, short texts.
fn clean(value: Option<&Value>) -> Sql {
    match value {
        Some(Value::Bool(flag)) => Sql::Integer(i64::from(*flag)),
        Some(Value::Number(number)) => match (number.as_i64(), number.as_f64()) {
            (Some(whole), _) => Sql::Integer(whole),
            (None, Some(real)) => Sql::Real(real),
            (None, None) => Sql::Null,
        },
        Some(Value::String(text)) => Sql::Text(text.chars().take(MAX_TEXT).collect()),
        _ => Sql::Null,
    }
}

fn text(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<String>> {
    Ok(match row.get::<_, Sql>(name)? {
        Sql::Text(text) => Some(text),
        _ => None,
    })
}

fn integer(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<i64>> {
    Ok(match row.get::<_, Sql>(name)? {
        Sql::Integer(number) => Some(number),
        _ => None,
    })
}

fn flag(row: &Row<'_>, name: &str) -> rusqlite::Result<bool> {
    Ok(integer(row, name)?.is_some_and(|number| number != 0))
}

struct PhaseRun {
    phase: String,
    mode: Option<String>,
    busy: bool,
    duration_ms: Option<i64>,
    exit_code: Option<i64>,
    execution: Option<String>,
    failure_stage: Option<String>,
    timed_out: bool,
    sent: Option<i64>,
    confirmed: Option<i64>,
    failed: Option<i64>,
    unconfirmed: Option<i64>,
    violations: i64,
}

impl PhaseRun {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            phase: text(row, "phase")?.unwrap_or_default(),
            mode: text(row, "mode")?,
            busy: flag(row, "busy")?,
            duration_ms: integer(row, "duration_ms")?,
            exit_code: integer(row, "exit_code")?,
            execution: text(row, "execution")?,
            failure_stage: text(row, "failure_stage")?.filter(|stage| !stage.is_empty()),
            timed_out: flag(row, "timed_out")?,
            sent: integer(row, "actions_sent")?,
            confirmed: integer(row, "actions_confirmed")?,
            failed: integer(row, "actions_failed")?,
            unconfirmed: integer(row, "actions_unconfirmed")?,
            violations: integer(row, "protocol_violations")?.unwrap_or(0)
                + integer(row, "events_rejected")?.unwrap_or(0),
        })
    }

    fn succeeded(&self) -> bool {
        let execution = self.execution.as_deref();
        self.exit_code == Some(0)
            && !execution.is_some_and(|execution| FAILED_EXECUTIONS.contains(&execution))
    }

    /// The run counted what became of its requests, not only what it sent.
    fn has_receipts(&self) -> bool {
        self.confirmed.is_some() || self.failed.is_some() || self.unconfirmed.is_some()
    }

    /// Unconfirmed requests; derived when only the other receipts are counted.
    fn unconfirmed(&self) -> i64 {
        self.unconfirmed.unwrap_or_else(|| {
            let known = self.confirmed.unwrap_or(0) + self.failed.unwrap_or(0);
            (self.sent.unwrap_or(0) - known).max(0)
        })
    }
}

struct Round {
    code: Option<i64>,
    status: Option<String>,
    delivery_status: Option<String>,
    finished_at: Option<String>,
}

impl Round {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            code: integer(row, "code")?,
            status: text(row, "status")?,
            delivery_status: text(row, "delivery_status")?,
            finished_at: text(row, "finished_at")?,
        })
    }

    fn is_busy(&self) -> bool {
        self.status.as_deref() == Some("busy")
    }

    fn failed(&self) -> bool {
        self.code.is_some_and(|code| code != 0)
    }
}

struct Recorded {
    task: String,
    day: String,
    status: String,
    done: Option<i64>,
    fail_streak: Option<i64>,
}

impl Recorded {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            task: text(row, "task_id")?.unwrap_or_default(),
            day: text(row, "service_day")?.unwrap_or_default(),
            status: text(row, "status")?.unwrap_or_default(),
            done: integer(row, "done")?,
            fail_streak: integer(row, "fail_streak")?,
        })
    }
}

/// Each task's completion, and the tasks that are failing now with their rounds in a row.
fn task_stats(
    recorded: &[Recorded],
    today: &str,
) -> (BTreeMap<String, TaskStats>, Vec<(String, i64)>) {
    let mut stats: BTreeMap<String, TaskStats> = BTreeMap::new();
    // Each task's row of its latest day, in the order the tasks first came.
    let mut latest: Vec<&Recorded> = Vec::new();
    let mut places: HashMap<&str, usize> = HashMap::new();
    for row in recorded {
        let done = match (row.done, row.status.as_str()) {
            (Some(done), _) => done,
            // Recorded before the card's verdict was kept.
            (None, "closed" | "unsupported") => continue,
            (None, status) => i64::from(status == "complete"),
        };
        match places.get(row.task.as_str()) {
            Some(&place) => {
                if row.day >= latest[place].day {
                    latest[place] = row;
                }
            }
            None => {
                places.insert(&row.task, latest.len());
                latest.push(row);
            }
        }
        if done < 0 {
            continue; // no flow, a missed window or not on the card
        }
        let entry = stats.entry(row.task.clone()).or_default();
        if row.day == today && done == 0 {
            entry.open_today = true;
        } else {
            entry.days += 1;
            entry.complete += done;
        }
    }
    for entry in stats.values_mut() {
        entry.completion_rate = rate(entry.complete, entry.days);
    }
    let mut streaks: Vec<(String, i64)> = latest
        .into_iter()
        .filter(|row| row.status == "failed")
        .filter_map(|row| {
            Some((
                row.task.clone(),
                row.fail_streak.filter(|streak| *streak > 0)?,
            ))
        })
        .collect();
    streaks.sort_by_key(|(_, streak)| -streak);
    (stats, streaks)
}

fn phase_stats(runs: &[&PhaseRun], timeout: Option<f64>) -> PhaseStats {
    let count = runs.len() as i64;
    let mut durations: Vec<i64> = runs.iter().filter_map(|run| run.duration_ms).collect();
    durations.sort_unstable();
    let succeeded = runs.iter().filter(|run| run.succeeded()).count() as i64;
    let timeouts = runs.iter().filter(|run| run.timed_out).count() as i64;
    let total = |field: fn(&PhaseRun) -> i64| runs.iter().map(|run| field(run)).sum::<i64>();
    let sent = total(|run| run.sent.unwrap_or(0));
    // Receipts are known only for runs that count them at all; a run that reports nothing but
    // what it sent leaves the unconfirmed share unknown.
    let counted: Vec<&PhaseRun> = runs
        .iter()
        .copied()
        .filter(|run| run.has_receipts())
        .collect();
    let counted_sent: i64 = counted.iter().map(|run| run.sent.unwrap_or(0)).sum();
    let unconfirmed: i64 = counted.iter().map(|run| run.unconfirmed()).sum();
    let known = !counted.is_empty() || sent == 0;
    let p95 = percentile(&durations, 0.95);

    let mut failure_stages: Vec<(String, usize)> = Vec::new();
    for stage in runs.iter().filter_map(|run| run.failure_stage.as_deref()) {
        match failure_stages.iter_mut().find(|(known, _)| known == stage) {
            Some((_, count)) => *count += 1,
            None => failure_stages.push((stage.to_owned(), 1)),
        }
    }
    failure_stages.sort_by_key(|(_, count)| std::cmp::Reverse(*count));

    PhaseStats {
        runs: runs.len(),
        success_rate: rate(succeeded, count),
        timeout_rate: rate(timeouts, count),
        avg_ms: (!durations.is_empty())
            .then(|| durations.iter().sum::<i64>() / durations.len() as i64),
        p95_ms: p95,
        p95_duration_ratio: p95
            .zip(timeout.filter(|timeout| *timeout != 0.0))
            .map(|(p95, timeout)| four_digits(p95 as f64 / (timeout * 1000.0))),
        protocol_violations: (count > 0).then(|| total(|run| run.violations)),
        actions_sent: sent,
        actions_confirmed: known.then(|| total(|run| run.confirmed.unwrap_or(0))),
        actions_unconfirmed: known.then_some(unconfirmed),
        unconfirmed_action_rate: rate(unconfirmed, counted_sent),
        failure_stages,
    }
}

/// The value below which `fraction` of the sorted values lie.
fn percentile(sorted: &[i64], fraction: f64) -> Option<i64> {
    let place = (fraction * sorted.len() as f64).ceil() as usize;
    let index = place.saturating_sub(1).min(sorted.len().checked_sub(1)?);
    Some(sorted[index])
}

fn rate(part: i64, whole: i64) -> Option<f64> {
    (whole != 0).then(|| four_digits(part as f64 / whole as f64))
}

/// Rounded to four decimal digits from the exact value, as Python's `round` does.
fn four_digits(value: f64) -> f64 {
    format!("{value:.4}").parse().unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use jiff::civil::date;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const TODAY: &str = "2026-11-17";

    fn open(directory: &TempDir) -> MetricsStore {
        MetricsStore::open(&directory.path().join("m.sqlite3")).unwrap()
    }

    fn phase(store: &MetricsStore, day: &str, changes: Value) {
        let mut row = json!({
            "project": "p", "round_id": "r", "service_day": day, "phase": "daily",
            "mode": "execute", "started_at": "s", "duration_ms": 1000, "exit_code": 0,
            "execution": "complete", "timed_out": false, "busy": false, "actions_sent": 10,
            "actions_confirmed": 10, "actions_unconfirmed": 0, "events": 3,
            "events_rejected": 0, "protocol_violations": 0, "result_valid": true,
            "not_a_column": "x",
        });
        let changes = changes.as_object().unwrap().clone();
        row.as_object_mut().unwrap().extend(changes);
        store.record_phase(row.as_object().unwrap()).unwrap();
    }

    fn days(store: &MetricsStore, day: &str, tasks: &[(&str, &str, Option<i64>, Option<u64>)]) {
        let tasks = tasks
            .iter()
            .map(|(task, status, done, fail_streak)| {
                let day = TaskDay {
                    status: (*status).to_owned(),
                    done: *done,
                    fail_streak: *fail_streak,
                };
                ((*task).to_owned(), day)
            })
            .collect();
        store.record_task_days("p", day, &tasks, "x").unwrap();
    }

    fn report(store: &MetricsStore) -> Report {
        store
            .report("p", 7, date(2026, 11, 17), Some(60.0))
            .unwrap()
    }

    fn check(report: &Report, indicator: &str) -> Option<bool> {
        let found = report
            .checks
            .iter()
            .find(|check| check.indicator == indicator);
        found.unwrap().ok
    }

    #[test]
    fn indicators_are_checked_against_their_targets() {
        let directory = TempDir::new().unwrap();
        let store = open(&directory);
        for index in 0..18 {
            phase(&store, TODAY, json!({"duration_ms": 1000 + index}));
        }
        phase(
            &store,
            TODAY,
            json!({"execution": "timeout", "exit_code": null, "timed_out": true, "duration_ms": 60000}),
        );
        phase(
            &store,
            TODAY,
            json!({
                "execution": "failed", "exit_code": 1, "failure_stage": "connect",
                "actions_unconfirmed": 1,
            }),
        );
        // Not counted: the account was busy, and a run outside the days asked for.
        phase(
            &store,
            TODAY,
            json!({"busy": true, "execution": "busy", "exit_code": 2}),
        );
        phase(&store, "2026-11-10", json!({}));
        for code in [0, 1, 1, 1] {
            let round = json!({
                "project": "p", "service_day": TODAY, "mode": "execute", "code": code,
                "status": "finished", "delivery_status": "sent",
                "finished_at": format!("2026-11-17T0{code}:00"),
            });
            store.record_round(round.as_object().unwrap()).unwrap();
        }

        let report = report(&store);
        let (name, daily) = &report.phases[0];
        assert_eq!((name.as_str(), daily.runs), ("daily", 20));
        assert_eq!(daily.success_rate, Some(0.9));
        assert_eq!(daily.timeout_rate, Some(0.05));
        assert_eq!(daily.p95_ms, Some(1017));
        assert_eq!(daily.failure_stages, [("connect".to_owned(), 1)]);
        assert_eq!(daily.unconfirmed_action_rate, Some(0.005));
        assert_eq!(report.since, "2026-11-11");
        assert_eq!(report.rounds, 4);
        assert_eq!(report.last_success_at.as_deref(), Some("2026-11-17T00:00"));
        assert_eq!(check(&report, "phase_success_rate"), Some(false));
        assert_eq!(check(&report, "timeout_rate"), Some(false));
        assert_eq!(check(&report, "protocol_violations"), Some(true));
        assert_eq!(check(&report, "delivery_success_rate"), Some(true));
        assert_eq!(check(&report, "consecutive_failed_rounds"), Some(false));
        assert_eq!(check(&report, "task_failure_streak"), None);
        assert!(!report.healthy);
        assert_eq!(report.checks[0].target, ">= 0.95");
        assert_eq!(report.checks[6].target, "< 3");
        assert_eq!(report.checks[6].value, Some(Number::from(3)));
    }

    #[test]
    fn an_empty_store_reports_no_data() {
        let directory = TempDir::new().unwrap();
        let store = open(&directory);
        let report = report(&store);
        assert!(report.rounds == 0 && report.healthy);
        for check in &report.checks {
            let expected = (check.indicator == "consecutive_failed_rounds").then_some(true);
            assert_eq!(check.ok, expected, "{}", check.indicator);
        }
        let mode = fs::metadata(&store.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_unconfirmed_share_needs_receipts() {
        let directory = TempDir::new().unwrap();
        let store = open(&directory);
        // A worker that counts only what it sent: the share is unknown, not 0.
        phase(
            &store,
            TODAY,
            json!({"actions_confirmed": null, "actions_unconfirmed": null}),
        );
        let first = report(&store);
        assert_eq!(first.overall.unconfirmed_action_rate, None);
        assert_eq!(first.overall.actions_confirmed, None);
        assert_eq!(first.overall.actions_unconfirmed, None);
        assert_eq!(check(&first, "unconfirmed_action_rate"), None);
        // Confirmations without an unconfirmed count: the rest of what was sent.
        phase(
            &store,
            TODAY,
            json!({"actions_confirmed": 8, "actions_unconfirmed": null}),
        );
        let second = report(&store);
        assert_eq!(second.overall.actions_unconfirmed, Some(2));
        assert_eq!(second.overall.unconfirmed_action_rate, Some(0.2));
    }

    #[test]
    fn completion_follows_the_card_and_streaks_name_the_failing_tasks() {
        let directory = TempDir::new().unwrap();
        let store = open(&directory);
        days(
            &store,
            "2026-11-16",
            &[
                ("arena", "failed", Some(0), Some(1)),
                ("boss", "failed", Some(0), Some(4)),
                ("dispatch", "waiting", Some(1), None), // done for today on the card
                ("shop", "unsupported", Some(-1), None), // not counted
            ],
        );
        days(
            &store,
            TODAY,
            &[
                ("arena", "failed", Some(0), Some(2)),
                ("boss", "complete", Some(1), None),
                ("dispatch", "waiting", Some(0), None),
            ],
        );
        let first = report(&store);
        let stats = |days, complete, completion_rate, open_today| TaskStats {
            days,
            complete,
            completion_rate,
            open_today,
        };
        // Today's unfinished state is not a missed day yet.
        assert_eq!(first.tasks["dispatch"], stats(1, 1, Some(1.0), true));
        assert_eq!(first.tasks["boss"], stats(2, 1, Some(0.5), false));
        assert!(!first.tasks.contains_key("shop"));
        // Only a task failing now counts; boss recovered today.
        assert_eq!(first.task_streaks, [("arena".to_owned(), 2)]);
        assert_eq!(check(&first, "task_failure_streak"), Some(true));
        // The last state of the day wins.
        days(&store, TODAY, &[("arena", "failed", Some(0), Some(3))]);
        let second = report(&store);
        assert_eq!(second.task_streaks, [("arena".to_owned(), 3)]);
        assert_eq!(check(&second, "task_failure_streak"), Some(false));
    }

    #[test]
    fn an_older_store_gains_the_new_columns() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("m.sqlite3");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE task_days (project TEXT NOT NULL, service_day TEXT NOT NULL,
                task_id TEXT NOT NULL, status TEXT NOT NULL, updated_at TEXT NOT NULL,
                PRIMARY KEY (project, service_day, task_id));
             INSERT INTO task_days VALUES ('p', '2026-11-16', 'a', 'unsupported', 'x');
             INSERT INTO task_days VALUES ('p', '2026-11-16', 'b', 'waiting', 'x');",
        )
        .unwrap();
        drop(old);
        let store = open(&directory);
        days(&store, TODAY, &[("b", "waiting", Some(1), None)]);
        // Old rows keep the old reading: only complete counts, no flow is skipped.
        let tasks = report(&store).tasks;
        assert_eq!(tasks.len(), 1);
        assert_eq!((tasks["b"].days, tasks["b"].complete), (2, 1));
    }

    #[test]
    fn only_successful_runs_that_acted_cover_a_slot() {
        let directory = TempDir::new().unwrap();
        let store = open(&directory);
        phase(&store, TODAY, json!({"started_at": "one"}));
        phase(&store, TODAY, json!({"started_at": "two", "exit_code": 1}));
        phase(
            &store,
            TODAY,
            json!({"started_at": "three", "mode": "observe"}),
        );
        phase(&store, TODAY, json!({"started_at": null}));
        phase(
            &store,
            TODAY,
            json!({"started_at": "four", "phase": "shop"}),
        );
        let starts = |phases: &[&str]| store.successful_starts("p", TODAY, phases).unwrap();
        assert_eq!(starts(&["daily"]), [("daily".to_owned(), "one".to_owned())]);
        assert_eq!(starts(&["daily", "shop"]).len(), 2);
        assert!(starts(&[]).is_empty());
    }

    #[test]
    fn fields_are_stored_in_a_fixed_form() {
        let stored = |value: Value| clean(Some(&value));
        assert_eq!(stored(json!(true)), Sql::Integer(1));
        assert_eq!(stored(json!(7)), Sql::Integer(7));
        assert_eq!(stored(json!(1.5)), Sql::Real(1.5));
        assert_eq!(stored(json!("字".repeat(70))), Sql::Text("字".repeat(64)));
        assert_eq!(stored(json!([1])), Sql::Null);
        assert_eq!(clean(None), Sql::Null);
        assert_eq!(four_digits(0.03125), 0.0312); // a tie goes to the even digit
        assert_eq!(four_digits(2.0 / 3.0), 0.6667);
    }
}
