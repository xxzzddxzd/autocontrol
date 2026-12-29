//! When the day's remaining rounds run, what each is for, and when an item runs next.
//!
//! Times are compared on the wall clock of the schedule's zone, as Python does.

use std::collections::{BTreeMap, BTreeSet};

use jiff::ZonedDateTime;
use jiff::civil::{Date, DateTime};
use serde_json::Value;

use super::CardRenderer;
use super::checklist::{Checklist, DAY, Entry, Item, WINDOW_ENDED};
use super::elements::{Row, list, text};
use crate::board::catalog::Status;
use crate::schedule::{SAME_TIME, ScheduleError};

/// A slotted phase's slots on the shown day and on the next one, in order.
pub struct Slots {
    pub today: Vec<DateTime>,
    pub tomorrow: Vec<DateTime>,
}

/// The remaining rounds of the shown service day, seen from the snapshot's clock.
pub struct Agenda<'a> {
    pub now: ZonedDateTime,
    /// `now` on the wall clock.
    pub wall: DateTime,
    pub day: Date,
    pub reset: DateTime,
    /// Remaining wakes before the reset, sorted.
    pub runs: Vec<DateTime>,
    /// What the wakes that are no fixed time are for.
    pub labels: Vec<(DateTime, String)>,
    pub first_tomorrow: DateTime,
    /// Every slotted phase's slots.
    pub slots: BTreeMap<&'a str, Slots>,
    /// A round is executing right now.
    pub in_round: bool,
    /// Sections whose phase has not started this round.
    pub pending: BTreeSet<&'a str>,
    /// Sections whose phase is running.
    pub active: BTreeSet<&'a str>,
    /// Runs that are not one phase's slot only.
    pub regular: BTreeSet<DateTime>,
    /// Server-reported runs.
    pub dynamic_only: BTreeSet<DateTime>,
    /// What those runs execute (`None`: everything).
    pub dynamic_sections: Option<BTreeSet<&'a str>>,
    /// Wakes that run only a recurring phase's slot.
    pub slot_only: BTreeSet<DateTime>,
    /// Server times only wake phases run, with their sections.
    pub owned: BTreeMap<DateTime, BTreeSet<&'a str>>,
}

impl Agenda<'_> {
    pub fn next_wake(&self) -> DateTime {
        self.runs.first().copied().unwrap_or(self.first_tomorrow)
    }

    pub fn label(&self, run: DateTime) -> &str {
        self.labels
            .iter()
            .find(|(stamp, _)| *stamp == run)
            .map_or("", |(_, label)| label.as_str())
    }

    /// Compact time: 13:15 / 凌晨01:15 / 次日08:00 / 昨晚23:30 / 明日06:00 / 今晚23:31.
    ///
    /// Plain times are on the date the shown day is named after; `明日` is the next service day;
    /// the others are the edges of a day that spans two dates. A day named after the date it
    /// ends on starts the evening before: a time still to come that evening is `今晚`.
    pub fn when(&self, stamp: DateTime) -> String {
        let date = stamp.date();
        let tonight = self.reset.date() == self.day
            && self.wall < stamp
            && date == self.wall.date()
            && (date < self.day || stamp >= self.reset);
        let word = if tonight {
            "今晚"
        } else if stamp >= self.reset {
            "明日"
        } else if date == self.day {
            ""
        } else if date < self.day {
            "昨晚"
        } else if stamp.hour() < 6 {
            "凌晨"
        } else {
            "次日"
        };
        format!("{word}{}", clock(stamp))
    }
}

pub fn clock(stamp: DateTime) -> String {
    format!("{:02}:{:02}", stamp.hour(), stamp.minute())
}

fn near(one: DateTime, other: DateTime) -> bool {
    one.duration_since(other).abs() < SAME_TIME
}

fn walls(stamps: &[ZonedDateTime]) -> Vec<DateTime> {
    stamps.iter().map(|stamp| stamp.datetime()).collect()
}

fn verb(status: Status) -> &'static str {
    match status {
        Status::Blocked | Status::Waiting => "再试",
        Status::Failed => "重试",
        Status::ResultUnavailable => "核对",
        _ => "执行",
    }
}

impl<'a> CardRenderer<'a> {
    /// `HH:MM` within the shown service day, otherwise `MM-DD HH:MM`.
    pub fn time(self, value: Option<&Value>, day: &str) -> Option<String> {
        let stamp = self.schedule.local_iso(value?.as_str()?)?;
        let wall = stamp.datetime();
        Some(if self.schedule.service_day(&stamp) == day {
            clock(wall)
        } else {
            format!("{:02}-{:02} {}", wall.month(), wall.day(), clock(wall))
        })
    }

