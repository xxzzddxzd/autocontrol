//! The whole service without a socket. Feishu is never contacted.

use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU32, Ordering};

use tempfile::TempDir;

use super::*;
use crate::dashboard::config::Changes;

const URL: &str = "https://board.example.test";
const HOST: &str = "board.example.test";
const OWNER: &str = "ou_owner0000001";
const OTHER: &str = "ou_other0000002";
const HOOK: &str = "https://open.feishu.cn/open-apis/bot/v2/hook/test-hook-0001";
const DAY: u32 = 86400;

/// One project with one card; the cards are off when the first value is true.
#[derive(Default)]
pub(super) struct FakeSource(Arc<Mutex<(bool, Option<f64>)>>);

impl Source for FakeSource {
    fn entries(&self) -> Result<Vec<Entry>, String> {
        let entry = json!({
            "name": "alpha", "manifest": "/work/alpha/autocontrol.json", "private": "/cfg/alpha",
        });
        Ok(vec![Entry::parse(&entry).unwrap()])
    }

    fn console(&self) -> Value {
        json!({"running": true, "projects": {"alpha": {"state": "running", "pid": 7}}})
    }

    fn cards(&self) -> CardsState {
        let (off, paused_until) = *self.0.lock().unwrap();
        CardsState {
            on: !off,
            paused_until,
        }
    }

    fn board(&self, entry: &Entry, day: Option<&str>, _: &ZonedDateTime) -> Board {
        Board {
            name: entry.name.clone(),
            title: "Alpha".to_owned(),
            day: Some(day.unwrap_or("2026-11-25").to_owned()),
            today: Some("2026-11-25".to_owned()),
            card: Some(json!({
                "config": {"summary": {"content": "下次 21:15 · 3/4"}},
                "header": {"template": "blue", "title": {"content": "Alpha"}},
                "body": {"elements": [{"tag": "markdown", "content": "<script>x</script> **完成**"}]},
            })),
            ..Board::default()
        }
    }

    fn rounds(&self, _: &Entry, _: &TimeZone) -> Vec<Round> {
        Vec::new()
    }

    fn log_tail(&self, _: &str) -> Vec<String> {
        vec!["11-25 14:00:00 开始一轮".to_owned()]
    }
}

type Sent = Arc<Mutex<Vec<(String, Value, Option<String>)>>>;

struct Harness {
    _folder: TempDir,
    path: PathBuf,
    app: App,
    /// Who signs in at Feishu: the open_id and the name.
    person: Arc<Mutex<(&'static str, &'static str)>>,
    cards: Arc<Mutex<(bool, Option<f64>)>>,
    time: Arc<AtomicU32>,
    sent: Sent,
}

fn visit(method: &str, target: &str, headers: &[(&str, &str)], body: &str) -> Incoming {
    Incoming {
        method: method.to_owned(),
        target: target.to_owned(),
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        body: body.as_bytes().to_vec(),
    }
}

fn body(response: &Response) -> &str {
    std::str::from_utf8(&response.body).unwrap()
}

fn header<'a>(response: &'a Response, name: &str) -> &'a str {
    let mut found = response.headers.iter().filter(|(key, _)| *key == name);
    found.next().map_or("", |(_, value)| value)
}

fn cookie(response: &Response, name: &str) -> Option<String> {
    let cookies = response
        .headers
        .iter()
        .filter(|(key, _)| *key == "Set-Cookie");
    cookies
        .filter_map(|(_, value)| value.split_once('='))
        .find(|(key, _)| *key == name)
        .and_then(|(_, rest)| rest.split(';').next().map(str::to_owned))
}

/// The hidden fields of a page; of fields with one name, the last.
fn form(html: &str) -> Fields {
    html.split("<input type=\"hidden\" name=\"")
        .skip(1)
        .map(|part| {
            let (name, rest) = part.split_once("\" value=\"").unwrap();
            (name.to_owned(), rest.split('"').next().unwrap().to_owned())
        })
        .collect()
}

