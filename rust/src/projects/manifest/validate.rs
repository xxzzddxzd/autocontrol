//! The rules an `autocontrol.json` must meet.
//!
//! The messages are Python's. Two things differ: problems about the keys of one object are listed
//! in key order instead of file order, and a command placeholder is a plain `{name}` (Python also
//! takes conversions and format specs such as `{phase!r}`).

use std::collections::{BTreeMap, BTreeSet};

use jiff::tz::TimeZone;
use serde_json::{Map, Value};

use crate::board::card::elements::count_field;
use crate::board::catalog::{Demand, Endpoint, TaskKind};
use crate::protocol::{MAX_TASKS, STANDARD_REASONS, VERSION, is_task_id};
use crate::registry::valid_name;
use crate::schedule::clock;

pub(super) type Object = Map<String, Value>;

const MANIFEST_KEYS: &[&str] = &[
    "protocol",
    "name",
    "display_name",
    "workdir",
    "private",
    "lark_config",
    "command",
    "phases",
    "observe_phase",
    "timeouts",
    "schedule",
    "account_lock",
    "run_scope",
    "sections",
    "phase_titles",
    "tasks",
    "reasons",
    "short_reasons",
    "count_keys",
    "units",
];
const TASK_KEYS: &[&str] = &[
    "id",
    "title",
    "section",
    "kind",
    "parent",
    "seed",
    "demand",
    "endpoint",
    "discovery",
    "done_text",
    "progress_text",
    "phase",
];
const PLACEHOLDERS: &[&str] = &["phase", "service_day", "mode", "python"];
/// A row text is a few words around its `{count_key}` fields.
const ROW_WORDS: usize = 24;
const ROW_FIELDS: usize = 4;

/// Every problem found in a manifest (empty when valid).
pub fn validate_manifest(data: &Value) -> Vec<String> {
    let Some(data) = data.as_object() else {
        return vec!["manifest must be a JSON object".to_owned()];
    };
    let mut problems: Vec<String> = data
        .keys()
        .filter(|key| !MANIFEST_KEYS.contains(&key.as_str()))
        .map(|key| format!("unknown field: {key}"))
        .collect();
    check_identity(data, &mut problems);
    check_command(data, &mut problems);
    let phases = check_phases(data, &mut problems);
    check_schedule(data, &phases, &mut problems);
    if !flag(data, "run_scope") {
        problems.push("run_scope must be true or false".to_owned());
    }
    let sections = check_sections(data, &mut problems);
    if !texts(data.get("phase_titles"), 16) {
        problems.push("phase_titles must map phases to 1-16 character titles".to_owned());
    }
    check_tasks(data, &phases, &sections, &mut problems);
    check_words(data, &mut problems);
    problems
}

/// Up to `limit` lowercase letters, digits and underscores, the first a letter.
fn is_word(text: &str, limit: usize) -> bool {
    let bytes = text.as_bytes();
    bytes.len() <= limit
        && bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

fn is_phase(text: &str) -> bool {
    is_word(text, 32)
}

/// A reason code or a count key.
fn is_code(text: &str) -> bool {
    is_word(text, 48)
}

/// 1 to `limit` characters without card markup.
fn is_text(value: Option<&Value>, limit: usize) -> bool {
    value.and_then(Value::as_str).is_some_and(|text| {
        (1..=limit).contains(&text.chars().count()) && !text.contains(is_markup)
    })
}

fn is_markup(ch: char) -> bool {
    matches!(ch, '<' | '>' | '*' | '~' | '`' | '[' | ']' | '\n')
}

/// An object of texts, or nothing at all.
fn texts(value: Option<&Value>, limit: usize) -> bool {
    value.is_none_or(|value| {
        value
            .as_object()
            .is_some_and(|map| map.values().all(|text| is_text(Some(text), limit)))
    })
}

fn only(item: &Object, keys: &[&str]) -> bool {
    item.keys().all(|key| keys.contains(&key.as_str()))
}

/// The field, with an explicit null counting as absent.
pub(super) fn given<'a>(item: &'a Object, key: &str) -> Option<&'a Value> {
    item.get(key).filter(|value| !value.is_null())
}

