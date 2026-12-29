//! Service-day calendar and wake times: the single time source of the console.
//! Port of `autocontrol/schedule.py`.
//!
//! Python adds a `timedelta` to an aware datetime on the wall clock, and compares two
//! datetimes of one zone by wall clock. The arithmetic here does the same: it runs on civil
//! times, and only the result is tied to the zone.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use jiff::civil::{Date, DateTime};
use jiff::tz::{self, TimeZone};
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde_json::Value;

/// Wakes this close are the same wake.
pub const SAME_TIME: SignedDuration = SignedDuration::from_secs(120);
/// Server times this close to the day reset never wake.
pub const QUIET: SignedDuration = SignedDuration::from_secs(600);

const DAY_MINUTES: i64 = 24 * 60;
/// Longest time text worth parsing.
const MAX_TIME_TEXT: usize = 40;

/// The default zone: a fixed +08:00, named `Asia/Shanghai`.
pub fn beijing() -> TimeZone {
    TimeZone::fixed(tz::offset(8))
}

/// Why a schedule could not be built or asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleError {
    /// The schedule breaks one of its rules.
    Invalid(&'static str),
    /// Not an `HH:MM` clock time.
    Clock(String),
    /// Not a `YYYY-MM-DD` service day.
    Day(String),
    /// The moment is outside the calendar.
    Time,
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => f.write_str(reason),
            Self::Clock(text) => write!(f, "invalid clock time: {text:?}"),
            Self::Day(text) => write!(f, "invalid service day: {text:?}"),
            Self::Time => f.write_str("invalid board time"),
        }
    }
}

impl std::error::Error for ScheduleError {}

/// The times a slotted phase keeps while a task of its section reports blocked with `reason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idle {
    pub phase: String,
    pub reason: String,
    pub times: Vec<String>,
}

/// What a schedule is built from. [`Schedule::new`] checks it.
#[derive(Debug, Clone)]
pub struct ScheduleSpec {
    pub times: Vec<String>,
    pub reset: String,
    pub tz: TimeZone,
    pub tz_name: String,
    /// Phases that run at their own times, each with its list.
    pub slots: Vec<(String, Vec<String>)>,
    /// One deadline per slot time, in the order the phase lists its times.
    pub slot_until: Vec<(String, Vec<String>)>,
    /// Phases a server-reported time wakes (`None`: every phase without slots).
    pub dynamic_phases: Option<Vec<String>>,
    /// Slotted phases that also run at the server times they report themselves.
    pub wake_phases: Vec<String>,
    pub idle: Vec<Idle>,
}

impl Default for ScheduleSpec {
    fn default() -> Self {
        Self {
            times: Vec::new(),
            reset: "05:00".to_string(),
            tz: beijing(),
            tz_name: "Asia/Shanghai".to_string(),
            slots: Vec::new(),
            slot_until: Vec::new(),
            dynamic_phases: None,
            wake_phases: Vec::new(),
            idle: Vec::new(),
        }
    }
}

/// One slot of a phase, in minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    /// From the day reset to the slot.
    after_reset: i64,
    /// From the slot to its deadline (`None`: caught up until the next slot).
    open_for: Option<i64>,
}

/// A checked schedule.
#[derive(Debug, Clone)]
pub struct Schedule {
    spec: ScheduleSpec,
    /// The fixed wakes, in minutes after midnight.
    times: Vec<i64>,
    /// The day reset, in minutes after midnight.
    reset: i64,
    /// Each slotted phase's slots, in the order they fall within a service day.
    slots: BTreeMap<String, Vec<Slot>>,
}

/// `HH:MM` as minutes after midnight.
pub(crate) fn clock(text: &str) -> Result<i64, ScheduleError> {
    let invalid = || ScheduleError::Clock(text.to_string());
    let (hour, minute) = text.split_once(':').ok_or_else(invalid)?;
    let hour: i64 = hour.trim().parse().map_err(|_| invalid())?;
    let minute: i64 = minute.trim().parse().map_err(|_| invalid())?;
    if (0..24).contains(&hour) && (0..60).contains(&minute) {
        Ok(hour * 60 + minute)
    } else {
        Err(invalid())
    }
}

