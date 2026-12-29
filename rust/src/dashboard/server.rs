//! The board's web service: routes, Feishu sign-in, the session cookie and members.
//!
//! Port of `autocontrol/dashboard/server.py`. [`App`] turns a request into a [`Response`] without
//! touching a socket; [`serve`] puts it on 127.0.0.1. Everything except `/healthz` and the sign-in
//! routes needs a signed session cookie of a permitted Feishu user.
//!
//! Someone turned away is recorded as a request, and the owner hears about it through a group bot.
//! The buttons of that card open `/admin/requests/<id>`, where the owner confirms. Every change is
//! a POST that carries a token tied to the owner's session.

mod listen;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Instant;

use hmac::Mac;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use serde_json::{Value, json};

pub use listen::serve;

use super::auth::{
    self, Access, Ask, AuthError, Logins, SESSION_SECONDS, STATE_TTL, User, access, authorize_url,
    make_session, read_session,
};
use super::config::{self, Config, ConfigError, DEFAULT_PORT, Notify};
use super::notify::{self, NotifyError, request_card};
use super::pages::{self, Board, Frame, Member, Round, when};
use super::people::{self, People, Status};
use super::{is_word, keyed, random_token, url_encode, url_token};
use crate::board::preview::escape;
use crate::lark::client;
use crate::lark::switch::{CardsState, epoch};
use crate::registry::{Entry, valid_name};
use crate::schedule::beijing;

const SESSION_COOKIE: &str = "__Host-board";
const LOGIN_COOKIE: &str = "__Host-board-login";
const MAX_URL: usize = 2048;
const MAX_BODY: usize = 8192;
const MAX_NEXT: usize = 512;
const HTML: &str = "text/html; charset=utf-8";
const TEXT: &str = "text/plain; charset=utf-8";

const TO_BOARD: Option<(&str, &str)> = Some(("/", "回到看板"));
const TO_LOGIN: Option<(&str, &str)> = Some(("/login", "重新登录"));
const TO_MEMBERS: Option<(&str, &str)> = Some(("/admin", "成员管理"));

/// What the pages show, read from local files.
pub trait Source: Send + Sync {
    /// The registered projects, or why the list cannot be read.
    fn entries(&self) -> Result<Vec<Entry>, String>;
    /// The console's status file, with `running` saying whether the console runs.
    fn console(&self) -> Value;
    fn cards(&self) -> CardsState;
    /// A project's day; without one, today.
    fn board(&self, entry: &Entry, day: Option<&str>, now: &ZonedDateTime) -> Board;
    /// The latest rounds, newest first, with their times in this zone.
    fn rounds(&self, entry: &Entry, tz: &TimeZone) -> Vec<Round>;
    /// The newest lines of a project's log, oldest first.
    fn log_tail(&self, name: &str) -> Vec<String>;
}

/// One request as it arrived.
#[derive(Debug, Clone, Default)]
pub struct Incoming {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Incoming {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn cookie(&self, name: &str) -> Option<&str> {
        self.header("Cookie")?
            .split(';')
            .filter_map(|part| part.trim().split_once('='))
            .filter(|(key, _)| *key == name)
            .map(|(_, value)| value.trim_matches('"'))
            .next_back()
    }

    fn path(&self) -> &str {
        let end = self.target.find(['?', '#']);
        &self.target[..end.unwrap_or(self.target.len())]
    }

    fn query(&self) -> &str {
        let address = self.target.split('#').next().unwrap_or_default();
        address.split_once('?').map_or("", |(_, query)| query)
    }

