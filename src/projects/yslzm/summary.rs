//! The fixed fields that are kept of what yslzm's worker prints.
//!
//! Port of `autocontrol/projects/yslzm/summary.py`. The worker prints one JSON summary as its last
//! line; only listed fields, states and bounded counts are kept. Identities, server replies and
//! error texts never get past this module.

mod details;
mod policy;

use jiff::civil::Date;
use serde_json::{Value, json};

use super::diagnostics::extract_diagnostics;
use super::fields::{
    Fields, allowed, counts, either, is, number, objects, present, rows, set, text, truthy, whole,
};
use super::states::{
    ACTIVITY_FAILURES, ACTIVITY_FEATURES, ACTIVITY_SETTLED, AUTO_COUNTS, AUTO_FLAGS, AUTO_STATES,
    AUTO_VERIFICATION, CARDBOOK_ACTION_KINDS, CARDBOOK_COUNTS, CARDBOOK_FAILURES, CARDBOOK_STATES,
    CHECKLIST_GOALS, DAILY_REWARD_RESUME_COUNTS, ERROR_TYPES, FEATURE_KEYS, FEATURE_PROBLEM_STATES,
    MAIN_FAILURE_STAGES, PHASE_JOBS, REWARD_COUNTS,
};
use super::words::{CONDITIONS, has};

/// What a summary is graded by.
struct Run<'a> {
    command: &'a str,
    target_day: &'a str,
    exit_code: i32,
    summary: &'a Fields,
    /// How the worker says it ended.
    execution: Option<&'a str>,
}

impl Run<'_> {
    fn reached(&self, day: Option<&str>) -> bool {
        day.is_some_and(|day| day >= self.target_day)
    }

    /// The record of a run whose summary is missing or cannot be read.
    fn without_summary(&self, result: Fields) -> Fields {
        missing_summary(self.exit_code, result)
    }
}

fn is_true(source: &Fields, key: &str) -> bool {
    source.get(key) == Some(&Value::Bool(true))
}

/// A day written as `YYYY-MM-DD`.
fn iso_day<'a>(source: &'a Fields, key: &str) -> Option<&'a str> {
    text(source, key).filter(|value| {
        value
            .parse::<Date>()
            .is_ok_and(|day| day.year() > 0 && day.to_string() == *value)
    })
}

/// The name of the error in a field, when there is one.
fn error_type<'a>(source: &'a Fields, key: &str) -> Option<&'a str> {
    let name = present(source, key)?.as_str();
    Some(
        name.filter(|name| has(ERROR_TYPES, name))
            .unwrap_or("OtherError"),
    )
}

fn missing_summary(exit_code: i32, mut result: Fields) -> Fields {
    let (execution, stage) = if exit_code == 0 {
        ("unverified", "summary")
    } else {
        ("failed", "process")
    };
    set(&mut result, "exit_code", exit_code);
    set(&mut result, "execution", execution);
    set(&mut result, "failure_stage", stage);
    set(&mut result, "error_type", "MissingSummary");
    result
}

