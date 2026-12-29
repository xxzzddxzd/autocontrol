//! The card's building blocks: Lark elements, inline markup and the limits a card must keep.

use std::fmt::Display;

use serde_json::{Map, Value, json};

/// One reported row, as the snapshot holds it.
pub type Row = Map<String, Value>;

/// A library icon: its token and colour.
pub type Icon = (&'static str, &'static str);

pub const CARD_LIMIT: usize = 28 * 1024;
/// Lark card JSON 2.0 takes at most 200 elements or components per card, and every node with a
/// tag counts (text, icons, panels). Keep a margin below it.
pub const TAG_LIMIT: usize = 190;

/// The full-width space between a title and what follows it.
pub const GAP: &str = "　";

pub const PENDING_ICON: Icon = ("ellipse_outlined", "grey");
pub const RUNNING_ICON: Icon = ("loading_outlined", "blue");
pub const DONE_ICON: Icon = ("yes_outlined", "green");
pub const FAILED_ICON: Icon = ("warning_outlined", "red");
pub const UNKNOWN_ICON: Icon = ("maybe_outlined", "orange");
/// A waiting item of a recurring phase (one that runs at its own times).
pub const RECURRING_ICON: Icon = ("time_outlined", "grey");

pub fn icon((token, color): Icon) -> Value {
    json!({"tag": "standard_icon", "token": token, "color": color})
}

fn sized(content: String, text_size: &str) -> Value {
    json!({"tag": "markdown", "content": content, "text_size": text_size, "margin": "0px"})
}

pub fn markdown(content: String) -> Value {
    sized(content, "normal")
}

pub fn small(content: String) -> Value {
    sized(content, "notation")
}

/// One line led by a read-only status icon.
pub fn marked(content: String, icon: Value) -> Value {
    json!({
        "tag": "div",
        "text": {"tag": "lark_md", "content": content},
        "icon": icon,
        "margin": "0px",
    })
}

pub fn panel(ident: &str, header: &str, elements: Vec<Value>, expanded: bool) -> Value {
    json!({
        "tag": "collapsible_panel",
        "element_id": ident.chars().take(20).collect::<String>(),
        "expanded": expanded,
        "padding": "0px 0px 4px 0px",
        "vertical_spacing": "6px",
        "header": {
            "title": {"tag": "markdown", "content": header},
            "vertical_align": "center",
            // Lark rejects the two-value form here ("invalid panel header padding").
            "padding": "4px 0px 4px 0px",
            "icon": {
                "tag": "standard_icon",
                "token": "down-small-ccm_outlined",
                "color": "grey",
                "size": "16px 16px",
            },
            "icon_position": "right",
            "icon_expanded_angle": -180,
        },
        "elements": elements,
    })
}

pub fn font(words: impl Display, color: &str) -> String {
    format!("<font color='{color}'>{words}</font>")
}

/// The parts that follow a title, or nothing.
pub fn joined(parts: &[String]) -> String {
    if parts.is_empty() {
        return String::new();
    }
    format!("{GAP}{}", parts.join(&font(" · ", "grey")))
}

/// Titles and reasons come from fixed catalogs; keep markup out regardless.
pub fn clean(words: &str) -> String {
    words
        .chars()
        .filter(|ch| !matches!(ch, '<' | '>' | '*' | '~' | '`' | '[' | ']'))
        .collect()
}

/// Name a few items in full; a longer list as its first three and a count.
pub fn named(titles: &[&str]) -> String {
    if titles.len() <= 3 {
        titles.join("、")
    } else {
        format!("{} 等 {} 项", titles[..3].join("、"), titles.len())
    }
}

/// The name of the `{count_key}` field `words` starts with.
pub fn count_field(words: &str) -> Option<&str> {
    let rest = words.strip_prefix('{')?;
    let name = &rest[..rest.find('}')?];
    let valid = name.len() <= 48
        && name.starts_with(|ch: char| ch.is_ascii_lowercase())
        && name
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'_');
    valid.then_some(name)
}

/// A manifest row text (`done_text`/`progress_text`) filled from the row's counts. Nothing unless
/// every field it names was reported as a whole number, so the row then looks as it would
/// without the text.
pub fn filled(template: Option<&str>, row: &Row) -> Option<String> {
    let counts = row.get("counts")?.as_object()?;
    let mut rest = template?;
    let mut shown = String::new();
    while let Some(start) = rest.find('{') {
        shown.push_str(&rest[..start]);
        rest = &rest[start..];
        if let Some(name) = count_field(rest) {
            shown.push_str(&number(counts.get(name))?.to_string());
            rest = &rest[name.len() + 2..];
        } else {
            shown.push('{');
            rest = &rest[1..];
        }
    }
    shown.push_str(rest);
    Some(clean(&shown)).filter(|shown| !shown.is_empty())
}