fn distinct(texts: &[String]) -> bool {
    texts.iter().collect::<BTreeSet<_>>().len() == texts.len()
}

fn parse_day(text: &str) -> Result<Date, ScheduleError> {
    text.parse::<Date>()
        .ok()
        .filter(|day| day.to_string() == text)
        .ok_or_else(|| ScheduleError::Day(text.to_string()))
}

/// `wall` moved by `minutes` on the wall clock.
fn later(wall: DateTime, minutes: i64) -> DateTime {
    wall.saturating_add(SignedDuration::from_secs(minutes * 60))
}

/// The clock time `minutes` after midnight, `days` after the date of `wall`.
fn on_date(wall: DateTime, days: i64, minutes: i64) -> DateTime {
    later(wall.date().at(0, 0, 0, 0), days * DAY_MINUTES + minutes)
}

/// How far apart two wall times are.
fn apart(one: DateTime, other: DateTime) -> SignedDuration {
    one.duration_since(other).abs()
}

/// Whether `wall` is less than `limit` from the clock time `minutes` after midnight, on
/// either side of midnight.
fn near_clock(wall: DateTime, minutes: i64, limit: SignedDuration) -> bool {
    [-1, 0, 1]
        .into_iter()
        .any(|days| apart(wall, on_date(wall, days, minutes)) < limit)
}

impl Schedule {
    pub fn new(spec: ScheduleSpec) -> Result<Self, ScheduleError> {
        use ScheduleError::Invalid;

        if spec.times.is_empty() {
            return Err(Invalid("a schedule needs at least one wake time"));
        }
        let times = spec
            .times
            .iter()
            .map(|text| clock(text))
            .collect::<Result<Vec<_>, _>>()?;
        let reset = clock(&spec.reset)?;

        let mut slots: BTreeMap<String, Vec<Slot>> = BTreeMap::new();
        for (phase, texts) in &spec.slots {
            if texts.is_empty() || !distinct(texts) {
                return Err(Invalid("slots must be distinct clock times"));
            }
            let mut listed = Vec::with_capacity(texts.len());
            for text in texts {
                listed.push(Slot {
                    after_reset: (clock(text)? - reset).rem_euclid(DAY_MINUTES),
                    open_for: None,
                });
            }
            if slots.insert(phase.clone(), listed).is_some() {
                return Err(Invalid("a phase has one slot list"));
            }
        }
        if spec
            .wake_phases
            .iter()
            .any(|phase| !slots.contains_key(phase))
        {
            return Err(Invalid("wake_phases must be slotted phases"));
        }

        for (phase, deadlines) in &spec.slot_until {
            let Some(listed) = slots
                .get_mut(phase)
                .filter(|listed| listed.len() == deadlines.len())
            else {
                return Err(Invalid("until needs one deadline per slot time"));
            };
            for (slot, deadline) in listed.iter_mut().zip(deadlines) {
                let open_for =
                    (clock(deadline)? - reset - slot.after_reset).rem_euclid(DAY_MINUTES);
                if open_for == 0 {
                    return Err(Invalid("a slot deadline must differ from its slot time"));
                }
                slot.open_for = Some(open_for);
            }
        }

        let mut idle = BTreeSet::new();
        for item in &spec.idle {
            if !slots.contains_key(&item.phase) || !idle.insert(item.phase.as_str()) {
                return Err(Invalid("idle times belong to one slotted phase each"));
            }
            if item.reason.is_empty() || item.times.is_empty() || !distinct(&item.times) {
                return Err(Invalid("idle needs a reason and distinct clock times"));
            }
            for text in &item.times {
                clock(text)?;
            }
        }

        for listed in slots.values_mut() {
            listed.sort_by_key(|slot| slot.after_reset);
        }
        Ok(Self {
            spec,
            times,
            reset,
            slots,
        })
    }

