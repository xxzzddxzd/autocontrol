use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::Path;

use super::*;
use crate::lark::publisher::PublisherStatus;
use crate::locks;
use crate::schedule::{ScheduleSpec, beijing};

/// A time of the test day.
fn at(text: &str) -> Timestamp {
    format!("2026-11-17T{text}:00+08:00").parse().unwrap()
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The times of the yslzm project.
fn schedule() -> Schedule {
    Schedule::new(ScheduleSpec {
        times: owned(&["04:30", "06:00", "13:15", "21:15"]),
        slots: vec![("cardbook".to_owned(), owned(&["06:00", "14:00", "22:00"]))],
        dynamic_phases: Some(owned(&["activities"])),
        ..ScheduleSpec::default()
    })
    .unwrap()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Run,
    Observe,
    Draw,
}

/// A clock that only waits and rounds move; it asks to stop after `limit` calls.
struct World {
    now: Cell<Timestamp>,
    calls: RefCell<Vec<(Call, Timestamp)>>,
    waits: RefCell<Vec<Duration>>,
    limit: usize,
}

impl World {
    fn call(&self, call: Call, when: &ZonedDateTime) {
        self.calls.borrow_mut().push((call, when.timestamp()));
    }
}

impl Pause for World {
    fn is_set(&self) -> bool {
        self.calls.borrow().len() >= self.limit
    }

    fn wait(&self, timeout: Duration) {
        self.waits.borrow_mut().push(timeout);
        self.now
            .set(self.now.get() + SignedDuration::try_from(timeout).unwrap());
    }
}

struct Fake<'w> {
    world: &'w World,
    /// How the rounds end; those after them finish.
    results: VecDeque<Result<RoundResult, LockError>>,
    /// The wake of each round that is not read-only.
    wakes: RefCell<Vec<Option<Timestamp>>>,
    /// How long each round takes.
    minutes: i64,
    /// Per round, the server times that passed during it.
    late: VecDeque<Vec<Timestamp>>,
    overdue: BTreeSet<Timestamp>,
    /// Per round, the phases whose slot time passed during it.
    missed: RefCell<VecDeque<Vec<String>>>,
    draw: fn() -> Result<bool, LockError>,
}

impl Rounds for Fake<'_> {
    fn schedule(&self) -> Arc<Schedule> {
        Arc::new(schedule())
    }

    fn effective_schedule(&self, _: &ZonedDateTime) -> Schedule {
        schedule()
    }

    fn candidates(&self) -> Vec<Value> {
        Vec::new()
    }

    fn phases_for(&self, _: &ZonedDateTime, scheduled_at: Option<&ZonedDateTime>) -> Vec<String> {
        self.wakes
            .borrow_mut()
            .push(scheduled_at.map(ZonedDateTime::timestamp));
        owned(&["auto"])
    }

    fn missed_slots(&self, _: &ZonedDateTime, _: &ZonedDateTime) -> Vec<String> {
        self.missed.borrow_mut().pop_front().unwrap_or_default()
    }

    fn take_overdue(&mut self) -> BTreeSet<Timestamp> {
        mem::take(&mut self.overdue)
    }

    fn draw_day(&mut self, now: &ZonedDateTime) -> Result<bool, LockError> {
        self.world.call(Call::Draw, now);
        (self.draw)()
    }

    fn run_once(&mut self, round: &Round) -> Result<RoundResult, LockError> {
        let call = if round.observe_only {
            Call::Observe
        } else {
            Call::Run
        };
        self.world.call(call, round.now.as_ref().unwrap());
        let now = &self.world.now;
        now.set(now.get() + SignedDuration::from_mins(self.minutes));
        self.overdue = self.late.pop_front().into_iter().flatten().collect();
        self.results
            .pop_front()
            .unwrap_or_else(|| Ok(ended("finished", 0)))
    }
}

fn ended(status: &'static str, code: i32) -> RoundResult {
    RoundResult {
        status,
        code,
        service_day: "2026-11-17".to_owned(),
        phases: 2,
        delivery: PublisherStatus {
            status: "sent",
            error_code: None,
            api_code: None,
            pending: 0,
            busy: false,
        },
    }
}

fn broken() -> LockError {
    locks::check_private_dir(Path::new("/nonexistent/private")).unwrap_err()
}

struct Served {
    calls: Vec<(Call, Timestamp)>,
    wakes: Vec<Option<Timestamp>>,
    waits: Vec<Duration>,
    lines: Vec<String>,
}