/// The field is true, false or left out.
fn flag(item: &Object, key: &str) -> bool {
    item.get(key).is_none_or(Value::is_boolean)
}

/// The field is one of `words` or left out.
fn one_of(item: &Object, key: &str, words: &[&str]) -> bool {
    item.get(key)
        .is_none_or(|value| value.as_str().is_some_and(|text| words.contains(&text)))
}

fn is_path(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.is_empty())
}

fn clock_of(value: &Value) -> Option<i64> {
    clock(value.as_str()?).ok()
}

/// A non-empty list of clock times, each written once.
fn distinct_clocks(value: Option<&Value>) -> Option<Vec<i64>> {
    let list = value?.as_array().filter(|list| !list.is_empty())?;
    let written: BTreeSet<&str> = list.iter().filter_map(Value::as_str).collect();
    if written.len() != list.len() {
        return None;
    }
    list.iter().map(clock_of).collect()
}

fn check_identity(data: &Object, problems: &mut Vec<String>) {
    // Python compares with `!=`, for which `true` and `1.0` equal 1.
    let version = data.get("protocol").is_some_and(|value| {
        value.as_f64() == Some(f64::from(VERSION)) || value.as_bool() == Some(true)
    });
    if !version {
        problems.push(format!("protocol must be {VERSION}"));
    }
    if !data
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(valid_name)
    {
        problems.push("name must match [a-z][a-z0-9_-]{0,31}".to_owned());
    }
    if !is_text(data.get("display_name"), 32) {
        problems.push("display_name must be 1-32 plain characters".to_owned());
    }
    if !data.get("workdir").is_some_and(is_path) {
        problems.push("workdir must be a path".to_owned());
    }
    for key in ["private", "lark_config", "account_lock"] {
        if !given(data, key).is_none_or(is_path) {
            problems.push(format!("{key} must be a path or null"));
        }
    }
}

fn check_command(data: &Object, problems: &mut Vec<String>) {
    let parts: Option<Vec<&str>> =
        data.get("command")
            .and_then(Value::as_array)
            .and_then(|parts| {
                parts
                    .iter()
                    .map(|part| part.as_str().filter(|text| !text.is_empty()))
                    .collect()
            });
    match parts.filter(|parts| parts.iter().any(|part| part.contains("{phase}"))) {
        None => problems
            .push("command must be a non-empty list of strings containing \"{phase}\"".to_owned()),
        Some(parts) if !parts.iter().all(|part| placeholders_known(part)) => problems.push(
            "command placeholders must be {phase}, {service_day}, {mode} or {python}".to_owned(),
        ),
        Some(_) => {}
    }
}

/// Every brace is doubled or belongs to a known placeholder.
fn placeholders_known(part: &str) -> bool {
    let mut rest = part;
    while let Some(start) = rest.find(['{', '}']) {
        rest = &rest[start..];
        if rest.starts_with("{{") || rest.starts_with("}}") {
            rest = &rest[2..];
            continue;
        }
        let name = rest
            .strip_prefix('{')
            .and_then(|inner| inner.split_once('}'))
            .filter(|(name, _)| PLACEHOLDERS.contains(name));
        match name {
            Some((_, after)) => rest = after,
            None => return false,
        }
    }
    true
}

