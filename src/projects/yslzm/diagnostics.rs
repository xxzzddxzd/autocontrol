//! Fixed facts from a worker's result. Identities, replies and error texts are never copied.
//!
//! Port of `autocontrol/projects/yslzm/diagnostics.py`. An action issue describes this run. What
//! the server shows now and what was confirmed are separate facts: they cannot erase an earlier
//! action that failed or is uncertain.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::{iter, slice};

use serde_json::{Value, json};

use super::fields::{
    Fields, allowed, counts, either, is, number, objects, present, rows, set, text, truthy, whole,
    within,
};
use super::words::{
    CARE, CONDITIONS, DAILY_TASK_IDS, ERRORS, FIRST_CLEAR_MISSING, FIRST_CLEAR_PROOF_COMMANDS,
    FIRST_CLEAR_READ_MISSING, FIRST_CLEAR_RESPONSE_COMMANDS, ISSUE_STATUSES, OTHER_KINDS,
    OTHER_REASONS, PALETTE_SUPPLY_REASONS, PHASES, PROOF_PARTS, PUBLIC_SHOP_NAMES, RESOURCE_KINDS,
    SENT_STATES, SHOP_PROOF_COMMANDS, SOURCES, STAGES, TASK_LABELS, TASK_STATES, has, message,
};

const MAX_ISSUES: usize = 128;
/// The largest number the game's own fields hold.
const MAX_ID: i64 = 0x7fff_ffff;
/// Pet actions that are counted under their own name.
const PET_ACTIONS: [&str; 4] = ["pet_wake", "pet_take_home", "pet_cure", "pet_food_supply"];

fn is_feature(word: &str) -> bool {
    has(PHASES, word) || SOURCES.iter().any(|(_, feature)| *feature == word)
}

fn is_kind(word: &str) -> bool {
    is_feature(word) || has(OTHER_KINDS, word)
}

/// Whether a reason may be shown.
pub fn is_reason(word: &str) -> bool {
    has(OTHER_REASONS, word)
        || message(FIRST_CLEAR_MISSING, word).is_some()
        || message(PALETTE_SUPPLY_REASONS, word).is_some()
}

/// Some fields of an object as a list; a missing one is null.
fn picked(source: &Fields, keys: &[&str]) -> Value {
    keys.iter()
        .map(|key| source.get(*key).cloned().unwrap_or_default())
        .collect()
}

/// The numbers in the worker's own diagnostics of a failed purchase or first clear.
///
/// They tell a wrong resource change from a step that got no reply in time. They are checked like
/// any other row; nothing else of the diagnostics is kept.
fn proof_facts(source: &Fields) -> Fields {
    let mut result = Fields::new();
    let Some(facts) = source.get("diagnostics").and_then(Value::as_object) else {
        return result;
    };
    let (mut commands, preferred, errors): (Vec<(i64, i64)>, _, _) = match text(source, "kind") {
        Some("shop_purchase") => {
            let keys = ["kind", "counter", "expected_delta", "delta", "before"];
            let deltas: Vec<Value> = objects(rows(facts.get("resources")))
                .map(|row| picked(row, &keys))
                .collect();
            set(&mut result, "resource_deltas", deltas);
            if present(facts, "quota_before").is_some() {
                let quota = picked(facts, &["quota_before", "quota_expected", "quota_after"]);
                set(&mut result, "quota_counts", quota);
            }
            if let Some(receipt) = facts.get("shopping_result").and_then(Value::as_object) {
                let carts = rows(receipt.get("cart_results"));
                let codes: Vec<Value> = iter::once(receipt.get("code"))
                    .chain(carts.iter().map(|row| row.get("code")))
                    .map(|code| code.cloned().unwrap_or_default())
                    .collect();
                set(&mut result, "receipt_codes", codes);
            }
            let commands = objects(rows(facts.get("commands")))
                .filter_map(|row| command_count(row.get("command"), row.get("count")))
                .collect();
            (commands, SHOP_PROOF_COMMANDS, facts.get("errors"))
        }
        Some("stage_first_clear") => {
            for key in ["stage_id", "sent_commands"] {
                if let Some(value) = facts.get(key) {
                    set(&mut result, key, value.clone());
                }
            }
            let replies: Vec<Value> = [
                ("entry_error_codes", 703),
                ("legacy_start_error_codes", 704),
            ]
            .into_iter()
            .flat_map(|(key, command)| {
                rows(facts.get(key))
                    .iter()
                    .map(move |code| json!([command, code]))
            })
            .chain(
                objects(rows(facts.get("combat_start_observations")))
                    .map(|row| json!([747, row.get("error_code")])),
            )
            .collect();
            set(&mut result, "response_codes", replies);
            let commands = facts
                .get("all_received_command_counts")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter(|(command, _)| command.bytes().all(|byte| byte.is_ascii_digit()))
                .filter_map(|(command, count)| {
                    let command = Value::from(command.parse::<i64>().ok()?);
                    command_count(Some(&command), Some(count))
                })
                .collect();
            (
                commands,
                FIRST_CLEAR_PROOF_COMMANDS,
                facts.get("native_errors"),
            )
        }
        _ => return result,
    };
    // The commands that matter most, then the rarest ones.
    commands.sort_by_key(|&(command, count)| (!preferred.contains(&command), count, command));
    commands.truncate(16);
    commands.sort_unstable();
    set(&mut result, "observed_commands", json!(commands));
    let errors: Vec<Value> = objects(rows(errors))
        .map(|row| picked(row, &["kind", "show", "code"]))
        .collect();
    set(&mut result, "native_errors", errors);
    result
}

