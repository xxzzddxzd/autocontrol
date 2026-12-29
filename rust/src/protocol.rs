//! The worker protocol: checks what a script reports and turns its progress lines
//! into the console's internal events.
//!
//! Port of `autocontrol/protocol.py`. The JSON reader is stricter than Python's in
//! cases no conforming worker produces: `NaN`, `Infinity`, lone surrogates and
//! out-of-range numbers make the whole line `event_not_json`.

use std::ops::Range;

use serde::{Serialize, Serializer};
use serde_json::{Map, Number, Value};

mod constants;
mod result;

pub use constants::*;
pub use result::{PhaseResult, parse_result};
pub(crate) use result::{ascii_json_len, is_error_type};

const MAX_COUNT: u64 = 1 << 53;
const EVENT_FIELDS: [&str; 6] = ["v", "kind", "seq", "ts", "run", "day"];

/// The words a project's catalog allows in a report.
pub trait Vocabulary {
    fn has_task(&self, task: &str) -> bool;
    fn has_reason(&self, reason: &str) -> bool;
    fn has_unit(&self, unit: &str) -> bool;
    fn has_count_key(&self, key: &str) -> bool;
}

/// Collects fixed-text protocol violations and ignored fields.
#[derive(Debug, Default)]
pub struct Violations {
    pub errors: Vec<String>,
    pub ignored: Vec<String>,
}

impl Violations {
    pub fn add(&mut self, code: &str) {
        if self.errors.len() < MAX_VIOLATIONS {
            self.errors.push(code.to_owned());
        }
    }

    pub fn add_at(&mut self, code: &str, place: &str) {
        self.add(&format!("{code}@{place}"));
    }

    pub fn ignore(&mut self, place: String) {
        if self.ignored.len() < MAX_VIOLATIONS {
            self.ignored.push(place);
        }
    }

    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }
}

/// One task's validated state. The field order is the key order in the output.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TaskState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<Number>,
    #[serde(skip_serializing_if = "Vec::is_empty", serialize_with = "as_map")]
    pub counts: Vec<(String, u64)>,
}

/// A validated progress line in the shape the projection reads.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Event {
    pub kind: &'static str,
    pub phase: String,
    pub sequence: u64,
    pub generation: String,
    pub observed_at: Number,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_day: Option<String>,
    #[serde(flatten)]
    pub detail: Detail,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Detail {
    Plan { plan: Plan },
    Task(TaskReport),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Plan {
    pub full_checklist_summary: Checklist,
    pub dynamic_candidates: Vec<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_day: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Checklist {
    #[serde(serialize_with = "as_map")]
    pub goals: Vec<(String, TaskState)>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TaskReport {
    #[serde(flatten)]
    pub state: TaskState,
    pub task_id: String,
}

/// Write pairs as a JSON object, keeping the order the worker sent.
fn as_map<S: Serializer, V: Serialize>(
    pairs: &[(String, V)],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(pairs.iter().map(|(key, value)| (key, value)))
}

fn count(value: &Value) -> Option<u64> {
    value.as_u64().filter(|number| *number <= MAX_COUNT)
}

fn seconds(number: &Number) -> f64 {
    number.as_f64().unwrap_or(f64::NAN)
}

fn epoch(value: &Value) -> Option<Number> {
    let Value::Number(number) = value else {
        return None;
    };
    let at = seconds(number);
    (at.is_finite() && at > 0.0 && at < MAX_EPOCH).then(|| number.clone())
}

/// A real calendar day written exactly as `YYYY-MM-DD`.
pub fn valid_day(text: &str) -> bool {
    let bytes = text.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        });
    if !shaped {
        return false;
    }
    let number = |range: Range<usize>| {
        bytes[range]
            .iter()
            .fold(0u32, |total, byte| total * 10 + u32::from(byte - b'0'))
    };
    let (year, month, day) = (number(0..4), number(5..7), number(8..10));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    year >= 1 && (1..=days).contains(&day)
}

/// Name a field in a violation without echoing text that is not a plain id.
fn key_at(place: &str, key: Option<&str>) -> String {
    match key.filter(|key| is_task_id(key)) {
        Some(key) => format!("{place}.{key}"),
        None => format!("{place}.?"),
    }
}

/// A field's value; an explicit null counts as absent.
fn given<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    fields.get(key).filter(|value| !value.is_null())
}

