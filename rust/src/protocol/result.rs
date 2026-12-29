//! The final result object a script reports when its phase ends.

use serde_json::{Map, Number, Value};

use super::{
    MAX_SCOPE_BYTES, METRIC_KEYS, OUTCOMES, TaskState, VERSION, Violations, Vocabulary,
    WORKER_FAILURE_STAGES, count, given, key_at, known, task_states, valid_day, wake_times,
};

const RESULT_FIELDS: [&str; 10] = [
    "v",
    "phase",
    "day",
    "outcome",
    "failure_stage",
    "error_type",
    "tasks",
    "next_wake",
    "metrics",
    "run_scope",
];

/// A phase's result with everything outside the contract dropped.
#[derive(Debug)]
pub struct PhaseResult {
    pub outcome: &'static str,
    pub day: String,
    pub failure_stage: Option<&'static str>,
    pub error_type: Option<String>,
    pub tasks: Vec<(String, TaskState)>,
    pub next_wake: Vec<Number>,
    pub metrics: Vec<(String, u64)>,
    pub run_scope: Option<Map<String, Value>>,
}

/// Validate the final result object of a phase; `None` if it is unusable.
pub fn parse_result(
    value: &Value,
    catalog: &impl Vocabulary,
    phase: &str,
    report: &mut Violations,
    allow_scope: bool,
) -> Option<PhaseResult> {
    let Some(value) = value.as_object() else {
        report.add("result_type");
        return None;
    };
    if value.get("v").and_then(Value::as_f64) != Some(VERSION as f64) {
        report.add("result_version");
        return None;
    }
    let Some(outcome) = value
        .get("outcome")
        .and_then(Value::as_str)
        .and_then(|text| known(OUTCOMES, text))
    else {
        report.add("result_outcome");
        return None;
    };
    let Some(day) = value
        .get("day")
        .and_then(Value::as_str)
        .filter(|day| valid_day(day))
    else {
        report.add("result_day");
        return None;
    };
    if value.get("phase").and_then(Value::as_str) != Some(phase) {
        report.add("result_phase");
    }
    for key in value.keys() {
        if !RESULT_FIELDS.contains(&key.as_str()) {
            report.ignore(key_at("result", Some(key)));
        }
    }
    let failure_stage = given(value, "failure_stage").and_then(|stage| {
        let stage = stage
            .as_str()
            .and_then(|text| known(WORKER_FAILURE_STAGES, text));
        if stage.is_none() {
            report.add("failure_stage_unknown");
        }
        stage
    });
    let error_type = given(value, "error_type").and_then(|error| {
        let error = error.as_str().filter(|text| is_error_type(text));
        if error.is_none() {
            report.add("error_type_invalid");
        }
        error.map(str::to_owned)
    });
    // A result may leave its tasks out; an explicit null is still an error.
    let tasks = match value.get("tasks") {
        None => Vec::new(),
        tasks => task_states(tasks, catalog, report, "result"),
    };
    let next_wake = wake_times(value.get("next_wake"), report, "result.next_wake");
    let metrics = read_metrics(given(value, "metrics"), report);
    let run_scope = match given(value, "run_scope") {
        None => None,
        Some(_) if !allow_scope => {
            report.ignore("result.run_scope".to_owned());
            None
        }
        Some(json @ Value::Object(scope)) if ascii_json_len(json) <= MAX_SCOPE_BYTES => {
            Some(scope.clone())
        }
        Some(_) => {
            report.add("run_scope_invalid");
            None
        }
    };
    Some(PhaseResult {
        outcome,
        day: day.to_owned(),
        failure_stage,
        error_type,
        tasks,
        next_wake,
        metrics,
        run_scope,
    })
}

fn read_metrics(value: Option<&Value>, report: &mut Violations) -> Vec<(String, u64)> {
    let Some(value) = value else {
        return Vec::new();
    };
    let Some(metrics) = value.as_object() else {
        report.add("metrics_type");
        return Vec::new();
    };
    let mut clean = Vec::new();
    for (name, value) in metrics {
        let allowed = METRIC_KEYS.iter().any(|(key, _)| key == name);
        match count(value).filter(|_| allowed) {
            Some(number) => clean.push((name.clone(), number)),
            None => report.add_at("metric_invalid", &key_at("metrics", Some(name))),
        }
    }
    clean
}

/// An exception's class name: a capital, then up to 63 ASCII letters or digits.
pub(crate) fn is_error_type(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() <= 64
        && bytes.first().is_some_and(u8::is_ascii_uppercase)
        && bytes.iter().all(u8::is_ascii_alphanumeric)
}

