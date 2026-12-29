//! One project's long-running scheduler; the console process keeps it running.
//!
//! Port of `autocontrol/service.py`. On start the service runs a live catch-up round, so a window
//! that opened while the machine was off is not postponed. It can read the plan first instead, or
//! (only the console's code changed) read nothing and wait for its next wake. Afterwards it wakes
//! at the next fixed time or server-reported time; a server time, or a phase's own slot time, that
//! passed while the round still ran is run right after it (a catch-up round never starts another
//! one). The service-day reset wakes for read-only discovery, unless a round follows soon: then
//! the new day's card is drawn from the manifest and that round reads the server. Failures back
//! off instead of hammering the game server. The log gets one line per decision.

use std::collections::BTreeSet;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde_json::Value;

use crate::locks::LockError;
use crate::runner::{Round, RoundResult, RoundRunner};
use crate::schedule::{SAME_TIME, Schedule, ScheduleError};
use crate::stop::Stop;

const BUSY_WAIT: Duration = Duration::from_secs(60);
/// A due round whose account is busy (another script on the same account) is retried every
/// [`BUSY_WAIT`] for this long before it is given up.
const BUSY_RETRY: SignedDuration = SignedDuration::from_secs(1800);
const MAX_BACKOFF: Duration = Duration::from_secs(900);
const MIN_WAIT: Duration = Duration::from_millis(100);

/// The rounds a service schedules.
pub trait Rounds {
    fn schedule(&self) -> Arc<Schedule>;
    /// See [`RoundRunner::effective_schedule`].
    fn effective_schedule(&self, now: &ZonedDateTime) -> Schedule;
    /// The server times the last round reported.
    fn candidates(&self) -> Vec<Value>;
    fn phases_for(&self, now: &ZonedDateTime, scheduled_at: Option<&ZonedDateTime>) -> Vec<String>;
    fn missed_slots(&self, since: &ZonedDateTime, now: &ZonedDateTime) -> Vec<String>;
    fn take_overdue(&mut self) -> BTreeSet<Timestamp>;
    fn draw_day(&mut self, now: &ZonedDateTime) -> Result<bool, LockError>;
    fn run_once(&mut self, round: &Round) -> Result<RoundResult, LockError>;
}

impl Rounds for RoundRunner<'_> {
    fn schedule(&self) -> Arc<Schedule> {
        Arc::clone(&self.project().setup().schedule)
    }

    fn effective_schedule(&self, now: &ZonedDateTime) -> Schedule {
        RoundRunner::effective_schedule(self, now)
    }

    fn candidates(&self) -> Vec<Value> {
        RoundRunner::candidates(self)
    }

    fn phases_for(&self, now: &ZonedDateTime, scheduled_at: Option<&ZonedDateTime>) -> Vec<String> {
        RoundRunner::phases_for(self, now, scheduled_at)
    }

    fn missed_slots(&self, since: &ZonedDateTime, now: &ZonedDateTime) -> Vec<String> {
        RoundRunner::missed_slots(self, since, now)
    }

    fn take_overdue(&mut self) -> BTreeSet<Timestamp> {
        RoundRunner::take_overdue(self)
    }

    fn draw_day(&mut self, now: &ZonedDateTime) -> Result<bool, LockError> {
        RoundRunner::draw_day(self, now)
    }

    fn run_once(&mut self, round: &Round) -> Result<RoundResult, LockError> {
        RoundRunner::run_once(self, round)
    }
}

/// Waits that a stop request ends.
pub trait Pause {
    fn is_set(&self) -> bool;
    fn wait(&self, timeout: Duration);
}

impl Pause for Stop {
    fn is_set(&self) -> bool {
        Stop::is_set(self)
    }

    fn wait(&self, timeout: Duration) {
        Stop::wait(self, timeout);
    }
}

/// What a service does first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Start {
    /// Run a round.
    #[default]
    CatchUp,
    /// Read the plan and change nothing.
    ObserveFirst,
    /// Take up the saved card without a login and wait for the next wake.
    Resume,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub start: Start,
    /// The longest wait before the clock is read again.
    pub tick: Duration,
    /// A reset this close before the next round draws the new day without a login.
    pub reset_skip: SignedDuration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            start: Start::default(),
            tick: Duration::from_secs(30),
            reset_skip: SignedDuration::from_secs(5400),
        }
    }
}

/// How long to wait after so many failures in a row.
pub fn backoff(failures: u32) -> Duration {
    MAX_BACKOFF.min(BUSY_WAIT * 2_u32.pow(failures.saturating_sub(1).min(16)))
}

/// The wake that is due.
struct Wake {
    /// `None`: the start.
    at: Option<ZonedDateTime>,
    observe: bool,
    /// The reset of the service day.
    reset: bool,
    /// A time that passed during the round before; it never leads to another one.
    catching_up: bool,
    why: String,
}

impl Wake {
    fn read_again(&mut self, why: &str) {
        self.observe = true;
        self.reset = false;
        self.why = why.to_owned();
    }
}

