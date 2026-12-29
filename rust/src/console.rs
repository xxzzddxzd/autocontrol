//! The console process: one resident process that runs every registered project.
//!
//! Port of `autocontrol/console.py`. Each project's own scheduler (`serve`) still decides when to
//! run what; this process only keeps those schedulers running. It starts one per enabled project
//! with `--observe-first`, so a restart never replays a round (after a new program alone it uses
//! `--resume`: nothing changed in the game, so no login is needed before the next wake). It
//! restarts one that exits after a growing pause, and stops one after its current round when its
//! project is disabled, removed or changed in the project list. A changed manifest that passed
//! admission loads between rounds. A project whose scheduler runs outside the console is left
//! alone and taken over once that process ends.
//!
//! The code is the program file itself. When it changes and has settled, each scheduler restarts
//! between rounds, and this process runs the new program in place (same pid) and takes its
//! schedulers back. A new program that cannot even answer `--version` is never loaded.

mod machine;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::admission::find_program;
use crate::dashboard::config::{self as board, ConfigError};
use crate::locks::{self, LockError};
use crate::projects::{Project, expand_home};
use crate::registry::{self, Entry};
use crate::schedule::Schedule;
use crate::storage;

pub use machine::Machine;

/// Between checks of the schedulers.
const POLL: Duration = Duration::from_secs(5);
/// Seconds between checks of the project list, the manifests and the program.
const RELOAD: f64 = 30.0;
const FIRST_RETRY: f64 = 30.0;
const MAX_RETRY: f64 = 600.0;
/// A run at least this long starts the back-off afresh.
const HEALTHY: f64 = 600.0;
const ELSEWHERE_RETRY: f64 = 60.0;
const INVALID_RETRY: f64 = 600.0;
/// How long shutdown waits for idle schedulers to exit.
const QUIT_GRACE: f64 = 30.0;
/// A scheduler restarts only when no wake is this close.
const RELOAD_MARGIN: SignedDuration = SignedDuration::from_secs(600);
/// A new program counts once its file stayed the same this long.
const CODE_SETTLE: f64 = 60.0;
/// After a failed self-replacement, try again this much later.
const REPLACE_RETRY: f64 = 600.0;
const LOG_LIMIT: u64 = 1 << 20;
/// How long a helper gets to exit before SIGKILL.
const HELPER_STOP_GRACE: f64 = 5.0;
/// A helper's exit code when another copy of it already runs.
pub const HELPER_ELSEWHERE: i32 = 75;

/// Why a scheduler starts, as its command line and the logs say it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Boot,
    Code,
    Manifest,
    Settings,
    Restart,
    Crash,
    Manual,
}

impl Reason {
    pub const ALL: [Self; 7] = [
        Self::Boot,
        Self::Code,
        Self::Manifest,
        Self::Settings,
        Self::Restart,
        Self::Crash,
        Self::Manual,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::Code => "code",
            Self::Manifest => "manifest",
            Self::Settings => "settings",
            Self::Restart => "restart",
            Self::Crash => "crash",
            Self::Manual => "manual",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == text)
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Boot => "总控启动",
            Self::Code => "总控代码更新",
            Self::Manifest => "新清单通过准入",
            Self::Settings => "登记表设置变更",
            Self::Restart => "被停止后重启",
            Self::Crash => "异常退出后重启",
            Self::Manual => "手动启动",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Pending,
    Running,
    Stopping,
    Stopped,
    Disabled,
    /// Another process already does this work.
    Elsewhere,
    Invalid,
    StartFailed,
    Restarting,
    Reloading,
}

/// A child process of the console.
pub trait Process {
    fn pid(&self) -> i32;
    /// The exit code once it ended; a signal's number is negative.
    fn poll(&mut self) -> Option<i32>;
    fn signal(&mut self, number: i32) -> io::Result<()>;
}

/// How to start a child process.
pub struct Launch<'a> {
    pub command: &'a [String],
    pub folder: &'a Path,
    pub time_zone: Option<&'a str>,
    /// Hears its standard error.
    pub log: Option<File>,
    /// The log hears its standard output too.
    pub log_output: bool,
}

/// What the console needs to know about a loaded project.
pub struct View {
    pub name: String,
    pub coordinator_lock: PathBuf,
    pub round_lock: PathBuf,
    pub board_db: PathBuf,
    /// The project's name on its board.
    pub board: String,
    pub schedule: Arc<Schedule>,
}