/// The elements and components Lark counts towards its per-card limit.
pub fn tags(card: &Value) -> usize {
    match card {
        Value::Object(fields) => {
            usize::from(fields.contains_key("tag")) + fields.values().map(tags).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(tags).sum(),
        _ => 0,
    }
}

/// The card's size in bytes as Lark receives it.
pub fn size(card: &Value) -> usize {
    card.to_string().len()
}

/// Merge each run of plain markdown lines with the same look into one block.
pub fn pack(node: Value) -> Value {
    match node {
        Value::Object(fields) => fields
            .into_iter()
            .map(|(key, value)| (key, pack(value)))
            .collect(),
        Value::Array(items) => {
            let mut packed: Vec<Value> = Vec::with_capacity(items.len());
            for item in items.into_iter().map(pack) {
                match packed.last_mut() {
                    Some(last) if same_look(last, &item) => {
                        let both = format!("{}\n{}", content(last), content(&item));
                        last["content"] = Value::String(both);
                    }
                    _ => packed.push(item),
                }
            }
            Value::Array(packed)
        }
        other => other,
    }
}

fn content(node: &Value) -> &str {
    node["content"].as_str().unwrap_or_default()
}

fn same_look(one: &Value, other: &Value) -> bool {
    let plain = |node: &Value| {
        node.get("tag").and_then(Value::as_str) == Some("markdown")
            && node.as_object().is_some_and(|fields| {
                fields
                    .keys()
                    .all(|key| matches!(key.as_str(), "tag" | "content" | "text_size" | "margin"))
            })
    };
    plain(one)
        && plain(other)
        && one.get("text_size") == other.get("text_size")
        && one.get("margin") == other.get("margin")
}

pub fn text<'v>(source: &'v Row, field: &str) -> Option<&'v str> {
    source.get(field).and_then(Value::as_str)
}

pub fn list<'v>(source: &'v Row, field: &str) -> &'v [Value] {
    source
        .get(field)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

pub fn number(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_texts_are_filled_only_when_every_count_was_reported() {
        let fill = |template: &str, counts: Value| {
            let row = json!({"counts": counts});
            filled(Some(template), row.as_object().unwrap())
        };
        let shown = fill("共 {fed} 只，剩 {left_2}", json!({"fed": 6, "left_2": 0}));
        assert_eq!(shown.as_deref(), Some("共 6 只，剩 0"));
        assert_eq!(fill("共 {fed} 只", json!({"left": 6})), None);
        assert_eq!(fill("共 {fed} 只", json!({"fed": -1})), None);
        // Braces that name no field stay.
        let shown = fill("{X} {a{fed}", json!({"fed": 6}));
        assert_eq!(shown.as_deref(), Some("{X} {a6"));
        assert_eq!(fill("", json!({})), None);
        assert_eq!(filled(Some("共 {fed} 只"), &Row::new()), None);
    }

    #[test]
    fn count_fields_are_lowercase_names() {
        assert_eq!(count_field("{fed_2} 只"), Some("fed_2"));
        for words in ["{2fed}", "{fed", "{}", "fed}", "{Fed}"] {
            assert_eq!(count_field(words), None, "{words}");
        }
        let longest = "a".repeat(48);
        assert_eq!(count_field(&format!("{{{longest}}}")), Some(&*longest));
        assert_eq!(count_field(&format!("{{{longest}a}}")), None);
    }

    #[test]
    fn long_lists_are_named_by_their_first_three() {
        assert_eq!(named(&["甲", "乙", "丙"]), "甲、乙、丙");
        assert_eq!(named(&["甲", "乙", "丙", "丁"]), "甲、乙、丙 等 4 项");
    }

    #[test]
    fn only_neighbouring_lines_of_one_look_are_merged() {
        let line = |words: &str| markdown(words.to_owned());
        let mut running = line("d");
        running["element_id"] = json!("running_now");
        let card =
            json!({"elements": [line("a"), line("b"), small("c".to_owned()), running, line("e")]});
        assert_eq!(tags(&card), 5);
        let packed = pack(card);
        assert_eq!(tags(&packed), 4);
        assert_eq!(packed["elements"][0], line("a\nb"));
        assert_eq!(packed["elements"][3], line("e"));
    }

    #[test]
    fn a_panel_counts_its_header_and_keeps_its_id_short() {
        let drawn = panel("sec_a_very_long_section_key", "x", Vec::new(), true);
        assert_eq!(drawn["element_id"], "sec_a_very_long_sect");
        assert_eq!(tags(&drawn), 3); // the panel, its title and its arrow
        // Bytes, not characters.
        assert_eq!(size(&json!("错")), 5);
    }
}