    /// What the schedule was built from.
    pub fn spec(&self) -> &ScheduleSpec {
        &self.spec
    }

    /// `{phase: reason}` of the slotted phases that have idle times.
    pub fn idle_reasons(&self) -> BTreeMap<String, String> {
        self.spec
            .idle
            .iter()
            .map(|item| (item.phase.clone(), item.reason.clone()))
            .collect()
    }

    /// This schedule with `phases` on their idle times (no deadlines meanwhile).
    pub fn with_idle(&self, phases: &BTreeSet<String>) -> Self {
        let times: BTreeMap<&str, &Vec<String>> = self
            .spec
            .idle
            .iter()
            .filter(|item| phases.contains(&item.phase))
            .map(|item| (item.phase.as_str(), &item.times))
            .collect();
        if times.is_empty() {
            return self.clone();
        }
        let mut spec = self.spec.clone();
        for (phase, texts) in &mut spec.slots {
            if let Some(idle) = times.get(phase.as_str()) {
                texts.clone_from(idle);
            }
        }
        spec.slot_until
            .retain(|(phase, _)| !times.contains_key(phase.as_str()));
        Self::new(spec).expect("idle times were checked with the schedule")
    }

    pub fn now(&self) -> ZonedDateTime {
        Timestamp::now().to_zoned_datetime(self.spec.tz.clone())
    }

    /// `when` in the schedule's zone.
    pub fn local(&self, when: &ZonedDateTime) -> ZonedDateTime {
        when.with_time_zone(self.spec.tz.clone())
    }

    /// A reported time (epoch seconds or ISO text with an offset) in the schedule's zone.
    pub fn local_value(&self, value: &Value) -> Option<ZonedDateTime> {
        match value {
            Value::Number(number) => self.local_epoch(number.as_f64()?),
            Value::String(text) => self.local_iso(text),
            _ => None,
        }
    }

    /// Epoch seconds in the schedule's zone, rounded to microseconds as Python does.
    pub fn local_epoch(&self, seconds: f64) -> Option<ZonedDateTime> {
        // The calendar ends near 2.5e11; the bound keeps the microseconds within an i64.
        if !seconds.is_finite() || seconds.abs() > 1e12 {
            return None;
        }
        let whole = seconds.trunc() as i64 * 1_000_000;
        let part = (seconds.fract() * 1e6).round_ties_even() as i64;
        self.in_calendar(Timestamp::from_microsecond(whole + part).ok()?)
    }

    /// ISO text in the schedule's zone. Text without an offset names no moment.
    pub fn local_iso(&self, text: &str) -> Option<ZonedDateTime> {
        // Python knows no `[Zone/Name]` suffix.
        if text.chars().count() > MAX_TIME_TEXT || text.contains('[') {
            return None;
        }
        self.in_calendar(text.parse().ok()?)
    }

    /// Python's calendar starts at year 1.
    fn in_calendar(&self, stamp: Timestamp) -> Option<ZonedDateTime> {
        let local = stamp.to_zoned_datetime(self.spec.tz.clone());
        (local.year() >= 1).then_some(local)
    }

    fn wall(&self, when: &ZonedDateTime) -> DateTime {
        self.local(when).datetime()
    }

    fn zoned(&self, wall: DateTime) -> Result<ZonedDateTime, ScheduleError> {
        wall.to_zoned_datetime(self.spec.tz.clone())
            .map_err(|_| ScheduleError::Time)
    }

    /// Minutes between the date a service day starts on and the date that names it: a day that
    /// starts in the afternoon or later mostly falls on the next date.
    fn name_shift(&self) -> i64 {
        if self.reset >= 12 * 60 {
            DAY_MINUTES
        } else {
            0
        }
    }

    fn service_date(&self, wall: DateTime) -> Date {
        later(wall, self.name_shift() - self.reset).date()
    }

    fn start_wall(&self, day: Date) -> DateTime {
        later(day.at(0, 0, 0, 0), self.reset - self.name_shift())
    }

    fn slots_of(&self, phase: &str) -> &[Slot] {
        self.slots.get(phase).map_or(&[], Vec::as_slice)
    }

