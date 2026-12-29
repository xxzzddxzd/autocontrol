//! Static admission checks of the adapter against the yslzm checkout.
//!
//! Port of `autocontrol/projects/yslzm/conformance.py`. The worker speaks its own progress
//! protocol; these checks prove that everything its current source can report is understood here,
//! so no event, status or job silently disappears from the card. The worker's definitions are
//! Python, so the project's own interpreter loads them and prints what they hold.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use super::states::PHASE_JOBS;
use crate::admission::{Criterion, Level};
use crate::board::catalog::TaskKind;
use crate::projects::{Record, Setup, os_error_name, resolve};
use crate::worker::{Job, MAX_OUTPUT, Sinks, WorkerError, last_json_line, run_streamed};

const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// The probe reports no progress; its pipe stays unused.
const PROBE_ENV: &str = "AUTOCONTROL_PROBE_FD";
/// Loads one stdlib-only module by path and prints its definitions as the last line.
const PROBE: &str = r"
import importlib.util, json, sys
name, path = sys.argv[1:]
try:
    spec = importlib.util.spec_from_file_location('yslzm_' + name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    if name == 'progress_events':
        found = {
            'tasks': sorted(set(module.TASKS) | set(module.ALIASES.values())),
            'states': sorted(module.STATES),
            'reasons': sorted(module.REASONS),
            'units': sorted(module.UNITS),
        }
    else:
        found = {'slots': {item.section: list(item.schedule) for item in module.MODULES if item.schedule}}
    answer = json.dumps(found)
except Exception as error:
    answer = json.dumps({'error': type(error).__name__})
print('\n' + answer)
";

fn item(
    id: &'static str,
    title: &'static str,
    passed: bool,
    detail: impl Into<String>,
) -> Criterion {
    Criterion {
        id,
        level: Level::Must,
        title,
        passed,
        detail: detail.into(),
    }
}

pub fn check(setup: &Setup) -> Vec<Criterion> {
    let events = match read_module(setup, "progress_events") {
        Ok(events) => events,
        // The worker source itself is broken or missing.
        Err(why) => return vec![item("Y0", "读取执行器进度上报定义", false, why)],
    };
    let catalog = &setup.catalog;
    vec![
        all_known(
            "Y1",
            "执行器可能上报的任务 ID 都在卡片目录中",
            "未识别",
            texts(events.get("tasks")),
            |task| catalog.task_id(task).is_some(),
        ),
        all_known(
            "Y2",
            "执行器上报的状态都有明确映射",
            "未映射",
            texts(events.get("states")),
            |state| catalog.maps(state),
        ),
        all_known(
            "Y3",
            "执行器上报的原因码都有中文说明",
            "缺少",
            texts(events.get("reasons")),
            |reason| catalog.reasons.contains_key(reason),
        ),
        all_known(
            "Y4",
            "执行器使用的单位都被允许",
            "缺少",
            texts(events.get("units")),
            |unit| catalog.units.contains(unit),
        ),
        jobs_item(setup),
        timeout_item(setup.phase_timeout),
        slots_item(setup),
    ]
}

/// What a module of the checkout defines; the error says why it cannot be read.
fn read_module(setup: &Setup, name: &str) -> Result<Record, String> {
    let path = resolve(&setup.workdir).join(format!("business/{name}.py"));
    let path = path.to_string_lossy();
    // Isolated: nothing of the checkout is importable by name, and no bytecode is written.
    let argv = [
        setup.python.as_str(),
        "-I",
        "-B",
        "-c",
        PROBE,
        name,
        path.as_ref(),
    ]
    .map(str::to_owned);
    let folder = if setup.workdir.is_dir() {
        setup.workdir.as_path()
    } else {
        Path::new("/")
    };
    let job = Job {
        timeout: Some(LOAD_TIMEOUT),
        ..Job::new(&argv, folder, PROBE_ENV)
    };
    let ended = run_streamed(
        &job,
        Sinks {
            on_event: &mut |_: Option<&[u8]>| {},
            on_line: None,
            on_stderr: None,
        },
    )
    .map_err(|error| match error {
        WorkerError::Timeout { .. } => format!("{} 秒内没有读完", LOAD_TIMEOUT.as_secs()),
        WorkerError::Io(error) => {
            format!("无法运行 {}：{}", setup.python, os_error_name(&error))
        }
    })?;
    let answer =
        last_json_line(&ended.stdout, MAX_OUTPUT).ok_or_else(|| "没有读到定义".to_owned())?;
    match answer.get("error").and_then(Value::as_str) {
        Some(error) => Err(error.to_owned()),
        None => Ok(answer),
    }
}

fn texts(value: Option<&Value>) -> Vec<&str> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn all_known(
    id: &'static str,
    title: &'static str,
    lacking: &str,
    words: Vec<&str>,
    known: impl Fn(&str) -> bool,
) -> Criterion {
    let odd: Vec<&str> = words.into_iter().filter(|word| !known(word)).collect();
    let detail = if odd.is_empty() {
        String::new()
    } else {
        format!("{lacking}：{}", odd.join("、"))
    };
    item(id, title, odd.is_empty(), detail)
}

/// Y5: each phase runs the jobs the adapter knows, and no others.
fn jobs_item(setup: &Setup) -> Criterion {
    const TITLE: &str = "各阶段任务表与适配器一致";
    let path = setup.workdir.join("business/additional_daily_policies.py");
    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) => return item("Y5", TITLE, false, os_error_name(&error)),
    };
    let jobs = upstream_jobs(&source);
    if jobs.is_empty() {
        return item("Y5", TITLE, false, "未解析到任务表");
    }
    let mut problems = Vec::new();
    for (phase, names) in jobs {
        let known = PHASE_JOBS
            .iter()
            .find(|(name, _)| *name == phase)
            .map_or(&[][..], |(_, jobs)| *jobs);
        for name in &names {
            if !known.contains(name) {
                problems.push(format!("{phase}.{name} 不在结果摘要中"));
            }
            let listed = setup
                .catalog
                .task(name)
                .is_some_and(|task| matches!(task.kind, TaskKind::Job) && task.section == phase);
            if !listed {
                problems.push(format!("{phase}.{name} 不在卡片目录中"));
            }
        }
        problems.extend(
            known
                .iter()
                .filter(|name| !names.contains(*name))
                .map(|name| format!("{phase}.{name} 执行器已不再运行")),
        );
    }
    item("Y5", TITLE, problems.is_empty(), problems.join("；"))
}

