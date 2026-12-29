//! Draws the whole card: header, plan, sections and details, within Lark's limits.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::DateTime;
use serde_json::{Value, json};

use super::CardRenderer;
use super::agenda::{Agenda, clock};
use super::checklist::{Checklist, Entry, Group, Item, indexes};
use super::elements::{
    CARD_LIMIT, DONE_ICON, FAILED_ICON, GAP, PENDING_ICON, RECURRING_ICON, RUNNING_ICON, Row,
    TAG_LIMIT, UNKNOWN_ICON, clean, font, icon, joined, list, markdown, marked, named, number,
    pack, panel, size, small, tags, text,
};
use super::wording::state_text;
use crate::board::catalog::{Status, idle_phases};
use crate::schedule::{Schedule, ScheduleError};

const WEEKDAYS: [&str; 7] = ["一", "二", "三", "四", "五", "六", "日"];
/// A task failing this many rounds in a row is called out in the header and the preview.
const STREAK_ALERT: u64 = 3;
/// Runs of a recurring phase shown on its section's line.
const STRIP_RUNS: usize = 6;
const PHASE_FAILED: &str = "该阶段未返回成功结果";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Full,
    /// Finished lines are plain text without icons.
    PlainFinished,
    /// Every line is plain text.
    Dense,
}

struct Look {
    layout: Layout,
    /// The uploaded spinner; the static ring stands in without it.
    running_icon: Value,
}

/// One reported phase.
struct PhaseRow<'a> {
    phase: &'a str,
    title: &'a str,
    row: &'a Row,
}

impl PhaseRow<'_> {
    fn is(&self, status: Status) -> bool {
        text(self.row, "status") == Some(status.as_str())
    }

    fn failed(&self) -> bool {
        self.is(Status::Failed) || self.is(Status::ResultUnavailable)
    }
}

/// A recurring phase's day so far.
struct Runs {
    ran: usize,
    total: usize,
    strip: String,
    upcoming: DateTime,
    /// The latest window had no successful run and will not get one.
    missed: bool,
}

impl<'a> CardRenderer<'a> {
    /// The card, within Lark's limits. `spinner` is an uploaded image key.
    pub fn render(self, snapshot: &Value, spinner: Option<&str>) -> Result<Value, ScheduleError> {
        let (schedule, empty) = (self.in_force(snapshot), Row::new());
        let source = snapshot.as_object().unwrap_or(&empty);
        let view = CardRenderer::new(self.catalog, &schedule);
        let running_icon = match spinner.filter(|key| key.starts_with("img_")) {
            Some(key) => json!({"tag": "custom_icon", "img_key": key}),
            None => icon(RUNNING_ICON),
        };
        let mut look = Look {
            layout: Layout::Full,
            running_icon,
        };
        let mut card = view.draw(source, true, &look)?;
        // Details go first, then the icons of finished lines, then every icon. No item and no
        // failure is ever dropped.
        for layout in [Layout::Full, Layout::PlainFinished, Layout::Dense] {
            if size(&card) <= CARD_LIMIT && tags(&card) <= TAG_LIMIT {
                break;
            }
            look.layout = layout;
            card = view.draw(source, false, &look)?;
        }
        if tags(&card) > TAG_LIMIT {
            // Still too many elements: neighbouring lines share one markdown block.
            card = pack(card);
        }
        Ok(card)
    }

    /// The card with every detail, for the web board: no Lark limits apply.
    pub fn render_full(self, snapshot: &Value) -> Result<Value, ScheduleError> {
        let (schedule, empty) = (self.in_force(snapshot), Row::new());
        let source = snapshot.as_object().unwrap_or(&empty);
        let look = Look {
            layout: Layout::Full,
            running_icon: icon(RUNNING_ICON),
        };
        CardRenderer::new(self.catalog, &schedule).draw(source, true, &look)
    }

    /// `{task: 1 done, 0 not done, -1 not counted}` as the card counts today.
    ///
    /// Metrics use it so a task the card shows done for today is not reported as missed. A task
    /// with no flow or a missed window is not counted, and neither is one the card omits.
    pub fn verdicts(self, snapshot: &Value) -> BTreeMap<String, i8> {
        let (schedule, empty) = (self.in_force(snapshot), Row::new());
        let source = snapshot.as_object().unwrap_or(&empty);
        let checklist = CardRenderer::new(self.catalog, &schedule).checklist(source);
        checklist
            .items()
            .map(|item| {
                let verdict = if item.off_today() {
                    -1
                } else {
                    i8::from(item.done())
                };
                (item.entry.spec.key.clone(), verdict)
            })
            .collect()
    }