/// The record of a run. What was confirmed stays, even when the same run failed later.
pub fn summarize(
    command: &str,
    target_day: &str,
    exit_code: i32,
    summary: Option<&Fields>,
) -> Fields {
    let Some(summary) = summary else {
        return missing_summary(exit_code, Fields::new());
    };
    let failed = is(summary, "execution", "failed");
    let mut result = graded(&Run {
        command,
        target_day,
        exit_code,
        summary,
        execution: if failed {
            Some("partial")
        } else {
            text(summary, "execution")
        },
    });

    let mut diagnostics = extract_diagnostics(summary);
    let additional = diagnostics.remove("additional_confirmed_reward_counts");
    result.extend(diagnostics);
    let mut rewards = Fields::new();
    let sources = [summary.get("confirmed_reward_counts"), additional.as_ref()];
    for source in sources.into_iter().flatten().filter_map(Value::as_object) {
        for key in REWARD_COUNTS {
            if let Some(count) = number(source.get(*key)) {
                let known = number(rewards.get(*key)).unwrap_or(0);
                set(&mut rewards, key, count.max(known));
            }
        }
    }
    if !rewards.is_empty() {
        set(&mut result, "confirmed_reward_counts", rewards);
    }
    result.extend(counts(
        summary,
        ["sent_actions", "daily_activity", "claimed_daily_chests"],
    ));
    if is_true(summary, "status_only") {
        set(&mut result, "status_only", true);
    }
    if let Some(resume) = summary
        .get("daily_reward_resume")
        .and_then(Value::as_object)
    {
        let known = |word: &&str| {
            has(AUTO_STATES, word) || matches!(*word, "unknown" | "failed" | "not_executed")
        };
        if let Some(status) = text(resume, "status").filter(known) {
            let mut row = counts(resume, DAILY_REWARD_RESUME_COUNTS.iter().copied());
            set(&mut row, "status", status);
            set(&mut result, "daily_reward_resume", row);
        }
    }
    let details = details::feature_details(summary);
    if !details.is_empty() {
        set(&mut result, "feature_details", details);
    }
    if let Some(snapshot) = details::report_snapshot(summary.get("report_snapshot")) {
        set(&mut result, "report_snapshot", snapshot);
    }
    if failed {
        let stage = allowed(summary, "failure_stage", MAIN_FAILURE_STAGES).unwrap_or("execute");
        let error = error_type(summary, "error_type").unwrap_or("OtherError");
        set(&mut result, "execution", "failed");
        set(&mut result, "failure_stage", stage);
        set(&mut result, "error_type", error);
    }
    result
}

/// What the command itself says about its run.
fn graded(run: &Run<'_>) -> Fields {
    let mut result = Fields::new();
    set(&mut result, "exit_code", run.exit_code);
    if run.exit_code == 2 && run.execution == Some("already_running") {
        set(&mut result, "execution", "already_running");
        set(&mut result, "failure_stage", "runtime_lock");
        return result;
    }
    if let Some((_, jobs)) = PHASE_JOBS.iter().find(|(phase, _)| *phase == run.command) {
        return policy::graded(run, jobs, result);
    }

    let summary = run.summary;
    if run.command == "cardbook" {
        return cardbook(run, result);
    }
    let day = iso_day(summary, "game_day");
    if let Some(day) = day {
        set(&mut result, "game_day", day);
    }
    note_deferred(summary, &mut result);
    let Some(state) = run.execution.filter(|state| has(AUTO_STATES, state)) else {
        return run.without_summary(result);
    };
    set(&mut result, "daily_status", state);
    let listed = run.command == "auto" && summary.contains_key("full_checklist_summary");
    let checklist = details::checklist(summary.get("full_checklist_summary")).filter(|_| listed);
    let execution = match state {
        _ if run.exit_code != 0 => "failed",
        "pending_reconciliation"
        | "uncertain"
        | "deferred_unresolved"
        | "mail_read_unconfirmed"
        | "required_tasks_incomplete"
        | "awaiting_refresh" => state,
        _ if listed => checklist.as_ref().map_or("partial", checklist_execution),
        "activity_complete" | "all_observed_tasks_complete" | "complete" => {
            let verified = AUTO_VERIFICATION.iter().all(|key| is_true(summary, key));
            if verified && run.reached(day) {
                "complete"
            } else {
                "partial"
            }
        }
        _ => state,
    };
    set(&mut result, "execution", execution);
    if let Some(checklist) = checklist {
        set(&mut result, "full_checklist_summary", checklist);
    }

    let problems: Fields = FEATURE_KEYS
        .iter()
        .filter_map(|key| {
            Some((
                (*key).to_owned(),
                feature_problem(summary.get(*key))?.into(),
            ))
        })
        .collect();
    if !problems.is_empty() {
        set(&mut result, "feature_problems", problems);
    }
    result.extend(counts(summary, AUTO_COUNTS.iter().copied()));
    for (group, keys) in [
        ("confirmed_reward_counts", REWARD_COUNTS),
        (
            "confirmed_arena_counts",
            &["arena_upload", "arena_buy", "arena_challenge", "arena_skip"],
        ),
        ("deferred_counts", &["current", "historical", "unknown"]),
    ] {
        if let Some(source) = summary.get(group).and_then(Value::as_object) {
            set(&mut result, group, counts(source, keys.iter().copied()));
        }
    }
    for key in AUTO_FLAGS {
        if let Some(flag) = summary.get(*key).and_then(Value::as_bool) {
            set(&mut result, key, flag);
        }
    }
    let status = summary
        .get("cardbook_daily")
        .and_then(Value::as_object)
        .and_then(|row| allowed(row, "status", CARDBOOK_STATES));
    if let Some(status) = status {
        set(&mut result, "cardbook_status", status);
    }
    result
}

