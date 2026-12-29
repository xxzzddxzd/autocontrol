//! The built-in project yslzm.
//!
//! Port of `autocontrol/projects/yslzm/`. Only fixed words and bounded numbers of what its worker
//! reports are kept.

pub mod catalog;
mod conformance;
pub mod demo;
pub mod diagnostics;
mod fields;
mod phases;
mod states;
pub mod summary;
#[cfg(test)]
mod tests;
mod vocabulary;
mod words;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::admission::Criterion;
use crate::board::catalog::TaskKind;
use crate::board::projection::PhaseFacts;
use crate::projects::{
    OnEvent, OnReport, Options, Project, Record, RoundAborted, RunScope, Setup, UnknownPhase,
    expand_home,
};
use fields::set;
use summary::result_exit_code;

/// One round: claim and send out the event book, finish the dailies, buy and craft, unlock
/// palettes, and at last use the day's activity resources in a fresh session.
const PHASES: [&str; 5] = ["cardbook", "auto", "craft", "wardrobe", "activities"];
/// Phases have taken up to about 14 minutes.
const PHASE_TIMEOUT: Duration = Duration::from_secs(1800);
const OBSERVE_TIMEOUT: Duration = Duration::from_secs(180);

/// Red-dot sources in the last status read of the auto phase, and the step that claims each.
const SETTLED_SOURCES: [(&str, &str); 8] = [
    ("lottery_sign_coins", "lottery_sign_coins"),
    ("lottery_sign_ins", "lottery_sign"),
    ("ui_coin_buttons", "ui_coin_rewards"),
    ("vvanna_rewards", "vvanna_reward"),
    ("vvanna_quiz", "vvanna_quiz"),
    ("blind_box_workshop", "blind_box"),
    ("monthly_sign", "monthly_sign"),
    ("discount_packages", "discount_package_reward"),
];
const NOTHING_LEFT: [&str; 4] = ["claimable", "claimable_count", "unknown", "unsupported"];
/// Counts of confirmed actions, by group.
const CONFIRMED: [&str; 5] = [
    "confirmed_reward_counts",
    "confirmed_cardbook_counts",
    "confirmed_arena_counts",
    "confirmed_activity_counts",
    "confirmed_pet_counts",
];

pub struct Yslzm {
    setup: Setup,
}

impl Yslzm {
    pub fn new(options: &Options) -> Self {
        let default = |path: &str| expand_home(Path::new(path));
        Self {
            setup: Setup {
                name: "yslzm".to_owned(),
                catalog: Arc::new(catalog::catalog()),
                schedule: Arc::new(catalog::schedule()),
                phases: PHASES.map(str::to_owned).to_vec(),
                commands: phases::COMMANDS.map(str::to_owned).to_vec(),
                status_phase: "status".to_owned(),
                workdir: options.workdir_or(default("~/Documents/workspace/yslzm")),
                private: options.private_or(default("~/.config/yslzm")),
                python: options.python(),
                // Cards sent before this console existed keep being updated.
                uuid_namespace: "yslzm-daily-board".to_owned(),
                phase_timeout: Some(PHASE_TIMEOUT),
                observe_timeout: OBSERVE_TIMEOUT,
                manifest_path: None,
            },
        }
    }
}

fn object<'a>(record: &'a Record, key: &str) -> Option<&'a Record> {
    record.get(key).and_then(Value::as_object)
}

fn word<'a>(record: &'a Record, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

fn number(record: &Record, key: &str) -> Option<i64> {
    record.get(key).and_then(Value::as_i64)
}

fn cleared(step: &str) -> (String, Record) {
    let mut state = Record::new();
    set(&mut state, "status", "cleared");
    (step.to_owned(), state)
}

/// Steps the last read of the auto phase shows done for now.
///
/// A claim reports `confirmed`, which is not done, because the job does not read its source again.
/// The phase's last status read comes after both reward passes and already shows it: a source
/// with nothing left to claim, the arena goal complete, or both quotas of the association used.
/// Anything partial, unknown or unsupported stays as the worker reported it.
fn settled_steps(record: &Record) -> Vec<(String, Record)> {
    if word(record, "command") != Some("auto") {
        return Vec::new();
    }
    let mut steps = Vec::new();
    let details = object(record, "feature_details");
    let sources = details
        .and_then(|details| object(details, "red_dot_sources"))
        .and_then(|red| object(red, "sources"));
    if let Some(sources) = sources {
        let settled = |row: &Record| {
            matches!(word(row, "status"), Some("cleared" | "complete"))
                && NOTHING_LEFT
                    .iter()
                    .all(|key| !row.contains_key(*key) || number(row, key) == Some(0))
        };
        steps.extend(
            SETTLED_SOURCES
                .iter()
                .filter(|(source, _)| object(sources, source).is_some_and(settled))
                .map(|(_, step)| cleared(step)),
        );
    }
    let goals = object(record, "full_checklist_summary").and_then(|list| object(list, "goals"));
    let Some(goals) = goals else {
        return steps;
    };
    if object(goals, "arena").and_then(|arena| word(arena, "status")) == Some("complete") {
        steps.push(cleared("arena_daily"));
        let climb = details
            .and_then(|details| object(details, "arena_climb"))
            .and_then(|climb| word(climb, "status"));
        if matches!(
            climb,
            Some("target_reached" | "unwinnable" | "no_higher_opponents")
        ) {
            steps.push(cleared("arena_climb"));
        }
    }
    let reached = |counts: &Record, used: &str, target: &str, least: i64| {
        let (used, target) = (number(counts, used), number(counts, target));
        target.is_some_and(|target| target >= least && used.is_some_and(|used| used >= target))
    };
    let guild = object(goals, "guild").and_then(|guild| object(guild, "counts"));
    if guild.is_some_and(|counts| {
        reached(counts, "support_used", "support_target", 3)
            && reached(counts, "inspiration_used", "inspiration_target", 5)
    }) {
        steps.push(cleared("guild_daily"));
    }
    steps
}