impl View {
    pub fn of(project: &dyn Project) -> Self {
        let setup = project.setup();
        Self {
            name: setup.name.clone(),
            coordinator_lock: setup.coordinator_lock(),
            round_lock: setup.round_lock(),
            board_db: setup.board_db(),
            board: setup.catalog.project.clone(),
            schedule: Arc::clone(&setup.schedule),
        }
    }
}

/// The machine the console runs on; the tests give it another one.
pub trait System {
    type Process: Process;

    /// Seconds that only go forward, and go on when the process replaces its program.
    fn clock(&self) -> f64;
    fn sleep(&mut self, time: Duration);
    fn spawn(&mut self, launch: Launch<'_>) -> io::Result<Self::Process>;
    /// Take back a child started before the process replaced its program.
    fn adopt(&mut self, pid: i32) -> Self::Process;
    fn lock_free(&self, lock: &Path) -> Result<bool, LockError>;
    fn load(&self, entry: &Entry) -> Result<View, String>;
    /// The digest of the entry's manifest as it is now.
    fn digest(&self, entry: &Entry) -> Option<String>;
    /// The manifest digest that last passed admission.
    fn passed(&self, entry: &Entry) -> Option<String>;
    /// Why the project's scheduler cannot be restarted right now; `None` between rounds.
    fn quiet(&self, view: &View) -> Option<String>;
    /// The fingerprint of the program on disk.
    fn code(&self) -> Option<String>;
    /// Whether the program on disk runs at all.
    fn code_works(&self) -> bool;
    fn keep_awake(&mut self) -> Option<Self::Process>;
    /// Run this command in place of the current program; it returns only when that failed.
    fn replace(&mut self, command: &[String]) -> io::Error;
    /// One line in the console's own log.
    fn say(&self, text: &str);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Exit {
    code: i32,
    at: String,
    ran_s: i64,
}

/// A process that is kept running.
struct Kept<P> {
    process: Option<P>,
    started: Option<f64>,
    started_at: Option<String>,
    failures: u32,
    restarts: u32,
    next_start: f64,
    state: State,
    stopping: bool,
    last_exit: Option<Exit>,
    problem: Option<String>,
}

impl<P: Process> Kept<P> {
    fn new() -> Self {
        Self {
            process: None,
            started: None,
            started_at: None,
            failures: 0,
            restarts: 0,
            next_start: 0.0,
            state: State::Pending,
            stopping: false,
            last_exit: None,
            problem: None,
        }
    }

    /// The exit code of a process that ended and was not noticed yet.
    fn ended(&mut self) -> Option<i32> {
        self.process.as_mut()?.poll()
    }

    fn alive(&mut self) -> bool {
        self.process
            .as_mut()
            .is_some_and(|process| process.poll().is_none())
    }

    /// A process that is already gone needs no signal.
    fn signal(&mut self, number: i32) {
        if let Some(process) = &mut self.process {
            let _ = process.signal(number);
        }
    }

    fn stop(&mut self) {
        if self.alive() {
            self.stopping = true;
            self.state = State::Stopping;
            self.signal(libc::SIGTERM);
        }
    }

    /// Note how a start went: the new pid, or a later try.
    fn launched(&mut self, result: io::Result<P>, now: f64) -> Option<i32> {
        match result {
            Ok(process) => {
                let pid = process.pid();
                self.process = Some(process);
                self.started = Some(now);
                self.started_at = Some(stamp());
                self.state = State::Running;
                self.stopping = false;
                self.problem = None;
                Some(pid)
            }
            Err(error) => {
                self.problem = Some(crate::projects::os_error_name(&error).to_owned());
                self.failures += 1;
                self.next_start = now + retry_after(self.failures);
                self.state = State::StartFailed;
                None
            }
        }
    }

    /// Note the end of the process; how many seconds it ran.
    fn collect(&mut self, code: i32, now: f64) -> f64 {
        let ran = now - self.started.unwrap_or(now);
        self.process = None;
        self.last_exit = Some(Exit {
            code,
            at: stamp(),
            ran_s: ran as i64,
        });
        ran
    }

    /// Restart after a failure; how many seconds later.
    fn retry(&mut self, ran: f64, now: f64) -> f64 {
        self.failures = if ran >= HEALTHY { 1 } else { self.failures + 1 };
        self.restarts += 1;
        let pause = retry_after(self.failures);
        self.next_start = now + pause;
        self.state = State::Restarting;
        pause
    }

    fn status(&mut self) -> Value {
        let alive = self.alive();
        json!({
            "state": self.state,
            "pid": self.process.as_ref().filter(|_| alive).map(Process::pid),
            "started_at": self.started_at.as_ref().filter(|_| alive),
            "restarts": self.restarts,
            "last_exit": self.last_exit,
            "problem": self.problem,
        })
    }
}

/// What a scheduler was stopped to load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reload {
    Manifest,
    Code,
}

/// One registered project and its scheduler.
struct Slot<P> {
    entry: Entry,
    view: Option<View>,
    kept: Kept<P>,
    removed: bool,
    /// The manifest and the program the running scheduler loaded.
    digest: Option<String>,
    code: Option<String>,
    reloading: Option<Reload>,
    reloads: u32,
    /// Why a change is not loaded yet.
    pending: Option<String>,
    /// The last such note in the log.
    said: Option<String>,
    /// Why its next start happens.
    start_reason: Reason,
}

impl<P: Process> Slot<P> {
    fn new(entry: Entry) -> Self {
        Self {
            entry,
            view: None,
            kept: Kept::new(),
            removed: false,
            digest: None,
            code: None,
            reloading: None,
            reloads: 0,
            pending: None,
            said: None,
            start_reason: Reason::Boot,
        }
    }