    fn run_section(self, item: &Item<'_>) -> &'a str {
        let key = &item.entry.spec.key;
        self.catalog.run_section(key).unwrap_or_default()
    }

    fn due_at(self, item: &Item<'_>, stamp: DateTime) -> bool {
        self.wall(item.entry.row.get("next_run_at"))
            .is_some_and(|due| near(due, stamp))
    }

    pub fn agenda(
        self,
        snapshot: &Row,
        checklist: &Checklist<'_>,
    ) -> Result<Agenda<'a>, ScheduleError> {
        let (catalog, schedule) = (self.catalog, self.schedule);
        let day_text = text(snapshot, "service_day").unwrap_or_default();
        let start = schedule.day_start(day_text)?;
        let day: Date = day_text
            .parse()
            .map_err(|_| ScheduleError::Day(day_text.to_owned()))?;
        let start_wall = start.datetime();
        let now = text(snapshot, "observed_at")
            .and_then(|value| schedule.local_iso(value))
            .filter(|now| now.datetime() > start_wall)
            .unwrap_or(start);
        let wall = now.datetime();
        let reset = start_wall.saturating_add(DAY);
        let ahead = |stamp: DateTime| wall < stamp && stamp < reset;
        let tomorrow = day.at(0, 0, 0, 0).saturating_add(DAY).date().to_string();

        let mut fixed = BTreeSet::new();
        let mut starts = BTreeSet::new();
        for time in &schedule.spec().times {
            let stamp = schedule.on_day(day_text, time)?.datetime();
            if ahead(stamp) {
                fixed.insert(stamp);
            }
            starts.insert(schedule.on_day(&tomorrow, time)?.datetime());
        }
        let first_tomorrow = starts.first().copied().ok_or(ScheduleError::Time)?;
        let is_fixed = |stamp: DateTime| fixed.iter().any(|run| near(stamp, *run));

        let mut slots = BTreeMap::new();
        let mut labels: Vec<(DateTime, String)> = Vec::new();
        for phase in self.slot_phases() {
            let title = catalog
                .tasks()
                .iter()
                .find(|spec| self.slot_phase(spec) == Some(phase))
                .map_or("", |spec| spec.title.as_str());
            let today = walls(&schedule.slot_stamps(phase, day_text)?);
            for &stamp in &today {
                if !ahead(stamp) || is_fixed(stamp) {
                    continue;
                }
                // This wake runs only that phase.
                if let Some(place) = labels.iter().position(|(run, _)| *run == stamp) {
                    labels[place].1 = title.to_owned();
                } else {
                    labels.push((stamp, title.to_owned()));
                }
            }
            let tomorrow = walls(&schedule.slot_stamps(phase, &tomorrow)?);
            slots.insert(phase, Slots { today, tomorrow });
        }
        let slot_only: BTreeSet<DateTime> = labels.iter().map(|(run, _)| *run).collect();

        let claims = self.claims(snapshot);
        let dynamic_sections: Option<BTreeSet<&'a str>> =
            schedule.spec().dynamic_phases.as_ref().map(|phases| {
                phases
                    .iter()
                    .map(|phase| catalog.phase_section(phase))
                    .collect()
            });
        let woken = |section: &str| {
            dynamic_sections
                .as_ref()
                .is_none_or(|listed| listed.contains(section))
        };
        // Names what a server time runs when no task says it is due then.
        let fallback = if dynamic_sections.is_some() {
            let titles: Vec<&str> = catalog
                .sections
                .iter()
                .filter(|section| woken(&section.key))
                .map(|section| section.title.as_str())
                .collect();
            titles.join("、")
        } else {
            String::new()
        };

        let mut owned = BTreeMap::new();
        let mut dynamic = BTreeSet::new();
        let wakes = list(snapshot, "dynamic_candidates");
        for value in wakes.iter().chain(snapshot.get("next_check_at")) {
            let Some(zoned) = value.as_str().and_then(|value| schedule.local_iso(value)) else {
                continue;
            };
            let stamp = zoned.datetime();
            if !ahead(stamp) || schedule.quiet(&zoned) || is_fixed(stamp) {
                continue;
            }
            let same = labels
                .iter()
                .map(|(run, _)| *run)
                .find(|run| near(stamp, *run));
            if let Some((_, claim)) = claims.iter().find(|(when, _)| near(*when, stamp)) {
                // Only the recurring phase that reported this time runs then.
                if same.is_none() {
                    let title = checklist
                        .items()
                        .find(|item| {
                            claim.contains(self.run_section(item)) && self.due_at(item, stamp)
                        })
                        .map_or("", |item| item.entry.spec.title.as_str());
                    labels.push((stamp, title.to_owned()));
                    owned.insert(stamp, claim.clone());
                }
                continue;
            }
            if let Some(same) = same {
                if schedule.is_dynamic(&zoned, wakes) {
                    dynamic.insert(same); // a slot wake that also runs the server's phases
                }
                continue;
            }
            dynamic.insert(stamp);
            let title = checklist
                .items()
                .find(|item| {
                    !item.done()
                        && self.slot_phase(item.entry.spec).is_none()
                        && woken(self.run_section(item))
                        && self.due_at(item, stamp)
                })
                .map_or(fallback.as_str(), |item| item.entry.spec.title.as_str());
            labels.push((stamp, title.to_owned()));
        }

        let regular: BTreeSet<DateTime> = fixed.union(&dynamic).copied().collect();
        let mut runs = regular.clone();
        runs.extend(labels.iter().map(|(run, _)| *run));
        Ok(Agenda {
            now,
            wall,
            day,
            reset,
            runs: runs.into_iter().collect(),
            labels,
            first_tomorrow,
            slots,
            in_round: false,
            pending: BTreeSet::new(),
            active: BTreeSet::new(),
            regular,
            dynamic_only: dynamic,
            dynamic_sections,
            slot_only,
            owned,
        })
    }

