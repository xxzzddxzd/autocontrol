//! HTML for the web board: the overview, one project's day, the members and short messages.
//!
//! Port of `autocontrol/dashboard/pages.py`. A card is drawn from the same card JSON the Lark bot
//! uses, so the board reads like the card. Pages are self-contained: no external scripts, styles
//! or fonts.

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde_json::Value;

use super::people::{NAMELESS, Request, Status};
use crate::board::preview::escape;

const STYLE: &str = include_str!("board.css");
const REFRESH: &str = include_str!("refresh.js");
const COLORS: [&str; 7] = [
    "grey", "red", "blue", "green", "orange", "wathet", "neutral",
];
const HEADS: [&str; 6] = ["blue", "green", "orange", "red", "wathet", "grey"];
const WEEKDAYS: [char; 7] = ['一', '二', '三', '四', '五', '六', '日'];

/// One project's day as the pages show it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Board {
    pub name: String,
    pub title: String,
    /// `YYYY-MM-DD`, like the other days.
    pub day: Option<String>,
    pub today: Option<String>,
    /// Days with a card, newest first.
    pub days: Vec<String>,
    pub card: Option<Value>,
    pub error: Option<String>,
    /// Finished tasks and all tasks.
    pub progress: Option<(usize, usize)>,
}

/// One round in a project's list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Round {
    /// When it began, as shown.
    pub when: String,
    pub mode: String,
    pub status: String,
    pub code: Option<i64>,
    pub duration_ms: i64,
    pub phases: i64,
}

/// Someone on the allow list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub open_id: String,
    pub name: String,
}

fn content(value: &Value) -> &str {
    value["content"].as_str().unwrap_or_default()
}

fn is_on(value: &Value) -> bool {
    value.as_bool() == Some(true)
}

/// A text or number worth showing; `None` for nothing, an empty text and zero.
fn shown(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) if number.as_f64() != Some(0.0) => Some(number.to_string()),
        _ => None,
    }
}

fn color(name: &Value) -> String {
    match name.as_str().filter(|name| COLORS.contains(name)) {
        Some(name) => format!(" c-{name}"),
        None => String::new(),
    }
}

/// The colour, the text and what follows of a font mark, after its `&lt;font color=`.
fn font(text: &str) -> Option<(&str, &str, &str)> {
    let quote = |text| {
        ["&#x27;", "&quot;"]
            .iter()
            .find_map(|mark| str::strip_prefix(text, mark))
    };
    let text = quote(text)?;
    let end = text.find(|letter: char| !letter.is_ascii_lowercase())?;
    let (name, text) = text.split_at(end);
    let text = quote(text)?.strip_prefix("&gt;")?;
    let (inside, rest) = text.split_once("&lt;/font&gt;")?;
    (!name.is_empty()).then_some((name, inside, rest))
}