    /// The schedule with the phases whose work is out on their idle times.
    fn in_force(self, snapshot: &Value) -> Schedule {
        let rows = snapshot.get("tasks").and_then(Value::as_array);
        let rows = rows.map_or(&[][..], Vec::as_slice);
        let idle = idle_phases(self.catalog, &self.schedule.idle_reasons(), rows);
        self.schedule.with_idle(&idle)
    }

    /// The section on the board a phase is listed as, if it has one.
    fn listed_section(self, phase: &str) -> Option<&'a str> {
        let section = self.catalog.phase_section(phase);
        self.catalog
            .sections
            .iter()
            .map(|listed| listed.key.as_str())
            .find(|key| *key == section)
    }

    /// The reported phases, each once with its last report, in the order they first appeared.
    fn phase_rows(self, snapshot: &'a Row) -> Vec<PhaseRow<'a>> {
        let mut rows: Vec<PhaseRow<'a>> = Vec::new();
        for row in list(snapshot, "phases").iter().filter_map(Value::as_object) {
            let Some((phase, title)) = text(row, "phase")
                .and_then(|name| self.catalog.phases.iter().find(|(key, _)| key == name))
            else {
                continue;
            };
            match rows.iter().position(|known| known.phase == phase) {
                Some(place) => rows[place].row = row,
                None => rows.push(PhaseRow { phase, title, row }),
            }
        }
        rows
    }

    fn has_problem(self, item: &Item<'_>) -> bool {
        self.is_problem(&item.entry) || !item.issues.is_empty()
    }

    /// One line per item: title, short status and when it runs next. `folded` rows sit under
    /// 「今日不执行」, so they do not repeat it.
    fn item_element(
        self,
        item: &Item<'_>,
        agenda: &Agenda<'_>,
        running_icon: &Value,
        dense: bool,
        folded: bool,
    ) -> Value {
        let Entry { spec, row, status } = item.entry;
        let mut title = clean(&spec.title);
        if item.done() {
            let done = font(format!("~~{title}~~"), "grey") + &self.done_note(item, agenda);
            return if dense {
                markdown(format!("✓ {done}"))
            } else {
                marked(done, icon(DONE_ICON))
            };
        }
        let running = item.running();
        if running {
            title = format!("**{title}**");
        }
        let mut parts = Vec::new();
        if let Some((words, color)) = self.label(item).filter(|(words, _)| !words.is_empty()) {
            parts.push(font(clean(&words), color));
        }
        if !folded {
            let next = self.next_step(item, agenda);
            parts.extend(next.map(|next| font(clean(&next), "grey")));
        }
        let line = title + &joined(&parts);
        let recurring = self.section_phase(&spec.section).is_some();
        let (mark, lead) = if status == Status::Failed {
            ("!", icon(FAILED_ICON))
        } else if status == Status::ResultUnavailable && self.asks_check(row) {
            ("?", icon(UNKNOWN_ICON))
        } else if running {
            ("◉", running_icon.clone())
        } else {
            let mark = match (folded, recurring) {
                (true, _) => "–",
                (false, true) => "◷",
                (false, false) => "○",
            };
            let lead = if recurring {
                RECURRING_ICON
            } else {
                PENDING_ICON
            };
            (mark, icon(lead))
        };
        if dense {
            markdown(format!("{mark} {line}"))
        } else {
            marked(line, lead)
        }
    }

    fn runs(self, phase: &str, source: &Row, agenda: &Agenda<'_>) -> Runs {
        let stamps = agenda
            .slots
            .get(phase)
            .map_or(&[][..], |slots| slots.today.as_slice());
        let ran = indexes(source, "slot_runs", phase, stamps.len());
        let failed = indexes(source, "slot_fails", phase, stamps.len());
        let window = self.schedule.slot_window(phase, &agenda.now);
        let due = self.schedule.slot_due(phase, &agenda.now, &ran); // caught up at the next wake
        let mut marks = Vec::new();
        for (index, stamp) in stamps
            .iter()
            .enumerate()
            .take(window.map_or(0, |window| window + 1))
        {
            let mark = if ran.contains(&index) {
                font("✓", "green")
            } else if failed.contains(&index) {
                font("✕", "red")
            } else if Some(index) == window && due {
                continue; // its run is still due
            } else {
                font("–", "grey") // passed without a run
            };
            marks.push(clock(*stamp) + &mark);
        }
        let hidden = marks.len().saturating_sub(STRIP_RUNS);
        let more = if hidden > 0 { "…  " } else { "" };
        Runs {
            ran: ran.len(),
            total: stamps.len(),
            strip: format!("{more}{}", marks[hidden..].join("  ")),
            upcoming: if due {
                agenda.next_wake()
            } else {
                self.next_run(phase, agenda)
            },
            missed: window.is_some_and(|window| !ran.contains(&window)) && !due,
        }
    }

    fn section_element(
        self,
        group: &Group<'_>,
        phases: &[PhaseRow<'_>],
        agenda: &Agenda<'_>,
        look: &Look,
        runs: Option<&Runs>,
    ) -> Value {
        let Group { section, items } = group;
        let dense = look.layout == Layout::Dense;
        let plain = look.layout != Layout::Full;
        let spinner = &look.running_icon;

        let mut rows = Vec::new();
        for item in items {
            if !item.done() && !item.off_today() {
                rows.push(self.item_element(item, agenda, spinner, dense, false));
            }
            // A failing sub-step is its own line, even under a finished parent.
            for issue in &item.issues {
                rows.push(self.item_element(&Item::new(*issue), agenda, spinner, dense, false));
            }
        }
        let finished: Vec<Value> = items
            .iter()
            .filter(|item| item.done())
            .map(|item| self.item_element(item, agenda, spinner, plain, false))
            .collect();
        // Settled for today without being done: folded away, out of the count.
        let ring = icon(RUNNING_ICON);
        let skipped: Vec<Value> = items
            .iter()
            .filter(|item| item.off_today())
            .map(|item| self.item_element(item, agenda, &ring, plain, true))
            .collect();

        let own = phases
            .iter()
            .filter(|row| self.listed_section(row.phase) == Some(section.key.as_str()));
        let running =
            own.clone().any(|row| row.is(Status::Running)) || items.iter().any(Item::running);
        let failed: Vec<&PhaseRow<'_>> = own.filter(|row| row.failed()).collect();
        let problems = items.iter().filter(|item| self.has_problem(item)).count();
        let counted = items.len() - skipped.len();
        let open = !rows.is_empty() || !failed.is_empty();

        let head = match runs {
            Some(runs) => format!(
                "今日 {}/{} 次 · 下次 {}",
                runs.ran,
                runs.total,
                agenda.when(runs.upcoming)
            ),
            None if counted > 0 => format!("{}/{counted}", finished.len()),
            None => "今日不执行".to_owned(),
        };
        let mut marks = vec![font(head, "grey")];
        if runs.is_some_and(|runs| runs.missed) && !running {
            marks.push(font("✕", "red")); // the latest window passed without a run
        }
        if running {
            marks.push(font("执行中", "blue"));
        } else if problems > 0 {
            marks.push(font(format!("{problems} 项异常"), "red"));
        } else if !failed.is_empty() {
            marks.push(font("阶段异常", "red"));
        } else if rows.is_empty() && counted > 0 {
            marks.push(font("✓", "green"));
        }
        let header = format!("**{}**{GAP}{}", clean(&section.title), marks.join(GAP));

        let mut elements = Vec::new();
        if let Some(runs) = runs.filter(|runs| !runs.strip.is_empty()) {
            elements.push(small(font(format!("今日{GAP}"), "grey") + &runs.strip));
        }
        elements.append(&mut rows);
        for row in failed {
            let reason = self.reason(row.row).unwrap_or(PHASE_FAILED);
            let line = clean(&format!("{}阶段 · {reason}", row.title));
            elements.push(small(font(line, "red")));
        }
        if !open {
            elements.extend(finished);
        } else if !finished.is_empty() {
            let title = font(format!("已完成 {} 项", finished.len()), "grey");
            let ident = format!("done_{}", section.key);
            elements.push(panel(&ident, &title, finished, false));
        }
        if !skipped.is_empty() {
            let title = font(format!("今日不执行 {} 项", skipped.len()), "grey");
            let ident = format!("skip_{}", section.key);
            elements.push(panel(&ident, &title, skipped, false));
        }
        let ident = format!("sec_{}", section.key);
        panel(&ident, &header, elements, open || running)
    }

    /// The day's remaining rounds; recurring phases get a line each.
    fn plan_element(self, agenda: &Agenda<'_>, recurring: &[&str]) -> Value {
        let next = agenda.when(agenda.next_wake());
        let head = if agenda.runs.is_empty() {
            format!("今日轮次已结束 · 下一轮 {next}")
        } else {
            format!("今日还剩 {} 轮 · 下一轮 {next}", agenda.runs.len())
        };
        let mut chips: Vec<String> = agenda
            .runs
            .iter()
            .filter(|run| {
                recurring.is_empty()
                    || !(agenda.slot_only.contains(run) || agenda.owned.contains_key(run))
            })
            .map(|run| {
                let label = if recurring.is_empty() {
                    agenda.label(*run)
                } else {
                    ""
                };
                clean(&format!("{}{label}", agenda.when(*run)))
            })
            .collect();
        if let Some(last) = chips.last_mut() {
            last.push_str("末轮");
        }
        chips.push(format!("{}新一天", clock(agenda.reset)));

        let mut lines = vec![format!("**执行计划**{GAP}{}", font(head, "grey"))];
        for phase in recurring {
            let line = format!("循环 · {}", self.cadence(phase, agenda));
            lines.push(font(clean(&line), "grey"));
        }
        let lead = if recurring.is_empty() {
            ""
        } else {
            "每日："
        };
        lines.push(font(format!("{lead}{}", chips.join(" · ")), "grey"));
        markdown(lines.join("\n"))
    }

    /// `指挥官中心：每 2 小时，下次 12:00，末次 22:00` or its times listed.
    fn cadence(self, phase: &str, agenda: &Agenda<'_>) -> String {
        let stamps = agenda
            .slots
            .get(phase)
            .map_or(&[][..], |slots| slots.today.as_slice());
        let gaps: BTreeSet<i64> = stamps
            .windows(2)
            .map(|pair| pair[1].duration_since(pair[0]).as_secs())
            .collect();
        let upcoming = agenda.when(self.next_run(phase, agenda));
        let title = self
            .catalog
            .phases
            .iter()
            .find(|(key, _)| key == phase)
            .map_or(phase, |(_, title)| title.as_str());
        if let (Some(gap), Some(last)) = (gaps.first(), stamps.last()) {
            if stamps.len() > 4 && gaps.len() == 1 && gap % 3600 == 0 {
                let (hours, last) = (gap / 3600, agenda.when(*last));
                return format!("{title}：每 {hours} 小时，下次 {upcoming}，末次 {last}");
            }
        }
        let times: Vec<String> = stamps.iter().map(|stamp| agenda.when(*stamp)).collect();
        format!("{title}：{}，下次 {upcoming}", times.join(" · "))
    }

    /// Reasons of unfinished items and sub-step observations, on demand.
    fn details(self, checklist: &Checklist<'a>) -> Option<Value> {
        let describe = |entry: &Entry<'_>| {
            let words = self
                .reason(entry.row)
                .or_else(|| state_text(entry.status))
                .unwrap_or("尚未取得状态");
            format!("{} · {words}", entry.spec.title)
        };

        // Items sharing a reason share one line (a failed login is one fact, not eighteen).
        let mut grouped: Vec<(&str, Vec<&str>)> = Vec::new();
        for item in checklist.items() {
            let mut found = Vec::new();
            if !item.done() {
                found.extend(self.why(item).map(|why| (why, item.entry)));
            }
            for issue in &item.issues {
                found.extend(self.why(&Item::new(*issue)).map(|why| (why, *issue)));
            }
            for (why, entry) in found {
                let title = entry.spec.title.as_str();
                match grouped.iter().position(|(known, _)| *known == why) {
                    Some(place) if grouped[place].1.contains(&title) => {}
                    Some(place) => grouped[place].1.push(title),
                    None => grouped.push((why, vec![title])),
                }
            }
        }

        let mut blocks: Vec<(&str, Vec<String>)> = Vec::new();
        if !grouped.is_empty() {
            let lines = grouped
                .iter()
                .map(|(why, titles)| format!("{}：{why}", named(titles)))
                .collect();
            blocks.push(("原因", lines));
        }
        for item in checklist.items() {
            let lines: Vec<String> = item
                .children
                .iter()
                .filter(|child| !matches!(child.status, Status::Complete | Status::Running))
                .filter(|child| !self.is_problem(child))
                .map(describe)
                .collect();
            if !lines.is_empty() {
                blocks.push((&item.entry.spec.title, lines));
            }
        }
        if !checklist.orphans.is_empty() {
            blocks.push(("其他", checklist.orphans.iter().map(describe).collect()));
        }
        if blocks.is_empty() {
            return None;
        }
        let elements = blocks
            .iter()
            .map(|(title, lines)| {
                let mut seen = BTreeSet::new();
                let lines: Vec<String> = lines
                    .iter()
                    .filter(|line| seen.insert(line.as_str()))
                    .map(|line| font(clean(line), "grey"))
                    .collect();
                small(format!("**{}**\n{}", clean(title), lines.join("\n")))
            })
            .collect();
        Some(panel(
            "task_details",
            &font("详情", "grey"),
            elements,
            false,
        ))
    }

    fn draw(self, source: &'a Row, details: bool, look: &Look) -> Result<Value, ScheduleError> {
        let checklist = self.checklist(source);
        let mut agenda = self.agenda(source, &checklist)?;
        let phases = self.phase_rows(source);
        let finished_at = truthy(source.get("finished_at"));
        let discovered = truthy(source.get("discovered"));
        let order: Vec<&str> = list(source, "round_phases")
            .iter()
            .filter_map(Value::as_str)
            .filter(|phase| self.catalog.phases.iter().any(|(key, _)| key == phase))
            .collect();
        if !order.is_empty() && !finished_at {
            agenda.in_round = true;
            agenda.pending = order
                .into_iter()
                .filter(|phase| phases.iter().all(|row| row.phase != *phase))
                .filter_map(|phase| self.listed_section(phase))
                .collect();
            agenda.active = phases
                .iter()
                .filter(|row| row.is(Status::Running))
                .filter_map(|row| self.listed_section(row.phase))
                .collect();
        }

        let (mut done, mut total, mut repeating) = (0, 0, 0);
        for item in checklist.items() {
            if self.section_phase(&item.entry.spec.section).is_some() {
                repeating += 1;
            } else {
                done += usize::from(item.done());
                total += usize::from(!item.off_today());
            }
        }
        let problems = checklist
            .items()
            .filter(|item| self.has_problem(item))
            .count()
            + phases.iter().filter(|row| row.failed()).count();
        let streaky = checklist
            .items()
            .filter(|item| item.entry.status == Status::Failed)
            .filter_map(|item| number(item.entry.row.get("fail_streak")))
            .filter(|streak| *streak >= STREAK_ALERT)
            .count();

        let running_phase = phases
            .iter()
            .rfind(|row| row.is(Status::Running))
            .map(|row| format!("{}阶段", row.title));
        let active: Vec<&str> = checklist
            .items()
            .filter(|item| item.running())
            .map(|item| item.active.unwrap_or(item.entry).spec.title.as_str())
            .collect();
        let running =
            truthy(source.get("running")) || running_phase.is_some() || !active.is_empty();

        let mut elements = Vec::new();
        let mut unread = false;
        for row in &phases {
            if row.failed() && self.listed_section(row.phase).is_none() {
                unread = true;
                let reason = self.reason(row.row).unwrap_or(PHASE_FAILED);
                let line = clean(&format!("本轮未能读取完整计划 · {reason}"));
                elements.push(markdown(font(line, "red")));
            }
        }
        if !unread && !discovered {
            let line = if finished_at {
                "本轮未能读取完整计划"
            } else {
                "正在读取今日任务…"
            };
            elements.push(small(font(line, "grey")));
        }
        if running {
            // The round's current step always spins, even before (or without) a task reporting
            // its own start, e.g. during read-only discovery.
            let phase = running_phase.as_deref().into_iter();
            let steps: Vec<&str> = phase.chain(active.into_iter().take(2)).collect();
            elements.push(running_line(&steps, look));
        }
        let shown: Vec<&str> = self
            .slot_phases()
            .filter(|phase| {
                let section = self.catalog.phase_section(phase);
                let mut groups = checklist.groups.iter();
                groups.any(|group| group.section.key == section)
            })
            .collect();
        elements.push(self.plan_element(&agenda, &shown));

        let (upper, lower): (Vec<_>, Vec<_>) = checklist
            .groups
            .iter()
            .partition(|group| self.section_phase(&group.section.key).is_some());
        let both = !upper.is_empty() && !lower.is_empty();
        for (title, groups) in [("循环任务", upper), ("每日任务", lower)] {
            if both {
                elements.push(markdown(format!("**{title}**")));
            }
            for group in groups {
                let runs = self
                    .section_phase(&group.section.key)
                    .map(|phase| self.runs(phase, source, &agenda));
                elements.push(self.section_element(group, &phases, &agenda, look, runs.as_ref()));
            }
        }
        if details {
            elements.extend(self.details(&checklist));
        }
        if let Some(observed) = self.time(source.get("observed_at"), &agenda.day.to_string()) {
            elements.push(small(font(format!("更新 {observed}"), "grey")));
        }

        let all_done = total > 0 && done == total && problems == 0;
        let state = match agenda.runs.first() {
            Some(run) => format!("下次 {}", agenda.when(*run)),
            None => "今日已结束".to_owned(),
        };
        let (template, mut marks) = if running {
            ("blue", vec![("执行中".to_owned(), "blue")])
        } else if all_done {
            ("green", vec![("全部完成".to_owned(), "green")])
        } else if problems > 0 {
            ("orange", Vec::new())
        } else if !discovered {
            ("grey", vec![("读取中".to_owned(), "neutral")])
        } else {
            ("wathet", vec![(state.clone(), "wathet")])
        };
        // The chat list shows this plain text and refreshes it with every update (the group
        // name already says which game), so it leads with the state.
        let mut summary = if running {
            let phase = running_phase.map_or(String::new(), |phase| format!(" · {phase}"));
            format!("执行中{phase} · {done}/{total}")
        } else if all_done {
            format!("全部完成 {done}/{total}")
        } else if !discovered {
            format!("读取中 · {done}/{total}")
        } else {
            format!("{state} · {done}/{total}")
        };
        for (count, words) in [(problems, "项异常"), (streaky, "项连续失败")] {
            if count > 0 {
                let mark = format!("{count} {words}");
                summary = format!("{summary} · {mark}");
                marks.push((mark, "red"));
            }
        }
        let counts = if repeating > 0 {
            format!("每日 {done}/{total} · 循环 {repeating} 项")
        } else {
            format!("每日清单 · 已完成 {done}/{total}")
        };
        let weekday = usize::try_from(agenda.day.weekday().to_monday_zero_offset())
            .map_or("", |index| WEEKDAYS[index]);
        let title = format!(
            "{} · {}月{}日 周{weekday}",
            self.catalog.display_name,
            agenda.day.month(),
            agenda.day.day()
        );
        let marks: Vec<Value> = marks
            .into_iter()
            .take(3)
            .map(|(words, color)| {
                json!({
                    "tag": "text_tag",
                    "text": {"tag": "plain_text", "content": words},
                    "color": color,
                })
            })
            .collect();
        Ok(json!({
            "schema": "2.0",
            "config": {"update_multi": true, "summary": {"content": summary}},
            "header": {
                "template": template,
                "title": {"tag": "plain_text", "content": title},
                "subtitle": {"tag": "plain_text", "content": counts},
                "text_tag_list": marks,
                "padding": "12px 16px 10px 16px",
            },
            "body": {
                "direction": "vertical",
                "padding": "8px 16px 12px 16px",
                "vertical_spacing": "8px",
                "elements": elements,
            },
        }))
    }
}