/// Checks the phases and their timeouts; returns the phases, or none when the list is unusable.
fn check_phases<'a>(data: &'a Object, problems: &mut Vec<String>) -> Vec<&'a str> {
    let phases: Option<Vec<&str>> =
        data.get("phases")
            .and_then(Value::as_array)
            .and_then(|phases| {
                phases
                    .iter()
                    .map(|phase| phase.as_str().filter(|text| is_phase(text)))
                    .collect()
            });
    let phases = phases.unwrap_or_default();
    if phases.is_empty() {
        problems.push("phases must be a non-empty list of [a-z][a-z0-9_]* names".to_owned());
    } else if phases.iter().collect::<BTreeSet<_>>().len() != phases.len() {
        problems.push("phases must be unique".to_owned());
    }
    let observe = data
        .get("observe_phase")
        .map_or(Some("status"), Value::as_str);
    if !observe.is_some_and(|name| is_phase(name) && !phases.contains(&name)) {
        problems.push("observe_phase must be a phase name not listed in phases".to_owned());
    }
    let timeouts = data.get("timeouts").is_none_or(|value| {
        value.as_object().is_some_and(|timeouts| {
            only(timeouts, &["phase", "observe"])
                && timeouts.values().all(|value| {
                    value
                        .as_f64()
                        .is_some_and(|seconds| (10.0..=86400.0).contains(&seconds))
                })
        })
    });
    if !timeouts {
        problems.push("timeouts must map phase/observe to 10-86400 seconds".to_owned());
    }
    phases
}

fn check_schedule(data: &Object, phases: &[&str], problems: &mut Vec<String>) {
    let Some(schedule) = data
        .get("schedule")
        .and_then(Value::as_object)
        .filter(|schedule| only(schedule, &["timezone", "reset", "times", "phases"]))
    else {
        problems
            .push("schedule must have timezone, reset and times (and optional phases)".to_owned());
        return;
    };
    let zone = schedule
        .get("timezone")
        .map_or(Some("Asia/Shanghai"), Value::as_str);
    if zone.is_none_or(|name| TimeZone::get(name).is_err()) {
        problems.push("schedule.timezone must be an IANA time zone".to_owned());
    }
    let is_clock = |value: &Value| clock_of(value).is_some();
    let times = schedule
        .get("times")
        .and_then(Value::as_array)
        .is_some_and(|times| !times.is_empty() && times.iter().all(is_clock));
    if !times || !schedule.get("reset").is_none_or(is_clock) {
        problems
            .push("schedule.times must be a non-empty list of HH:MM (and reset HH:MM)".to_owned());
    }
    match schedule.get("phases") {
        None => {}
        Some(Value::Object(own)) => check_own_times(own, phases, problems),
        Some(_) => {
            problems.push("schedule.phases must map phase names to {\"times\": [...]}".to_owned())
        }
    }
}

/// `schedule.phases`: phases that keep their own times instead of `schedule.times`.
fn check_own_times(own: &Object, phases: &[&str], problems: &mut Vec<String>) {
    for (name, item) in own {
        if !phases.contains(&name.as_str()) {
            problems.push(format!("schedule.phases.{name} is not a listed phase"));
        } else if !own_times_valid(item) {
            problems.push(format!(
                "schedule.phases.{name} must be {{\"times\": [distinct HH:MM], \"wake\": bool, \
                 \"until\": [one HH:MM deadline per time], \
                 \"idle\": {{\"reason\": code, \"times\": [distinct HH:MM]}}}}"
            ));
        }
    }
    if !phases.is_empty() && phases.iter().all(|phase| own.contains_key(*phase)) {
        problems.push("at least one phase must follow schedule.times".to_owned());
    }
}

fn own_times_valid(item: &Value) -> bool {
    let Some(item) = item
        .as_object()
        .filter(|item| only(item, &["times", "wake", "until", "idle"]) && flag(item, "wake"))
    else {
        return false;
    };
    let Some(times) = distinct_clocks(item.get("times")) else {
        return false;
    };
    let until = given(item, "until").is_none_or(|value| {
        value.as_array().is_some_and(|deadlines| {
            deadlines.len() == times.len()
                && deadlines
                    .iter()
                    .zip(&times)
                    .all(|(deadline, start)| clock_of(deadline).is_some_and(|end| end != *start))
        })
    });
    let idle = given(item, "idle").is_none_or(|value| {
        value.as_object().is_some_and(|idle| {
            only(idle, &["reason", "times"])
                && idle
                    .get("reason")
                    .and_then(Value::as_str)
                    .is_some_and(is_code)
                && distinct_clocks(idle.get("times")).is_some()
        })
    });
    until && idle
}