impl Harness {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let app_file = folder.path().join("lark_app.json");
        let app = json!({"app_id": "cli_board", "app_secret": "test_only", "chat_id": "oc_test"});
        fs::write(&app_file, app.to_string()).unwrap();
        fs::set_permissions(&app_file, fs::Permissions::from_mode(0o600)).unwrap();
        let path = folder.path().join("console").join(config::NAME);
        let changes = Changes {
            public_url: Some(URL.to_owned()),
            app: Some(app_file),
            ..Changes::default()
        };
        config::setup(&path, changes, 1000.0).unwrap();

        let person = Arc::new(Mutex::new((OWNER, "管理员")));
        let time = Arc::new(AtomicU32::new(1000));
        let sent = Sent::default();
        let source = FakeSource::default();
        let cards = Arc::clone(&source.0);
        let (who, clock, posted) = (Arc::clone(&person), Arc::clone(&time), Arc::clone(&sent));
        let outside = Outside {
            fetch: Box::new(move |_, ask| {
                let (open_id, name) = *who.lock().unwrap();
                Ok(match ask {
                    Ask::Post(_) => json!({"code": 0, "access_token": "u-test"}),
                    Ask::Get(_) => json!({"code": 0, "data": {"open_id": open_id, "name": name}}),
                })
            }),
            notifier: Arc::new(move |hook, card, secret| {
                let secret = secret.map(str::to_owned);
                let mut posted = posted.lock().unwrap();
                posted.push((hook.to_owned(), card.clone(), secret));
                Ok(())
            }),
            clock: Arc::new(move || f64::from(clock.load(Ordering::Relaxed))),
            background: false,
        };
        let app = App::with(&path, Box::new(source), false, outside).unwrap();
        Self {
            _folder: folder,
            path,
            app,
            person,
            cards,
            time,
            sent,
        }
    }

    fn get(&self, target: &str, cookies: &str) -> Response {
        let headers = [("Host", HOST), ("Cookie", cookies)];
        self.app.handle(&visit("GET", target, &headers, ""))
    }

    fn see(&self, target: &str, session: &str) -> Response {
        self.get(target, &format!("other=1; {SESSION_COOKIE}={session}"))
    }

    fn post(&self, target: &str, fields: &Fields, session: &str) -> Response {
        let cookies = format!("{SESSION_COOKIE}={session}");
        let body: Vec<String> = fields
            .iter()
            .map(|(key, value)| format!("{key}={}", url_encode(value)))
            .collect();
        let headers = [("host", HOST), ("cookie", cookies.as_str())];
        self.app
            .handle(&visit("POST", target, &headers, &body.join("&")))
    }

    /// Begin a sign-in: its state, which is also the browser's cookie.
    fn begin(&self, next: &str) -> String {
        let start = self.get(&format!("/login?next={next}"), "");
        assert_eq!(start.status, 302);
        let location = header(&start, "Location");
        let (_, query) = location.split_once('?').unwrap();
        let state = fields(query, 20).unwrap().remove("state").unwrap();
        assert_eq!(cookie(&start, LOGIN_COOKIE).as_ref(), Some(&state));
        state
    }

    fn come_back(&self, state: &str, browser: &str) -> Response {
        let target = format!("/auth/callback?code=code-1234567890&state={state}");
        self.get(&target, &format!("{LOGIN_COOKIE}={browser}"))
    }

    fn sign_in(&self, next: &str) -> Response {
        let state = self.begin(next);
        self.come_back(&state, &state)
    }

    fn session(&self) -> String {
        cookie(&self.sign_in("/"), SESSION_COOKIE).expect("a session")
    }

    fn sign_in_as(&self, open_id: &'static str, name: &'static str) -> Response {
        *self.person.lock().unwrap() = (open_id, name);
        self.sign_in("/")
    }

    fn config(&self) -> Config {
        config::load(&self.path).unwrap()
    }

    fn edit(&self, change: impl FnOnce(&mut Config)) {
        let mut config = self.config();
        change(&mut config);
        config::save(&self.path, &config).unwrap();
    }

    fn with_hook(&self) {
        self.edit(|config| {
            config.notify = Some(Notify {
                webhook: HOOK.to_owned(),
                secret: Some("sig-secret".to_owned()),
            });
        });
    }

    fn notices(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

#[test]
fn pages_need_a_session() {
    let board = Harness::new();
    let response = board.get("/p/alpha?day=2026-11-24", "");
    assert_eq!(response.status, 302);
    assert_eq!(
        header(&response, "Location"),
        "/login?next=%2Fp%2Falpha%3Fday%3D2026-11-24"
    );
    let headers = [("Host", HOST), ("X-Board-Partial", "1")];
    let status = |method, target, headers: &[(&str, &str)]| {
        let incoming = visit(method, target, headers, "");
        board.app.handle(&incoming).status
    };
    assert_eq!(status("GET", "/", &headers), 401);
    assert_eq!(status("GET", "/", &[("Host", "evil.example")]), 421);
    assert_eq!(status("GET", "/", &[("Host", "127.0.0.1:1")]), 421);
    assert_eq!(status("GET", "/", &[("Host", "127.0.0.1:8790")]), 302);
    assert_eq!(
        status("GET", "/", &[("Host", "BOARD.example.test:443")]),
        302
    );
    assert_eq!(status("GET", "/healthz", &[("Host", "evil.example")]), 200);
    assert_eq!(status("PUT", "/", &headers), 405);
    let long = format!("/{}", "x".repeat(MAX_URL));
    assert_eq!(status("GET", &long, &headers), 414);
}

#[test]
fn the_first_sign_in_claims_the_board() {
    let board = Harness::new();
    let done = board.sign_in("/p/alpha");
    assert_eq!((done.status, header(&done, "Location")), (302, "/p/alpha"));
    let set = done.headers.iter().map(|(_, value)| value);
    let session = set.clone().find(|value| value.starts_with("__Host-board="));
    for flag in ["Secure", "HttpOnly", "SameSite=Lax", "Path=/"] {
        assert!(session.unwrap().contains(flag));
    }
    let config = board.config();
    assert_eq!(config.owner.as_deref(), Some(OWNER));
    assert_eq!(config.owner_name.as_deref(), Some("管理员"));
    assert_eq!(config.claim_until, None);
    let page = board.see("/", &cookie(&done, SESSION_COOKIE).unwrap());
    assert!(page.status == 200 && body(&page).contains("Alpha"));
    let policy = header(&page, "Content-Security-Policy");
    let (_, nonce) = policy.split_once("'nonce-").unwrap();
    let nonce = nonce.split('\'').next().unwrap();
    assert!(body(&page).contains(&format!("<script nonce=\"{nonce}\">")));
}

#[test]
fn others_need_the_white_list() {
    let board = Harness::new();
    board.session();
    let denied = board.sign_in_as(OTHER, "同事");
    assert!(denied.status == 403 && body(&denied).contains("同事"));
    assert!(!body(&denied).contains(OTHER) && cookie(&denied, SESSION_COOKIE).is_none());
    assert!(body(&denied).contains("「成员」页批准") && board.notices() == 0);
    board.edit(|config| config.allow.push(OTHER.to_owned()));
    let session = board.session();
    assert_eq!(board.see("/", &session).status, 200);
    assert_eq!(board.see("/admin", &session).status, 403);
    assert!(!body(&board.see("/", &session)).contains("/admin"));
    board.edit(|config| config.allow.clear());
    assert_eq!(board.see("/", &session).status, 302);
}

#[test]
fn only_the_browser_that_began_finishes_a_sign_in_once() {
    let board = Harness::new();
    let state = board.begin("/");
    assert_eq!(board.come_back(&state, "someone-else").status, 400);
    assert_eq!(board.come_back(&state, "").status, 400);
    assert_eq!(board.come_back(&state, &state).status, 302);
    assert_eq!(board.come_back(&state, &state).status, 400);
    assert_eq!(
        board.get("/auth/callback?error=access_denied", "").status,
        403
    );
}

#[test]
fn a_sign_in_returns_to_this_site() {
    let board = Harness::new();
    for next in [
        "//evil.example",
        "https://evil.example",
        "/%5Cevil.example",
        "/%0d%0aSet-Cookie:%20a=b",
    ] {
        let done = board.sign_in(next);
        assert_eq!(header(&done, "Location"), "/", "{next}");
    }
}

#[test]
fn a_login_waits_for_an_address() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("console").join(config::NAME);
    let app = App::new(&path, Box::new(FakeSource::default()), false).unwrap();
    let login = visit("GET", "/login", &[("Host", "127.0.0.1:8790")], "");
    let missing = app.handle(&login);
    assert!(missing.status == 503 && body(&missing).contains("看板设置有误"));
    config::setup(&path, Changes::default(), 0.0).unwrap();
    let waiting = app.handle(&login);
    assert!(waiting.status == 503 && body(&waiting).contains("看板还没配置好"));
}