fn command_count(command: Option<&Value>, count: Option<&Value>) -> Option<(i64, i64)> {
    Some((whole(command, 1, 65_535)?, whole(count, 1, 100_000)?))
}

/// Numbers that say what an action was about, with their bounds.
const TARGETS: [(&str, i64, i64); 9] = [
    ("sku", 1, MAX_ID),
    ("item", 1, MAX_ID),
    ("limit", 1, MAX_ID),
    ("target_id", 1, MAX_ID),
    ("npc_id", 1, MAX_ID),
    ("reputation_id", 1, MAX_ID),
    ("index", 0, 65_535),
    ("target_sequence", 1, 1024),
    ("stage_id", 1, MAX_ID),
];

type RowCheck = fn(&[Value]) -> bool;

/// Lists of number rows that prove what went wrong: how many rows are read, and what a row is.
const PROOF_ROWS: [(&str, usize, RowCheck); 5] = [
    ("material_deltas", 4, is_material_delta),
    ("observed_commands", 16, is_command_count),
    ("resource_deltas", 8, is_resource_delta),
    ("response_codes", 8, is_response_code),
    ("native_errors", 4, is_native_error),
];

/// Kind, material template, expected change, observed change or null. A wardrobe material with a
/// single copy is expected to change by 0.
fn is_material_delta(row: &[Value]) -> bool {
    let [kind, template, expected, observed] = row else {
        return false;
    };
    within(kind, 0, 1)
        && within(template, 1, MAX_ID)
        && within(expected, -100_000, 0)
        && (observed.is_null() || within(observed, -100_000, 100_000))
}

/// Command and how often it came.
fn is_command_count(row: &[Value]) -> bool {
    let [command, count] = row else {
        return false;
    };
    within(command, 1, 65_535) && within(count, 1, 100_000)
}

/// Resource kind, counter, expected change, observed change or null, amount before or null.
fn is_resource_delta(row: &[Value]) -> bool {
    const MAX_DELTA: i64 = 1_000_000_000;
    let [kind, counter, expected, observed, before] = row else {
        return false;
    };
    kind.as_str().is_some_and(|kind| has(RESOURCE_KINDS, kind))
        && within(counter, 0, MAX_ID)
        && within(expected, -MAX_DELTA, MAX_DELTA)
        && (observed.is_null() || within(observed, -MAX_DELTA, MAX_DELTA))
        && (before.is_null() || within(before, 0, 1 << 53))
}

/// Command of a first clear and the code of its reply.
fn is_response_code(row: &[Value]) -> bool {
    let [command, code] = row else {
        return false;
    };
    command
        .as_i64()
        .is_some_and(|command| FIRST_CLEAR_RESPONSE_COMMANDS.contains(&command))
        && within(code, -1, MAX_ID)
}

/// Kind, show and code of an error the game itself reported.
fn is_native_error(row: &[Value]) -> bool {
    let [kind, show, code] = row else {
        return false;
    };
    within(kind, 0, 255) && within(show, 0, 255) && within(code, 0, 65_535)
}