    fn runs_other_code(&self, code: Option<&str>) -> bool {
        self.code.is_some() && self.code.as_deref() != code
    }
}

/// A process kept running next to the schedulers: the web board or its tunnel. It holds no round,
/// so it is restarted at any time.
struct Helper<P> {
    name: &'static str,
    command: Vec<String>,
    kept: Kept<P>,
}

impl<P> Helper<P> {
    fn label(&self) -> &'static str {
        match self.name {
            "dashboard" => "看板",
            "tunnel" => "隧道",
            name => name,
        }
    }
}

/// What the new program needs to take the schedulers back.
#[derive(Serialize, Deserialize)]
struct Handover {
    pid: u32,
    slots: BTreeMap<String, Saved>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    pid: i32,
    started: Option<f64>,
    started_at: Option<String>,
    digest: Option<String>,
    code: Option<String>,
    failures: u32,
    restarts: u32,
    reloads: u32,
    last_exit: Option<Exit>,
}

pub struct Console<S: System> {
    system: S,
    registry: PathBuf,
    dir: PathBuf,
    program: PathBuf,
    slots: Vec<Slot<S::Process>>,
    helpers: Vec<Helper<S::Process>>,
    helper_error: Option<String>,
    registry_error: Option<String>,
    /// When the project list changed last, as last seen; the inner `None`: no file.
    modified: Option<Option<SystemTime>>,
    next_reload: Option<f64>,
    next_refresh: Option<f64>,
    /// The program this process runs.
    own_code: Option<String>,
    /// The program on disk, and since when it is unchanged.
    code_seen: Option<String>,
    code_since: f64,
    code_checked: Option<(String, bool)>,
    next_replace: f64,
    awake: Option<S::Process>,
    started_at: String,
}

impl Console<Machine> {
    /// The console of this machine, running `program`.
    pub fn new(registry: &Path, program: &Path) -> Self {
        Self::on(Machine::new(program), registry, program)
    }
}

impl<S: System> Console<S> {
    pub fn on(system: S, registry: &Path, program: &Path) -> Self {
        Self {
            system,
            registry: registry.to_path_buf(),
            dir: registry.parent().unwrap_or(Path::new(".")).to_path_buf(),
            program: program.to_path_buf(),
            slots: Vec::new(),
            helpers: Vec::new(),
            helper_error: None,
            registry_error: None,
            modified: None,
            next_reload: None,
            next_refresh: None,
            own_code: None,
            code_seen: None,
            code_since: 0.0,
            code_checked: None,
            next_replace: 0.0,
            awake: None,
            started_at: stamp(),
        }
    }

    fn status_path(&self) -> PathBuf {
        self.dir.join("status.json")
    }

    fn handover_path(&self) -> PathBuf {
        self.dir.join("handover.json")
    }

    // -- the loop ----------------------------------------------------------------------

    /// Keep every enabled project's scheduler running. `stopped` waits for a request to stop for
    /// at most the time given and says whether there is one.
    pub fn run(&mut self, mut stopped: impl FnMut(Duration) -> bool) -> Result<(), LockError> {
        storage::private_folder(&self.dir)?;
        let _lock = locks::acquire(&self.dir.join("console.lock"))?;
        self.awake = self.system.keep_awake();
        self.own_code = self.system.code();
        self.system.say(&format!("总控运行，pid {}", process::id()));
        self.reload(self.system.clock(), true);
        self.adopt();
        while !stopped(Duration::ZERO) {
            let now = self.system.clock();
            self.reload(now, false);
            self.refresh(now);
            self.tend(now);
            self.tend_helpers(now);
            self.write_status();
            self.upgrade(now);
            stopped(POLL);
        }
        self.shutdown();
        self.write_status();
        self.let_sleep();
        Ok(())
    }