/// The jobs of each phase, from the `jobs=(...)` tables of `additional_daily_policies.py`.
fn upstream_jobs(source: &str) -> BTreeMap<&str, Vec<&str>> {
    let mut jobs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut command = None;
    let mut inside = false;
    for line in source.lines() {
        if let Some(phase) = phase_branch(line) {
            command = Some(phase);
            inside = false;
            continue;
        }
        let Some(phase) = command else {
            continue;
        };
        if line.contains("jobs=(") {
            inside = true;
            jobs.insert(phase, Vec::new());
        }
        if inside && ends_table(line) {
            inside = false;
        }
        if inside {
            jobs.entry(phase).or_default().extend(job_names(line));
        }
    }
    jobs
}

/// The statement on a line of the function's own body, which is indented by four.
fn statement(line: &str) -> Option<&str> {
    let indent = line.chars().take_while(|c| c.is_whitespace()).count();
    (indent == 4).then(|| line.trim_start())
}

/// `if command=='craft':`
fn phase_branch(line: &str) -> Option<&str> {
    let line = statement(line)?;
    let rest = line
        .strip_prefix("if")
        .or_else(|| line.strip_prefix("elif"))?;
    let (name, _) = rest.strip_prefix(" command=='")?.split_once("':")?;
    let plain = !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_lowercase());
    plain.then_some(name)
}