/// What an action was about and the numbers that prove what went wrong.
fn public_issue_target(source: &Fields) -> Fields {
    let facts = proof_facts(source);
    let field = |key: &str| source.get(key).or_else(|| facts.get(key));
    let mut result = Fields::new();
    for (key, low, high) in TARGETS {
        if let Some(value) = whole(field(key), low, high) {
            set(&mut result, key, value);
        }
    }
    if let Some(name) = allowed(source, "name", PUBLIC_SHOP_NAMES) {
        set(&mut result, "name", name);
    }
    let missing: BTreeSet<&str> = rows(field("missing_proof"))
        .iter()
        .take(8)
        .filter_map(Value::as_str)
        .filter(|part| has(PROOF_PARTS, part))
        .collect();
    if !missing.is_empty() {
        set(&mut result, "missing_proof", json!(missing));
    }
    for (key, most, valid) in PROOF_ROWS {
        let kept: Vec<Value> = rows(field(key))
            .iter()
            .take(most)
            .filter(|row| row.as_array().is_some_and(|row| valid(row)))
            .cloned()
            .collect();
        if !kept.is_empty() {
            set(&mut result, key, kept);
        }
    }
    // Before, expected, after.
    let quota = rows(field("quota_counts"));
    if let [before, later @ ..] = quota {
        let plausible = |value: &Value| value.is_null() || within(value, 0, 65_535);
        if later.len() == 2 && within(before, 0, 65_535) && later.iter().all(plausible) {
            set(&mut result, "quota_counts", quota.to_vec());
        }
    }
    // The code of the whole receipt, then one per cart.
    let codes = rows(field("receipt_codes"));
    if (1..=9).contains(&codes.len()) && codes.iter().all(|code| within(code, -1, MAX_ID)) {
        set(&mut result, "receipt_codes", codes.to_vec());
    }
    // The last command is the step that got no reply.
    let sent = rows(field("sent_commands"));
    let sent: Vec<Value> = sent[sent.len().saturating_sub(16)..]
        .iter()
        .filter(|command| within(command, 1, 65_535))
        .cloned()
        .collect();
    if !sent.is_empty() {
        set(&mut result, "sent_commands", sent);
    }
    result
}

fn operation(source: &Fields) -> Option<i64> {
    source
        .get("operation")?
        .as_i64()
        .filter(|operation| (0..=32).contains(operation) || *operation == 264)
}

/// Issues the worker sorted out itself.
fn sanitize_issues(source: Option<&Value>) -> Vec<Fields> {
    let mut output = Vec::new();
    let first = rows(source).iter().take(MAX_ISSUES);
    for source in first.filter_map(Value::as_object) {
        let feature = text(source, "feature").filter(|word| is_feature(word));
        let status = allowed(source, "status", ISSUE_STATUSES);
        let (Some(feature), Some(status)) = (feature, status) else {
            continue;
        };
        let mut row = Fields::new();
        set(&mut row, "feature", feature);
        set(&mut row, "status", status);
        for (key, known) in [("kind", is_kind as fn(&str) -> bool), ("reason", is_reason)] {
            if let Some(word) = text(source, key).filter(|word| known(word)) {
                set(&mut row, key, word);
            }
        }
        for (key, words) in [
            ("failure_stage", STAGES),
            ("error_type", ERRORS),
            ("care", CARE),
            ("sent_state", SENT_STATES),
        ] {
            if let Some(word) = allowed(source, key, words) {
                set(&mut row, key, word);
            }
        }
        if let Some(operation) = operation(source) {
            set(&mut row, "operation", operation);
        }
        if let Some(code) = whole(source.get("code"), -1, MAX_ID) {
            set(&mut row, "code", code);
        }
        row.extend(counts(source, ["count", "sent_actions"]));
        row.extend(public_issue_target(source));
        output.push(row);
    }
    output
}

fn sanitize_task_results(source: Option<&Value>) -> Fields {
    let mut output = Fields::new();
    let Some(source) = source.and_then(Value::as_object) else {
        return output;
    };
    for label in TASK_LABELS {
        let Some(row) = source.get(*label).and_then(Value::as_object) else {
            continue;
        };
        let Some(status) = allowed(row, "status", TASK_STATES) else {
            continue;
        };
        let mut value = counts(row, ["confirmed_actions"]);
        set(&mut value, "status", status);
        if let Some(reason) = text(row, "reason").filter(|reason| is_reason(reason)) {
            set(&mut value, "reason", reason);
        }
        set(&mut output, label, value);
    }
    output
}

