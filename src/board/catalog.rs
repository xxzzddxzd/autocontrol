//! A project's daily checklist described as data.
//!
//! Port of `autocontrol/board/catalog.py`. The catalog names every task the
//! board may show, the section (phase) it is listed under, and the words that
//! translate worker statuses and reason codes into the board's ten display
//! states. Unknown task ids, statuses and reasons never reach the board.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

use serde_json::{Map, Value};

use crate::protocol::Vocabulary;

/// Error codes share the protocol's nonnegative current field; the unit keeps
/// the sign explicit without changing the protocol for ordinary progress.
pub const ERROR_CODE_UNITS: &[&str] = &["错误码", "负错误码"];

/// Reason codes the generic board itself produces.
pub const BOARD_REASONS: &[(&str, &str)] = &[
    ("failure", "执行失败，未收到该项成功结果"),
    ("state_unavailable", "服务器尚未提供该项状态"),
    ("unsupported", "尚无处理流程"),
    ("ended_without_result", "执行已结束，但该项未返回结果"),
    ("worker_unavailable", "执行器未返回状态"),
    (
        "completed_observation_retained",
        "本日已确认完成；本次未返回新状态",
    ),
    ("round_harvested", "本轮已完成，下一轮继续"),
    ("window_ended", "今天的开放时段已结束，未完成"),
];

/// Short labels the board itself uses on a task line.
pub const BOARD_SHORT_REASONS: &[(&str, &str)] = &[("window_ended", "已错过")];

/// An enum whose variants are fixed words in manifests, reports and saved state.
macro_rules! word_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident = $word:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $word),+
                }
            }

            pub fn parse(word: &str) -> Option<Self> {
                match word {
                    $($word => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

word_enum! {
    /// The board's display states.
    Status {
        NotStarted = "not_started",
        Incomplete = "incomplete",
        Running = "running",
        Complete = "complete",
        Waiting = "waiting",
        Blocked = "blocked",
        Failed = "failed",
        ResultUnavailable = "result_unavailable",
        Unsupported = "unsupported",
        Closed = "closed",
    }
}

word_enum! {
    /// A daily target, a concrete piece of a phase, or a sub-step shown under
    /// its parent (a step never proves the parent complete).
    TaskKind {
        Goal = "goal",
        Job = "job",
        Step = "step",
    }
}

word_enum! {
    /// What creates the work. `Window` work exists only while the server opens
    /// it today; `Round` work regenerates between rounds.
    Demand {
        Daily = "daily",
        Weekly = "weekly",
        Window = "window",
        Round = "round",
    }
}

word_enum! {
    /// What finishes today's part of a task.
    Endpoint {
        Target = "target",
        Once = "once",
        Claim = "claim",
    }
}

/// When a raw worker status appears in several groups, the earlier group wins.
/// `Running` is not a group: only the word itself means running.
pub const GROUP_ORDER: [Status; 9] = [
    Status::Complete,
    Status::Closed,
    Status::Waiting,
    Status::Blocked,
    Status::Unsupported,
    Status::Failed,
    Status::ResultUnavailable,
    Status::Incomplete,
    Status::NotStarted,
];

/// The reason shown for a state when the report gives no known one.
pub const fn default_reason(state: Status) -> Option<&'static str> {
    match state {
        Status::Failed => Some("failure"),
        Status::ResultUnavailable => Some("state_unavailable"),
        Status::Unsupported => Some("unsupported"),
        _ => None,
    }
}

/// A task report's counts, as the worker sent them.
pub type Counts = Map<String, Value>;

/// A project's own reading of a raw status no group lists.
pub type StatusHook = Box<dyn Fn(&str, &Counts) -> Option<Status> + Send + Sync>;

/// One checklist entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    pub key: String,
    pub title: String,
    /// Empty on a step that is listed in its parent's section.
    pub section: String,
    pub kind: TaskKind,
    pub parent: Option<String>,
    /// Listed in the fixed plan before any worker reports.
    pub seed: bool,
    /// Pairs of count keys that derive `current/total`.
    pub progress: Vec<(String, String)>,
    pub unit: Option<String>,
    pub next_run_count: Option<String>,
    pub demand: Option<Demand>,
    pub endpoint: Option<Endpoint>,
    /// Counts open activities no module handles.
    pub discovery: bool,
    /// Text after a finished row's time; its `{count_key}` fields come from the
    /// row's counts.
    pub done_text: Option<String>,
    /// The same for an unfinished row: shown instead of its progress and short
    /// reason.
    pub progress_text: Option<String>,
    /// The phase that runs it when that is not its section's phase.
    pub phase: Option<String>,
}

impl TaskSpec {
    /// A goal with nothing else set; fill in the rest with struct update syntax.
    pub fn new(key: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            title: title.into(),
            section: String::new(),
            kind: TaskKind::Goal,
            parent: None,
            seed: false,
            progress: Vec::new(),
            unit: None,
            next_run_count: None,
            demand: None,
            endpoint: None,
            discovery: false,
            done_text: None,
            progress_text: None,
            phase: None,
        }
    }
}

