//! Bounded Feishu / Lark application-bot API client. Port of `autocontrol/lark/client.py`.
//!
//! Only fixed error categories and numeric API codes leave this module; response bodies, tokens
//! and server messages are never logged, saved or returned in an error.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use ureq::http;

use super::{open_private, short_digest};
use crate::projects::expand_home;

#[cfg(test)]
pub(super) mod fake;
#[cfg(test)]
mod tests;

const DEFAULT_BASE: &str = "https://open.feishu.cn";
const API_BASES: &[&str] = &[DEFAULT_BASE, "https://open.larksuite.com"];
const MAX_CONFIG_BYTES: u64 = 16 * 1024;
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const MAX_CARD_BYTES: usize = 29 * 1024;
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_CHAT_NAME: usize = 200;
/// For a whole exchange, from connecting to the last byte.
const TIMEOUT: Duration = Duration::from_secs(12);
const JSON_TYPE: &str = "application/json; charset=utf-8";

const TOKEN_ERRORS: &[i64] = &[99991661, 99991663, 99991664, 99991668];
const PERMISSION_ERRORS: &[i64] = &[99991672, 99991676, 99991679, 230027];
const RATE_LIMIT_ERRORS: &[i64] = &[230020];
/// The tenant's monthly API quota is used up: nothing helps until the 1st.
const QUOTA_ERRORS: &[i64] = &[99991403];

/// A fixed error category, an optional API code and whether a write may have landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryError {
    pub code: &'static str,
    pub api_code: Option<i64>,
    pub uncertain: bool,
}

impl DeliveryError {
    pub const fn new(code: &'static str) -> Self {
        Self {
            code,
            api_code: None,
            uncertain: false,
        }
    }

    /// The request went out; a write may have landed although no answer says so.
    const fn after_sending(code: &'static str, write: bool) -> Self {
        Self {
            code,
            api_code: None,
            uncertain: write,
        }
    }

    /// The API answered with a nonzero code.
    fn from_api(code: i64) -> Self {
        let category = if TOKEN_ERRORS.contains(&code) {
            "token_invalid"
        } else if PERMISSION_ERRORS.contains(&code) {
            "permission_denied"
        } else if RATE_LIMIT_ERRORS.contains(&code) {
            "rate_limited"
        } else if QUOTA_ERRORS.contains(&code) {
            "quota_exhausted"
        } else {
            "api_error"
        };
        Self {
            api_code: Some(code),
            ..Self::new(category)
        }
    }
}

impl fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code)
    }
}

impl std::error::Error for DeliveryError {}

/// A checked bot config. It holds the app secret, so it has no `Debug`.
#[derive(Clone)]
pub struct Config {
    pub(crate) app_id: String,
    pub(crate) app_secret: String,
    chat_id: Option<String>,
    pub(crate) base_url: &'static str,
}

impl Config {
    pub fn from_value(config: &Value) -> Result<Self, DeliveryError> {
        let config = config
            .as_object()
            .ok_or(DeliveryError::new("config_format"))?;
        let credential = |key: &str| {
            config
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .ok_or(DeliveryError::new("config_credentials"))
        };
        let (app_id, app_secret) = (credential("app_id")?, credential("app_secret")?);
        let base_url = match config.get("base_url") {
            None => DEFAULT_BASE,
            Some(value) => value
                .as_str()
                .map(|url| url.trim_end_matches('/'))
                .and_then(|url| API_BASES.iter().copied().find(|base| *base == url))
                .ok_or(DeliveryError::new("config_url"))?,
        };
        let chat_id = match config.get("chat_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(chat)) => Some(chat.clone()),
            Some(_) => return Err(DeliveryError::new("config_chat")),
        };
        Ok(Self {
            app_id,
            app_secret,
            chat_id,
            base_url,
        })
    }

    /// Read the private bot config (must be a regular file not readable by others).
    pub fn load(path: &Path) -> Result<Self, DeliveryError> {
        let path = expand_home(path);
        let unreadable = |_: io::Error| DeliveryError::new("config_format");
        let file = open_private(&path).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => DeliveryError::new("config_missing"),
            _ => DeliveryError::new("config_format"),
        })?;
        let info = file.metadata().map_err(unreadable)?;
        if !info.is_file() || info.permissions().mode() & 0o077 != 0 {
            return Err(DeliveryError::new("config_permissions"));
        }
        let mut data = Vec::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(unreadable)?;
        if data.len() as u64 > MAX_CONFIG_BYTES {
            return Err(DeliveryError::new("config_format"));
        }
        let config: Value =
            serde_json::from_slice(&data).map_err(|_| DeliveryError::new("config_format"))?;
        Self::from_value(&config)
    }

    pub fn chat_id(&self) -> Option<&str> {
        self.chat_id.as_deref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
}

