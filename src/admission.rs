//! Admission check (准入检查): may this project be scheduled?
//!
//! Port of `autocontrol/admission.py`. The check validates the manifest, runs the script once in
//! read-only observe mode and grades that run against the criteria of `docs/接入规范.md`. The
//! record is bound to the manifest's digest and kept under `<private>/admission/`; a protocol
//! project whose current manifest has not passed is not run.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::board::catalog::{Catalog, Demand};
use crate::board::projection::iso;
use crate::locks::{self, LockError};
use crate::projects::manifest::{Details, Invocation, ManifestProject, Mode};
use crate::projects::{Options, Project, Record, Setup, expand_home, os_error_name};
use crate::protocol::VERSION;
use crate::storage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Must,
    Should,
}

const CRITERIA: &[(&str, Level, &str)] = &[
    ("M1", Level::Must, "接入清单合法"),
    ("M2", Level::Must, "工作目录与启动命令可用"),
    ("M3", Level::Must, "只读发现正常结束（退出码 0，未超时）"),
    ("M4", Level::Must, "最终结果符合协议"),
    ("M5", Level::Must, "进度事件符合协议（含 plan 事件）"),
    ("M6", Level::Must, "计划覆盖清单中的全部固定任务"),
    (
        "M7",
        Level::Must,
        "只读模式未发出变更请求（metrics.actions_sent = 0）",
    ),
    (
        "M8",
        Level::Must,
        "等待开放的窗口型任务带开放时刻，且该时刻在 next_wake 中",
    ),
    ("M9", Level::Must, "声明的账号锁可以探测"),
    ("S1", Level::Should, "未输出协议外字段"),
    ("S2", Level::Should, "只读发现耗时不超过超时上限的一半"),
    (
        "S3",
        Level::Should,
        "上报操作指标（actions_sent、reads 等）",
    ),
    ("S4", Level::Should, "重复只读发现的任务集合一致"),
    (
        "S5",
        Level::Should,
        "有窗口型任务时，声明并上报「开放活动」发现任务",
    ),
];

/// Statuses a worker may report when it cannot know the outcome.
const UNKNOWN_IS_EXPECTED: &[&str] = &["unknown", "uncertain", "timeout"];

/// One graded criterion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Criterion {
    pub id: &'static str,
    pub level: Level,
    pub title: &'static str,
    pub passed: bool,
    pub detail: String,
}

/// The read-only run a check graded.
#[derive(Debug, Clone, Serialize)]
pub struct Observed {
    pub exit_code: Value,
    pub execution: Value,
    pub failure_stage: Value,
    pub duration_ms: Value,
    pub events: u64,
    pub events_rejected: u64,
    pub violations: Value,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    pub checked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observe: Option<Observed>,
    pub criteria: Vec<Criterion>,
    pub passed: bool,
    /// Set once the record is saved, so the record itself does not hold it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_to: Option<String>,
}

impl Report {
    fn new() -> Self {
        Self {
            checked_at: iso(&Timestamp::now().to_zoned_datetime(TimeZone::UTC)),
            ..Self::default()
        }
    }

    fn grade(&mut self, id: &str, passed: bool, detail: impl Into<String>) {
        self.criteria.push(graded(id, passed, detail));
    }

    fn conclude(&mut self, setup: &Setup, save: bool) -> io::Result<()> {
        self.passed = self
            .criteria
            .iter()
            .all(|item| item.passed || item.level == Level::Should);
        if save {
            let path = save_record(setup, self)?;
            self.saved_to = Some(path.to_string_lossy().into_owned());
        }
        Ok(())
    }
}

/// How to check.
#[derive(Debug, Clone, Copy)]
pub struct Check {
    /// Run the script; without it nothing is admitted.
    pub live: bool,
    /// More than one read-only run compares the tasks two of them report.
    pub repeat: u32,
    pub save: bool,
}

impl Default for Check {
    fn default() -> Self {
        Self {
            live: true,
            repeat: 1,
            save: true,
        }
    }
}

fn graded(id: &str, passed: bool, detail: impl Into<String>) -> Criterion {
    let &(id, level, title) = CRITERIA
        .iter()
        .find(|(known, ..)| *known == id)
        .expect("a listed criterion");
    Criterion {
        id,
        level,
        title,
        passed,
        detail: detail.into(),
    }
}