enum Ended {
    Done,
    Busy,
    Failed,
}

struct Service<'s> {
    runner: &'s mut dyn Rounds,
    clock: &'s dyn Fn() -> ZonedDateTime,
    log: &'s dyn Fn(&str),
    reset_skip: SignedDuration,
    plan: Arc<Schedule>,
    wake: Wake,
    /// Resumed: nothing runs before the next wake.
    waiting: bool,
}

/// Schedule rounds until a stop is requested. It fails only when the schedule has no next wake.
pub fn run_service(
    runner: &mut dyn Rounds,
    pause: &dyn Pause,
    clock: &dyn Fn() -> ZonedDateTime,
    options: &Options,
    log: &dyn Fn(&str),
) -> Result<(), ScheduleError> {
    let plan = runner.schedule();
    let observe = options.start == Start::ObserveFirst;
    let why = if observe {
        "启动后先只读读取"
    } else {
        "启动补跑"
    };
    let mut service = Service {
        runner,
        clock,
        log,
        reset_skip: options.reset_skip,
        plan,
        wake: Wake {
            at: None,
            observe,
            reset: false,
            catching_up: false,
            why: why.to_owned(),
        },
        waiting: false,
    };
    if options.start == Start::Resume {
        service.resume();
    }
    let mut failures = 0;
    let mut busy_since: Option<ZonedDateTime> = None;
    while !pause.is_set() {
        let began = clock();
        let ended = match service.attempt(&began) {
            Ok(ended) => ended,
            Err(LockError::AlreadyRunning(_)) => Ended::Busy,
            // Rediscover later; never replay a round whose outcome is not known.
            Err(_) => Ended::Failed,
        };
        match ended {
            Ended::Busy => {
                if !service.wake.observe {
                    let now = clock();
                    if busy_since.is_none() {
                        log("账号正被占用，每分钟再试这一轮，最多 30 分钟");
                    }
                    let since = busy_since.get_or_insert_with(|| now.clone());
                    if elapsed(since, &now) < BUSY_RETRY {
                        // Keep the due round: run it once the account is free.
                        pause.wait(BUSY_WAIT);
                        continue;
                    }
                }
                busy_since = None;
                log("账号一直被占用，放弃这一轮，稍后只读读取");
                pause.wait(BUSY_WAIT);
                service.wake.read_again("账号被占用后重新读取");
                continue;
            }
            Ended::Failed => {
                busy_since = None;
                failures += 1;
                let wait = backoff(failures);
                log(&format!(
                    "失败（连续 {failures} 次），{} 秒后只读重试",
                    wait.as_secs()
                ));
                pause.wait(wait);
                service.wake.read_again("失败后重新读取");
                continue;
            }
            Ended::Done => {
                busy_since = None;
                failures = 0;
            }
        }
        // A phase whose work is out keeps only its idle times.
        service.plan = Arc::new(service.runner.effective_schedule(&clock()));
        if service.catch_up(&began) {
            continue;
        }
        let due = service.next()?;
        // Short waits that a stop request ends also follow a clock that was set.
        while !pause.is_set() {
            let left = elapsed(&clock(), &due);
            if !left.is_positive() {
                break;
            }
            let left = Duration::try_from(left).unwrap_or(options.tick);
            pause.wait(options.tick.min(left.max(MIN_WAIT)));
        }
    }
    log("收到停止信号，调度退出");
    Ok(())
}