/// The public ids of daily tasks with their bounded progress.
fn sanitize_daily_tasks(source: Option<&Value>) -> Vec<Value> {
    const STATES: [&str; 4] = ["claimed", "claimable", "active", "unobserved"];
    let mut result: Vec<(i64, Value)> = Vec::new();
    let first = rows(source).iter().take(64);
    for row in first.filter_map(Value::as_object) {
        let id = either(row, ["id", "task_id"])
            .and_then(Value::as_i64)
            .filter(|id| DAILY_TASK_IDS.contains(id));
        let state = text(row, "state").filter(|state| STATES.contains(state));
        let (Some(id), Some(state)) = (id, state) else {
            continue;
        };
        let mut value = Fields::new();
        set(&mut value, "task_id", id);
        set(&mut value, "state", state);
        if let Some(events) = row.get("event_counts").and_then(Value::as_array) {
            if events.len() <= 8 && events.iter().all(|count| within(count, 0, MAX_ID)) {
                set(&mut value, "event_counts", events.clone());
            }
        }
        if let Some(disabled) = row.get("disabled_gameplay").and_then(Value::as_bool) {
            set(&mut value, "disabled_gameplay", disabled);
        }
        // A later row replaces an earlier one in its place.
        match result.iter_mut().find(|(known, _)| *known == id) {
            Some(known) => known.1 = value.into(),
            None => result.push((id, value.into())),
        }
    }
    result.into_iter().map(|(_, value)| value).collect()
}

fn sanitize_public_activities(source: Option<&Value>) -> Vec<Value> {
    let first = rows(source).iter().take(64);
    first
        .filter_map(Value::as_object)
        .filter_map(|row| {
            let ids: BTreeSet<i64> = rows(row.get("activity_ids"))
                .iter()
                .take(64)
                .filter_map(|id| whole(Some(id), 1, MAX_ID))
                .collect();
            if ids.is_empty() {
                return None;
            }
            let mut value = Fields::new();
            set(&mut value, "activity_ids", json!(ids));
            if let Some(tab) = whole(row.get("tab"), 0, MAX_ID) {
                set(&mut value, "tab", tab);
            }
            Some(value.into())
        })
        .collect()
}

fn sanitize_first_clear_requirements(source: Option<&Value>) -> Option<Fields> {
    let source = source?.as_object()?;
    let mut result = Fields::new();
    if let Some(status @ ("observed" | "unavailable" | "unknown")) = text(source, "status") {
        set(&mut result, "status", status);
    }
    if let Some(found) = source.get("candidate_counts").and_then(Value::as_object) {
        let kept = counts(found, ["normal", "hard", "vvanna", "heart"]);
        set(&mut result, "candidate_counts", kept);
    }
    if let Some(found) = source.get("missing_counts").and_then(Value::as_object) {
        let kept = counts(found, FIRST_CLEAR_MISSING.iter().map(|(key, _)| *key));
        set(&mut result, "missing_counts", kept);
    }
    if let Some(gates) = source.get("story_skip").and_then(Value::as_object) {
        let mut value = Fields::new();
        for key in [
            "task_switch_snapshot",
            "chapter_skip_task_switch",
            "chapter_skip_functions_open",
            "chapter_skip_progress_met",
        ] {
            if let Some(open) = gates.get(key).and_then(Value::as_bool) {
                set(&mut value, key, open);
            }
        }
        if let Some(count) = whole(gates.get("required_dialogue_count"), 0, 65_535) {
            set(&mut value, "required_dialogue_count", count);
        }
        if !value.is_empty() {
            set(&mut result, "story_skip", value);
        }
    }
    (!result.is_empty()).then_some(result)
}