/// What the round is doing now, led by the spinner (◉ in the dense layout).
fn running_line(steps: &[&str], look: &Look) -> Value {
    let line = if steps.is_empty() {
        "正在执行".to_owned()
    } else {
        format!("正在执行：{}", steps.join(" · "))
    };
    let content = font(clean(&line), "blue");
    let mut element = if look.layout == Layout::Dense {
        markdown(format!("◉ {content}"))
    } else {
        marked(content, look.running_icon.clone())
    };
    element["element_id"] = json!("running_now");
    element
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64() != Some(0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::elements::Icon;
    use super::super::fixtures::{catalog, schedule, snapshot};
    use super::*;
    use crate::board::catalog::{Catalog, CatalogConfig, Section, TaskSpec};

    fn render_with(tasks: Value, fields: Value, spinner: Option<&str>) -> Value {
        let (catalog, schedule) = (catalog(), schedule());
        CardRenderer::new(&catalog, &schedule)
            .render(&snapshot(tasks, fields), spinner)
            .unwrap()
    }

    fn render(tasks: Value, fields: Value) -> Value {
        render_with(tasks, fields, None)
    }

    /// The words a person sees.
    fn strip(content: &str) -> String {
        let mut shown = String::new();
        let mut markup = false;
        for ch in content.chars() {
            match ch {
                '<' => markup = true,
                '>' => markup = false,
                '*' | '~' => {}
                _ if markup => {}
                _ => shown.push(ch),
            }
        }
        shown
    }

    fn find<'v>(node: &'v Value, ident: &str) -> Option<&'v Value> {
        match node {
            Value::Object(fields) => {
                if fields.get("element_id").and_then(Value::as_str) == Some(ident) {
                    return Some(node);
                }
                fields.values().find_map(|value| find(value, ident))
            }
            Value::Array(items) => items.iter().find_map(|item| find(item, ident)),
            _ => None,
        }
    }

    /// The task lines directly in a panel, with their icon's token.
    fn rows(card: &Value, ident: &str) -> Vec<(String, String)> {
        let elements = find(card, ident).unwrap()["elements"].as_array().unwrap();
        elements
            .iter()
            .filter(|element| element["tag"] == "div")
            .map(|element| {
                let token = element["icon"]["token"].as_str().unwrap_or("custom");
                let content = element["text"]["content"].as_str().unwrap();
                (token.to_owned(), strip(content))
            })
            .collect()
    }

    fn row(icon: Icon, line: &str) -> (String, String) {
        (icon.0.to_owned(), line.to_owned())
    }

    fn heading(card: &Value, ident: &str) -> String {
        let panel = find(card, ident).unwrap();
        strip(panel["header"]["title"]["content"].as_str().unwrap())
    }

    #[test]
    fn unfinished_items_are_open_and_finished_ones_fold() {
        let card = render(
            json!([
                {"task_id": "arena", "status": "complete"},
                {"task_id": "pets", "status": "incomplete"},
                {"task_id": "guild", "status": "waiting", "reason": "quota_cap"},
                {"task_id": "ring", "status": "closed"},
            ]),
            json!({}),
        );
        assert_eq!(find(&card, "sec_auto").unwrap()["expanded"], true);
        assert_eq!(
            rows(&card, "sec_auto"),
            [row(PENDING_ICON, "宠物　12:04执行")]
        );
        assert_eq!(
            rows(&card, "done_auto"),
            [
                row(DONE_ICON, "竞技场"),
                row(DONE_ICON, "协会　今日次数已达上限")
            ]
        );
        assert!(find(&card, "sec_activities").is_none());
        let header = &card["header"];
        assert_eq!(header["subtitle"]["content"], "每日清单 · 已完成 2/3");
        assert_eq!(header["title"]["content"], "以闪亮之名 · 11月17日 周二");
        assert_eq!(header["template"], "wathet");
        assert_eq!(card["config"]["summary"]["content"], "下次 12:04 · 2/3");
    }

    #[test]
    fn a_finished_day_is_green_and_its_sections_are_closed() {
        let card = render(
            json!([{"task_id": "arena", "status": "complete"}]),
            json!({}),
        );
        let section = find(&card, "sec_auto").unwrap();
        assert_eq!(section["expanded"], false);
        assert_eq!(heading(&card, "sec_auto"), "日常　1/1　✓");
        assert_eq!(rows(&card, "sec_auto"), [row(DONE_ICON, "竞技场")]);
        assert_eq!(card["header"]["template"], "green");
        assert_eq!(card["config"]["summary"]["content"], "全部完成 1/1");
    }

    #[test]
    fn a_recurring_section_heads_its_runs_and_the_plan_lists_its_times() {
        let card = render(
            json!([{"task_id": "cardbook", "status": "waiting"}]),
            json!({"slot_runs": {"cardbook": [0]}}),
        );
        assert_eq!(
            heading(&card, "sec_cardbook"),
            "事件簿　今日 1/3 次 · 下次 14:00"
        );
        assert_eq!(
            rows(&card, "sec_cardbook"),
            [row(RECURRING_ICON, "事件簿　14:00执行")]
        );
        let strip_line = &find(&card, "sec_cardbook").unwrap()["elements"][0]["content"];
        assert_eq!(strip(strip_line.as_str().unwrap()), "今日　06:00✓");
        let plan = card["body"]["elements"][0]["content"].as_str().unwrap();
        assert_eq!(
            strip(plan).lines().collect::<Vec<_>>(),
            [
                "执行计划　今日还剩 6 轮 · 下一轮 12:04",
                "循环 · 事件簿：06:00 · 14:00 · 22:00，下次 14:00",
                "每日：12:04 · 13:15 · 21:15 · 凌晨04:30末轮 · 05:00新一天",
            ]
        );
        assert_eq!(
            card["header"]["subtitle"]["content"],
            "每日 0/0 · 循环 1 项"
        );
    }

    #[test]
    fn failures_are_explained_and_repeated_ones_called_out() {
        let card = render(
            json!([
                {"task_id": "arena", "status": "complete"},
                {"task_id": "envelope", "status": "result_unavailable",
                 "reason": "request_result_missing"},
                {"task_id": "pets", "status": "failed", "reason": "action_exception",
                 "fail_streak": 3},
            ]),
            json!({}),
        );
        assert_eq!(
            rows(&card, "sec_auto"),
            [
                row(UNKNOWN_ICON, "追光红包　结果未返回 · 12:04核对"),
                row(FAILED_ICON, "宠物　连续失败 3 轮 · 12:04重试"),
            ]
        );
        let details = find(&card, "task_details").unwrap().to_string();
        assert!(details.contains("宠物：执行时发生异常，未收到成功结果"));
        assert!(details.contains("追光红包：请求已发出，结果未返回"));
        assert_eq!(card["header"]["template"], "orange");
        assert_eq!(
            card["config"]["summary"]["content"],
            "下次 12:04 · 1/2 · 2 项异常 · 1 项连续失败"
        );
    }

    #[test]
    fn a_running_round_spins_and_says_what_it_will_still_reach() {
        let drawn = |spinner| {
            render_with(
                json!([
                    {"task_id": "arena", "status": "running"},
                    {"task_id": "ring", "status": "not_started"},
                ]),
                json!({"running": true, "round_phases": ["auto", "activities"],
                       "phases": [{"phase": "auto", "status": "running"}]}),
                spinner,
            )
        };
        let card = drawn(Some("img_spin"));
        assert_eq!(
            rows(&card, "sec_activities"),
            [row(PENDING_ICON, "套圈　本轮稍后")]
        );
        let line = find(&card, "running_now").unwrap();
        assert_eq!(
            line["icon"],
            json!({"tag": "custom_icon", "img_key": "img_spin"})
        );
        assert!(line.to_string().contains("正在执行：日常阶段 · 竞技场"));
        assert_eq!(
            card["config"]["summary"]["content"],
            "执行中 · 日常阶段 · 0/2"
        );
        // Anything that is not an image key falls back to the static ring.
        let card = drawn(Some("https://x"));
        let line = find(&card, "running_now").unwrap();
        assert_eq!(line["icon"], icon(RUNNING_ICON));
    }

    #[test]
    fn failed_phases_show_in_their_section_or_above_the_plan() {
        let failed = |phase: &str| {
            render(
                json!([{"task_id": "arena", "status": "not_started"}]),
                json!({"phases": [{"phase": phase, "status": "failed", "reason": "connect"}]}),
            )
        };
        let card = failed("auto");
        assert!(heading(&card, "sec_auto").contains("阶段异常"));
        let section = find(&card, "sec_auto").unwrap().to_string();
        assert!(section.contains("日常阶段 · 连接服务器失败"));
        let discovery = failed("status").to_string();
        assert!(discovery.contains("本轮未能读取完整计划 · 连接服务器失败"));
    }

    #[test]
    fn rows_that_will_not_run_today_are_folded_and_not_counted() {
        let tasks = json!([
            {"task_id": "pets", "status": "incomplete", "reason": "window_ended"},
            {"task_id": "arena", "status": "complete"},
            {"task_id": "guild", "status": "incomplete"},
        ]);
        let card = render(tasks.clone(), json!({}));
        assert_eq!(
            rows(&card, "skip_auto"),
            [row(PENDING_ICON, "宠物　已错过")]
        );
        assert_eq!(heading(&card, "sec_auto"), "日常　1/2");
        let (catalog, schedule) = (catalog(), schedule());
        let verdicts = CardRenderer::new(&catalog, &schedule).verdicts(&snapshot(tasks, json!({})));
        assert_eq!(json!(verdicts), json!({"arena": 1, "guild": 0, "pets": -1}));
    }

    #[test]
    fn a_long_card_keeps_every_row_within_the_limits() {
        let keys: Vec<String> = (0..170).map(|index| format!("job{index:03}")).collect();
        let catalog = Catalog::new(CatalogConfig {
            sections: vec![Section {
                key: "auto".to_owned(),
                title: "日常".to_owned(),
                aggregate: None,
            }],
            tasks: keys
                .iter()
                .map(|key| TaskSpec {
                    section: "auto".to_owned(),
                    ..TaskSpec::new(key, format!("任务{key}"))
                })
                .collect(),
            ..CatalogConfig::default()
        })
        .unwrap();
        let schedule = schedule();
        let tasks: Vec<Value> = keys
            .iter()
            .map(|key| json!({"task_id": key, "status": "incomplete"}))
            .collect();
        let board = snapshot(json!(tasks), json!({}));
        let renderer = CardRenderer::new(&catalog, &schedule);
        let card = renderer.render(&board, None).unwrap();
        assert!(tags(&card) <= TAG_LIMIT && size(&card) <= CARD_LIMIT);
        let content = card.to_string();
        assert!(
            keys.iter()
                .all(|key| content.contains(&format!("○ 任务{key}")))
        );
        // The web board has no such limits.
        assert!(tags(&renderer.render_full(&board).unwrap()) > TAG_LIMIT);
    }

    #[test]
    fn an_invalid_day_is_rejected() {
        let (catalog, schedule) = (catalog(), schedule());
        let renderer = CardRenderer::new(&catalog, &schedule);
        for board in [json!({"service_day": "tomorrow"}), json!({}), json!(null)] {
            let found = renderer.render(&board, None);
            assert!(matches!(found, Err(ScheduleError::Day(_))));
            assert!(renderer.verdicts(&board).is_empty());
        }
    }
}