    /// The server day, named by the date it mostly falls on.
    ///
    /// A 05:00 reset names 11-17 05:00 → 11-18 05:00 "11-17"; a 23:00 reset names
    /// 11-17 23:00 → 11-18 23:00 "11-18".
    pub fn service_day(&self, when: &ZonedDateTime) -> String {
        self.service_date(self.wall(when)).to_string()
    }

    /// The reset moment that begins the given service day.
    pub fn day_start(&self, day: &str) -> Result<ZonedDateTime, ScheduleError> {
        self.zoned(self.start_wall(parse_day(day)?))
    }

    /// A moment that is certainly inside the given service day.
    pub fn day_anchor(&self, day: &str) -> Result<ZonedDateTime, ScheduleError> {
        self.zoned(later(self.start_wall(parse_day(day)?), 60))
    }

    /// The clock time `text` within the given service day.
    pub fn on_day(&self, day: &str, text: &str) -> Result<ZonedDateTime, ScheduleError> {
        let after_reset = (clock(text)? - self.reset).rem_euclid(DAY_MINUTES);
        self.zoned(later(self.start_wall(parse_day(day)?), after_reset))
    }

    /// The phase's slots within one service day, in order.
    pub fn slot_stamps(&self, phase: &str, day: &str) -> Result<Vec<ZonedDateTime>, ScheduleError> {
        let start = self.start_wall(parse_day(day)?);
        self.slots_of(phase)
            .iter()
            .map(|slot| self.zoned(later(start, slot.after_reset)))
            .collect()
    }

    /// Index of the slot window holding `when`; `None` before the first slot.
    pub fn slot_window(&self, phase: &str, when: &ZonedDateTime) -> Option<usize> {
        let current = self.wall(when).saturating_add(SAME_TIME);
        let start = self.start_wall(self.service_date(self.wall(when)));
        self.slots_of(phase)
            .iter()
            .rposition(|slot| current >= later(start, slot.after_reset))
    }

    /// When the `index`-th slot window of the day stops being caught up (`None`: never).
    pub fn slot_deadline(
        &self,
        phase: &str,
        day: &str,
        index: usize,
    ) -> Result<Option<ZonedDateTime>, ScheduleError> {
        let start = self.start_wall(parse_day(day)?);
        let Some(slot) = self.slots_of(phase).get(index) else {
            return Ok(None);
        };
        slot.open_for
            .map(|open_for| self.zoned(later(start, slot.after_reset + open_for)))
            .transpose()
    }

    /// The current slot window still needs a successful run and can still get one. `done`
    /// holds the day's windows that already had theirs.
    pub fn slot_due(&self, phase: &str, when: &ZonedDateTime, done: &BTreeSet<usize>) -> bool {
        let Some(window) = self
            .slot_window(phase, when)
            .filter(|window| !done.contains(window))
        else {
            return false;
        };
        let current = self.wall(when);
        let start = self.start_wall(self.service_date(current));
        let slot = self.slots_of(phase)[window];
        slot.open_for
            .is_none_or(|open_for| current <= later(start, slot.after_reset + open_for))
    }

    /// Whether `when` is one of the phase's slots.
    pub fn is_slot(&self, phase: &str, when: &ZonedDateTime) -> bool {
        let current = self.wall(when);
        let start = self.start_wall(self.service_date(current));
        self.slots_of(phase)
            .iter()
            .any(|slot| apart(current, later(start, slot.after_reset)) < SAME_TIME)
    }

    /// Whether `when` is one of the fixed wakes.
    pub fn is_fixed(&self, when: &ZonedDateTime) -> bool {
        let current = self.wall(when);
        self.times
            .iter()
            .any(|minutes| near_clock(current, *minutes, SAME_TIME))
    }

    /// Close to the day reset: the reset discovery and the first round cover it.
    pub fn quiet(&self, when: &ZonedDateTime) -> bool {
        near_clock(self.wall(when), self.reset, QUIET)
    }

