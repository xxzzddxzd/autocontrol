//! Lark / Feishu card (JSON 2.0) for one service day: a to-do list with its schedule.
//! Port of `autocontrol/board/card.py`.
//!
//! Rendering is pure: the same snapshot always gives the same card, and the schedule is computed
//! from the snapshot's own clock.

pub mod agenda;
pub mod checklist;
mod draw;
pub mod elements;
#[cfg(test)]
mod fixtures;
pub mod wording;

use super::catalog::Catalog;
use crate::schedule::Schedule;

/// Renders a projection snapshot as a Lark card for one project's catalog.
#[derive(Clone, Copy)]
pub struct CardRenderer<'a> {
    catalog: &'a Catalog,
    schedule: &'a Schedule,
}

impl<'a> CardRenderer<'a> {
    pub fn new(catalog: &'a Catalog, schedule: &'a Schedule) -> Self {
        Self { catalog, schedule }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Value, json};

    use super::CardRenderer;
    use super::elements::{CARD_LIMIT, TAG_LIMIT, size, tags};
    use super::fixtures::{schedule, snapshot};
    use crate::board::catalog::{Catalog, CatalogConfig, Section, TaskSpec};
    use crate::projects::yslzm::Yslzm;
    use crate::projects::yslzm::demo::{Stage, demo_snapshot};
    use crate::projects::{Options, Project};

    fn walk<'a>(node: &'a Value, visit: &mut impl FnMut(&'a Value)) {
        match node {
            Value::Object(map) => {
                visit(node);
                for value in map.values() {
                    walk(value, visit);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, visit);
                }
            }
            _ => {}
        }
    }

    fn is_valid_element_id(ident: &str) -> bool {
        let bytes = ident.as_bytes();
        (1..=20).contains(&bytes.len())
            && bytes[0].is_ascii_alphabetic()
            && bytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    }

    fn is_valid_lark_spacing(text: &str) -> bool {
        let is_px = |part: &str| {
            let Some(num) = part.strip_suffix("px") else {
                return false;
            };
            let digits = num.strip_prefix('-').unwrap_or(num);
            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
        };
        let parts: Vec<&str> = text.split(' ').collect();
        matches!(parts.len(), 1 | 4) && parts.into_iter().all(is_px)
    }

    #[test]
    fn element_ids_are_valid_and_unique() {
        let project = Yslzm::new(&Options::default());
        let snap = demo_snapshot(project.setup(), Stage::Finished);
        let card = project.setup().renderer().render(&snap, None).unwrap();
        let mut ids = Vec::new();
        let mut seen = BTreeSet::new();
        let mut element_tags = BTreeSet::new();
        walk(&card["body"]["elements"], &mut |node| {
            if let Some(ident) = node.get("element_id").and_then(Value::as_str) {
                ids.push(ident.to_owned());
                assert!(
                    seen.insert(ident.to_owned()),
                    "duplicate element_id: {ident}"
                );
                assert!(is_valid_element_id(ident), "invalid element_id: {ident}");
            }
            if let Some(tag) = node.get("tag").and_then(Value::as_str) {
                if matches!(tag, "markdown" | "collapsible_panel" | "div" | "checker") {
                    element_tags.insert(tag.to_owned());
                }
            }
        });
        assert!(!ids.is_empty());
        assert!(!element_tags.contains("checker"));
        assert!(element_tags.is_subset(&BTreeSet::from([
            "markdown".to_owned(),
            "collapsible_panel".to_owned(),
            "div".to_owned(),
        ])));
    }

    #[test]
    fn spacing_uses_only_forms_lark_accepts() {
        let project = Yslzm::new(&Options::default());
        let mut found = Vec::new();
        for stage in [Stage::Running, Stage::Finished, Stage::Done] {
            let snap = demo_snapshot(project.setup(), stage);
            let card = project.setup().renderer().render(&snap, None).unwrap();
            walk(&card, &mut |node| {
                if let Some(map) = node.as_object() {
                    for key in ["padding", "margin"] {
                        if let Some(value) = map.get(key) {
                            let text = value.as_str().expect("spacing is a string");
                            found.push(text.to_owned());
                            assert!(is_valid_lark_spacing(text), "invalid Lark {key}: {text:?}");
                        }
                    }
                }
            });
        }
        assert!(!found.is_empty());
    }

    #[test]
    fn verdicts_match_what_the_card_counts() {
        let project = Yslzm::new(&Options::default());
        let snap = snapshot(
            json!([
                {"task_id": "astrology", "status": "complete"},
                {"task_id": "bear", "status": "waiting", "reason": "quota_cap"},
                {"task_id": "arena", "status": "incomplete"},
                {"task_id": "red_dots", "status": "unsupported"},
            ]),
            json!({}),
        );
        let verdicts = project.setup().renderer().verdicts(&snap);
        assert_eq!(
            json!(verdicts),
            json!({"astrology": 1, "bear": 1, "arena": 0, "red_dots": -1})
        );
    }

    #[test]
    fn long_card_drops_icons_from_finished_lines_first() {
        let keys: Vec<String> = (0..80).map(|i| format!("job{i:03}")).collect();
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
            .enumerate()
            .map(|(index, key)| {
                let status = if index >= 30 {
                    "complete"
                } else {
                    "incomplete"
                };
                json!({"task_id": key, "status": status})
            })
            .collect();
        let board = snapshot(json!(tasks), json!({}));
        let card = CardRenderer::new(&catalog, &schedule)
            .render(&board, None)
            .unwrap();
        assert!(tags(&card) <= TAG_LIMIT && size(&card) <= CARD_LIMIT);
        let content = card.to_string();
        assert_eq!(content.matches("ellipse_outlined").count(), 30);
        assert_eq!(content.matches("\"✓ ").count(), 50);
        assert!(!content.contains("yes_outlined"));
    }
}