/// Work this run leaves to a later phase.
fn note_deferred(summary: &Fields, result: &mut Fields) {
    if is_true(summary, "daily_activity_games_deferred") {
        let games = json!(["ring_toss", "penglai"]);
        set(result, "deferred_to_activities", games);
    }
    if is_true(summary, "wardrobe_palettes_deferred") {
        let palettes = json!(["palette_unlock", "qianhuan"]);
        set(result, "deferred_to_wardrobe", palettes);
    }
}

fn checklist_execution(checklist: &Fields) -> &'static str {
    if is_true(checklist, "complete") {
        return "complete";
    }
    let statuses: Vec<Option<&str>> = checklist
        .get("goals")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(_, goal)| goal.get("status").and_then(Value::as_str))
        .collect();
    let settled = |status: &Option<&str>| matches!(status, Some("complete" | "waiting"));
    if statuses.len() == CHECKLIST_GOALS.len()
        && statuses.contains(&Some("waiting"))
        && statuses.iter().all(settled)
    {
        "waiting"
    } else {
        "partial"
    }
}

/// The state of a feature when it is a problem. Of a list, the last row with a status counts.
fn feature_problem(value: Option<&Value>) -> Option<&str> {
    let row = match value? {
        Value::Array(rows) => objects(rows).rfind(|row| text(row, "status").is_some())?,
        Value::Object(row) => row,
        _ => return None,
    };
    // A known condition of the game is no failure, unless an error or a refusal came with it.
    let condition = text(row, "reason").is_some_and(|reason| has(CONDITIONS, reason));
    let went_wrong = row.get("error_type").is_some_and(truthy)
        || either(row, ["code", "error_code"]).is_some_and(|code| !code.is_null());
    if condition && !went_wrong {
        return None;
    }
    allowed(row, "status", FEATURE_PROBLEM_STATES)
}

/// The row that says how the cardbook stands: the last plan or failed action.
fn cardbook_row(summary: &Fields) -> Option<&Fields> {
    objects(rows(summary.get("cardbook_actions")))
        .rfind(|row| {
            is(row, "kind", "cardbook_daily")
                || allowed(row, "kind", CARDBOOK_ACTION_KINDS).is_some()
                    && allowed(row, "status", CARDBOOK_FAILURES).is_some()
        })
        .or_else(|| is(summary, "kind", "cardbook_daily").then_some(summary))
}

fn cardbook(run: &Run<'_>, mut result: Fields) -> Fields {
    let summary = run.summary;
    let row = cardbook_row(summary);
    let day = iso_day(summary, "game_day").or_else(|| iso_day(row?, "game_day"));
    if let Some(day) = day {
        set(&mut result, "game_day", day);
    }
    note_deferred(summary, &mut result);
    cardbook_diagnostics(run, &mut result);
    let resume = summary.get("daily_reward_resume");
    let resumed = resume
        .and_then(Value::as_object)
        .and_then(|resume| text(resume, "status"))
        .is_some_and(|status| status == "unknown" || has(AUTO_STATES, status));
    if let Some(problem) = feature_problem(resume).filter(|_| resumed) {
        let problems = json!({ "daily_reward_resume": problem });
        set(&mut result, "feature_problems", problems);
    }
    let found = row.and_then(|row| Some((row, allowed(row, "status", CARDBOOK_STATES)?)));
    let Some((row, state)) = found else {
        return run.without_summary(result);
    };
    set(&mut result, "cardbook_status", state);
    if let Some(kind) = allowed(row, "kind", CARDBOOK_ACTION_KINDS) {
        set(&mut result, "cardbook_action_kind", kind);
        set(&mut result, "failure_stage", "execute");
        if let Some(error) = error_type(row, "error_type") {
            set(&mut result, "error_type", error);
        }
    }
    result.extend(counts(row, CARDBOOK_COUNTS.iter().copied()));
    let running = number(row.get("running_tasks")).is_some_and(|running| running > 0);
    let execution = match state {
        _ if run.exit_code != 0 => "failed",
        "daily_limit_complete" if run.reached(day) && running => "awaiting_completion",
        "daily_limit_complete" if run.reached(day) => "complete",
        "awaiting_refresh" | "awaiting_completion" | "awaiting_task_refresh" => state,
        _ => "partial",
    };
    set(&mut result, "execution", execution);
    result
}

