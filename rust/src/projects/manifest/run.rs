//! Runs a protocol worker and turns however it ended into a fixed record.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Manifest, ManifestError};
use crate::board::catalog::Catalog;
use crate::board::projection::{PhaseFacts, iso};
use crate::projects::{
    OnEvent, Options, Project, Record, RunScope, Setup, UnknownPhase, expand_home, os_error_name,
    resolve,
};
use crate::protocol::{
    ENV_DEADLINE, ENV_MODE, ENV_PHASE, ENV_PROGRESS_FD, ENV_PROJECT, ENV_PROTOCOL, ENV_RUN_ID,
    ENV_SERVICE_DAY, EXIT_BUSY, EXIT_CONFIG, EXIT_OK, Event, MAX_RESULT_BYTES, MAX_SCOPE_BYTES,
    PhaseResult, VERSION, Violations, ascii_json_len, parse_event_line, parse_result,
};
use crate::storage;
use crate::worker::{Job, Sinks, WorkerError, last_json_line, run_streamed};

const PHASE_TIMEOUT: Duration = Duration::from_secs(1800);
const OBSERVE_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_KEPT_EVENTS: usize = 2048;
const MAX_RECORDED_VIOLATIONS: usize = 16;

/// Whether the worker may change anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Execute,
    Observe,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Execute => "execute",
            Self::Observe => "observe",
        }
    }
}

/// One run of the script.
#[derive(Debug, Clone, Copy)]
pub struct Invocation<'a> {
    pub phase: &'a str,
    pub mode: Mode,
    /// The service day the console asks for.
    pub day: &'a str,
    pub round_id: Option<&'a str>,
    /// `None`: the manifest's timeout for the mode.
    pub timeout: Option<Duration>,
}

impl<'a> Invocation<'a> {
    pub fn new(phase: &'a str, mode: Mode, day: &'a str) -> Self {
        Self {
            phase,
            mode,
            day,
            round_id: None,
            timeout: None,
        }
    }
}

/// What a run reported, for the admission checks.
#[derive(Debug, Default)]
pub struct Details {
    /// The first valid events.
    pub events: Vec<Event>,
    pub rejected: u64,
    pub total: u64,
    pub report: Violations,
    pub result_report: Violations,
    /// The newest event of each worker run.
    last_sequence: HashMap<String, u64>,
}

impl Details {
    /// Take one progress line (`None`: too long to be read).
    fn read(&mut self, line: Option<&[u8]>, catalog: &Catalog, phase: &str, on_event: OnEvent<'_>) {
        self.total += 1;
        let event = match line {
            Some(line) => parse_event_line(line, catalog, phase, &mut self.report),
            None => {
                self.report.add("event_too_large");
                None
            }
        };
        let Some(event) = event else {
            self.rejected += 1;
            return;
        };
        let last = self
            .last_sequence
            .entry(event.generation.clone())
            .or_default();
        if event.sequence <= *last {
            self.report.add_at("event_seq_order", event.kind);
        }
        *last = event.sequence.max(*last);
        on_event(&serde_json::to_value(&event).expect("an event is plain JSON"));
        if self.events.len() < MAX_KEPT_EVENTS {
            self.events.push(event);
        }
    }
}

/// A protocol v1 script, configured entirely by its manifest.
pub struct ManifestProject {
    manifest: Manifest,
    setup: Setup,
}