#[test]
fn a_refresh_gets_only_the_main_part() {
    let board = Harness::new();
    let session = format!("{SESSION_COOKIE}={}", board.session());
    let headers = [
        ("Host", HOST),
        ("Cookie", session.as_str()),
        ("X-Board-Partial", "1"),
    ];
    let page = board.app.handle(&visit("GET", "/p/alpha", &headers, ""));
    assert!(page.status == 200 && !header(&page, "X-Board-Time").is_empty());
    let html = body(&page);
    assert!(!html.contains("<html") && html.contains("&lt;script&gt;"));
    assert!(!html.contains("<script>x") && html.contains("pid 7"));
    assert_eq!(board.get("/p/missing", &session).status, 404);
    assert_eq!(board.get("/nothing", &session).status, 404);
}

#[test]
fn a_note_says_when_cards_are_off() {
    let board = Harness::new();
    let session = board.session();
    let page = || body(&board.see("/", &session)).to_owned();
    assert!(!page().contains("飞书卡片已停发"));
    *board.cards.lock().unwrap() = (true, None);
    assert!(page().contains("飞书卡片已停发"));
    // 2026-12-01 00:05 in Beijing.
    *board.cards.lock().unwrap() = (false, Some(1_796_054_700.0));
    let paused = page();
    assert!(paused.contains("额度已用完") && paused.contains("12-01 00:05"));
}

