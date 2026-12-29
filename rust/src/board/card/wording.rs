//! What a task's line says about its state.

use super::CardRenderer;
use super::agenda::Agenda;
use super::checklist::{DAY, Entry, Item};
use super::elements::{Row, filled, font, joined, number, text};
use crate::board::catalog::{ERROR_CODE_UNITS, Status};

pub fn state_text(status: Status) -> Option<&'static str> {
    Some(match status {
        Status::Waiting => "等待中",
        Status::Blocked => "条件暂不满足",
        Status::NotStarted => "尚未执行",
        Status::Incomplete => "尚未完成",
        Status::ResultUnavailable => "状态未返回",
        Status::Failed => "执行失败",
        Status::Unsupported => "暂无处理流程",
        Status::Running | Status::Complete | Status::Closed => return None,
    })
}

/// A note on a finished item that did not get done the ordinary way.
fn done_how(word: &str) -> Option<&'static str> {
    match word {
        "retry" => Some("重试后完成"),
        "confirm" => Some("核对后确认"),
        "manual" => Some("补跑完成"),
        _ => None,
    }
}

impl<'a> CardRenderer<'a> {
    /// The long text of a row's reason.
    pub fn reason(self, row: &Row) -> Option<&'a str> {
        let words = self.catalog.reasons.get(text(row, "reason")?)?;
        Some(words.as_str())
    }

    fn progress(self, row: &Row) -> Option<String> {
        let current = number(row.get("current"))?;
        if let Some(total) = number(row.get("total")).filter(|total| *total > 0) {
            return Some(format!("{current}/{total}"));
        }
        let unit = text(row, "unit").filter(|unit| self.catalog.units.contains(*unit));
        let shown = format!("{current} {}", unit.unwrap_or_default());
        Some(shown.trim_end().to_owned())
    }

    /// When a finished item got done; how, only when it was not the ordinary way.
    pub fn done_note(self, item: &Item<'_>, agenda: &Agenda<'_>) -> String {
        let Entry { spec, row, .. } = item.entry;
        let mut parts = Vec::new();
        if let Some(stamp) = self
            .wall(row.get("done_at"))
            .filter(|stamp| stamp.saturating_add(DAY) >= agenda.reset && *stamp < agenda.reset)
        {
            parts.push(font(agenda.when(stamp), "grey"));
        }
        if let Some(filled) = filled(spec.done_text.as_deref(), row) {
            parts.push(font(filled, "grey"));
        }
        let note = if item.settled && !item.slotted {
            Some(self.settled_note(row))
        } else {
            text(row, "done_how").and_then(done_how).map(str::to_owned)
        };
        parts.extend(note.map(|note| font(note, "orange")));
        joined(&parts)
    }

    /// Today's part is over without the target being reached: say why (the first clause of the
    /// reason, e.g. 今日次数已达上限).
    fn settled_note(self, row: &Row) -> String {
        let why = self
            .reason(row)
            .and_then(|reason| reason.split('，').next())
            .filter(|why| !why.is_empty());
        let mut note = why.unwrap_or("今日已无可做").to_owned();
        let day_done =
            text(row, "reason").is_some_and(|code| self.catalog.day_done_reasons.contains(code));
        if !day_done {
            note.push_str(" · 换日后继续"); // waits for the game's next day
        }
        if let Some(progress) = self.progress(row) {
            note = format!("{note} {progress}");
        }
        note
    }

    /// Short inline status after an unfinished title: text and colour.
    pub fn label(self, item: &Item<'_>) -> Option<(String, &'static str)> {
        let Entry { spec, row, status } = item.entry;
        if let Some(child) = item.active {
            let mut shown = format!("执行中 · {}", child.spec.title);
            if let Some(progress) = self.progress(child.row) {
                shown = format!("{shown} {progress}");
            }
            return Some((shown, "blue"));
        }
        let own = filled(spec.progress_text.as_deref(), row);
        let progress = self.progress(row);
        let fixed = |words: &str, color| Some((words.to_owned(), color));
        match status {
            Status::Running => match own.or(progress) {
                Some(shown) => Some((format!("执行中 · {shown}"), "blue")),
                None => fixed("执行中", "blue"),
            },
            Status::Failed => Some((self.failure(row), "red")),
            Status::ResultUnavailable if self.asks_check(row) => fixed("结果未返回", "orange"),
            // Its runs head the section; dispatch counts are not progress.
            _ if item.slotted => None,
            Status::ResultUnavailable => fixed("状态未返回", "grey"),
            Status::Unsupported => fixed("暂无流程", "orange"),
            _ => {
                let blocked = status == Status::Blocked;
                let short = text(row, "reason")
                    .and_then(|code| self.catalog.short_reasons.get(code))
                    .cloned();
                // The manifest's own words replace the short reason and progress.
                if let Some(words) = own.or(short) {
                    return Some((words, if blocked { "orange" } else { "grey" }));
                }
                if blocked {
                    return fixed("暂不满足", "grey");
                }
                match progress {
                    Some(progress) => Some((progress, "grey")),
                    None if status == Status::Waiting => fixed("等待", "grey"),
                    None => None,
                }
            }
        }
    }

    fn failure(self, row: &Row) -> String {
        let streak = number(row.get("fail_streak")).filter(|streak| *streak >= 2);
        let head = match streak {
            Some(streak) => format!("连续失败 {streak} 轮"),
            None => "失败".to_owned(),
        };
        let unit = text(row, "unit")
            .filter(|unit| ERROR_CODE_UNITS.contains(unit) && self.catalog.units.contains(*unit));
        match unit.zip(number(row.get("current"))) {
            Some(("负错误码", code)) => format!("{head} · 错误码 -{code}"),
            Some((_, code)) => format!("{head} · 错误码 {code}"),
            None => head,
        }
    }

    /// The long reason of an unfinished item, for the details panel.
    pub fn why(self, item: &Item<'_>) -> Option<&'a str> {
        let Entry { row, status, .. } = item.entry;
        if status == Status::Complete || item.running() {
            return None;
        }
        let retained = text(row, "reason") == Some("completed_observation_retained");
        let explained = matches!(
            status,
            Status::Failed | Status::Blocked | Status::ResultUnavailable | Status::Unsupported
        );
        self.reason(row)
            .filter(|_| !retained)
            .or_else(|| state_text(status).filter(|_| explained))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::super::fixtures::{catalog, schedule, snapshot};
    use super::*;

    /// The first item's label, note and long reason.
    fn words(tasks: Value) -> (Option<(String, &'static str)>, String, Option<String>) {
        let (catalog, schedule) = (catalog(), schedule());
        let renderer = CardRenderer::new(&catalog, &schedule);
        let board = snapshot(tasks, json!({}));
        let source = board.as_object().unwrap();
        let checklist = renderer.checklist(source);
        let agenda = renderer.agenda(source, &checklist).unwrap();
        let item = checklist.items().next().unwrap();
        (
            renderer.label(item),
            renderer.done_note(item, &agenda),
            renderer.why(item).map(str::to_owned),
        )
    }

    fn label(task: Value) -> Option<(String, &'static str)> {
        words(json!([task])).0
    }

    fn some(words: &str, color: &'static str) -> Option<(String, &'static str)> {
        Some((words.to_owned(), color))
    }

    #[test]
    fn failures_name_their_streak_and_error_code() {
        let failed = |streak: u64, unit: &str| {
            label(
                json!({"task_id": "guild", "status": "failed", "fail_streak": streak,
                         "current": 7, "unit": unit}),
            )
        };
        assert_eq!(failed(1, "个"), some("失败", "red"));
        assert_eq!(failed(2, "错误码"), some("连续失败 2 轮 · 错误码 7", "red"));
        assert_eq!(failed(0, "负错误码"), some("失败 · 错误码 -7", "red"));
    }

    #[test]
    fn labels_prefer_the_rows_own_words_then_reason_then_progress() {
        let pets = |fields: Value| {
            let mut task = json!({"task_id": "pets", "status": "incomplete"});
            for (key, value) in fields.as_object().unwrap() {
                task[key] = value.clone();
            }
            label(task)
        };
        assert_eq!(pets(json!({})), None);
        assert_eq!(pets(json!({"current": 2, "total": 6})), some("2/6", "grey"));
        assert_eq!(
            pets(json!({"current": 2, "unit": "个"})),
            some("2 个", "grey")
        );
        assert_eq!(pets(json!({"current": 2, "unit": "x"})), some("2", "grey"));
        let left = json!({"left": 3});
        assert_eq!(
            pets(json!({"counts": left, "current": 2})),
            some("还差 3 只", "grey")
        );
        assert_eq!(
            pets(json!({"counts": left, "status": "blocked"})),
            some("还差 3 只", "orange")
        );
        assert_eq!(
            pets(json!({"reason": "window_ended", "current": 2})),
            some("已错过", "grey")
        );
        assert_eq!(pets(json!({"status": "blocked"})), some("暂不满足", "grey"));
        assert_eq!(pets(json!({"status": "waiting"})), some("等待", "grey"));
        assert_eq!(
            pets(json!({"status": "running", "current": 2, "unit": "个"})),
            some("执行中 · 2 个", "blue")
        );
    }

    #[test]
    fn a_running_sub_step_is_what_its_parent_is_doing() {
        let (label, _, why) = words(json!([
            {"task_id": "arena", "status": "failed"},
            {"task_id": "envelope", "status": "running", "current": 1, "total": 2},
        ]));
        assert_eq!(label, some("执行中 · 追光红包 1/2", "blue"));
        assert_eq!(why, None);
    }

    #[test]
    fn a_slotted_task_shows_no_progress_but_still_its_failure() {
        let cardbook = |status: &str| {
            label(json!({"task_id": "cardbook", "status": status, "current": 8, "total": 13}))
        };
        assert_eq!(cardbook("waiting"), None);
        assert_eq!(cardbook("failed"), some("失败", "red"));
    }

    #[test]
    fn finished_items_say_when_and_only_an_unusual_how() {
        let note = |task: Value| words(json!([task])).1;
        let grey = |words: &str| font(words, "grey");
        let done = json!({"task_id": "guild", "status": "complete", "done_how": "retry",
                          "done_at": "2026-11-17T09:12:00+08:00"});
        assert_eq!(
            note(done),
            joined(&[grey("09:12"), font("重试后完成", "orange")])
        );
        let another_day = json!({"task_id": "guild", "status": "complete",
                                 "done_at": "2026-11-16T09:12:00+08:00"});
        assert_eq!(note(another_day), "");
        let filled = json!({"task_id": "pets", "status": "complete", "counts": {"fed": 6}});
        assert_eq!(note(filled), joined(&[grey("共 6 只")]));
        let capped = json!({"task_id": "guild", "status": "waiting", "reason": "quota_cap",
                            "current": 3, "total": 5});
        assert_eq!(
            note(capped),
            joined(&[font("今日次数已达上限 3/5", "orange")])
        );
        let next_day = json!({"task_id": "guild", "status": "waiting",
                              "next_run_at": "2026-11-18T06:30:00+08:00"});
        assert_eq!(
            note(next_day),
            joined(&[font("今日已无可做 · 换日后继续", "orange")])
        );
    }

    #[test]
    fn long_reasons_fall_back_to_the_state_only_for_trouble() {
        let why = |status: &str, reason: &str| {
            words(json!([{"task_id": "guild", "status": status, "reason": reason}])).2
        };
        assert_eq!(why("failed", "connect").as_deref(), Some("连接服务器失败"));
        assert_eq!(why("blocked", "").as_deref(), Some("条件暂不满足"));
        assert_eq!(why("incomplete", ""), None);
        assert_eq!(why("waiting", "completed_observation_retained"), None);
    }
}