/// What is wrong with an action; `None` when nothing is.
fn issue(feature: &str, source: &Fields) -> Option<Fields> {
    let mut status = either(source, ["status", "outcome"])?.as_str()?;
    let reason = text(source, "reason");
    let error = present(source, "error_type");
    let code = either(source, ["code", "error_code"]).filter(|code| !code.is_null());
    let went_wrong = matches!(status, "failed" | "rejected" | "uncertain" | "unconfirmed");
    let no_supply = reason.is_some_and(|reason| message(PALETTE_SUPPLY_REASONS, reason).is_some());
    if no_supply && !went_wrong {
        status = "not_executed";
    }
    let condition = has(CONDITIONS, status) || reason.is_some_and(|reason| has(CONDITIONS, reason));
    if condition && error.is_none() && code.is_none() && !went_wrong {
        return None;
    }
    match status {
        "confirmed"
        | "activated"
        | "initialized"
        | "already_confirmed"
        | "current_state_reconciled"
        | "current_goal_reconciled"
        | "prepared"
        | "available_activity_rewards_complete"
        | "all_unlocked_production_complete"
        | "available_brand_levels_complete"
        | "ordinary_limit_complete"
        | "already_configured" => return None,
        // The issue itself is reported where it happened; this only marks what it held up.
        "not_executed" | "excluded"
            if matches!(
                reason,
                Some(
                    "request_result_unavailable"
                        | "request_already_sent"
                        | "request_already_sent_this_run"
                )
            ) =>
        {
            return None;
        }
        "partial" | "waiting" | "blocked" | "not_started"
            if error.is_none() && !reason.is_some_and(is_reason) =>
        {
            return None;
        }
        _ => {}
    }

    let stage = allowed(source, "failure_stage", STAGES);
    let mut category = category(status, reason, stage, error.is_some())?;
    let kind = either(source, ["kind", "feature"])
        .and_then(Value::as_str)
        .filter(|kind| is_kind(kind))
        .unwrap_or(feature);
    let care = allowed(source, "care", CARE);
    let stage = match (stage, kind) {
        (Some(stage), _) => stage,
        _ if feature.starts_with("arena") => match category {
            "read_failed" => "arena_state_query",
            _ => "handler",
        },
        (_, "endorsement_salary") => "salary_collect",
        (_, "endorsement_income_upgrade") => "income_upgrade",
        (_, "endorsement_income_building") => "income_building",
        (
            _,
            "pet_food_stock" | "pet_feed_home" | "pet_wake_home" | "pet_take_home_home"
            | "pet_cure_home" | "pet_toilet",
        ) => {
            category = "read_failed";
            "state_read"
        }
        (_, "pet_home") => "home_entry",
        _ if care.is_some() => "pet_care",
        _ => match category {
            "read_failed" => "state_read",
            "uncertain" | "failed" => "response",
            _ => "handler",
        },
    };
    let shown_reason = reason
        .filter(|reason| is_reason(reason))
        .unwrap_or(match category {
            "read_failed" => "state_snapshot_missing",
            "unsupported" => "unsupported_handler",
            "uncertain" => "operation_result_unavailable",
            _ => "step_exception",
        });

    let mut row = Fields::new();
    set(&mut row, "feature", feature);
    set(&mut row, "status", category);
    set(&mut row, "kind", kind);
    set(&mut row, "failure_stage", stage);
    set(&mut row, "reason", shown_reason);
    set(&mut row, "sent_state", "unproven");
    set(&mut row, "count", 1);
    if let Some(error) = error.and_then(Value::as_str) {
        let known = has(ERRORS, error);
        set(
            &mut row,
            "error_type",
            if known { error } else { "OtherError" },
        );
    }
    if let Some(care) = care {
        set(&mut row, "care", care);
    }
    if let Some(operation) = operation(source) {
        set(&mut row, "operation", operation);
    }
    if let Some(code) = whole(code, -1, MAX_ID) {
        set(&mut row, "code", code);
        if code < 0 {
            set(&mut row, "status", "uncertain");
            set(&mut row, "reason", "response_result_missing");
        } else if status == "rejected" {
            set(&mut row, "sent_state", "sent");
            set(&mut row, "reason", "server_refused");
        }
    }
    if matches!(category, "read_failed" | "not_executed" | "unsupported") {
        set(&mut row, "sent_state", "not_sent");
        set(&mut row, "sent_actions", 0);
    } else if feature == "guild_salary" && status == "uncertain" {
        set(&mut row, "sent_state", "sent");
    }
    // The `sent_actions` of a closing row is the whole job's total: it says nothing about this
    // action and is never shared out among the issues.
    if let Some(exact) = number(source.get("action_sent_actions")) {
        set(&mut row, "sent_actions", exact);
        let state = if exact > 0 { "sent" } else { "not_sent" };
        set(&mut row, "sent_state", state);
    }
    row.extend(public_issue_target(source));
    Some(row)
}

/// The kind of trouble a status stands for; `None` for a status that is no trouble.
fn category(
    status: &str,
    reason: Option<&str>,
    stage: Option<&str>,
    error: bool,
) -> Option<&'static str> {
    let unsupported = matches!(
        reason,
        Some(
            "season_catalog_missing"
                | "activity_handler_missing"
                | "task_template_unsupported"
                | "payment_unsupported"
                | "project_ui_entry_unsupported"
                | "project_conditions_unsupported"
        )
    );
    let unknown = matches!(
        status,
        "unknown"
            | "unrecognized"
            | "unverified"
            | "query_unknown"
            | "query_unavailable"
            | "query_rejected"
            | "entry_unconfirmed"
            | "counter_unknown"
            | "resource_state_unknown"
            | "quota_unknown"
            | "availability_unknown"
            | "state_unknown"
    );
    let reading = matches!(
        stage,
        Some("state_read" | "arena_state_query" | "cardbook_state_query" | "eligibility" | "query")
    );
    Some(match status {
        "rejected" | "failed" => "failed",
        "uncertain"
        | "pending_reconciliation"
        | "deferred_unresolved"
        | "deferred_reconciliation"
        | "unconfirmed"
        | "mail_read_unconfirmed"
        | "closed_unconfirmed"
        | "expired_unconfirmed"
        | "session_refresh_required" => "uncertain",
        "not_executed" | "not_started" | "excluded" => "not_executed",
        "unsupported" => "unsupported",
        _ if unsupported => "unsupported",
        "read_failed" => "read_failed",
        _ if error && !reading => "failed",
        _ if error || unknown => "read_failed",
        _ => return None,
    })
}

