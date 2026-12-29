//! The program itself, run in a home directory of its own.

use std::fs::{self, Permissions};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use autocontrol::lark::store::BoardStore;
use autocontrol::locks;
use serde_json::{Value, json};

/// The exit code, the standard output and the standard error.
fn run(home: &Path, arguments: &[&str]) -> (i32, String, String) {
    let done = Command::new(env!("CARGO_BIN_EXE_autocontrol"))
        .args(arguments)
        .env("HOME", home)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(home)
        .output()
        .unwrap();
    (
        done.status.code().unwrap(),
        String::from_utf8(done.stdout).unwrap(),
        String::from_utf8(done.stderr).unwrap(),
    )
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/ sits in the repository root")
        .to_path_buf()
}

fn make_private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
}

/// Copy `examples/demo_worker` (with the worker SDK vendored next to `worker.py`) into `home` so
/// tests never touch the workspace checkout. Returns `(manifest_path, private_dir, worker_dir)`.
fn copy_demo_worker(home: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let root = repo_root();
    let worker_dir = home.join("demo_worker");
    fs::create_dir_all(&worker_dir).unwrap();
    for file in ["autocontrol.json", "worker.py"] {
        fs::copy(
            root.join("examples/demo_worker").join(file),
            worker_dir.join(file),
        )
        .unwrap();
    }
    fs::copy(
        root.join("sdk/python/autocontrol_worker.py"),
        worker_dir.join("autocontrol_worker.py"),
    )
    .unwrap();
    let private_dir = home.join("private_demo");
    make_private_dir(&private_dir);
    (worker_dir.join("autocontrol.json"), private_dir, worker_dir)
}

fn free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.local_addr().unwrap().port()
}

fn http_get(port: u16, path: &str) -> Result<String, std::io::Error> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

