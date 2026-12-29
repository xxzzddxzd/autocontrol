//! The protocol's fixed words and limits.

pub const VERSION: u32 = 1;

/// One atomic pipe write (`PIPE_BUF`).
pub const MAX_EVENT_BYTES: usize = 4096;
/// Measured on the scope's compact JSON with every non-ASCII character escaped.
pub const MAX_SCOPE_BYTES: usize = 128 * 1024;
pub const MAX_WAKES: usize = 48;
pub const MAX_TASKS: usize = 256;
pub const MAX_VIOLATIONS: usize = 64;
/// Timestamps must be below 2^33 seconds.
pub const MAX_EPOCH: f64 = 8_589_934_592.0;

pub const EVENT_KINDS: &[&str] = &[
    "plan",
    "task_started",
    "task_progress",
    "task_finished",
    "task_failed",
];

/// How a phase may end.
pub const OUTCOMES: &[&str] = &[
    "complete", "partial", "waiting", "failed", "busy", "skipped",
];

/// The stages a worker may name as the place where it failed.
pub const WORKER_FAILURE_STAGES: &[&str] = &[
    "config", "lock", "login", "connect", "read", "execute", "write",
];

pub const TASK_FIELDS: &[&str] = &[
    "status",
    "reason",
    "current",
    "total",
    "unit",
    "next_run_at",
    "counts",
];

/// Every task status, in the order of `autocontrol/board/catalog.py`.
pub const STATUSES: &[&str] = &[
    "not_started",
    "incomplete",
    "running",
    "complete",
    "waiting",
    "blocked",
    "failed",
    "result_unavailable",
    "unsupported",
    "closed",
];

/// A lowercase letter, then up to 39 lowercase letters, digits or underscores.
pub fn is_task_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() <= 40
        && bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

pub const STANDARD_SHORT_REASONS: &[(&str, &str)] = &[
    ("login_required", "需要登录"),
    ("captcha_required", "需人工验证"),
    ("rate_limited", "频率受限"),
    ("server_maintenance", "服务器维护"),
    ("config_missing", "缺少配置"),
    ("forbidden", "未获授权"),
    ("insufficient_currency", "货币不足"),
    ("insufficient_stamina", "体力不足"),
    ("insufficient_items", "道具不足"),
    ("insufficient_materials", "材料不足"),
    ("waiting_for_stamina", "等待体力"),
    ("done_for_today", "明日继续"),
    ("config_outdated", "配置待更新"),
];

pub const DAY_DONE_REASONS: &[&str] = &["done_for_today"];

pub const REQUEST_PROBLEMS: &[&str] = &[
    "request_result_missing",
    "action_exception",
    "timeout",
    "session_interrupted",
    "ended_without_result",
];

pub const STANDARD_UNITS: &[&str] = &[
    "次", "项", "个", "份", "轮", "件", "套", "步", "封", "张", "点", "宝箱", "派遣",
];

/// Operational metrics a script reports in its result (all non-negative integers).
pub const METRIC_KEYS: &[(&str, &str)] = &[
    ("actions_sent", "发出的变更请求数（领取、购买、提交等）"),
    ("actions_confirmed", "收到成功回执的变更请求数"),
    ("actions_failed", "被明确拒绝或失败的变更请求数"),
    ("actions_unconfirmed", "已发出但未收到结果的变更请求数"),
    ("reads", "只读查询请求数"),
    ("retries", "重试次数（含重连）"),
    ("sessions", "本次新建的登录会话或连接数"),
];

/// Reason codes every project may use, with their texts.
pub const STANDARD_REASONS: &[(&str, &str)] = &[
    ("request_result_missing", "请求已发出，但未收到结果"),
    ("action_exception", "执行时发生异常，未收到成功结果"),
    ("timeout", "执行超时，尚未收到结果"),
    ("session_interrupted", "会话已中断"),
    ("session_unavailable", "当前会话不可用，尚未执行"),
    ("state_unavailable", "服务器尚未提供该项状态"),
    ("login_required", "需要重新登录"),
    ("captcha_required", "需要人工验证"),
    ("rate_limited", "请求过于频繁，稍后再试"),
    ("server_maintenance", "服务器维护中"),
    ("config_missing", "缺少配置或凭据"),
    ("forbidden", "当前授权或规则不允许执行"),
    ("insufficient_currency", "货币不足"),
    ("insufficient_stamina", "体力不足"),
    ("insufficient_items", "道具不足"),
    ("insufficient_materials", "材料不足"),
    ("waiting_for_refresh", "等待服务器刷新"),
    ("waiting_for_completion", "等待服务器任务到期"),
    ("waiting_for_stamina", "等待体力恢复"),
    ("not_open", "尚未开放"),
    ("done_for_today", "今日已无可做，明日继续"),
    ("unsupported", "发现目标，但尚无处理流程"),
    ("config_outdated", "本地配置落后于游戏版本"),
];

/// Where a phase failed, as shown on the board.
pub const FAILURE_STAGES: &[(&str, &str)] = &[
    ("config", "配置或凭据缺失"),
    ("lock", "资源被其他程序占用"),
    ("login", "登录失败"),
    ("connect", "连接服务器失败"),
    ("read", "读取状态失败"),
    ("execute", "业务执行环节失败"),
    ("write", "结果写出失败"),
    ("summary", "执行结果摘要未返回"),
    ("timeout", "执行超时"),
    ("protocol", "结果不符合接入协议"),
    ("process", "执行进程异常退出"),
    ("process_start", "执行进程启动失败"),
    ("project_cwd", "无法访问项目目录"),
];

/// The longest result line.
pub const MAX_RESULT_BYTES: usize = 2097152;

// Exit codes a worker uses.
pub const EXIT_BUSY: i32 = 2;
pub const EXIT_CONFIG: i32 = 3;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_OK: i32 = 0;

// The variables the console sets for a worker.
pub const ENV_DEADLINE: &str = "AUTOCONTROL_DEADLINE";
pub const ENV_MODE: &str = "AUTOCONTROL_MODE";
pub const ENV_PHASE: &str = "AUTOCONTROL_PHASE";
pub const ENV_PROGRESS_FD: &str = "AUTOCONTROL_PROGRESS_FD";
pub const ENV_PROJECT: &str = "AUTOCONTROL_PROJECT";
pub const ENV_PROTOCOL: &str = "AUTOCONTROL_PROTOCOL";
pub const ENV_RUN_ID: &str = "AUTOCONTROL_RUN_ID";
pub const ENV_SERVICE_DAY: &str = "AUTOCONTROL_SERVICE_DAY";