/// Returns the section keys as written, unusable ones included, so that one bad key is not
/// reported again for each of its tasks.
fn check_sections<'a>(data: &'a Object, problems: &mut Vec<String>) -> Vec<Option<&'a Value>> {
    let mut keys = Vec::new();
    let Some(sections) = data
        .get("sections")
        .and_then(Value::as_array)
        .filter(|sections| !sections.is_empty())
    else {
        problems.push("sections must be a non-empty list".to_owned());
        return keys;
    };
    for item in sections {
        let Some(item) = item
            .as_object()
            .filter(|item| only(item, &["key", "title", "aggregate"]))
        else {
            problems.push("each section needs key and title".to_owned());
            continue;
        };
        let key = given(item, "key");
        if !key.and_then(Value::as_str).is_some_and(is_phase) || keys.contains(&key) {
            problems.push("section keys must be unique [a-z][a-z0-9_]* names".to_owned());
        }
        if !is_text(item.get("title"), 16) {
            problems.push(format!(
                "section {} needs a 1-16 character title",
                repr(key)
            ));
        }
        keys.push(key);
    }
    keys
}

fn check_tasks(
    data: &Object,
    phases: &[&str],
    sections: &[Option<&Value>],
    problems: &mut Vec<String>,
) {
    let Some(tasks) = data
        .get("tasks")
        .and_then(Value::as_array)
        .filter(|tasks| (1..=MAX_TASKS).contains(&tasks.len()))
    else {
        problems.push(format!("tasks must be a list of 1-{MAX_TASKS} tasks"));
        return;
    };
    let declared: BTreeSet<&str> = data
        .get("count_keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let kinds: Vec<&str> = TaskKind::ALL.iter().map(|word| word.as_str()).collect();
    let demands: Vec<&str> = Demand::ALL.iter().map(|word| word.as_str()).collect();
    let endpoints: Vec<&str> = Endpoint::ALL.iter().map(|word| word.as_str()).collect();
    // The tasks so far, and whether each is a step.
    let mut steps: BTreeMap<&str, bool> = BTreeMap::new();

    for item in tasks {
        let Some(item) = item.as_object().filter(|item| only(item, TASK_KEYS)) else {
            problems.push(
                "each task needs id and title (and optional section, kind, parent, seed, \
                 demand, endpoint, discovery, done_text, progress_text, phase)"
                    .to_owned(),
            );
            continue;
        };
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| is_task_id(id) && !steps.contains_key(id))
        else {
            problems.push(format!(
                "task id {} must be unique [a-z][a-z0-9_]{{0,39}}",
                repr(item.get("id"))
            ));
            continue;
        };
        let step = item.get("kind").and_then(Value::as_str) == Some("step");
        steps.insert(id, step);
        if !is_text(item.get("title"), 20) {
            problems.push(format!("task {id} needs a 1-20 character title"));
        }
        if !one_of(item, "kind", &kinds) {
            problems.push(format!("task {id} kind must be goal, job or step"));
        }
        if step {
            let parent = item.get("parent").and_then(Value::as_str);
            if parent.and_then(|parent| steps.get(parent)) != Some(&false) {
                problems.push(format!("step {id} needs an earlier goal or job parent"));
            }
        } else if !sections.contains(&given(item, "section")) {
            problems.push(format!("task {id} needs a known section"));
        }
        if !flag(item, "seed") {
            problems.push(format!("task {id} seed must be true or false"));
        }
        if !one_of(item, "demand", &demands) {
            let words = demands.join(", ");
            problems.push(format!("task {id} demand must be one of {words}"));
        }
        if !one_of(item, "endpoint", &endpoints) {
            let words = endpoints.join(", ");
            problems.push(format!("task {id} endpoint must be one of {words}"));
        }
        if !flag(item, "discovery") {
            problems.push(format!("task {id} discovery must be true or false"));
        } else if step && is_discovery(item) {
            problems.push(format!("discovery task {id} must be a goal or job"));
        }
        if item.contains_key("phase") && (step || !one_of(item, "phase", phases)) {
            problems.push(format!(
                "task {id} phase must be one of phases (not for a step)"
            ));
        }
        for field in ["done_text", "progress_text"] {
            let problem = item
                .get(field)
                .and_then(|text| row_text_problem(text, &declared));
            if let Some(problem) = problem {
                problems.push(format!("task {id} {field} {problem}"));
            }
        }
    }
    let discoveries = tasks
        .iter()
        .filter_map(Value::as_object)
        .filter(|item| is_discovery(item))
        .count();
    if discoveries > 1 {
        problems.push("at most one task may be the discovery task".to_owned());
    }
}