/// What a cardbook run confirmed, and which of its other work failed.
fn cardbook_diagnostics(run: &Run<'_>, result: &mut Fields) {
    let actions = |key: &str| run.summary.get(key).and_then(Value::as_array);
    let confirmed = |rows: &[Value], field: &str, word: &str| {
        objects(rows)
            .filter(|row| is(row, field, word) && is(row, "status", "confirmed"))
            .count()
    };
    if let Some(rows) = actions("cardbook_actions") {
        let found: Fields = CARDBOOK_ACTION_KINDS
            .iter()
            .map(|kind| ((*kind).to_owned(), confirmed(rows, "kind", kind).into()))
            .collect();
        set(result, "confirmed_cardbook_counts", found);
    }
    if let Some(rows) = actions("activity_resume_actions") {
        let found: Fields = ACTIVITY_FEATURES
            .iter()
            .map(|name| ((*name).to_owned(), confirmed(rows, "feature", name).into()))
            .collect();
        set(result, "confirmed_activity_counts", found);
        let mut states = Fields::new();
        for row in objects(rows) {
            let Some(feature) = allowed(row, "feature", ACTIVITY_FEATURES) else {
                continue;
            };
            let status = allowed(row, "status", ACTIVITY_SETTLED)
                .or_else(|| allowed(row, "status", ACTIVITY_FAILURES))
                .unwrap_or("unrecognized");
            let mut state = Fields::new();
            set(&mut state, "status", status);
            for key in ["remaining", "score", "highest_reward_threshold"] {
                if let Some(value) = whole(row.get(key), 0, i64::MAX) {
                    set(&mut state, key, value);
                }
            }
            set(&mut states, feature, state);
        }
        if !states.is_empty() {
            set(result, "activity_resume_state", states);
        }
    }
    if run.exit_code == 0 {
        return;
    }
    let mut failures = Fields::new();
    let mut activities = Fields::new();
    for row in objects(rows(run.summary.get("activity_resume_actions"))) {
        if allowed(row, "status", ACTIVITY_SETTLED).is_some() {
            continue;
        }
        let problem = allowed(row, "status", ACTIVITY_FAILURES).unwrap_or("unrecognized");
        set(&mut failures, "activity_resume", problem);
        if let Some(feature) = allowed(row, "feature", ACTIVITY_FEATURES) {
            set(&mut activities, feature, problem);
        }
    }
    for (group, key) in [
        ("timed_free_reward", "timed_free_reward_actions"),
        ("endorsement_maintenance", "endorsement_maintenance_actions"),
        ("friend_energy_resume", "friend_energy_resume_actions"),
    ] {
        let last = objects(rows(run.summary.get(key)))
            .filter_map(|row| allowed(row, "status", CARDBOOK_FAILURES))
            .next_back();
        if let Some(status) = last {
            set(&mut failures, group, status);
        }
    }
    if !failures.is_empty() {
        set(result, "cardbook_group_failures", failures);
    }
    if !activities.is_empty() {
        set(result, "activity_resume_problems", activities);
    }
}

fn needs_refresh(state: Option<&str>) -> bool {
    matches!(
        state,
        Some("uncertain" | "pending_reconciliation" | "session_refresh_required")
    )
}

/// Whether only a new session can tell how things stand.
pub fn needs_fresh_session(record: &Fields) -> bool {
    let any = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_object)
            .is_some_and(|states| states.values().any(|state| needs_refresh(state.as_str())))
    };
    let resumed = record
        .get("daily_reward_resume")
        .and_then(|resume| resume.get("status"))
        .and_then(Value::as_str);
    let lost_session = is(record, "execution", "failed")
        && matches!(
            text(record, "failure_stage"),
            Some("connect" | "execute" | "summary")
        )
        && matches!(
            text(record, "error_type"),
            Some(
                "TimeoutError"
                    | "ConnectionError"
                    | "ConnectionResetError"
                    | "BrokenPipeError"
                    | "JournalError"
                    | "AlreadyRecorded"
            )
        );
    lost_session
        || any("cardbook_group_failures")
        || any("feature_problems")
        || needs_refresh(text(record, "cardbook_status"))
        || needs_refresh(resumed)
        || needs_refresh(text(record, "execution"))
}