impl ManifestProject {
    /// A catalog or schedule that cannot be built is a problem of the manifest too.
    pub fn open(path: &Path, options: &Options) -> Result<Self, ManifestError> {
        let path = resolve(&expand_home(path));
        let manifest = Manifest::load(&path)?;
        let catalog = manifest
            .catalog()
            .map_err(|error| ManifestError::one(error.to_string()))?;
        let schedule = manifest
            .schedule()
            .map_err(|error| ManifestError::one(error.to_string()))?;

        let name = catalog.project.clone();
        let base = path.parent().unwrap_or(Path::new("/"));
        let workdir = expand_home(Path::new(manifest.text("workdir").unwrap_or(".")));
        let private = manifest
            .text("private")
            .map_or_else(|| format!("~/.config/autocontrol/{name}"), str::to_owned);
        let phases = manifest.phases();
        let setup = Setup {
            uuid_namespace: format!("autocontrol-daily-board/{name}"),
            name,
            catalog: Arc::new(catalog),
            schedule: Arc::new(schedule),
            commands: phases.clone(),
            phases,
            status_phase: manifest.observe_phase().to_owned(),
            workdir: options.workdir_or(resolve(&base.join(workdir))),
            private: options.private_or(expand_home(Path::new(&private))),
            python: options.python(),
            phase_timeout: Some(manifest.timeout("phase").unwrap_or(PHASE_TIMEOUT)),
            observe_timeout: manifest.timeout("observe").unwrap_or(OBSERVE_TIMEOUT),
            manifest_path: Some(path),
        };
        Ok(Self { manifest, setup })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The command line of one run.
    pub fn argv(&self, phase: &str, mode: Mode, day: &str) -> Vec<String> {
        let values = [
            ("phase", phase),
            ("service_day", day),
            ("mode", mode.as_str()),
            ("python", self.setup.python.as_str()),
        ];
        self.manifest
            .data
            .get("command")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|part| filled(part, &values))
            .collect()
    }

    /// Run the script once. Whatever goes wrong with the worker is in the record.
    pub fn invoke(
        &self,
        run: &Invocation<'_>,
        run_scope: Option<&mut RunScope>,
        on_event: OnEvent<'_>,
    ) -> (Record, Details) {
        let setup = &self.setup;
        let catalog: &Catalog = &setup.catalog;
        let timeout = run.timeout.unwrap_or(match run.mode {
            Mode::Observe => setup.observe_timeout,
            Mode::Execute => setup.phase_timeout.unwrap_or(PHASE_TIMEOUT),
        });
        let mut details = Details::default();
        let input = run_scope
            .as_deref()
            .map(|scope| scope_input(scope, &mut details.report));
        let argv = self.argv(run.phase, run.mode, run.day);
        let env = self.environment(run, timeout);
        let label = match run.mode {
            Mode::Execute => run.phase.to_owned(),
            Mode::Observe => format!("{}-observe", run.phase),
        };

        let started = setup.schedule.now();
        let clock = Instant::now();
        let mut record = Record::new();
        set(&mut record, "command", run.phase);
        set(&mut record, "mode", run.mode.as_str());
        set(&mut record, "civil_date", started.date().to_string());
        set(&mut record, "started_at", iso(&started));

        let ended = if setup.workdir.is_dir() {
            let job = Job {
                env: &env,
                input: input.as_deref(),
                timeout: Some(timeout),
                ..Job::new(&argv, &setup.workdir, ENV_PROGRESS_FD)
            };
            run_streamed(
                &job,
                Sinks {
                    on_event: &mut |line: Option<&[u8]>| {
                        details.read(line, catalog, run.phase, &mut *on_event);
                    },
                    on_line: None,
                    on_stderr: Some(&mut |data: &[u8]| {
                        storage::keep_stderr(&setup.private, &started, &label, data);
                    }),
                },
            )
        } else {
            Err(WorkerError::Io(io::Error::from_raw_os_error(libc::ENOENT)))
        };

        let mut code = None;
        let mut result = None;
        match ended {
            Ok(child) => {
                let printed = !child.stdout.trim_ascii().is_empty();
                match last_json_line(&child.stdout, MAX_RESULT_BYTES) {
                    Some(raw) => {
                        result = parse_result(
                            &Value::Object(raw),
                            catalog,
                            run.phase,
                            &mut details.result_report,
                            run_scope.is_some(),
                        );
                    }
                    None if printed => details.result_report.add("result_missing"),
                    None => {}
                }
                code = Some(child.code);
                let (execution, stage) = verdict(child.code, result.as_ref(), printed);
                set(&mut record, "execution", execution);
                if let Some(stage) = stage {
                    set(&mut record, "failure_stage", stage);
                }
            }
            Err(WorkerError::Timeout { stdout }) => {
                // A partial result is kept, but not graded.
                result = last_json_line(&stdout, MAX_RESULT_BYTES).and_then(|raw| {
                    parse_result(
                        &Value::Object(raw),
                        catalog,
                        run.phase,
                        &mut Violations::default(),
                        false,
                    )
                });
                set(&mut record, "execution", "timeout");
                set(&mut record, "failure_stage", "timeout");
                set(&mut record, "error_type", "TimeoutExpired");
            }
            Err(WorkerError::Io(error)) => {
                let stage = if setup.workdir.is_dir() {
                    "process_start"
                } else {
                    "project_cwd"
                };
                set(&mut record, "execution", "failed");
                set(&mut record, "failure_stage", stage);
                set(&mut record, "error_type", os_error_name(&error));
            }
        }
        set(&mut record, "finished_at", iso(&setup.schedule.now()));
        let elapsed = u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX);
        set(&mut record, "duration_ms", elapsed);
        set(&mut record, "exit_code", code);