fn is_discovery(item: &Object) -> bool {
    item.get("discovery") == Some(&Value::Bool(true))
}

fn row_text_problem(text: &Value, declared: &BTreeSet<&str>) -> Option<String> {
    let Some(mut rest) = text.as_str() else {
        return Some("must be a string".to_owned());
    };
    let mut names = Vec::new();
    let mut words = String::new();
    while let Some(start) = rest.find('{') {
        words.push_str(&rest[..start]);
        rest = &rest[start..];
        if let Some(name) = count_field(rest) {
            names.push(name);
            rest = &rest[name.len() + 2..];
        } else {
            words.push('{');
            rest = &rest[1..];
        }
    }
    words.push_str(rest);
    if !(1..=ROW_FIELDS).contains(&names.len())
        || words.chars().count() > ROW_WORDS
        || words.contains(|ch: char| matches!(ch, '{' | '}') || is_markup(ch))
    {
        return Some(format!(
            "must be up to {ROW_WORDS} characters around 1-{ROW_FIELDS} {{count_key}} fields"
        ));
    }
    let unknown: BTreeSet<&str> = names
        .into_iter()
        .filter(|name| !declared.contains(name))
        .collect();
    if unknown.is_empty() {
        return None;
    }
    let unknown: Vec<&str> = unknown.into_iter().collect();
    Some(format!(
        "uses undeclared count_keys: {}",
        unknown.join(", ")
    ))
}

/// The project's own reasons, count keys and units.
fn check_words(data: &Object, problems: &mut Vec<String>) {
    let empty = Object::new();
    // `None`: not an object, so its codes cannot be checked.
    let reasons = data.get("reasons").map_or(Some(&empty), Value::as_object);
    if !reasons.is_some_and(|reasons| {
        reasons
            .iter()
            .all(|(code, text)| is_code(code) && is_text(Some(text), 40))
    }) {
        problems.push("reasons must map [a-z][a-z0-9_]* codes to 1-40 character texts".to_owned());
    }
    let known = |code: &str| {
        STANDARD_REASONS
            .iter()
            .any(|(standard, _)| *standard == code)
            || reasons.is_some_and(|reasons| reasons.contains_key(code))
    };
    let short = data.get("short_reasons");
    if !texts(short, 8) {
        problems.push("short_reasons must map reason codes to 1-8 character labels".to_owned());
    } else if reasons.is_some()
        && !short
            .and_then(Value::as_object)
            .is_none_or(|short| short.keys().all(|code| known(code)))
    {
        problems.push("short_reasons may only use known reason codes".to_owned());
    }
    let own = data
        .get("schedule")
        .and_then(|schedule| schedule.get("phases"))
        .and_then(Value::as_object);
    for (name, item) in own.into_iter().flatten() {
        let reason = item
            .get("idle")
            .and_then(|idle| idle.get("reason"))
            .and_then(Value::as_str);
        if reason.is_some_and(|reason| !known(reason)) {
            problems.push(format!(
                "schedule.phases.{name}.idle.reason must be a known reason code"
            ));
        }
    }
    let every = |key: &str, valid: &dyn Fn(&Value) -> bool| {
        data.get(key)
            .is_none_or(|value| value.as_array().is_some_and(|list| list.iter().all(valid)))
    };
    if !every("count_keys", &|key| key.as_str().is_some_and(is_code)) {
        problems.push("count_keys must be a list of [a-z][a-z0-9_]* names".to_owned());
    }
    if !every("units", &|unit| is_text(Some(unit), 4)) {
        problems.push("units must be a list of 1-4 character labels".to_owned());
    }
}

