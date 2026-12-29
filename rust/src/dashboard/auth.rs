//! Feishu web login (authorization code with PKCE) and the board's session cookie.
//!
//! Port of `autocontrol/dashboard/auth.py`; each accepts the other's sessions. Only authentication
//! APIs are called, which Feishu does not count against a tenant's monthly quota.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use hmac::Mac;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::config::{self, open_id};
use super::http::exchange;
use super::{keyed, url_encode, url_token};
use crate::lark::client;

pub use super::http::Ask;

/// How long a sign-in may take.
pub const STATE_TTL: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 256;
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
pub const SESSION_SECONDS: i64 = 14 * 86400;
const MAX_NAME: usize = 64;

/// A login step failed; `code` names the step, never a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError {
    pub code: &'static str,
    pub detail: Option<String>,
}

impl AuthError {
    pub const fn new(code: &'static str) -> Self {
        Self { code, detail: None }
    }

    fn with(code: &'static str, detail: Option<String>) -> Self {
        Self { code, detail }
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code)?;
        match &self.detail {
            Some(detail) => write!(f, ": {detail}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for AuthError {}

struct Login {
    state: String,
    verifier: String,
    next: String,
    until: Instant,
}

/// Sign-ins in progress, oldest first.
#[derive(Default)]
pub struct Logins(Mutex<VecDeque<Login>>);

impl Logins {
    fn items(&self) -> MutexGuard<'_, VecDeque<Login>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Begin a sign-in that returns to `next`: its state and its code challenge.
    pub fn begin(&self, next: &str, now: Instant) -> io::Result<(String, String)> {
        let state = url_token::<24>()?;
        let verifier = url_token::<48>()?;
        let challenge = BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut items = self.items();
        items.retain(|item| item.until > now);
        while items.len() >= MAX_PENDING {
            items.pop_front();
        }
        items.push_back(Login {
            state: state.clone(),
            verifier,
            next: next.to_owned(),
            until: now + STATE_TTL,
        });
        Ok((state, challenge))
    }

    /// The code verifier and the page to return to; each state works once.
    pub fn finish(&self, state: &str, now: Instant) -> Option<(String, String)> {
        let mut items = self.items();
        let index = items.iter().position(|item| item.state == state)?;
        let item = items.remove(index)?;
        (item.until > now).then_some((item.verifier, item.next))
    }
}

/// Where the browser goes to sign in.
pub fn authorize_url(
    app: &client::Config,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> Result<String, AuthError> {
    let accounts = match app.base_url {
        "https://open.feishu.cn" => "https://accounts.feishu.cn",
        "https://open.larksuite.com" => "https://accounts.larksuite.com",
        _ => return Err(AuthError::new("unsupported_base_url")),
    };
    let query: Vec<String> = [
        ("client_id", app.app_id.as_str()),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ]
    .iter()
    .map(|(key, value)| format!("{key}={}", url_encode(value)))
    .collect();
    Ok(format!(
        "{accounts}/open-apis/authen/v1/authorize?{}",
        query.join("&")
    ))
}

/// Ask an address and get its JSON object.
pub type Fetch<'a> = &'a dyn Fn(&str, Ask<'_>) -> Result<Value, AuthError>;

/// One JSON exchange with Feishu; HTTP errors still return their JSON body.
pub fn fetch_json(url: &str, ask: Ask<'_>) -> Result<Value, AuthError> {
    let (status, raw) = exchange(url, ask, MAX_RESPONSE_BYTES as u64 + 1)
        .map_err(|why| AuthError::with("network", Some(why.to_owned())))?;
    if status == 429 {
        return Err(AuthError::new("rate_limited"));
    }
    if raw.len() > MAX_RESPONSE_BYTES {
        return Err(AuthError::new("response_too_large"));
    }
    serde_json::from_slice(&raw)
        .ok()
        .filter(Value::is_object)
        .ok_or(AuthError::new("invalid_response"))
}

/// Who signed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub open_id: String,
    pub name: String,
    pub tenant_key: Option<String>,
}

fn word(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()).filter(|text| !text.is_empty()),
        value => Some(value.to_string()),
    }
}

/// Trade the authorization code for the person who signed in.
pub fn sign_in(
    app: &client::Config,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    fetch: Fetch<'_>,
) -> Result<User, AuthError> {
    if !(8..=512).contains(&code.chars().count()) {
        return Err(AuthError::new("invalid_code"));
    }
    let base = app.base_url;
    let body = json!({
        "grant_type": "authorization_code",
        "client_id": app.app_id,
        "client_secret": app.app_secret,
        "code": code,
        "redirect_uri": redirect_uri,
        "code_verifier": verifier,
    })
    .to_string();
    let token = fetch(
        &format!("{base}/open-apis/authen/v2/oauth/token"),
        Ask::Post(&body),
    )?;
    let access = token["access_token"]
        .as_str()
        .filter(|access| token["code"].as_i64() == Some(0) && !access.is_empty())
        .ok_or_else(|| {
            let why = word(&token["error"]).or_else(|| word(&token["code"]));
            AuthError::with("token", why)
        })?;
    let info = fetch(
        &format!("{base}/open-apis/authen/v1/user_info"),
        Ask::Get(access),
    )?;
    let data = &info["data"];
    if info["code"].as_i64() != Some(0) || !data.is_object() {
        return Err(AuthError::with("user_info", word(&info["code"])));
    }
    let open_id = open_id(&data["open_id"])
        .ok_or_else(|| AuthError::with("user_info", Some("open_id".to_owned())))?;
    let name = data["name"].as_str().unwrap_or_default().trim();
    let name = if name.is_empty() { "未命名" } else { name };
    Ok(User {
        open_id,
        name: name.chars().take(MAX_NAME).collect(),
        tenant_key: data["tenant_key"].as_str().map(str::to_owned),
    })
}

/// What the cookie says. The field order is the key order in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// The open_id.
    pub sub: String,
    #[serde(default)]
    pub name: String,
    /// Epoch seconds.
    pub exp: i64,
}

/// The signed value of a new session's cookie.
pub fn make_session(open_id: &str, name: &str, secret: &str, now: f64) -> String {
    let session = Session {
        sub: open_id.to_owned(),
        name: name.chars().take(MAX_NAME).collect(),
        exp: (now + SESSION_SECONDS as f64) as i64,
    };
    let payload = serde_json::to_vec(&session).expect("a session is plain JSON");
    let body = BASE64_URL_SAFE_NO_PAD.encode(payload);
    let signature = keyed(secret.as_bytes(), body.as_bytes())
        .finalize()
        .into_bytes();
    format!("{body}.{}", BASE64_URL_SAFE_NO_PAD.encode(signature))
}

/// The session in a cookie; `None` when it is forged or expired.
pub fn read_session(value: &str, secret: &str, now: f64) -> Option<Session> {
    if value.len() > 2048 {
        return None;
    }
    let (body, signature) = value.split_once('.')?;
    let signature = BASE64_URL_SAFE_NO_PAD.decode(signature).ok()?;
    keyed(secret.as_bytes(), body.as_bytes())
        .verify_slice(&signature)
        .ok()?;
    let session: Session =
        serde_json::from_slice(&BASE64_URL_SAFE_NO_PAD.decode(body).ok()?).ok()?;
    (session.exp as f64 > now).then_some(session)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Owner,
    Allowed,
    /// There is no owner yet and the claim window is open.
    Claim,
    Denied,
}

pub fn access(config: &config::Config, open_id: &str, now: f64) -> Access {
    if config.owner.as_deref() == Some(open_id) {
        Access::Owner
    } else if config.allow.iter().any(|person| person == open_id) {
        Access::Allowed
    } else if config.owner.is_none() && config.claim_until.is_some_and(|until| now < until) {
        Access::Claim
    } else {
        Access::Denied
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn app() -> client::Config {
        client::Config::from_value(&json!({"app_id": "cli_1", "app_secret": "app secret"})).unwrap()
    }

    #[test]
    fn a_state_works_once_and_not_for_long() {
        let logins = Logins::default();
        let now = Instant::now();
        let (state, challenge) = logins.begin("/p/alpha", now).unwrap();
        let (verifier, next) = logins.finish(&state, now).unwrap();
        assert_eq!(next, "/p/alpha");
        assert_eq!(
            BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
            challenge
        );
        assert_eq!(logins.finish(&state, now), None);
        let (late, _) = logins.begin("/", now).unwrap();
        assert_eq!(logins.finish(&late, now + STATE_TTL), None);

        let (first, _) = logins.begin("/", now).unwrap();
        for _ in 0..MAX_PENDING {
            logins.begin("/", now).unwrap();
        }
        assert_eq!(logins.items().len(), MAX_PENDING);
        assert_eq!(logins.finish(&first, now), None);
    }

    #[test]
    fn the_sign_in_page_gets_the_challenge() {
        let url = authorize_url(&app(), "https://b.example/auth/callback", "s t", "c").unwrap();
        assert_eq!(
            url,
            "https://accounts.feishu.cn/open-apis/authen/v1/authorize?client_id=cli_1\
             &response_type=code&redirect_uri=https%3A%2F%2Fb.example%2Fauth%2Fcallback\
             &state=s+t&code_challenge=c&code_challenge_method=S256"
        );
    }

    #[test]
    fn a_code_becomes_a_person() {
        let asked = RefCell::new(Vec::new());
        let run = |code: &str, token: Value, info: Value| {
            sign_in(
                &app(),
                code,
                "verifier",
                "https://b.example/cb",
                &|url, ask| {
                    asked.borrow_mut().push(format!("{url} {ask:?}"));
                    Ok(match ask {
                        Ask::Post(_) => token.clone(),
                        Ask::Get(_) => info.clone(),
                    })
                },
            )
        };
        let token = json!({"code": 0, "access_token": "u-1"});
        let info = |open_id: &str| json!({"code": 0, "data": {"open_id": open_id, "name": " 同事 ", "tenant_key": "t"}});
        let user = run("code-12345", token.clone(), info("ou_other_0001")).unwrap();
        assert_eq!(
            (user.name.as_str(), user.tenant_key.as_deref()),
            ("同事", Some("t"))
        );
        assert!(asked.borrow()[0].contains("code_verifier"));
        assert!(asked.borrow()[1].contains("Get(\"u-1\")"));

        asked.borrow_mut().clear();
        let failed = |code, token, info| run(code, token, info).unwrap_err().to_string();
        assert_eq!(failed("short", token.clone(), Value::Null), "invalid_code");
        assert!(asked.borrow().is_empty());
        let refused = json!({"code": 20003, "error": "invalid_grant"});
        assert_eq!(
            failed("code-12345", refused, Value::Null),
            "token: invalid_grant"
        );
        assert_eq!(
            failed("code-12345", token.clone(), info("bad")),
            "user_info: open_id"
        );
        assert_eq!(
            failed("code-12345", token, json!({"code": 9, "data": {}})),
            "user_info: 9"
        );
    }

    #[test]
    fn a_session_is_signed_and_ends() {
        let value = make_session("ou_other_0001", "同事", SECRET, 1000.0);
        let session = read_session(&value, SECRET, 2000.0).unwrap();
        assert_eq!(
            (session.sub.as_str(), session.name.as_str()),
            ("ou_other_0001", "同事")
        );
        assert_eq!(read_session(&value, SECRET, session.exp as f64), None);
        assert_eq!(read_session(&value, "another", 2000.0), None);
        let (_, signature) = value.split_once('.').unwrap();
        let forged = BASE64_URL_SAFE_NO_PAD.encode(r#"{"sub":"ou_owner_0001","exp":9999999999}"#);
        for bad in [
            String::new(),
            forged.clone(),
            format!("{forged}.{signature}"),
            format!("{value}.x"),
            "x".repeat(3000),
        ] {
            assert_eq!(read_session(&bad, SECRET, 2000.0), None, "{bad}");
        }
    }

    #[test]
    fn only_the_first_day_lets_someone_claim_the_board() {
        let mut config =
            config::Config::parse(&json!({"secret": SECRET, "claim_until": 100.0})).unwrap();
        assert_eq!(access(&config, "ou_other_0001", 99.0), Access::Claim);
        assert_eq!(access(&config, "ou_other_0001", 100.0), Access::Denied);
        config.owner = Some("ou_owner_0001".to_owned());
        assert_eq!(access(&config, "ou_owner_0001", 0.0), Access::Owner);
        assert_eq!(access(&config, "ou_other_0001", 0.0), Access::Denied);
        config.allow.push("ou_other_0001".to_owned());
        assert_eq!(access(&config, "ou_other_0001", 0.0), Access::Allowed);
    }
}