        let violations: Vec<String> = details
            .report
            .errors
            .iter()
            .chain(&details.result_report.errors)
            .take(MAX_RECORDED_VIOLATIONS)
            .cloned()
            .collect();
        let protocol = json!({
            "version": VERSION,
            "events": details.total,
            "events_rejected": details.rejected,
            "result_valid": result.is_some(),
            "violations": violations,
            "ignored_fields": details.report.ignored.len() + details.result_report.ignored.len(),
        });
        set(&mut record, "protocol", protocol);
        if let Some(result) = result {
            let scope = keep_result(&mut record, result);
            if let (Some(run_scope), Some(scope)) = (run_scope, scope) {
                *run_scope = scope;
            }
        }
        (record, details)
    }

    /// The variables that tell the worker what to do.
    fn environment(&self, run: &Invocation<'_>, timeout: Duration) -> Vec<(String, String)> {
        let grace = timeout
            .saturating_sub(Duration::from_secs(10))
            .max(Duration::from_secs(1));
        let round = run
            .round_id
            .filter(|id| !id.is_empty())
            .map_or_else(|| Uuid::new_v4().simple().to_string(), str::to_owned);
        [
            (ENV_PROTOCOL, VERSION.to_string()),
            (ENV_PROJECT, self.setup.name.clone()),
            (ENV_PHASE, run.phase.to_owned()),
            (ENV_MODE, run.mode.as_str().to_owned()),
            (ENV_SERVICE_DAY, run.day.to_owned()),
            (ENV_RUN_ID, round),
            (ENV_DEADLINE, (since_epoch() + grace).as_secs().to_string()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
    }
}

impl Project for ManifestProject {
    fn setup(&self) -> &Setup {
        &self.setup
    }

    fn account_lock(&self) -> Option<PathBuf> {
        // An absolute path stands on its own.
        self.manifest
            .text("account_lock")
            .map(|path| self.setup.private.join(expand_home(Path::new(path))))
    }

    fn lark_config(&self) -> PathBuf {
        self.manifest.text("lark_config").map_or_else(
            || self.setup.private.join("lark_app.json"),
            |path| expand_home(Path::new(path)),
        )
    }

    fn new_run_scope(&self) -> Option<RunScope> {
        let shared = self.manifest.data.get("run_scope") == Some(&Value::Bool(true));
        shared.then(RunScope::new)
    }

    fn observe(
        &self,
        day: &str,
        timeout: Option<Duration>,
        round_id: Option<&str>,
        on_event: OnEvent<'_>,
    ) -> (i32, Record) {
        let phase = self.setup.status_phase.as_str();
        let run = Invocation {
            round_id,
            timeout,
            ..Invocation::new(phase, Mode::Observe, day)
        };
        let (record, _) = self.invoke(&run, None, &mut *on_event);
        let goals = record.get("tasks").and_then(Value::as_object);
        let wakes = record.get("next_wake").and_then(Value::as_array);
        if goals.is_some_and(|goals| !goals.is_empty())
            || wakes.is_some_and(|wakes| !wakes.is_empty())
        {
            // The final result is the authoritative plan of a discovery run.
            on_event(&json!({
                "kind": "plan",
                "phase": phase,
                "observed_at": since_epoch().as_secs_f64(),
                "plan": {
                    "game_day": record.get("game_day").and_then(Value::as_str).unwrap_or(day),
                    "full_checklist_summary": { "goals": goals },
                    "dynamic_candidates": wakes,
                },
            }));
        }
        (self.exit_code(&record), record)
    }

    fn run_phase(
        &self,
        phase: &str,
        day: &str,
        run_scope: Option<&mut RunScope>,
        round_id: Option<&str>,
        on_event: OnEvent<'_>,
    ) -> Result<Record, UnknownPhase> {
        if !self.setup.phases.iter().any(|known| known == phase) {
            return Err(UnknownPhase(phase.to_owned()));
        }
        let started = self.setup.schedule.now();
        let run = Invocation {
            round_id,
            ..Invocation::new(phase, Mode::Execute, day)
        };
        let (mut record, _) = self.invoke(&run, run_scope, on_event);
        if let Err(error) = storage::archive(&self.setup.private, &started, phase, &record) {
            set(&mut record, "result_storage", "failed");
            set(
                &mut record,
                "result_storage_error_type",
                os_error_name(&error),
            );
        }
        Ok(record)
    }

    fn result_facts(&self, record: &Record) -> PhaseFacts {
        let words = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_owned);
        PhaseFacts {
            phase: words("command").unwrap_or_default(),
            game_day: words("game_day"),
            updates: record
                .get("tasks")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(task, state)| Some((task.clone(), state.as_object()?.clone())))
                .collect(),
            execution: words("execution"),
            reason: words("failure_stage"),
            finished_at: record.get("finished_at").cloned(),
            dynamic_candidates: record
                .get("next_wake")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            ..PhaseFacts::default()
        }
    }

    fn exit_code(&self, record: &Record) -> i32 {
        let word = |key: &str| record.get(key).and_then(Value::as_str);
        let execution = word("execution");
        if execution == Some("busy") {
            return EXIT_BUSY;
        }
        if word("result_storage") == Some("failed") {
            return 1;
        }
        let code = record
            .get("exit_code")
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok());
        let valid = || {
            record
                .get("protocol")
                .and_then(|protocol| protocol.get("result_valid"))
                == Some(&Value::Bool(true))
        };
        match code {
            None => 1,
            // Ended by a signal, as a shell reports it.
            Some(code) if code < 0 => 128 - code,
            Some(code) if code > 0 => code,
            Some(_) if matches!(execution, Some("failed" | "timeout" | "unverified")) => 1,
            Some(_) => i32::from(!valid()),
        }
    }
}