fn known(words: &[&'static str], text: &str) -> Option<&'static str> {
    words.iter().copied().find(|word| *word == text)
}

/// Validate one TaskState object; unknown fields are ignored and noted.
pub fn task_state(
    value: &Value,
    catalog: &impl Vocabulary,
    report: &mut Violations,
    place: &str,
) -> Option<TaskState> {
    let Some(fields) = value.as_object() else {
        report.add_at("task_state_type", place);
        return None;
    };
    for key in fields.keys() {
        if !TASK_FIELDS.contains(&key.as_str()) {
            report.ignore(key_at(place, Some(key)));
        }
    }
    Some(read_state(fields, catalog, report, place))
}

fn read_state(
    fields: &Map<String, Value>,
    catalog: &impl Vocabulary,
    report: &mut Violations,
    place: &str,
) -> TaskState {
    let mut state = TaskState::default();
    if let Some(value) = given(fields, "status") {
        state.status = value.as_str().and_then(|text| known(STATUSES, text));
        if state.status.is_none() {
            report.add_at("status_unknown", place);
        }
    }
    if let Some(value) = given(fields, "reason") {
        match value.as_str().filter(|text| catalog.has_reason(text)) {
            Some(reason) => state.reason = Some(reason.to_owned()),
            None => report.add_at("reason_unknown", place),
        }
    }
    for (field, slot) in [("current", &mut state.current), ("total", &mut state.total)] {
        if let Some(value) = given(fields, field) {
            *slot = count(value);
            if slot.is_none() {
                report.add_at("number_invalid", &format!("{place}.{field}"));
            }
        }
    }
    if state.total == Some(0) {
        state.total = None;
    }
    if let Some(value) = given(fields, "unit") {
        match value.as_str().filter(|text| catalog.has_unit(text)) {
            Some(unit) => state.unit = Some(unit.to_owned()),
            None => report.add_at("unit_unknown", place),
        }
    }
    if let Some(value) = given(fields, "next_run_at") {
        state.next_run_at = epoch(value);
        if state.next_run_at.is_none() {
            report.add_at("time_invalid", &format!("{place}.next_run_at"));
        }
    }
    match given(fields, "counts") {
        None => {}
        Some(Value::Object(counts)) => {
            for (name, value) in counts {
                match count(value).filter(|_| catalog.has_count_key(name)) {
                    Some(number) => state.counts.push((name.clone(), number)),
                    None => report.add_at(
                        "count_invalid",
                        &key_at(&format!("{place}.counts"), Some(name)),
                    ),
                }
            }
        }
        Some(_) => report.add_at("counts_type", place),
    }
    state
}

pub fn task_states(
    value: Option<&Value>,
    catalog: &impl Vocabulary,
    report: &mut Violations,
    place: &str,
) -> Vec<(String, TaskState)> {
    let Some(tasks) = value.and_then(Value::as_object) else {
        report.add_at("tasks_type", place);
        return Vec::new();
    };
    let mut states = Vec::new();
    for (task, source) in tasks.iter().take(MAX_TASKS) {
        if !catalog.has_task(task) {
            report.add_at("task_unknown", &key_at(place, Some(task)));
            continue;
        }
        if let Some(state) = task_state(source, catalog, report, &format!("{place}.{task}")) {
            states.push((task.clone(), state));
        }
    }
    if tasks.len() > MAX_TASKS {
        report.add_at("too_many_tasks", place);
    }
    states
}

/// The valid wake times, sorted and without duplicates.
pub fn wake_times(value: Option<&Value>, report: &mut Violations, place: &str) -> Vec<Number> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Vec::new();
    };
    let Some(items) = value.as_array().filter(|items| items.len() <= MAX_WAKES) else {
        report.add_at("next_wake_invalid", place);
        return Vec::new();
    };
    let mut good: Vec<Number> = items.iter().filter_map(epoch).collect();
    if good.len() != items.len() {
        report.add_at("next_wake_invalid", place);
    }
    good.sort_by(|a, b| seconds(a).total_cmp(&seconds(b)));
    good.dedup_by_key(|number| seconds(number));
    good
}