    /// Server-reported wake times, minus those inside the reset's quiet window. Values that
    /// name no moment are left out.
    pub fn dynamic_stamps(&self, reported: &[Value]) -> Vec<ZonedDateTime> {
        reported
            .iter()
            .filter_map(|value| self.local_value(value))
            .filter(|stamp| !self.quiet(stamp))
            .collect()
    }

    /// Whether `when` is one of the server-reported times.
    pub fn is_dynamic(&self, when: &ZonedDateTime, reported: &[Value]) -> bool {
        let current = self.wall(when);
        self.dynamic_stamps(reported)
            .iter()
            .any(|stamp| apart(current, stamp.datetime()) < SAME_TIME)
    }

    /// A fixed time or a server-reported time (not only some phase's slot).
    pub fn is_regular(&self, when: &ZonedDateTime, reported: &[Value]) -> bool {
        self.is_fixed(when) || self.is_dynamic(when, reported)
    }

    /// Next fixed wake or slot, or an earlier future time the server reported.
    pub fn next_check(
        &self,
        now: &ZonedDateTime,
        reported: &[Value],
    ) -> Result<ZonedDateTime, ScheduleError> {
        let current = self.wall(now);
        let slots = self
            .slots
            .values()
            .flatten()
            .map(|slot| (self.reset + slot.after_reset) % DAY_MINUTES);
        let fixed = self
            .times
            .iter()
            .copied()
            .chain(slots)
            .flat_map(|minutes| [0, 1].map(|days| on_date(current, days, minutes)))
            .filter(|stamp| *stamp > current)
            .min()
            .ok_or(ScheduleError::Time)?;
        let dynamic = self
            .dynamic_stamps(reported)
            .into_iter()
            .filter(|stamp| stamp.datetime() > current)
            .min_by_key(|stamp| stamp.datetime());
        match dynamic {
            Some(stamp) if stamp.datetime() < fixed => Ok(stamp),
            _ => self.zoned(fixed),
        }
    }

    pub fn next_reset(&self, now: &ZonedDateTime) -> Result<ZonedDateTime, ScheduleError> {
        let current = self.wall(now);
        let today = on_date(current, 0, self.reset);
        self.zoned(if today > current {
            today
        } else {
            later(today, DAY_MINUTES)
        })
    }