/// The first few of `parts` as one line.
fn listed(parts: &[String], most: usize, between: &str) -> String {
    parts[..parts.len().min(most)].join(between)
}

/// A recorded value as Python's own text shows it.
fn shown(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
    }
}

/// What a probe of the declared account lock saw.
enum Probe {
    Undeclared,
    Free,
    Busy,
    Failed(String),
}

impl Probe {
    fn of(project: &dyn Project) -> Self {
        let Some(account) = project.account_lock() else {
            return Self::Undeclared;
        };
        match locks::is_free(&account) {
            Ok(true) => Self::Free,
            Ok(false) => Self::Busy,
            Err(LockError::Io(error)) => {
                Self::Failed(format!("无法探测：{}", os_error_name(&error)))
            }
            Err(error) => Self::Failed(format!("无法探测：{error}")),
        }
    }

    fn criterion(self) -> Criterion {
        match self {
            Self::Undeclared => graded("M9", true, "未声明"),
            Self::Free => graded("M9", true, ""),
            Self::Busy => graded("M9", true, "当前被占用"),
            Self::Failed(why) => graded("M9", false, why),
        }
    }
}

/// The program of this name on the search path.
pub(crate) fn find_program(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|folder| folder.join(name))
        .find(|path| {
            fs::metadata(path)
                .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
        })
}

/// Why the script cannot be started, if so.
fn command_problem(project: &ManifestProject) -> Option<String> {
    let setup = project.setup();
    if !setup.workdir.is_dir() {
        return Some(format!("工作目录不存在：{}", setup.workdir.display()));
    }
    let argv = project.argv(&setup.status_phase, Mode::Observe, "2000-01-01");
    let program = argv.first().map_or("", String::as_str);
    if program.contains('/') {
        // An absolute path stands on its own.
        let path = setup.workdir.join(expand_home(Path::new(program)));
        return (!path.exists()).then(|| format!("找不到可执行文件：{program}"));
    }
    find_program(program)
        .is_none()
        .then(|| format!("PATH 中找不到命令：{program}"))
}

/// Everything a run said about the day.
struct Reported {
    /// Each task's newest state: from the plan, then its events, then the result.
    states: BTreeMap<String, Map<String, Value>>,
    wakes: Vec<f64>,
    /// Whether a plan arrived.
    planned: bool,
}

impl Reported {
    fn read(record: &Record, details: &Details) -> Self {
        let mut states = BTreeMap::new();
        let mut wakes = numbers(record.get("next_wake"));
        let mut planned = false;
        for event in &details.events {
            let event = serde_json::to_value(event).expect("an event is plain JSON");
            if event["kind"] == "plan" {
                planned = true;
                let plan = &event["plan"];
                states.extend(objects(plan["full_checklist_summary"].get("goals")));
                wakes.extend(numbers(plan.get("dynamic_candidates")));
            } else if let (Some(task), Some(fields)) =
                (event["task_id"].as_str(), event.as_object())
            {
                let state: &mut Map<String, Value> = states.entry(task.to_owned()).or_default();
                state.extend(fields.clone());
            }
        }
        states.extend(objects(record.get("tasks")));
        Self {
            states,
            wakes,
            planned,
        }
    }

    fn tasks(&self) -> BTreeSet<&str> {
        self.states.keys().map(String::as_str).collect()
    }
}

fn numbers(value: Option<&Value>) -> Vec<f64> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .collect()
}

fn objects(value: Option<&Value>) -> Vec<(String, Map<String, Value>)> {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, item)| Some((key.clone(), item.as_object()?.clone())))
        .collect()
}