impl Service<'_> {
    fn log(&self, text: &str) {
        (self.log)(text);
    }

    fn resume(&mut self) {
        if self.runner.draw_day(&(self.clock)()).is_ok() {
            self.waiting = true;
            self.log("沿用已保存的卡片，不登录，等下一轮");
        } else {
            self.wake.read_again("沿用卡片失败，先只读读取");
        }
    }

    /// Do what the due wake asks for.
    fn attempt(&mut self, began: &ZonedDateTime) -> Result<Ended, LockError> {
        if mem::take(&mut self.waiting) {
            return Ok(Ended::Done);
        }
        let observe = self.wake.observe;
        if self.wake.reset && observe {
            let following = self.plan.next_check(began, &self.runner.candidates()).ok();
            if let Some(next) = following.filter(|next| elapsed(began, next) <= self.reset_skip) {
                if self.runner.draw_day(began)? {
                    self.log(&format!(
                        "换日：{} 就有一轮，不登录，按清单出新一天的卡片",
                        hour_minute(&next)
                    ));
                } else {
                    self.log("换日：有一轮正在运行，由它出新一天的卡片");
                }
                return Ok(Ended::Done);
            }
        }
        let phases = (!observe).then(|| self.runner.phases_for(began, self.wake.at.as_ref()));
        let named = match phases.as_deref() {
            None => String::new(),
            Some([]) => {
                let when = self.wake.at.as_ref().map_or("?".to_owned(), hour_minute);
                self.log(&format!("{when} 没有到期的阶段，跳过"));
                return Ok(Ended::Done);
            }
            Some(phases) => format!("，阶段 {}", phases.join("、")),
        };
        let kind = if observe { "只读" } else { "" };
        self.log(&format!("开始{kind}一轮：{}{named}", self.wake.why));
        let result = self.runner.run_once(&Round {
            observe_only: observe,
            phases,
            now: Some((self.clock)()),
            manual: false,
        })?;
        let took = elapsed(began, &(self.clock)());
        self.log(&format!("一轮结束：{}", outcome(&result, took)));
        Ok(if result.status == "busy" {
            Ended::Busy
        } else if observe && result.code != 0 {
            Ended::Failed
        } else {
            Ended::Done
        })
    }

    /// Make a time that passed during the round the due wake; false when there is none or the
    /// round was itself such a catch-up.
    fn catch_up(&mut self, began: &ZonedDateTime) -> bool {
        // Always taken: what a catch-up round leaves is not run later either.
        let late = self.late();
        if self.wake.catching_up {
            return false;
        }
        if let Some(late) = late {
            let when = hour_minute(&late);
            self.log(&format!("下一轮 马上（服务器时刻 {when} 在这一轮里已过）"));
            self.catch_up_at(late, format!("补跑服务器时刻 {when}"));
            return true;
        }
        let missed = self.missed(began);
        if missed.is_empty() {
            return false;
        }
        // Now is no fixed or server time, so only owed slots run.
        let names = missed.join("、");
        self.log(&format!("下一轮 马上（{names} 的阶段时刻在这一轮里已过）"));
        self.catch_up_at((self.clock)(), format!("补跑阶段时刻（{names}）"));
        true
    }

    fn catch_up_at(&mut self, at: ZonedDateTime, why: String) {
        self.wake = Wake {
            at: Some(at),
            observe: false,
            reset: false,
            catching_up: true,
            why,
        };
    }

    /// The earliest server time the last round reported that passed during it.
    ///
    /// Not when another wake is due at once anyway (that round runs instead, so no fixed time is
    /// skipped), and no time in the reset's quiet window or of an earlier service day.
    fn late(&mut self) -> Option<ZonedDateTime> {
        let taken = self.runner.take_overdue();
        let now = (self.clock)();
        let day = self.plan.service_day(&now);
        let first = taken
            .into_iter()
            .map(|stamp| self.plan.local(&stamp.to_zoned_datetime(TimeZone::UTC)))
            .filter(|stamp| {
                !self.plan.quiet(stamp)
                    && stamp.datetime() <= now.datetime()
                    && self.plan.service_day(stamp) == day
            })
            .min_by_key(ZonedDateTime::datetime)?;
        (!self.due_at_once(&now)).then_some(first)
    }

    /// Slotted phases whose slot time passed during the round that just ended; none when another
    /// wake is due at once anyway (that round runs them).
    fn missed(&self, began: &ZonedDateTime) -> Vec<String> {
        let now = (self.clock)();
        let missed = self.runner.missed_slots(began, &now);
        if missed.is_empty() || self.due_at_once(&now) {
            return Vec::new();
        }
        missed
    }

    fn due_at_once(&self, now: &ZonedDateTime) -> bool {
        self.plan
            .next_wake(now, &self.runner.candidates())
            .map_or(true, |(due, _)| elapsed(now, &due) <= SAME_TIME)
    }

    /// Set the next ordinary wake and return its time.
    fn next(&mut self) -> Result<ZonedDateTime, ScheduleError> {
        let candidates = self.runner.candidates();
        let (due, reset) = self.plan.next_wake(&(self.clock)(), &candidates)?;
        let when = hour_minute(&due);
        let why = if reset {
            "换日".to_owned()
        } else {
            let kind = if self.plan.is_fixed(&due) {
                "固定时刻"
            } else if self.plan.is_dynamic(&due, &candidates) {
                "服务器时刻"
            } else {
                "阶段时刻"
            };
            format!("{kind} {when}")
        };
        self.log(&format!("下一轮 {when}（{why}）"));
        self.wake = Wake {
            at: Some(due.clone()),
            observe: reset,
            reset,
            catching_up: false,
            why,
        };
        Ok(due)
    }
}

/// From one wall-clock time to another of the same zone.
fn elapsed(from: &ZonedDateTime, to: &ZonedDateTime) -> SignedDuration {
    to.datetime().duration_since(from.datetime())
}

fn hour_minute(when: &ZonedDateTime) -> String {
    when.strftime("%H:%M").to_string()
}

fn outcome(result: &RoundResult, took: SignedDuration) -> String {
    let card = match result.delivery.status {
        "local" => "只存看板",
        "quota_paused" => "暂停（飞书额度用完，下月恢复）",
        status => status,
    };
    format!(
        "状态 {}，退出码 {}，{} 个阶段，卡片 {card}，用时 {} 秒",
        result.status,
        result.code,
        result.phases,
        took.as_secs()
    )
}

#[cfg(test)]
mod tests;