fn poll_http_get(port: u16, path: &str, timeout: Duration) -> String {
    let until = Instant::now() + timeout;
    while Instant::now() < until {
        if let Ok(answer) = http_get(port, path) {
            if !answer.is_empty() {
                return answer;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("server on port {port} did not respond to GET {path} within {timeout:?}");
}

fn stop_child(child: &mut Child) -> Option<i32> {
    // SAFETY: the process is this test's own child and has not been waited for.
    unsafe { libc::kill(i32::try_from(child.id()).unwrap(), libc::SIGTERM) };
    child.wait().unwrap().code()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn it_names_its_version() {
    let home = tempfile::tempdir().unwrap();
    let (code, out, _) = run(home.path(), &["--version"]);
    assert_eq!(code, 0);
    assert_eq!(out, format!("autocontrol {}\n", env!("CARGO_PKG_VERSION")));
    assert_eq!(run(home.path(), &["no-such-command"]).0, 2);
}

#[test]
fn an_empty_home_has_no_projects() {
    let home = tempfile::tempdir().unwrap();
    let (code, out, err) = run(home.path(), &["projects"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("总控：未运行") && out.contains("飞书卡片：照常发送"));
    let (code, _, err) = run(home.path(), &["unregister", "alpha"]);
    assert_eq!(code, 1);
    assert!(err.contains("登记表里没有 alpha"));
}

#[test]
fn schemas_are_exported() {
    let home = tempfile::tempdir().unwrap();
    let (code, out, _) = run(home.path(), &["schema", "--out", "made"]);
    assert_eq!((code, out.lines().count()), (0, 3));
    assert!(home.path().join("made/event.schema.json").is_file());
}

#[test]
fn board_settings_are_changed_step_by_step() {
    let home = tempfile::tempdir().unwrap();
    let board = |arguments: &[&str]| run(home.path(), &[&["dashboard"], arguments].concat());
    assert_eq!(board(&["status"]).0, 1);
    let (code, out, err) = board(&["setup", "--url", "https://board.example.com"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("https://board.example.com/auth/callback"));
    assert_eq!(board(&["allow", "someone"]).0, 1);
    let (code, out, _) = board(&["allow", "ou_someone_0001"]);
    assert_eq!(code, 0);
    assert!(out.contains("白名单：1 人"));
    assert!(
        board(&["deny", "ou_someone_0001"])
            .1
            .contains("白名单：0 人")
    );
}

#[test]
fn a_bad_manifest_lists_its_problems() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("autocontrol.json"), "{}").unwrap();
    let (code, _, err) = run(home.path(), &["once", "--manifest", "autocontrol.json"]);
    assert_eq!(code, 1);
    assert!(err.starts_with("接入清单无效：\n  "), "{err}");
}

#[test]
fn the_board_is_served_once() {
    let home = tempfile::tempdir().unwrap();
    let port = free_port();
    let number = port.to_string();
    assert_eq!(run(home.path(), &["dashboard"]).0, 2);
    let setup = run(home.path(), &["dashboard", "setup", "--port", &number]);
    assert_eq!(setup.0, 0, "{}", setup.2);
    let mut served = Command::new(env!("CARGO_BIN_EXE_autocontrol"))
        .arg("dashboard")
        .env("HOME", home.path())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let answer = poll_http_get(port, "/", Duration::from_secs(10));
    let second = run(home.path(), &["dashboard"]);
    let exit_code = stop_child(&mut served);
    assert!(answer.starts_with("HTTP/1.1 302 "), "{answer}");
    assert_eq!(second.0, 75, "{}", second.2);
    assert_eq!(exit_code, Some(0));
}

#[test]
fn cards_switch_toggles_state_and_clears_quota_pause() {
    let home = tempfile::tempdir().unwrap();
    let console_dir = home.path().join(".config/autocontrol/console");
    let cards_file = console_dir.join("cards.json");
    let quota_file = console_dir.join("lark_quota.json");

    // Default state: cards are on and no switch file is created by `status`.
    let (code, out, err) = run(home.path(), &["cards", "status"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("飞书卡片：照常发送"), "{out}");
    assert!(!cards_file.exists());

    // Switch off -> creates 0600 cards.json with {"lark": false}.
    let (code, out, err) = run(home.path(), &["cards", "off"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("已停发") && out.contains("不用重启"), "{out}");
    assert_eq!(mode(&cards_file), 0o600);
    let saved: Value = serde_json::from_str(&fs::read_to_string(&cards_file).unwrap()).unwrap();
    assert_eq!(saved, json!({"lark": false}));

    let (code, out, err) = run(home.path(), &["cards", "status"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("已停发"), "{out}");

    // Place a future quota pause file while cards are off: `off` does not delete it.
    let future_pause = json!({
        "paused_until": 4_102_444_800.0,
        "since": 1_700_000_000.0,
        "reason": "quota_exhausted",
    });
    fs::write(&quota_file, format!("{future_pause}\n")).unwrap();
    let (code, out, err) = run(home.path(), &["cards", "off"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("已停发"), "{out}");
    assert!(quota_file.is_file());

    // Switch on -> writes {"lark": true} AND removes lark_quota.json.
    let (code, out, err) = run(home.path(), &["cards", "on"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("飞书卡片：照常发送") && out.contains("不用重启"),
        "{out}"
    );
    let saved: Value = serde_json::from_str(&fs::read_to_string(&cards_file).unwrap()).unwrap();
    assert_eq!(saved, json!({"lark": true}));
    assert!(!quota_file.exists());

    // With cards on and a future quota pause file, `status` reports the pause; `on` clears it.
    fs::write(&quota_file, format!("{future_pause}\n")).unwrap();
    let (code, out, err) = run(home.path(), &["cards", "status"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("飞书本月额度已用完，暂停到"), "{out}");

    let (code, out, err) = run(home.path(), &["cards", "on"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("飞书卡片：照常发送"), "{out}");
    assert!(!quota_file.exists());

    // Custom `--registry` scopes cards.json to that registry's parent directory.
    let custom_registry = home.path().join("custom_console/projects.json");
    let custom_str = custom_registry.to_str().unwrap();
    let (code, out, err) = run(home.path(), &["cards", "off", "--registry", custom_str]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("已停发"), "{out}");
    assert!(home.path().join("custom_console/cards.json").is_file());
    let (code, out, err) = run(home.path(), &["cards", "status"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("飞书卡片：照常发送"), "{out}");
}

#[test]
fn register_projects_and_unregister_lifecycle() {
    let home = tempfile::tempdir().unwrap();
    let (manifest, private_demo, _) = copy_demo_worker(home.path());
    let manifest_str = manifest.to_str().unwrap();
    let private_demo_str = private_demo.to_str().unwrap();
    let registry = home
        .path()
        .join(".config/autocontrol/console/projects.json");

    // Without admission record and without `--skip-admission`, register exits with code 3.
    let (code, _, err) = run(
        home.path(),
        &[
            "register",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("尚未通过准入检查"), "{err}");
    assert!(!registry.exists());

    // `--skip-admission` succeeds, writes projects.json (0600), and does not write a legacy
    // wrapper for a protocol manifest project.
    let (code, out, err) = run(
        home.path(),
        &[
            "register",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--skip-admission",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("已登记 demo") && out.contains("30 秒内接管"),
        "{out}"
    );
    assert!(out.contains("只在看板上显示"), "{out}");
    assert_eq!(mode(&registry), 0o600);
    assert!(!private_demo.join("run_scheduled.py").exists());

    // Register built-in `yslzm` with `--disable`: writes disabled entry AND creates legacy wrapper.
    let work_yslzm = home.path().join("work_yslzm");
    let private_yslzm = home.path().join("private_yslzm");
    fs::create_dir_all(&work_yslzm).unwrap();
    make_private_dir(&private_yslzm);
    let (code, out, err) = run(
        home.path(),
        &[
            "register",
            "--project",
            "yslzm",
            "--workdir",
            work_yslzm.to_str().unwrap(),
            "--private",
            private_yslzm.to_str().unwrap(),
            "--disable",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("已登记 yslzm（暂停调度）"), "{out}");
    let wrapper = private_yslzm.join("run_scheduled.py");
    assert!(wrapper.is_file());
    assert_eq!(mode(&wrapper), 0o600);
    let wrapper_text = fs::read_to_string(&wrapper).unwrap();
    assert!(
        wrapper_text.contains(env!("CARGO_BIN_EXE_autocontrol"))
            && wrapper_text.contains("\"once\"")
            && wrapper_text.contains("\"yslzm\"")
            && wrapper_text.contains("os.execv"),
        "{wrapper_text}"
    );

    // `projects` formatted text lists both projects with enabled/disabled states.
    let (code, out, err) = run(home.path(), &["projects"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("总控：未运行")
            && out.contains("demo　启用")
            && out.contains("yslzm　停用")
            && out.contains("飞书卡片：照常发送"),
        "{out}"
    );

    // `projects --json` returns structured JSON matching projects.json.
    let (code, out, err) = run(home.path(), &["projects", "--json"]);
    assert_eq!(code, 0, "{err}");
    let listed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(listed["console_running"], json!(false));
    let items = listed["projects"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["name"], json!("demo"));
    assert_eq!(items[0]["enabled"], json!(true));
    assert!(items[0]["manifest"].as_str().unwrap().starts_with('/'));
    assert_eq!(items[1]["name"], json!("yslzm"));
    assert_eq!(items[1]["project"], json!("yslzm"));
    assert_eq!(items[1]["enabled"], json!(false));

    // Unregister removes each entry; unregistering a missing name exits 1.
    let (code, out, err) = run(home.path(), &["unregister", "demo"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("已移除 demo"), "{out}");

    let (code, _, err) = run(home.path(), &["unregister", "demo"]);
    assert_eq!(code, 1);
    assert!(err.contains("登记表里没有 demo"), "{err}");

    // After a real live `check`, `register` succeeds WITHOUT `--skip-admission`.
    let (code, _, err) = run(
        home.path(),
        &[
            "check",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = run(
        home.path(),
        &[
            "register",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("已登记 demo"), "{out}");

    // Cleanly unregister both projects.
    assert_eq!(run(home.path(), &["unregister", "demo"]).0, 0);
    assert_eq!(run(home.path(), &["unregister", "yslzm"]).0, 0);
    let (code, out, err) = run(home.path(), &["projects", "--json"]);
    assert_eq!(code, 0, "{err}");
    let listed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(listed["projects"], json!([]));
}

#[test]
fn check_static_json_and_live_on_demo_worker() {
    let home = tempfile::tempdir().unwrap();
    let (manifest, private_demo, _) = copy_demo_worker(home.path());
    let manifest_str = manifest.to_str().unwrap();
    let private_demo_str = private_demo.to_str().unwrap();

    // `--static --json`: grades M1/M2/M9, skips live discovery (M3..M8 fail), exits 1, does not save.
    let (code, out, err) = run(
        home.path(),
        &[
            "check",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--static",
            "--json",
        ],
    );
    assert_eq!(code, 1, "{err}");
    let static_report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(static_report["project"], json!("demo"));
    assert_eq!(static_report["passed"], json!(false));
    assert_eq!(static_report["digest"].as_str().unwrap().len(), 64);
    assert!(static_report.get("saved_to").is_none());
    let criterion = |report: &Value, id: &str| {
        report["criteria"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(criterion(&static_report, "M1")["passed"], json!(true));
    assert_eq!(criterion(&static_report, "M2")["passed"], json!(true));
    assert_eq!(criterion(&static_report, "M9")["passed"], json!(true));
    assert_eq!(criterion(&static_report, "M3")["passed"], json!(false));
    assert_eq!(
        criterion(&static_report, "M3")["detail"],
        json!("未执行只读发现")
    );
    assert!(!private_demo.join("admission/demo.json").exists());

    // Live check (formatted text): exits 0 and writes 0600 admission record.
    let (code, out, err) = run(
        home.path(),
        &[
            "check",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("准入检查：demo  通过")
            && out.contains("✓ M1 [必须]")
            && out.contains("✓ M7 [必须]")
            && out.contains("只读发现：退出码 0")
            && out.contains("记录："),
        "{out}"
    );
    let record_path = private_demo.join("admission/demo.json");
    assert!(record_path.is_file());
    assert_eq!(mode(&record_path), 0o600);

    // Live check with `--repeat 2 --json`: verifies S4 consistency and full JSON structure.
    let (code, out, err) = run(
        home.path(),
        &[
            "check",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--repeat",
            "2",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let live_report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(live_report["project"], json!("demo"));
    assert_eq!(live_report["passed"], json!(true));
    assert_eq!(live_report["observe"]["exit_code"], json!(0));
    assert_eq!(live_report["observe"]["events_rejected"], json!(0));
    assert!(live_report["observe"]["events"].as_u64().unwrap() >= 1);
    assert_eq!(criterion(&live_report, "S4")["passed"], json!(true));
    assert_eq!(
        live_report["saved_to"].as_str().unwrap(),
        record_path.to_str().unwrap()
    );
}

#[test]
fn once_runs_observe_single_phase_full_round_and_respects_busy_lock() {
    let home = tempfile::tempdir().unwrap();
    let (manifest, private_demo, worker_dir) = copy_demo_worker(home.path());
    let manifest_str = manifest.to_str().unwrap();
    let private_demo_str = private_demo.to_str().unwrap();

    // Admission gate: exit 3 before check.
    let (code, _, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 3, "{err}");

    // Admit demo_worker via `check`.
    let (code, _, err) = run(
        home.path(),
        &[
            "check",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 0, "{err}");

    // Unknown `--phase` fails with exit 1.
    let (code, _, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--phase",
            "bogus",
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("unknown phase 'bogus'"), "{err}");

    // `--observe-only`: read-only discovery, writes board & metrics DB, does NOT mutate worker state.
    let (code, out, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--observe-only",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let observed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(observed["code"], json!(0));
    assert_eq!(observed["status"], json!("observed"));
    assert_eq!(observed["delivery"]["status"], json!("local"));
    assert!(private_demo.join("daily_board.sqlite3").is_file());
    assert!(private_demo.join("metrics.sqlite3").is_file());
    assert!(!worker_dir.join("state.json").exists());

    // `--phase daily`: executes only the `daily` phase and mutates worker `state.json`.
    let (code, out, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--phase",
            "daily",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let daily: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(daily["code"], json!(0));
    assert_eq!(daily["status"], json!("finished"));
    assert_eq!(daily["phases"], json!(1));
    assert_eq!(daily["delivery"]["status"], json!("local"));
    let daily_day = daily["service_day"].as_str().unwrap();
    let daily_snap =
        BoardStore::latest_snapshot(&private_demo.join("daily_board.sqlite3"), "demo", daily_day)
            .expect("daily phase saved a snapshot");
    let daily_phase_names: Vec<&str> = daily_snap["phases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["phase"].as_str())
        .collect();
    assert_eq!(daily_phase_names, ["daily"]);
    let state: Value =
        serde_json::from_str(&fs::read_to_string(worker_dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(state["signin"], json!(true));
    assert_eq!(state["mail"], json!(0));
    assert_eq!(state["energy"], json!(1));

    // Full execute round runs both `daily` and `shop`.
    let (code, out, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 0, "{err}");
    let full: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(full["code"], json!(0));
    assert_eq!(full["status"], json!("finished"));
    assert_eq!(full["phases"], json!(2));
    assert_eq!(full["delivery"]["status"], json!("local"));
    let full_day = full["service_day"].as_str().unwrap();
    let full_snap =
        BoardStore::latest_snapshot(&private_demo.join("daily_board.sqlite3"), "demo", full_day)
            .expect("full round saved a snapshot");
    let full_phase_names: Vec<&str> = full_snap["phases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["phase"].as_str())
        .collect();
    assert_eq!(full_phase_names, ["daily", "shop"]);

    // Busy `round.lock`: returns exit 2 and {"status": "busy", "code": 2}.
    let held = locks::acquire(&private_demo.join("round.lock")).unwrap();
    let (code, out, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    drop(held);
    assert_eq!(code, 2, "{err}");
    let busy: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(busy, json!({"status": "busy", "code": 2}));
}

#[test]
fn metrics_reports_json_and_text_after_once() {
    let home = tempfile::tempdir().unwrap();
    let (manifest, private_demo, _) = copy_demo_worker(home.path());
    let manifest_str = manifest.to_str().unwrap();
    let private_demo_str = private_demo.to_str().unwrap();

    // Missing metrics database fails with exit 1.
    let (code, _, err) = run(
        home.path(),
        &[
            "metrics",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("还没有运行指标记录"), "{err}");

    // Populate metrics.sqlite3 via an observe round and a full execute round.
    let (code, _, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--observe-only",
            "--skip-admission",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--skip-admission",
        ],
    );
    assert_eq!(code, 0, "{err}");

    // `metrics --json` returns structured report and exit 0 (healthy).
    let (code, out, err) = run(
        home.path(),
        &[
            "metrics",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--json",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["project"], json!("demo"));
    assert_eq!(report["days"], json!(7));
    assert_eq!(report["rounds"], json!(2));
    assert_eq!(report["healthy"], json!(true));
    assert_eq!(report["observe"]["runs"], json!(1));
    assert_eq!(report["overall"]["runs"], json!(2));
    assert_eq!(report["phases"]["daily"]["runs"], json!(1));
    assert_eq!(report["phases"]["shop"]["runs"], json!(1));
    assert_eq!(report["checks"].as_array().unwrap().len(), 8);
    let tasks = report["tasks"].as_object().unwrap();
    for key in ["signin", "mail", "energy", "weekly_pack"] {
        assert!(tasks.contains_key(key), "missing task {key}: {tasks:?}");
    }

    // Formatted text report includes project summary, phase stats, checks, and task rates.
    let (code, out, err) = run(
        home.path(),
        &[
            "metrics",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("demo 近 7 天运行指标")
            && out.contains("阶段 daily:")
            && out.contains("阶段 shop:")
            && out.contains("指标检查：")
            && out.contains("任务完成率"),
        "{out}"
    );
}

#[test]
fn preview_renders_demo_stages_html_and_manifest_snapshot() {
    let home = tempfile::tempdir().unwrap();

    // `--demo running` prints Card JSON 2.0 to stdout and reports size/tags on stderr.
    let (code, out, err) = run(home.path(), &["preview", "--demo", "running"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("字节") && err.contains("个元素和组件"),
        "{err}"
    );
    let running_card: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(running_card["schema"], json!("2.0"));
    assert_eq!(running_card["header"]["template"], json!("blue"));
    assert!(
        running_card["config"]["summary"]["content"]
            .as_str()
            .unwrap()
            .contains("执行中")
    );

    // `--demo finished --out <json> --html <html>` writes both files and leaves stdout empty.
    let finished_json = home.path().join("finished.json");
    let finished_html = home.path().join("finished.html");
    let (code, out, err) = run(
        home.path(),
        &[
            "preview",
            "--demo",
            "finished",
            "--out",
            finished_json.to_str().unwrap(),
            "--html",
            finished_html.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.is_empty(), "{out}");
    let finished_card: Value =
        serde_json::from_str(&fs::read_to_string(&finished_json).unwrap()).unwrap();
    assert_eq!(finished_card["schema"], json!("2.0"));
    assert_eq!(finished_card["header"]["template"], json!("orange"));
    let html = fs::read_to_string(&finished_html).unwrap();
    assert!(
        html.contains("<!doctype html>") && html.contains("以闪亮之名"),
        "{html}"
    );

    // `--demo done --out <json>` renders green all-done header.
    let done_json = home.path().join("done.json");
    let (code, _, err) = run(
        home.path(),
        &[
            "preview",
            "--demo",
            "done",
            "--out",
            done_json.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{err}");
    let done_card: Value = serde_json::from_str(&fs::read_to_string(&done_json).unwrap()).unwrap();
    assert_eq!(done_card["schema"], json!("2.0"));
    assert_eq!(done_card["header"]["template"], json!("green"));
    assert_eq!(
        done_card["header"]["text_tag_list"][0]["text"]["content"],
        json!("全部完成")
    );

    // Manifest project without `--snapshot` fails with a clear hint.
    let (manifest, private_demo, _) = copy_demo_worker(home.path());
    let manifest_str = manifest.to_str().unwrap();
    let private_demo_str = private_demo.to_str().unwrap();
    let (code, _, err) = run(
        home.path(),
        &[
            "preview",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("请用 --snapshot 指定快照"), "{err}");

    // Populate a real snapshot from `once --observe-only`, then preview it with `--snapshot`.
    let (code, out, err) = run(
        home.path(),
        &[
            "once",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--observe-only",
            "--skip-admission",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let observed: Value = serde_json::from_str(&out).unwrap();
    let service_day = observed["service_day"].as_str().unwrap();
    let snapshot = BoardStore::latest_snapshot(
        &private_demo.join("daily_board.sqlite3"),
        "demo",
        service_day,
    )
    .expect("observe saved a snapshot");
    let snap_file = home.path().join("demo_snap.json");
    fs::write(&snap_file, serde_json::to_string_pretty(&snapshot).unwrap()).unwrap();

    let demo_card_json = home.path().join("demo_card.json");
    let demo_card_html = home.path().join("demo_card.html");
    let (code, _, err) = run(
        home.path(),
        &[
            "preview",
            "--manifest",
            manifest_str,
            "--private",
            private_demo_str,
            "--snapshot",
            snap_file.to_str().unwrap(),
            "--out",
            demo_card_json.to_str().unwrap(),
            "--html",
            demo_card_html.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{err}");
    let demo_card: Value =
        serde_json::from_str(&fs::read_to_string(&demo_card_json).unwrap()).unwrap();
    assert_eq!(demo_card["schema"], json!("2.0"));
    assert!(
        demo_card["header"]["title"]["content"]
            .as_str()
            .unwrap()
            .contains("示例脚本")
    );
    let demo_html = fs::read_to_string(&demo_card_html).unwrap();
    assert!(demo_html.contains("示例脚本"), "{demo_html}");
}

#[test]
fn dashboard_dev_serves_healthz_and_html_and_exits_cleanly_on_sigterm() {
    let home = tempfile::tempdir().unwrap();
    let (manifest, private_demo, _) = copy_demo_worker(home.path());
    let manifest_str = manifest.to_str().unwrap();
    let private_demo_str = private_demo.to_str().unwrap();

    // Register demo_worker and save a real snapshot so the dev board renders a live card.
    assert_eq!(
        run(
            home.path(),
            &[
                "register",
                "--manifest",
                manifest_str,
                "--private",
                private_demo_str,
                "--skip-admission",
            ],
        )
        .0,
        0
    );
    assert_eq!(
        run(
            home.path(),
            &[
                "once",
                "--manifest",
                manifest_str,
                "--private",
                private_demo_str,
                "--observe-only",
                "--skip-admission",
            ],
        )
        .0,
        0
    );

    // Note: `dashboard setup` was never called; `--dev` requires neither settings nor lock.
    let port = free_port();
    let port_str = port.to_string();
    let mut served = Command::new(env!("CARGO_BIN_EXE_autocontrol"))
        .args(["dashboard", "--dev", "--port", &port_str])
        .env("HOME", home.path())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let healthz = poll_http_get(port, "/healthz", Duration::from_secs(10));
    let index = http_get(port, "/").unwrap();
    let exit_code = stop_child(&mut served);

    assert!(healthz.starts_with("HTTP/1.1 200 "), "{healthz}");
    assert!(healthz.ends_with("\r\n\r\nok"), "{healthz}");
    assert!(index.starts_with("HTTP/1.1 200 "), "{index}");
    assert!(
        index
            .to_ascii_lowercase()
            .contains("content-type: text/html"),
        "{index}"
    );
    assert!(
        index.contains("<!doctype html>") && index.contains("示例脚本"),
        "{index}"
    );
    assert_eq!(exit_code, Some(0));
}