    fn let_sleep(&mut self) {
        if let Some(mut awake) = self.awake.take() {
            let _ = awake.signal(libc::SIGTERM);
        }
    }

    /// Pick up project list changes; a broken list keeps what already runs.
    fn reload(&mut self, now: f64, force: bool) {
        if !force && self.next_reload.is_some_and(|next| now < next) {
            return;
        }
        self.next_reload = Some(now + RELOAD);
        let modified = fs::metadata(&self.registry)
            .and_then(|info| info.modified())
            .ok();
        if !force && self.modified == Some(modified) {
            return;
        }
        self.modified = Some(modified);
        let entries = match registry::load(&self.registry) {
            Ok(entries) => entries,
            Err(error) => {
                self.registry_error = Some(error.to_string());
                return;
            }
        };
        self.registry_error = None;
        for slot in &mut self.slots {
            let Some(entry) = entries.iter().find(|entry| entry.name == slot.entry.name) else {
                slot.removed = true;
                slot.kept.stop();
                continue;
            };
            slot.removed = false;
            let changed = !same_settings(&slot.entry, entry);
            slot.entry = entry.clone();
            if changed {
                slot.view = None;
                slot.kept.next_start = now;
                slot.start_reason = Reason::Settings;
                self.system
                    .say(&format!("{}：登记表设置变更，这一轮结束后重启", entry.name));
                slot.kept.stop();
            } else if !entry.enabled {
                slot.kept.stop();
            }
        }
        for entry in entries {
            if !self.slots.iter().any(|slot| slot.entry.name == entry.name) {
                self.slots.push(Slot::new(entry));
            }
        }
    }

    /// Load what changed under the running schedulers, between rounds.
    ///
    /// A changed manifest loads once it passes admission; until then the old one keeps running (a
    /// restart would be refused). A new program loads once its file has settled. Either way the
    /// scheduler is stopped while no round runs or is due, and starts again at once.
    fn refresh(&mut self, now: f64) {
        if self.next_refresh.is_some_and(|next| now < next) {
            return;
        }
        self.next_refresh = Some(now + RELOAD);
        let code = self.system.code();
        if code != self.code_seen {
            self.code_seen.clone_from(&code);
            self.code_since = now;
        }
        let settled = code
            .as_deref()
            .filter(|_| now - self.code_since >= CODE_SETTLE);
        let broken = match settled {
            Some(code)
                if self
                    .slots
                    .iter()
                    .any(|slot| slot.runs_other_code(Some(code))) =>
            {
                !self.code_works(code)
            }
            _ => false,
        };
        for slot in &mut self.slots {
            if !slot.kept.alive() || slot.kept.stopping || slot.reloading.is_some() {
                continue;
            }
            let mut load = None;
            if slot.entry.manifest.is_some() && slot.digest.is_some() {
                let Some(digest) = self.system.digest(&slot.entry) else {
                    continue; // unreadable for a moment (being saved); look again later
                };
                if slot.digest.as_ref() != Some(&digest) {
                    if self.system.passed(&slot.entry) != Some(digest) {
                        slot.pending =
                            Some("清单已改，运行 autocontrol check 通过准入后自动加载".to_owned());
                        continue;
                    }
                    load = Some(Reload::Manifest);
                }
            }
            if load.is_none() && settled.is_some() && slot.runs_other_code(settled) {
                if broken {
                    slot.pending = Some("总控新程序无法运行，暂不加载".to_owned());
                    continue;
                }
                load = Some(Reload::Code);
            }
            let Some(load) = load else {
                slot.pending = None;
                continue;
            };
            let what = match load {
                Reload::Manifest => "新清单已通过准入",
                Reload::Code => "总控代码已更新",
            };
            let why = match &slot.view {
                Some(view) => self.system.quiet(view),
                None => Some("无法确认是否空闲：项目未加载".to_owned()),
            };
            if let Some(why) = why {
                let pending = format!("{what}，等两轮之间加载（{why}）");
                if slot.said.as_ref() != Some(&pending) {
                    self.system.say(&format!("{}：{pending}", slot.entry.name));
                    slot.said = Some(pending.clone());
                }
                slot.pending = Some(pending);
                continue;
            }
            slot.pending = None;
            slot.said = None;
            slot.reloading = Some(load);
            slot.kept.state = State::Reloading;
            self.system.say(&format!(
                "{}：{what}，现在两轮之间，停下重启",
                slot.entry.name
            ));
            slot.kept.signal(libc::SIGTERM);
        }
    }