/// Whether a new session later in the run made up for a card list that could not be read.
fn roster_read_recovered(report: &Fields, later: &[Value], source: &Fields) -> bool {
    let missed = is(source, "kind", "cardbook_daily")
        && is(source, "status", "unknown")
        && matches!(
            text(source, "missing"),
            Some("current_card_roster_715" | "current_card_restrictions")
        )
        && present(source, "error_type").is_none()
        && either(source, ["code", "error_code"]).is_none_or(Value::is_null);
    let sessions = report.get("fresh_sessions").and_then(Value::as_i64);
    if !missed || sessions.is_none_or(|sessions| sessions <= 1) {
        return false;
    }
    let settled = objects(later).next_back().is_some_and(|last| {
        is(last, "kind", "cardbook_daily")
            && matches!(
                text(last, "status"),
                Some(
                    "awaiting_completion"
                        | "daily_limit_complete"
                        | "ordinary_limit_complete"
                        | "no_dispatchable_tasks"
                )
            )
    });
    settled
        && objects(later)
            .any(|row| is(row, "kind", "cardbook_dispatch") && is(row, "status", "confirmed"))
}

fn add_one(counts: &mut Fields, key: &str) {
    let count = counts.get(key).and_then(Value::as_i64).unwrap_or(0);
    set(counts, key, count + 1);
}

/// What the lists of actions add up to.
struct Found<'a> {
    report: &'a Fields,
    issues: Vec<Fields>,
    pets: Fields,
    tasks: Fields,
    activities: Vec<Value>,
}

impl Found<'_> {
    /// Take the actions of one feature.
    fn read(&mut self, feature: &str, actions: Option<&Value>) {
        let actions = rows(actions);
        // Whether an action of its own explains what a closing row sums up.
        let mut specific = false;
        for (index, source) in actions.iter().enumerate() {
            let Some(source) = source.as_object() else {
                continue;
            };
            if feature == "cardbook"
                && roster_read_recovered(self.report, &actions[index + 1..], source)
            {
                continue;
            }
            let unavailable =
                feature == "stage_first_clears" && is(source, "status", "unavailable");
            if let Some(missing) = present(source, "missing").filter(|_| unavailable) {
                for row in missing_for_first_clear(feature, source, missing) {
                    self.issues.push(row);
                    specific = true;
                }
                continue;
            }
            let confirmed = is(source, "status", "confirmed");
            if feature == "pet_care" && confirmed {
                let action = || text(source, "feature").filter(|word| PET_ACTIONS.contains(word));
                if let Some(done) = allowed(source, "care", CARE).or_else(action) {
                    add_one(&mut self.pets, done);
                }
            }
            if feature == "ui_coin_rewards" {
                self.read_coin_task(source, confirmed);
            }
            self.activities.extend(sanitize_public_activities(
                source.get("unsupported_activities"),
            ));
            let sums_up = matches!(
                text(source, "kind"),
                Some("endorsement_maintenance" | "activity_produce_common_summary")
            );
            if sums_up && specific {
                continue;
            }
            if let Some(row) = issue(feature, source) {
                self.issues.push(row);
                specific = true;
            }
        }
    }

    fn read_coin_task(&mut self, source: &Fields, confirmed: bool) {
        let by_id = || match either(source, ["task", "task_id"])?.as_i64()? {
            14_804 => Some("official_shop_coin"),
            2_109 => Some("heart_crafting_coin"),
            _ => None,
        };
        let label = allowed(source, "result_label", TASK_LABELS).or_else(by_id);
        let status = allowed(source, "status", TASK_STATES);
        let (Some(label), Some(status)) = (label, status) else {
            return;
        };
        let task = self
            .tasks
            .entry(label)
            .or_insert_with(|| json!({ "confirmed_actions": 0 }));
        if let Some(task) = task.as_object_mut() {
            set(task, "status", status);
            if confirmed {
                add_one(task, "confirmed_actions");
            }
        }
    }
}

