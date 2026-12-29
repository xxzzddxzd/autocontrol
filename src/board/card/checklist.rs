//! Groups a snapshot's rows into the checklist the card shows.

use std::collections::{BTreeMap, BTreeSet};

use jiff::SignedDuration;
use jiff::civil::DateTime;
use serde_json::Value;

use super::CardRenderer;
use super::elements::{Row, list, text};
use crate::board::catalog::{Section, Status, TaskKind, TaskSpec};

pub const DAY: SignedDuration = SignedDuration::from_secs(24 * 60 * 60);
pub const WINDOW_ENDED: &str = "window_ended";

/// One reported task.
#[derive(Clone, Copy)]
pub struct Entry<'a> {
    pub spec: &'a TaskSpec,
    pub row: &'a Row,
    pub status: Status,
}

/// A primary checklist row with the sub-steps reported under it.
pub struct Item<'a> {
    pub entry: Entry<'a>,
    pub children: Vec<Entry<'a>>,
    pub issues: Vec<Entry<'a>>,
    pub active: Option<Entry<'a>>,
    /// Done for today; the target continues next service day.
    pub settled: bool,
    /// Done only when every slot of the day ran.
    pub slotted: bool,
    /// The day's slot windows that ran successfully.
    pub slot_done: BTreeSet<usize>,
}

impl<'a> Item<'a> {
    pub fn new(entry: Entry<'a>) -> Self {
        Self {
            entry,
            children: Vec::new(),
            issues: Vec::new(),
            active: None,
            settled: false,
            slotted: false,
            slot_done: BTreeSet::new(),
        }
    }

    pub fn done(&self) -> bool {
        self.settled || (!self.slotted && self.entry.status == Status::Complete)
    }

    pub fn running(&self) -> bool {
        self.entry.status == Status::Running || self.active.is_some()
    }

    /// Not done, and nothing more will happen today: a missed window, or no flow.
    pub fn off_today(&self) -> bool {
        !self.done()
            && (self.entry.status == Status::Unsupported
                || text(self.entry.row, "reason") == Some(WINDOW_ENDED))
    }
}

pub struct Group<'a> {
    pub section: &'a Section,
    pub items: Vec<Item<'a>>,
}

pub struct Checklist<'a> {
    /// In catalog order, empty sections dropped.
    pub groups: Vec<Group<'a>>,
    /// Sub-steps whose parent is not on the board.
    pub orphans: Vec<Entry<'a>>,
}

impl<'a> Checklist<'a> {
    pub fn items(&self) -> impl Iterator<Item = &Item<'a>> {
        self.groups.iter().flat_map(|group| &group.items)
    }
}