/// Validate one raw progress line; return the console's internal event.
pub fn parse_event_line(
    line: &[u8],
    catalog: &impl Vocabulary,
    phase: &str,
    report: &mut Violations,
) -> Option<Event> {
    if line.len() > MAX_EVENT_BYTES {
        report.add("event_too_large");
        return None;
    }
    match serde_json::from_slice::<Value>(line) {
        Ok(event) => parse_event(&event, catalog, phase, report),
        Err(_) => {
            report.add("event_not_json");
            None
        }
    }
}

pub fn parse_event(
    event: &Value,
    catalog: &impl Vocabulary,
    phase: &str,
    report: &mut Violations,
) -> Option<Event> {
    let Some(event) = event.as_object() else {
        report.add("event_type");
        return None;
    };
    if event.get("v").and_then(Value::as_f64) != Some(VERSION as f64) {
        report.add("event_version");
        return None;
    }
    let Some(kind) = event
        .get("kind")
        .and_then(Value::as_str)
        .and_then(|text| known(EVENT_KINDS, text))
    else {
        report.add("event_kind");
        return None;
    };
    let Some(sequence) = event.get("seq").and_then(count).filter(|seq| *seq >= 1) else {
        report.add_at("event_seq", kind);
        return None;
    };
    let Some(observed_at) = event.get("ts").and_then(epoch) else {
        report.add_at("event_ts", kind);
        return None;
    };
    let generation = match event.get("run") {
        None => "worker",
        Some(Value::String(run)) if (1..=64).contains(&run.chars().count()) => run.as_str(),
        Some(_) => {
            report.add_at("event_run", kind);
            "worker"
        }
    };
    let mut game_day = None;
    if let Some(day) = given(event, "day") {
        match day.as_str().filter(|day| valid_day(day)) {
            Some(day) => game_day = Some(day.to_owned()),
            None => report.add_at("event_day", kind),
        }
    }
    let (kind, detail) = if kind == "plan" {
        let plan = read_plan(event, catalog, report, game_day.clone());
        (kind, Detail::Plan { plan })
    } else {
        let (kind, task) = read_task(event, kind, catalog, report)?;
        (kind, Detail::Task(task))
    };
    Some(Event {
        kind,
        phase: phase.to_owned(),
        sequence,
        generation: generation.to_owned(),
        observed_at,
        game_day,
        detail,
    })
}

fn read_plan(
    event: &Map<String, Value>,
    catalog: &impl Vocabulary,
    report: &mut Violations,
    game_day: Option<String>,
) -> Plan {
    for key in event.keys() {
        let key = key.as_str();
        if !EVENT_FIELDS.contains(&key) && !matches!(key, "tasks" | "next_wake") {
            report.ignore(key_at("plan", Some(key)));
        }
    }
    let goals = task_states(event.get("tasks"), catalog, report, "plan");
    let dynamic_candidates = wake_times(event.get("next_wake"), report, "plan.next_wake");
    Plan {
        full_checklist_summary: Checklist { goals },
        dynamic_candidates,
        game_day,
    }
}

