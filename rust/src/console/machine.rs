//! The console's view of the real machine: processes, locks, files and the clock.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command, ExitStatus, Output, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::{Launch, Process, System, View, folder, restart_blocker, stamp};
use crate::admission::{find_program, passed_digest};
use crate::lark::store::BoardStore;
use crate::locks::{self, LockError};
use crate::projects::manifest::manifest_digest;
use crate::projects::os_error_name;
use crate::registry::Entry;

const CAFFEINATE: &str = "/usr/bin/caffeinate";

/// Stands still while the machine sleeps, as Python's monotonic clock does.
#[cfg(target_os = "macos")]
const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
#[cfg(not(target_os = "macos"))]
const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;

/// A child known by its pid, so that it can be followed after the process replaced its program.
pub struct Owned {
    pid: i32,
    code: Option<i32>,
}

impl Owned {
    fn new(pid: i32) -> Self {
        // Zero and negative numbers name groups of processes.
        Self {
            pid,
            code: (pid <= 0).then_some(-1),
        }
    }
}

impl Process for Owned {
    fn pid(&self) -> i32 {
        self.pid
    }

    fn poll(&mut self) -> Option<i32> {
        if self.code.is_none() {
            let mut status = 0;
            // SAFETY: the status is a valid place to write to.
            let done = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if done == self.pid {
                let status = ExitStatus::from_raw(status);
                let signal = status.signal().unwrap_or(1);
                self.code = Some(status.code().unwrap_or(-signal));
            } else if done < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                self.code = Some(-1); // not this process's child: nothing to collect
            }
        }
        self.code
    }

    fn signal(&mut self, number: i32) -> io::Result<()> {
        // Until its status is collected the pid cannot name another process.
        // SAFETY: kill has no memory effects.
        if self.poll().is_none() && unsafe { libc::kill(self.pid, number) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub struct Machine {
    program: PathBuf,
}

impl Machine {
    pub fn new(program: &Path) -> Self {
        Self {
            program: program.to_path_buf(),
        }
    }
}

impl System for Machine {
    type Process = Owned;

    fn clock(&self) -> f64 {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a valid place to write to; this clock always exists.
        unsafe { libc::clock_gettime(CLOCK, &mut time) };
        time.tv_sec as f64 + time.tv_nsec as f64 / 1e9
    }

    fn sleep(&mut self, time: Duration) {
        thread::sleep(time);
    }

    /// In a session of its own, so that a signal to the console's group does not reach it.
    fn spawn(&mut self, launch: Launch<'_>) -> io::Result<Owned> {
        let Some((program, arguments)) = launch.command.split_first() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let output = match &launch.log {
            Some(log) if launch.log_output => Some(log.try_clone()?),
            _ => None,
        };
        let sink = |file: Option<File>| file.map_or_else(Stdio::null, Stdio::from);
        let mut command = Command::new(program);
        command
            .args(arguments)
            .current_dir(launch.folder)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::null())
            .stdout(sink(output))
            .stderr(sink(launch.log));
        if let Some(zone) = launch.time_zone {
            command.env("TZ", zone);
        }
        // SAFETY: setsid may be called between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        start(&mut command)
    }

    fn adopt(&mut self, pid: i32) -> Owned {
        Owned::new(pid)
    }

    fn lock_free(&self, lock: &Path) -> Result<bool, LockError> {
        locks::is_free(lock)
    }

    fn load(&self, entry: &Entry) -> Result<View, String> {
        entry.open().map(|project| View::of(project.as_ref()))
    }

    fn digest(&self, entry: &Entry) -> Option<String> {
        manifest_digest(Path::new(entry.manifest.as_ref()?))
    }

    fn passed(&self, entry: &Entry) -> Option<String> {
        passed_digest(Path::new(&entry.private), &entry.name)
    }

    fn quiet(&self, view: &View) -> Option<String> {
        blocker(view).unwrap_or_else(|why| Some(format!("无法确认是否空闲：{why}")))
    }

    fn code(&self) -> Option<String> {
        let mut file = File::open(&self.program).ok()?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 8192];
        loop {
            let count = file.read(&mut buffer).ok()?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        Some(
            hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        )
    }

    fn code_works(&self) -> bool {
        let mut command = Command::new(&self.program);
        command.arg("--version").current_dir(folder(&self.program));
        run_for(&mut command, Duration::from_secs(60)).is_ok_and(|done| done.status.success())
    }

    fn keep_awake(&mut self) -> Option<Owned> {
        if !Path::new(CAFFEINATE).exists() {
            return None;
        }
        let mut command = Command::new(CAFFEINATE);
        command
            .args(["-i", "-w", &process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        start(&mut command).ok()
    }

    /// `Command::exec` would change signal settings even when it fails, and this process goes on
    /// then.
    fn replace(&mut self, command: &[String]) -> io::Error {
        let Ok(command) = command
            .iter()
            .map(|part| CString::new(part.as_str()))
            .collect::<Result<Vec<_>, _>>()
        else {
            return io::ErrorKind::InvalidInput.into();
        };
        let Some(program) = command.first() else {
            return io::ErrorKind::InvalidInput.into();
        };
        let mut arguments: Vec<_> = command.iter().map(|part| part.as_ptr()).collect();
        arguments.push(ptr::null());
        // SAFETY: the texts outlive the call and the list ends with a null pointer.
        unsafe { libc::execv(program.as_ptr(), arguments.as_ptr()) };
        io::Error::last_os_error()
    }

    fn say(&self, text: &str) {
        // A log line never affects the console.
        let _ = writeln!(io::stderr(), "{} {text}", stamp());
    }
}

/// Start a child whose end [`Owned::poll`] collects.
#[allow(clippy::zombie_processes)]
fn start(command: &mut Command) -> io::Result<Owned> {
    let child = command.spawn()?;
    Ok(Owned::new(child.id() as i32))
}

/// Run a command that says little, for at most `limit`.
fn run_for(command: &mut Command, limit: Duration) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + limit;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output()
}

fn blocker(view: &View) -> Result<Option<String>, String> {
    // Who holds the round lock, without touching the lock itself: a round starting at that moment
    // must never find it taken.
    let lsof = find_program("lsof").unwrap_or_else(|| PathBuf::from("/usr/sbin/lsof"));
    let mut command = Command::new(lsof);
    command.arg("-t").arg(&view.round_lock);
    let holders = run_for(&mut command, Duration::from_secs(20))
        .map_err(|error| os_error_name(&error).to_owned())?
        .stdout;
    let schedule = &view.schedule;
    let now = schedule.now();
    let day = schedule.service_day(&now);
    let board = BoardStore::latest_snapshot(&view.board_db, &view.board, &day).unwrap_or_default();
    let reported = board["dynamic_candidates"].as_array();
    let (next, _) = schedule
        .next_wake(&now, reported.map_or(&[], Vec::as_slice))
        .map_err(|error| error.to_string())?;
    let mut due = vec![next];
    if let Some(stored) = schedule.local_value(&board["next_check_at"]) {
        due.push(stored);
    }
    let running = !holders.trim_ascii().is_empty() || board["running"] == true;
    Ok(restart_blocker(&now, running, &due))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;

    use super::*;
    use crate::lark::digest;
    use crate::lark::store::{Changes, Sanitizer};
    use crate::projects::manifest::demo;
    use crate::storage;

    fn ended(process: &mut Owned) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(code) = process.poll() {
                return code;
            }
            assert!(Instant::now() < deadline, "the child did not end");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn shell(script: &str) -> Vec<String> {
        ["/bin/sh", "-c", script].map(str::to_owned).to_vec()
    }

    #[test]
    fn a_child_has_its_own_session_zone_and_log() {
        let folder = tempfile::tempdir().unwrap();
        let log = folder.path().join("log");
        let mut machine = Machine::new(Path::new("/bin/sh"));
        let mut child = machine
            .spawn(Launch {
                command: &shell("echo $TZ; echo problem >&2; exit 3"),
                folder: folder.path(),
                time_zone: Some("Asia/Shanghai"),
                log: Some(File::create(&log).unwrap()),
                log_output: true,
            })
            .unwrap();
        assert_eq!(ended(&mut child), 3);
        assert_eq!(child.poll(), Some(3));
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "Asia/Shanghai\nproblem\n"
        );

        let missing = machine.spawn(Launch {
            command: &["/no/such/program".to_owned()],
            folder: folder.path(),
            time_zone: None,
            log: None,
            log_output: false,
        });
        assert!(missing.is_err());
    }

    #[test]
    fn a_child_is_followed_by_its_pid_alone() {
        let mut machine = Machine::new(Path::new("/bin/sh"));
        let child = machine
            .spawn(Launch {
                command: &["/bin/sleep".to_owned(), "60".to_owned()],
                folder: Path::new("/"),
                time_zone: None,
                log: None,
                log_output: false,
            })
            .unwrap();
        // SAFETY: it only reads.
        assert_eq!(unsafe { libc::getsid(child.pid()) }, child.pid());
        let mut adopted = machine.adopt(child.pid());
        assert_eq!(adopted.poll(), None);
        adopted.signal(libc::SIGTERM).unwrap();
        assert_eq!(ended(&mut adopted), -libc::SIGTERM);
        for stranger in [1, 0, -1] {
            assert_eq!(machine.adopt(stranger).poll(), Some(-1));
        }
    }

    #[test]
    fn a_program_counts_when_it_answers() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("program");
        let machine = Machine::new(&program);
        assert_eq!(machine.code(), None);
        assert!(!machine.code_works());
        let write = |script: &str| {
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
        };
        write("#!/bin/sh\n[ \"$1\" = --version ]\n");
        let first = machine.code();
        assert!(first.is_some() && machine.code_works());
        write("#!/bin/sh\nexit 1\n");
        assert!(machine.code() != first && !machine.code_works());
    }

    #[test]
    fn a_failed_replacement_returns() {
        let mut machine = Machine::new(Path::new("/no/such/program"));
        let error = machine.replace(&["/no/such/program".to_owned()]);
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_held_round_lock_blocks_a_restart() {
        let folder = tempfile::tempdir().unwrap();
        let private = folder.path().join("private");
        storage::private_folder(&private).unwrap();
        let manifest = folder.path().join("autocontrol.json");
        let mut data = demo();
        data["private"] = json!(private.to_str().unwrap());
        fs::write(&manifest, data.to_string()).unwrap();
        let entry = Entry {
            name: "demo".to_owned(),
            project: None,
            manifest: Some(manifest.to_str().unwrap().to_owned()),
            workdir: None,
            private: private.to_str().unwrap().to_owned(),
            python: None,
            enabled: true,
        };
        let machine = Machine::new(Path::new("/bin/sh"));
        assert!(machine.digest(&entry).is_some());
        assert_eq!(machine.passed(&entry), None);
        let view = machine.load(&entry).unwrap();
        assert_eq!(view.name, "demo");
        let _held = locks::acquire(&view.round_lock).unwrap();
        assert_eq!(machine.quiet(&view).as_deref(), Some("正在跑一轮"));
    }

    #[test]
    fn the_clock_goes_forward() {
        let mut machine = Machine::new(Path::new("/bin/sh"));
        let before = machine.clock();
        machine.sleep(Duration::from_millis(5));
        assert!(before > 0.0 && machine.clock() > before);
    }

    #[test]
    fn stream_hashing_matches_full_file_digest() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("binary");
        // Larger than the 8 KiB streaming read buffer.
        let content: Vec<u8> = (0..20_000_u32).map(|i| (i % 251) as u8).collect();
        fs::write(&program, &content).unwrap();
        let machine = Machine::new(&program);
        assert_eq!(machine.code(), Some(digest(&content)));
    }

    #[test]
    fn malformed_next_check_at_does_not_block_a_reload() {
        let folder = tempfile::tempdir().unwrap();
        let private = folder.path().join("private");
        storage::private_folder(&private).unwrap();
        let manifest = folder.path().join("autocontrol.json");
        let mut data = demo();
        data["private"] = json!(private.to_str().unwrap());
        // Place the sole fixed wake far from now so only a broken stored next_check_at could block.
        let now = crate::schedule::beijing();
        let far = jiff::Timestamp::now()
            .to_zoned_datetime(now)
            .checked_add(jiff::SignedDuration::from_hours(3))
            .unwrap();
        data["schedule"]["times"] = json!([far.strftime("%H:%M").to_string()]);
        fs::write(&manifest, data.to_string()).unwrap();
        let entry = Entry {
            name: "demo".to_owned(),
            project: None,
            manifest: Some(manifest.to_str().unwrap().to_owned()),
            workdir: None,
            private: private.to_str().unwrap().to_owned(),
            python: None,
            enabled: true,
        };
        let machine = Machine::new(Path::new("/bin/sh"));
        let view = machine.load(&entry).unwrap();
        let day = view.schedule.service_day(&view.schedule.now());
        let store = BoardStore::open(&view.board_db, Sanitizer::default()).unwrap();
        let snapshot = json!({
            "project": "demo",
            "service_day": day,
            "running": false,
            "next_check_at": "not-a-timestamp",
        });
        store
            .save(
                "demo",
                &day,
                "local",
                &Changes {
                    snapshot: Some(&snapshot),
                    ..Changes::default()
                },
            )
            .unwrap();
        assert_eq!(machine.quiet(&view), None);
    }
}