fn fonts(html: &str) -> String {
    const OPEN: &str = "&lt;font color=";
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(OPEN) {
        let after = &rest[at + OPEN.len()..];
        if let Some((name, inside, tail)) = font(after) {
            out.push_str(&rest[..at]);
            if COLORS.contains(&name) {
                out.push_str(&format!(r#"<span class="c-{name}">{inside}</span>"#));
            } else {
                out.push_str(inside);
            }
            rest = tail;
        } else {
            out.push_str(&rest[..at + OPEN.len()]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Turn text between two marks on one line into an element.
fn marked(text: &str, mark: &str, tag: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(mark) {
        let after = &rest[at + mark.len()..];
        let line = after.split('\n').next().unwrap_or_default();
        // At least one character stands between the marks.
        let first = line.chars().next().map_or(0, char::len_utf8);
        match line[first..].find(mark) {
            Some(end) => {
                let end = first + end;
                out.push_str(&rest[..at]);
                out.push_str(&format!("<{tag}>{}</{tag}>", &line[..end]));
                rest = &after[end + mark.len()..];
            }
            None => {
                out.push_str(&rest[..=at]);
                rest = &rest[at + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Lark markdown as the card uses it: font colours, `**bold**`, `~~strike~~` and line breaks.
fn inline(text: &str) -> String {
    let html = fonts(&escape(text));
    marked(&marked(&html, "**", "b"), "~~", "s").replace('\n', "<br>")
}

/// An icon's glyph and shape.
fn icon(token: Option<&str>) -> (&'static str, &'static str) {
    match token {
        Some("ellipse_outlined") => ("", " ring"),
        Some("yes_outlined") => ("✓", " ring"),
        Some("warning_outlined") => ("!", " ring"),
        Some("maybe_outlined") => ("?", " ring"),
        Some("time_outlined") => ("", " ring clock"),
        Some("record_outlined") => ("●", ""),
        Some("succeed_filled") => ("✓", ""),
        Some("error_filled") => ("✕", ""),
        Some("warning-hollow_filled") => ("!", ""),
        _ => ("•", ""),
    }
}

fn elements_html(elements: &Value) -> String {
    elements
        .as_array()
        .into_iter()
        .flatten()
        .map(element_html)
        .collect()
}

fn element_html(element: &Value) -> String {
    let text = || inline(content(&element["text"]));
    match element["tag"].as_str() {
        Some("markdown") => {
            let small = element["text_size"].as_str() == Some("notation");
            let margin = element["margin"].as_str().unwrap_or_default();
            format!(
                r#"<div class="md{}{}">{}</div>"#,
                if small { " small" } else { "" },
                if margin.ends_with("24px") {
                    " indent"
                } else {
                    ""
                },
                inline(content(element))
            )
        }
        Some("checker") => {
            let (done, tick) = if is_on(&element["checked"]) {
                (" done", "✓")
            } else {
                ("", "")
            };
            format!(
                r#"<div class="todo{done}"><span class="box">{tick}</span><span class="text">{}</span></div>"#,
                text()
            )
        }
        Some("div") => {
            let shape = &element["icon"];
            let token = shape["token"].as_str();
            let spins = shape["tag"].as_str() == Some("custom_icon");
            let mark = if spins || token == Some("loading_outlined") {
                r#"<span class="mark ring spin"></span>"#.to_owned()
            } else {
                let (glyph, form) = icon(token);
                let color = color(&shape["color"]);
                format!(r#"<span class="mark{form}{color}">{glyph}</span>"#)
            };
            format!(
                r#"<div class="todo">{mark}<span class="text">{}</span></div>"#,
                text()
            )
        }
        Some("collapsible_panel") => format!(
            r#"<details data-key="{}"{}><summary><span class="t">{}</span></summary><div class="panel">{}</div></details>"#,
            escape(element["element_id"].as_str().unwrap_or_default()),
            if is_on(&element["expanded"]) {
                " open"
            } else {
                ""
            },
            inline(content(&element["header"]["title"])),
            elements_html(&element["elements"])
        ),
        _ => String::new(),
    }
}

fn template(card: &Value) -> String {
    let name = card["header"]["template"].as_str();
    match name.filter(|name| HEADS.contains(name)) {
        Some(name) => format!(" h-{name}"),
        None => String::new(),
    }
}

/// The header's tags, without those `skip` already says.
fn tags(card: &Value, skip: &str) -> String {
    card["header"]["text_tag_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| {
            let text = content(&tag["text"]);
            (!text.is_empty() && !skip.contains(text)).then(|| {
                let color = color(&tag["color"]);
                format!(r#"<span class="tag{color}">{}</span>"#, escape(text))
            })
        })
        .collect()
}

pub fn card_html(card: &Value) -> String {
    let header = &card["header"];
    format!(
        r#"<div class="card"><div class="head{}"><h1>{}{}</h1><p>{}</p></div><div class="body">{}</div></div>"#,
        template(card),
        escape(content(&header["title"])),
        tags(card, ""),
        escape(content(&header["subtitle"])),
        elements_html(&card["body"]["elements"])
    )
}

fn day_label(day: Option<&str>) -> String {
    let day = day.unwrap_or_default();
    let date = Some(day)
        .filter(|day| day.len() == 10)
        .and_then(|day| day.parse::<Date>().ok())
        .filter(|date| date.year() > 0);
    match date {
        Some(date) => {
            let index = date.weekday().to_monday_zero_offset().unsigned_abs();
            let weekday = WEEKDAYS[usize::from(index)];
            format!("{}月{}日 周{weekday}", date.month(), date.day())
        }
        None => escape(day),
    }
}

/// What surrounds a page's main part.
#[derive(Debug, Clone, Copy, Default)]
pub struct Frame<'a> {
    pub title: &'a str,
    /// The nonce of the page's script.
    pub nonce: &'a str,
    /// The time of the page; without one it does not refresh itself.
    pub stamp: &'a str,
    /// The console's state, when the page shows it.
    pub console: Option<&'a Value>,
    pub user: Option<&'a str>,
    /// HTML above the main part.
    pub note: &'a str,
    pub admin: bool,
}

/// A whole page; `main` is also what an automatic refresh swaps in.
pub fn page(main: &str, frame: &Frame<'_>) -> String {
    let pill = match frame.console {
        Some(console) if is_on(&console["running"]) => r#"<span class="pill ok">总控运行中</span>"#,
        Some(_) => r#"<span class="pill bad">总控未运行</span>"#,
        None => "",
    };
    let (mut meta, mut script) = (String::new(), String::new());
    if !frame.stamp.is_empty() {
        meta = format!(
            r#"<div class="meta">更新于 <span id="stamp">{}</span> · 每 30 秒自动刷新</div>"#,
            escape(frame.stamp)
        );
        script = format!(
            r#"<script nonce="{}">
{REFRESH}</script>"#,
            frame.nonce
        );
    }
    let members = if frame.admin {
        r#" · <a href="/admin">成员</a>"#
    } else {
        ""
    };
    let foot = frame.user.map_or_else(String::new, |user| {
        format!(
            r#"<div class="foot">已登录：{}{members} · <a href="/logout">退出</a></div>"#,
            escape(user)
        )
    });
    let title = escape(frame.title);
    let note = frame.note;
    format!(
        r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<meta name="referrer" content="no-referrer">
<title>{title}</title><style>
{STYLE}</style></head>
<body><div class="wrap"><div class="top"><a class="brand" href="/" style="color:inherit">自动执行看板</a>{pill}</div>
{meta}{note}<main id="main">{main}</main>{foot}</div>{script}</body></html>
"#
    )
}

/// What a scheduler's state means when it is not simply running.
fn slot_state(state: &Value) -> Option<&'static str> {
    Some(match state.as_str()? {
        "restarting" => "调度重启中",
        "stopped" => "调度已停止",
        "stopping" => "调度停止中",
        "disabled" => "已停用",
        "invalid" => "清单无效",
        "elsewhere" => "调度在总控外运行",
        "start_failed" => "调度启动失败",
        "pending" => "等待启动",
        _ => return None,
    })
}

/// One row per project: its card's summary, colour and tags.
pub fn overview_main(boards: &[Board], console: &Value) -> String {
    if boards.is_empty() {
        return r#"<div class="empty">登记表里还没有项目。</div>"#.to_owned();
    }
    let rows: String = boards
        .iter()
        .map(|board| project_row(board, console))
        .collect();
    format!(r#"<div class="list">{rows}</div>"#)
}

fn project_row(board: &Board, console: &Value) -> String {
    let slot = &console["projects"][board.name.as_str()];
    let mut warnings = Vec::new();
    if is_on(&console["running"]) {
        warnings.extend(slot_state(&slot["state"]).map(str::to_owned));
    }
    warnings.extend(shown(&slot["problem"]).map(|problem| format!("问题：{problem}")));
    warnings.extend(board.error.clone());
    let warn = if warnings.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="warn">{}</div>"#,
            escape(&warnings.join("；"))
        )
    };
    let day = if board.day == board.today {
        String::new()
    } else {
        day_label(board.day.as_deref())
    };
    let (summary, head, extra) = match &board.card {
        Some(card) => {
            let summary = content(&card["config"]["summary"]);
            // The header tags mostly repeat the summary line; keep only what it lacks.
            (summary, template(card), tags(card, summary))
        }
        None => ("今天还没有卡片", String::new(), String::new()),
    };
    let tags = if extra.is_empty() {
        extra
    } else {
        format!(r#"<div class="tags">{extra}</div>"#)
    };
    let bar = match board.progress {
        Some((done, total)) if total > 0 => {
            let share = (100.0 * done as f64 / total as f64).round_ties_even();
            format!(r#"<div class="bar"><i style="width:{share:.0}%"></i></div>"#)
        }
        _ => String::new(),
    };
    format!(
        r#"<a class="proj{head}" href="/p/{}"><div class="r1"><span class="name">{}</span><span class="day">{day}</span></div><div class="sum">{}</div>{bar}{tags}{warn}</a>"#,
        escape(&board.name),
        escape(&board.title),
        escape(summary)
    )
}

fn round_row(round: &Round) -> String {
    let failure = round.code.filter(|code| *code != 0);
    let status = round.status.as_str();
    let bad = !matches!(status, "finished" | "observed") || failure.is_some();
    let result = match (status, failure) {
        ("finished", Some(_)) => "跑完，有阶段失败".to_owned(),
        _ => {
            let result = match status {
                "finished" => "完成".to_owned(),
                "observed" => "读取完成".to_owned(),
                "failed" => "失败".to_owned(),
                "busy" => "跳过（正忙）".to_owned(),
                "timeout" => "超时".to_owned(),
                "interrupted" => "中断".to_owned(),
                other => escape(other),
            };
            match failure {
                Some(code) => format!("{result}（退出码 {code}）"),
                None => result,
            }
        }
    };
    let seconds = round.duration_ms.div_euclid(1000);
    let duration = if seconds >= 60 {
        format!("{} 分 {} 秒", seconds / 60, seconds % 60)
    } else {
        format!("{seconds} 秒")
    };
    let mode = match round.mode.as_str() {
        "observe" => "只读读取".to_owned(),
        "execute" => "执行".to_owned(),
        other => escape(other),
    };
    let phases = match round.phases {
        0 => String::new(),
        count => format!(" · {count} 个阶段"),
    };
    format!(
        r#"<li><span class="when">{}</span><span class="what">{mode}{phases} · <span class="{}">{result}</span></span><span class="dur">{duration}</span></li>"#,
        escape(&round.when),
        if bad { "bad" } else { "" }
    )
}

/// The links to the days before and after.
fn day_links(board: &Board) -> String {
    let name = escape(&board.name);
    let day = board.day.as_deref();
    let short = |day: &str| escape(day.get(5..).unwrap_or_default());
    let nothing = || "<span></span>".to_owned();
    let is_older = |other: &&String| day.is_some_and(|day| other.as_str() < day);
    let is_newer = |other: &&String| day.is_some_and(|day| other.as_str() > day);
    let older = board
        .days
        .iter()
        .find(is_older)
        .map_or_else(nothing, |day| {
            format!(
                r#"<a href="/p/{name}?day={}">‹ {}</a>"#,
                escape(day),
                short(day)
            )
        });
    let newer = board
        .days
        .iter()
        .rev()
        .find(is_newer)
        .map_or_else(nothing, |day| {
            let query = if board.today.as_ref() == Some(day) {
                String::new()
            } else {
                format!("?day={}", escape(day))
            };
            format!(r#"<a href="/p/{name}{query}">{} ›</a>"#, short(day))
        });
    format!(
        r#"<div class="days">{older}<span class="gap"></span><span class="now">{}</span><span class="gap"></span>{newer}</div>"#,
        day_label(day)
    )
}

fn process_section(slot: &Value) -> String {
    let state = slot_state(&slot["state"]).map_or_else(
        || match shown(&slot["state"]).as_deref() {
            Some("running") => "调度运行中".to_owned(),
            Some(other) => other.to_owned(),
            None => "—".to_owned(),
        },
        str::to_owned,
    );
    let mut facts = vec![state];
    facts.extend(shown(&slot["pid"]).map(|pid| format!("pid {pid}")));
    facts.extend(shown(&slot["started_at"]).map(|when| format!("启动于 {when}")));
    facts.extend(shown(&slot["restarts"]).map(|count| format!("异常退出 {count} 次")));
    let mut lines = vec![escape(&facts.join(" · "))];
    lines.extend(shown(&slot["problem"]).map(|text| format!("问题：{}", escape(&text))));
    lines.extend(shown(&slot["pending"]).map(|text| format!("待加载：{}", escape(&text))));
    format!(
        r#"<div class="section"><h2>调度进程</h2><div class="kv">{}</div></div>"#,
        lines.join("<br>")
    )
}

/// One project's day: the card, then its recent rounds, process and log (oldest line first).
pub fn project_main(
    board: &Board,
    rounds: &[Round],
    log: &[String],
    slot: Option<&Value>,
) -> String {
    let mut out = r#"<div class="crumbs"><a href="/">‹ 全部项目</a></div>"#.to_owned();
    out.push_str(&day_links(board));
    out.push_str(&match (&board.card, &board.error) {
        (Some(card), _) => card_html(card),
        (None, Some(error)) => format!(
            r#"<div class="section"><div class="warn">{}</div></div>"#,
            escape(error)
        ),
        (None, None) => r#"<div class="section empty">这一天还没有卡片。</div>"#.to_owned(),
    });
    if !rounds.is_empty() {
        let rows: String = rounds.iter().map(round_row).collect();
        out.push_str(&format!(
            r#"<div class="section"><h2>最近几轮</h2><ul class="rounds">{rows}</ul></div>"#
        ));
    }
    let slot = slot.filter(|slot| slot.as_object().is_some_and(|slot| !slot.is_empty()));
    if let Some(slot) = slot {
        out.push_str(&process_section(slot));
    }
    if !log.is_empty() {
        let lines: Vec<&str> = log.iter().rev().map(String::as_str).collect();
        out.push_str(&format!(
            r#"<div class="section"><h2>调度日志（新的在上）</h2><pre class="log">{}</pre></div>"#,
            escape(&lines.join("\n"))
        ));
    }
    out
}

fn form(action: &str, fields: &[(&str, &str)], label: &str, kind: &str, csrf: &str) -> String {
    let hidden: String = fields
        .iter()
        .chain(&[("csrf", csrf)])
        .map(|(key, value)| {
            format!(
                r#"<input type="hidden" name="{}" value="{}">"#,
                escape(key),
                escape(value)
            )
        })
        .collect();
    format!(
        r#"<form class="inline" method="post" action="{}">{hidden}<button class="btn small {kind}" type="submit">{}</button></form>"#,
        escape(action),
        escape(label)
    )
}

/// Epoch seconds as `MM-DD HH:MM`; empty when there is no such time.
pub(super) fn when(stamp: Option<f64>, tz: &TimeZone) -> String {
    stamp
        .filter(|stamp| stamp.is_finite())
        .and_then(|stamp| Timestamp::from_second(stamp.floor() as i64).ok())
        .map(|time| {
            let time = time.to_zoned_datetime(tz.clone());
            time.strftime("%m-%d %H:%M").to_string()
        })
        .unwrap_or_default()
}

fn name_of(item: &Request) -> &str {
    if item.name.is_empty() {
        NAMELESS
    } else {
        &item.name
    }
}

/// One button that decides a request.
fn decide_form(item: &Request, approve: bool, label: &str, kind: &str, csrf: &str) -> String {
    let verb = if approve { "approve" } else { "deny" };
    let action = format!("/admin/requests/{}", item.id);
    form(&action, &[("do", verb)], label, kind, csrf)
}

fn people_section(title: &str, rows: &str) -> String {
    format!(r#"<div class="section"><h2>{title}</h2><ul class="people">{rows}</ul></div>"#)
}

/// The owner's page: pending requests first, then everyone who may look.
pub fn members_main(
    owner: Option<&str>,
    allowed: &[Member],
    requests: &[Request],
    notify: bool,
    csrf: &str,
    tz: &TimeZone,
) -> String {
    let row = |item: &Request, label: &str, time: Option<f64>, forms: &str| {
        format!(
            r#"<li><span class="who">{}<br><span class="when">{label} {}</span></span>{forms}</li>"#,
            escape(name_of(item)),
            when(time, tz)
        )
    };
    let with = |status: Status| requests.iter().filter(move |item| item.status == status);
    let mut out = r#"<div class="crumbs"><a href="/">‹ 全部项目</a></div>"#.to_owned();
    let pending: String = with(Status::Pending)
        .map(|item| {
            let asked = if item.last == 0.0 {
                item.asked
            } else {
                item.last
            };
            let forms = decide_form(item, true, "批准", "", csrf)
                + &decide_form(item, false, "拒绝", "ghost", csrf);
            row(item, "申请于", Some(asked), &forms)
        })
        .collect();
    if !pending.is_empty() {
        out.push_str(&people_section("待批准", &pending));
    }
    let mut rows = format!(
        r#"<li><span class="who">{}</span><span class="when">管理员</span></li>"#,
        escape(owner.filter(|name| !name.is_empty()).unwrap_or("管理员"))
    );
    for person in allowed {
        let fields = [("do", "remove"), ("open_id", person.open_id.as_str())];
        rows.push_str(&format!(
            r#"<li><span class="who">{}</span>{}</li>"#,
            escape(&person.name),
            form("/admin/people", &fields, "移出", "ghost", csrf)
        ));
    }
    out.push_str(&people_section("能查看看板的人", &rows));
    let denied: String = with(Status::Denied)
        .map(|item| {
            let forms = decide_form(item, true, "改为批准", "ghost", csrf);
            row(item, "拒绝于", item.decided, &forms)
        })
        .collect();
    if !denied.is_empty() {
        out.push_str(&people_section("已拒绝", &denied));
    }
    let tip = if notify {
        "有人申请时，群机器人会在飞书里提醒你。"
    } else {
        "还没配置群机器人提醒：有人申请时只会出现在这一页（配置：autocontrol dashboard webhook）。"
    };
    out.push_str(&format!(
        r#"<div class="note" style="margin-top:12px">{tip}</div>"#
    ));
    out
}

/// One request from a card button: confirm with a tap (the link alone changes nothing).
pub fn confirm_main(item: &Request, approve: bool, csrf: &str) -> String {
    let name = escape(name_of(item));
    let done = match item.status {
        Status::Approved => Some("已经批准过了"),
        Status::Denied if !approve => Some("已经拒绝过了"),
        _ => None,
    };
    if let Some(done) = done {
        return format!(
            r#"<div class="section"><h2>{name}</h2><p class="kv">{done}。</p><div class="actions"><a class="btn ghost" href="/admin">成员管理</a></div></div>"#
        );
    }
    let (question, button) = if approve {
        (
            format!("让 {name} 查看看板？"),
            decide_form(item, true, "批准", "", csrf),
        )
    } else {
        (
            format!("拒绝 {name} 的申请？"),
            decide_form(item, false, "拒绝", "danger", csrf),
        )
    };
    format!(
        r#"<div class="section"><h2>{question}</h2><p class="kv">批准后对方重新打开看板就能看到；以后随时可以在「成员」页移出。</p><div class="actions">{button}<a class="btn ghost small" href="/admin">去成员管理</a></div></div>"#
    )
}

/// A short page of its own, with at most one link and its label.
pub fn message(title: &str, lines: &[&str], link: Option<(&str, &str)>) -> String {
    let title = escape(title);
    let body: String = lines
        .iter()
        .map(|line| format!("<p>{}</p>", escape(line)))
        .collect();
    let button = link.map_or_else(String::new, |(link, label)| {
        format!(
            r#"<a class="btn" href="{}">{}</a>"#,
            escape(link),
            escape(label)
        )
    });
    format!(
        r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<title>{title}</title><style>
{STYLE}</style></head>
<body><div class="msg"><h1>{title}</h1>{body}{button}</div></body></html>
"#
    )
}

#[cfg(test)]
mod tests {
    use jiff::tz::offset;
    use serde_json::json;

    use super::*;

    fn request(status: Status) -> Request {
        Request {
            id: "request-1".to_owned(),
            open_id: "ou_other_0001".to_owned(),
            name: "<同事>".to_owned(),
            asked: 0.0,
            notified: None,
            status,
            decided: Some(60.0),
            last: 0.0,
        }
    }

    #[test]
    fn card_text_keeps_only_its_own_marks() {
        assert_eq!(
            inline("<font color='red'>**a**</font>\n~~b~~ <x>"),
            r#"<span class="c-red"><b>a</b></span><br><s>b</s> &lt;x&gt;"#
        );
        assert_eq!(inline(r#"<font color="pink">a</font>"#), "a");
        assert_eq!(inline("****"), "****");
        assert_eq!(inline("**a\nb**"), "**a<br>b**");
        assert_eq!(inline("***a**"), "<b>*a</b>");
    }

    #[test]
    fn a_project_row_says_what_is_wrong() {
        let board = Board {
            name: "alpha".to_owned(),
            title: "Alpha".to_owned(),
            day: Some("2026-11-24".to_owned()),
            today: Some("2026-11-25".to_owned()),
            card: Some(json!({
                "config": {"summary": {"content": "下次 21:15"}},
                "header": {"template": "blue", "text_tag_list": [
                    {"text": {"content": "下次"}}, {"text": {"content": "新"}, "color": "red"},
                ]},
            })),
            progress: Some((1, 8)),
            ..Board::default()
        };
        let console =
            json!({"running": true, "projects": {"alpha": {"state": "invalid", "problem": "<p>"}}});
        let html = overview_main(std::slice::from_ref(&board), &console);
        assert!(html.contains("清单无效；问题：&lt;p&gt;"));
        assert!(html.contains("11月24日 周二") && html.contains("width:12%"));
        assert!(html.contains(r#"<div class="tags"><span class="tag c-red">新</span></div>"#));
        assert!(!overview_main(&[board], &json!({"running": false})).contains("warn"));
    }

    #[test]
    fn a_day_links_to_its_neighbours() {
        let day = |day: &str| format!("2026-11-{day}");
        let board = Board {
            name: "alpha".to_owned(),
            day: Some(day("24")),
            today: Some(day("25")),
            days: ["25", "24", "22", "21"].map(day).to_vec(),
            ..Board::default()
        };
        let log = ["old".to_owned(), "<new>".to_owned()];
        let html = project_main(
            &board,
            &[],
            &log,
            Some(&json!({"state": "running", "pid": 7})),
        );
        assert!(html.contains(r#"<a href="/p/alpha?day=2026-11-22">‹ 11-22</a>"#));
        assert!(html.contains(r#"<a href="/p/alpha">11-25 ›</a>"#));
        assert!(html.contains("调度运行中 · pid 7") && html.contains("&lt;new&gt;\nold"));
    }

    #[test]
    fn a_request_is_decided_with_a_form() {
        let tz = TimeZone::fixed(offset(8));
        let requests = [request(Status::Pending), request(Status::Denied)];
        let html = members_main(None, &[], &requests, true, "token", &tz);
        assert!(html.contains("申请于 01-01 08:00") && html.contains("拒绝于 01-01 08:01"));
        assert!(html.contains(r#"name="csrf" value="token""#) && !html.contains("<同事>"));
        assert!(confirm_main(&requests[0], false, "token").contains(r#"value="deny""#));
        assert!(confirm_main(&requests[1], true, "token").contains(r#"value="approve""#));
        let done = confirm_main(&request(Status::Approved), true, "token");
        assert!(done.contains("已经批准过了") && !done.contains("<form"));
    }

    #[test]
    fn only_a_page_with_a_time_refreshes() {
        let mut frame = Frame {
            title: "<t>",
            nonce: "n1",
            ..Frame::default()
        };
        assert!(!page("main", &frame).contains("<script"));
        frame.stamp = "10:00:00";
        let html = page("main", &frame);
        assert!(html.contains(r#"<script nonce="n1">"#) && html.contains("&lt;t&gt;"));
    }
}