    /// Start what should run, notice exits and schedule restarts.
    fn tend(&mut self, now: f64) {
        let mut index = 0;
        while index < self.slots.len() {
            if self.slots[index].kept.process.is_some() {
                let Some(code) = self.slots[index].kept.ended() else {
                    index += 1;
                    continue;
                };
                self.exited(index, code, now);
            }
            if self.slots[index].removed {
                self.slots.remove(index);
                continue;
            }
            self.start_if_due(index, now);
            index += 1;
        }
    }

    fn start_if_due(&mut self, index: usize, now: f64) {
        let slot = &mut self.slots[index];
        if !slot.entry.enabled {
            slot.kept.state = State::Disabled;
            return;
        }
        if now < slot.kept.next_start {
            return;
        }
        let refuse = |kept: &mut Kept<S::Process>, why: &str| {
            kept.problem = Some(why.chars().take(120).collect());
            kept.state = State::Invalid;
            kept.next_start = now + INVALID_RETRY;
        };
        if slot.view.is_none() {
            match self.system.load(&slot.entry) {
                Ok(view) if view.name == slot.entry.name => {
                    slot.view = Some(view);
                    slot.kept.problem = None;
                }
                Ok(_) => {
                    let why = "the project list name does not match the project";
                    return refuse(&mut slot.kept, why);
                }
                Err(why) => return refuse(&mut slot.kept, &why),
            }
        }
        let Some(view) = &slot.view else { return };
        match self.system.lock_free(&view.coordinator_lock) {
            Ok(true) => self.start(index, now),
            Ok(false) => {
                slot.kept.state = State::Elsewhere;
                slot.kept.next_start = now + ELSEWHERE_RETRY;
            }
            // One project's broken lock must not end the console, as it did in Python.
            Err(error) => refuse(&mut slot.kept, &error.to_string()),
        }
    }

    fn start(&mut self, index: usize, now: f64) {
        let slot = &mut self.slots[index];
        let Some(view) = &slot.view else { return };
        // What the new scheduler is about to load.
        slot.digest = self.system.digest(&slot.entry);
        slot.code = self.system.code();
        let reason = mem::replace(&mut slot.start_reason, Reason::Restart);
        let command = serve_command(&self.program, &slot.entry, reason);
        let result = self.system.spawn(Launch {
            command: &command,
            folder: folder(&self.program),
            time_zone: Some(view.schedule.spec().tz_name.as_str()),
            log: open_log(&self.dir, &slot.entry.name),
            log_output: false,
        });
        if let Some(pid) = slot.kept.launched(result, now) {
            let how = if reason == Reason::Code {
                "不登录，沿用卡片"
            } else {
                "先只读读取"
            };
            self.system.say(&format!(
                "{}：启动调度（{}，{how}），pid {pid}",
                slot.entry.name,
                reason.text()
            ));
        }
    }

    fn exited(&mut self, index: usize, code: i32, now: f64) {
        let slot = &mut self.slots[index];
        let ran = slot.kept.collect(code, now);
        let name = &slot.entry.name;
        let reloading = slot.reloading.take();
        if mem::take(&mut slot.kept.stopping) {
            slot.kept.failures = 0;
            slot.kept.state = State::Stopped;
            self.system
                .say(&format!("{name}：调度已停止（退出码 {code}）"));
            return;
        }
        if code != 0 {
            slot.start_reason = Reason::Crash;
            let pause = slot.kept.retry(ran, now);
            self.system.say(&format!(
                "{name}：调度异常退出（退出码 {code}，运行 {} 秒），{} 秒后重启",
                ran as i64, pause as i64
            ));
            return;
        }
        slot.kept.failures = 0;
        slot.kept.state = State::Restarting;
        if let Some(load) = reloading {
            // Stopped to load a change: back at once.
            slot.reloads += 1;
            slot.kept.next_start = now;
            slot.start_reason = match load {
                Reload::Manifest => Reason::Manifest,
                Reload::Code => Reason::Code,
            };
            // The console's own view follows (its time zone); the scheduler checks its manifest
            // itself, so an old view is kept when this fails.
            if let Ok(view) = self.system.load(&slot.entry) {
                if view.name == slot.entry.name {
                    slot.view = Some(view);
                }
            }
            return;
        }
        // A clean stop someone asked for, or another scheduler already runs the project.
        slot.kept.next_start = now + FIRST_RETRY;
        slot.start_reason = Reason::Restart;
        self.system.say(&format!(
            "{name}：调度退出（退出码 0），{FIRST_RETRY:.0} 秒后重启"
        ));
    }