    /// A page's own refresh, which swaps in the main part only.
    fn is_partial(&self) -> bool {
        self.header("X-Board-Partial") == Some("1")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub kind: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    fn new(status: u16, kind: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            kind,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn text(status: u16, text: &str) -> Self {
        Self::new(status, TEXT, text)
    }

    /// A short page with at most one link.
    fn message(status: u16, title: &str, lines: &[&str], link: Option<(&str, &str)>) -> Self {
        Self::new(status, HTML, pages::message(title, lines, link))
            .with("Content-Security-Policy", policy(None))
    }

    fn redirect(location: String) -> Self {
        Self::new(302, TEXT, "").with("Location", location)
    }

    fn with(mut self, name: &'static str, value: String) -> Self {
        self.headers.push((name, value));
        self
    }

    /// Set a cookie; one that lasts 0 seconds is removed.
    fn cookie(self, name: &str, value: &str, seconds: i64) -> Self {
        self.with(
            "Set-Cookie",
            format!("{name}={value}; Max-Age={seconds}; Path=/; Secure; HttpOnly; SameSite=Lax"),
        )
    }
}

/// An error becomes a short page with status 500.
type Answer = Result<Response, Box<dyn Error>>;

type Fetcher = Box<dyn Fn(&str, Ask<'_>) -> Result<Value, AuthError> + Send + Sync>;
type Notifier = Arc<dyn Fn(&str, &Value, Option<&str>) -> Result<(), NotifyError> + Send + Sync>;
type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// What the service reaches outside its own files; tests put their own in place.
struct Outside {
    fetch: Fetcher,
    notifier: Notifier,
    clock: Clock,
    /// Send notifications on a thread of their own.
    background: bool,
}

/// Who is looking at the board.
struct Viewer {
    id: String,
    name: String,
    exp: i64,
    owner: bool,
}

/// Which file the settings came from: inode, size and time of the last change.
type Stamp = Option<(u64, u64, i64, i64)>;

struct Known {
    stamp: Stamp,
    config: Result<Config, String>,
}

pub struct App {
    config_path: PathBuf,
    source: Box<dyn Source>,
    /// A local preview: no sign-in, and it works before the board is set up.
    dev: bool,
    dev_secret: String,
    outside: Outside,
    tz: TimeZone,
    people: People,
    logins: Logins,
    known: Mutex<Option<Known>>,
}

impl App {
    pub fn new(config_path: &Path, source: Box<dyn Source>, dev: bool) -> io::Result<Self> {
        let outside = Outside {
            fetch: Box::new(auth::fetch_json),
            notifier: Arc::new(notify::send),
            clock: Arc::new(epoch),
            background: true,
        };
        Self::with(config_path, source, dev, outside)
    }

    fn with(
        config_path: &Path,
        source: Box<dyn Source>,
        dev: bool,
        outside: Outside,
    ) -> io::Result<Self> {
        let clock = Arc::clone(&outside.clock);
        Ok(Self {
            config_path: config_path.to_owned(),
            source,
            dev,
            dev_secret: random_token()?,
            tz: beijing(),
            people: People::new(
                &config_path.with_file_name(people::NAME),
                Box::new(move || clock()),
            ),
            outside,
            logins: Logins::default(),
            known: Mutex::new(None),
        })
    }

    fn now(&self) -> f64 {
        (self.outside.clock)()
    }

    fn local_now(&self) -> ZonedDateTime {
        Timestamp::now().to_zoned_datetime(self.tz.clone())
    }

    // -- settings ------------------------------------------------------------------------

    fn known(&self) -> MutexGuard<'_, Option<Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The settings, read again when the file changes, so edits need no restart.
    fn config(&self) -> Result<Config, String> {
        let stamp = fs::metadata(&self.config_path)
            .ok()
            .map(|info| (info.ino(), info.size(), info.mtime(), info.mtime_nsec()));
        let mut known = self.known();
        if let Some(known) = known.as_ref().filter(|known| known.stamp == stamp) {
            return known.config.clone();
        }
        let mut config = config::load(&self.config_path);
        if self.dev && config.is_err() {
            config = Config::parse(&json!({"secret": self.dev_secret}));
        }
        let config = config.map_err(|error| error.to_string());
        *known = Some(Known {
            stamp,
            config: config.clone(),
        });
        config
    }

    /// Change the settings file; `change` says whether there is something to save. False when
    /// nothing was saved.
    fn update(&self, change: impl FnOnce(&mut Config) -> bool) -> Result<bool, ConfigError> {
        let mut known = self.known();
        let Ok(mut config) = config::load(&self.config_path) else {
            return Ok(false);
        };
        if !change(&mut config) {
            return Ok(false);
        }
        config::save(&self.config_path, &config)?;
        *known = None;
        Ok(true)
    }

    /// Make the first person to sign in the owner, once and inside the window; whether this
    /// person may look.
    fn claim(&self, user: &User) -> Result<bool, ConfigError> {
        let now = self.now();
        let mut permitted = false;
        let saved = self.update(|config| {
            let verdict = access(config, &user.open_id, now);
            permitted = verdict != Access::Denied;
            if verdict != Access::Claim {
                return false;
            }
            config.owner = Some(user.open_id.clone());
            config.owner_name = Some(user.name.clone());
            config.claim_until = None;
            true
        })?;
        if saved {
            log(&format!("看板管理员已设置：{}", user.name));
        }
        Ok(permitted)
    }

    // -- requests ------------------------------------------------------------------------

    pub fn handle(&self, incoming: &Incoming) -> Response {
        self.answer(incoming).unwrap_or_else(|error| {
            log(&format!("看板出错：{error}"));
            Response::text(500, "看板出错了，稍后刷新")
        })
    }

    fn answer(&self, incoming: &Incoming) -> Answer {
        if incoming.target.len() > MAX_URL {
            return Ok(Response::text(414, "URI too long"));
        }
        let method = incoming.method.as_str();
        if !matches!(method, "GET" | "HEAD" | "POST") {
            return Ok(Response::text(405, "method not allowed")
                .with("Allow", "GET, HEAD, POST".to_owned()));
        }
        let path = incoming.path();
        if path == "/healthz" {
            return Ok(Response::text(200, "ok"));
        }
        let config = self.config();
        if !self.host_ok(incoming.header("Host"), config.as_ref().ok()) {
            return Ok(Response::text(421, "misdirected request"));
        }
        if path == "/favicon.ico" {
            return Ok(Response::new(204, "image/x-icon", ""));
        }
        let config = match config {
            Ok(config) => config,
            Err(why) => {
                let hint = "检查 ~/.config/autocontrol/console/dashboard.json。";
                return Ok(Response::message(503, "看板设置有误", &[&why, hint], None));
            }
        };
        let Some(query) = fields(incoming.query(), 20) else {
            return Ok(Response::text(400, "too many fields"));
        };
        if method == "POST" {
            return self.post(path, incoming, &config);
        }
        match path {
            "/login" => return self.login(&query, &config),
            "/auth/callback" => return self.callback(&query, incoming, &config),
            "/logout" => {
                let lines = ["下次打开看板会重新用飞书登录。"];
                return Ok(Response::message(200, "已退出", &lines, TO_LOGIN).cookie(
                    SESSION_COOKIE,
                    "",
                    0,
                ));
            }
            _ => {}
        }
        let partial = incoming.is_partial();
        let Some(viewer) = self.viewer(incoming, &config) else {
            return Ok(if partial {
                Response::text(401, "sign in again")
            } else {
                Response::redirect(format!("/login?next={}", url_encode(&incoming.target)))
            });
        };
        if path == "/" {
            return self.overview(&viewer, partial);
        }
        if let Some(name) = path.strip_prefix("/p/").filter(|name| valid_name(name)) {
            let day = query.get("day").map(String::as_str);
            return self.project(name, day.filter(|day| is_day(day)), &viewer, partial);
        }
        let asked = request_id(path);
        if path != "/admin" && asked.is_none() {
            let lines = ["链接可能已经过期。"];
            return Ok(Response::message(404, "没有这个页面", &lines, TO_BOARD));
        }
        if !viewer.owner {
            return Ok(only_the_owner());
        }
        match asked {
            Some(id) => {
                let approve = query.get("do").is_none_or(|verb| verb != "deny");
                self.confirm(id, approve, &viewer, &config)
            }
            None => self.members(&viewer, &config),
        }
    }

    /// Only this machine's address or the public name, against DNS rebinding.
    fn host_ok(&self, host: Option<&str>, config: Option<&Config>) -> bool {
        let host = host.unwrap_or_default().to_lowercase();
        let local = ["127.0.0.1:", "localhost:"]
            .iter()
            .find_map(|name| host.strip_prefix(name));
        let port = config.map_or(DEFAULT_PORT, |config| config.port);
        if local.is_some_and(|given| self.dev || given == port.to_string()) {
            return true;
        }
        let public = config.and_then(|config| config.public_url.strip_prefix("https://"));
        public.is_some_and(|public| {
            host == public || (!public.contains(':') && host.strip_suffix(":443") == Some(public))
        })
    }

    // -- sign-in -------------------------------------------------------------------------

    fn login(&self, query: &Fields, config: &Config) -> Answer {
        if self.dev {
            return Ok(Response::redirect("/".to_owned()));
        }
        if config.public_url.is_empty() || config.app.is_empty() {
            let lines = ["需要先设置公网地址和飞书应用（autocontrol dashboard setup）。"];
            return Ok(Response::message(503, "看板还没配置好", &lines, None));
        }
        let app = match client::Config::load(Path::new(&config.app)) {
            Ok(app) => app,
            Err(error) => return Ok(app_unusable(&error.to_string())),
        };
        let next = safe_next(query.get("next").map_or("/", String::as_str));
        let (state, challenge) = self.logins.begin(next, Instant::now())?;
        let url = authorize_url(&app, &callback_url(config), &state, &challenge)?;
        let seconds = i64::try_from(STATE_TTL.as_secs())?;
        Ok(Response::redirect(url).cookie(LOGIN_COOKIE, &state, seconds))
    }

    fn callback(&self, query: &Fields, incoming: &Incoming, config: &Config) -> Answer {
        if query.contains_key("error") {
            let lines = ["你在飞书授权页取消了登录。"];
            return Ok(Response::message(403, "没有完成授权", &lines, TO_LOGIN));
        }
        let state = query.get("state").map_or("", String::as_str);
        // Only the browser that began the sign-in may finish it.
        let pending = incoming
            .cookie(LOGIN_COOKIE)
            .filter(|browser| !browser.is_empty() && same(browser, state))
            .and_then(|_| self.logins.finish(state, Instant::now()));
        let Some((verifier, next)) = pending else {
            let lines = ["请重新打开看板登录。"];
            return Ok(Response::message(400, "登录已过期", &lines, TO_LOGIN));
        };
        let app = match client::Config::load(Path::new(&config.app)) {
            Ok(app) => app,
            Err(error) => return Ok(app_unusable(&error.to_string())),
        };
        let code = query.get("code").map_or("", String::as_str);
        let fetch = &*self.outside.fetch;
        let user = match auth::sign_in(&app, code, &verifier, &callback_url(config), &fetch) {
            Ok(user) => user,
            Err(error) => {
                log(&format!("飞书登录失败：{}", error.code));
                let step = format!("步骤：{}", error.code);
                let lines = [step.as_str(), "稍后再试一次。"];
                return Ok(Response::message(502, "飞书登录失败", &lines, TO_LOGIN));
            }
        };
        let permitted = match access(config, &user.open_id, self.now()) {
            Access::Owner | Access::Allowed => true,
            Access::Claim => self.claim(&user)?,
            Access::Denied => false,
        };
        let config = self.config()?;
        if !permitted {
            return Ok(self.turned_away(&user, &config).cookie(LOGIN_COOKIE, "", 0));
        }
        // Names on the members page are a convenience.
        let _ = self.people.seen(&user.open_id, &user.name);
        let session = make_session(&user.open_id, &user.name, &config.secret, self.now());
        Ok(Response::redirect(next).cookie(LOGIN_COOKIE, "", 0).cookie(
            SESSION_COOKIE,
            &session,
            SESSION_SECONDS,
        ))
    }

    /// Record the request, tell the owner (at most daily) and say what happens next.
    fn turned_away(&self, user: &User, config: &Config) -> Response {
        let asked = self.people.ask(&user.open_id, &user.name).ok();
        let name = &user.name;
        log(&format!("看板拒绝登录：{name}（已记为申请）"));
        let title = "没有查看权限";
        if let Some((item, tell)) = &asked {
            if item.status == Status::Denied {
                let line = format!("{name}，管理员没有批准你查看看板。");
                return Response::message(403, title, &[&line], None);
            }
            if let Some(bot) = &config.notify {
                if *tell && !config.public_url.is_empty() {
                    self.tell_owner(item, &config.public_url, bot);
                }
            }
        }
        let line = format!("{name}，你还没有查看权限。");
        let next = if config.notify.is_some() {
            "已经通知管理员，批准后重新打开看板就行。"
        } else {
            "已经记下你的申请，管理员在看板「成员」页批准后，重新打开看板就行。"
        };
        Response::message(403, title, &[&line, next], None)
    }

    fn tell_owner(&self, item: &people::Request, base: &str, bot: &Notify) {
        let link = |verb: &str| format!("{base}/admin/requests/{}?do={verb}", item.id);
        let card = request_card(
            &item.name,
            &when(Some(item.asked), &self.tz),
            &link("approve"),
            &link("deny"),
            &format!("{base}/admin"),
        );
        let notifier = Arc::clone(&self.outside.notifier);
        let (bot, name) = (bot.clone(), item.name.clone());
        let send = move || match notifier(&bot.webhook, &card, bot.secret.as_deref()) {
            Ok(()) => log(&format!("已在飞书提醒管理员：{name} 申请查看")),
            Err(error) => log(&format!("飞书提醒发送失败：{error}")),
        };
        if !self.outside.background {
            send();
            return;
        }
        let thread = thread::Builder::new().name("board-notify".to_owned());
        if let Err(error) = thread.spawn(send) {
            log(&format!("飞书提醒发送失败：{error}"));
        }
    }

    /// Who is signed in and still permitted.
    fn viewer(&self, incoming: &Incoming, config: &Config) -> Option<Viewer> {
        if self.dev {
            return Some(Viewer {
                id: "dev".to_owned(),
                name: "本机预览".to_owned(),
                exp: 0,
                owner: true,
            });
        }
        let now = self.now();
        let session = read_session(incoming.cookie(SESSION_COOKIE)?, &config.secret, now)?;
        let owner = match access(config, &session.sub, now) {
            Access::Owner => true,
            Access::Allowed => false,
            Access::Claim | Access::Denied => return None,
        };
        let name = Some(session.name).filter(|name| !name.is_empty());
        Some(Viewer {
            id: session.sub,
            name: name.unwrap_or_else(|| "已登录".to_owned()),
            exp: session.exp,
            owner,
        })
    }

    // -- members -------------------------------------------------------------------------

    fn members(&self, viewer: &Viewer, config: &Config) -> Answer {
        let data = self.people.snapshot();
        let mut requests: Vec<people::Request> = data.requests.into_values().collect();
        let time = |item: &people::Request| {
            if item.last == 0.0 {
                item.asked
            } else {
                item.last
            }
        };
        requests.sort_by(|one, other| time(other).total_cmp(&time(one)));
        let allowed: Vec<Member> = config
            .allow
            .iter()
            .map(|open_id| Member {
                open_id: open_id.clone(),
                name: self.people.name(open_id).unwrap_or_else(|| {
                    let start: String = open_id.chars().take(8).collect();
                    format!("{start}…")
                }),
            })
            .collect();
        let main = pages::members_main(
            config.owner_name.as_deref(),
            &allowed,
            &requests,
            config.notify.is_some(),
            &form_token(viewer, config),
            &self.tz,
        );
        Ok(plain_page("成员 · 自动执行看板", &main, viewer))
    }

    fn confirm(&self, id: &str, approve: bool, viewer: &Viewer, config: &Config) -> Answer {
        let Some(item) = self.people.get(id) else {
            let lines = ["可能已经过期，去「成员」页看看。"];
            return Ok(Response::message(404, "没有这条申请", &lines, TO_MEMBERS));
        };
        let main = pages::confirm_main(&item, approve, &form_token(viewer, config));
        Ok(plain_page("审批 · 自动执行看板", &main, viewer))
    }

    fn post(&self, path: &str, incoming: &Incoming, config: &Config) -> Answer {
        let Some(viewer) = self.viewer(incoming, config) else {
            let lines = ["请重新打开看板登录。"];
            return Ok(Response::message(401, "登录已过期", &lines, TO_LOGIN));
        };
        if !viewer.owner {
            return Ok(only_the_owner());
        }
        if incoming.body.len() > MAX_BODY {
            return Ok(Response::text(413, "too large"));
        }
        let Some(form) = fields(&String::from_utf8_lossy(&incoming.body), 10) else {
            return Ok(Response::text(400, "too many fields"));
        };
        let field = |key: &str| form.get(key).map_or("", String::as_str);
        if !same(field("csrf"), &form_token(&viewer, config)) {
            let lines = ["请回到「成员」页重新操作。"];
            return Ok(Response::message(403, "页面已过期", &lines, TO_MEMBERS));
        }
        match (request_id(path), field("do")) {
            (Some(id), "approve") => self.decide(id, true),
            (Some(id), "deny") => self.decide(id, false),
            (None, "remove") if path == "/admin/people" => self.remove(field("open_id")),
            _ => Ok(Response::message(404, "没有这个操作", &[], TO_MEMBERS)),
        }
    }

    fn decide(&self, id: &str, approve: bool) -> Answer {
        let Some(item) = self.people.get(id) else {
            return Ok(Response::message(404, "没有这条申请", &[], TO_MEMBERS));
        };
        self.update(|config| {
            let listed = config.allow.contains(&item.open_id);
            if approve {
                if config.owner.as_ref() == Some(&item.open_id) || listed {
                    return false;
                }
                config.allow.push(item.open_id.clone());
                return true;
            }
            config.allow.retain(|person| *person != item.open_id);
            listed
        })?;
        self.people.decide(id, approve)?;
        let name = Some(item.name).filter(|name| !name.is_empty());
        let name = name.as_deref().unwrap_or(people::NAMELESS);
        let (title, line) = if approve {
            log(&format!("看板批准：{name}"));
            (format!("已批准 {name}"), "对方重新打开看板就能看到了。")
        } else {
            log(&format!("看板拒绝申请：{name}"));
            (format!("已拒绝 {name}"), "七天内对方再申请也不会提醒你。")
        };
        Ok(Response::message(200, &title, &[line], TO_MEMBERS))
    }

    fn remove(&self, open_id: &str) -> Answer {
        let name = self.people.name(open_id);
        let name = name.as_deref().unwrap_or("这个人");
        let removed = self.update(|config| {
            let before = config.allow.len();
            config.allow.retain(|person| person != open_id);
            config.allow.len() < before
        })?;
        if !removed {
            let lines = ["白名单里没有这个人。"];
            return Ok(Response::message(200, "没有变化", &lines, TO_MEMBERS));
        }
        log(&format!("看板移出：{name}"));
        let lines = ["已经立即生效，对方再打开会重新申请。"];
        Ok(Response::message(
            200,
            &format!("已移出 {name}"),
            &lines,
            TO_MEMBERS,
        ))
    }

    // -- pages ---------------------------------------------------------------------------

    fn overview(&self, viewer: &Viewer, partial: bool) -> Answer {
        let (entries, note) = match self.source.entries() {
            Ok(entries) => (entries, String::new()),
            Err(why) => (Vec::new(), note(&format!("登记表无法读取：{why}"))),
        };
        let console = self.source.console();
        let now = self.local_now();
        let boards: Vec<Board> = entries
            .iter()
            .map(|entry| self.source.board(entry, None, &now))
            .collect();
        let main = note + &pages::overview_main(&boards, &console);
        self.page("自动执行看板", main, viewer, &console, partial)
    }

    fn project(&self, name: &str, day: Option<&str>, viewer: &Viewer, partial: bool) -> Answer {
        let entries = self.source.entries().unwrap_or_default();
        let Some(entry) = entries.iter().find(|entry| entry.name == name) else {
            return Ok(Response::message(404, "没有这个项目", &[name], TO_BOARD));
        };
        let console = self.source.console();
        let board = self.source.board(entry, day, &self.local_now());
        let slot = Some(&console["projects"][name]).filter(|_| console["running"] == true);
        let main = pages::project_main(
            &board,
            &self.source.rounds(entry, &self.tz),
            &self.source.log_tail(name),
            slot,
        );
        let title = format!("{} · 自动执行看板", board.title);
        self.page(&title, main, viewer, &console, partial)
    }

    fn page(
        &self,
        title: &str,
        main: String,
        viewer: &Viewer,
        console: &Value,
        partial: bool,
    ) -> Answer {
        let stamp = self.local_now().strftime("%H:%M:%S").to_string();
        if partial {
            return Ok(Response::new(200, HTML, main).with("X-Board-Time", stamp));
        }
        let nonce = url_token::<16>()?;
        let cards = self.source.cards();
        let cards_note = match cards.paused_until {
            _ if !cards.on => note("飞书卡片已停发，进度只在这里更新。"),
            Some(until) => note(&format!(
                "飞书本月额度已用完，卡片暂停到 {} 自动恢复；这里照常更新。",
                when(Some(until), &self.tz)
            )),
            None => String::new(),
        };
        let html = pages::page(
            &main,
            &Frame {
                title,
                nonce: &nonce,
                stamp: &stamp,
                console: Some(console),
                user: Some(&viewer.name),
                note: &cards_note,
                admin: viewer.owner,
            },
        );
        Ok(Response::new(200, HTML, html).with("Content-Security-Policy", policy(Some(&nonce))))
    }
}

/// A page that does not refresh itself: a form must not be swapped out from under a tap.
fn plain_page(title: &str, main: &str, viewer: &Viewer) -> Response {
    let html = pages::page(
        main,
        &Frame {
            title,
            user: Some(&viewer.name),
            admin: viewer.owner,
            ..Frame::default()
        },
    );
    Response::new(200, HTML, html).with("Content-Security-Policy", policy(None))
}

fn only_the_owner() -> Response {
    Response::message(403, "只有管理员能管理成员", &[], TO_BOARD)
}

fn app_unusable(why: &str) -> Response {
    Response::message(503, "飞书应用配置不可用", &[why], None)
}

fn note(text: &str) -> String {
    format!("<div class=\"note\">{}</div>", escape(text))
}

fn callback_url(config: &Config) -> String {
    format!("{}/auth/callback", config.public_url)
}

/// Ties a form to the session of the person it was made for.
fn form_token(viewer: &Viewer, config: &Config) -> String {
    let text = format!("csrf|{}|{}", viewer.id, viewer.exp);
    keyed(config.secret.as_bytes(), text.as_bytes())
        .finalize()
        .into_bytes()
        .iter()
        .take(20)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Compare without telling by the time taken where two texts differ.
fn same(one: &str, other: &str) -> bool {
    one.len() == other.len()
        && one
            .bytes()
            .zip(other.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

fn policy(nonce: Option<&str>) -> String {
    let script = nonce.map_or_else(|| "'none'".to_owned(), |nonce| format!("'nonce-{nonce}'"));
    format!(
        "default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:; \
         script-src {script}; connect-src 'self'; base-uri 'none'; form-action 'self'; \
         frame-ancestors 'self' https://*.feishu.cn https://*.larksuite.com"
    )
}

/// Only a path on this site, never an absolute or protocol-relative address. Anything but plain
/// visible letters is refused too: a line break here would let a link write response headers.
fn safe_next(target: &str) -> &str {
    let is_path = target.starts_with('/')
        && !target.starts_with("//")
        && !target.contains('\\')
        && target.bytes().all(|byte| byte.is_ascii_graphic());
    if is_path {
        &target[..target.len().min(MAX_NEXT)]
    } else {
        "/"
    }
}

fn is_day(text: &str) -> bool {
    text.len() == 10
        && text.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// The request named by `/admin/requests/<id>`.
fn request_id(path: &str) -> Option<&str> {
    path.strip_prefix("/admin/requests/")
        .filter(|id| is_word(id, 8, 40))
}

type Fields = HashMap<String, String>;

/// The fields of a query or a form, each with its first value that is not empty; `None` when
/// there are more than `most`.
fn fields(text: &str, most: usize) -> Option<Fields> {
    let mut found = Fields::new();
    for (index, part) in text.split('&').enumerate() {
        if index >= most {
            return None;
        }
        if let Some((key, value)) = part.split_once('=').filter(|(_, value)| !value.is_empty()) {
            found.entry(decode(key)).or_insert_with(|| decode(value));
        }
    }
    Some(found)
}

fn decode(text: &str) -> String {
    let mut rest = text.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    while let Some((&first, after)) = rest.split_first() {
        let (byte, length) = match escaped(rest) {
            Some(byte) => (byte, 3),
            None if first == b'+' => (b' ', 1),
            None => (first, 1),
        };
        out.push(byte);
        rest = &after[length - 1..];
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The byte written as `%XX` at the start.
fn escaped(text: &[u8]) -> Option<u8> {
    let [b'%', high, low, ..] = text else {
        return None;
    };
    let digit = |byte: &u8| char::from(*byte).to_digit(16);
    u8::try_from(digit(high)? * 16 + digit(low)?).ok()
}

/// One line in the service's log, which is standard error.
fn log(text: &str) {
    let now = Timestamp::now().to_zoned_datetime(beijing());
    let text: String = text
        .chars()
        .map(|letter| if letter.is_control() { ' ' } else { letter })
        .collect();
    let _ = writeln!(io::stderr(), "{} {text}", now.strftime("%m-%d %H:%M:%S"));
}