    /// Server times that belong to wake phases only, with the sections of those phases.
    fn claims(self, snapshot: &Row) -> Vec<(DateTime, BTreeSet<&'a str>)> {
        let wake = &self.schedule.spec().wake_phases;
        let owners = snapshot.get("dynamic_owners").and_then(Value::as_object);
        owners
            .into_iter()
            .flatten()
            .filter_map(|(value, found)| {
                let stamp = self.schedule.local_iso(value)?.datetime();
                let found = found.as_array().filter(|found| !found.is_empty())?;
                let sections = found
                    .iter()
                    .map(|name| {
                        let name = name.as_str()?;
                        let phase = wake.iter().find(|phase| *phase == name)?;
                        Some(self.catalog.phase_section(phase))
                    })
                    .collect::<Option<BTreeSet<_>>>()?;
                Some((stamp, sections))
            })
            .collect()
    }

    /// When an unfinished item will be executed next (a `明日` time means not today).
    pub fn next_step(self, item: &Item<'_>, agenda: &Agenda<'_>) -> Option<String> {
        let Entry { spec, row, status } = item.entry;
        if item.running() {
            return None;
        }
        if status == Status::Unsupported || text(row, "reason") == Some(WINDOW_ENDED) {
            return Some("今日不执行".to_owned());
        }
        let due = self.wall(row.get("next_run_at"));
        let section = self.run_section(item);
        let seen = row.get("seen").and_then(Value::as_bool) == Some(true);
        let later = agenda.in_round
            && (agenda.pending.contains(section) || (agenda.active.contains(section) && !seen));
        if later && due.is_none_or(|due| due <= agenda.wall) {
            return Some("本轮稍后".to_owned());
        }
        if let Some(phase) = self.slot_phase(spec) {
            return Some(self.next_slot(item, phase, agenda));
        }

        let woken = agenda
            .dynamic_sections
            .as_ref()
            .is_none_or(|listed| listed.contains(section));
        let mut runs: BTreeSet<DateTime> = agenda
            .regular
            .iter()
            .filter(|run| woken || !agenda.dynamic_only.contains(run))
            .copied()
            .collect();
        if let Some(own) = spec.phase.as_deref() {
            if agenda.slots.contains_key(own) {
                // Listed under another section but run by a phase with its own times.
                runs.extend(self.phase_runs(own, agenda));
            }
        }
        let Some(due) = due.filter(|due| *due > agenda.wall) else {
            let run = runs.first().copied().unwrap_or(agenda.first_tomorrow);
            return Some(format!("{}{}", agenda.when(run), verb(status)));
        };
        let expires = agenda.when(due);
        if due >= agenda.reset {
            return Some(format!("{expires}到期"));
        }
        let attempt = runs
            .into_iter()
            .find(|run| run.saturating_add(SAME_TIME) >= due);
        Some(match attempt {
            Some(attempt) if near(attempt, due) => format!("{expires}执行"),
            attempt => {
                let run = attempt.unwrap_or(agenda.first_tomorrow);
                format!("{expires}到期 · {}执行", agenda.when(run))
            }
        })
    }