    /// Ask every scheduler to stop after its current round. Idle ones exit at once; one in the
    /// middle of a round finishes it and then exits by itself.
    fn shutdown(&mut self) {
        self.stop_helpers();
        for slot in &mut self.slots {
            if slot.kept.alive() {
                slot.kept.signal(libc::SIGTERM);
                slot.kept.state = State::Stopping;
            }
        }
        let deadline = self.system.clock() + QUIT_GRACE;
        while self.system.clock() < deadline && self.slots.iter_mut().any(|slot| slot.kept.alive())
        {
            self.system.sleep(Duration::from_millis(200));
        }
        for slot in &mut self.slots {
            if slot.kept.ended().is_some() {
                slot.kept.process = None;
                slot.kept.state = State::Stopped;
            }
        }
    }

    // -- helper processes (web board, tunnel) --------------------------------------------

    /// The helpers `dashboard.json` asks for; none when it is missing or off.
    fn helper_commands(&mut self) -> Vec<(&'static str, Vec<String>)> {
        self.helper_error = None;
        let settings = match board::load(&board::path_for(&self.dir)) {
            Ok(settings) => settings,
            Err(ConfigError::Missing) => return Vec::new(),
            Err(error) => {
                let why: String = error.to_string().chars().take(120).collect();
                self.helper_error = Some(format!("看板设置无效：{why}"));
                return Vec::new();
            }
        };
        if !settings.enabled {
            return Vec::new();
        }
        let mut commands = vec![(
            "dashboard",
            vec![
                text(&self.program),
                "dashboard".to_owned(),
                "--registry".to_owned(),
                text(&self.registry),
            ],
        )];
        if let Some(tunnel) = settings.tunnel {
            let binary = tunnel
                .binary
                .filter(|binary| !binary.is_empty())
                .or_else(|| find_program("cloudflared").map(|path| text(&path)))
                .unwrap_or_else(|| "/opt/homebrew/bin/cloudflared".to_owned());
            let config = text(&expand_home(Path::new(&tunnel.config)));
            let mut command = vec![binary];
            command.extend(["tunnel", "--no-autoupdate", "--config"].map(str::to_owned));
            command.extend([config, "run".to_owned()]);
            commands.push(("tunnel", command));
        }
        commands
    }

    /// Start the helpers that should run, restart ones that exited or changed.
    fn tend_helpers(&mut self, now: f64) {
        let wanted = self.helper_commands();
        self.helpers.retain_mut(|helper| {
            if let Some(code) = helper.kept.ended() {
                helper_exited(&self.system, helper, code, now);
            }
            let command = wanted
                .iter()
                .find(|(name, _)| *name == helper.name)
                .map(|(_, command)| command);
            if command == Some(&helper.command) {
                return true;
            }
            if helper.kept.alive() {
                helper.kept.stop(); // it starts again (or goes) once it has exited
                return true;
            }
            let Some(command) = command else {
                return false;
            };
            helper.command.clone_from(command);
            helper.kept.next_start = now;
            true
        });
        for (name, command) in &wanted {
            if !self.helpers.iter().any(|helper| helper.name == *name) {
                self.helpers.push(Helper {
                    name,
                    command: command.clone(),
                    kept: Kept::new(),
                });
            }
        }
        for helper in &mut self.helpers {
            // Every helper without a process now has the command it should run.
            if helper.kept.process.is_some() || now < helper.kept.next_start {
                continue;
            }
            let result = self.system.spawn(Launch {
                command: &helper.command,
                folder: folder(&self.program),
                time_zone: None,
                log: open_log(&self.dir, helper.name),
                log_output: true,
            });
            if let Some(pid) = helper.kept.launched(result, now) {
                self.system
                    .say(&format!("{}：启动，pid {pid}", helper.label()));
            }
        }
    }

