//! Approximate HTML preview of a rendered card, for reviewing its layout offline.
//!
//! Port of `autocontrol/board/preview.py`. A development aid only: it understands the handful of
//! components the board uses and imitates their look. Lark itself remains the reference. An
//! element it does not know is shown as its JSON.

use serde_json::Value;

const NEUTRAL: &str = "#646a73";

fn color(name: &str) -> Option<&'static str> {
    Some(match name {
        "grey" => "#8f959e",
        "red" => "#f54a45",
        "blue" => "#3370ff",
        "green" => "#2ea121",
        "orange" => "#de7802",
        "wathet" => "#1b9be0",
        "neutral" => NEUTRAL,
        _ => return None,
    })
}

/// The background and the text colour of a header.
fn header_colors(template: &str) -> (&'static str, &'static str) {
    match template {
        "blue" => ("#e1eaff", "#245bdb"),
        "green" => ("#d9f5d6", "#237b19"),
        "orange" => ("#feead2", "#b26206"),
        "red" => ("#fde2e2", "#c02a26"),
        "wathet" => ("#e1f6fe", "#0f7bb5"),
        "grey" => ("#eff0f1", "#51565d"),
        _ => ("#ffffff", "#1f2329"),
    }
}

/// Text made safe for HTML, inside quotes too.
pub(crate) fn escape(text: &str) -> String {
    let mut html = String::with_capacity(text.len());
    for letter in text.chars() {
        match letter {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '"' => html.push_str("&quot;"),
            '\'' => html.push_str("&#x27;"),
            _ => html.push(letter),
        }
    }
    html
}