/// One issue for each thing a first clear lacks.
fn missing_for_first_clear(feature: &str, source: &Fields, missing: &Value) -> Vec<Fields> {
    let values = missing
        .as_array()
        .map_or(slice::from_ref(missing), Vec::as_slice);
    let mut known: BTreeSet<&str> = values
        .iter()
        .take(64)
        .filter_map(Value::as_str)
        .filter(|word| message(FIRST_CLEAR_MISSING, word).is_some())
        .collect();
    if known.is_empty() {
        known.insert("first_clear_requirement_unavailable");
    }
    known
        .into_iter()
        .filter_map(|reason| {
            let stage = if has(FIRST_CLEAR_READ_MISSING, reason) {
                "state_read"
            } else {
                "eligibility"
            };
            let mut row = source.clone();
            set(&mut row, "status", "not_executed");
            set(&mut row, "reason", reason);
            set(&mut row, "failure_stage", stage);
            issue(feature, &row)
        })
        .collect()
}

/// Issues that differ only in their count become one, in the order they came.
fn grouped(issues: Vec<Fields>) -> Vec<Fields> {
    let count = |issue: &Fields| issue.get("count").and_then(Value::as_i64).unwrap_or(1);
    let mut places = HashMap::new();
    let mut result: Vec<Fields> = Vec::new();
    for issue in issues {
        let mut identity = issue.clone();
        identity.remove("count");
        match places.entry(Value::Object(identity).to_string()) {
            Entry::Occupied(place) => {
                let first: &mut Fields = &mut result[*place.get()];
                let sum = count(first) + count(&issue);
                set(first, "count", sum);
            }
            Entry::Vacant(place) => {
                place.insert(result.len());
                result.push(issue);
            }
        }
    }
    result
}

fn confirmed(actions: &[Value]) -> usize {
    objects(actions)
        .filter(|row| is(row, "status", "confirmed"))
        .count()
}