#[test]
fn a_preview_needs_no_sign_in_and_no_settings() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join(config::NAME);
    let app = App::new(&path, Box::new(FakeSource::default()), true).unwrap();
    let page = app.handle(&visit("GET", "/", &[("Host", "127.0.0.1:8798")], ""));
    assert_eq!(page.status, 200);
}

#[test]
fn the_owner_hears_about_a_request_once_a_day() {
    let board = Harness::new();
    board.with_hook();
    let owner = board.session();
    let first = board.sign_in_as(OTHER, "同事");
    assert!(first.status == 403 && body(&first).contains("已经通知管理员"));
    let (hook, card, secret) = board.sent.lock().unwrap()[0].clone();
    assert_eq!(
        (hook.as_str(), secret.as_deref()),
        (HOOK, Some("sig-secret"))
    );
    let link = |index: usize| {
        let link = &card["elements"][2]["actions"][index]["multi_url"]["url"];
        link.as_str().unwrap().to_owned()
    };
    let id = board.app.people.snapshot().requests.into_keys().next();
    let base = format!("{URL}/admin/requests/{}", id.unwrap());
    assert_eq!(link(0), format!("{base}?do=approve"));
    assert_eq!(link(1), format!("{base}?do=deny"));
    assert_eq!(link(2), format!("{URL}/admin"));
    assert!(!card.to_string().contains(OTHER) && card.to_string().contains("同事"));
    board.sign_in("/");
    assert_eq!(board.notices(), 1);
    board.time.fetch_add(DAY, Ordering::Relaxed);
    board.sign_in("/");
    assert_eq!(board.notices(), 2);
    let members = board.see("/admin", &owner);
    assert!(body(&members).contains("待批准") && body(&members).contains("同事"));
}