impl<'a> CardRenderer<'a> {
    /// The phases that run at their own times.
    pub(super) fn slot_phases(self) -> impl DoubleEndedIterator<Item = &'a str> {
        let slots = &self.schedule.spec().slots;
        slots.iter().map(|(phase, _)| phase.as_str())
    }

    /// The recurring phase listed as `section`.
    pub(super) fn section_phase(self, section: &str) -> Option<&'a str> {
        self.slot_phases()
            .rev()
            .find(|phase| self.catalog.phase_section(phase) == section)
    }

    /// The recurring phase a goal or job is listed under.
    pub(super) fn slot_phase(self, spec: &TaskSpec) -> Option<&'a str> {
        if spec.kind == TaskKind::Step {
            return None;
        }
        self.section_phase(&spec.section)
    }

    /// A request that was sent without a returned result.
    pub(super) fn asks_check(self, row: &Row) -> bool {
        text(row, "reason").is_some_and(|code| self.catalog.request_problems.contains(code))
    }

    /// A real failure, or a request that was sent without a returned result.
    pub(super) fn is_problem(self, entry: &Entry<'_>) -> bool {
        entry.status == Status::Failed || self.asks_check(entry.row)
    }

    /// A saved time on the wall clock of the schedule's zone.
    pub(super) fn wall(self, value: Option<&Value>) -> Option<DateTime> {
        let stamp = self.schedule.local_iso(value?.as_str()?)?;
        Some(stamp.datetime())
    }

    /// Group observations below their task; missing sub-step data is not promoted.
    pub fn checklist(self, snapshot: &'a Row) -> Checklist<'a> {
        let catalog = self.catalog;
        let day_end = text(snapshot, "service_day")
            .and_then(|day| self.schedule.day_start(day).ok())
            .map(|start| start.datetime().saturating_add(DAY));

        // Keyed by the task's position on the board, so everything below is in business order.
        let mut rows: BTreeMap<usize, Entry<'a>> = BTreeMap::new();
        for row in list(snapshot, "tasks").iter().filter_map(Value::as_object) {
            let Some(order) = text(row, "task_id").and_then(|key| catalog.order(key)) else {
                continue;
            };
            let Some(status) = text(row, "status").and_then(Status::parse) else {
                continue;
            };
            if status != Status::Closed && text(row, "availability") != Some("closed") {
                let spec = &catalog.tasks()[order];
                rows.insert(order, Entry { spec, row, status });
            }
        }

        let with_jobs: BTreeSet<&str> = rows
            .values()
            .filter(|entry| entry.spec.kind == TaskKind::Job)
            .map(|entry| entry.spec.section.as_str())
            .collect();
        let replaced: BTreeSet<&str> = catalog
            .sections
            .iter()
            .filter(|section| with_jobs.contains(section.key.as_str()))
            .filter_map(|section| section.aggregate.as_deref())
            .collect();
        let mut primary: BTreeMap<usize, Item<'a>> = rows
            .iter()
            .filter(|(_, entry)| {
                entry.spec.kind != TaskKind::Step && !replaced.contains(entry.spec.key.as_str())
            })
            .map(|(order, entry)| (*order, Item::new(*entry)))
            .collect();

        let mut orphans = Vec::new();
        for (order, entry) in rows {
            if entry.spec.kind != TaskKind::Step {
                continue;
            }
            let parent = text(entry.row, "parent_task")
                .and_then(|key| catalog.order(key))
                .filter(|&order| catalog.tasks()[order].kind != TaskKind::Step)
                .or_else(|| catalog.order(entry.spec.parent.as_deref()?));
            if let Some(item) = parent.and_then(|order| primary.get_mut(&order)) {
                item.children.push(entry);
            } else if entry.status == Status::Running || self.is_problem(&entry) {
                // An active or failed sub-step without a visible parent is real work; ordinary
                // missing observations go to the details.
                primary.insert(order, Item::new(entry));
            } else if entry.status != Status::Complete {
                orphans.push(entry);
            }
        }

        let mut groups: Vec<Group<'a>> = catalog
            .sections
            .iter()
            .map(|section| Group {
                section,
                items: Vec::new(),
            })
            .collect();
        for mut item in primary.into_values() {
            self.settle(&mut item, snapshot, day_end);
            let section = &item.entry.spec.section;
            if let Some(group) = groups
                .iter_mut()
                .find(|group| group.section.key == *section)
            {
                group.items.push(item);
            }
        }
        groups.retain(|group| !group.items.is_empty());
        Checklist { groups, orphans }
    }

    /// Work out what an item's sub-steps and the day's runs say about it.
    fn settle(self, item: &mut Item<'a>, snapshot: &Row, day_end: Option<DateTime>) {
        let Entry { spec, row, status } = item.entry;
        let children = item.children.iter().copied();
        item.issues = children
            .clone()
            .filter(|child| self.is_problem(child))
            .collect();
        item.active = children
            .into_iter()
            .find(|child| child.status == Status::Running);

        let day_done =
            text(row, "reason").is_some_and(|code| self.catalog.day_done_reasons.contains(code));
        // Nothing more can happen before the game's day turns over.
        let next_day = day_end
            .zip(self.wall(row.get("next_run_at")))
            .is_some_and(|(end, later)| later >= end);
        item.settled = matches!(
            status,
            Status::Incomplete | Status::Waiting | Status::Blocked
        ) && item.active.is_none()
            && (day_done || next_day);

        let Some(phase) = self.slot_phase(spec) else {
            return;
        };
        let schedule = self.schedule.spec();
        let target = schedule
            .slots
            .iter()
            .find(|(key, _)| key == phase)
            .map_or(0, |(_, times)| times.len());
        item.slot_done = indexes(snapshot, "slot_runs", phase, target);
        if schedule.wake_phases.iter().any(|key| key == phase) {
            // It says itself when its tasks are done; its runs head the section.
            return;
        }
        // A slot-only phase is done for today once every slot ran.
        item.slotted = true;
        item.settled =
            item.slot_done.len() >= target && status != Status::Failed && !item.running();
    }
}