impl Manifest {
    fn text(&self, key: &str) -> Option<&str> {
        self.data.get(key).and_then(Value::as_str)
    }

    fn timeout(&self, key: &str) -> Option<Duration> {
        let seconds = self.data.get("timeouts")?.get(key)?.as_f64()?;
        Some(Duration::from_secs_f64(seconds))
    }
}

fn set(record: &mut Record, key: &str, value: impl Into<Value>) {
    record.insert(key.to_owned(), value.into());
}

fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// A part of the command with its placeholders filled in and its doubled braces made single.
fn filled(part: &str, values: &[(&str, &str)]) -> String {
    let mut shown = String::new();
    let mut rest = part;
    while let Some(start) = rest.find(['{', '}']) {
        shown.push_str(&rest[..start]);
        rest = &rest[start..];
        let field = rest
            .strip_prefix('{')
            .and_then(|inner| inner.split_once('}'))
            .and_then(|(name, after)| {
                let (_, value) = values.iter().find(|(key, _)| *key == name)?;
                Some((*value, after))
            });
        if let Some((value, after)) = field {
            shown.push_str(value);
            rest = after;
        } else {
            shown.push_str(&rest[..1]);
            rest = rest.get(2..).unwrap_or_default();
        }
    }
    shown.push_str(rest);
    shown
}

