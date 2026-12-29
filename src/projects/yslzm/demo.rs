//! A realistic sample day for a preview of the card, built through the real board.
//!
//! Port of `autocontrol/projects/yslzm/demo.py`.

use clap::ValueEnum;
use serde_json::{Map, Value, json};

use crate::board::projection::PhaseFacts;
use crate::projects::Setup;

const DAY: &str = "2026-11-17";

/// How far the sample day is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Stage {
    /// In the middle of the dailies.
    Running,
    /// The round is over.
    Finished,
    /// Everything is done.
    Done,
}

fn updates(rows: Value) -> Vec<(String, Map<String, Value>)> {
    let Value::Array(rows) = rows else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|row| Some((row[0].as_str()?.to_owned(), row[1].as_object()?.clone())))
        .collect()
}

fn ended(phase: &str, execution: &str, rows: Value) -> PhaseFacts {
    PhaseFacts {
        phase: phase.to_owned(),
        game_day: Some(DAY.to_owned()),
        execution: Some(execution.to_owned()),
        updates: updates(rows),
        ..PhaseFacts::default()
    }
}

pub fn demo_snapshot(setup: &Setup, stage: Stage) -> Value {
    let at = |clock: &str| {
        setup
            .schedule
            .local_iso(&format!("{DAY}T{clock}:00+08:00"))
            .expect("a valid time")
    };
    let epoch = |clock: &str| at(clock).timestamp().as_second();
    let stamp = |clock: &str| epoch(clock) as f64;

    let mut board = setup.new_projection(&at("09:15"), false);
    board.set_round(&setup.phases);
    let goals = json!({
        "cardbook": {"status": "awaiting_completion", "counts": {
            "ordinary_sent": 9, "ordinary_limit": 13, "next_completion": epoch("12:04")}},
        "arena": {"status": "complete", "counts": {"obtained": 12, "limit": 12}},
        "guild": {"status": "incomplete"},
        "daily_activity": {"status": "incomplete", "counts": {
            "chests_claimed": 4, "chests_target": 6}},
        "requested_shop": {"status": "complete"},
        "red_dots": {"status": "incomplete", "counts": {"claimable": 3}},
        "member_rewards": {"status": "complete"},
        "vigor_exchange": {"status": "complete", "counts": {"used": 20, "target": 20}},
        "pets": {"status": "incomplete"},
        "endorsement": {"status": "incomplete"},
        "first_clears": {"status": "blocked"},
        "free_lottery": {"status": "complete"},
        "wardrobe_palettes": {"status": "incomplete"},
        "activities": {"status": "incomplete", "counts": {"open": 3}},
    });
    for event in [
        json!({"kind": "plan", "phase": "cardbook", "observed_at": stamp("09:16"),
            "plan": {"game_day": DAY, "full_checklist_summary": {"goals": goals}}}),
        json!({"kind": "phase_started", "phase": "cardbook"}),
        json!({"kind": "task_finished", "task_id": "cardbook", "status": "complete",
            "current": 13, "total": 13, "unit": "派遣", "observed_at": stamp("09:31")}),
        json!({"kind": "phase_finished", "phase": "cardbook", "status": "complete"}),
    ] {
        board.apply_event(&event);
    }
    // The window of 06:00 ran.
    board.mark_slot("cardbook", &at("09:16"), false);
    for event in [
        json!({"kind": "phase_started", "phase": "auto", "observed_at": stamp("09:32")}),
        json!({"kind": "task_finished", "task_id": "guild", "status": "waiting",
            "next_run_at": stamp("13:15")}),
        json!({"kind": "task_progress", "task_id": "daily_activity", "status": "complete",
            "current": 6, "total": 6, "unit": "宝箱"}),
        json!({"kind": "task_failed", "task_id": "pet_care", "reason": "action_exception"}),
        json!({"kind": "task_finished", "task_id": "stage_first_clears", "status": "blocked",
            "reason": "story_execution_unavailable"}),
        json!({"kind": "task_finished", "task_id": "lottery_red_envelope",
            "status": "uncertain", "reason": "request_result_missing"}),
        json!({"kind": "task_finished", "task_id": "vip_weekly_gift", "status": "unknown",
            "reason": "state_unavailable"}),
        json!({"kind": "task_started", "task_id": "red_dots"}),
        json!({"kind": "task_started", "task_id": "mail", "observed_at": stamp("10:12")}),
    ] {
        board.apply_event(&event);
    }
    if stage == Stage::Running {
        return board.snapshot();
    }

    let finished =
        |task: &str| json!({"kind": "task_finished", "task_id": task, "status": "complete"});
    for task in ["mail", "red_dots", "endorsement_maintenance"] {
        board.apply_event(&finished(task));
    }
    board.apply_event(&json!({"kind": "phase_finished", "phase": "auto", "status": "partial"}));
    board.apply_result(&ended(
        "craft",
        "partial",
        json!([
            ["gold_purchase", {"status": "complete"}],
            ["stamina_purchase", {"status": "complete"}],
            ["heart_crafting", {"status": "complete"}],
            ["main_story_crafting", {"status": "blocked", "reason": "no_material_route"}],
        ]),
    ));
    board.apply_result(&ended(
        "wardrobe",
        "complete",
        json!([
            ["palette_unlock", {"status": "complete"}],
            ["qianhuan", {"status": "complete"}],
        ]),
    ));
    board.apply_result(&PhaseFacts {
        finished_at: Some(json!(format!("{DAY}T10:41:00+08:00"))),
        ..ended(
            "activities",
            "partial",
            json!([
                ["activity_resources", {"status": "complete"}],
                ["astrology", {"status": "complete"}],
                ["ring_toss", {"status": "waiting_for_completion", "next_run_at": stamp("17:15")}],
                ["penglai", {"status": "closed"}],
                ["activity_discovery", {"status": "unsupported"}],
            ]),
        )
    });
    if stage == Stage::Done {
        for task in [
            "guild",
            "pets",
            "endorsement",
            "first_clears",
            "main_story_crafting",
            "ring_toss",
            "activity_discovery",
            "lottery_red_envelope",
            "vip_weekly_gift",
            "cardbook",
        ] {
            board.apply_event(&finished(task));
        }
        // The later windows of the event book ran too.
        for slot in ["14:00", "22:00"] {
            board.mark_slot("cardbook", &at(slot), false);
        }
    }
    board.finish_run(&at("10:41"));
    board.snapshot()
}