/// Lark's `<font color='red'>` in escaped text.
fn colored(html: &str) -> String {
    const OPEN: &str = "&lt;font color=&#x27;";
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        let found = after
            .split_once("&#x27;&gt;")
            .filter(|(name, _)| {
                !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_lowercase())
            })
            .and_then(|(name, tail)| {
                let (text, left) = tail.split_once("&lt;/font&gt;")?;
                Some((name, text, left))
            });
        if let Some((name, text, left)) = found {
            let shown = color(name).unwrap_or(name);
            out.push_str(&format!("<span style=\"color:{shown}\">{text}</span>"));
            rest = left;
        } else {
            out.push_str(OPEN);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Turn text between two signs on one line into an element.
fn paired(html: &str, sign: &str, tag: &str) -> String {
    let mut out = String::with_capacity(html.len());
    for line in html.split_inclusive('\n') {
        let mut rest = line;
        while let Some(start) = rest.find(sign) {
            let body = &rest[start + sign.len()..];
            // At least one character stands between the signs.
            let first = body.chars().next().map_or(0, char::len_utf8);
            let Some(end) = body[first..].find(sign).map(|at| at + first) else {
                break;
            };
            out.push_str(&rest[..start]);
            out.push_str(&format!("<{tag}>{}</{tag}>", &body[..end]));
            rest = &body[end + sign.len()..];
        }
        out.push_str(rest);
    }
    out
}

fn inline(text: &str) -> String {
    let html = colored(&escape(text));
    let html = paired(&html, "**", "b");
    paired(&html, "~~", "s").replace('\n', "<br>")
}

fn text_of(value: &Value) -> &str {
    value["content"].as_str().unwrap_or_default()
}

fn elements(value: &Value) -> String {
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(element)
        .collect()
}

fn element(element: &Value) -> String {
    match element["tag"].as_str() {
        Some("markdown") => {
            let size = if element["text_size"] == "notation" {
                "small"
            } else {
                ""
            };
            let margin = element["margin"].as_str().unwrap_or_default();
            let indent = if margin.ends_with("24px") {
                " indent"
            } else {
                ""
            };
            let text = inline(text_of(element));
            format!("<div class=\"md {size}{indent}\">{text}</div>")
        }
        Some("checker") => {
            let (done, mark) = if element["checked"] == true {
                (" done", "✓")
            } else {
                ("", "")
            };
            let text = inline(text_of(&element["text"]));
            format!(
                "<div class=\"todo{done}\"><span class=\"box\">{mark}</span>\
                 <span class=\"text\">{text}</span></div>"
            )
        }
        Some("div") => row(element),
        Some("collapsible_panel") => {
            let title = inline(text_of(&element["header"]["title"]));
            let inner = elements(&element["elements"]);
            let open = if element["expanded"] == true {
                " open"
            } else {
                ""
            };
            format!(
                "<details{open}><summary>{title}</summary>\
                 <div class=\"panel\">{inner}</div></details>"
            )
        }
        _ => format!("<pre>{}</pre>", escape(&element.to_string())),
    }
}

/// A task's row: an icon and a text.
fn row(element: &Value) -> String {
    let icon = &element["icon"];
    let token = icon["token"].as_str().unwrap_or_default();
    let text = inline(text_of(&element["text"]));
    if icon["tag"] == "custom_icon" || token == "loading_outlined" {
        // The uploaded spinner (or its static stand-in): a turning blue ring.
        return format!(
            "<div class=\"todo\"><span class=\"mark ring spin\"></span>\
             <span class=\"text\">{text}</span></div>"
        );
    }
    let (glyph, shape) = match token {
        "ellipse_outlined" => ("", " ring"),
        "yes_outlined" => ("✓", " ring"),
        "warning_outlined" => ("!", " ring"),
        "maybe_outlined" => ("?", " ring"),
        "time_outlined" => ("", " ring clock"),
        "record_outlined" => ("●", ""),
        "succeed_filled" => ("✓", ""),
        "error_filled" => ("✕", ""),
        "warning-hollow_filled" => ("!", ""),
        _ => ("•", ""),
    };
    let color = icon["color"].as_str().and_then(color).unwrap_or(NEUTRAL);
    format!(
        "<div class=\"todo\"><span class=\"mark{shape}\" \
         style=\"color:{color};border-color:{color}\">{glyph}</span>\
         <span class=\"text\">{text}</span></div>"
    )
}

/// The card as a web page of its own, with the default preview title.
pub fn card_html(card: &Value) -> String {
    card_html_with_title(card, "卡片预览")
}

/// The card as a web page of its own, with a custom escaped `<title>`.
pub fn card_html_with_title(card: &Value, page_title: &str) -> String {
    let header = &card["header"];
    let (background, foreground) = header_colors(header["template"].as_str().unwrap_or_default());
    let tags: String = header["text_tag_list"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tag| {
            let color = tag["color"].as_str().and_then(color).unwrap_or(NEUTRAL);
            let text = escape(text_of(&tag["text"]));
            format!(
                "<span class=\"tag\" style=\"color:{color};border-color:{color}\">{text}</span>"
            )
        })
        .collect();
    let page_title = escape(page_title);
    let title = escape(text_of(&header["title"]));
    let subtitle = escape(text_of(&header["subtitle"]));
    let body = elements(&card["body"]["elements"]);
    format!(
        r##"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{page_title}</title>
<style>
  body {{ margin: 0; padding: 24px 16px; background: #f2f3f5;
         font: 14px/1.6 -apple-system, "PingFang SC", "Helvetica Neue", sans-serif; color: #1f2329; }}
  .card {{ max-width: 420px; margin: 0 auto; background: #fff; border-radius: 10px;
           box-shadow: 0 1px 4px rgba(0,0,0,.08); overflow: hidden; }}
  .head {{ padding: 12px 16px 10px; background: {background}; color: {foreground}; }}
  .head h1 {{ margin: 0; font-size: 16px; font-weight: 600; display: flex; gap: 6px;
              align-items: center; flex-wrap: wrap; }}
  .head p {{ margin: 2px 0 0; font-size: 12px; opacity: .85; }}
  .tag {{ font-size: 11px; font-weight: 500; border: 1px solid; border-radius: 4px;
          padding: 0 5px; background: #fff; }}
  .body {{ padding: 8px 16px 12px; display: flex; flex-direction: column; gap: 8px; }}
  details summary {{ list-style: none; cursor: pointer; padding: 4px 0; display: flex; }}
  details > summary::after {{ content: "⌄"; margin-left: auto; color: #8f959e; }}
  details[open] > summary::after {{ content: "⌃"; }}
  .panel {{ display: flex; flex-direction: column; gap: 6px; padding-bottom: 4px; }}
  .todo {{ display: flex; gap: 8px; align-items: flex-start; }}
  .box {{ flex: none; width: 14px; height: 14px; margin-top: 3px; border: 1.5px solid #bbbfc4;
          border-radius: 3px; font-size: 11px; line-height: 14px; text-align: center; color: #fff; }}
  .todo.done .box {{ background: #3370ff; border-color: #3370ff; }}
  .mark {{ flex: none; width: 14px; height: 14px; margin-top: 3px; font-size: 12px; font-weight: 700;
           line-height: 14px; text-align: center; }}
  .mark.ring {{ box-sizing: border-box; width: 13px; height: 13px; margin: 3.5px 0.5px 0;
                border: 1.4px solid; border-radius: 50%; font-size: 8px; line-height: 10px;
                position: relative; }}
  .mark.spin {{ border-color: #3370ff; border-top-color: transparent;
                animation: spin 1.08s linear infinite; }}
  @keyframes spin {{ to {{ transform: rotate(360deg); }} }}
  .mark.clock::before, .mark.clock::after {{ content: ""; position: absolute; left: 4.6px;
                background: currentColor; width: 1.3px; border-radius: 1px; }}
  .mark.clock::before {{ top: 2px; height: 4.2px; }}
  .mark.clock::after {{ top: 5px; height: 3.4px; transform: rotate(-90deg);
                        transform-origin: 50% 0.6px; left: 4.6px; }}
  .todo.done .text {{ text-decoration: line-through; opacity: .5; }}
  .md.small {{ font-size: 12px; }}
  .md.indent {{ margin: -4px 0 0 24px; }}
  .note {{ max-width: 420px; margin: 12px auto 0; font-size: 12px; color: #8f959e; }}
</style></head>
<body><div class="card">
<div class="head"><h1>{title}{tags}</h1>
<p>{subtitle}</p></div>
<div class="body">{body}</div></div>
<div class="note">本地示意预览，飞书客户端的实际渲染为准。</div>
</body></html>
"##
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn marks_in_a_text_become_html() {
        assert_eq!(
            inline("**a** ~~b~~\n<font color='red'>x</font>"),
            "<b>a</b> <s>b</s><br><span style=\"color:#f54a45\">x</span>"
        );
        // Signs pair up on one line only, and other tags stay text.
        assert_eq!(inline("**a\nb** <i>"), "**a<br>b** &lt;i&gt;");
        assert_eq!(
            inline("<font color='red'>x"),
            "&lt;font color=&#x27;red&#x27;&gt;x"
        );
    }

    #[test]
    fn a_card_becomes_a_page() {
        let card = json!({
            "header": {
                "template": "green",
                "title": {"content": "A & B"},
                "subtitle": {"content": "下次 12:04"},
                "text_tag_list": [{"color": "red", "text": {"content": "异常"}}],
            },
            "body": {"elements": [
                {"tag": "markdown", "content": "说明", "text_size": "notation",
                 "margin": "0px 0px 0px 24px"},
                {"tag": "collapsible_panel", "expanded": true,
                 "header": {"title": {"content": "日常"}},
                 "elements": [
                    {"tag": "checker", "checked": true, "text": {"content": "已领"}},
                    {"tag": "div", "icon": {"token": "loading_outlined"},
                     "text": {"content": "执行中"}},
                 ]},
                {"tag": "other"},
            ]},
        });
        let page = card_html(&card);
        for part in [
            "<h1>A &amp; B<span class=\"tag\" style=\"color:#f54a45;border-color:#f54a45\">异常",
            "background: #d9f5d6; color: #237b19;",
            "<div class=\"md small indent\">说明</div>",
            "<details open><summary>日常</summary>",
            "<div class=\"todo done\"><span class=\"box\">✓</span>",
            "mark ring spin",
            "<pre>{&quot;tag&quot;:&quot;other&quot;}</pre>",
        ] {
            assert!(page.contains(part), "{part}");
        }
        assert!(card_html(&Value::Null).ends_with("</body></html>\n"));
        assert!(card_html(&card).contains("<title>卡片预览</title>"));
        let custom = card_html_with_title(&card, "A < B & \"C\"");
        assert!(custom.contains("<title>A &lt; B &amp; &quot;C&quot;</title>"));
    }
}
