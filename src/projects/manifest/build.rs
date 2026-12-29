//! The checklist catalog and the schedule a checked manifest describes.

use std::collections::{BTreeMap, BTreeSet};

use jiff::tz::TimeZone;
use serde_json::Value;

use super::Manifest;
use super::validate::{Object, given};
use crate::board::catalog::{
    Catalog, CatalogConfig, CatalogError, Demand, Endpoint, Section, Status, TaskKind, TaskSpec,
};
use crate::protocol::{
    DAY_DONE_REASONS, FAILURE_STAGES, REQUEST_PROBLEMS, STANDARD_REASONS, STANDARD_SHORT_REASONS,
    STANDARD_UNITS,
};
use crate::schedule::{Idle, Schedule, ScheduleError, ScheduleSpec};

/// How the board shows the state a phase ended in.
const PHASE_STATES: &[(Status, &[&str])] = &[
    (Status::Complete, &["complete", "skipped"]),
    (Status::Incomplete, &["partial"]),
    (Status::Waiting, &["waiting"]),
    (Status::Failed, &["failed"]),
    (Status::ResultUnavailable, &["timeout", "unverified"]),
    (Status::NotStarted, &["busy"]),
];

impl Manifest {
    /// The read-only discovery phase.
    pub fn observe_phase(&self) -> &str {
        text(&self.data, "observe_phase").unwrap_or("status")
    }

    /// One full round, in execution order.
    pub fn phases(&self) -> Vec<String> {
        strings(self.data.get("phases"))
    }

    /// Fails on what the checks leave open: a section's aggregate or a step's own section that
    /// does not exist.
    pub fn catalog(&self) -> Result<Catalog, CatalogError> {
        let data = &self.data;
        let sections: Vec<Section> = objects(data, "sections")
            .map(|item| Section {
                key: text(item, "key").unwrap_or_default().to_owned(),
                title: text(item, "title").unwrap_or_default().to_owned(),
                aggregate: name(item, "aggregate"),
            })
            .collect();
        let tasks: Vec<TaskSpec> = objects(data, "tasks").map(task).collect();
        // Per-round work: done once this round's own execution reports it complete.
        let round_tasks = tasks
            .iter()
            .filter(|task| task.demand == Some(Demand::Round))
            .map(|task| (task.key.clone(), BTreeSet::new()))
            .collect();
        // A failure stage's text cannot be replaced.
        let mut reasons = table(STANDARD_REASONS);
        reasons.extend(texts(data.get("reasons")));
        reasons.extend(table(FAILURE_STAGES));
        let mut short_reasons = table(STANDARD_SHORT_REASONS);
        short_reasons.extend(texts(data.get("short_reasons")));

        Catalog::new(CatalogConfig {
            project: text(data, "name").unwrap_or_default().to_owned(),
            display_name: text(data, "display_name").unwrap_or_default().to_owned(),
            phases: self.phase_titles(&sections),
            sections,
            tasks,
            status_groups: PHASE_STATES
                .iter()
                .map(|(state, words)| (*state, owned(words)))
                .collect(),
            reasons,
            short_reasons,
            request_problems: owned(REQUEST_PROBLEMS),
            count_keys: strings(data.get("count_keys")).into_iter().collect(),
            units: owned::<Vec<_>>(STANDARD_UNITS)
                .into_iter()
                .chain(strings(data.get("units")))
                .collect(),
            plan_kinds: TaskKind::ALL.iter().copied().collect(),
            day_done_reasons: owned(DAY_DONE_REASONS),
            round_tasks,
            ..CatalogConfig::default()
        })
    }

    /// The discovery phase, then the round's phases, each with its title.
    fn phase_titles(&self, sections: &[Section]) -> Vec<(String, String)> {
        let titles = texts(self.data.get("phase_titles"));
        let observe = self.observe_phase();
        let title = titles.get(observe).map_or("计划读取", String::as_str);
        let mut phases = vec![(observe.to_owned(), title.to_owned())];
        for phase in self.phases() {
            let title = titles
                .get(&phase)
                .or_else(|| {
                    sections
                        .iter()
                        .find(|section| section.key == phase)
                        .map(|section| &section.title)
                })
                .unwrap_or(&phase)
                .clone();
            phases.push((phase, title));
        }
        phases
    }

