//! The jobs of the later phases: what each confirmed and where it stands.

use serde_json::Value;

use super::super::diagnostics::is_reason;
use super::super::fields::{
    Fields, allowed, counts, either, is, number, objects, present, set, text, whole,
};
use super::super::states::{
    AUTO_STATES, PHASE_COUNTS, PHASE_REASONS, PHASE_STATES, PHASE_SUCCESS, PHASE_WAITING,
    PLACEHOLDER_JOBS,
};
use super::super::words::{CONDITIONS, has};
use super::{Run, error_type, is_true, iso_day};

/// The largest number the game's own fields hold.
const MAX_AMOUNT: i64 = 0x7fff_ffff;
const MAX_COUNT: i64 = 100_000;
const CATEGORIES: [&str; 5] = ["fashion", "dye", "makeup", "photo", "card"];

pub fn graded(run: &Run<'_>, jobs: &[&str], mut result: Fields) -> Fields {
    let summary = run.summary;
    let day = iso_day(summary, "game_day");
    if let Some(day) = day {
        set(&mut result, "game_day", day);
    }
    let Some(reported) = summary.get("policy_jobs").and_then(Value::as_object) else {
        set(&mut result, "policy_jobs", Fields::new());
        return run.without_summary(result);
    };
    let states = summary.get("policy_job_states").and_then(Value::as_object);
    let mut found = Fields::new();
    let mut problems = Fields::new();
    let mut waiting = false;
    for name in jobs {
        let Some(rows) = reported.get(*name).and_then(Value::as_array) else {
            continue;
        };
        let rows: Vec<&Fields> = objects(rows).collect();
        let own = match rows.last() {
            Some(last) => text(last, "status"),
            None => Some("cleared"),
        };
        let status = match states.and_then(|states| states.get(*name)) {
            Some(state) => state.as_str(),
            None => own,
        };
        let status = status
            .filter(|status| has(PHASE_STATES, status))
            .unwrap_or("unrecognized");
        set(&mut found, name, job(name, status, &rows));
        waiting |= has(PHASE_WAITING, status);
        let planned = has(PLACEHOLDER_JOBS, name) && status == "unsupported";
        if !has(PHASE_SUCCESS, status) && !has(PHASE_WAITING, status) && !planned {
            set(&mut problems, name, status);
        }
    }
    let whole_phase = found.len() == jobs.len() && problems.is_empty();
    set(&mut result, "policy_jobs", found);
    if !problems.is_empty() {
        set(&mut result, "feature_problems", problems);
    }
    let state = run.execution.filter(|state| {
        has(AUTO_STATES, state) || matches!(*state, "waiting" | "session_refresh_required")
    });
    let execution = match state {
        Some(state @ ("pending_reconciliation" | "uncertain" | "session_refresh_required")) => {
            state
        }
        _ if run.exit_code != 0 => "failed",
        Some(state @ ("awaiting_refresh" | "partial")) => state,
        _ if !whole_phase || !run.reached(day) => "partial",
        _ if waiting => "waiting",
        _ => "complete",
    };
    set(&mut result, "execution", execution);
    result
}

/// The confirmed actions of a kind.
fn confirmed<'a>(rows: &[&'a Fields], kind: &str) -> Vec<&'a Fields> {
    rows.iter()
        .copied()
        .filter(|row| is(row, "kind", kind) && is(row, "status", "confirmed"))
        .collect()
}

/// The sum of a field over the rows where it is a plausible amount.
fn sum(rows: &[&Fields], key: &str, most: i64) -> i64 {
    rows.iter()
        .filter_map(|row| whole(row.get(key), 1, most))
        .sum()
}

/// How often the rows did something: once each, unless they say otherwise.
fn times(rows: &[&Fields]) -> i64 {
    rows.iter()
        .filter_map(|row| match row.get("count") {
            None => Some(1),
            count => whole(count, 1, MAX_COUNT),
        })
        .sum()
}

