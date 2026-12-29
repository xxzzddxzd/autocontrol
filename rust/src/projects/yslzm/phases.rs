//! Runs yslzm's worker and archives the fixed fields of what it reports.
//!
//! Port of `autocontrol/projects/yslzm/phases.py`. The worker is `main.py` in the yslzm checkout.
//! What it prints stays in memory; only the summarized record is saved. A phase is never run again
//! because its result could not be read or stored.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use jiff::ZonedDateTime;
use jiff::civil::Date;
use serde_json::{Value, json};

use super::fields::{Fields, is, set, whole};
use super::states::ERROR_TYPES;
use super::summary::summarize;
use super::words::has;
use crate::board::projection::iso;
use crate::projects::{
    OnEvent, OnReport, Record, Report, RoundAborted, RunScope, Setup, UnknownPhase, os_error_name,
};
use crate::protocol::ascii_json_len;
use crate::storage;
use crate::worker::{Job, Sinks, WorkerError, last_json_line, parse_object, run_streamed};

/// What `main.py` can be asked to run.
pub const COMMANDS: [&str; 6] = [
    "auto",
    "daily",
    "cardbook",
    "craft",
    "wardrobe",
    "activities",
];
const PROGRESS_ENV: &str = "YSLZM_PROGRESS_FD";
const MAX_SUMMARY_BYTES: usize = 2 * 1024 * 1024;
const MAX_SCOPE_BYTES: usize = 128 * 1024;
const MAX_TARGETS: usize = 2048;
const MAX_TARGET_TEXT: usize = 4096;
/// The requests sent this round that got no result.
const TARGETS: &str = "uncertain_targets";

/// The scope is not one the worker takes.
struct BadScope;

pub fn new_run_scope() -> RunScope {
    let mut scope = RunScope::new();
    set(&mut scope, TARGETS, json!([]));
    scope
}

/// The targets of a scope; `None` when it is not a valid one.
fn scope_rows(scope: &Fields) -> Option<&[Value]> {
    if scope.keys().any(|key| key != TARGETS) {
        return None;
    }
    let rows = match scope.get(TARGETS) {
        Some(rows) => rows.as_array()?.as_slice(),
        None => &[],
    };
    let plain = |item: &Value| match item {
        Value::String(text) => text.chars().count() <= MAX_TARGET_TEXT,
        Value::Number(number) => number.is_i64() || number.is_u64(),
        _ => false,
    };
    let valid = |row: &Value| {
        row.as_array()
            .is_some_and(|row| (1..=8).contains(&row.len()) && row.iter().all(plain))
    };
    (rows.len() <= MAX_TARGETS && rows.iter().all(valid)).then_some(rows)
}

/// Add the targets a worker reports to those of the round. Their order means nothing.
fn merge_run_scope(run_scope: Option<&mut RunScope>, summary: Option<&Fields>) {
    let reported = summary
        .and_then(|summary| summary.get("run_scope"))
        .and_then(Value::as_object);
    let (Some(run_scope), Some(reported)) = (run_scope, reported) else {
        return;
    };
    let (Some(known), Some(new)) = (scope_rows(run_scope), scope_rows(reported)) else {
        return;
    };
    let merged: BTreeMap<String, Value> = known
        .iter()
        .chain(new)
        .map(|row| (row.to_string(), row.clone()))
        .collect();
    if merged.len() <= MAX_TARGETS {
        let merged: Vec<Value> = merged.into_values().collect();
        set(run_scope, TARGETS, merged);
    }
}

/// What the worker reads from its standard input.
fn scope_input(run_scope: Option<&RunScope>) -> Result<Option<Vec<u8>>, BadScope> {
    let Some(run_scope) = run_scope else {
        return Ok(None);
    };
    let input = json!({ TARGETS: scope_rows(run_scope).ok_or(BadScope)? });
    if ascii_json_len(&input) > MAX_SCOPE_BYTES {
        return Err(BadScope);
    }
    Ok(Some(input.to_string().into_bytes()))
}

fn command_line(setup: &Setup, command: &[&str], day: &str, with_scope: bool) -> Vec<String> {
    let mut argv = vec![setup.python.as_str(), "-B", "-u", "main.py"];
    argv.extend(command);
    argv.extend(["--not-before-game-day", day, "--scheduled-result"]);
    if with_scope {
        argv.push("--invocation-scope");
    }
    argv.into_iter().map(str::to_owned).collect()
}