    pub fn schedule(&self) -> Result<Schedule, ScheduleError> {
        let empty = Object::new();
        let config = self
            .data
            .get("schedule")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let tz_name = text(config, "timezone").unwrap_or("Asia/Shanghai");
        let mut own: Vec<(&String, &Object)> = config
            .get("phases")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(phase, item)| Some((phase, item.as_object()?)))
            .collect();
        own.sort_by_key(|(phase, _)| {
            self.slot_order
                .iter()
                .position(|listed| listed == *phase)
                .unwrap_or(usize::MAX)
        });
        Schedule::new(ScheduleSpec {
            times: strings(config.get("times")),
            reset: text(config, "reset").unwrap_or("05:00").to_owned(),
            tz: TimeZone::get(tz_name).map_err(|_| ScheduleError::Invalid("unknown time zone"))?,
            tz_name: tz_name.to_owned(),
            slots: own
                .iter()
                .map(|(phase, item)| ((*phase).clone(), strings(item.get("times"))))
                .collect(),
            slot_until: own
                .iter()
                .filter_map(|(phase, item)| {
                    Some(((*phase).clone(), strings(Some(given(item, "until")?))))
                })
                .collect(),
            wake_phases: own
                .iter()
                .filter(|(_, item)| flag(item, "wake", true))
                .map(|(phase, _)| (*phase).clone())
                .collect(),
            idle: own
                .iter()
                .filter_map(|(phase, item)| {
                    let idle = item.get("idle")?.as_object()?;
                    Some(Idle {
                        phase: (*phase).clone(),
                        reason: text(idle, "reason")?.to_owned(),
                        times: strings(idle.get("times")),
                    })
                })
                .collect(),
            ..ScheduleSpec::default()
        })
    }
}

fn task(item: &Object) -> TaskSpec {
    let kind = text(item, "kind")
        .and_then(TaskKind::parse)
        .unwrap_or(TaskKind::Goal);
    let words = |key: &str| text(item, key).map(str::to_owned);
    TaskSpec {
        section: name(item, "section").unwrap_or_default(),
        kind,
        parent: name(item, "parent"),
        seed: flag(item, "seed", kind != TaskKind::Step),
        demand: text(item, "demand").and_then(Demand::parse),
        endpoint: text(item, "endpoint").and_then(Endpoint::parse),
        discovery: flag(item, "discovery", false),
        done_text: words("done_text"),
        progress_text: words("progress_text"),
        phase: words("phase"),
        ..TaskSpec::new(
            text(item, "id").unwrap_or_default(),
            text(item, "title").unwrap_or_default(),
        )
    }
}

fn text<'a>(item: &'a Object, key: &str) -> Option<&'a str> {
    item.get(key).and_then(Value::as_str)
}

/// A name the checks do not cover. One that is not text is kept as its JSON, which matches no
/// key, so the catalog refuses it.
fn name(item: &Object, key: &str) -> Option<String> {
    given(item, key).map(|value| {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
    })
}

fn flag(item: &Object, key: &str, default: bool) -> bool {
    item.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn texts(value: Option<&Value>) -> BTreeMap<String, String> {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, text)| Some((key.clone(), text.as_str()?.to_owned())))
        .collect()
}