/// The scope as the worker reads it from stdin; one that is too large is sent empty.
fn scope_input(scope: &RunScope, report: &mut Violations) -> Vec<u8> {
    let mut input = json!({ "run_scope": scope });
    if ascii_json_len(&input) > MAX_SCOPE_BYTES {
        report.add("run_scope_too_large");
        input = json!({ "run_scope": {} });
    }
    input.to_string().into_bytes()
}

/// How a run that ended by itself is recorded, and the stage where it failed.
fn verdict(
    code: i32,
    result: Option<&PhaseResult>,
    printed: bool,
) -> (&'static str, Option<&'static str>) {
    let outcome = result.map(|result| result.outcome);
    if code == EXIT_BUSY || outcome == Some("busy") {
        return ("busy", Some("lock"));
    }
    let Some(result) = result else {
        return match (code, printed) {
            (EXIT_OK, true) => ("unverified", Some("protocol")),
            (EXIT_OK, false) => ("unverified", Some("summary")),
            _ => ("failed", Some("process")),
        };
    };
    match code {
        EXIT_OK => (result.outcome, result.failure_stage),
        EXIT_CONFIG => ("failed", Some("config")),
        _ => ("failed", result.failure_stage.or(Some("process"))),
    }
}

/// Copies a result into the record; returns the scope, which is never recorded.
fn keep_result(record: &mut Record, result: PhaseResult) -> Option<RunScope> {
    if let Some(error) = result
        .error_type
        .filter(|_| !record.contains_key("error_type"))
    {
        set(record, "error_type", error);
    }
    let tasks: Record = result
        .tasks
        .into_iter()
        .map(|(task, state)| {
            let state = serde_json::to_value(state).expect("a task state is plain JSON");
            (task, state)
        })
        .collect();
    let metrics: Record = result
        .metrics
        .into_iter()
        .map(|(metric, count)| (metric, Value::from(count)))
        .collect();
    let wakes: Vec<Value> = result.next_wake.into_iter().map(Value::Number).collect();
    set(record, "game_day", result.day);
    set(record, "tasks", tasks);
    set(record, "next_wake", wakes);
    set(record, "metrics", metrics);
    result.run_scope
}

#[cfg(test)]
mod tests {
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::DirBuilderExt;

    use tempfile::TempDir;

    use super::*;
    use crate::projects::manifest::demo;

    const DAY: &str = "2026-11-17";

    /// A private copy of the example worker (or another script in its place).
    struct Demo {
        folder: TempDir,
        project: ManifestProject,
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
            let script = target.join("worker.py");
            match worker {
                Some(source) => fs::write(script, source).unwrap(),
                None => {
                    fs::copy(root.join("examples/demo_worker/worker.py"), script).unwrap();
                }
            }
            let private = folder.path().join("private");
            DirBuilder::new().mode(0o700).create(&private).unwrap();
            let mut data = demo();
            data["private"] = json!(private.to_str().unwrap());
            change(&mut data);
            let manifest = target.join("autocontrol.json");
            fs::write(&manifest, data.to_string()).unwrap();
            let project = ManifestProject::open(&manifest, &Options::default()).unwrap();
            Self { folder, project }
        }

        fn script(source: &str) -> Self {
            Self::new(Some(source), |_| {})
        }

        fn invoke(&self, run: &Invocation<'_>) -> Record {
            self.project.invoke(run, None, &mut |_: &Value| {}).0
        }