    /// A slotted task runs at its next slot, or at the next wake to catch up.
    fn next_slot(self, item: &Item<'_>, phase: &str, agenda: &Agenda<'_>) -> String {
        if !self.schedule.slot_due(phase, &agenda.now, &item.slot_done) {
            return format!("{}执行", agenda.when(self.next_run(phase, agenda)));
        }
        let verb = if item.entry.status == Status::Failed {
            "重试"
        } else {
            "执行"
        };
        format!("{}{verb}", agenda.when(agenda.next_wake()))
    }

    /// Today's remaining wakes of a recurring phase: its slots and times it reported.
    fn phase_runs(self, phase: &str, agenda: &Agenda<'_>) -> BTreeSet<DateTime> {
        let section = self.catalog.phase_section(phase);
        let slots = agenda.slots.get(phase).into_iter();
        let reported = agenda.owned.iter();
        slots
            .flat_map(|slots| &slots.today)
            .copied()
            .filter(|stamp| *stamp > agenda.wall)
            .chain(
                reported
                    .filter(|(_, found)| found.contains(section))
                    .map(|(stamp, _)| *stamp),
            )
            .collect()
    }

    /// A recurring phase's next run: its next slot, or an earlier time it reported.
    pub fn next_run(self, phase: &str, agenda: &Agenda<'_>) -> DateTime {
        let tomorrow = || agenda.slots.get(phase)?.tomorrow.first().copied();
        self.phase_runs(phase, agenda)
            .first()
            .copied()
            .or_else(tomorrow)
            .unwrap_or(agenda.first_tomorrow)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::fixtures::{catalog, schedule, snapshot};
    use super::*;
    use crate::schedule::{Schedule, ScheduleSpec};

    fn on<T>(
        schedule: &Schedule,
        board: &Value,
        check: impl for<'b> FnOnce(CardRenderer<'b>, &Checklist<'b>, Agenda<'b>) -> T,
    ) -> T {
        let catalog = catalog();
        let renderer = CardRenderer::new(&catalog, schedule);
        let source = board.as_object().unwrap();
        let checklist = renderer.checklist(source);
        let agenda = renderer.agenda(source, &checklist).unwrap();
        check(renderer, &checklist, agenda)
    }

    /// What the board's first item says about its next run.
    fn next_on(schedule: &Schedule, task: Value, fields: Value) -> String {
        let board = snapshot(json!([task]), fields);
        on(schedule, &board, |renderer, checklist, agenda| {
            let item = checklist.items().next().unwrap();
            renderer.next_step(item, &agenda).unwrap()
        })
    }

    fn next(task: Value, fields: Value) -> String {
        next_on(&schedule(), task, fields)
    }