fn ends_table(line: &str) -> bool {
    let Some(line) = statement(line) else {
        return false;
    };
    let other_branch = line
        .strip_prefix("elif")
        .or_else(|| line.strip_prefix("else"))
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'));
    other_branch || line.starts_with("for name,run in jobs")
}

/// The names in `('gold_purchase',run),('heart_crafting',run)`.
fn job_names(line: &str) -> impl Iterator<Item = &str> {
    line.split("('").skip(1).filter_map(|part| {
        let (name, _) = part.split_once("',")?;
        let plain = !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_');
        plain.then_some(name)
    })
}

fn timeout_item(limit: Option<Duration>) -> Criterion {
    let limit = limit.filter(|limit| !limit.is_zero());
    let detail = limit.map_or_else(
        || "未设置".to_owned(),
        |limit| format!("{} 秒", limit.as_secs()),
    );
    item("Y6", "阶段有超时上限（有界执行）", limit.is_some(), detail)
}

/// Y7: the console's fixed slots equal the modules' schedules in the registry.
fn slots_item(setup: &Setup) -> Criterion {
    const TITLE: &str = "固定时段与模块注册表一致";
    type Slots<'a> = BTreeMap<&'a str, Vec<&'a str>>;
    let registry = match read_module(setup, "module_registry") {
        Ok(registry) => registry,
        Err(why) => return item("Y7", TITLE, false, why),
    };
    let wanted: Slots<'_> = registry
        .get("slots")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(phase, times)| (phase.as_str(), texts(Some(times))))
        .collect();
    let actual: Slots<'_> = setup
        .schedule
        .spec()
        .slots
        .iter()
        .map(|(phase, times)| (phase.as_str(), times.iter().map(String::as_str).collect()))
        .collect();
    let shown = |slots: &Slots<'_>, phase: &str| {
        slots
            .get(phase)
            .map_or_else(|| "无".to_owned(), |times| times.join("、"))
    };
    let phases: BTreeSet<&str> = wanted.keys().chain(actual.keys()).copied().collect();
    let problems: Vec<String> = phases
        .into_iter()
        .filter(|phase| wanted.get(phase) != actual.get(phase))
        .map(|phase| {
            format!(
                "{phase}：注册表 {}，控制台 {}",
                shown(&wanted, phase),
                shown(&actual, phase)
            )
        })
        .collect();
    if !problems.is_empty() {
        return item("Y7", TITLE, false, problems.join("；"));
    }
    let slots: Vec<String> = actual
        .iter()
        .map(|(phase, times)| format!("{phase} {}", times.join(" ")))
        .collect();
    item("Y7", TITLE, true, slots.join("、"))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::super::Yslzm;
    use super::*;
    use crate::projects::Options;

    const EVENTS: &str = r"
print('noise', end='')
TASKS = frozenset(['arena', 'cardbook', 'mystery'])
ALIASES = {'old_name': 'arena'}
STATES = frozenset(['complete', 'weird_state'])
REASONS = frozenset(['action_exception', 'brand_new_reason'])
UNITS = frozenset(['次', '桶'])
";
    const POLICIES: &str = r"
def run(command):
    if command=='craft':
        jobs=(('gold_purchase',x),('mystery_job',y))
    elif command=='wardrobe':
        jobs=(('palette_unlock',a),('qianhuan',b))
    else:raise ValueError('invalid additional phase')
    for name,run in jobs:
        pass
";
    const REGISTRY: &str = r"
