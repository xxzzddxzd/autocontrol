//! A small board shared by the card tests.

use serde_json::{Value, json};

use crate::board::catalog::{Catalog, CatalogConfig, Section, TaskKind, TaskSpec};
use crate::schedule::{Schedule, ScheduleSpec};

fn owned<C: FromIterator<String>>(words: &[&str]) -> C {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn pairs<C: FromIterator<(String, String)>>(words: &[(&str, &str)]) -> C {
    words
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn section(key: &str, title: &str, aggregate: Option<&str>) -> Section {
    Section {
        key: key.to_owned(),
        title: title.to_owned(),
        aggregate: aggregate.map(str::to_owned),
    }
}

fn goal(key: &str, title: &str, section: &str) -> TaskSpec {
    TaskSpec {
        section: section.to_owned(),
        ..TaskSpec::new(key, title)
    }
}

pub fn catalog() -> Catalog {
    Catalog::new(CatalogConfig {
        project: "x".to_owned(),
        display_name: "以闪亮之名".to_owned(),
        sections: vec![
            section("cardbook", "事件簿", None),
            section("auto", "日常", None),
            section("activities", "活动", Some("activities")),
        ],
        tasks: vec![
            goal("cardbook", "事件簿", "cardbook"),
            goal("arena", "竞技场", "auto"),
            TaskSpec {
                done_text: Some("共 {fed} 只".to_owned()),
                progress_text: Some("还差 {left} 只".to_owned()),
                ..goal("pets", "宠物", "auto")
            },
            goal("guild", "协会", "auto"),
            TaskSpec {
                kind: TaskKind::Step,
                parent: Some("arena".to_owned()),
                ..TaskSpec::new("envelope", "追光红包")
            },
            goal("activities", "活动", "activities"),
            goal("ring", "套圈", "activities"),
            TaskSpec {
                kind: TaskKind::Job,
                ..goal("bear", "小熊", "activities")
            },
        ],
        phases: pairs(&[
            ("status", "读取"),
            ("cardbook", "事件簿"),
            ("auto", "日常"),
            ("activities", "活动"),
        ]),
        reasons: pairs(&[
            ("action_exception", "执行时发生异常，未收到成功结果"),
            ("request_result_missing", "请求已发出，结果未返回"),
            ("quota_cap", "今日次数已达上限，明日继续"),
            ("connect", "连接服务器失败"),
        ]),
        request_problems: owned(&["action_exception", "request_result_missing"]),
        units: owned(&["个", "错误码", "负错误码"]),
        day_done_reasons: owned(&["quota_cap"]),
        ..CatalogConfig::default()
    })
    .unwrap()
}

pub fn schedule() -> Schedule {
    Schedule::new(ScheduleSpec {
        times: owned(&["06:00", "13:15", "21:15", "04:30"]),
        slots: vec![("cardbook".to_owned(), owned(&["06:00", "14:00", "22:00"]))],
        ..ScheduleSpec::default()
    })
    .unwrap()
}

/// A discovered board seen at 10:12 with a server wake at 12:04; `fields` replace or add.
pub fn snapshot(tasks: Value, fields: Value) -> Value {
    let mut result = json!({
        "service_day": "2026-11-17",
        "discovered": true,
        "tasks": tasks,
        "phases": [],
        "observed_at": "2026-11-17T10:12:00+08:00",
        "next_check_at": "2026-11-17T12:04:00+08:00",
    });
    for (key, value) in fields.as_object().unwrap() {
        result[key] = value.clone();
    }
    result
}