    /// `(due, observe_only)`; the day reset wakes only for read-only discovery.
    pub fn next_wake(
        &self,
        now: &ZonedDateTime,
        reported: &[Value],
    ) -> Result<(ZonedDateTime, bool), ScheduleError> {
        let ordinary = self.next_check(now, reported)?;
        let reset = self.next_reset(now)?;
        Ok(if reset.datetime() < ordinary.datetime() {
            (reset, true)
        } else {
            (ordinary, false)
        })
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use serde_json::json;

    use super::*;

    fn texts(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn phase(name: &str, values: &[&str]) -> (String, Vec<String>) {
        (name.to_string(), texts(values))
    }

    /// The schedule of the yslzm project.
    fn spec() -> ScheduleSpec {
        ScheduleSpec {
            times: texts(&["04:30", "06:00", "13:15", "21:15"]),
            slots: vec![phase("cardbook", &["06:00", "14:00", "22:00"])],
            dynamic_phases: Some(texts(&["activities"])),
            ..ScheduleSpec::default()
        }
    }

    fn schedule() -> Schedule {
        Schedule::new(spec()).unwrap()
    }

    fn at(day: i8, hour: i8, minute: i8) -> ZonedDateTime {
        date(2026, 11, day)
            .at(hour, minute, 0, 0)
            .to_zoned_datetime(beijing())
            .unwrap()
    }

    #[test]
    fn early_morning_belongs_to_the_previous_day() {
        assert_eq!(schedule().service_day(&at(17, 4, 59)), "2026-11-16");
        assert_eq!(schedule().service_day(&at(17, 5, 0)), "2026-11-17");
    }

    #[test]
    fn a_day_that_resets_late_is_named_by_the_next_date() {
        let late = Schedule::new(ScheduleSpec {
            reset: "23:00".to_string(),
            ..spec()
        })
        .unwrap();
        assert_eq!(late.service_day(&at(17, 22, 59)), "2026-11-17");
        assert_eq!(late.service_day(&at(17, 23, 0)), "2026-11-18");
        assert_eq!(late.day_start("2026-11-18").unwrap(), at(17, 23, 0));
        assert_eq!(late.day_anchor("2026-11-18").unwrap(), at(18, 0, 0));
        assert_eq!(late.on_day("2026-11-18", "23:30").unwrap(), at(17, 23, 30));
        assert_eq!(late.on_day("2026-11-18", "22:30").unwrap(), at(18, 22, 30));
    }

    #[test]
    fn invalid_schedules_are_rejected() {
        let idle = |phase: &str, reason: &str, times: &[&str]| Idle {
            phase: phase.to_string(),
            reason: reason.to_string(),
            times: texts(times),
        };
        let cases = [
            ScheduleSpec {
                times: vec![],
                ..spec()
            },
            ScheduleSpec {
                times: texts(&["25:00"]),
                ..spec()
            },
            ScheduleSpec {
                times: texts(&["06:00:00"]),
                ..spec()
            },
            ScheduleSpec {
                reset: "5".to_string(),
                ..spec()
            },
            ScheduleSpec {
                slots: vec![phase("a", &[])],
                ..spec()
            },
            ScheduleSpec {
                slots: vec![phase("a", &["06:00", "06:00"])],
                ..spec()
            },
            ScheduleSpec {
                slots: vec![phase("a", &["06:00"]), phase("a", &["07:00"])],
                ..spec()
            },
            ScheduleSpec {
                wake_phases: texts(&["auto"]),
                ..spec()
            },
            ScheduleSpec {
                slot_until: vec![phase("auto", &["07:00"])],
                ..spec()
            },
            ScheduleSpec {
                slot_until: vec![phase("cardbook", &["07:00"])],
                ..spec()
            },
            ScheduleSpec {
                slot_until: vec![phase("cardbook", &["06:00", "15:00", "23:00"])],
                ..spec()
            },
            ScheduleSpec {
                idle: vec![idle("auto", "empty", &["06:00"])],
                ..spec()
            },
            ScheduleSpec {
                idle: vec![idle("cardbook", "", &["06:00"])],
                ..spec()
            },
            ScheduleSpec {
                idle: vec![idle("cardbook", "empty", &[])],
                ..spec()
            },
            ScheduleSpec {
                idle: vec![
                    idle("cardbook", "empty", &["06:00"]),
                    idle("cardbook", "full", &["07:00"]),
                ],
                ..spec()
            },
        ];
        for (index, case) in cases.into_iter().enumerate() {
            assert!(Schedule::new(case).is_err(), "case {index} was accepted");
        }
    }

    #[test]
    fn a_slot_window_lasts_until_the_next_slot_or_the_reset() {
        let schedule = schedule();
        let window = |when: ZonedDateTime| schedule.slot_window("cardbook", &when);
        assert_eq!(window(at(17, 5, 57)), None);
        assert_eq!(window(at(17, 5, 58)), Some(0));
        assert_eq!(window(at(17, 13, 57)), Some(0));
        assert_eq!(window(at(17, 14, 0)), Some(1));
        assert_eq!(window(at(18, 4, 59)), Some(2));
        assert_eq!(window(at(18, 5, 0)), None);
        assert_eq!(schedule.slot_window("auto", &at(17, 14, 0)), None);
    }

    #[test]
    fn deadlines_follow_their_slot_when_the_list_is_not_in_day_order() {
        let schedule = Schedule::new(ScheduleSpec {
            slots: vec![
                phase("race", &["23:00", "06:00"]),
                phase("auto", &["06:00"]),
            ],
            slot_until: vec![phase("race", &["01:00", "06:12"])],
            ..spec()
        })
        .unwrap();
        let day = "2026-11-17";
        assert_eq!(
            schedule.slot_stamps("race", day).unwrap(),
            [at(17, 6, 0), at(17, 23, 0)]
        );
        let deadline = |phase, index| schedule.slot_deadline(phase, day, index).unwrap();
        assert_eq!(deadline("race", 0), Some(at(17, 6, 12)));
        assert_eq!(deadline("race", 1), Some(at(18, 1, 0)));
        assert_eq!(deadline("race", 2), None);
        assert_eq!(deadline("auto", 0), None);
    }

    #[test]
    fn idle_phases_keep_fewer_times_and_no_deadline() {
        let schedule = Schedule::new(ScheduleSpec {
            slot_until: vec![phase("cardbook", &["07:00", "15:00", "23:00"])],
            idle: vec![Idle {
                phase: "cardbook".to_string(),
                reason: "insufficient_materials".to_string(),
                times: texts(&["08:00"]),
            }],
            ..spec()
        })
        .unwrap();
        let day = "2026-11-17";
        assert_eq!(
            schedule.idle_reasons(),
            BTreeMap::from([("cardbook".to_string(), "insufficient_materials".to_string())])
        );
        let same = schedule.with_idle(&BTreeSet::from(["auto".to_string()]));
        assert_eq!(same.slot_stamps("cardbook", day).unwrap().len(), 3);
        let idle = schedule.with_idle(&BTreeSet::from(["cardbook".to_string()]));
        assert_eq!(idle.slot_stamps("cardbook", day).unwrap(), [at(17, 8, 0)]);
        assert_eq!(idle.slot_deadline("cardbook", day, 0).unwrap(), None);
    }

    #[test]
    fn reported_times_need_an_offset_or_epoch_seconds() {
        let schedule = schedule();
        let nine = Some(at(17, 9, 0));
        let epoch = at(17, 9, 0).timestamp().as_second();
        assert_eq!(schedule.local_value(&json!(epoch)), nine);
        assert_eq!(schedule.local_value(&json!(epoch as f64)), nine);
        assert_eq!(
            schedule.local_value(&json!("2026-11-17T09:00:00+08:00")),
            nine
        );
        assert_eq!(schedule.local_value(&json!("2026-11-17T01:00:00Z")), nine);
        for value in [
            json!("2026-11-17T09:00:00"),
            json!("2026-11-17"),
            json!("2026-11-17T09:00:00+08:00[Asia/Shanghai]"),
            json!("soon"),
            json!(1e300),
            json!(true),
            json!(null),
        ] {
            assert_eq!(schedule.local_value(&value), None, "{value}");
        }
        assert_eq!(schedule.local_epoch(f64::NAN), None);
    }

    #[test]
    fn service_days_must_be_plain_dates() {
        for day in ["", "20261117", "2026-11-17T05:00", "2026-02-30"] {
            assert_eq!(
                schedule().day_start(day),
                Err(ScheduleError::Day(day.to_string()))
            );
        }
    }

    #[test]
    fn the_reset_stays_on_the_wall_clock_when_the_offset_changes() {
        let new_york = TimeZone::get("America/New_York").unwrap();
        let schedule = Schedule::new(ScheduleSpec {
            tz: new_york.clone(),
            tz_name: "America/New_York".to_string(),
            ..spec()
        })
        .unwrap();
        // Clocks go from 02:00 to 03:00 on this date.
        let spring = |hour, minute| {
            date(2026, 3, 8)
                .at(hour, minute, 0, 0)
                .to_zoned_datetime(new_york.clone())
                .unwrap()
        };
        assert_eq!(schedule.service_day(&spring(4, 59)), "2026-03-07");
        assert_eq!(schedule.service_day(&spring(5, 0)), "2026-03-08");
        assert_eq!(schedule.day_start("2026-03-08").unwrap(), spring(5, 0));
        assert_eq!(schedule.next_reset(&spring(1, 0)).unwrap(), spring(5, 0));
    }

    #[test]
    fn a_slot_is_due_until_it_succeeds_or_its_deadline_passes() {
        let open = schedule();
        let none = BTreeSet::new();
        let first = BTreeSet::from([0]);
        assert!(!open.slot_due("cardbook", &at(17, 5, 57), &none));
        assert!(open.slot_due("cardbook", &at(17, 13, 15), &none));
        assert!(!open.slot_due("cardbook", &at(17, 13, 15), &first));
        assert!(open.slot_due("cardbook", &at(17, 14, 0), &first));
        assert!(!open.slot_due("auto", &at(17, 14, 0), &none));

        let race = Schedule::new(ScheduleSpec {
            slots: vec![phase("race", &["18:45"])],
            slot_until: vec![phase("race", &["18:57"])],
            ..spec()
        })
        .unwrap();
        assert!(race.slot_due("race", &at(17, 18, 57), &none));
        assert!(!race.slot_due("race", &at(17, 18, 58), &none));
    }

    #[test]
    fn times_less_than_two_minutes_apart_are_the_same_wake() {
        let schedule = schedule();
        assert!(schedule.is_fixed(&at(17, 6, 1)));
        assert!(!schedule.is_fixed(&at(17, 6, 2)));
        assert!(schedule.is_fixed(&at(17, 13, 14)));
        assert!(!schedule.is_fixed(&at(17, 14, 0)));
        assert!(schedule.is_slot("cardbook", &at(17, 14, 1)));
        assert!(!schedule.is_slot("cardbook", &at(17, 14, 2)));
        assert!(!schedule.is_slot("auto", &at(17, 14, 0)));

        let midnight = Schedule::new(ScheduleSpec {
            times: texts(&["00:00"]),
            ..spec()
        })
        .unwrap();
        assert!(midnight.is_fixed(&at(17, 23, 59)));
        assert!(midnight.is_fixed(&at(18, 0, 1)));
    }

    #[test]
    fn server_times_near_the_reset_never_wake() {
        let schedule = schedule();
        assert!(!schedule.quiet(&at(17, 4, 50)));
        assert!(schedule.quiet(&at(17, 4, 51)));
        assert!(schedule.quiet(&at(17, 5, 9)));
        assert!(!schedule.quiet(&at(17, 5, 10)));

        let reported = [
            json!(at(17, 5, 3).timestamp().as_second()),
            json!("2026-11-17T09:00:00+08:00"),
            json!("soon"),
            json!(null),
        ];
        assert_eq!(schedule.dynamic_stamps(&reported), [at(17, 9, 0)]);
        assert!(schedule.is_dynamic(&at(17, 9, 1), &reported));
        assert!(!schedule.is_dynamic(&at(17, 5, 3), &reported));
        assert!(schedule.is_regular(&at(17, 9, 0), &reported));
        assert!(!schedule.is_regular(&at(17, 9, 0), &[]));
        assert!(schedule.is_regular(&at(17, 6, 0), &[]));

        let midnight = Schedule::new(ScheduleSpec {
            reset: "00:00".to_string(),
            ..spec()
        })
        .unwrap();
        assert!(midnight.quiet(&at(17, 23, 55)));
    }

    #[test]
    fn the_next_wake_is_the_earliest_future_time() {
        let schedule = schedule();
        let reported = [json!(at(17, 9, 0).timestamp().as_second())];
        let wake = |now: ZonedDateTime| schedule.next_wake(&now, &reported).unwrap();
        assert_eq!(wake(at(17, 7, 0)), (at(17, 9, 0), false)); // reported by the server
        assert_eq!(wake(at(17, 9, 0)), (at(17, 13, 15), false)); // a fixed time
        assert_eq!(wake(at(17, 13, 15)), (at(17, 14, 0), false)); // a slot
        assert_eq!(wake(at(17, 22, 30)), (at(18, 4, 30), false)); // the next date
        assert_eq!(wake(at(18, 4, 30)), (at(18, 5, 0), true)); // the reset only observes

        assert_eq!(schedule.next_reset(&at(17, 4, 59)).unwrap(), at(17, 5, 0));
        assert_eq!(schedule.next_reset(&at(17, 5, 0)).unwrap(), at(18, 5, 0));
    }
}
