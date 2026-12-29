//! The board's settings: `dashboard.json` in the console directory (0600).
//!
//! Port of `autocontrol/dashboard/config.py`; both read and write the same file. `public_url` is
//! the HTTPS address people open. Feishu redirects back to `<public_url>/auth/callback`, which
//! must be listed as a redirect URL of the app. `app` names a private `lark_app.json` whose
//! `app_id` and `app_secret` sign people in. Only the owner and the open_ids in `allow` may view
//! the board. While no owner is set, the first person to sign in before `claim_until` becomes the
//! owner. `secret` signs the session cookies, so changing it signs everyone out.

use std::collections::HashSet;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::Serialize;
use serde_json::{Map, Value};

use super::notify::valid_hook;
use super::{is_word, random_token};
use crate::projects::expand_home;
use crate::storage;

pub const NAME: &str = "dashboard.json";
pub const DEFAULT_PORT: u16 = 8790;
/// How long, in seconds, the first person to sign in may become the owner.
pub const CLAIM_WINDOW: f64 = 24.0 * 3600.0;
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug)]
pub enum ConfigError {
    /// There is no settings file.
    Missing,
    Invalid(String),
    Io(io::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("dashboard.json 不存在"),
            Self::Invalid(why) => f.write_str(why),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<io::Error> for ConfigError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Result<T> = std::result::Result<T, ConfigError>;

fn invalid(why: &str) -> ConfigError {
    ConfigError::Invalid(why.to_owned())
}

/// The cloudflared tunnel that makes the board public.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tunnel {
    pub config: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Keys this program does not know; a save keeps them.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl Tunnel {
    fn parse(data: &Value) -> Result<Self> {
        let lacking = || invalid("tunnel 必须写明 cloudflared 配置文件 config");
        let mut other = data.as_object().cloned().ok_or_else(lacking)?;
        let Some(Value::String(config)) = other.remove("config") else {
            return Err(lacking());
        };
        let binary = match other.remove("binary") {
            None | Some(Value::Null) => None,
            Some(Value::String(binary)) => Some(binary),
            Some(_) => return Err(invalid("tunnel.binary 必须是路径")),
        };
        let name = match other.remove("name") {
            None | Some(Value::Null) => None,
            Some(name) => Some(
                tunnel_name(&name)
                    .ok_or_else(|| invalid("tunnel.name 只能用字母、数字、- 和 _"))?,
            ),
        };
        Ok(Self {
            config,
            binary,
            name,
            other,
        })
    }
}

/// A name of digits may be written as a number.
fn tunnel_name(value: &Value) -> Option<String> {
    let name = match value {
        Value::String(name) => name.clone(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    (is_word(&name, 1, 64) && name.starts_with(|first: char| first.is_ascii_alphanumeric()))
        .then_some(name)
}

/// The group bot that tells the owner about requests for access.
#[derive(Clone, PartialEq, Serialize)]
pub struct Notify {
    pub webhook: String,
    pub secret: Option<String>,
}

impl Notify {
    fn parse(data: &Value) -> Result<Self> {
        let webhook = data
            .get("webhook")
            .and_then(Value::as_str)
            .filter(|hook| valid_hook(hook))
            .ok_or_else(|| invalid("notify.webhook 必须是飞书群机器人的 webhook 地址"))?;
        let secret = match data.get("secret") {
            None | Some(Value::Null) => None,
            Some(Value::String(secret)) => Some(secret.clone()).filter(|secret| !secret.is_empty()),
            Some(_) => return Err(invalid("notify.secret 必须是字符串")),
        };
        Ok(Self {
            webhook: webhook.to_owned(),
            secret,
        })
    }
}

/// The field order is the key order in the file.
#[derive(Clone, PartialEq, Serialize)]
pub struct Config {
    pub enabled: bool,
    pub port: u16,
    /// `https://host[:port]`; empty when not set yet.
    pub public_url: String,
    /// The path of `lark_app.json`; empty when not set yet.
    pub app: String,
    pub owner: Option<String>,
    pub owner_name: Option<String>,
    pub allow: Vec<String>,
    pub claim_until: Option<f64>,
    pub secret: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<Tunnel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify: Option<Notify>,
}

/// The settings hold secrets, so none of them are shown.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config").finish_non_exhaustive()
    }
}

impl Config {
    /// New settings with a secret of their own.
    fn fresh() -> io::Result<Self> {
        Ok(Self {
            enabled: true,
            port: DEFAULT_PORT,
            public_url: String::new(),
            app: String::new(),
            owner: None,
            owner_name: None,
            allow: Vec::new(),
            claim_until: None,
            secret: random_token()?,
            tunnel: None,
            notify: None,
        })
    }

    pub fn parse(data: &Value) -> Result<Self> {
        let data = data
            .as_object()
            .ok_or_else(|| invalid("dashboard.json 必须是一个 JSON 对象"))?;
        let given = |key: &str| data.get(key).filter(|value| !value.is_null());
        let port = match data.get("port") {
            None => Some(DEFAULT_PORT),
            Some(port) => port
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .filter(|port| *port >= 1024),
        }
        .ok_or_else(|| invalid("port 必须是 1024–65535 之间的整数"))?;
        let secret = given("secret")
            .and_then(Value::as_str)
            .filter(|secret| secret.chars().count() >= 32)
            .ok_or_else(|| invalid("secret 缺失或太短"))?;
        let app = match given("app") {
            None => "",
            Some(app) => app
                .as_str()
                .ok_or_else(|| invalid("app 必须是 lark_app.json 的路径"))?,
        };
        let owner = given("owner")
            .map(|owner| open_id(owner).ok_or_else(|| invalid("owner 必须是 open_id（ou_ 开头）")))
            .transpose()?;
        let mut allow = match data.get("allow") {
            None => Some(Vec::new()),
            Some(allow) => allow
                .as_array()
                .and_then(|allow| allow.iter().map(open_id).collect()),
        }
        .ok_or_else(|| invalid("allow 必须是 open_id 列表"))?;
        let mut seen = HashSet::new();
        allow.retain(|person| seen.insert(person.clone()));
        let claim_until = given("claim_until")
            .map(|claim| {
                claim
                    .as_f64()
                    .filter(|claim| *claim >= 0.0)
                    .ok_or_else(|| invalid("claim_until 必须是时间戳"))
            })
            .transpose()?;
        Ok(Self {
            enabled: data.get("enabled") != Some(&Value::Bool(false)),
            port,
            app: app.to_owned(),
            owner,
            owner_name: given("owner_name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            allow,
            claim_until,
            secret: secret.to_owned(),
            tunnel: given("tunnel").map(Tunnel::parse).transpose()?,
            notify: given("notify").map(Notify::parse).transpose()?,
            public_url: match given("public_url") {
                None => String::new(),
                Some(Value::String(url)) => normalize_url(url)?,
                Some(_) => return Err(invalid("public_url 必须是字符串")),
            },
        })
    }

    /// Readable lines for the command line; never the secret.
    pub fn summary(&self, now: f64) -> Vec<String> {
        fn or_unset(text: &str) -> &str {
            if text.is_empty() { "未设置" } else { text }
        }
        let who = match (&self.owner, self.claim_until) {
            (Some(owner), _) => {
                let name = self.owner_name.as_deref().filter(|name| !name.is_empty());
                let start: String = owner.chars().take(6).collect();
                format!("{}（{start}…）", name.unwrap_or("已设置"))
            }
            (None, Some(claim)) if claim > now => {
                format!("未设置：{} 前第一个登录的人成为管理员", local_minute(claim))
            }
            (None, _) => "未设置，认领已过期（运行 dashboard setup 重新开放 24 小时）".to_owned(),
        };
        let tunnel = self.tunnel.as_ref().map_or("未配置", |tunnel| {
            tunnel.name.as_deref().unwrap_or(&tunnel.config)
        });
        let notify = match &self.notify {
            None => "未配置（autocontrol dashboard webhook）",
            Some(notify) if notify.secret.is_some() => "群机器人（已开签名校验）",
            Some(_) => "群机器人",
        };
        vec![
            format!(
                "看板：{}，本机端口 {}",
                if self.enabled { "启用" } else { "停用" },
                self.port
            ),
            format!("公网地址：{}", or_unset(&self.public_url)),
            format!("飞书应用配置：{}", or_unset(&self.app)),
            format!("管理员：{who}"),
            format!("白名单：{} 人", self.allow.len()),
            format!("隧道：{tunnel}"),
            format!("申请通知：{notify}"),
        ]
    }
}

fn local_minute(seconds: f64) -> String {
    Timestamp::from_second(seconds as i64).map_or_else(
        |_| "?".to_owned(),
        |when| {
            when.to_zoned_datetime(TimeZone::system())
                .strftime("%m-%d %H:%M")
                .to_string()
        },
    )
}

/// A Feishu open_id: `ou_` and 8 to 64 characters.
pub(crate) fn open_id(value: &Value) -> Option<String> {
    let id = value.as_str()?;
    is_word(id.strip_prefix("ou_")?, 8, 64).then(|| id.to_owned())
}

/// `https://host[:port]` with no path; empty stays empty.
pub fn normalize_url(url: &str) -> Result<String> {
    if url.is_empty() {
        return Ok(String::new());
    }
    let not_https = || invalid("public_url 必须是 https:// 开头的地址");
    let (scheme, rest) = url.trim().split_once("://").ok_or_else(not_https)?;
    let (address, rest) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let (user, address) = match address.rsplit_once('@') {
        Some((_, address)) => (true, address),
        None => (false, address),
    };
    let (host, port) = address.split_once(':').unwrap_or((address, ""));
    // An IPv6 address is refused: Python wrote it back without its brackets.
    // Whitespace or ASCII control characters inside host are also refused.
    let bad_host = host.is_empty()
        || host.starts_with('[')
        || host
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_ascii_control());
    if !scheme.eq_ignore_ascii_case("https") || bad_host {
        return Err(not_https());
    }
    // An empty query or fragment says nothing.
    if user || !matches!(rest, "" | "/" | "?" | "#" | "/?" | "/#" | "?#" | "/?#") {
        return Err(invalid("public_url 只写到域名（和端口），不带路径"));
    }
    let host = host.to_lowercase();
    if port.is_empty() {
        return Ok(format!("https://{host}"));
    }
    let number = port
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| port.parse::<u16>().ok())
        .flatten()
        .ok_or_else(|| invalid("public_url 的端口无效"))?;
    Ok(match number {
        0 => format!("https://{host}"),
        number => format!("https://{host}:{number}"),
    })
}

pub fn path_for(console: &Path) -> PathBuf {
    console.join(NAME)
}

/// The validated settings.
pub fn load(path: &Path) -> Result<Config> {
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(expand_home(path))
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => ConfigError::Missing,
            _ => ConfigError::Io(error),
        })?;
    if source.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(invalid("dashboard.json 的权限必须是 0600"));
    }
    let mut raw = Vec::new();
    source.take(MAX_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_BYTES {
        return Err(invalid("dashboard.json 太大"));
    }
    let data: Value =
        serde_json::from_slice(&raw).map_err(|_| invalid("dashboard.json 不是合法的 JSON"))?;
    Config::parse(&data)
}