/// A group of tasks, normally one worker phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub key: String,
    pub title: String,
    /// A goal that stands in for the section's jobs until the phase reports
    /// them individually; then the jobs replace it on the board.
    pub aggregate: Option<String>,
}

/// Why a catalog could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    DuplicateTask(String),
    StepParent(String),
    UnknownSection(String),
    UnknownAggregate(String),
    UnknownRoundTask(String),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTask(key) => write!(f, "duplicate task key {key}"),
            Self::StepParent(key) => write!(f, "step {key} needs a goal or job parent"),
            Self::UnknownSection(key) => write!(f, "unknown section for {key}"),
            Self::UnknownAggregate(key) => write!(f, "unknown aggregate {key}"),
            Self::UnknownRoundTask(key) => write!(f, "unknown round task {key}"),
        }
    }
}

impl std::error::Error for CatalogError {}

/// Everything a catalog is built from.
pub struct CatalogConfig {
    pub project: String,
    pub display_name: String,
    pub sections: Vec<Section>,
    pub tasks: Vec<TaskSpec>,
    /// The project's phases in order; each key appears once.
    pub phases: Vec<(String, String)>,
    /// The section of a phase whose section has another key.
    pub phase_sections: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, String>,
    pub status_groups: BTreeMap<Status, Vec<String>>,
    pub status_hook: Option<StatusHook>,
    pub reasons: BTreeMap<String, String>,
    pub short_reasons: BTreeMap<String, String>,
    pub request_problems: BTreeSet<String>,
    pub count_keys: BTreeSet<String>,
    pub units: BTreeSet<String>,
    pub plan_kinds: BTreeSet<TaskKind>,
    pub day_done_reasons: BTreeSet<String>,
    pub round_tasks: BTreeMap<String, BTreeSet<String>>,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        Self {
            project: String::new(),
            display_name: String::new(),
            sections: Vec::new(),
            tasks: Vec::new(),
            phases: Vec::new(),
            phase_sections: BTreeMap::new(),
            aliases: BTreeMap::new(),
            status_groups: BTreeMap::new(),
            status_hook: None,
            reasons: BTreeMap::new(),
            short_reasons: BTreeMap::new(),
            request_problems: BTreeSet::new(),
            count_keys: BTreeSet::new(),
            units: BTreeSet::new(),
            plan_kinds: BTreeSet::from([TaskKind::Goal]),
            day_done_reasons: BTreeSet::new(),
            round_tasks: BTreeMap::new(),
        }
    }
}

/// A checked catalog.
pub struct Catalog {
    pub project: String,
    pub display_name: String,
    pub sections: Vec<Section>,
    pub phases: Vec<(String, String)>,
    pub reasons: BTreeMap<String, String>,
    pub short_reasons: BTreeMap<String, String>,
    pub request_problems: BTreeSet<String>,
    pub count_keys: BTreeSet<String>,
    pub units: BTreeSet<String>,
    /// Task kinds a read-only plan may report (adapters: goals only).
    pub plan_kinds: BTreeSet<TaskKind>,
    /// Reasons meaning nothing more can happen before the next service day.
    pub day_done_reasons: BTreeSet<String>,
    /// Per-round tasks: their state regenerates between rounds, so a round
    /// whose own job harvested them counts them done until the next round. The
    /// values are extra raw statuses or reasons that mean "harvested" besides a
    /// complete state. A step key stands for its parent when the parent's own
    /// job reports under the step's id.
    pub round_tasks: BTreeMap<String, BTreeSet<String>>,
    tasks: Vec<TaskSpec>,
    /// Each task's position in `tasks`, which is its order on the board.
    index: HashMap<String, usize>,
    phase_sections: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
    raw_statuses: HashMap<String, Status>,
    status_hook: Option<StatusHook>,
}