/// M8 and S5, for tasks whose work exists only while the server opens it.
fn window_checks(catalog: &Catalog, reported: &Reported) -> [Criterion; 2] {
    let mut windows: Vec<&str> = catalog
        .tasks()
        .iter()
        .filter(|task| task.demand == Some(Demand::Window))
        .map(|task| task.key.as_str())
        .collect();
    windows.sort_unstable();
    if windows.is_empty() {
        return ["M8", "S5"].map(|id| graded(id, true, "无窗口型任务"));
    }
    let mut problems = Vec::new();
    for task in windows {
        let Some(state) = reported.states.get(task) else {
            continue;
        };
        if state.get("status").and_then(Value::as_str) != Some("waiting") {
            continue;
        }
        match state.get("next_run_at").and_then(Value::as_f64) {
            None => problems.push(format!("{task} 缺少 next_run_at")),
            Some(when)
                if !reported
                    .wakes
                    .iter()
                    .any(|wake| (when - wake).abs() <= 60.0) =>
            {
                problems.push(format!("{task} 的开放时刻不在 next_wake 中"));
            }
            Some(_) => {}
        }
    }
    let discovery = catalog.tasks().iter().find(|task| task.discovery);
    let lacking = match discovery {
        None => "清单缺少 discovery 任务".to_owned(),
        Some(task) if !reported.states.contains_key(&task.key) => format!("未上报 {}", task.key),
        Some(_) => String::new(),
    };
    [
        graded("M8", problems.is_empty(), listed(&problems, 8, "；")),
        graded("S5", lacking.is_empty(), lacking),
    ]
}

/// Check a protocol project. It fails only when the record cannot be saved.
pub fn run_check(manifest: &Path, options: &Options, check: Check) -> io::Result<Report> {
    let mut report = Report {
        manifest: Some(expand_home(manifest).to_string_lossy().into_owned()),
        protocol: Some(Value::from(VERSION)),
        ..Report::new()
    };
    let project = match ManifestProject::open(manifest, options) {
        Ok(project) => project,
        Err(error) => {
            report.grade("M1", false, listed(&error.problems, 10, "；"));
            return Ok(report);
        }
    };
    let setup = project.setup();
    report.project = Some(setup.name.clone());
    report.digest = Some(project.manifest().digest().to_owned());
    report.grade("M1", true, "");
    let problem = command_problem(&project);
    let available = problem.is_none();
    report.grade("M2", available, problem.unwrap_or_default());
    let lock = Probe::of(&project).criterion();
    if !check.live || !available {
        let why = if check.live {
            "启动命令不可用"
        } else {
            "未执行只读发现"
        };
        for id in ["M3", "M4", "M5", "M6", "M7", "M8"] {
            report.grade(id, false, why);
        }
        report.criteria.push(lock);
        return Ok(report);
    }

    let day = setup.schedule.service_day(&setup.schedule.now());
    let run = Invocation::new(&setup.status_phase, Mode::Observe, &day);
    let (record, details) = project.invoke(&run, None, &mut |_: &Value| {});
    let reported = Reported::read(&record, &details);
    grade_run(&mut report, setup, &record, &details, &reported);
    let [window, discovery] = window_checks(&setup.catalog, &reported);
    report.criteria.push(window);
    report.criteria.push(lock);
    grade_advice(&mut report, setup, &record, &details);
    if check.repeat > 1 {
        let (again, more) = project.invoke(&run, None, &mut |_: &Value| {});
        let same = Reported::read(&again, &more).tasks() == reported.tasks();
        let why = if same {
            ""
        } else {
            "两次只读发现报告的任务集合不同"
        };
        report.grade("S4", same, why);
    }
    report.criteria.push(discovery);
    report.conclude(setup, check.save)?;
    Ok(report)
}

/// M3 to M7.
fn grade_run(
    report: &mut Report,
    setup: &Setup,
    record: &Record,
    details: &Details,
    reported: &Reported,
) {
    let field = |key: &str| record.get(key).cloned().unwrap_or_default();
    let protocol = field("protocol");
    report.observe = Some(Observed {
        exit_code: field("exit_code"),
        execution: field("execution"),
        failure_stage: field("failure_stage"),
        duration_ms: field("duration_ms"),
        events: details.total,
        events_rejected: details.rejected,
        violations: protocol["violations"].clone(),
    });

    let execution = record.get("execution").and_then(Value::as_str);
    let ended = field("exit_code") == 0
        && !matches!(
            execution,
            Some("failed" | "timeout" | "unverified" | "busy")
        );
    let why = if execution == Some("busy") {
        "资源被占用，请稍后重试".to_owned()
    } else if ended {
        String::new()
    } else {
        format!(
            "执行结果：{}，阶段：{}",
            shown(record.get("execution")),
            shown(record.get("failure_stage"))
        )
    };
    report.grade("M3", ended, why);

    let errors = &details.result_report.errors;
    report.grade(
        "M4",
        protocol["result_valid"] == true && errors.is_empty(),
        listed(errors, 8, "；"),
    );

    let errors = &details.report.errors;
    let mut problems = Vec::new();
    if !reported.planned {
        problems.push("缺少 plan 事件".to_owned());
    }
    problems.extend(errors.iter().take(8).cloned());
    report.grade(
        "M5",
        problems.is_empty() && details.rejected == 0,
        problems.join("；"),
    );

    let seen = reported.tasks();
    let mut missing: Vec<String> = setup
        .catalog
        .tasks()
        .iter()
        .filter(|task| task.seed && !seen.contains(task.key.as_str()))
        .map(|task| task.key.clone())
        .collect();
    missing.sort_unstable();
    let why = if missing.is_empty() {
        String::new()
    } else {
        format!("未覆盖：{}", listed(&missing, 12, "、"))
    };
    report.grade("M6", missing.is_empty(), why);

    let sent = record
        .get("metrics")
        .and_then(|metrics| metrics.get("actions_sent"))
        .and_then(Value::as_u64);
    let why = match sent {
        None => "未上报 metrics.actions_sent".to_owned(),
        Some(0) => String::new(),
        Some(sent) => format!("只读模式发出了 {sent} 个变更请求"),
    };
    report.grade("M7", sent == Some(0), why);
}