fn objects<'a>(data: &'a Object, key: &str) -> impl Iterator<Item = &'a Object> {
    data.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn owned<C: FromIterator<String>>(words: &[&str]) -> C {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn table(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, text)| ((*key).to_owned(), (*text).to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::projects::manifest::demo;

    fn manifest(data: &Value) -> Manifest {
        Manifest::parse(data.to_string().as_bytes()).unwrap()
    }

    fn with_own_times(own: Value) -> Schedule {
        let mut data = demo();
        data["schedule"]["phases"] = own;
        manifest(&data).schedule().unwrap()
    }

    fn times(texts: &[&str]) -> Vec<String> {
        owned(texts)
    }

    #[test]
    fn the_catalog_comes_from_the_manifest() {
        let demo = manifest(&demo());
        assert_eq!(demo.phases(), ["daily", "shop"]);
        let catalog = demo.catalog().unwrap();
        assert_eq!(catalog.project, "demo");
        let sections: Vec<&str> = catalog.sections.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(sections, ["daily", "shop"]);
        let phases: Vec<(&str, &str)> = catalog
            .phases
            .iter()
            .map(|(phase, title)| (phase.as_str(), title.as_str()))
            .collect();
        assert_eq!(
            phases,
            [("status", "计划读取"), ("daily", "日常"), ("shop", "商店")]
        );
        // A step is listed in its parent's section and is not part of the fixed plan.
        let step = catalog.task("mail_read").unwrap();
        assert_eq!((step.section.as_str(), step.seed), ("daily", false));
        let event = catalog.task("limited_event").unwrap();
        assert_eq!(
            (event.demand, event.endpoint, event.seed),
            (Some(Demand::Window), Some(Endpoint::Once), true)
        );
        assert!(catalog.task("open_activities").unwrap().discovery);
        assert!(!catalog.task("signin").unwrap().discovery);
        assert_eq!(catalog.short_reasons["pack_sold_out"], "已售罄");
        assert!(catalog.round_tasks.is_empty());
        assert_eq!(catalog.normalize(Some("skipped"), None), Status::Complete);
        assert_eq!(
            catalog.normalize(Some("unverified"), None),
            Status::ResultUnavailable
        );
    }

    #[test]
    fn per_round_work_and_running_phases_are_kept() {
        let mut data = demo();
        data["tasks"][0]["phase"] = json!("shop");
        data["tasks"].as_array_mut().unwrap().push(
            json!({"id": "income", "title": "城镇收益", "section": "daily", "demand": "round"}),
        );
        data["phase_titles"] = json!({"shop": "小店", "status": "读取"});
        let catalog = manifest(&data).catalog().unwrap();
        assert_eq!(
            catalog.round_tasks,
            BTreeMap::from([("income".to_owned(), BTreeSet::new())])
        );
        assert_eq!(catalog.run_section("signin"), Some("shop"));
        assert_eq!(catalog.run_section("mail"), Some("daily"));
        let titles: Vec<&str> = catalog.phases.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(titles, ["读取", "日常", "小店"]);
    }

    #[test]
    fn names_the_checks_leave_open_are_refused_by_the_catalog() {
        for aggregate in [json!("ghost"), json!(5)] {
            let mut data = demo();
            data["sections"][0]["aggregate"] = aggregate;
            assert!(matches!(
                manifest(&data).catalog(),
                Err(CatalogError::UnknownAggregate(_))
            ));
        }
    }

    #[test]
    fn the_schedule_comes_from_the_manifest() {
        let schedule = manifest(&demo()).schedule().unwrap();
        let spec = schedule.spec();
        assert_eq!(spec.tz_name, "Asia/Shanghai");
        assert_eq!(spec.reset, "05:00");
        assert_eq!(spec.times, ["06:00", "12:00", "20:00"]);
        assert!(spec.slots.is_empty() && spec.wake_phases.is_empty());
    }

    #[test]
    fn slotted_phases_keep_the_files_order() {
        let mut data = demo();
        data["phases"] = json!(["arena", "daily", "shop"]);
        let own = r#""phases":{"shop":{"times":["07:00"]},"arena":{"times":["08:00"]}}"#;
        let reset = r#""reset":"05:00""#;
        let raw = data.to_string().replace(reset, &format!("{reset},{own}"));
        let schedule = Manifest::parse(raw.as_bytes()).unwrap().schedule().unwrap();
        let slots: Vec<&str> = schedule
            .spec()
            .slots
            .iter()
            .map(|(phase, _)| phase.as_str())
            .collect();
        assert_eq!(slots, ["shop", "arena"]);
        assert_eq!(schedule.spec().wake_phases, ["shop", "arena"]);
    }

    #[test]
    fn own_times_become_slots() {
        let schedule = with_own_times(json!({"shop": {
            "times": ["07:00", "15:00"],
            "until": ["07:20", "15:20"],
            "idle": {"reason": "insufficient_materials", "times": ["06:00"]},
        }}));
        let spec = schedule.spec();
        assert_eq!(
            spec.slots,
            [("shop".to_owned(), times(&["07:00", "15:00"]))]
        );
        assert_eq!(
            spec.slot_until,
            [("shop".to_owned(), times(&["07:20", "15:20"]))]
        );
        assert_eq!(spec.wake_phases, ["shop"]);
        assert_eq!(
            spec.idle,
            [Idle {
                phase: "shop".to_owned(),
                reason: "insufficient_materials".to_owned(),
                times: times(&["06:00"]),
            }]
        );

        let quiet = with_own_times(json!({"shop": {"times": ["07:00"], "wake": false}}));
        assert!(quiet.spec().wake_phases.is_empty());
    }
}