/// The facts of a result that explain what happened.
pub fn extract_diagnostics(report: &Fields) -> Fields {
    let mut found = Found {
        report,
        issues: Vec::new(),
        pets: Fields::new(),
        tasks: sanitize_task_results(report.get("task_results")),
        activities: Vec::new(),
    };
    for (source, feature) in SOURCES {
        found.read(feature, report.get(*source));
    }
    if let Some(jobs) = report.get("policy_jobs").and_then(Value::as_object) {
        for feature in PHASES {
            found.read(feature, jobs.get(*feature));
        }
    }
    let daily = report
        .get("daily_run")
        .and_then(|daily| daily.get("actions"));
    found.read("daily_execution", daily);
    for issue in sanitize_issues(report.get("action_issues")) {
        if !found.issues.contains(&issue) {
            found.issues.push(issue);
        }
    }

    let mut rewards = Fields::new();
    for (source, reward) in [
        ("endorsement_maintenance_actions", "endorsement_maintenance"),
        ("timed_free_reward_actions", "free_reward"),
        ("friend_energy_resume_actions", "friend_energy"),
    ] {
        let count = confirmed(rows(report.get(source)));
        if count > 0 {
            set(&mut rewards, reward, count);
        }
    }
    let climb = rows(report.get("arena_climb_actions"));
    let battles = objects(climb)
        .filter(|row| is(row, "status", "battle_confirmed"))
        .count();
    let purchases = objects(climb)
        .filter_map(|row| number(row.get("purchased_attempts")))
        .max()
        .unwrap_or(0);

    let mut result = Fields::new();
    let daily_tasks = sanitize_daily_tasks(either(report, ["daily_tasks", "tasks"]));
    if !daily_tasks.is_empty() {
        set(&mut result, "daily_tasks", daily_tasks);
    }
    let requirements = either(
        report,
        ["stage_first_clear_state", "first_clear_requirements"],
    );
    if let Some(requirements) = sanitize_first_clear_requirements(requirements) {
        set(&mut result, "first_clear_requirements", requirements);
    }
    let mut issues = grouped(found.issues);
    issues.truncate(MAX_ISSUES);
    if !issues.is_empty() {
        set(&mut result, "action_issues", issues);
    }
    // What this result lists itself wins over counts it already carries.
    let climbed = battles > 0 || purchases > 0;
    let climb = if climbed {
        json!({ "battles": battles, "purchases": purchases })
    } else {
        json!({})
    };
    let pet_keys: Vec<&str> = CARE.iter().copied().chain(PET_ACTIONS).collect();
    for (key, own, keys) in [
        (
            "additional_confirmed_reward_counts",
            Value::from(rewards),
            &["endorsement_maintenance", "free_reward", "friend_energy"][..],
        ),
        (
            "confirmed_arena_climb_counts",
            climb,
            &["battles", "purchases"],
        ),
        ("confirmed_pet_counts", found.pets.into(), &pet_keys),
    ] {
        if truthy(&own) {
            set(&mut result, key, own);
        } else if let Some(carried) = report.get(key).and_then(Value::as_object) {
            set(&mut result, key, counts(carried, keys.iter().copied()));
        }
    }
    if !found.tasks.is_empty() {
        set(&mut result, "task_results", found.tasks);
    }
    let carried = report.get("unsupported_activities");
    if !found.activities.is_empty() {
        set(&mut result, "unsupported_activities", found.activities);
    } else if carried.is_some_and(truthy) {
        let carried = sanitize_public_activities(carried);
        set(&mut result, "unsupported_activities", carried);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extracted(report: Value) -> Value {
        extract_diagnostics(report.as_object().unwrap()).into()
    }

    #[test]
    fn the_same_issue_is_counted_and_free_text_is_dropped() {
        let row = json!({
            "status": "failed", "reason": "the player's own words", "error_type": "SecretError",
            "name": "somebody", "sku": 7,
        });
        assert_eq!(
            extracted(json!({ "free_reward_actions": [row, row, "odd"] })),
            json!({ "action_issues": [{
                "feature": "free_reward", "status": "failed", "kind": "free_reward",
                "failure_stage": "response", "reason": "step_exception",
                "sent_state": "unproven", "count": 2, "error_type": "OtherError", "sku": 7,
            }] })
        );
    }

    #[test]
    fn a_condition_of_the_game_is_no_issue() {
        let rows = json!([
            { "status": "insufficient_currency" },
            { "status": "blocked", "reason": "not_open" },
            { "status": "confirmed" },
            { "status": "not_executed", "reason": "request_already_sent" },
        ]);
        assert_eq!(extracted(json!({ "mail_actions": rows })), json!({}));
    }

    #[test]
    fn a_reply_code_says_whether_the_server_refused() {
        let found = extracted(json!({ "mail_actions": [
            { "status": "rejected", "code": 7 },
            { "status": "rejected", "error_code": -1 },
        ] }));
        let [refused, lost] = found["action_issues"].as_array().unwrap().as_slice() else {
            panic!("{found}");
        };
        assert_eq!(
            (
                &refused["status"],
                &refused["reason"],
                &refused["sent_state"]
            ),
            (&json!("failed"), &json!("server_refused"), &json!("sent"))
        );
        assert_eq!(
            (&lost["status"], &lost["reason"]),
            (&json!("uncertain"), &json!("response_result_missing"))
        );
    }

    #[test]
    fn a_first_clear_names_each_thing_it_lacks() {
        let found = extracted(json!({ "stage_first_clear_actions": [{
            "status": "unavailable",
            "missing": ["stage_function_604", "same_role_body_544", "made_up"],
        }] }));
        let shown: Vec<_> = rows(found.get("action_issues"))
            .iter()
            .map(|row| (row["reason"].as_str(), row["failure_stage"].as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (Some("same_role_body_544"), Some("state_read")),
                (Some("stage_function_604"), Some("eligibility")),
            ]
        );
    }

    #[test]
    fn a_failed_purchase_keeps_the_numbers_that_prove_it() {
        let found = extracted(json!({ "shop_purchase_actions": [{
            "status": "uncertain", "kind": "shop_purchase",
            "diagnostics": {
                "resources": [
                    { "kind": "gold", "counter": 2, "expected_delta": -5, "before": 9 },
                    { "kind": "private", "counter": 2, "expected_delta": -5 },
                ],
                "quota_before": 1, "quota_expected": 2,
                "shopping_result": { "code": 0, "cart_results": [{ "code": 3, "text": "x" }] },
                "commands": [{ "command": 900, "count": 1 }, { "command": 29, "count": 4 }],
                "account": "secret",
            },
        }] }));
        let row = &found["action_issues"][0];
        assert_eq!(row["resource_deltas"], json!([["gold", 2, -5, null, 9]]));
        assert_eq!(row["quota_counts"], json!([1, 2, null]));
        assert_eq!(row["receipt_codes"], json!([0, 3]));
        assert_eq!(row["observed_commands"], json!([[29, 4], [900, 1]]));
        assert!(!found.to_string().contains("secret"));
    }

    #[test]
    fn a_card_list_read_by_a_later_session_is_no_issue() {
        let actions = json!([
            { "kind": "cardbook_daily", "status": "unknown", "missing": "current_card_roster_715" },
            { "kind": "cardbook_dispatch", "status": "confirmed" },
            { "kind": "cardbook_daily", "status": "daily_limit_complete" },
        ]);
        let report =
            |sessions: u32| json!({ "fresh_sessions": sessions, "cardbook_actions": actions });
        assert_eq!(extracted(report(2)), json!({}));
        assert_eq!(
            extracted(report(1))["action_issues"][0]["status"],
            "read_failed"
        );
    }
}