    #[test]
    fn the_day_lists_fixed_times_slots_and_server_wakes() {
        let task = json!({"task_id": "guild", "status": "waiting",
                          "next_run_at": "2026-11-17T12:04:00+08:00"});
        let board = snapshot(json!([task]), json!({}));
        let shown = on(&schedule(), &board, |_, _, agenda| {
            let runs = agenda.runs.iter();
            runs.map(|run| agenda.when(*run) + agenda.label(*run))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            shown,
            [
                "12:04协会",
                "13:15",
                "14:00事件簿",
                "21:15",
                "22:00事件簿",
                "凌晨04:30"
            ]
        );
    }

    #[test]
    fn every_unfinished_item_says_when_it_runs_next() {
        for (due, expected) in [
            (json!(null), "12:04再试"),
            (json!("2026-11-17T13:15:00+08:00"), "13:15执行"),
            (json!("2026-11-17T14:00:00+08:00"), "14:00到期 · 21:15执行"),
            (
                json!("2026-11-18T01:30:00+08:00"),
                "凌晨01:30到期 · 凌晨04:30执行",
            ),
            (
                json!("2026-11-18T04:50:00+08:00"),
                "凌晨04:50到期 · 明日06:00执行",
            ),
            (json!("2026-11-18T06:30:00+08:00"), "明日06:30到期"),
        ] {
            let task = json!({"task_id": "guild", "status": "waiting", "next_run_at": due});
            assert_eq!(next(task, json!({})), expected);
        }
        let over = json!({"observed_at": "2026-11-18T04:40:00+08:00", "next_check_at": null});
        let blocked = json!({"task_id": "arena", "status": "blocked"});
        assert_eq!(next(blocked, over), "明日06:00再试");
        let ended = json!({"task_id": "arena", "status": "incomplete", "reason": WINDOW_ENDED});
        assert_eq!(next(ended, json!({})), "今日不执行");
    }

    #[test]
    fn a_slotted_task_catches_up_or_waits_for_its_next_slot() {
        for (status, runs, expected) in [
            ("waiting", json!([]), "12:04执行"),
            ("failed", json!([]), "12:04重试"),
            ("complete", json!([0]), "14:00执行"),
        ] {
            let task = json!({"task_id": "cardbook", "status": status});
            let fields = json!({"slot_runs": {"cardbook": runs}});
            assert_eq!(next(task, fields), expected);
        }
    }

    #[test]
    fn a_time_only_a_wake_phase_reported_runs_only_that_phase() {
        let mut spec = schedule().spec().clone();
        spec.wake_phases = vec!["cardbook".to_owned()];
        let schedule = Schedule::new(spec).unwrap();
        let fields = json!({
            "slot_runs": {"cardbook": [0]},
            "dynamic_owners": {"2026-11-17T12:04:00+08:00": ["cardbook"]},
        });
        let cardbook = json!({"task_id": "cardbook", "status": "waiting"});
        assert_eq!(next_on(&schedule, cardbook, fields.clone()), "12:04执行");
        let arena = json!({"task_id": "arena", "status": "not_started"});
        assert_eq!(next_on(&schedule, arena.clone(), fields), "13:15执行");
        // An ordinary phase shares the time: everything runs then.
        let shared = json!({"dynamic_owners": {"2026-11-17T12:04:00+08:00": ["cardbook", "*"]}});
        assert_eq!(next_on(&schedule, arena, shared), "12:04执行");
    }

    #[test]
    fn server_wakes_may_run_only_some_phases() {
        let mut spec = schedule().spec().clone();
        spec.dynamic_phases = Some(vec!["activities".to_owned()]);
        let schedule = Schedule::new(spec).unwrap();
        let task = |key: &str| json!({"task_id": key, "status": "not_started"});
        assert_eq!(next_on(&schedule, task("arena"), json!({})), "13:15执行");
        assert_eq!(next_on(&schedule, task("ring"), json!({})), "12:04执行");
        let board = snapshot(json!([task("ring")]), json!({}));
        let label = on(&schedule, &board, |_, _, agenda| {
            agenda.label(agenda.next_wake()).to_owned()
        });
        assert_eq!(label, "活动");
    }

    #[test]
    fn a_running_round_still_reaches_its_pending_sections() {
        let board = snapshot(
            json!([{"task_id": "arena", "status": "failed", "seen": true}]),
            json!({}),
        );
        on(&schedule(), &board, |renderer, checklist, mut agenda| {
            let item = checklist.items().next().unwrap();
            agenda.in_round = true;
            agenda.active.insert("auto");
            // Already reported by the running phase: not reached again.
            assert_eq!(renderer.next_step(item, &agenda).unwrap(), "12:04重试");
            agenda.pending.insert("auto");
            assert_eq!(renderer.next_step(item, &agenda).unwrap(), "本轮稍后");
        });
    }

    #[test]
    fn a_day_that_starts_the_evening_before_calls_that_evening_tonight() {
        let late = Schedule::new(ScheduleSpec {
            times: ["09:31", "21:31", "23:31"].map(str::to_owned).to_vec(),
            reset: "23:00".to_owned(),
            ..ScheduleSpec::default()
        })
        .unwrap();
        let blocked = json!({"task_id": "arena", "status": "blocked"});
        let drawn = json!({"service_day": "2026-11-18", "observed_at": null,
                           "next_check_at": "2026-11-17T23:31:00+08:00"});
        assert_eq!(next_on(&late, blocked.clone(), drawn), "今晚23:31再试");
        let evening = json!({"observed_at": "2026-11-17T21:33:00+08:00", "next_check_at": null});
        assert_eq!(next_on(&late, blocked, evening), "今晚23:31再试");
    }

    #[test]
    fn an_invalid_day_is_rejected() {
        let (catalog, schedule) = (catalog(), schedule());
        let renderer = CardRenderer::new(&catalog, &schedule);
        for board in [json!({"service_day": "tomorrow"}), json!({})] {
            let source = board.as_object().unwrap();
            let checklist = renderer.checklist(source);
            let found = renderer.agenda(source, &checklist);
            assert!(matches!(found, Err(ScheduleError::Day(_))));
        }
    }
}