/// The exit code that stands for a record.
pub fn result_exit_code(record: &Fields) -> i32 {
    if is(record, "result_storage", "failed") {
        return 1;
    }
    let code = record
        .get("exit_code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());
    match code {
        None => 1,
        Some(code) if code > 0 => code,
        // Ended by a signal, as a shell reports it.
        Some(code) if code < 0 => 128 - code,
        Some(_) => {
            let unfinished = matches!(
                text(record, "execution"),
                Some("failed" | "unverified" | "timeout")
            );
            i32::from(unfinished || needs_fresh_session(record))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: &str = "2026-12-05";

    fn summarized(command: &str, exit_code: i32, summary: Value) -> Value {
        summarize(command, DAY, exit_code, summary.as_object()).into()
    }

    #[test]
    fn a_run_without_a_summary_proves_nothing() {
        let record = summarize("auto", DAY, 0, None);
        assert_eq!(
            Value::from(record.clone()),
            json!({
                "exit_code": 0, "execution": "unverified", "failure_stage": "summary",
                "error_type": "MissingSummary",
            })
        );
        assert_eq!(result_exit_code(&record), 1);
        let killed = summarize("auto", DAY, -9, None);
        assert_eq!(killed["execution"], "failed");
        assert_eq!(result_exit_code(&killed), 137);
    }

    #[test]
    fn what_was_confirmed_survives_a_later_failure() {
        let record = summarized(
            "auto",
            1,
            json!({
                "execution": "failed", "failure_stage": "connect", "error_type": "SecretError",
                "confirmed_reward_counts": { "mail": 3, "private": 9 }, "player": "somebody",
            }),
        );
        assert_eq!(
            record,
            json!({
                "exit_code": 1, "daily_status": "partial", "execution": "failed",
                "failure_stage": "connect", "error_type": "OtherError",
                "confirmed_reward_counts": { "mail": 3 },
            })
        );
    }

    #[test]
    fn a_day_is_complete_only_when_it_is_verified() {
        let mut summary = json!({
            "execution": "complete", "game_day": DAY, "daily_full_rewards_verified": true,
            "daily_activity_rewards_confirmed": true, "all_actions_settled": true,
        });
        assert_eq!(
            summarized("daily", 0, summary.clone())["execution"],
            "complete"
        );
        summary["game_day"] = json!("2026-12-04");
        assert_eq!(summarized("daily", 0, summary)["execution"], "partial");
    }

    #[test]
    fn a_cardbook_that_still_runs_waits_for_it() {
        let row = json!({
            "kind": "cardbook_daily", "status": "daily_limit_complete", "running_tasks": 2,
            "game_day": DAY,
        });
        let record = summarized("cardbook", 0, json!({ "cardbook_actions": [row] }));
        assert_eq!(record["execution"], "awaiting_completion");
        assert_eq!(record["game_day"], DAY);
        assert_eq!(record["running_tasks"], 2);
    }

    #[test]
    fn an_uncertain_feature_asks_for_a_new_session() {
        let summary = json!({
            "execution": "partial",
            "pet_care": [{ "status": "uncertain" }, { "text": "x" }],
            "mail": { "status": "uncertain" },
        });
        let record = summarized("daily", 0, summary);
        assert_eq!(
            record["feature_problems"],
            json!({ "pet_care": "uncertain" })
        );
        let record = record.as_object().unwrap();
        assert!(needs_fresh_session(record));
        assert_eq!(result_exit_code(record), 1);
    }

    #[test]
    fn only_a_plain_day_is_a_day() {
        for odd in ["2026-W49-6", "0000-01-01", "2026-02-30", "2026-12-5", ""] {
            let source = json!({ "day": odd });
            assert_eq!(iso_day(source.as_object().unwrap(), "day"), None, "{odd}");
        }
        let source = json!({ "day": DAY });
        assert_eq!(iso_day(source.as_object().unwrap(), "day"), Some(DAY));
    }
}