    /// Stop every helper now (SIGTERM, then SIGKILL after a short grace).
    fn stop_helpers(&mut self) {
        for helper in &mut self.helpers {
            helper.kept.stop();
        }
        let deadline = self.system.clock() + HELPER_STOP_GRACE;
        while self.system.clock() < deadline
            && self.helpers.iter_mut().any(|helper| helper.kept.alive())
        {
            self.system.sleep(Duration::from_millis(100));
        }
        for helper in &mut self.helpers {
            if helper.kept.alive() {
                helper.kept.signal(libc::SIGKILL);
            }
            if helper.kept.ended().is_some() {
                helper.kept.process = None;
                helper.kept.state = State::Stopped;
                helper.kept.stopping = false;
                helper.kept.next_start = 0.0;
            }
        }
    }

    // -- the status file -----------------------------------------------------------------

    fn status(&mut self) -> Value {
        let mut projects = Map::new();
        for slot in &mut self.slots {
            let mut status = slot.kept.status();
            status["enabled"] = json!(slot.entry.enabled);
            status["pending"] = json!(slot.pending);
            status["reloads"] = json!(slot.reloads);
            projects.insert(slot.entry.name.clone(), status);
        }
        let helpers: Map<String, Value> = self
            .helpers
            .iter_mut()
            .map(|helper| (helper.name.to_owned(), helper.kept.status()))
            .collect();
        json!({
            "pid": process::id(),
            "started_at": self.started_at,
            "updated_at": stamp(),
            "registry_error": self.registry_error,
            "projects": projects,
            "helpers": helpers,
            "helper_error": self.helper_error,
        })
    }

    /// A status that cannot be written never affects the console.
    fn write_status(&mut self) {
        let status = self.status();
        let _ = storage::replace_json(&self.status_path(), &status);
    }

    // -- running a new program -----------------------------------------------------------

    /// Whether the program on disk runs, asked once per program.
    fn code_works(&mut self, code: &str) -> bool {
        if let Some((checked, works)) = &self.code_checked {
            if checked == code {
                return *works;
            }
        }
        let works = self.system.code_works();
        self.code_checked = Some((code.to_owned(), works));
        works
    }

    /// Run the console's own new program in this same process, once its file has settled and no
    /// scheduler is being stopped. The schedulers keep running, and the new program takes them
    /// back (see [`Self::adopt`]). True when tried.
    fn upgrade(&mut self, now: f64) -> bool {
        let Some(code) = self.code_seen.clone() else {
            return false;
        };
        if self.own_code.as_ref().is_none_or(|own| *own == code)
            || now - self.code_since < CODE_SETTLE
            || now < self.next_replace
            || self
                .slots
                .iter()
                .any(|slot| slot.kept.stopping || slot.reloading.is_some())
            || !self.code_works(&code)
        {
            return false;
        }
        self.next_replace = now + REPLACE_RETRY;
        let path = self.handover_path();
        let handover = self.handover();
        if storage::replace_json(&path, &handover).is_err() {
            return true;
        }
        // The new program starts its own; helpers hold no round.
        self.let_sleep();
        self.stop_helpers();
        self.system
            .say("总控换用新代码（同一进程），接管各项目调度");
        let command = [
            text(&self.program),
            "console".to_owned(),
            "--registry".to_owned(),
            text(&self.registry),
        ];
        let error = self.system.replace(&command);
        // Still here: the new program did not start. Keep going on the old one.
        self.system.say(&format!("总控换用新代码失败：{error}"));
        self.awake = self.system.keep_awake();
        let _ = fs::remove_file(&path);
        true
    }

    fn handover(&mut self) -> Handover {
        let mut slots = BTreeMap::new();
        for slot in &mut self.slots {
            if !slot.kept.alive() {
                continue;
            }
            let kept = &slot.kept;
            let saved = Saved {
                pid: kept.process.as_ref().map_or(0, Process::pid),
                started: kept.started,
                started_at: kept.started_at.clone(),
                digest: slot.digest.clone(),
                code: slot.code.clone(),
                failures: kept.failures,
                restarts: kept.restarts,
                reloads: slot.reloads,
                last_exit: kept.last_exit.clone(),
            };
            slots.insert(slot.entry.name.clone(), saved);
        }
        Handover {
            pid: process::id(),
            slots,
        }
    }