impl Catalog {
    pub fn new(config: CatalogConfig) -> Result<Self, CatalogError> {
        let section_keys: HashSet<&str> = config
            .sections
            .iter()
            .map(|section| section.key.as_str())
            .collect();

        let mut index: HashMap<String, usize> = HashMap::with_capacity(config.tasks.len());
        for (position, spec) in config.tasks.iter().enumerate() {
            if index.insert(spec.key.clone(), position).is_some() {
                return Err(CatalogError::DuplicateTask(spec.key.clone()));
            }
        }

        let mut tasks = Vec::with_capacity(config.tasks.len());
        for spec in &config.tasks {
            let mut spec = spec.clone();
            if spec.kind == TaskKind::Step {
                let parent = spec
                    .parent
                    .as_deref()
                    .and_then(|key| index.get(key))
                    .map(|&position| &config.tasks[position])
                    .filter(|parent| parent.kind != TaskKind::Step)
                    .ok_or_else(|| CatalogError::StepParent(spec.key.clone()))?;
                if spec.section.is_empty() {
                    spec.section = parent.section.clone();
                }
            }
            if !section_keys.contains(spec.section.as_str()) {
                return Err(CatalogError::UnknownSection(spec.key));
            }
            tasks.push(spec);
        }

        for section in &config.sections {
            if let Some(aggregate) = &section.aggregate {
                if !index.contains_key(aggregate) {
                    return Err(CatalogError::UnknownAggregate(aggregate.clone()));
                }
            }
        }
        if let Some(key) = config
            .round_tasks
            .keys()
            .find(|key| !index.contains_key(key.as_str()))
        {
            return Err(CatalogError::UnknownRoundTask(key.clone()));
        }

        let phase_sections: BTreeMap<String, String> = config
            .phases
            .iter()
            .filter_map(|(phase, _)| {
                let section = config.phase_sections.get(phase).unwrap_or(phase);
                section_keys
                    .contains(section.as_str())
                    .then(|| (phase.clone(), section.clone()))
            })
            .collect();

        let mut raw_statuses: HashMap<String, Status> = Status::ALL
            .iter()
            .map(|status| (status.as_str().to_owned(), *status))
            .collect();
        for group in GROUP_ORDER {
            for raw in config.status_groups.get(&group).into_iter().flatten() {
                raw_statuses.entry(raw.clone()).or_insert(group);
            }
        }

        Ok(Self {
            project: config.project,
            display_name: config.display_name,
            sections: config.sections,
            phases: config.phases,
            reasons: with_defaults(BOARD_REASONS, config.reasons),
            short_reasons: with_defaults(BOARD_SHORT_REASONS, config.short_reasons),
            request_problems: config.request_problems,
            count_keys: config.count_keys,
            units: config.units,
            plan_kinds: config.plan_kinds,
            day_done_reasons: config.day_done_reasons,
            round_tasks: config.round_tasks,
            tasks,
            index,
            phase_sections,
            aliases: config.aliases,
            raw_statuses,
            status_hook: config.status_hook,
        })
    }

    /// Every task in board order.
    pub fn tasks(&self) -> &[TaskSpec] {
        &self.tasks
    }

    pub fn task(&self, key: &str) -> Option<&TaskSpec> {
        self.index.get(key).map(|&position| &self.tasks[position])
    }

    /// A task's position on the board.
    pub fn order(&self, key: &str) -> Option<usize> {
        self.index.get(key).copied()
    }

    pub fn title(&self, key: &str) -> Option<&str> {
        self.task(key).map(|spec| spec.title.as_str())
    }

    /// Map a worker task name (with `_actions` suffix or alias) to a key.
    pub fn task_id(&self, value: &str) -> Option<&str> {
        let value = value.strip_suffix("_actions").unwrap_or(value);
        let key = self.aliases.get(value).map_or(value, String::as_str);
        self.index.get_key_value(key).map(|(key, _)| key.as_str())
    }

    /// Translate a raw worker status into a display state. `None` is a report
    /// with no status text.
    pub fn normalize(&self, raw: Option<&str>, counts: Option<&Counts>) -> Status {
        let empty = Counts::new();
        raw.and_then(|raw| self.display_status(raw, counts.unwrap_or(&empty)))
            .unwrap_or(Status::ResultUnavailable)
    }