/// S1 to S3.
fn grade_advice(report: &mut Report, setup: &Setup, record: &Record, details: &Details) {
    let mut ignored = details.report.ignored.clone();
    ignored.extend(details.result_report.ignored.iter().cloned());
    report.grade("S1", ignored.is_empty(), listed(&ignored, 8, "；"));

    let took = record
        .get("duration_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let limit = setup.observe_timeout;
    report.grade(
        "S2",
        within_half(took, limit),
        format!("{took} ms / 上限 {} ms", limit.as_millis()),
    );

    let metrics = record.get("metrics").and_then(Value::as_object);
    let lacking: Vec<&str> = ["actions_sent", "reads"]
        .into_iter()
        .filter(|key| metrics.is_none_or(|metrics| !metrics.contains_key(*key)))
        .collect();
    let why = if lacking.is_empty() {
        String::new()
    } else {
        format!("缺少：{}", lacking.join("、"))
    };
    report.grade("S3", lacking.is_empty(), why);
}

fn within_half(milliseconds: u64, limit: Duration) -> bool {
    Duration::from_millis(milliseconds) <= limit / 2
}

/// Check an adapter project: its own static checks and a read-only run. It fails only when the
/// record cannot be saved.
pub fn run_adapter_check(project: &dyn Project, live: bool, save: bool) -> io::Result<Report> {
    let setup = project.setup();
    let mut report = Report {
        project: Some(setup.name.clone()),
        mode: Some("adapter"),
        criteria: project.conformance(),
        ..Report::new()
    };
    if live {
        report.criteria.extend(observe_adapter(project));
    }
    report.conclude(setup, save)?;
    Ok(report)
}

fn observe_adapter(project: &dyn Project) -> Vec<Criterion> {
    let item = |id, title, passed, detail: String| Criterion {
        id,
        level: Level::Must,
        title,
        passed,
        detail,
    };
    let ended = |passed, detail| item("L1", "只读发现正常结束", passed, detail);
    match Probe::of(project) {
        Probe::Busy => {
            return vec![ended(false, "账号正被其他程序使用，请稍后重试".to_owned())];
        }
        Probe::Failed(why) => return vec![ended(false, why)],
        Probe::Free | Probe::Undeclared => {}
    }
    let setup = project.setup();
    let catalog: &Catalog = &setup.catalog;
    let (mut events, mut plans) = (0_u64, 0_u64);
    let (mut tasks, mut statuses) = (BTreeSet::new(), BTreeSet::new());
    let day = setup.schedule.service_day(&setup.schedule.now());
    let clock = Instant::now();
    let (code, record) = project.observe(
        &day,
        Some(setup.observe_timeout),
        None,
        &mut |event: &Value| {
            events += 1;
            plans += u64::from(event["kind"] == "plan");
            let given = |key: &str| event.get(key).filter(|value| !value.is_null());
            if let Some(task) = given("task_id") {
                if task
                    .as_str()
                    .and_then(|task| catalog.task_id(task))
                    .is_none()
                {
                    tasks.insert(short(task));
                }
            }
            if let Some(status) = given("status") {
                let known = status.as_str().is_some_and(|status| {
                    catalog.maps(status) || UNKNOWN_IS_EXPECTED.contains(&status)
                });
                if !known {
                    statuses.insert(short(status));
                }
            }
        },
    );
    let took = u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX);
    let why = if code == 0 {
        String::new()
    } else {
        format!("退出码 {code}，阶段 {}", shown(record.get("failure_stage")))
    };
    let odd: Vec<String> = tasks.into_iter().chain(statuses).collect();
    vec![
        ended(code == 0 && !project.is_busy(&record), why),
        item("L2", "收到计划事件", plans > 0, format!("事件 {events} 条")),
        item(
            "L3",
            "实际上报的任务与状态都能识别",
            odd.is_empty(),
            listed(&odd, 12, "；"),
        ),
        Criterion {
            level: Level::Should,
            ..item(
                "L4",
                "只读发现耗时不超过超时上限的一半",
                within_half(took, setup.observe_timeout),
                format!("{took} ms"),
            )
        },
    ]
}

