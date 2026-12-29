//! Tell the owner in Feishu through a group custom bot (webhook).
//!
//! Port of `autocontrol/dashboard/notify.py`. Feishu does not count these messages against the
//! tenant's monthly API quota. Such a bot can only open links from its cards, so the buttons open
//! the board's approval page. The webhook address is never shown or logged.

use std::fmt;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use hmac::Mac;
use jiff::Timestamp;
use serde_json::{Value, json};

use super::http::{Ask, exchange};
use super::{is_word, keyed};

const MAX_ANSWER: u64 = 64 * 1024;

/// Why a message did not arrive, in a short word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyError(String);

impl fmt::Display for NotifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotifyError {}

/// Whether this is the webhook address of a Feishu or Lark custom bot.
pub fn valid_hook(hook: &str) -> bool {
    let Some(rest) = hook.strip_prefix("https://open.") else {
        return false;
    };
    ["feishu.cn", "larksuite.com"]
        .iter()
        .filter_map(|host| rest.strip_prefix(host))
        .filter_map(|rest| rest.strip_prefix("/open-apis/bot/v2/hook/"))
        .any(|token| is_word(token, 8, 128))
}

/// Feishu's signature for custom bots: HMAC-SHA256 of nothing, with the time and the secret as
/// its key.
pub fn sign(secret: &str, timestamp: i64) -> String {
    let key = format!("{timestamp}\n{secret}");
    BASE64_STANDARD.encode(keyed(key.as_bytes(), b"").finalize().into_bytes())
}

/// A card asking the owner to let someone see the board.
pub fn request_card(
    name: &str,
    asked: &str,
    approve_url: &str,
    deny_url: &str,
    members_url: &str,
) -> Value {
    let button = |text: &str, url: &str, kind: &str| {
        json!({
            "tag": "button",
            "text": {"tag": "plain_text", "content": text},
            "type": kind,
            "multi_url": {"url": url, "pc_url": url, "android_url": url, "ios_url": url},
        })
    };
    let who = format!("**{}** 想查看自动执行看板。", plain(name));
    let when = format!("申请时间 {asked} · 点按钮后在看板里确认");
    json!({
        "config": {"wide_screen_mode": true},
        "header": {
            "template": "orange",
            "title": {"tag": "plain_text", "content": "看板访问申请"},
        },
        "elements": [
            {"tag": "div", "text": {"tag": "lark_md", "content": who}},
            {"tag": "note", "elements": [{"tag": "plain_text", "content": when}]},
            {"tag": "action", "actions": [
                button("批准", approve_url, "primary"),
                button("拒绝", deny_url, "danger"),
                button("成员管理", members_url, "default"),
            ]},
        ],
    })
}

pub fn text_message(text: &str) -> Value {
    json!({"msg_type": "text", "content": {"text": text}})
}

/// Text without Markdown marks of its own.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for letter in text.chars() {
        if "*_~`<>[]".contains(letter) {
            out.push('\\');
        }
        out.push(letter);
    }
    out
}

/// Send one message, or a bare card, to the custom bot.
pub fn send(hook: &str, payload: &Value, secret: Option<&str>) -> Result<(), NotifyError> {
    let now = Timestamp::now().as_second();
    send_with(hook, payload, secret, now, &|hook, body| {
        exchange(hook, Ask::Post(body), MAX_ANSWER)
    })
}

type Post<'a> = &'a dyn Fn(&str, &str) -> Result<(u16, Vec<u8>), &'static str>;

fn send_with(
    hook: &str,
    payload: &Value,
    secret: Option<&str>,
    now: i64,
    post: Post<'_>,
) -> Result<(), NotifyError> {
    let failed = |why: &str| NotifyError(why.to_owned());
    if !valid_hook(hook) {
        return Err(failed("invalid_webhook"));
    }
    let mut body = if payload.get("card").is_some() || payload.get("content").is_some() {
        payload.clone()
    } else {
        json!({"msg_type": "interactive", "card": payload})
    };
    if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
        body["timestamp"] = json!(now.to_string());
        body["sign"] = json!(sign(secret, now));
    }
    let (status, raw) = post(hook, &body.to_string()).map_err(failed)?;
    if !(200..300).contains(&status) {
        return Err(NotifyError(format!("http_{status}")));
    }
    let answer: Value = serde_json::from_slice(&raw).map_err(|_| failed("invalid_response"))?;
    match answer.get("code").or_else(|| answer.get("StatusCode")) {
        Some(Value::Number(code)) if code.as_i64() == Some(0) => Ok(()),
        Some(Value::Number(code)) => Err(NotifyError(format!("code_{code}"))),
        _ => Err(failed("invalid_response")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOOK: &str = "https://open.feishu.cn/open-apis/bot/v2/hook/abcd-1234";

    #[test]
    fn a_card_is_wrapped_and_signed() {
        let sent = std::cell::RefCell::new(Vec::new());
        let post = |_: &str, body: &str| -> Result<(u16, Vec<u8>), &'static str> {
            sent.borrow_mut()
                .push(serde_json::from_str::<Value>(body).unwrap());
            Ok((200, br#"{"code":0}"#.to_vec()))
        };
        let card = json!({"header": {}});
        send_with(HOOK, &card, Some("key"), 1_700_000_000, &post).unwrap();
        send_with(HOOK, &text_message("hi"), None, 1, &post).unwrap();
        let signed = json!({
            "msg_type": "interactive", "card": card, "timestamp": "1700000000",
            "sign": sign("key", 1_700_000_000),
        });
        assert_eq!(*sent.borrow(), [signed, text_message("hi")]);
    }

    #[test]
    fn a_failure_is_named_shortly() {
        let result = |status: u16, body: &'static str| {
            send_with(HOOK, &text_message("hi"), None, 1, &|_, _| {
                Ok((status, body.as_bytes().to_vec()))
            })
            .map_err(|error| error.to_string())
        };
        assert_eq!(result(200, r#"{"StatusCode":0}"#), Ok(()));
        assert_eq!(result(500, ""), Err("http_500".to_owned()));
        assert_eq!(
            result(200, r#"{"code":19021}"#),
            Err("code_19021".to_owned())
        );
        assert_eq!(result(200, "[]"), Err("invalid_response".to_owned()));
        let offline = send_with(HOOK, &json!({}), None, 1, &|_, _| Err("network"));
        assert_eq!(offline.unwrap_err().to_string(), "network");
        let elsewhere = send_with("https://example.com/hook", &json!({}), None, 1, &|_, _| {
            panic!("nothing may be sent there")
        });
        assert_eq!(elsewhere.unwrap_err().to_string(), "invalid_webhook");
    }

    #[test]
    fn only_a_custom_bot_address_is_a_hook() {
        for host in ["feishu.cn", "larksuite.com"] {
            assert!(valid_hook(&format!(
                "https://open.{host}/open-apis/bot/v2/hook/abcd-1234"
            )));
        }
        for hook in [
            "",
            "http://open.feishu.cn/open-apis/bot/v2/hook/abcd-1234",
            "https://open.example.com/open-apis/bot/v2/hook/abcd-1234",
            "https://open.feishu.cn.example.com/open-apis/bot/v2/hook/abcd-1234",
            "https://open.feishu.cn/open-apis/bot/v2/hook/short",
            "https://open.feishu.cn/open-apis/bot/v2/hook/abcd-1234?x=1",
            "https://open.feishu.cn/open-apis/bot/v2/hook/abcd-1234\n",
        ] {
            assert!(!valid_hook(hook), "{hook}");
        }
    }
}