        /// The files below a folder of the private directory.
        fn saved(&self, folder: &str) -> Vec<PathBuf> {
            let list = |path: &Path| -> Vec<PathBuf> {
                fs::read_dir(path)
                    .into_iter()
                    .flatten()
                    .map(|entry| entry.unwrap().path())
                    .collect()
            };
            let mut files: Vec<PathBuf> = list(&self.project.setup.private.join(folder))
                .iter()
                .flat_map(|day| list(day))
                .collect();
            files.sort();
            files
        }
    }

    fn execute(phase: &str) -> Invocation<'_> {
        Invocation::new(phase, Mode::Execute, DAY)
    }

    #[test]
    fn names_and_locations_come_from_the_manifest() {
        let demo = Demo::new(None, |_| {});
        let (project, setup) = (&demo.project, demo.project.setup());
        assert_eq!(setup.name, "demo");
        assert_eq!(setup.phases, ["daily", "shop"]);
        assert_eq!(setup.status_phase, "status");
        assert_eq!(setup.uuid_namespace, "autocontrol-daily-board/demo");
        assert_eq!(setup.phase_timeout, Some(Duration::from_secs(300)));
        assert_eq!(setup.observe_timeout, Duration::from_secs(60));
        assert_eq!(setup.private, demo.folder.path().join("private"));
        assert_eq!(
            setup.workdir,
            demo.folder.path().join("demo").canonicalize().unwrap()
        );
        assert_eq!(project.account_lock(), None);
        assert_eq!(project.lark_config(), setup.private.join("lark_app.json"));
        assert_eq!(project.new_run_scope(), None);
        assert_eq!(
            project.argv("daily", Mode::Execute, DAY),
            ["python3", "-B", "worker.py", "daily"]
        );
    }

    #[test]
    fn a_relative_account_lock_is_in_the_private_directory() {
        for (path, expected) in [("state/a.lock", None), ("/tmp/a.lock", Some("/tmp/a.lock"))] {
            let demo = Demo::new(None, |data| data["account_lock"] = json!(path));
            let expected =
                expected.map_or_else(|| demo.project.setup.private.join(path), PathBuf::from);
            assert_eq!(demo.project.account_lock(), Some(expected));
        }
    }

    #[test]
    fn placeholders_are_filled_and_doubled_braces_made_single() {
        let values = [("phase", "{mode}"), ("mode", "execute")];
        for (part, shown) in [
            ("--{phase}={mode}", "--{mode}=execute"),
            ("{{phase}}", "{phase}"),
            ("{{{mode}}}", "{execute}"),
            ("plain", "plain"),
        ] {
            assert_eq!(filled(part, &values), shown, "{part}");
        }
    }

    #[test]
    fn a_phase_is_recorded_and_archived() {
        let demo = Demo::new(None, |_| {});
        let mut kinds = Vec::new();
        let record = demo
            .project
            .run_phase("daily", DAY, None, None, &mut |event: &Value| {
                kinds.push(event["kind"].as_str().unwrap().to_owned());
            })
            .unwrap();
        assert_eq!(demo.project.exit_code(&record), 0, "{record:?}");
        assert_eq!(record["tasks"]["signin"]["status"], "complete");
        assert_eq!(record["metrics"]["actions_confirmed"], 3);
        assert_eq!(record["game_day"], DAY);
        assert_eq!(record["protocol"]["result_valid"], true);
        assert_eq!(record["protocol"]["violations"], json!([]));
        assert_eq!(record["protocol"]["events"], kinds.len());
        assert!(!kinds.is_empty());

        let saved = demo.saved("results");
        assert_eq!(saved.len(), 1);
        let archived: Record = serde_json::from_slice(&fs::read(&saved[0]).unwrap()).unwrap();
        assert_eq!(archived["command"], "daily");
        assert_eq!(archived["tasks"], record["tasks"]);

        let facts = demo.project.result_facts(&record);
        assert_eq!(facts.phase, "daily");
        assert!(facts.updates.iter().any(|(task, _)| task == "signin"));
        let metrics = demo.project.phase_metrics(&record);
        assert_eq!(metrics["actions_confirmed"], 3);
        let protocol = demo.project.protocol_metrics(&record);
        assert_eq!(protocol["protocol_violations"], 0);
        assert_eq!(protocol["result_valid"], true);
    }

    #[test]
    fn discovery_ends_with_the_final_plan_and_is_not_archived() {
        let demo = Demo::new(None, |_| {});
        let mut last = Value::Null;
        let (code, _) = demo
            .project
            .observe(DAY, None, None, &mut |event: &Value| last = event.clone());
        assert_eq!(code, 0);
        assert_eq!(
            (&last["kind"], &last["phase"]),
            (&json!("plan"), &json!("status"))
        );
        let goals = &last["plan"]["full_checklist_summary"]["goals"];
        assert_eq!(goals["weekly_pack"]["status"], "blocked");
        assert!(demo.saved("results").is_empty());
    }

    #[test]
    fn worker_faults_become_fixed_records() {
        let bad_result =
            r#"print('{"v": 1, "phase": "daily", "day": "2026-11-17", "outcome": "done"}')"#;
        for (source, execution, stage, code) in [
            ("raise SystemExit(2)", "busy", "lock", 2),
            ("print('hello')", "unverified", "protocol", 1),
            ("pass", "unverified", "summary", 1),
            (bad_result, "unverified", "protocol", 1),
            ("raise SystemExit(5)", "failed", "process", 5),
            (
                "import os\nos.kill(os.getpid(), 9)",
                "failed",
                "process",
                137,
            ),
        ] {
            let demo = Demo::script(source);
            let record = demo.invoke(&execute("daily"));
            assert_eq!(record["execution"], execution, "{source}");
            assert_eq!(record["failure_stage"], stage, "{source}");
            assert_eq!(demo.project.exit_code(&record), code, "{source}");
            assert_eq!(demo.project.is_busy(&record), execution == "busy");
        }
    }

    #[test]
    fn a_worker_that_runs_too_long_is_a_timeout() {
        let demo = Demo::script("import time\ntime.sleep(30)");
        let run = Invocation {
            timeout: Some(Duration::from_millis(500)),
            ..execute("daily")
        };
        let record = demo.invoke(&run);
        assert_eq!(record["execution"], "timeout");
        assert_eq!(record["failure_stage"], "timeout");
        assert_eq!(record["error_type"], "TimeoutExpired");
        assert_eq!(record["exit_code"], Value::Null);
        assert_eq!(demo.project.exit_code(&record), 1);
    }

    #[test]
    fn a_worker_that_cannot_start_says_why() {
        let demo = Demo::new(None, |data| {
            data["command"] = json!(["/nonexistent/python", "{phase}"]);
        });
        let record = demo.invoke(&execute("daily"));
        assert_eq!(record["failure_stage"], "process_start");
        assert_eq!(record["error_type"], "FileNotFoundError");

        fs::remove_dir_all(&demo.project.setup.workdir).unwrap();
        let record = demo.invoke(&execute("daily"));
        assert_eq!(record["execution"], "failed");
        assert_eq!(record["failure_stage"], "project_cwd");
        assert_eq!(record["error_type"], "FileNotFoundError");
    }

    #[test]
    fn the_run_scope_passes_between_phases_in_memory_only() {
        let source = "
from autocontrol_worker import Worker
worker = Worker()
seen = list(worker.run_scope.get('seen', []))
worker.finish('complete', {}, run_scope={'seen': seen + [worker.phase]})
";
        let demo = Demo::new(Some(source), |data| data["run_scope"] = json!(true));
        let mut scope = demo.project.new_run_scope().unwrap();
        for phase in ["daily", "shop"] {
            demo.project
                .run_phase(phase, DAY, Some(&mut scope), None, &mut |_: &Value| {})
                .unwrap();
        }
        assert_eq!(scope["seen"], json!(["daily", "shop"]));
        let saved = demo.saved("results");
        assert_eq!(saved.len(), 2);
        for path in saved {
            assert!(!fs::read_to_string(path).unwrap().contains("seen"));
        }
    }

    #[test]
    fn a_scope_that_is_too_large_is_sent_empty() {
        let mut report = Violations::default();
        let small = json!({"a": "很"}).as_object().unwrap().clone();
        assert_eq!(
            scope_input(&small, &mut report),
            r#"{"run_scope":{"a":"很"}}"#.as_bytes()
        );
        assert!(!report.has_errors());
        let large = json!({"a": "很".repeat(MAX_SCOPE_BYTES / 6)});
        assert_eq!(
            scope_input(large.as_object().unwrap(), &mut report),
            br#"{"run_scope":{}}"#
        );
        assert_eq!(report.errors, ["run_scope_too_large"]);
    }

    #[test]
    fn the_worker_receives_the_protocol_environment() {
        let demo = Demo::script(
            "
import json, os
with open('env.json', 'w') as out:
    json.dump({k: v for k, v in os.environ.items() if k.startswith('AUTOCONTROL_')}, out)
",
        );
        let run = Invocation {
            round_id: Some("round-1"),
            ..Invocation::new("daily", Mode::Observe, DAY)
        };
        demo.invoke(&run);
        let env = fs::read(demo.project.setup.workdir.join("env.json")).unwrap();
        let env: Record = serde_json::from_slice(&env).unwrap();
        for (key, value) in [
            (ENV_PROTOCOL, "1"),
            (ENV_PROJECT, "demo"),
            (ENV_PHASE, "daily"),
            (ENV_MODE, "observe"),
            (ENV_SERVICE_DAY, DAY),
            (ENV_RUN_ID, "round-1"),
        ] {
            assert_eq!(env[key], value, "{key}");
        }
        let number = |key: &str| env[key].as_str().unwrap().parse::<u64>().unwrap();
        number(ENV_PROGRESS_FD);
        // The observe timeout is 60 s; the worker is told to end 10 s earlier.
        let left = number(ENV_DEADLINE).saturating_sub(since_epoch().as_secs());
        assert!((30..=50).contains(&left), "{left}");

        // An empty round_id is treated as absent and replaced with a fresh 32-hex UUID.
        let empty_round = Invocation {
            round_id: Some(""),
            ..Invocation::new("daily", Mode::Observe, DAY)
        };
        demo.invoke(&empty_round);
        let env = fs::read(demo.project.setup.workdir.join("env.json")).unwrap();
        let env: Record = serde_json::from_slice(&env).unwrap();
        let generated = env[ENV_RUN_ID].as_str().unwrap();
        assert_eq!(generated.len(), 32, "{generated}");
        assert!(
            generated.bytes().all(|b| b.is_ascii_hexdigit()),
            "{generated}"
        );
    }

    #[test]
    fn stderr_is_kept_under_the_phase() {
        let demo = Demo::script("raise ValueError('broken')");
        demo.invoke(&execute("daily"));
        demo.invoke(&Invocation::new("status", Mode::Observe, DAY));
        let logs = demo.saved("logs");
        assert_eq!(logs.len(), 2);
        for label in ["-daily.stderr.log", "-status-observe.stderr.log"] {
            let log = logs
                .iter()
                .find(|path| path.to_str().unwrap().ends_with(label))
                .unwrap();
            assert!(fs::read_to_string(log).unwrap().contains("broken"));
        }
    }

    #[test]
    fn events_out_of_order_and_unreadable_lines_are_counted() {
        let demo = Demo::new(None, |_| {});
        let mut details = Details::default();
        let mut heard = 0;
        let line = |sequence: u64| {
            json!({"v": 1, "kind": "task_started", "seq": sequence, "ts": 1_800_000_000, "task": "signin", "task_id": "signin"})
                .to_string()
        };
        let lines = [Some(line(2)), Some(line(1)), Some("{".to_owned()), None];
        for line in &lines {
            details.read(
                line.as_deref().map(str::as_bytes),
                &demo.project.setup.catalog,
                "daily",
                &mut |_: &Value| heard += 1,
            );
        }
        assert_eq!((details.total, details.rejected, heard), (4, 2, 2));
        for code in [
            "event_seq_order@task_started",
            "event_not_json",
            "event_too_large",
        ] {
            assert!(
                details.report.errors.iter().any(|error| error == code),
                "{code}: {:?}",
                details.report.errors
            );
        }
    }

    #[test]
    fn only_the_rounds_phases_can_be_run() {
        let demo = Demo::new(None, |_| {});
        for phase in ["status", "ghost"] {
            let refused = demo
                .project
                .run_phase(phase, DAY, None, None, &mut |_: &Value| {});
            assert_eq!(refused, Err(UnknownPhase(phase.to_owned())));
        }
    }
}