    /// Take back the schedulers this same process ran before it replaced its program.
    fn adopt(&mut self) {
        let path = self.handover_path();
        let raw = fs::read(&path);
        let _ = fs::remove_file(&path);
        let Some(handover) = raw
            .ok()
            .and_then(|raw| serde_json::from_slice::<Handover>(&raw).ok())
            // Left by another process: never touch its children.
            .filter(|handover| handover.pid == process::id())
        else {
            return;
        };
        for (name, saved) in handover.slots {
            let Some(slot) = self
                .slots
                .iter_mut()
                .find(|slot| slot.entry.name == name && slot.kept.process.is_none())
            else {
                continue;
            };
            let mut process = self.system.adopt(saved.pid);
            if process.poll().is_some() {
                continue; // gone, or not this process's child
            }
            self.system
                .say(&format!("{name}：接管调度，pid {}", process.pid()));
            slot.kept = Kept {
                process: Some(process),
                started: saved.started,
                started_at: saved.started_at,
                failures: saved.failures,
                restarts: saved.restarts,
                state: State::Running,
                last_exit: saved.last_exit,
                ..Kept::new()
            };
            slot.digest = saved.digest;
            slot.code = saved.code;
            slot.reloads = saved.reloads;
            slot.start_reason = Reason::Restart;
            // Without its view the scheduler is only not reloaded.
            slot.view = self.system.load(&slot.entry).ok();
        }
    }
}

fn helper_exited<S: System>(system: &S, helper: &mut Helper<S::Process>, code: i32, now: f64) {
    let ran = helper.kept.collect(code, now);
    let label = helper.label();
    let kept = &mut helper.kept;
    if mem::take(&mut kept.stopping) {
        kept.failures = 0;
        kept.next_start = now;
        kept.state = State::Stopped;
    } else if code == HELPER_ELSEWHERE {
        kept.next_start = now + ELSEWHERE_RETRY;
        kept.state = State::Elsewhere;
    } else {
        let pause = kept.retry(ran, now);
        system.say(&format!(
            "{label}：异常退出（退出码 {code}，运行 {} 秒），{} 秒后重启",
            ran as i64, pause as i64
        ));
    }
}

fn retry_after(failures: u32) -> f64 {
    let doubled = 1_u32 << failures.saturating_sub(1).min(16);
    (FIRST_RETRY * f64::from(doubled)).min(MAX_RETRY)
}

/// The local time, to the second.
fn stamp() -> String {
    Timestamp::now()
        .to_zoned_datetime(TimeZone::system())
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn folder(program: &Path) -> &Path {
    program.parent().unwrap_or(Path::new("/"))
}

/// Whether two entries differ at most in being enabled.
fn same_settings(one: &Entry, other: &Entry) -> bool {
    Entry {
        enabled: other.enabled,
        ..one.clone()
    } == *other
}

fn serve_command(program: &Path, entry: &Entry, reason: Reason) -> Vec<String> {
    let mut command = vec![
        text(program),
        "serve".to_owned(),
        "--reason".to_owned(),
        reason.as_str().to_owned(),
    ];
    for (flag, value) in [
        ("--manifest", entry.manifest.as_ref()),
        ("--project", entry.project.as_ref()),
        ("--private", Some(&entry.private)),
        ("--workdir", entry.workdir.as_ref()),
        ("--python", entry.python.as_ref()),
    ] {
        if let Some(value) = value {
            command.extend([flag.to_owned(), value.clone()]);
        }
    }
    // Only a new program: the saved card is still true, so the scheduler waits for its next wake
    // instead of logging in to read.
    let start = if reason == Reason::Code {
        "--resume"
    } else {
        "--observe-first"
    };
    command.push(start.to_owned());
    command
}

/// Each child's errors go to `logs/<name>.log`; without a log it still runs.
fn open_log(dir: &Path, name: &str) -> Option<File> {
    let folder = dir.join("logs");
    storage::private_folder(&folder).ok()?;
    let path = folder.join(format!("{name}.log"));
    if fs::metadata(&path).is_ok_and(|info| info.len() > LOG_LIMIT) {
        fs::rename(&path, folder.join(format!("{name}.log.1"))).ok()?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .ok()
}

/// Why a scheduler should not be restarted now, if so.
///
/// `running`: a round holds the project. `due`: wake times, past or future. A restart right before
/// a wake skips that round (the new scheduler reads first and never replays one), and a wake that
/// has just passed may still be starting its round.
fn restart_blocker(now: &ZonedDateTime, running: bool, due: &[ZonedDateTime]) -> Option<String> {
    if running {
        return Some("正在跑一轮".to_owned());
    }
    due.iter()
        .find(|when| when.datetime().duration_since(now.datetime()).abs() < RELOAD_MARGIN)
        .map(|when| {
            format!(
                "{} 的一轮离现在不到 {} 分钟",
                when.strftime("%H:%M"),
                RELOAD_MARGIN.as_secs() / 60
            )
        })
}

#[cfg(test)]
mod tests;