    /// Whether a raw worker status has an explicit display mapping.
    pub fn maps(&self, raw: &str) -> bool {
        self.display_status(raw, &Counts::new()).is_some()
    }

    fn display_status(&self, raw: &str, counts: &Counts) -> Option<Status> {
        self.raw_statuses
            .get(raw)
            .copied()
            .or_else(|| self.status_hook.as_ref().and_then(|hook| hook(raw, counts)))
    }

    /// A known reason code for this observation, or the state's default.
    pub fn reason(&self, source: &Map<String, Value>, state: Status) -> Option<&str> {
        ["reason", "status"]
            .into_iter()
            .filter_map(|field| source.get(field).and_then(Value::as_str))
            .find_map(|value| self.reasons.get_key_value(value))
            .map(|(code, _)| code.as_str())
            .or_else(|| default_reason(state))
    }

    /// The section a phase's tasks are listed under; the phase's own key when
    /// it has none.
    pub fn phase_section<'a>(&'a self, phase: &'a str) -> &'a str {
        self.phase_sections.get(phase).map_or(phase, String::as_str)
    }

    /// The section of the phase that runs a task (its own section unless the
    /// task names a phase).
    pub fn run_section(&self, key: &str) -> Option<&str> {
        let spec = self.task(key)?;
        match spec.phase.as_deref() {
            Some(phase) if !phase.is_empty() => Some(self.phase_section(phase)),
            _ => Some(spec.section.as_str()),
        }
    }

    /// The keys of a section's tasks, in board order.
    pub fn section_tasks(&self, section: &str) -> Vec<&str> {
        self.tasks
            .iter()
            .filter(|spec| spec.section == section)
            .map(|spec| spec.key.as_str())
            .collect()
    }
}

impl Vocabulary for Catalog {
    fn has_task(&self, task: &str) -> bool {
        self.index.contains_key(task)
    }

    fn has_reason(&self, reason: &str) -> bool {
        self.reasons.contains_key(reason)
    }

    fn has_unit(&self, unit: &str) -> bool {
        self.units.contains(unit)
    }

    fn has_count_key(&self, key: &str) -> bool {
        self.count_keys.contains(key)
    }
}

/// Slotted phases on their idle times: a task of the phase's section last
/// reported `blocked` with the reason the schedule names for it.
/// `idle_reasons` maps a phase to that reason.
pub fn idle_phases(
    catalog: &Catalog,
    idle_reasons: &BTreeMap<String, String>,
    rows: &[Value],
) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for row in rows {
        if text(row, "status") != Some(Status::Blocked.as_str()) {
            continue;
        }
        let Some(spec) = text(row, "task_id").and_then(|key| catalog.task(key)) else {
            continue;
        };
        let reason = text(row, "reason");
        for (phase, idle_reason) in idle_reasons {
            if reason == Some(idle_reason.as_str()) && spec.section == catalog.phase_section(phase)
            {
                found.insert(phase.clone());
            }
        }
    }
    found
}

fn text<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row.get(field).and_then(Value::as_str)
}

