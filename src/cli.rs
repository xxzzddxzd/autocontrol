//! The command line.
//!
//! Port of `autocontrol/cli.py`. Results go to standard output, problems to standard error; the
//! exit code is 0 for success, 2 for a wrong command line and 3 for a project that has not passed
//! admission.

use std::env;
use std::fmt::Display;
use std::fs;
use std::io::{self, Write};
use std::path::{self, Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use jiff::Timestamp;
use jiff::civil::Date;
use serde::Serialize;
use serde_json::{Value, json};

use crate::admission::{self, Check, admitted, format_report};
use crate::autostart::{self, Agent};
use crate::board::card::elements::tags;
use crate::board::preview::card_html;
use crate::console::{Console, HELPER_ELSEWHERE, Reason};
use crate::dashboard::config::{self as board, Changes, ConfigError, Notify};
use crate::dashboard::data::Files;
use crate::dashboard::notify::{self, NotifyError, text_message};
use crate::dashboard::server::{self, App};
use crate::lark::client::{self, FeishuClient};
use crate::lark::publisher::{self, CardPublisher};
use crate::lark::switch::{CardsState, cards_state, cards_switch_path, epoch, set_cards};
use crate::locks::{self, LockError};
use crate::metrics::{self, MetricsStore};
use crate::projects::manifest::ManifestProject;
use crate::projects::yslzm::demo::{Stage, demo_snapshot};
use crate::projects::{self, Options, Project};
use crate::registry::{self, Entry};
use crate::runner::{Round, RoundResult, RoundRunner};
use crate::schedule::beijing;
use crate::schemas;
use crate::service::{self, Start};
use crate::stop::Stop;

/// How long the last card may take when a command ends.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);

/// 本地自动执行总控台
#[derive(Parser)]
#[command(name = "autocontrol", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Which project, and what to set instead of its own defaults.
#[derive(Args)]
struct Target {
    /// 内置适配器项目名
    #[arg(long, default_value = "yslzm")]
    project: String,
    /// 协议项目的接入清单 autocontrol.json
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// 覆盖执行器所在目录
    #[arg(long)]
    workdir: Option<PathBuf>,
    /// 覆盖私有目录（锁、结果、指标、卡片绑定）
    #[arg(long)]
    private: Option<PathBuf>,
    /// 运行执行器的 Python 解释器
    #[arg(long)]
    python: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BoardAction {
    Serve,
    Setup,
    Status,
    Allow,
    Deny,
    Webhook,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CardsAction {
    On,
    Off,
    Status,
}

#[derive(Subcommand)]
enum Command {
    /// 总控主进程：按项目登记表统一调度所有项目
    Console {
        /// 项目登记表（默认 ~/.config/autocontrol/console/projects.json）
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// 网页看板：总控托管运行；setup / status / allow / deny / webhook 管理设置
    Dashboard {
        #[arg(value_enum, default_value = "serve")]
        action: BoardAction,
        /// allow / deny 的 open_id；webhook 的 test / off
        value: Option<String>,
        /// 项目登记表（默认同 console）
        #[arg(long)]
        registry: Option<PathBuf>,
        /// setup：看板的公网地址（https://…）
        #[arg(long)]
        url: Option<String>,
        /// setup：用来登录的飞书应用配置 lark_app.json
        #[arg(long)]
        app: Option<PathBuf>,
        /// 本机端口（setup 写进设置；--dev 时临时用）
        #[arg(long)]
        port: Option<u16>,
        /// 本机预览：不登录，只在 127.0.0.1 上
        #[arg(long)]
        dev: bool,
    },
    /// 飞书卡片总开关：off 只存本地给看板用，on 恢复发送（也解除额度暂停）
    Cards {
        #[arg(value_enum)]
        state: CardsAction,
        /// 项目登记表（默认同 console）
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// 用 launchd 在登录时启动总控，崩溃时自动拉起
    Autostart {
        /// 取消开机自启（会停掉 launchd 启动的总控）
        #[arg(long)]
        disable: bool,
    },
    /// 登记项目，交给总控统一调度（上线）
    Register {
        #[command(flatten)]
        target: Target,
        /// 项目登记表（默认同 console）
        #[arg(long)]
        registry: Option<PathBuf>,
        /// 登记但暂停调度
        #[arg(long)]
        disable: bool,
        /// 跳过准入记录校验（仅调试）
        #[arg(long)]
        skip_admission: bool,
    },
    /// 从登记表移除项目（下线）
    Unregister {
        /// 项目名
        name: String,
        /// 项目登记表（默认同 console）
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// 列出登记的项目和总控运行状态
    Projects {
        /// 项目登记表（默认同 console）
        #[arg(long)]
        registry: Option<PathBuf>,
        /// 输出 JSON
        #[arg(long)]
        json: bool,
    },
    /// 单个项目的常驻调度（总控为每个登记项目各启动一个）
    Serve {
        #[command(flatten)]
        target: Target,
        /// 启动后先只读发现计划
        #[arg(long)]
        observe_first: bool,
        /// 不登录，沿用已保存的卡片，等下一轮（总控代码更新后用）
        #[arg(long)]
        resume: bool,
        /// 启动原因（写进调度日志）
        #[arg(long, default_value = "manual", value_parser = parse_reason)]
        reason: Reason,
        /// 跳过准入记录校验（仅调试）
        #[arg(long)]
        skip_admission: bool,
    },
    /// 立即执行一轮
    Once {
        #[command(flatten)]
        target: Target,
        /// 只读发现当日计划并更新卡片
        #[arg(long)]
        observe_only: bool,
        /// 只执行一个阶段
        #[arg(long)]
        phase: Option<String>,
        /// 跳过准入记录校验（仅调试）
        #[arg(long)]
        skip_admission: bool,
    },
    /// 准入检查（协议项目）
    Check {
        #[command(flatten)]
        target: Target,
        /// 只校验清单，不运行脚本
        #[arg(long = "static")]
        only_static: bool,
        /// 只读发现次数，≥2 时检查一致性
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        /// 输出 JSON 报告
        #[arg(long)]
        json: bool,
    },
    /// 运行指标与健康检查
    Metrics {
        #[command(flatten)]
        target: Target,
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..))]
        days: u32,
        /// 输出 JSON
        #[arg(long)]
        json: bool,
    },
    /// 本地渲染卡片 JSON / HTML 预览
    Preview {
        #[command(flatten)]
        target: Target,
        /// 展示快照 JSON 文件；缺省使用示例数据
        #[arg(long)]
        snapshot: Option<PathBuf>,
        /// 示例数据的阶段
        #[arg(long, value_enum, default_value = "running")]
        demo: Stage,
        /// 卡片 JSON 输出文件（缺省打印）
        #[arg(long)]
        out: Option<PathBuf>,
        /// 同时输出 HTML 示意预览
        #[arg(long)]
        html: Option<PathBuf>,
    },
    /// 导出协议 JSON Schema（清单 / 事件 / 结果）
    Schema {
        /// 输出目录
        #[arg(long, default_value = "docs/schemas")]
        out: PathBuf,
    },
    /// 列出机器人所在的群（查 chat_id）
    Chats {
        #[command(flatten)]
        target: Target,
    },
}

fn parse_reason(text: &str) -> Result<Reason, String> {
    Reason::parse(text).ok_or_else(|| {
        let known = Reason::ALL.map(Reason::as_str);
        format!("choose from {}", known.join(", "))
    })
}

/// Why a command could not do its work, and the exit code that says so.
#[derive(Debug)]
struct Failure {
    code: i32,
    text: String,
}

impl Failure {
    fn new(code: i32, text: impl Into<String>) -> Self {
        Self {
            code,
            text: text.into(),
        }
    }
}

fn failed(error: impl Display) -> Failure {
    Failure::new(1, error.to_string())
}

type Outcome = Result<i32, Failure>;

/// Run the command this process was started with; its exit code.
pub fn main() -> i32 {
    match run(Cli::parse().command) {
        Ok(code) => code,
        Err(failure) => {
            warn(&failure.text);
            failure.code
        }
    }
}

fn run(command: Command) -> Outcome {
    match command {
        Command::Console { registry } => console(registry.as_deref()),
        Command::Dashboard {
            action,
            value,
            registry,
            url,
            app,
            port,
            dev,
        } => {
            let changes = Changes {
                public_url: url,
                app,
                port,
                tunnel: None,
            };
            dashboard(action, dev, value.as_deref(), registry.as_deref(), changes)
        }
        Command::Cards { state, registry } => cards(state, registry.as_deref()),
        Command::Autostart { disable } => autostart(disable),
        Command::Register {
            target,
            registry,
            disable,
            skip_admission,
        } => register(&target, registry.as_deref(), !disable, skip_admission),
        Command::Unregister { name, registry } => unregister(&name, registry.as_deref()),
        Command::Projects { registry, json } => list_projects(registry.as_deref(), json),
        Command::Serve {
            target,
            observe_first,
            resume,
            reason,
            skip_admission,
        } => {
            let start = if resume {
                Start::Resume
            } else if observe_first {
                Start::ObserveFirst
            } else {
                Start::CatchUp
            };
            serve(&target, start, reason, skip_admission)
        }
        Command::Once {
            target,
            observe_only,
            phase,
            skip_admission,
        } => once(&target, observe_only, phase, skip_admission),
        Command::Check {
            target,
            only_static,
            repeat,
            json,
        } => check(&target, !only_static, repeat, json),
        Command::Metrics { target, days, json } => show_metrics(&target, days, json),
        Command::Preview {
            target,
            snapshot,
            demo,
            out,
            html,
        } => preview(
            &target,
            snapshot.as_deref(),
            demo,
            out.as_deref(),
            html.as_deref(),
        ),
        Command::Schema { out } => {
            for path in schemas::export(&out).map_err(failed)? {
                say(path.display());
            }
            Ok(0)
        }
        Command::Chats { target } => chats(&target),
    }
}

/// A reader that went away is no failure.
fn say(text: impl Display) {
    let _ = writeln!(io::stdout(), "{text}");
}

fn warn(text: impl Display) {
    let _ = writeln!(io::stderr(), "{text}");
}

fn pretty(value: &impl Serialize) -> Result<String, Failure> {
    serde_json::to_string_pretty(value).map_err(failed)
}

/// `—` for what is not known.
fn shown(value: Option<impl Display>) -> String {
    value.map_or_else(|| "—".to_owned(), |value| value.to_string())
}

// -- projects ------------------------------------------------------------------

struct Opened {
    project: Box<dyn Project>,
    /// Why its scheduler may not run, if so.
    admitted: Result<(), String>,
}

impl Opened {
    /// Protocol projects run only after their current manifest passed admission.
    fn gate(&self, skip: bool) -> Result<(), Failure> {
        match &self.admitted {
            Err(why) if !skip => Err(Failure::new(3, why.as_str())),
            _ => Ok(()),
        }
    }
}

impl Target {
    fn options(&self) -> Options {
        Options {
            workdir: self.workdir.clone(),
            private: self.private.clone(),
            python: self.python.clone(),
        }
    }

    fn open(&self) -> Result<Opened, Failure> {
        let options = self.options();
        let Some(manifest) = &self.manifest else {
            return Ok(Opened {
                project: projects::load(&self.project, &options).map_err(failed)?,
                admitted: Ok(()),
            });
        };
        let project = ManifestProject::open(manifest, &options).map_err(|error| {
            failed(format!("接入清单无效：\n  {}", error.problems.join("\n  ")))
        })?;
        Ok(Opened {
            admitted: admitted(&project),
            project: Box::new(project),
        })
    }
}

fn start_publisher(project: &dyn Project) -> Result<CardPublisher, Failure> {
    let setup = project.setup();
    let switch = registry::default_path()
        .ok()
        .map(|path| cards_switch_path(folder_of(&path)));
    let options = publisher::Options {
        config_path: project.lark_config(),
        db_path: setup.board_db(),
        switch_path: switch,
        uuid_namespace: setup.uuid_namespace.clone(),
        ..publisher::Options::new(&setup.private)
    };
    CardPublisher::start(options, setup.card_drawer(), setup.sanitizer()).map_err(failed)
}

/// Metrics are optional; a broken store never blocks a round.
fn open_metrics(project: &dyn Project) -> Option<MetricsStore> {
    MetricsStore::open(&project.setup().metrics_db()).ok()
}

fn once(
    target: &Target,
    observe_only: bool,
    phase: Option<String>,
    skip_admission: bool,
) -> Outcome {
    let opened = target.open()?;
    let project = opened.project.as_ref();
    let commands = &project.setup().commands;
    if let Some(phase) = phase.as_ref().filter(|phase| !commands.contains(*phase)) {
        return Err(failed(format!(
            "unknown phase '{phase}'; choose from {}",
            commands.join(", ")
        )));
    }
    opened.gate(skip_admission)?;
    let publisher = start_publisher(project)?;
    let store = open_metrics(project);
    let round = Round {
        observe_only,
        phases: phase.map(|phase| vec![phase]),
        now: None,
        manual: true,
    };
    let ended = RoundRunner::new(project, &publisher, store.as_ref()).run_once(&round);
    publisher.close(CLOSE_TIMEOUT);
    let (result, code) = match ended {
        Ok(result) => (round_json(&result), result.code),
        Err(LockError::AlreadyRunning(..)) => (json!({"status": "busy", "code": 2}), 2),
        Err(error) => return Err(failed(error)),
    };
    say(result);
    Ok(code)
}

fn round_json(result: &RoundResult) -> Value {
    let delivery = &result.delivery;
    json!({
        "status": result.status,
        "code": result.code,
        "service_day": result.service_day,
        "phases": result.phases,
        "delivery": {
            "status": delivery.status,
            "error_code": delivery.error_code,
            "api_code": delivery.api_code,
            "pending": delivery.pending,
            "busy": delivery.busy,
        },
    })
}

fn serve(target: &Target, start: Start, reason: Reason, skip_admission: bool) -> Outcome {
    let opened = target.open()?;
    opened.gate(skip_admission)?;
    let project = opened.project.as_ref();
    let setup = project.setup();
    let _lock = match locks::acquire(&setup.coordinator_lock()) {
        // This project's scheduler is already running.
        Err(LockError::AlreadyRunning(..)) => return Ok(0),
        lock => lock.map_err(failed)?,
    };
    let stop = Stop::on_signals().map_err(failed)?;
    let publisher = start_publisher(project)?;
    let store = open_metrics(project);
    let mut runner = RoundRunner::new(project, &publisher, store.as_ref());
    let clock = || setup.schedule.now();
    // One line per scheduling decision; under the console this is its log file.
    let log = |text: &str| warn(format!("{} {text}", clock().strftime("%m-%d %H:%M:%S")));
    let how = match start {
        Start::Resume => "不登录，沿用已保存的卡片",
        Start::ObserveFirst => "先只读读取",
        Start::CatchUp => "立即补跑一轮",
    };
    log(&format!(
        "调度启动（{}）：{how}，pid {}",
        reason.text(),
        process::id()
    ));
    let options = service::Options {
        start,
        ..service::Options::default()
    };
    let ended = service::run_service(&mut runner, stop, &clock, &options, &log);
    publisher.close(CLOSE_TIMEOUT);
    ended.map_err(failed)?;
    Ok(0)
}

fn check(target: &Target, live: bool, repeat: u32, json: bool) -> Outcome {
    let report = match &target.manifest {
        Some(manifest) => {
            let check = Check {
                live,
                repeat,
                ..Check::default()
            };
            admission::run_check(manifest, &target.options(), check)
        }
        None => admission::run_adapter_check(target.open()?.project.as_ref(), live, true),
    }
    .map_err(failed)?;
    say(if json {
        pretty(&report)?
    } else {
        format_report(&report)
    });
    Ok(i32::from(!report.passed))
}

fn show_metrics(target: &Target, days: u32, json: bool) -> Outcome {
    let opened = target.open()?;
    let setup = opened.project.setup();
    let path = setup.metrics_db();
    if !path.exists() {
        return Err(failed("还没有运行指标记录"));
    }
    let schedule = &setup.schedule;
    let today: Date = schedule
        .service_day(&schedule.now())
        .parse()
        .map_err(failed)?;
    let timeout = setup.phase_timeout.map(|timeout| timeout.as_secs_f64());
    let report = MetricsStore::open(&path)
        .and_then(|store| store.report(&setup.name, days, today, timeout))
        .map_err(failed)?;
    say(if json {
        pretty(&report)?
    } else {
        metrics_text(&report)
    });
    Ok(i32::from(!report.healthy))
}

fn metrics_text(report: &metrics::Report) -> String {
    let percent = |rate: Option<f64>| shown(rate.map(|rate| format!("{:.1}%", rate * 100.0)));
    let time = |time: Option<i64>| shown(time.filter(|time| *time != 0));
    let mut lines = vec![
        format!(
            "{} 近 {} 天运行指标（自 {}，{} 轮）",
            report.project, report.days, report.since, report.rounds
        ),
        format!("  最近一次成功：{}", shown(report.last_success_at.as_ref())),
    ];
    for (name, stats) in &report.phases {
        lines.push(format!(
            "  阶段 {name}: {} 次，成功 {}，超时 {}，均值 {} ms，P95 {} ms，请求 {}/确认 {}/未确认 {}",
            stats.runs,
            percent(stats.success_rate),
            percent(stats.timeout_rate),
            time(stats.avg_ms),
            time(stats.p95_ms),
            stats.actions_sent,
            shown(stats.actions_confirmed),
            shown(stats.actions_unconfirmed)
        ));
        if !stats.failure_stages.is_empty() {
            let stages: Vec<_> = stats
                .failure_stages
                .iter()
                .map(|(stage, count)| format!("{stage}×{count}"))
                .collect();
            lines.push(format!("      失败阶段：{}", stages.join("，")));
        }
    }
    lines.push("  指标检查：".to_owned());
    for check in &report.checks {
        let mark = match check.ok {
            None => "—",
            Some(true) => "✓",
            Some(false) => "✗",
        };
        let mut which = String::new();
        if check.indicator == "task_failure_streak" && !report.task_streaks.is_empty() {
            let streaks: Vec<_> = report
                .task_streaks
                .iter()
                .map(|(task, count)| format!("{task} {count} 轮"))
                .collect();
            which = format!("，{}", streaks.join("、"));
        }
        let value = check
            .value
            .as_ref()
            .map_or_else(|| "无数据".to_owned(), ToString::to_string);
        lines.push(format!(
            "    {mark} {}：{value}（目标 {}{which}）",
            check.title, check.target
        ));
    }
    if !report.tasks.is_empty() {
        lines.push(
            "  任务完成率（按卡片口径：今日已无可做算完成，暂无流程、错过窗口不计）：".to_owned(),
        );
        for (task, stats) in &report.tasks {
            lines.push(format!(
                "    {task}: {}（{}/{} 天{}）",
                percent(stats.completion_rate),
                stats.complete,
                stats.days,
                if stats.open_today {
                    "，今日未完"
                } else {
                    ""
                }
            ));
        }
    }
    lines.join("\n")
}

fn preview(
    target: &Target,
    snapshot: Option<&Path>,
    demo: Stage,
    out: Option<&Path>,
    html: Option<&Path>,
) -> Outcome {
    let opened = target.open()?;
    let setup = opened.project.setup();
    let snapshot: Value = match snapshot {
        Some(path) => serde_json::from_slice(&fs::read(path).map_err(failed)?).map_err(failed)?,
        None if setup.manifest_path.is_none() => demo_snapshot(setup, demo),
        None => {
            return Err(failed(
                "协议项目请用 --snapshot 指定快照（或运行 once --observe-only 查看真实卡片）",
            ));
        }
    };
    let draw = setup.card_drawer();
    let card = draw(&snapshot, None).ok_or_else(|| failed("这个快照画不出卡片"))?;
    warn(format!(
        "卡片 {} 字节，{} 个元素和组件（飞书上限 200）",
        card.to_string().len(),
        tags(&card)
    ));
    let text = pretty(&card)?;
    match out {
        Some(path) => fs::write(path, text + "\n").map_err(failed)?,
        None => say(text),
    }
    if let Some(path) = html {
        fs::write(path, card_html(&card)).map_err(failed)?;
    }
    Ok(0)
}

fn chats(target: &Target) -> Outcome {
    let opened = target.open()?;
    let found = client::Config::load(&opened.project.lark_config())
        .and_then(|config| FeishuClient::new(config).list_chats());
    match found {
        Ok(chats) => {
            let chats: Vec<_> = chats
                .iter()
                .map(|chat| json!({"chat_id": chat.chat_id, "name": chat.name}))
                .collect();
            say(pretty(&chats)?);
            Ok(0)
        }
        Err(error) => {
            say(json!({
                "status": "failed",
                "error_code": error.code,
                "api_code": error.api_code,
            }));
            Ok(1)
        }
    }
}

// -- the console ---------------------------------------------------------------

/// Absolute, since the console's children run in another folder.
fn registry_path(given: Option<&Path>) -> Result<PathBuf, Failure> {
    match given {
        Some(path) => path::absolute(path).map_err(failed),
        None => registry::default_path().map_err(failed),
    }
}

fn folder_of(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("/"))
}

fn console(registry: Option<&Path>) -> Outcome {
    let registry = registry_path(registry)?;
    let program = env::current_exe().map_err(failed)?;
    let stop = Stop::on_signals().map_err(failed)?;
    match Console::new(&registry, &program).run(|time| stop.wait(time)) {
        Ok(()) => Ok(0),
        Err(LockError::AlreadyRunning(..)) => {
            warn("总控已在运行");
            Ok(0)
        }
        Err(error) => Err(failed(error)),
    }
}

fn dashboard(
    action: BoardAction,
    dev: bool,
    value: Option<&str>,
    registry: Option<&Path>,
    changes: Changes,
) -> Outcome {
    let registry = registry_path(registry)?;
    let path = board::path_for(folder_of(&registry));
    let unusable = |error: ConfigError| match error {
        ConfigError::Missing => failed(
            "看板还没配置：先运行 autocontrol dashboard setup --url https://<地址> --app <lark_app.json>",
        ),
        error => failed(format!("看板设置无效：{error}")),
    };
    let config = match action {
        BoardAction::Setup => {
            let config = board::setup(&path, changes, epoch())
                .map_err(|error| failed(format!("设置无效：{error}")))?;
            say(config.summary(epoch()).join("\n"));
            if !config.public_url.is_empty() {
                say(format!(
                    "飞书应用要登记的重定向 URL：{}/auth/callback",
                    config.public_url
                ));
            }
            return Ok(0);
        }
        BoardAction::Status => board::load(&path).map_err(unusable)?,
        BoardAction::Allow | BoardAction::Deny => {
            let mut config = board::load(&path).map_err(unusable)?;
            let person = value
                .and_then(|value| board::open_id(&json!(value)))
                .ok_or_else(|| failed("要写一个 open_id（ou_ 开头）"))?;
            config.allow.retain(|other| *other != person);
            let done = if action == BoardAction::Allow {
                config.allow.push(person);
                "已加入"
            } else {
                "已移出"
            };
            board::save(&path, &config).map_err(failed)?;
            say(format!("{done}白名单，立即生效"));
            config
        }
        BoardAction::Serve => return serve_board(&registry, &path, dev, changes.port),
        BoardAction::Webhook => {
            let config = board::load(&path).map_err(unusable)?;
            let mut ask = |prompt: &str| rpassword::prompt_password(prompt);
            return webhook(&path, config, value, &mut ask, &|bot| {
                let text = "自动执行看板：申请提醒已接通。以后有人申请查看看板，会在这里提醒你。";
                notify::send(&bot.webhook, &text_message(text), bot.secret.as_deref())
            });
        }
    };
    say(config.summary(epoch()).join("\n"));
    Ok(0)
}

fn dev_port(port: Option<u16>) -> u16 {
    port.filter(|port| *port != 0)
        .unwrap_or(board::DEFAULT_PORT + 8)
}

/// Run the board until SIGTERM or SIGINT. Only one copy serves a console; a local preview needs
/// neither settings nor the lock.
fn serve_board(registry: &Path, path: &Path, dev: bool, port: Option<u16>) -> Outcome {
    let (port, _lock) = if dev {
        (dev_port(port), None)
    } else {
        let config = board::load(path).map_err(|error| match error {
            ConfigError::Missing => Failure::new(2, "看板还没配置（autocontrol dashboard setup）"),
            error => Failure::new(2, format!("看板设置无效：{error}")),
        })?;
        let lock = locks::acquire(&folder_of(registry).join("dashboard.lock")).map_err(
            |error| match error {
                LockError::AlreadyRunning(_) => Failure::new(HELPER_ELSEWHERE, "看板已经在运行"),
                error => failed(error),
            },
        )?;
        (config.port, Some(lock))
    };
    let stop = Stop::on_signals().map_err(failed)?;
    let app = App::new(path, Box::new(Files::new(registry)), dev).map_err(failed)?;
    server::serve(Arc::new(app), port, stop).map_err(failed)?;
    Ok(0)
}

/// Save, switch off or test the group bot that tells the owner about requests. `ask` reads an
/// answer without showing it.
fn webhook(
    path: &Path,
    mut config: board::Config,
    value: Option<&str>,
    ask: &mut dyn FnMut(&str) -> io::Result<String>,
    send: &dyn Fn(&Notify) -> Result<(), NotifyError>,
) -> Outcome {
    match value {
        None => {
            say(
                "在飞书群里添加「自定义机器人」，复制它的 webhook 地址；建议同时开启「签名校验」。",
            );
            let hook = ask("webhook 地址（输入时不显示）：").map_err(failed)?;
            let hook = hook.trim();
            if !notify::valid_hook(hook) {
                return Err(failed(
                    "这不是飞书群机器人的 webhook 地址（应以 https://open.feishu.cn/open-apis/bot/v2/hook/ 开头）",
                ));
            }
            let secret = ask("签名校验密钥（没开签名校验就直接回车）：").map_err(failed)?;
            config.notify = Some(Notify {
                webhook: hook.to_owned(),
                secret: Some(secret.trim().to_owned()).filter(|secret| !secret.is_empty()),
            });
            board::save(path, &config).map_err(failed)?;
            say("已保存，看板几秒内生效。");
        }
        Some("off") => {
            config.notify = None;
            board::save(path, &config).map_err(failed)?;
            say("已关闭申请提醒：有人申请只会出现在看板的「成员」页。");
            return Ok(0);
        }
        Some("test") => {}
        Some(_) => return Err(failed("用法：autocontrol dashboard webhook [test | off]")),
    }
    let Some(bot) = &config.notify else {
        return Err(failed(
            "还没配置群机器人：运行 autocontrol dashboard webhook",
        ));
    };
    send(bot).map_err(|error| {
        failed(format!(
            "测试消息没发出去（{error}）。检查 webhook 地址和签名密钥后运行 autocontrol dashboard webhook test"
        ))
    })?;
    say("已往群里发了一条测试消息。");
    Ok(0)
}

/// The Lark cards in one line: on, switched off, or paused for the month's quota.
fn cards_text(state: &CardsState) -> String {
    if !state.on {
        return "已停发，快照只存本地给看板用".to_owned();
    }
    let Some(until) = state.paused_until else {
        return "照常发送".to_owned();
    };
    let until = Timestamp::from_second(until as i64).ok().map(|until| {
        until
            .to_zoned_datetime(beijing())
            .strftime("%m-%d %H:%M")
            .to_string()
    });
    format!(
        "飞书本月额度已用完，暂停到 {} 自动恢复（看板照常更新）",
        shown(until)
    )
}

fn cards(action: CardsAction, registry: Option<&Path>) -> Outcome {
    let registry = registry_path(registry)?;
    let folder = folder_of(&registry);
    let change = action != CardsAction::Status;
    if change {
        set_cards(action == CardsAction::On, folder).map_err(failed)?;
    }
    say(format!(
        "飞书卡片：{}",
        cards_text(&cards_state(folder, epoch()))
    ));
    if change {
        say("各项目的调度进程几秒内生效，不用重启。");
    }
    Ok(0)
}

fn autostart(disable: bool) -> Outcome {
    let agent = Agent::new().map_err(failed)?;
    if disable {
        say(if agent.disable().map_err(failed)? {
            "已取消总控的开机自启"
        } else {
            "本来就没有配置开机自启"
        });
        return Ok(0);
    }
    let program = env::current_exe().map_err(failed)?;
    let registry = registry_path(None)?;
    let log = folder_of(&registry).join("logs/console.log");
    let path = agent.enable(&program, &log).map_err(failed)?;
    say(format!("已配置开机自启：{}", path.display()));
    say("launchd 在登录时启动总控，总控崩溃时自动拉起。");
    say(format!(
        "用 SIGTERM 停掉的总控不会被拉起，要再启动时运行：launchctl kickstart {}",
        autostart::service()
    ));
    Ok(0)
}

fn register(
    target: &Target,
    registry: Option<&Path>,
    enabled: bool,
    skip_admission: bool,
) -> Outcome {
    let opened = target.open()?;
    opened.gate(skip_admission)?;
    let project = opened.project.as_ref();
    let setup = project.setup();
    if !project.lark_config().is_file() {
        // The web board shows every project; a Lark card needs the bot config too.
        say("私有目录里没有飞书配置 lark_app.json：这个项目只在看板上显示，不发飞书卡片");
    }
    let path = registry_path(registry)?;
    let program = env::current_exe().map_err(failed)?;
    let entry = registry::entry_for(setup, target.python.as_deref(), enabled)
        .and_then(|entry| registry::upsert(&path, &entry).map(|_| entry))
        .map_err(|error| failed(format!("登记失败：{error}")))?;
    registry::write_legacy_wrapper(&program, &entry).map_err(|error| {
        failed(format!(
            "已登记 {}，但旧入口 run_scheduled.py 没有写成：{error}",
            setup.name
        ))
    })?;
    say(format!(
        "已登记 {}{}",
        setup.name,
        if enabled {
            "，总控会在 30 秒内接管"
        } else {
            "（暂停调度）"
        }
    ));
    Ok(0)
}

fn unregister(name: &str, registry: Option<&Path>) -> Outcome {
    if registry::remove(&registry_path(registry)?, name).map_err(failed)? {
        say(format!("已移除 {name}，它的调度会在当前这一轮结束后停止"));
        return Ok(0);
    }
    Err(failed(format!("登记表里没有 {name}")))
}

fn list_projects(registry: Option<&Path>, json: bool) -> Outcome {
    let path = registry_path(registry)?;
    let entries =
        registry::load(&path).map_err(|error| failed(format!("登记表无法读取：{error}")))?;
    let folder = folder_of(&path);
    let status: Value = fs::read(folder.join("status.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let running = !locks::is_free(&folder.join("console.lock")).map_err(failed)?;
    if json {
        let payload = json!({"console_running": running, "projects": entries, "status": status});
        say(pretty(&payload)?);
        return Ok(0);
    }
    // What a console that has ended left behind says nothing about now.
    let status = if running { status } else { Value::Null };
    let agent = Agent::new().ok().and_then(|agent| agent.state());
    let mut lines = projects_lines(&entries, running, &status);
    let head = [
        format!(
            "开机自启：{}",
            agent.map_or_else(
                || "未配置".to_owned(),
                |state| format!("launchd（{state}）")
            )
        ),
        format!("登记表：{}", path.display()),
    ];
    lines.splice(1..1, head);
    lines.push(format!(
        "飞书卡片：{}",
        cards_text(&cards_state(folder, epoch()))
    ));
    say(lines.join("\n"));
    Ok(0)
}

/// The console's state, then a line for each project and helper.
fn projects_lines(entries: &[Entry], running: bool, status: &Value) -> Vec<String> {
    fn word(value: &Value) -> String {
        match value {
            Value::Null => "—".to_owned(),
            Value::String(text) => text.clone(),
            value => value.to_string(),
        }
    }
    let count = |value: &Value| value.as_u64().unwrap_or(0);
    let mut head = if running {
        "总控：运行中".to_owned()
    } else {
        "总控：未运行".to_owned()
    };
    if count(&status["pid"]) != 0 {
        head += &format!(
            "（pid {}，启动于 {}）",
            status["pid"],
            word(&status["started_at"])
        );
    }
    let mut lines = vec![head];
    for entry in entries {
        let info = &status["projects"][entry.name.as_str()];
        let mut parts = vec![
            entry.name.clone(),
            if entry.enabled { "启用" } else { "停用" }.to_owned(),
            word(&info["state"]),
            format!("pid {}", word(&info["pid"])),
            format!("异常退出 {} 次", count(&info["restarts"])),
        ];
        if info["last_exit"].is_object() {
            parts.push(format!("上次退出码 {}", word(&info["last_exit"]["code"])));
        }
        // Reloads load a newly admitted manifest or a new program.
        if count(&info["reloads"]) != 0 {
            parts.push(format!("自动重新加载 {} 次", info["reloads"]));
        }
        lines.push(format!("  {}", parts.join("　")));
        for (label, key) in [("问题", "problem"), ("待加载", "pending")] {
            if let Some(text) = info[key].as_str().filter(|text| !text.is_empty()) {
                lines.push(format!("      {label}：{text}"));
            }
        }
    }
    if let Some(error) = status["registry_error"].as_str() {
        lines.push(format!("  登记表错误：{error}"));
    }
    for (name, info) in status["helpers"].as_object().into_iter().flatten() {
        let label = match name.as_str() {
            "dashboard" => "看板",
            "tunnel" => "隧道",
            name => name,
        };
        let mut parts = vec![
            label.to_owned(),
            word(&info["state"]),
            format!("pid {}", word(&info["pid"])),
        ];
        if count(&info["restarts"]) != 0 {
            parts.push(format!("异常退出 {} 次", info["restarts"]));
        }
        lines.push(format!("  {}", parts.join("　")));
    }
    if let Some(error) = status["helper_error"].as_str() {
        lines.push(format!("  {error}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parses(line: &str) -> bool {
        Cli::try_parse_from(line.split_whitespace()).is_ok()
    }

    #[test]
    fn the_command_line_is_sound() {
        Cli::command().debug_assert();
        for line in [
            "autocontrol console --registry /a/projects.json",
            "autocontrol serve --reason boot --manifest /a.json --private /b --observe-first",
            "autocontrol serve --reason code --manifest /a.json --private /b --resume",
            "autocontrol once --manifest /a.json --phase daily --skip-admission",
            "autocontrol check --manifest /a.json --static --repeat 2 --json",
            "autocontrol dashboard --registry /a/projects.json",
            "autocontrol dashboard allow ou_someone_1",
            "autocontrol cards off",
        ] {
            assert!(parses(line), "{line}");
        }
        for line in [
            "autocontrol",
            "autocontrol serve --reason other",
            "autocontrol cards",
            "autocontrol metrics --days 0",
        ] {
            assert!(!parses(line), "{line}");
        }
    }

    #[test]
    fn dev_port_treats_zero_like_omitted() {
        assert_eq!(dev_port(None), board::DEFAULT_PORT + 8);
        assert_eq!(dev_port(Some(0)), board::DEFAULT_PORT + 8);
        assert_eq!(dev_port(Some(9000)), 9000);
    }

    #[test]
    fn cards_say_why_they_are_not_sent() {
        let text = |on, paused_until| cards_text(&CardsState { on, paused_until });
        assert_eq!(text(true, None), "照常发送");
        assert!(text(false, Some(0.0)).starts_with("已停发"));
        // 1970-01-01 00:00 UTC
        assert!(text(true, Some(0.0)).contains("01-01 08:00"));
    }

    #[test]
    fn the_group_bot_is_saved_tested_and_switched_off() {
        const HOOK: &str = "https://open.feishu.cn/open-apis/bot/v2/hook/abcd-1234";
        let folder = tempfile::tempdir().unwrap();
        let path = board::path_for(&folder.path().join("console"));
        board::setup(&path, Changes::default(), 0.0).unwrap();
        let sent = std::cell::RefCell::new(Vec::new());
        let run = |value: Option<&str>, answers: &[&str]| {
            let mut answers = answers.iter();
            let mut ask = |_: &str| -> io::Result<String> {
                Ok((*answers.next().expect("one question too many")).to_owned())
            };
            let config = board::load(&path).unwrap();
            webhook(&path, config, value, &mut ask, &|bot| {
                sent.borrow_mut()
                    .push((bot.webhook.clone(), bot.secret.clone()));
                Ok(())
            })
        };
        assert!(run(Some("test"), &[]).is_err());
        assert!(run(None, &["https://example.com/x"]).is_err());
        assert!(run(Some("other"), &[]).is_err());
        assert!(sent.borrow().is_empty());
        assert_eq!(run(None, &[HOOK, "sig "]).unwrap(), 0);
        assert_eq!(*sent.borrow(), [(HOOK.to_owned(), Some("sig".to_owned()))]);
        assert_eq!(run(Some("test"), &[]).unwrap(), 0);
        assert_eq!(run(Some("off"), &[]).unwrap(), 0);
        assert!(board::load(&path).unwrap().notify.is_none());
        assert_eq!(sent.borrow().len(), 2);
    }

    #[test]
    fn every_project_and_helper_has_a_line() {
        let entry = |name: &str, enabled: bool| {
            Entry::parse(&json!({
                "name": name, "manifest": "/m.json", "private": "/p", "enabled": enabled,
            }))
            .unwrap()
        };
        let entries = [entry("alpha", true), entry("beta", false)];
        assert_eq!(
            projects_lines(&entries, false, &Value::Null),
            [
                "总控：未运行",
                "  alpha　启用　—　pid —　异常退出 0 次",
                "  beta　停用　—　pid —　异常退出 0 次",
            ]
        );
        let status = json!({
            "pid": 7, "started_at": "then", "registry_error": null,
            "projects": {"alpha": {
                "state": "running", "pid": 8, "restarts": 1, "reloads": 2,
                "last_exit": {"code": 1}, "problem": null, "pending": "清单已改",
            }},
            "helpers": {"dashboard": {"state": "running", "pid": 9, "restarts": 0}},
            "helper_error": "看板设置无效",
        });
        assert_eq!(
            projects_lines(&entries[..1], true, &status),
            [
                "总控：运行中（pid 7，启动于 then）",
                "  alpha　启用　running　pid 8　异常退出 1 次　上次退出码 1　自动重新加载 2 次",
                "      待加载：清单已改",
                "  看板　running　pid 9",
                "  看板设置无效",
            ]
        );
    }
}