impl Served {
    fn kinds(&self) -> Vec<Call> {
        self.calls.iter().map(|(call, _)| *call).collect()
    }

    fn times(&self) -> Vec<Timestamp> {
        self.calls.iter().map(|(_, when)| *when).collect()
    }

    #[track_caller]
    fn logged(&self, line: &str) {
        assert!(
            self.lines.iter().any(|logged| logged == line),
            "{line} is not in {:#?}",
            self.lines
        );
    }
}

fn serve(
    start: &str,
    limit: usize,
    options: &Options,
    adjust: impl FnOnce(&mut Fake<'_>),
) -> Served {
    let world = World {
        now: Cell::new(at(start)),
        calls: RefCell::default(),
        waits: RefCell::default(),
        limit,
    };
    let mut runner = Fake {
        world: &world,
        results: VecDeque::new(),
        wakes: RefCell::default(),
        minutes: 0,
        late: VecDeque::new(),
        overdue: BTreeSet::new(),
        missed: RefCell::default(),
        draw: || Ok(true),
    };
    adjust(&mut runner);
    let lines = RefCell::new(Vec::new());
    run_service(
        &mut runner,
        &world,
        &|| world.now.get().to_zoned_datetime(beijing()),
        options,
        &|text: &str| lines.borrow_mut().push(text.to_owned()),
    )
    .unwrap();
    let wakes = runner.wakes.take();
    Served {
        calls: world.calls.take(),
        wakes,
        waits: world.waits.take(),
        lines: lines.take(),
    }
}

fn starting(start: Start) -> Options {
    Options {
        start,
        ..Options::default()
    }
}

#[test]
fn a_catch_up_round_at_the_start_then_sleep_until_the_next_wake() {
    let served = serve("10:00", 2, &Options::default(), |_| {});
    assert_eq!(
        served.calls,
        [(Call::Run, at("10:00")), (Call::Run, at("13:15"))]
    );
    assert_eq!(served.wakes, [None, Some(at("13:15"))]);
    assert!(!served.waits.is_empty());
    assert!(
        served
            .waits
            .iter()
            .all(|wait| *wait <= Duration::from_secs(30))
    );
}

#[test]
fn a_busy_account_delays_the_due_round_instead_of_dropping_it() {
    let served = serve("10:00", 3, &Options::default(), |runner| {
        runner.results = VecDeque::from([
            Ok(ended("busy", 2)),
            Err(LockError::AlreadyRunning("round.lock".into())),
        ]);
    });
    assert_eq!(served.kinds(), [Call::Run; 3]);
    assert_eq!(served.waits[..2], [Duration::from_secs(60); 2]);
    // Still the same wake.
    assert_eq!(served.wakes, [None, None, None]);
}

#[test]
fn a_round_busy_for_half_an_hour_is_given_up_for_read_only_discovery() {
    let served = serve("10:00", 33, &Options::default(), |runner| {
        runner.results = (0..40).map(|_| Ok(ended("busy", 2))).collect();
    });
    let kinds = served.kinds();
    assert_eq!(kinds[..31], [Call::Run; 31]);
    assert_eq!(kinds[31..], [Call::Observe; 2]);
}

#[test]
fn errors_and_failed_discovery_back_off_exponentially() {
    let served = serve("10:00", 5, &Options::default(), |runner| {
        runner.results = VecDeque::from([
            Err(broken()),
            Ok(ended("observed", 1)),
            Ok(ended("observed", 1)),
            Ok(ended("observed", 0)),
        ]);
    });
    assert_eq!(served.waits[..3], [60, 120, 240].map(Duration::from_secs));
    assert_eq!(
        served.kinds(),
        [
            Call::Run,
            Call::Observe,
            Call::Observe,
            Call::Observe,
            Call::Run
        ]
    );
    served.logged("失败（连续 3 次），240 秒后只读重试");
    for failures in [10, u32::MAX] {
        assert_eq!(backoff(failures), Duration::from_secs(900));
    }
}

#[test]
fn a_round_that_failed_is_not_repeated() {
    // Its record says what failed; only a runner error or a failed discovery is retried.
    let served = serve("10:00", 2, &Options::default(), |runner| {
        runner.results = VecDeque::from([Ok(ended("finished", 1))]);
    });
    assert_eq!(served.times(), [at("10:00"), at("13:15")]);
}

#[test]
fn the_reset_wakes_for_discovery_when_no_round_follows_soon() {
    let options = Options {
        reset_skip: SignedDuration::ZERO,
        ..Options::default()
    };
    let served = serve("04:40", 2, &options, |_| {});
    assert_eq!(served.calls[1], (Call::Observe, at("05:00")));
}

#[test]
fn a_reset_followed_soon_by_a_round_draws_the_new_day_without_a_login() {
    let served = serve("04:40", 3, &Options::default(), |_| {});
    assert_eq!(
        served.calls,
        [
            (Call::Run, at("04:40")),
            (Call::Draw, at("05:00")),
            (Call::Run, at("06:00")),
        ]
    );
    served.logged("换日：06:00 就有一轮，不登录，按清单出新一天的卡片");

    let served = serve("04:40", 2, &Options::default(), |runner| {
        runner.draw = || Ok(false);
    });
    served.logged("换日：有一轮正在运行，由它出新一天的卡片");
}

#[test]
fn reading_first_changes_nothing_before_the_next_wake() {
    let served = serve("10:00", 2, &starting(Start::ObserveFirst), |_| {});
    assert_eq!(
        served.calls,
        [(Call::Observe, at("10:00")), (Call::Run, at("13:15"))]
    );
    assert_eq!(served.lines[0], "开始只读一轮：启动后先只读读取");
}

#[test]
fn resuming_waits_for_the_next_wake_without_a_login() {
    let served = serve("10:00", 2, &starting(Start::Resume), |_| {});
    assert_eq!(
        served.calls,
        [(Call::Draw, at("10:00")), (Call::Run, at("13:15"))]
    );
    assert_eq!(served.lines[0], "沿用已保存的卡片，不登录，等下一轮");
    served.logged("下一轮 13:15（固定时刻 13:15）");
}

#[test]
fn a_card_that_cannot_be_taken_up_is_read_again() {
    let served = serve("10:00", 2, &starting(Start::Resume), |runner| {
        runner.draw = || Err(broken());
    });
    assert_eq!(served.kinds(), [Call::Draw, Call::Observe]);
    assert_eq!(served.lines[0], "开始只读一轮：沿用卡片失败，先只读读取");
}

#[test]
fn the_log_says_why_each_round_runs_and_how_it_ended() {
    let served = serve("10:00", 1, &Options::default(), |_| {});
    assert_eq!(
        served.lines,
        [
            "开始一轮：启动补跑，阶段 auto",
            "一轮结束：状态 finished，退出码 0，2 个阶段，卡片 sent，用时 0 秒",
            "下一轮 13:15（固定时刻 13:15）",
            "收到停止信号，调度退出",
        ]
    );
}

#[test]
fn a_server_time_that_passed_during_the_round_runs_right_after_it_once() {
    let served = serve("10:00", 3, &Options::default(), |runner| {
        runner.minutes = 5;
        runner.late = VecDeque::from([vec![at("10:03")], vec![at("10:08")]]);
    });
    // The catch-up round's own passed time starts nothing.
    assert_eq!(served.times(), [at("10:00"), at("10:05"), at("13:15")]);
    assert_eq!(served.wakes, [None, Some(at("10:03")), Some(at("13:15"))]);
}

#[test]
fn a_passed_server_time_is_left_to_a_round_that_is_due_soon_anyway() {
    let served = serve("13:09", 2, &Options::default(), |runner| {
        runner.minutes = 5;
        runner.late = VecDeque::from([vec![at("13:11")]]);
    });
    assert_eq!(served.times(), [at("13:09"), at("13:15")]);
    assert_eq!(served.wakes[1], Some(at("13:15")));
}

#[test]
fn a_slot_time_that_passed_during_the_round_runs_right_after_it_once() {
    let served = serve("13:15", 3, &Options::default(), |runner| {
        runner.minutes = 59;
        runner.missed = RefCell::new(VecDeque::from([owned(&["cardbook"]), owned(&["cardbook"])]));
    });
    // The 14:00 slot passed while the 13:15 round ran.
    assert_eq!(served.times(), [at("13:15"), at("14:14"), at("21:15")]);
    assert_eq!(served.wakes[1], Some(at("14:14")));
    served.logged("下一轮 马上（cardbook 的阶段时刻在这一轮里已过）");
    served.logged("开始一轮：补跑阶段时刻（cardbook），阶段 auto");
}