/// Read a task event; the kind may change with the status it reports.
fn read_task(
    event: &Map<String, Value>,
    kind: &'static str,
    catalog: &impl Vocabulary,
    report: &mut Violations,
) -> Option<(&'static str, TaskReport)> {
    let task = event.get("task").and_then(Value::as_str);
    let Some(task_id) = task.filter(|task| catalog.has_task(task)) else {
        report.add_at("task_unknown", &key_at(kind, task));
        return None;
    };
    for key in event.keys() {
        let key = key.as_str();
        if !EVENT_FIELDS.contains(&key) && key != "task" && !TASK_FIELDS.contains(&key) {
            report.ignore(key_at(kind, Some(key)));
        }
    }
    let place = format!("{kind}.{task_id}");
    let mut state = read_state(event, catalog, report, &place);
    let mut kind = kind;
    if kind == "task_failed" {
        // e.g. result_unavailable: the projection keeps the given status.
        if *state.status.get_or_insert("failed") != "failed" {
            kind = "task_finished";
        }
    } else if kind == "task_finished" && state.status.is_none() {
        report.add_at("status_missing", &place);
        return None;
    }
    let task_id = task_id.to_owned();
    Some((kind, TaskReport { state, task_id }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    struct Words;

    impl Vocabulary for Words {
        fn has_task(&self, task: &str) -> bool {
            task == "mail"
        }
        fn has_reason(&self, reason: &str) -> bool {
            reason == "timeout"
        }
        fn has_unit(&self, unit: &str) -> bool {
            unit == "封"
        }
        fn has_count_key(&self, key: &str) -> bool {
            key == "claimed"
        }
    }

    fn parse(event: Value) -> (Option<Value>, Violations) {
        let mut report = Violations::default();
        let line = event.to_string();
        let parsed = parse_event_line(line.as_bytes(), &Words, "daily", &mut report);
        (
            parsed.map(|event| serde_json::to_value(event).unwrap()),
            report,
        )
    }

    #[test]
    fn a_failed_task_gets_its_status() {
        let (event, report) = parse(json!({
            "v": VERSION, "kind": "task_failed", "seq": 3, "ts": 1_750_000_000,
            "day": "2025-06-15", "task": "mail", "reason": "timeout", "total": 0
        }));
        assert_eq!(
            event.unwrap(),
            json!({
                "kind": "task_failed", "phase": "daily", "sequence": 3, "generation": "worker",
                "observed_at": 1_750_000_000, "game_day": "2025-06-15", "status": "failed",
                "reason": "timeout", "task_id": "mail"
            })
        );
        assert!(!report.has_errors());
    }

    #[test]
    fn a_failed_task_with_another_status_counts_as_finished() {
        let (event, _) = parse(json!({
            "v": VERSION, "kind": "task_failed", "seq": 1, "ts": 1_750_000_000,
            "task": "mail", "status": "blocked"
        }));
        let event = event.unwrap();
        assert_eq!(event["kind"], "task_finished");
        assert_eq!(event["status"], "blocked");
    }

    #[test]
    fn a_finished_task_needs_a_status() {
        let (event, report) = parse(json!({
            "v": VERSION, "kind": "task_finished", "seq": 1, "ts": 1_750_000_000, "task": "mail"
        }));
        assert_eq!(event, None);
        assert_eq!(report.errors, ["status_missing@task_finished.mail"]);
    }

    #[test]
    fn a_plan_keeps_known_tasks_and_sorts_its_wakes() {
        let (event, report) = parse(json!({
            "v": VERSION, "kind": "plan", "seq": 1, "ts": 1_750_000_000,
            "tasks": {"mail": {"status": "blocked", "counts": {"claimed": 2}}, "nope": {}},
            "next_wake": [1_750_000_200, 1_750_000_100.5, 1_750_000_200]
        }));
        assert_eq!(
            event.unwrap()["plan"],
            json!({
                "full_checklist_summary": {
                    "goals": {"mail": {"status": "blocked", "counts": {"claimed": 2}}}
                },
                "dynamic_candidates": [1_750_000_100.5, 1_750_000_200]
            })
        );
        assert_eq!(report.errors, ["task_unknown@plan.nope"]);
    }

    #[test]
    fn bad_fields_are_dropped_one_by_one() {
        let mut report = Violations::default();
        let state = task_state(
            &json!({"current": 1.0, "total": 5, "unit": "封", "next_run_at": true, "counts": []}),
            &Words,
            &mut report,
            "t",
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            json!({"total": 5, "unit": "封"})
        );
        assert_eq!(
            report.errors,
            [
                "number_invalid@t.current",
                "time_invalid@t.next_run_at",
                "counts_type@t"
            ]
        );
    }

    #[test]
    fn days_are_real_and_in_iso_form() {
        assert!(valid_day("2024-02-29"));
        for bad in [
            "2025-02-29",
            "2025-13-01",
            "2025-6-15",
            "20250615",
            "0000-01-01",
        ] {
            assert!(!valid_day(bad), "{bad}");
        }
    }
}