impl Method {
    fn writes(self) -> bool {
        self != Self::Get
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
        }
    }
}

#[derive(Clone, Copy)]
pub enum Body<'a> {
    Empty,
    Json(&'a Value),
    /// An already encoded body (multipart upload).
    Bytes(&'a [u8]),
}

/// One exchange with the API. It holds the access token, so it has no `Debug`.
pub struct Request<'a> {
    pub method: Method,
    pub url: String,
    pub content_type: &'a str,
    pub token: Option<&'a str>,
    pub body: Body<'a>,
}

/// Carries a request out and returns the JSON object it was answered with.
pub type Transport = Box<dyn Fn(&Request<'_>) -> Result<Value, DeliveryError> + Send + Sync>;
pub type Clock = Box<dyn Fn() -> Instant + Send + Sync>;

/// One HTTPS JSON exchange; writes that time out are marked uncertain.
pub fn exchange(request: &Request<'_>, timeout: Duration) -> Result<Value, DeliveryError> {
    exchange_through(ureq::Proxy::try_from_env(), request, timeout)
}

fn exchange_through(
    proxy: Option<ureq::Proxy>,
    request: &Request<'_>,
    timeout: Duration,
) -> Result<Value, DeliveryError> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(proxy)
        .timeout_global(Some(timeout))
        // A redirect is an unexpected answer: the token goes to the API host only.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .build()
        .into();
    let mut head = http::Request::builder()
        .method(request.method.as_str())
        .uri(&request.url)
        .header("Content-Type", request.content_type);
    if let Some(token) = request.token {
        head = head.header("Authorization", format!("Bearer {token}"));
    }
    let unsendable = |_: http::Error| DeliveryError::new("transport_error");
    let encoded;
    let body = match request.body {
        Body::Empty => None,
        Body::Json(value) => {
            encoded = value.to_string();
            Some(encoded.as_bytes())
        }
        Body::Bytes(bytes) => Some(bytes),
    };
    let answered = match body {
        None => agent.run(head.body(()).map_err(unsendable)?),
        Some(body) => agent.run(head.body(body).map_err(unsendable)?),
    };
    let write = request.method.writes();
    let mut response = answered.map_err(|error| failed(&error, write))?;
    let mut raw = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|error| failed(&ureq::Error::from(error), write))?;
    read_answer(response.status().as_u16(), &raw, write)
}

fn failed(error: &ureq::Error, write: bool) -> DeliveryError {
    let timed_out = match error {
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(error) => error.kind() == io::ErrorKind::TimedOut,
        _ => false,
    };
    let code = if timed_out {
        "timeout"
    } else {
        "network_error"
    };
    DeliveryError::after_sending(code, write)
}

/// What an HTTP answer means: its JSON object, or a fixed error.
fn read_answer(status: u16, raw: &[u8], write: bool) -> Result<Value, DeliveryError> {
    let answer = Some(raw)
        .filter(|raw| raw.len() as u64 <= MAX_RESPONSE_BYTES)
        .and_then(|raw| serde_json::from_slice::<Value>(raw).ok())
        .filter(Value::is_object);
    let code = answer.as_ref().and_then(api_code);
    match status {
        200..=299 => answer.ok_or(DeliveryError::after_sending("invalid_response", write)),
        429 => {
            let quota = code.is_some_and(|code| QUOTA_ERRORS.contains(&code));
            let category = if quota {
                "quota_exhausted"
            } else {
                "rate_limited"
            };
            Err(DeliveryError {
                api_code: code,
                ..DeliveryError::new(category)
            })
        }
        500.. => Err(DeliveryError::after_sending("server_error", write)),
        // The API explains a refusal in the body; the caller reads its code.
        _ => answer
            .filter(|_| code.is_some_and(|code| code != 0))
            .ok_or(DeliveryError::new("http_error")),
    }
}

fn api_code(answer: &Value) -> Option<i64> {
    answer.get("code").and_then(Value::as_i64)
}

pub fn card_title(card: &Value) -> Option<&str> {
    card.get("header")?
        .get("title")?
        .get("content")?
        .as_str()
        .filter(|title| !title.is_empty())
}

/// A chat the bot belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chat {
    pub chat_id: String,
    pub name: String,
}

pub struct FeishuClient {
    config: Config,
    transport: Transport,
    clock: Clock,
    /// The access token and when to stop using it.
    token: Mutex<Option<(String, Instant)>>,
}

impl FeishuClient {
    pub fn new(config: Config) -> Self {
        Self::with_transport(
            config,
            Box::new(|request| exchange(request, TIMEOUT)),
            Box::new(Instant::now),
        )
    }

    pub fn with_transport(config: Config, transport: Transport, clock: Clock) -> Self {
        Self {
            config,
            transport,
            clock,
            token: Mutex::new(None),
        }
    }