fn check_directory(path: &Path) -> io::Result<()> {
    if fs::metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(libc::ENOTDIR))
    }
}

/// An error's name when it may be shown.
fn shown_error(name: &'static str) -> &'static str {
    if has(ERROR_TYPES, name) {
        name
    } else {
        "OtherError"
    }
}

fn not_run(execution: &str, stage: &str, error: &str) -> Fields {
    let mut outcome = Fields::new();
    set(&mut outcome, "exit_code", Value::Null);
    set(&mut outcome, "execution", execution);
    set(&mut outcome, "failure_stage", stage);
    set(&mut outcome, "error_type", error);
    outcome
}

fn launch_failure(stage: &str, error: &'static str) -> Fields {
    not_run("failed", stage, shown_error(error))
}

fn timed_out() -> Fields {
    not_run("timeout", "execute", "TimeoutExpired")
}

/// The record of a phase that ended now, archived. The requests were already sent: a record that
/// cannot be stored says so, and the phase is not run again.
fn archived(setup: &Setup, command: &str, started: &ZonedDateTime, outcome: Fields) -> Record {
    let mut record = outcome;
    set(&mut record, "command", command);
    set(&mut record, "civil_date", started.date().to_string());
    set(&mut record, "started_at", iso(started));
    set(&mut record, "finished_at", iso(&setup.schedule.now()));
    if let Err(error) = storage::archive(&setup.private, started, command, &record) {
        let error = shown_error(os_error_name(&error));
        set(&mut record, "result_storage", "failed");
        set(&mut record, "result_storage_error_type", error);
    }
    record
}

/// Read today's plan: the exit code and what the worker printed last.
pub fn observe(
    setup: &Setup,
    day: &str,
    timeout: Option<Duration>,
    on_event: OnEvent<'_>,
) -> Result<(i32, Fields), WorkerError> {
    let started = setup.schedule.now();
    let argv = command_line(setup, &["status"], day, false);
    let job = Job {
        timeout,
        ..Job::new(&argv, &setup.workdir, PROGRESS_ENV)
    };
    let child = run_streamed(
        &job,
        Sinks {
            on_event: &mut |line: Option<&[u8]>| hear(line, &mut *on_event),
            on_line: None,
            on_stderr: Some(&mut |data: &[u8]| {
                storage::keep_stderr(&setup.private, &started, "status-observe", data);
            }),
        },
    )?;
    let summary = last_json_line(&child.stdout, MAX_SUMMARY_BYTES).unwrap_or_default();
    Ok((child.code, summary))
}

fn hear(line: Option<&[u8]>, on_event: OnEvent<'_>) {
    if let Some(event) = line.and_then(parse_object) {
        on_event(&Value::Object(event));
    }
}

/// A strict `YYYY-MM-DD` service day.
fn is_iso_day(value: &str) -> bool {
    value
        .parse::<Date>()
        .is_ok_and(|day| day.year() > 0 && day.to_string() == value)
}

/// Run one phase in a worker of its own.
pub fn run_phase(
    setup: &Setup,
    command: &str,
    day: &str,
    run_scope: Option<&mut RunScope>,
    on_event: OnEvent<'_>,
) -> Result<Record, UnknownPhase> {
    if !COMMANDS.contains(&command) {
        return Err(UnknownPhase(command.to_owned()));
    }
    if !is_iso_day(day) {
        return Err(UnknownPhase(format!("{command} (invalid day: {day})")));
    }
    let started = setup.schedule.now();
    let outcome = run_child(setup, command, day, &started, run_scope, on_event);
    Ok(archived(setup, command, &started, outcome))
}

fn run_child(
    setup: &Setup,
    command: &str,
    day: &str,
    started: &ZonedDateTime,
    run_scope: Option<&mut RunScope>,
    on_event: OnEvent<'_>,
) -> Fields {
    if let Err(error) = check_directory(&setup.workdir) {
        return launch_failure("project_cwd", os_error_name(&error));
    }
    let Ok(input) = scope_input(run_scope.as_deref()) else {
        return launch_failure("invocation_scope", "ValueError");
    };
    let argv = command_line(setup, &[command], day, input.is_some());
    let job = Job {
        input: input.as_deref(),
        timeout: setup.phase_timeout,
        ..Job::new(&argv, &setup.workdir, PROGRESS_ENV)
    };
    let ended = run_streamed(
        &job,
        Sinks {
            on_event: &mut |line: Option<&[u8]>| hear(line, &mut *on_event),
            on_line: None,
            on_stderr: Some(&mut |data: &[u8]| {
                storage::keep_stderr(&setup.private, started, command, data);
            }),
        },
    );
    match ended {
        Ok(child) => {
            let summary = last_json_line(&child.stdout, MAX_SUMMARY_BYTES);
            merge_run_scope(run_scope, summary.as_ref());
            summarize(command, day, child.code, summary.as_ref())
        }
        Err(WorkerError::Timeout { stdout }) => {
            let partial = last_json_line(&stdout, MAX_SUMMARY_BYTES);
            merge_run_scope(run_scope, partial.as_ref());
            let mut outcome = partial
                .map(|partial| summarize(command, day, 1, Some(&partial)))
                .unwrap_or_default();
            outcome.extend(timed_out());
            outcome
        }
        Err(WorkerError::Io(error)) => {
            let stage = if setup.workdir.is_dir() {
                "process_start"
            } else {
                "project_cwd"
            };
            launch_failure(stage, os_error_name(&error))
        }
    }
}

/// A round whose phases share one worker and its logins.
struct Round<'a> {
    setup: &'a Setup,
    phases: &'a [String],
    day: &'a str,
    run_scope: Option<&'a mut RunScope>,
    /// When the phase that runs now started.
    started: ZonedDateTime,
    /// How many phases ended.
    reported: usize,
    /// How many lines the worker printed.
    lines: usize,
}