/// Replace the settings in one step, once they pass the file's own rules.
pub fn save(path: &Path, config: &Config) -> Result<()> {
    let path = expand_home(path);
    let config = Config::parse(&serde_json::to_value(config).map_err(io::Error::from)?)?;
    if let Some(folder) = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        storage::private_folder(folder)?;
    }
    storage::replace_json(&path, &config)?;
    Ok(())
}

/// What [`setup`] changes; `None` keeps what is set.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    /// Empty: not set.
    pub public_url: Option<String>,
    pub app: Option<PathBuf>,
    pub port: Option<u16>,
    /// `Some(None)` removes the tunnel.
    pub tunnel: Option<Option<Tunnel>>,
}

/// Create or update the settings; a new file gets its own secret and claim window.
pub fn setup(path: &Path, changes: Changes, now: f64) -> Result<Config> {
    let mut config = match load(path) {
        Err(ConfigError::Missing) => Config::fresh()?,
        loaded => loaded?,
    };
    if let Some(url) = changes.public_url {
        config.public_url = normalize_url(&url)?;
    }
    if let Some(app) = changes.app {
        config.app = expand_home(&app).to_string_lossy().into_owned();
    }
    if let Some(port) = changes.port {
        config.port = port;
    }
    if let Some(tunnel) = changes.tunnel {
        config.tunnel = tunnel;
    }
    if config.owner.is_none() {
        config.claim_until = Some(now + CLAIM_WINDOW);
    }
    save(path, &config)?;
    load(path)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};

    use serde_json::json;

    use super::*;

    const OWNER: &str = "ou_owner_0001";
    const HOOK: &str = "https://open.feishu.cn/open-apis/bot/v2/hook/abcd-1234";

    /// Settings with a valid secret and these fields.
    fn with(fields: Value) -> Result<Config> {
        let mut data = json!({"secret": "s".repeat(32)});
        data.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        Config::parse(&data)
    }

    #[test]
    fn a_new_file_is_private_and_has_its_own_secret() {
        let folder = tempfile::tempdir().unwrap();
        let path = path_for(&folder.path().join("console"));
        assert!(matches!(load(&path), Err(ConfigError::Missing)));
        let first = setup(&path, Changes::default(), 100.0).unwrap();
        assert_eq!(first.secret.len(), 64);
        assert_eq!(first.claim_until, Some(100.0 + CLAIM_WINDOW));
        assert_eq!((first.port, first.enabled), (DEFAULT_PORT, true));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);

        let changes = Changes {
            public_url: Some("https://Board.Example.com/".to_owned()),
            port: Some(9000),
            ..Changes::default()
        };
        let second = setup(&path, changes, 200.0).unwrap();
        assert_eq!(second.secret, first.secret);
        assert_eq!(second.public_url, "https://board.example.com");
        assert_eq!(second.port, 9000);
        assert_eq!(second.claim_until, Some(200.0 + CLAIM_WINDOW));
        assert_ne!(Config::fresh().unwrap().secret, first.secret);
    }

    #[test]
    fn with_an_owner_nobody_else_can_claim_the_board() {
        let folder = tempfile::tempdir().unwrap();
        let path = path_for(&folder.path().join("console"));
        save(&path, &with(json!({"owner": OWNER})).unwrap()).unwrap();
        let config = setup(&path, Changes::default(), 100.0).unwrap();
        assert_eq!(config.claim_until, None);
        assert_eq!(config.owner.as_deref(), Some(OWNER));
    }

    #[test]
    fn the_file_keeps_its_key_order_and_unknown_tunnel_keys() {
        let folder = tempfile::tempdir().unwrap();
        let path = path_for(&folder.path().join("console"));
        let config = with(json!({
            "tunnel": {"config": "/cfg/t.yml", "name": 7, "note": "kept"},
            "notify": {"webhook": HOOK, "secret": ""},
        }))
        .unwrap();
        save(&path, &config).unwrap();
        assert!(load(&path).unwrap() == config);
        let tunnel = config.tunnel.unwrap();
        assert_eq!(tunnel.name.as_deref(), Some("7"));
        assert_eq!(tunnel.other["note"], "kept");
        assert_eq!(config.notify.unwrap().secret, None);
        let text = fs::read_to_string(&path).unwrap();
        let places: Vec<usize> = [
            "enabled",
            "port",
            "public_url",
            "app",
            "owner",
            "owner_name",
            "allow",
            "claim_until",
            "secret",
            "tunnel",
            "notify",
        ]
        .iter()
        .map(|key| text.find(&format!("\n  \"{key}\":")).unwrap())
        .collect();
        assert!(places.is_sorted(), "{places:?}");
    }

    #[test]
    fn invalid_settings_are_named() {
        for (fields, why) in [
            (json!({"port": 80}), "port"),
            (json!({"port": 70000}), "port"),
            (json!({"port": 8790.0}), "port"),
            (json!({"port": null}), "port"),
            (json!({"secret": "short"}), "secret"),
            (json!({"app": 1}), "app"),
            (json!({"owner": "someone"}), "owner"),
            (json!({"allow": ["ou_short"]}), "allow"),
            (json!({"allow": null}), "allow"),
            (json!({"claim_until": -1}), "claim_until"),
            (json!({"claim_until": true}), "claim_until"),
            (json!({"tunnel": {}}), "tunnel"),
            (
                json!({"tunnel": {"config": "/c", "binary": 1}}),
                "tunnel.binary",
            ),
            (
                json!({"tunnel": {"config": "/c", "name": "-x"}}),
                "tunnel.name",
            ),
            (
                json!({"notify": {"webhook": "https://example.com"}}),
                "notify.webhook",
            ),
            (
                json!({"notify": {"webhook": HOOK, "secret": 1}}),
                "notify.secret",
            ),
            (json!({"public_url": 1}), "public_url"),
        ] {
            let error = with(fields.clone()).unwrap_err().to_string();
            assert!(error.starts_with(why), "{fields}: {error}");
        }
        assert!(Config::parse(&json!([])).is_err());
    }

    #[test]
    fn a_person_is_listed_once() {
        let config = with(json!({"allow": ["ou_bbbbbbbb", OWNER, "ou_bbbbbbbb"]})).unwrap();
        assert_eq!(config.allow, ["ou_bbbbbbbb", OWNER]);
    }

    #[test]
    fn a_public_address_is_https_without_a_path() {
        for (url, expected) in [
            ("", ""),
            (" https://Board.example.com/ ", "https://board.example.com"),
            ("HTTPS://a.example:8443", "https://a.example:8443"),
            ("https://a.example:", "https://a.example"),
            ("https://a.example/?", "https://a.example"),
        ] {
            assert_eq!(normalize_url(url).unwrap(), expected, "{url}");
        }
        for url in [
            " ",
            "a.example",
            "http://a.example",
            "https://",
            "https://:8443",
            "https://a.example/board",
            "https://a.example?x=1",
            "https://a.example#top",
            "https://me@a.example",
            "https://a.example:port",
            "https://a.example:70000",
            "https://[::1]",
            "https://a. example",
            "https://a.\texample",
            "https://a.\rexample",
            "https://a.\nexample",
        ] {
            assert!(normalize_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_file_others_can_read_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        let path = path_for(folder.path());
        setup(&path, Changes::default(), 0.0).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path).unwrap_err().to_string().contains("0600"));
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, "{").unwrap();
        assert!(load(&path).unwrap_err().to_string().contains("JSON"));
        fs::write(&path, " ".repeat(64 * 1024 + 1)).unwrap();
        assert!(load(&path).unwrap_err().to_string().contains("太大"));
    }

    #[test]
    fn the_summary_never_shows_a_secret() {
        let config = with(json!({
            "owner": OWNER,
            "owner_name": "管理员",
            "tunnel": {"config": "/cfg/t.yml"},
            "notify": {"webhook": HOOK, "secret": "bot-secret"},
        }))
        .unwrap();
        let text = config.summary(0.0).join("\n");
        assert!(text.contains("管理员：管理员（ou_own…）"), "{text}");
        assert!(text.contains("隧道：/cfg/t.yml") && text.contains("已开签名校验"));
        assert!(!text.contains("ssss") && !text.contains("bot-secret") && !text.contains(HOOK));
        assert!(!format!("{config:?}").contains("ssss"));

        let open = with(json!({"claim_until": 100})).unwrap();
        assert!(open.summary(50.0)[3].contains("前第一个登录的人成为管理员"));
        assert!(open.summary(150.0)[3].contains("认领已过期"));
    }
}