/// The slot windows a snapshot saved for a phase.
pub fn indexes(source: &Row, field: &str, phase: &str, count: usize) -> BTreeSet<usize> {
    source
        .get(field)
        .and_then(|saved| saved.get(phase))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|index| usize::try_from(index.as_u64()?).ok())
        .filter(|index| *index < count)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::fixtures::{catalog, schedule, snapshot};
    use super::*;

    /// `(task, done, off today)` of each item in display order, then the orphans.
    fn shown(board: &Value) -> (Vec<(String, bool, bool)>, Vec<String>) {
        let (catalog, schedule) = (catalog(), schedule());
        let renderer = CardRenderer::new(&catalog, &schedule);
        let checklist = renderer.checklist(board.as_object().unwrap());
        let items = checklist
            .items()
            .map(|item| (item.entry.spec.key.clone(), item.done(), item.off_today()))
            .collect();
        let orphans = checklist.orphans.iter();
        (items, orphans.map(|entry| entry.spec.key.clone()).collect())
    }

    fn item(key: &str, done: bool, off: bool) -> (String, bool, bool) {
        (key.to_owned(), done, off)
    }

    #[test]
    fn items_keep_board_order_and_closed_ones_are_left_out() {
        let board = snapshot(
            json!([
                {"task_id": "ring", "status": "unsupported"},
                {"task_id": "guild", "status": "incomplete", "reason": "window_ended"},
                {"task_id": "arena", "status": "complete"},
                {"task_id": "pets", "status": "complete", "availability": "closed"},
                {"task_id": "ghost", "status": "complete"},
            ]),
            json!({}),
        );
        let expected = [
            item("arena", true, false),
            item("guild", false, true),
            item("ring", false, true),
        ];
        assert_eq!(shown(&board), (expected.to_vec(), Vec::new()));
    }

    #[test]
    fn sub_steps_go_under_their_parent_or_stand_alone_when_they_matter() {
        let step = |status: &str| json!({"task_id": "envelope", "status": status});
        let (catalog, schedule) = (catalog(), schedule());
        let renderer = CardRenderer::new(&catalog, &schedule);
        let board = snapshot(
            json!([{"task_id": "arena", "status": "complete"}, step("failed")]),
            json!({}),
        );
        let checklist = renderer.checklist(board.as_object().unwrap());
        let parent = checklist.items().next().unwrap();
        assert!(parent.done() && parent.issues.len() == 1 && parent.active.is_none());

        let alone = |status: &str| shown(&snapshot(json!([step(status)]), json!({})));
        assert_eq!(
            alone("running"),
            (vec![item("envelope", false, false)], Vec::new())
        );
        assert_eq!(
            alone("result_unavailable"),
            (Vec::new(), vec!["envelope".to_owned()])
        );
        assert_eq!(alone("complete"), (Vec::new(), Vec::new()));
    }

    #[test]
    fn work_that_cannot_continue_today_is_settled() {
        for (fields, done) in [
            (json!({"status": "waiting", "reason": "quota_cap"}), true),
            (json!({"status": "failed", "reason": "quota_cap"}), false),
            (json!({"status": "running", "reason": "quota_cap"}), false),
            // The game's day turns over at 05:00.
            (
                json!({"status": "waiting", "next_run_at": "2026-11-18T05:00:00+08:00"}),
                true,
            ),
            (
                json!({"status": "waiting", "next_run_at": "2026-11-18T04:59:00+08:00"}),
                false,
            ),
        ] {
            let mut row = fields.clone();
            row["task_id"] = json!("guild");
            let (items, _) = shown(&snapshot(json!([row]), json!({})));
            assert_eq!(items, [item("guild", done, false)], "{fields}");
        }
    }

    #[test]
    fn a_slotted_task_is_done_only_when_every_slot_ran() {
        for (status, runs, done) in [
            ("complete", json!([0, 1]), false),
            ("complete", json!([0, 1, 7, "2"]), false),
            ("waiting", json!([0, 1, 2]), true),
            ("failed", json!([0, 1, 2]), false),
        ] {
            let board = snapshot(
                json!([{"task_id": "cardbook", "status": status}]),
                json!({"slot_runs": {"cardbook": runs}}),
            );
            assert_eq!(shown(&board).0, [item("cardbook", done, false)]);
        }
    }

    #[test]
    fn jobs_replace_the_aggregate_of_their_section() {
        let aggregate = json!({"task_id": "activities", "status": "incomplete"});
        let board = snapshot(json!([aggregate]), json!({}));
        assert_eq!(shown(&board).0, [item("activities", false, false)]);
        let board = snapshot(
            json!([aggregate, {"task_id": "bear", "status": "complete"}]),
            json!({}),
        );
        assert_eq!(shown(&board).0, [item("bear", true, false)]);
    }
}
