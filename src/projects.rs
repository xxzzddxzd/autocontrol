//! What the console needs to know about each automated project.
//!
//! Port of `autocontrol/projects/base.py`. [`Setup`] holds what every project has; [`Project`] is
//! how the console runs one and reads what it reports.

pub mod manifest;
mod setup;
pub mod yslzm;

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::admission::Criterion;
use crate::board::projection::PhaseFacts;
use crate::metrics::ACTION_METRICS;

pub use setup::{Options, Setup};
pub(crate) use setup::{expand_home, home, resolve};

/// A phase run's fixed fields, as archived.
pub type Record = Map<String, Value>;
/// What a round's phases hand on to each other, in memory only.
pub type RunScope = Map<String, Value>;
/// Hears each event a worker reports.
pub type OnEvent<'a> = &'a mut dyn FnMut(&Value);

/// What a worker that runs a whole round reports.
pub enum Report<'a> {
    Event(&'a Value),
    /// A phase ended with this record.
    Phase(&'a str, Record),
}

pub type OnReport<'a> = &'a mut dyn FnMut(Report<'_>);

/// A built-in project by its name.
pub fn load(name: &str, options: &Options) -> Result<Box<dyn Project>, String> {
    if name == "yslzm" {
        return Ok(Box::new(yslzm::Yslzm::new(options)));
    }
    Err(format!("unknown project '{name}'; known: yslzm"))
}

/// The worker of a whole round could not be followed to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundAborted;

impl fmt::Display for RoundAborted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the round's worker broke down")
    }
}

impl std::error::Error for RoundAborted {}

/// The project has no such phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownPhase(pub String);

impl fmt::Display for UnknownPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid phase: {}", self.0)
    }
}

impl std::error::Error for UnknownPhase {}

pub trait Project {
    fn setup(&self) -> &Setup;

    /// The worker's own account lock, probed (never held) before a round.
    fn account_lock(&self) -> Option<PathBuf> {
        Some(self.setup().private.join("state/runtime.lock"))
    }

    fn lark_config(&self) -> PathBuf {
        self.setup().private.join("lark_app.json")
    }

    /// `None`: the phases of a round share nothing.
    fn new_run_scope(&self) -> Option<RunScope> {
        None
    }

    /// Read-only discovery of today's plan: the exit code and the record.
    fn observe(
        &self,
        day: &str,
        timeout: Option<Duration>,
        round_id: Option<&str>,
        on_event: OnEvent<'_>,
    ) -> (i32, Record);

    /// Run one phase of a round.
    fn run_phase(
        &self,
        phase: &str,
        day: &str,
        run_scope: Option<&mut RunScope>,
        round_id: Option<&str>,
        on_event: OnEvent<'_>,
    ) -> Result<Record, UnknownPhase>;

    /// Run a whole round in one worker process (see [`Self::run_round`]).
    fn shares_session(&self) -> bool {
        false
    }

    /// Run `phases` in one worker process and report each as it ends. A phase that may have
    /// started is always reported. Only for a project that shares its session.
    fn run_round(
        &self,
        _phases: &[String],
        _day: &str,
        _run_scope: Option<&mut RunScope>,
        _round_id: Option<&str>,
        _on_report: OnReport<'_>,
    ) -> Result<(), RoundAborted> {
        Err(RoundAborted)
    }

    /// A phase record as the board's facts.
    fn result_facts(&self, record: &Record) -> PhaseFacts;

    fn exit_code(&self, record: &Record) -> i32;

    /// The account was in use by another program: stop this round.
    fn is_busy(&self, record: &Record) -> bool {
        matches!(
            record.get("execution").and_then(Value::as_str),
            Some("already_running" | "busy")
        )
    }

    /// An adapter's own static admission checks.
    fn conformance(&self) -> Vec<Criterion> {
        Vec::new()
    }

    /// The standard action metrics of a phase record.
    fn phase_metrics(&self, record: &Record) -> Map<String, Value> {
        let source = record.get("metrics").and_then(Value::as_object);
        ACTION_METRICS
            .iter()
            .filter_map(|key| {
                let value = source?.get(*key)?;
                (value.is_i64() || value.is_u64()).then(|| ((*key).to_owned(), value.clone()))
            })
            .collect()
    }

    /// How well a phase record's worker kept to the protocol.
    fn protocol_metrics(&self, record: &Record) -> Map<String, Value> {
        let Some(source) = record.get("protocol").and_then(Value::as_object) else {
            return Map::new();
        };
        let rejected = source.get("events_rejected").and_then(Value::as_u64);
        let violations = source.get("violations").and_then(Value::as_array);
        let valid = source.get("result_valid").and_then(Value::as_bool);
        [
            ("events_rejected", Value::from(rejected.unwrap_or(0))),
            (
                "protocol_violations",
                Value::from(violations.map_or(0, Vec::len)),
            ),
            ("result_valid", Value::from(valid.unwrap_or(false))),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
    }
}

/// The name Python gives this error, which records and messages show.
pub(crate) fn os_error_name(error: &io::Error) -> &'static str {
    match error.raw_os_error() {
        Some(libc::ENOENT) => "FileNotFoundError",
        Some(libc::EACCES | libc::EPERM) => "PermissionError",
        Some(libc::ENOTDIR) => "NotADirectoryError",
        Some(libc::EISDIR) => "IsADirectoryError",
        Some(libc::EEXIST) => "FileExistsError",
        Some(libc::EPIPE) => "BrokenPipeError",
        Some(libc::EAGAIN) => "BlockingIOError",
        Some(libc::ETIMEDOUT) => "TimeoutError",
        _ => "OSError",
    }
}