impl Project for Yslzm {
    fn setup(&self) -> &Setup {
        &self.setup
    }

    fn new_run_scope(&self) -> Option<RunScope> {
        Some(phases::new_run_scope())
    }

    fn observe(
        &self,
        day: &str,
        timeout: Option<Duration>,
        _round_id: Option<&str>,
        on_event: OnEvent<'_>,
    ) -> (i32, Record) {
        // A worker that did not start or did not end tells nothing about the account.
        phases::observe(&self.setup, day, timeout, on_event).unwrap_or_else(|_| {
            let mut record = Record::new();
            set(&mut record, "execution", "failed");
            set(&mut record, "failure_stage", "connect");
            (1, record)
        })
    }

    fn run_phase(
        &self,
        phase: &str,
        day: &str,
        run_scope: Option<&mut RunScope>,
        _round_id: Option<&str>,
        on_event: OnEvent<'_>,
    ) -> Result<Record, UnknownPhase> {
        phases::run_phase(&self.setup, phase, day, run_scope, on_event)
    }

    /// Only when the operator asks for it: `{"shared_session": true}` in `autocontrol.json`.
    fn shares_session(&self) -> bool {
        self.setup.settings().get("shared_session") == Some(&Value::Bool(true))
    }

    fn run_round(
        &self,
        phases: &[String],
        day: &str,
        run_scope: Option<&mut RunScope>,
        _round_id: Option<&str>,
        on_report: OnReport<'_>,
    ) -> Result<(), RoundAborted> {
        phases::run_round(&self.setup, phases, day, run_scope, on_report)
    }

    fn result_facts(&self, record: &Record) -> PhaseFacts {
        let phase = word(record, "command").unwrap_or_default();
        let is_job = |key: &str| {
            self.setup
                .catalog
                .task(key)
                .is_some_and(|task| matches!(task.kind, TaskKind::Job) && task.section == phase)
        };
        let mut updates: Vec<(String, Record)> = object(record, "policy_jobs")
            .into_iter()
            .flatten()
            .filter(|(key, _)| is_job(key))
            .filter_map(|(key, state)| Some((key.clone(), state.as_object()?.clone())))
            .collect();
        if phase == "cardbook" {
            if let Some(status) = word(record, "cardbook_status") {
                let mut state = record.clone();
                set(&mut state, "status", status);
                updates.push(("cardbook".to_owned(), state));
            }
            if matches!(word(record, "failure_stage"), Some("process" | "summary")) {
                let mut state = Record::new();
                set(&mut state, "status", "result_unavailable");
                set(&mut state, "reason", "ended_without_result");
                updates.push(("cardbook".to_owned(), state));
            }
        }
        updates.extend(settled_steps(record));
        let owned = |key: &str| word(record, key).map(str::to_owned);
        PhaseFacts {
            phase: phase.to_owned(),
            game_day: owned("game_day"),
            goals: object(record, "full_checklist_summary")
                .and_then(|list| object(list, "goals"))
                .cloned()
                .unwrap_or_default(),
            updates,
            execution: owned("execution"),
            reason: owned("failure_stage"),
            finished_at: record.get("finished_at").cloned(),
            ..PhaseFacts::default()
        }
    }

    fn exit_code(&self, record: &Record) -> i32 {
        result_exit_code(record)
    }

    fn conformance(&self) -> Vec<Criterion> {
        conformance::check(&self.setup)
    }

    /// The standard metrics, as far as the worker's own record shows them.
    fn phase_metrics(&self, record: &Record) -> Map<String, Value> {
        let counted: i64 = CONFIRMED
            .iter()
            .filter_map(|group| object(record, group))
            .flat_map(|counts| counts.values())
            .filter_map(Value::as_i64)
            .filter(|count| *count >= 0)
            .sum();
        let by_jobs: i64 = object(record, "policy_jobs")
            .into_iter()
            .flat_map(|jobs| jobs.values())
            .filter_map(|job| job.get("confirmed_actions")?.as_i64())
            .sum();
        let issues = |status: &str| -> i64 {
            record
                .get("action_issues")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .filter(|issue| word(issue, "status") == Some(status))
                .map(|issue| number(issue, "count").unwrap_or(1))
                .sum()
        };
        let mut metrics = Map::new();
        set(&mut metrics, "actions_confirmed", counted + by_jobs);
        set(&mut metrics, "actions_failed", issues("failed"));
        set(&mut metrics, "actions_unconfirmed", issues("uncertain"));
        // Logins are known only for a round whose phases share one worker.
        for (metric, source) in [
            ("actions_sent", "sent_actions"),
            ("sessions", "session_logins"),
        ] {
            if let Some(count) = number(record, source) {
                set(&mut metrics, metric, count);
            }
        }
        metrics
    }
}