    pub fn chat_id(&self) -> Option<&str> {
        self.config.chat_id()
    }

    /// A short digest naming the bot (the app id itself is never stored).
    pub fn app_fingerprint(&self) -> String {
        short_digest(self.config.app_id.as_bytes())
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Body<'_>,
        content_type: &str,
        token: Option<&str>,
    ) -> Result<Value, DeliveryError> {
        let result = (self.transport)(&Request {
            method,
            url: format!("{}/open-apis{path}", self.config.base_url),
            content_type,
            token,
            body,
        })?;
        match api_code(&result) {
            Some(0) => Ok(result),
            Some(code) => Err(DeliveryError::from_api(code)),
            None => Err(DeliveryError::after_sending(
                "invalid_response",
                method.writes(),
            )),
        }
    }

    fn held_token(&self) -> MutexGuard<'_, Option<(String, Instant)>> {
        self.token.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock is held while a token is fetched, so threads share one fetch.
    fn access_token(&self) -> Result<String, DeliveryError> {
        let mut held = self.held_token();
        let now = (self.clock)();
        if let Some((token, _)) = held.as_ref().filter(|(_, until)| now < *until) {
            return Ok(token.clone());
        }
        let credentials = json!({
            "app_id": self.config.app_id,
            "app_secret": self.config.app_secret,
        });
        let result = self.request(
            Method::Post,
            "/auth/v3/tenant_access_token/internal",
            Body::Json(&credentials),
            JSON_TYPE,
            None,
        )?;
        let token = result
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty());
        let expire = result
            .get("expire")
            .and_then(Value::as_f64)
            .filter(|expire| *expire > 0.0);
        let Some((token, expire)) = token.zip(expire) else {
            return Err(DeliveryError::new("invalid_token_response"));
        };
        let usable = Duration::from_secs_f64((expire - 60.0).clamp(1.0, 1e9));
        *held = Some((token.to_owned(), now + usable));
        Ok(token.to_owned())
    }

    /// An authorized call; a rejected token is replaced once.
    fn api(
        &self,
        method: Method,
        path: &str,
        body: Body<'_>,
        content_type: &str,
    ) -> Result<Value, DeliveryError> {
        let call = || {
            let token = self.access_token()?;
            self.request(method, path, body, content_type, Some(&token))
        };
        match call() {
            Err(error) if error.code == "token_invalid" => {
                *self.held_token() = None;
                call()
            }
            result => result,
        }
    }

    /// The `items` of a paginated listing, guarding the cursor.
    fn pages(
        &self,
        path: &str,
        query: &[(&str, &str)],
        limit: usize,
    ) -> Result<Vec<Value>, DeliveryError> {
        let query: Vec<String> = query
            .iter()
            .map(|(key, value)| format!("{key}={}", escape(value)))
            .collect();
        let first = format!("{path}?{}", query.join("&"));
        let mut address = first.clone();
        let mut seen = BTreeSet::new();
        let mut found = Vec::new();
        loop {
            let mut result = self.api(Method::Get, &address, Body::Empty, JSON_TYPE)?;
            let Some(data) = result.get_mut("data").and_then(Value::as_object_mut) else {
                return Err(DeliveryError::new("invalid_response"));
            };
            match data.remove("items") {
                None => {}
                Some(Value::Array(items)) => found.extend(items),
                Some(_) => return Err(DeliveryError::new("invalid_response")),
            }
            if !flagged(data.get("has_more")) {
                return Ok(found);
            }
            let cursor = data
                .get("page_token")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .ok_or(DeliveryError::new("invalid_pagination"))?;
            address = format!("{first}&page_token={}", escape(cursor));
            if !seen.insert(cursor.to_owned()) {
                return Err(DeliveryError::new("invalid_pagination"));
            }
            if seen.len() > limit {
                return Err(DeliveryError::new("pagination_limit"));
            }
        }
    }

    /// Upload a message image; return its `image_key` (usable in cards).
    pub fn upload_image(
        &self,
        data: &[u8],
        filename: &str,
        content_type: &str,
    ) -> Result<String, DeliveryError> {
        if data.is_empty() || data.len() > MAX_IMAGE_BYTES {
            return Err(DeliveryError::new("invalid_image"));
        }
        let boundary = random_hex().map_err(|_| DeliveryError::new("transport_error"))?;
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image_type\"\r\n\r\n\
             message\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"image\"; \
             filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let result = self.api(
            Method::Post,
            "/im/v1/images",
            Body::Bytes(&body),
            &format!("multipart/form-data; boundary={boundary}"),
        )?;
        data_text(&result, "image_key")
            .filter(|key| key.starts_with("img_") && key.chars().count() <= 128)
            .map(str::to_owned)
            .ok_or(DeliveryError::new("invalid_response"))
    }

    /// Chats the bot belongs to, each with its id and a bounded name.
    pub fn list_chats(&self) -> Result<Vec<Chat>, DeliveryError> {
        let items = self.pages("/im/v1/chats", &[("page_size", "100")], 100)?;
        let chats = items.iter().filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
            Some(Chat {
                chat_id: item.get("chat_id")?.as_str()?.to_owned(),
                name: name.chars().take(MAX_CHAT_NAME).collect(),
            })
        });
        Ok(chats.collect())
    }

    /// Send a card and return its message id. The API drops a repeated `uuid`.
    pub fn send_card(
        &self,
        chat_id: &str,
        card: &Value,
        uuid: &str,
    ) -> Result<String, DeliveryError> {
        if !chat_id.starts_with("oc_") {
            return Err(DeliveryError::new("config_chat"));
        }
        if uuid.is_empty() || uuid.chars().count() > 50 {
            return Err(DeliveryError::new("invalid_uuid"));
        }
        let message = json!({
            "receive_id": chat_id,
            "msg_type": "interactive",
            "content": card_content(card)?,
            "uuid": uuid,
        });
        let result = self.api(
            Method::Post,
            "/im/v1/messages?receive_id_type=chat_id",
            Body::Json(&message),
            JSON_TYPE,
        )?;
        data_text(&result, "message_id")
            .filter(|id| id.starts_with("om_"))
            .map(str::to_owned)
            .ok_or(DeliveryError::after_sending("invalid_response", true))
    }

    pub fn update_card(&self, message_id: &str, card: &Value) -> Result<(), DeliveryError> {
        if !message_id.starts_with("om_") {
            return Err(DeliveryError::new("invalid_message_id"));
        }
        let update = json!({"content": card_content(card)?});
        let path = format!("/im/v1/messages/{}", escape(message_id));
        self.api(Method::Patch, &path, Body::Json(&update), JSON_TYPE)?;
        Ok(())
    }

    /// Recover an uncertain create from live chat history, never by a new UUID.
    ///
    /// Daily cards carry a unique date-bearing title. Only this application's cards with exactly
    /// that title count; ambiguous matches fail. `since` is in epoch seconds.
    pub fn find_card(
        &self,
        chat_id: &str,
        card: &Value,
        since: f64,
    ) -> Result<Option<String>, DeliveryError> {
        let title = card_title(card).ok_or(DeliveryError::new("card_lookup_unavailable"))?;
        let start = (since as i64).saturating_sub(60).max(0).to_string();
        let query = [
            ("container_id_type", "chat"),
            ("container_id", chat_id),
            ("start_time", start.as_str()),
            ("sort_type", "ByCreateTimeDesc"),
            ("page_size", "50"),
            ("card_msg_content_type", "user_card_content"),
        ];
        let items = self.pages("/im/v1/messages", &query, 20)?;
        let matches: BTreeSet<&str> = items
            .iter()
            .filter_map(|item| self.own_card(item, title))
            .collect();
        if matches.len() > 1 {
            return Err(DeliveryError::new("card_lookup_ambiguous"));
        }
        Ok(matches.first().map(|id| (*id).to_owned()))
    }

    /// The id of a listed message that is this application's card with that title.
    fn own_card<'v>(&self, item: &'v Value, title: &str) -> Option<&'v str> {
        let sender = item.get("sender")?.get("id")?.as_str()?;
        if flagged(item.get("deleted"))
            || item.get("msg_type")?.as_str()? != "interactive"
            || sender != self.config.app_id
        {
            return None;
        }
        let parsed;
        let card = match item.get("body")?.get("content")? {
            Value::String(content) => {
                parsed = serde_json::from_str::<Value>(content).ok()?;
                &parsed
            }
            content => content,
        };
        if card_title(card) != Some(title) {
            return None;
        }
        item.get("message_id")?
            .as_str()
            .filter(|id| id.starts_with("om_"))
    }
}

fn data_text<'v>(result: &'v Value, field: &str) -> Option<&'v str> {
    result.get("data")?.get(field)?.as_str()
}

/// Whether an answer's flag is truthy, matching Python's `bool(...)`.
fn flagged(flag: Option<&Value>) -> bool {
    match flag {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

fn card_content(card: &Value) -> Result<String, DeliveryError> {
    if !card.is_object() {
        return Err(DeliveryError::new("invalid_card"));
    }
    let content = card.to_string();
    if content.len() > MAX_CARD_BYTES {
        return Err(DeliveryError::new("card_too_large"));
    }
    Ok(content)
}

/// Percent-encode everything but unreserved characters.
fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            escaped.push(char::from(byte));
        } else {
            escaped.push_str(&format!("%{byte:02X}"));
        }
    }
    escaped
}

fn random_hex() -> io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