fn job(name: &str, status: &str, rows: &[&Fields]) -> Fields {
    let mut value = Fields::new();
    set(&mut value, "status", status);
    let done = rows
        .iter()
        .filter(|row| is(row, "status", "confirmed"))
        .count();
    set(&mut value, "confirmed_actions", done);
    let sent = rows
        .iter()
        .rev()
        .find_map(|row| number(row.get("sent_actions")));
    if let Some(sent) = sent {
        set(&mut value, "sent_actions", sent);
    }
    match name {
        "astrology" => astrology(&mut value, rows),
        "bear" => bear(&mut value, rows),
        "penglai" => {
            let actions = confirmed(rows, "plant_tree");
            for (operation, key) in [
                (1, "confirmed_plantings"),
                (2, "confirmed_waterings"),
                (3, "confirmed_harvests"),
            ] {
                let count = actions
                    .iter()
                    .filter(|row| row.get("operation").and_then(Value::as_i64) == Some(operation))
                    .count();
                set(&mut value, key, count);
            }
        }
        "produce_activity" | "produce_common" => {
            let kind = if name == "produce_activity" {
                "activity_produce"
            } else {
                "activity_produce_common"
            };
            let produced = sum(&confirmed(rows, kind), "produced", MAX_COUNT);
            set(&mut value, "confirmed_produce_outputs", produced);
        }
        _ => {}
    }
    for (kind, key) in [
        ("craft_material_purchase", "material_purchases"),
        ("craft_material_sweep", "material_sweeps"),
        ("fashion_craft", "fashion_crafts"),
        ("fashion_extension", "extensions"),
        ("suit_card_reward", "suit_rewards"),
    ] {
        let count = confirmed(rows, kind).len();
        if count > 0 {
            set(&mut value, key, count);
        }
    }
    let resource = match name {
        "gold_purchase" => Some("gold"),
        "stamina_purchase" => Some("stamina"),
        _ => None,
    };
    if let Some(resource) = resource {
        let mut bought = confirmed(rows, "daily_resource_purchase");
        bought.retain(|row| is(row, "resource", resource));
        let bought = sum(&bought, "count", 65_535);
        set(&mut value, "confirmed_purchase_times", bought);
    }
    if let Some(last) = rows.last() {
        value.extend(counts(last, PHASE_COUNTS.iter().copied()));
        explain(&mut value, status, last, rows);
    }
    value
}

fn astrology(value: &mut Fields, rows: &[&Fields]) {
    let spins = confirmed(rows, "astrology_spin");
    set(value, "confirmed_spins", spins.len());
    let points = sum(&spins, "points", MAX_COUNT);
    set(value, "confirmed_astrology_points", points);
    let gold = sum(&spins, "gold", MAX_COUNT);
    set(value, "confirmed_astrology_gold", gold);
    let claimed = confirmed(rows, "astrology_reward")
        .into_iter()
        .filter(|row| is_true(row, "reward_claimed"))
        .count();
    set(value, "confirmed_score_rewards", claimed);
    let attempts = confirmed(rows, "astrology_attempt_reward");
    set(value, "confirmed_attempt_rewards", attempts.len());
    let gained = sum(&attempts, "gain", MAX_COUNT);
    set(value, "confirmed_attempts_gained", gained);
}

fn bear(value: &mut Fields, rows: &[&Fields]) {
    let mut trades = confirmed(rows, "bear_buy");
    let sales = confirmed(rows, "bear_sell");
    let mut welcome = confirmed(rows, "bear_welcome");
    welcome.retain(|row| is_true(row, "reward_claimed"));
    let store = confirmed(rows, "bear_store");

    set(value, "confirmed_bear_welcome_rewards", welcome.len());
    let coupons = sum(&welcome, "coupons", MAX_AMOUNT);
    set(value, "confirmed_bear_welcome_coupons", coupons);
    let bought = sum(&store, "quantity", MAX_COUNT);
    set(value, "confirmed_bear_store_purchases", bought);
    for (currency, key) in [
        (116, "confirmed_bear_store_score_spent"),
        (120, "confirmed_bear_store_jars_spent"),
    ] {
        let mut paid = store.clone();
        paid.retain(|row| row.get("currency").and_then(Value::as_i64) == Some(currency));
        set(value, key, sum(&paid, "spent", MAX_AMOUNT));
    }
    set(value, "confirmed_bear_buys", times(&trades));
    set(value, "confirmed_bear_sells", times(&sales));
    let jars = sum(&sales, "jars", MAX_COUNT);
    set(value, "confirmed_bear_jars", jars);
    trades.extend(sales);
    let gained = sum(&trades, "score_delta", MAX_AMOUNT);
    set(value, "confirmed_bear_score_gained", gained);
    let spent: i64 = trades
        .iter()
        .filter_map(|row| whole(row.get("score_delta"), -MAX_AMOUNT, -1))
        .sum();
    set(value, "confirmed_bear_score_spent", -spent);
}