impl<'a> Round<'a> {
    /// The phase that runs now.
    fn current(&self) -> Option<&'a str> {
        self.phases.get(self.reported).map(String::as_str)
    }

    /// The current phase ended.
    fn finish(&mut self, outcome: Fields) -> Option<(&'a str, Record)> {
        let phase = self.current()?;
        let record = archived(self.setup, phase, &self.started, outcome);
        self.reported += 1;
        self.started = self.setup.schedule.now();
        Some((phase, record))
    }

    /// A line the worker printed: normally the result of the phase that just ended.
    fn line(&mut self, raw: &[u8]) -> Option<(&'a str, Record)> {
        self.lines += 1;
        let phase = self.current()?;
        let row = parse_object(raw).filter(|row| is(row, "phase", phase))?;
        let summary = row.get("result").and_then(Value::as_object);
        let code = whole(row.get("exit_code"), 0, 255)
            .and_then(|code| i32::try_from(code).ok())
            .unwrap_or(1);
        merge_run_scope(self.run_scope.as_deref_mut(), summary);
        let mut outcome = summarize(phase, self.day, code, summary);
        if let Some(logins) = whole(row.get("logins"), 0, 1000) {
            set(&mut outcome, "session_logins", logins);
        }
        self.finish(outcome)
    }
}