fn short(value: &Value) -> String {
    shown(Some(value)).chars().take(40).collect()
}

// -- the record ----------------------------------------------------------------

/// Where a project's last check is kept.
pub fn record_file(private: &Path, name: &str) -> PathBuf {
    private.join("admission").join(format!("{name}.json"))
}

fn read_record(private: &Path, name: &str) -> Option<Map<String, Value>> {
    let raw = fs::read(record_file(private, name)).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn save_record(setup: &Setup, report: &Report) -> io::Result<PathBuf> {
    // Scheduling refuses a private directory that is not 0700.
    storage::private_folder(&setup.private)?;
    let folder = setup.private.join("admission");
    storage::private_folder(&folder)?;
    fs::set_permissions(&folder, Permissions::from_mode(0o700))?;
    let path = record_file(&setup.private, &setup.name);
    storage::replace_json(&path, &serde_json::to_value(report)?)?;
    Ok(path)
}

/// The manifest digest of the project's last check, when it passed.
pub fn passed_digest(private: &Path, name: &str) -> Option<String> {
    let record = read_record(private, name)?;
    if record.get("passed") != Some(&Value::Bool(true)) {
        return None;
    }
    record.get("digest")?.as_str().map(str::to_owned)
}

/// Whether the project's current manifest passed; the error says why it may not run.
pub fn admitted(project: &ManifestProject) -> Result<(), String> {
    let setup = project.setup();
    let Some(record) = read_record(&setup.private, &setup.name) else {
        let manifest = setup.manifest_path.as_deref().unwrap_or(Path::new(""));
        return Err(format!(
            "尚未通过准入检查，请先运行：autocontrol check --manifest {}",
            manifest.display()
        ));
    };
    if record.get("digest").and_then(Value::as_str) != Some(project.manifest().digest()) {
        return Err("接入清单已变更，请重新运行准入检查".to_owned());
    }
    if record.get("passed") != Some(&Value::Bool(true)) {
        return Err(format!(
            "最近一次准入检查未通过，请查看 {}",
            record_file(&setup.private, &setup.name).display()
        ));
    }
    Ok(())
}

/// The report as the command line prints it.
pub fn format_report(report: &Report) -> String {
    let mut lines = vec![format!(
        "准入检查：{}  {}",
        report.project.as_deref().unwrap_or("?"),
        if report.passed { "通过" } else { "未通过" }
    )];
    for item in &report.criteria {
        let (level, failed) = match item.level {
            Level::Must => ("必须", "✗"),
            Level::Should => ("建议", "△"),
        };
        let mark = if item.passed { "✓" } else { failed };
        lines.push(format!("  {mark} {} [{level}] {}", item.id, item.title));
        if !item.detail.is_empty() {
            lines.push(format!("      {}", item.detail));
        }
    }
    if let Some(observe) = &report.observe {
        lines.push(format!(
            "  只读发现：退出码 {}，结果 {}，耗时 {} ms，事件 {}（拒绝 {}）",
            shown(Some(&observe.exit_code)),
            shown(Some(&observe.execution)),
            shown(Some(&observe.duration_ms)),
            observe.events,
            observe.events_rejected
        ));
    }
    if let Some(path) = &report.saved_to {
        lines.push(format!("  记录：{path}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests;