/// The length of the compact JSON as Python's `json.dumps` writes it, where each
/// UTF-16 unit outside printable ASCII takes the six characters of `\uXXXX`.
pub(crate) fn ascii_json_len(value: &Value) -> usize {
    value
        .to_string()
        .chars()
        .map(|character| match character {
            ' '..='~' => 1,
            _ => 6 * character.len_utf16(),
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    struct Words;

    impl Vocabulary for Words {
        fn has_task(&self, task: &str) -> bool {
            task == "signin"
        }
        fn has_reason(&self, _: &str) -> bool {
            false
        }
        fn has_unit(&self, _: &str) -> bool {
            false
        }
        fn has_count_key(&self, _: &str) -> bool {
            false
        }
    }

    /// A valid result with the given fields added or replaced.
    fn result(fields: Value) -> Value {
        let mut result = json!({
            "v": 1, "phase": "daily", "day": "2026-11-17", "outcome": "complete",
        });
        for (key, value) in fields.as_object().unwrap() {
            result[key] = value.clone();
        }
        result
    }

    fn parse(value: &Value, allow_scope: bool) -> (Option<PhaseResult>, Violations) {
        let mut report = Violations::default();
        let result = parse_result(value, &Words, "daily", &mut report, allow_scope);
        (result, report)
    }

    #[test]
    fn a_result_keeps_only_what_the_contract_allows() {
        let (parsed, report) = parse(
            &result(json!({
                "outcome": "partial",
                "failure_stage": "execute",
                "error_type": "TimeoutError",
                "tasks": {"signin": {"status": "complete"}, "ghost": {}},
                "metrics": {"actions_sent": 2, "secret": 1},
                "run_scope": {"k": 1},
                "debug": "x",
            })),
            true,
        );
        let parsed = parsed.unwrap();
        assert_eq!(parsed.outcome, "partial");
        assert_eq!(parsed.day, "2026-11-17");
        assert_eq!(parsed.failure_stage, Some("execute"));
        assert_eq!(parsed.error_type.as_deref(), Some("TimeoutError"));
        assert_eq!(parsed.tasks.len(), 1);
        assert_eq!(parsed.tasks[0].0, "signin");
        assert_eq!(parsed.tasks[0].1.status, Some("complete"));
        assert_eq!(parsed.metrics, [("actions_sent".to_owned(), 2)]);
        assert_eq!(parsed.run_scope.map(Value::Object), Some(json!({"k": 1})));
        assert_eq!(
            report.errors,
            ["task_unknown@result.ghost", "metric_invalid@metrics.secret"]
        );
        assert_eq!(report.ignored, ["result.debug"]);
    }

    #[test]
    fn unusable_results_are_rejected() {
        for (value, code) in [
            (json!([]), "result_type"),
            (result(json!({"v": 2})), "result_version"),
            (result(json!({"outcome": "great"})), "result_outcome"),
            (result(json!({"day": "today"})), "result_day"),
        ] {
            let (parsed, report) = parse(&value, false);
            assert!(parsed.is_none(), "{value}");
            assert_eq!(report.errors, [code]);
        }
    }

    #[test]
    fn bad_result_fields_are_dropped_one_by_one() {
        let (parsed, report) = parse(
            &result(json!({
                "phase": "weekly",
                "failure_stage": "lunch",
                "error_type": "not a class",
                "tasks": null,
                "next_wake": "soon",
                "metrics": [],
                "run_scope": [],
            })),
            true,
        );
        let parsed = parsed.unwrap();
        assert_eq!(parsed.failure_stage, None);
        assert_eq!(parsed.error_type, None);
        assert!(parsed.tasks.is_empty() && parsed.next_wake.is_empty());
        assert!(parsed.metrics.is_empty() && parsed.run_scope.is_none());
        assert_eq!(
            report.errors,
            [
                "result_phase",
                "failure_stage_unknown",
                "error_type_invalid",
                "tasks_type@result",
                "next_wake_invalid@result.next_wake",
                "metrics_type",
                "run_scope_invalid",
            ]
        );
    }

    #[test]
    fn optional_fields_may_be_left_out() {
        let (parsed, report) = parse(&result(json!({})), true);
        assert!(parsed.unwrap().tasks.is_empty());
        assert!(report.errors.is_empty() && report.ignored.is_empty());
    }

    #[test]
    fn error_types_are_short_class_names() {
        assert!(is_error_type("E"));
        assert!(is_error_type(&"E".repeat(64)));
        for text in ["", "timeoutError", "Time_out", "Fehlerä", &"E".repeat(65)] {
            assert!(!is_error_type(text), "{text}");
        }
    }

    #[test]
    fn a_scope_is_ignored_where_it_is_not_allowed() {
        let (parsed, report) = parse(&result(json!({"run_scope": {"k": 1}})), false);
        assert!(parsed.unwrap().run_scope.is_none());
        assert!(report.errors.is_empty());
        assert_eq!(report.ignored, ["result.run_scope"]);
    }

    #[test]
    fn the_scope_limit_counts_escaped_characters() {
        // {"k":""} takes 8 characters and each é six more: 21844 of them fit exactly.
        for (length, fits) in [(21_844, true), (21_845, false)] {
            let scope = json!({"k": "é".repeat(length)});
            let (parsed, report) = parse(&result(json!({"run_scope": scope})), true);
            assert_eq!(parsed.unwrap().run_scope.is_some(), fits);
            assert_eq!(report.errors.is_empty(), fits);
        }
    }
}