from types import SimpleNamespace as NS
MODULES = (NS(section='cardbook', schedule=('06:00', '12:00')), NS(section='auto', schedule=()))
";

    fn project(files: &[(&str, &str)]) -> (TempDir, Yslzm) {
        let folder = tempfile::tempdir().unwrap();
        let business = folder.path().join("business");
        fs::create_dir(&business).unwrap();
        for (name, text) in files {
            fs::write(business.join(format!("{name}.py")), text).unwrap();
        }
        let project = Yslzm::new(&Options {
            workdir: Some(folder.path().to_path_buf()),
            private: Some(folder.path().join("private")),
            python: None,
        });
        (folder, project)
    }

    #[test]
    fn each_check_detects_drift() {
        let (folder, mut project) = project(&[
            ("progress_events", EVENTS),
            ("additional_daily_policies", POLICIES),
            ("module_registry", REGISTRY),
        ]);
        project.setup.phase_timeout = None;
        let items = check(&project.setup);
        let ids: Vec<&str> = items.iter().map(|item| item.id).collect();
        assert_eq!(ids, ["Y1", "Y2", "Y3", "Y4", "Y5", "Y6", "Y7"]);
        assert!(items.iter().all(|item| !item.passed), "{items:?}");
        assert_eq!(items[0].detail, "未识别：mystery");
        assert_eq!(items[1].detail, "未映射：weird_state");
        assert_eq!(items[2].detail, "缺少：brand_new_reason");
        assert_eq!(items[3].detail, "缺少：桶");
        for part in [
            "craft.mystery_job 不在结果摘要中",
            "craft.mystery_job 不在卡片目录中",
            "craft.stamina_purchase 执行器已不再运行",
        ] {
            assert!(items[4].detail.contains(part), "{}", items[4].detail);
        }
        assert!(!items[4].detail.contains("wardrobe"));
        assert_eq!(items[5].detail, "未设置");
        assert_eq!(
            items[6].detail,
            "cardbook：注册表 06:00、12:00，控制台 06:00、14:00、22:00"
        );
        assert!(!folder.path().join("business/__pycache__").exists());
    }

    #[test]
    fn a_source_that_cannot_be_read_is_named() {
        let (_folder, mut project) = project(&[]);
        let only = |setup: &Setup| {
            let items = check(setup);
            assert_eq!(items.len(), 1);
            assert_eq!((items[0].id, items[0].passed), ("Y0", false));
            items[0].detail.clone()
        };
        assert_eq!(only(&project.setup), "FileNotFoundError");
        let events = project.setup.workdir.join("business/progress_events.py");
        fs::write(&events, "TASKS = (\n").unwrap();
        assert_eq!(only(&project.setup), "SyntaxError");
        // Definitions that are not there, or a module that ends the interpreter.
        fs::write(&events, "TASKS = []\n").unwrap();
        assert_eq!(only(&project.setup), "AttributeError");
        fs::write(&events, "import sys\nsys.exit(0)\n").unwrap();
        assert_eq!(only(&project.setup), "没有读到定义");

        fs::write(&events, EVENTS).unwrap();
        let items = check(&project.setup);
        assert_eq!(items[4].detail, "FileNotFoundError");
        assert_eq!(items[6].detail, "FileNotFoundError");
        assert!(items[5].passed && !items[4].passed && !items[6].passed);

        project.setup.python = "/missing/python".to_owned();
        assert_eq!(
            only(&project.setup),
            "无法运行 /missing/python：FileNotFoundError"
        );
    }

    #[test]
    fn job_tables_are_read_per_phase() {
        let source = "def f(command):\n    if command=='craft':\n        \
            jobs=(('a',lambda:g('gold')),\n            ('b',h))\n    \
            elif command=='activities':\n        x=1\n        jobs=(('c',i),('d',j))\n    \
            else:raise ValueError('x')\n    for name,run in jobs:\n        pass\n";
        let expected = BTreeMap::from([("activities", vec!["c", "d"]), ("craft", vec!["a", "b"])]);
        assert_eq!(upstream_jobs(source), expected);
        assert!(upstream_jobs("jobs=(('a',b))\n").is_empty());
    }

    /// Reads the checkout on this machine; without one there is nothing to check.
    #[test]
    fn the_adapter_understands_the_current_worker() {
        let project = Yslzm::new(&Options::default());
        let events = project.setup.workdir.join("business/progress_events.py");
        if !events.exists() {
            eprintln!("skipped: no yslzm checkout");
            return;
        }
        let failed: Vec<Criterion> = check(&project.setup)
            .into_iter()
            .filter(|item| !item.passed)
            .collect();
        assert!(failed.is_empty(), "{failed:?}");
    }
}