/// Why a job stands where it does, from its last row.
fn explain(value: &mut Fields, status: &str, last: &Fields, rows: &[&Fields]) {
    let known = |word: &str| has(PHASE_REASONS, word) || is_reason(word) || has(CONDITIONS, word);
    if let Some(reason) = text(last, "reason").filter(|reason| known(reason)) {
        set(value, "reason", reason);
    }
    if let Some(error) = error_type(last, "error_type") {
        set(value, "error_type", error);
    } else if matches!(status, "uncertain" | "pending_reconciliation" | "unknown") {
        // The last row only sums up; the error is in the row where it happened.
        let cause = rows.iter().rev().find(|row| {
            matches!(
                text(row, "status"),
                Some("uncertain" | "failed" | "unknown")
            ) && present(row, "error_type").is_some()
        });
        if let Some(cause) = cause {
            if let Some(error) = error_type(cause, "error_type") {
                set(value, "error_type", error);
            }
            if let Some(reason) = allowed(cause, "reason", PHASE_REASONS) {
                set(value, "reason", reason);
            }
            value.extend(counts(cause, ["operation", "slot"]));
        }
    }
    if let Some(category) = text(last, "category").filter(|word| CATEGORIES.contains(word)) {
        set(value, "category", category);
    }
    if let Some(unfinished) = last
        .get("unfinished_by_category")
        .and_then(Value::as_object)
    {
        let unfinished = counts(unfinished, CATEGORIES);
        set(value, "unfinished_by_category", unfinished);
    }
    let blocked = either(last, ["blocked_reason_counts", "blocked_counts"]);
    if let Some(blocked) = blocked.and_then(Value::as_object) {
        let kept: Fields = blocked
            .iter()
            .filter(|(reason, count)| known(reason) && whole(Some(count), 1, MAX_COUNT).is_some())
            .map(|(reason, count)| (reason.clone(), count.clone()))
            .collect();
        set(value, "blocked_reason_counts", kept);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::summarize;
    use super::*;

    const DAY: &str = "2026-12-05";

    fn wardrobe(palettes: Value, exit_code: i32) -> Value {
        let summary = json!({
            "execution": "complete", "game_day": DAY,
            "policy_jobs": { "palette_unlock": palettes, "qianhuan": [] },
        });
        summarize("wardrobe", DAY, exit_code, summary.as_object()).into()
    }

    #[test]
    fn a_phase_is_as_far_as_its_jobs() {
        for (status, execution) in [
            ("complete", "complete"),
            ("waiting", "waiting"),
            ("blocked", "partial"),
            ("made_up", "partial"),
        ] {
            let record = wardrobe(json!([{ "status": status }]), 0);
            assert_eq!(record["execution"], execution, "{status}");
            assert_eq!(record["policy_jobs"]["qianhuan"]["status"], "cleared");
        }
        let record = wardrobe(json!([{ "status": "complete" }]), 1);
        assert_eq!(record["execution"], "failed");
        assert_eq!(wardrobe(json!(null), 0)["execution"], "partial");
    }

    #[test]
    fn an_uncertain_job_names_the_error_behind_it() {
        let record = wardrobe(
            json!([
                { "status": "uncertain", "error_type": "TimeoutError", "slot": 3,
                  "reason": "session_interrupted" },
                { "status": "uncertain", "reason": "somebody's own words" },
            ]),
            0,
        );
        let job = &record["policy_jobs"]["palette_unlock"];
        assert_eq!(job["error_type"], "TimeoutError");
        assert_eq!(job["reason"], "session_interrupted");
        assert_eq!(job["slot"], 3);
    }

    #[test]
    fn trades_are_added_up() {
        let rows = json!([
            { "kind": "bear_buy", "status": "confirmed", "score_delta": -30 },
            { "kind": "bear_buy", "status": "failed", "score_delta": -500 },
            { "kind": "bear_sell", "status": "confirmed", "count": 2, "score_delta": 70, "jars": 4 },
        ]);
        let rows: Vec<&Fields> = objects(rows.as_array().unwrap()).collect();
        let mut value = Fields::new();
        bear(&mut value, &rows);
        for (key, expected) in [
            ("confirmed_bear_buys", 1),
            ("confirmed_bear_sells", 2),
            ("confirmed_bear_score_gained", 70),
            ("confirmed_bear_score_spent", 30),
            ("confirmed_bear_jars", 4),
        ] {
            assert_eq!(value[key], expected, "{key}");
        }
    }
}