#[test]
fn the_owner_approves_with_one_more_tap() {
    let board = Harness::new();
    let owner = board.session();
    board.sign_in_as(OTHER, "同事");
    let id = board.app.people.snapshot().requests.into_keys().next();
    let target = format!("/admin/requests/{}", id.unwrap());
    let link = format!("{target}?do=approve");
    assert_eq!(board.get(&link, "").status, 302);
    let page = board.see(&link, &owner);
    assert!(body(&page).contains("让 同事 查看看板？") && !body(&page).contains("<script"));
    let mut fields = form(body(&page));
    assert_eq!(fields["do"], "approve");
    let token = fields.insert("csrf".to_owned(), "x".repeat(40)).unwrap();
    assert_eq!(board.post(&target, &fields, &owner).status, 403);
    assert!(board.config().allow.is_empty());
    fields.insert("csrf".to_owned(), token);
    let done = board.post(&target, &fields, &owner);
    assert!(done.status == 200 && body(&done).contains("已批准 同事"));
    assert_eq!(board.config().allow, [OTHER]);
    let colleague = board.session();
    fields.insert("do".to_owned(), "deny".to_owned());
    assert_eq!(board.post(&target, &fields, &colleague).status, 403);
}

#[test]
fn refusing_and_removing_take_effect_at_once() {
    let board = Harness::new();
    board.with_hook();
    let owner = board.session();
    board.sign_in_as(OTHER, "同事");
    let id = board.app.people.snapshot().requests.into_keys().next();
    let target = format!("/admin/requests/{}", id.unwrap());
    let page = board.see(&format!("{target}?do=deny"), &owner);
    let fields = form(body(&page));
    assert_eq!(fields["do"], "deny");
    let done = board.post(&target, &fields, &owner);
    assert!(body(&done).contains("已拒绝 同事"));
    let again = board.sign_in("/");
    assert!(body(&again).contains("没有批准") && board.notices() == 1);
    board.time.fetch_add(8 * DAY, Ordering::Relaxed);
    board.sign_in("/");
    assert_eq!(board.notices(), 2);

    board.edit(|config| config.allow.push(OTHER.to_owned()));
    let page = board.see("/admin", &owner);
    assert!(body(&page).contains("移出"));
    let mut fields = form(body(&page));
    fields.insert("do".to_owned(), "remove".to_owned());
    fields.insert("open_id".to_owned(), OTHER.to_owned());
    let removed = board.post("/admin/people", &fields, &owner);
    assert!(removed.status == 200 && body(&removed).contains("已移出 同事"));
    assert!(board.config().allow.is_empty());
    let same = board.post("/admin/people", &fields, &owner);
    assert!(body(&same).contains("没有变化"));
}

#[test]
fn a_change_needs_a_session_and_stays_small() {
    let board = Harness::new();
    let mut fields = Fields::from([("do".to_owned(), "remove".to_owned())]);
    assert_eq!(board.post("/admin/people", &fields, "none").status, 401);
    let owner = board.session();
    assert_eq!(board.post("/admin/people", &fields, &owner).status, 403);
    fields.insert("x".to_owned(), "x".repeat(9000));
    assert_eq!(board.post("/admin/people", &fields, &owner).status, 413);
}

#[test]
fn fields_are_decoded_as_a_form_writes_them() {
    let found = fields("a=1%2B1+%E5%90%8C&a=2&b=&c&d=%zz%4&e=&e=5", 20).unwrap();
    let expected = [("a", "1+1 同"), ("d", "%zz%4"), ("e", "5")];
    let expected = expected.map(|(key, value)| (key.to_owned(), value.to_owned()));
    assert_eq!(found, Fields::from(expected));
    assert!(fields("a=1&b=2&c=3", 2).is_none());
}