/// Run several phases in one worker and report each as it ends. The timeout holds for each phase.
///
/// The caller runs the phases that were not reported on their own. One that may have started is
/// therefore always reported, as failed or timed out if need be.
pub fn run_round(
    setup: &Setup,
    phases: &[String],
    day: &str,
    run_scope: Option<&mut RunScope>,
    on_report: OnReport<'_>,
) -> Result<(), RoundAborted> {
    let known = |phase: &String| COMMANDS.contains(&phase.as_str());
    let repeated = (1..phases.len()).any(|at| phases[..at].contains(&phases[at]));
    if phases.is_empty() || repeated || !phases.iter().all(known) || !is_iso_day(day) {
        return Err(RoundAborted);
    }
    // The caller's own runs report what is wrong with the checkout or the scope.
    if check_directory(&setup.workdir).is_err() {
        return Ok(());
    }
    let Ok(input) = scope_input(run_scope.as_deref()) else {
        return Ok(());
    };
    let list = phases.join(",");
    let argv = command_line(setup, &["run", "--phases", &list], day, input.is_some());
    let job = Job {
        input: input.as_deref(),
        timeout: setup.phase_timeout,
        restart_timeout_on_line: true,
        ..Job::new(&argv, &setup.workdir, PROGRESS_ENV)
    };
    let mut round = Round {
        setup,
        phases,
        day,
        run_scope,
        started: setup.schedule.now(),
        reported: 0,
        lines: 0,
    };
    let started = round.started.clone();
    // Events and results reach the same listener.
    let listener = RefCell::new(on_report);
    let tell = |report: Report<'_>| (*listener.borrow_mut())(report);
    let ended = run_streamed(
        &job,
        Sinks {
            on_event: &mut |line: Option<&[u8]>| {
                if let Some(event) = line.and_then(parse_object) {
                    tell(Report::Event(&Value::Object(event)));
                }
            },
            on_line: Some(&mut |raw: &[u8]| {
                if let Some((phase, record)) = round.line(raw) {
                    tell(Report::Phase(phase, record));
                }
            }),
            on_stderr: Some(&mut |data: &[u8]| {
                storage::keep_stderr(&setup.private, &started, "round", data);
            }),
        },
    );
    let Some(phase) = round.current() else {
        return Ok(());
    };
    let outcome = match ended {
        // A worker that does not know `run` refused the arguments: nothing started.
        Ok(child) if round.lines == 0 && child.code == 2 => return Ok(()),
        Ok(child) => summarize(phase, day, child.code, None),
        Err(WorkerError::Timeout { .. }) => timed_out(),
        Err(WorkerError::Io(_)) => return Ok(()),
    };
    if let Some((phase, record)) = round.finish(outcome) {
        tell(Report::Phase(phase, record));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(rows: Value) -> RunScope {
        let mut scope = RunScope::new();
        set(&mut scope, TARGETS, rows);
        scope
    }

    #[test]
    fn targets_without_a_result_are_collected_once() {
        let mut run_scope = scope(json!([["mail", 7]]));
        let summary = json!({ "run_scope": { TARGETS: [["mail", 7], ["mail", "7"], [3]] } });
        merge_run_scope(Some(&mut run_scope), summary.as_object());
        let rows = run_scope[TARGETS].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        for row in [json!(["mail", 7]), json!(["mail", "7"]), json!([3])] {
            assert!(rows.contains(&row), "{row}");
        }
    }

    #[test]
    fn an_odd_scope_changes_nothing_and_is_not_sent() {
        for rows in [
            json!([[]]),
            json!([[true]]),
            json!([[1.5]]),
            json!(["mail"]),
            json!([[1, 2, 3, 4, 5, 6, 7, 8, 9]]),
            json!({}),
        ] {
            let mut run_scope = scope(json!([[1]]));
            let summary = json!({ "run_scope": { TARGETS: rows } });
            merge_run_scope(Some(&mut run_scope), summary.as_object());
            assert_eq!(run_scope, scope(json!([[1]])), "{rows}");
            assert!(scope_input(Some(&scope(rows))).is_err());
        }
        let mut more = new_run_scope();
        set(&mut more, "player", "somebody");
        assert!(scope_input(Some(&more)).is_err());
        assert!(matches!(scope_input(None), Ok(None)));
        let empty = scope_input(Some(&new_run_scope())).ok().flatten();
        assert_eq!(empty.as_deref(), Some(&br#"{"uncertain_targets":[]}"#[..]));
    }

    #[test]
    fn invalid_service_day_is_rejected_before_spawning_worker() {
        use super::super::Yslzm;
        use crate::projects::{Options, Project};

        let folder = tempfile::tempdir().unwrap();
        let workdir = folder.path().join("workdir");
        let private = folder.path().join("private");
        fs::create_dir(&workdir).unwrap();
        fs::create_dir(&private).unwrap();
        // A worker that creates a marker file if ever invoked.
        let marker = folder.path().join("ran");
        fs::write(
            workdir.join("main.py"),
            format!("open({:?}, 'w').write('ran')\n", marker),
        )
        .unwrap();
        let project = Yslzm::new(&Options {
            workdir: Some(workdir),
            private: Some(private),
            python: None,
        });
        for bad in ["", "tomorrow", "2026-02-30", "2026-12-5", "0000-01-01"] {
            assert!(
                run_phase(project.setup(), "auto", bad, None, &mut |_| {}).is_err(),
                "{bad}"
            );
            assert_eq!(
                run_round(
                    project.setup(),
                    &["auto".to_owned()],
                    bad,
                    None,
                    &mut |_| {},
                ),
                Err(RoundAborted),
                "{bad}"
            );
        }
        assert!(!marker.exists());
    }
}