/// The value as Python's `repr` writes it.
fn repr(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::String(text)) => repr_text(text),
        Some(Value::Array(items)) => {
            let items: Vec<String> = items.iter().map(|item| repr(Some(item))).collect();
            format!("[{}]", items.join(", "))
        }
        Some(Value::Object(fields)) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(key, value)| format!("{}: {}", repr_text(key), repr(Some(value))))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

fn repr_text(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut shown = String::from(quote);
    for ch in text.chars() {
        match ch {
            '\\' | '\n' | '\r' | '\t' => shown.extend(ch.escape_default()),
            _ if ch == quote => shown.extend(['\\', ch]),
            _ if ch.is_control() => shown.push_str(&format!("\\x{:02x}", u32::from(ch))),
            _ => shown.push(ch),
        }
    }
    shown.push(quote);
    shown
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::projects::manifest::demo;

    #[track_caller]
    fn assert_reported(data: &Value, fragment: &str) {
        let problems = validate_manifest(data);
        assert!(
            problems.iter().any(|problem| problem.contains(fragment)),
            "{fragment}: {problems:?}"
        );
    }

    fn with_own_times(own: Value) -> Value {
        let mut data = demo();
        data["schedule"]["phases"] = own;
        data
    }

    #[test]
    fn the_example_manifest_is_valid() {
        assert_eq!(validate_manifest(&demo()), Vec::<String>::new());
        assert_eq!(
            validate_manifest(&json!([])),
            ["manifest must be a JSON object"]
        );
    }

    #[test]
    fn all_problems_are_reported() {
        let mut data = demo();
        data["protocol"] = json!(2);
        data["name"] = json!("Bad Name");
        data["command"] = json!(["worker.py"]);
        data["phases"] = json!([]);
        data["extra"] = json!(1);
        data["tasks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": "signin", "title": "dup"}));
        for fragment in [
            "protocol must be 1",
            "name must match",
            "command must",
            "phases must",
            "unknown field: extra",
            "task id 'signin'",
        ] {
            assert_reported(&data, fragment);
        }
    }

    #[test]
    fn command_placeholders_are_known_names() {
        for (part, valid) in [
            ("{phase}", true),
            ("{{x}}-{mode}-{service_day}-{python}", true),
            ("{ghost}", false),
            ("{}", false),
            ("{phase", false),
            ("phase}", false),
        ] {
            assert_eq!(placeholders_known(part), valid, "{part}");
        }
    }

    #[test]
    fn a_phase_may_keep_its_own_times() {
        let valid = with_own_times(json!({"shop": {"times": ["07:00"]}}));
        assert_eq!(validate_manifest(&valid), Vec::<String>::new());
        let shape = "schedule.phases.shop must be";
        for (own, fragment) in [
            (
                json!({"ghost": {"times": ["07:00"]}}),
                "is not a listed phase",
            ),
            (json!({"shop": {"times": []}}), shape),
            (json!({"shop": {"times": ["07:00", "07:00"]}}), shape),
            (json!({"shop": {"times": ["7am"]}}), shape),
            (
                json!({"shop": {"times": ["07:00"], "until": ["07:00"]}}),
                shape,
            ),
            (
                json!({"shop": {"times": ["07:00", "15:00"], "until": ["07:30"]}}),
                shape,
            ),
            (json!({"shop": {"times": ["07:00"], "wake": "yes"}}), shape),
            (
                json!({"shop": {"times": ["07:00"]}, "daily": {"times": ["08:00"]}}),
                "at least one phase",
            ),
        ] {
            assert_reported(&with_own_times(own), fragment);
        }
    }

    #[test]
    fn idle_times_need_a_known_reason() {
        let own = |idle: Value| with_own_times(json!({"shop": {"times": ["06:00"], "idle": idle}}));
        let valid = own(json!({"reason": "insufficient_materials", "times": ["06:00", "14:00"]}));
        assert_eq!(validate_manifest(&valid), Vec::<String>::new());
        let shape = "schedule.phases.shop must be";
        for (idle, fragment) in [
            (json!({"reason": "insufficient_materials"}), shape),
            (
                json!({"reason": "insufficient_materials", "times": []}),
                shape,
            ),
            (json!({"reason": "Bad", "times": ["06:00"]}), shape),
            (
                json!({"reason": "made_up_reason", "times": ["06:00"]}),
                "idle.reason must be a known",
            ),
        ] {
            assert_reported(&own(idle), fragment);
        }
    }

    #[test]
    fn demand_endpoint_and_discovery_are_checked() {
        let mut data = demo();
        data["tasks"].as_array_mut().unwrap().extend([
            json!({"id": "radar", "title": "开放活动二", "section": "daily", "discovery": true}),
            json!({"id": "odd", "title": "怪", "section": "daily", "demand": "monthly", "endpoint": "forever"}),
        ]);
        assert_reported(
            &data,
            "task odd demand must be one of daily, weekly, window, round",
        );
        assert_reported(
            &data,
            "task odd endpoint must be one of target, once, claim",
        );
        assert_reported(&data, "at most one task may be the discovery task");
    }

    #[test]
    fn a_row_text_fills_only_declared_counts_around_a_few_words() {
        let mut data = demo();
        data["tasks"][0]["done_text"] = json!("已领 {claimed} 次");
        assert_eq!(validate_manifest(&data), Vec::<String>::new());
        let shape = "done_text must be up to 24 characters around 1-4 {count_key} fields";
        for (text, fragment) in [
            (json!("推进 {cleared} 关"), "undeclared count_keys: cleared"),
            (json!("今日已完成"), shape),
            (json!("{claimed}".repeat(5)), shape),
            (json!("已领 {claimed} 次 {"), shape),
            (json!(format!("{}{{claimed}}", "很".repeat(25))), shape),
            (json!("**{claimed}**"), shape),
            (json!(3), "done_text must be a string"),
        ] {
            data["tasks"][0]["done_text"] = text;
            assert_reported(&data, fragment);
        }
    }

    #[test]
    fn a_task_may_name_the_phase_that_runs_it() {
        let mut data = demo();
        data["tasks"][0]["phase"] = json!("shop");
        assert_eq!(validate_manifest(&data), Vec::<String>::new());
        // The observe phase, an unknown one, and a step.
        for (index, phase) in [(0, "status"), (0, "ghost"), (2, "shop")] {
            let mut data = demo();
            data["tasks"][index]["phase"] = json!(phase);
            assert_reported(&data, "phase must be one of phases");
        }
    }

    #[test]
    fn values_are_quoted_as_python_does() {
        assert_eq!(repr(None), "None");
        assert_eq!(repr(Some(&json!([true, "a", 1]))), "[True, 'a', 1]");
        assert_eq!(repr(Some(&json!("it's"))), "\"it's\"");
        assert_eq!(repr(Some(&json!("a\nb"))), "'a\\nb'");
    }
}