/// The board's own words with the project's added; the project's text wins.
fn with_defaults(
    defaults: &[(&str, &str)],
    project: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut words: BTreeMap<String, String> = defaults
        .iter()
        .map(|(code, label)| ((*code).to_owned(), (*label).to_owned()))
        .collect();
    words.extend(project);
    words
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn section(key: &str) -> Section {
        Section {
            key: key.to_owned(),
            title: key.to_owned(),
            aggregate: None,
        }
    }

    fn task(key: &str, section: &str) -> TaskSpec {
        TaskSpec {
            section: section.to_owned(),
            ..TaskSpec::new(key, key)
        }
    }

    fn step(key: &str, parent: &str) -> TaskSpec {
        TaskSpec {
            kind: TaskKind::Step,
            parent: Some(parent.to_owned()),
            ..TaskSpec::new(key, key)
        }
    }

    fn words(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        with_defaults(pairs, BTreeMap::new())
    }

    /// Sections 'daily' and 'shop'; phase 'mall' is listed under 'shop' and
    /// phase 'night' has no section.
    fn config(tasks: Vec<TaskSpec>) -> CatalogConfig {
        CatalogConfig {
            project: "x".to_owned(),
            display_name: "x".to_owned(),
            sections: vec![section("daily"), section("shop")],
            tasks,
            phases: ["daily", "mall", "night"]
                .map(|phase| (phase.to_owned(), phase.to_owned()))
                .to_vec(),
            phase_sections: words(&[("mall", "shop")]),
            ..CatalogConfig::default()
        }
    }

    fn build(tasks: Vec<TaskSpec>) -> Catalog {
        Catalog::new(config(tasks)).unwrap()
    }

    #[test]
    fn every_word_parses_back_to_its_variant() {
        assert_eq!(Status::ALL.len(), 10);
        for status in Status::ALL {
            assert_eq!(Status::parse(status.as_str()), Some(*status));
        }
        assert_eq!(TaskKind::parse("step"), Some(TaskKind::Step));
        assert_eq!(Demand::parse("window"), Some(Demand::Window));
        assert_eq!(Endpoint::parse("claim"), Some(Endpoint::Claim));
        assert_eq!(Status::parse("done"), None);
    }

    #[test]
    fn invalid_catalogs_are_refused() {
        let error = |tasks| Catalog::new(config(tasks)).err();
        assert_eq!(
            error(vec![task("a", "daily"), task("a", "shop")]),
            Some(CatalogError::DuplicateTask("a".to_owned()))
        );
        assert_eq!(
            error(vec![task("a", "nowhere")]),
            Some(CatalogError::UnknownSection("a".to_owned()))
        );
        assert_eq!(
            error(vec![step("s", "missing")]),
            Some(CatalogError::StepParent("s".to_owned()))
        );
        assert_eq!(
            error(vec![task("a", "daily"), step("s", "a"), step("t", "s")]),
            Some(CatalogError::StepParent("t".to_owned()))
        );

        let mut setup = config(vec![task("a", "daily")]);
        setup.sections[0].aggregate = Some("missing".to_owned());
        assert_eq!(
            Catalog::new(setup).err(),
            Some(CatalogError::UnknownAggregate("missing".to_owned()))
        );
    }

    #[test]
    fn round_tasks_must_name_known_tasks() {
        let with_round = |key: &str| {
            let mut setup = config(vec![task("a", "daily"), step("s", "a")]);
            setup.round_tasks = BTreeMap::from([(key.to_owned(), BTreeSet::new())]);
            Catalog::new(setup)
        };
        // A step stands for its parent.
        assert!(with_round("s").unwrap().round_tasks.contains_key("s"));
        assert_eq!(
            with_round("missing").err(),
            Some(CatalogError::UnknownRoundTask("missing".to_owned()))
        );
    }

    #[test]
    fn a_step_takes_its_parents_section_unless_it_names_one() {
        let own = TaskSpec {
            section: "daily".to_owned(),
            ..step("own", "a")
        };
        // A step may come before its parent.
        let catalog = build(vec![step("s", "a"), task("a", "shop"), own]);
        assert_eq!(catalog.section_tasks("shop"), ["s", "a"]);
        assert_eq!(catalog.section_tasks("daily"), ["own"]);
        assert_eq!(catalog.order("own"), Some(2));
        assert_eq!(catalog.title("a"), Some("a"));
        assert_eq!(catalog.title("missing"), None);
    }

    #[test]
    fn worker_task_names_map_to_keys() {
        let mut setup = config(vec![task("mail", "daily")]);
        setup.aliases = words(&[("post", "mail"), ("gone", "missing")]);
        let catalog = Catalog::new(setup).unwrap();
        for name in ["mail", "mail_actions", "post", "post_actions"] {
            assert_eq!(catalog.task_id(name), Some("mail"), "{name}");
        }
        for name in ["gone", "other", "mail_actions_actions", ""] {
            assert_eq!(catalog.task_id(name), None, "{name}");
        }
    }

    #[test]
    fn raw_statuses_become_display_states() {
        let raw = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
        let mut setup = config(Vec::new());
        setup.status_groups = BTreeMap::from([
            (Status::Failed, raw(&["error", "skipped"])),
            (Status::Complete, raw(&["skipped", "failed"])),
            (Status::Running, raw(&["working"])),
        ]);
        setup.status_hook = Some(Box::new(|raw: &str, counts: &Counts| match raw {
            "partial" if counts.contains_key("done") => Some(Status::Incomplete),
            "later" => Some(Status::Waiting),
            _ => None,
        }));
        let catalog = Catalog::new(setup).unwrap();
        let state = |raw| catalog.normalize(Some(raw), None);

        assert_eq!(state("error"), Status::Failed);
        assert_eq!(state("skipped"), Status::Complete); // the earlier group wins
        assert_eq!(state("failed"), Status::Failed); // a display state keeps its meaning
        assert_eq!(state("working"), Status::ResultUnavailable); // running is no group
        assert_eq!(state("later"), Status::Waiting);
        assert_eq!(state("unknown"), Status::ResultUnavailable);
        assert_eq!(catalog.normalize(None, None), Status::ResultUnavailable);

        let counts: Counts = [("done".to_owned(), json!(1))].into_iter().collect();
        assert_eq!(
            catalog.normalize(Some("partial"), Some(&counts)),
            Status::Incomplete
        );
        assert_eq!(state("partial"), Status::ResultUnavailable);

        assert!(catalog.maps("running") && catalog.maps("skipped") && catalog.maps("later"));
        assert!(!catalog.maps("working") && !catalog.maps("partial"));
    }

    #[test]
    fn only_known_reasons_are_shown() {
        let mut setup = config(Vec::new());
        setup.reasons = words(&[("login_required", "需要登录"), ("failure", "失败")]);
        let catalog = Catalog::new(setup).unwrap();
        let reason = |row: Value, state| {
            catalog
                .reason(row.as_object().unwrap(), state)
                .map(str::to_owned)
        };

        let known = json!({"reason": "login_required", "status": "unsupported"});
        assert_eq!(
            reason(known, Status::Blocked).as_deref(),
            Some("login_required")
        );
        let from_status = json!({"reason": "nope", "status": "unsupported"});
        assert_eq!(
            reason(from_status, Status::Blocked).as_deref(),
            Some("unsupported")
        );
        assert_eq!(
            reason(json!({"reason": "nope"}), Status::Failed).as_deref(),
            Some("failure")
        );
        assert_eq!(reason(json!({"reason": 3}), Status::Complete), None);

        assert_eq!(catalog.reasons["failure"], "失败"); // the project's text wins
        assert_eq!(catalog.short_reasons["window_ended"], "已错过");
    }

    #[test]
    fn a_task_runs_in_the_section_of_its_phase() {
        let run_by = |key: &str, phase: &str| TaskSpec {
            phase: Some(phase.to_owned()),
            ..task(key, "daily")
        };
        let catalog = build(vec![
            task("mail", "daily"),
            run_by("signin", "mall"),
            run_by("late", "night"),
        ]);
        assert_eq!(catalog.run_section("mail"), Some("daily"));
        assert_eq!(catalog.run_section("signin"), Some("shop"));
        assert_eq!(catalog.run_section("late"), Some("night"));
        assert_eq!(catalog.run_section("missing"), None);
    }

    #[test]
    fn a_phase_is_idle_when_its_section_reports_the_idle_reason() {
        let catalog = build(vec![task("mail", "daily"), task("buy", "shop")]);
        let idle_reasons = words(&[("mall", "not_open")]);
        let idle = |row: Value| idle_phases(&catalog, &idle_reasons, &[row]);

        let row = json!({"task_id": "buy", "status": "blocked", "reason": "not_open"});
        assert_eq!(idle(row), BTreeSet::from(["mall".to_owned()]));
        for row in [
            json!({"task_id": "buy", "status": "failed", "reason": "not_open"}),
            json!({"task_id": "buy", "status": "blocked", "reason": "other"}),
            json!({"task_id": "buy", "status": "blocked"}),
            json!({"task_id": "mail", "status": "blocked", "reason": "not_open"}),
            json!({"task_id": 1, "status": "blocked", "reason": "not_open"}),
            json!(3),
        ] {
            assert!(idle(row.clone()).is_empty(), "{row}");
        }
    }

    #[test]
    fn the_catalog_is_the_protocols_vocabulary() {
        let mut setup = config(vec![task("mail", "daily")]);
        setup.units = BTreeSet::from(["次".to_owned()]);
        setup.count_keys = BTreeSet::from(["done".to_owned()]);
        let catalog = Catalog::new(setup).unwrap();
        assert!(catalog.has_task("mail") && !catalog.has_task("other"));
        assert!(catalog.has_reason("failure") && !catalog.has_reason("other"));
        assert!(catalog.has_unit("次") && !catalog.has_unit("other"));
        assert!(catalog.has_count_key("done") && !catalog.has_count_key("other"));
    }
}
