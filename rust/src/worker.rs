//! Run a worker as a child process and stream its progress events.
//! Port of `autocontrol/worker.py`.
//!
//! Progress arrives as JSON lines on an inherited pipe whose descriptor number is passed in an
//! environment variable. Each line is handed to a callback; stdout is kept in a bounded buffer
//! (the last line is the worker's summary). stderr is discarded unless the caller asks for its
//! bounded tail, which it may keep for people to diagnose a failure. A panicking callback never
//! aborts the worker.

use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

/// Longest event line.
pub const MAX_EVENT: usize = 64 * 1024;
/// How much of the end of stdout is kept.
pub const MAX_OUTPUT: usize = 2 * 1024 * 1024 + 1;
/// How much of the end of stderr is kept.
pub const MAX_STDERR: usize = 16 * 1024;

const CHUNK: usize = 64 * 1024;
const POLL_MILLIS: libc::c_int = 250;
/// How long a terminated worker may take to end before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// macOS cannot create a pipe that is closed on exec in one step. One spawn at a time keeps a
/// worker started by another thread from inheriting this one's pipes.
static SPAWN: Mutex<()> = Mutex::new(());

/// What to run.
#[derive(Debug, Clone)]
pub struct Job<'a> {
    pub argv: &'a [String],
    pub cwd: &'a Path,
    /// The variable that tells the worker its progress descriptor.
    pub progress_env: &'a str,
    /// Added to the console's own environment.
    pub env: &'a [(String, String)],
    /// Written to stdin, which is then closed (`None`: stdin is empty).
    pub input: Option<&'a [u8]>,
    pub timeout: Option<Duration>,
    /// Every complete stdout line restarts the timeout: a worker that runs several phases prints
    /// one line per finished phase. Needs `on_line`.
    pub restart_timeout_on_line: bool,
}

impl<'a> Job<'a> {
    pub fn new(argv: &'a [String], cwd: &'a Path, progress_env: &'a str) -> Self {
        Self {
            argv,
            cwd,
            progress_env,
            env: &[],
            input: None,
            timeout: None,
            restart_timeout_on_line: false,
        }
    }
}

/// Receives bytes the worker wrote.
pub type Sink<'a> = &'a mut dyn FnMut(&[u8]);

/// Who hears about it. Lines come without their line ending.
pub struct Sinks<'a> {
    /// Each event line; `None` stands for one longer than [`MAX_EVENT`].
    pub on_event: &'a mut dyn FnMut(Option<&[u8]>),
    /// Each complete stdout line, while the worker runs.
    pub on_line: Option<Sink<'a>>,
    /// The end of stderr once the worker has ended, also after a timeout; not called when there
    /// was none.
    pub on_stderr: Option<Sink<'a>>,
}

/// A worker that ended by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    /// The exit code, or the negated number of the signal that ended it.
    pub code: i32,
    /// The last [`MAX_OUTPUT`] bytes of stdout.
    pub stdout: Vec<u8>,
}

#[derive(Debug)]
pub enum WorkerError {
    /// It ran too long and was stopped; what it had printed is kept.
    Timeout { stdout: Vec<u8> },
    /// It could not be started or followed.
    Io(io::Error),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { .. } => f.write_str("the worker timed out"),
            Self::Io(error) => write!(f, "the worker could not be run: {error}"),
        }
    }
}

impl std::error::Error for WorkerError {}

impl From<io::Error> for WorkerError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Run a worker to its end.
pub fn run_streamed(job: &Job<'_>, sinks: Sinks<'_>) -> Result<Finished, WorkerError> {
    let Sinks {
        on_event,
        on_line,
        on_stderr,
    } = sinks;
    let mut errors: Option<Vec<u8>> = on_stderr.is_some().then(Vec::new);
    let result = stream(job, on_event, on_line, errors.as_mut());
    if let (Some(sink), Some(tail)) = (on_stderr, errors.filter(|tail| !tail.is_empty())) {
        guarded(|| sink(&tail));
    }
    result
}

fn stream(
    job: &Job<'_>,
    on_event: &mut dyn FnMut(Option<&[u8]>),
    mut on_line: Option<Sink<'_>>,
    mut errors: Option<&mut Vec<u8>>,
) -> Result<Finished, WorkerError> {
    let from_now = || {
        job.timeout
            .and_then(|timeout| Instant::now().checked_add(timeout))
    };
    let mut deadline = from_now();
    let (mut running, progress) = start(job, errors.is_some())?;
    let child = &mut running.0;

    let mut progress = Some(progress);
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut stdin = child.stdin.take();
    let mut input = job.input.unwrap_or_default();
    if input.is_empty() {
        stdin = None;
    } else if let Some(pipe) = &stdin {
        set_nonblocking(pipe.as_raw_fd())?;
    }

    let mut output = Vec::new();
    let mut events = Lines::new(MAX_EVENT);
    let mut lines = Lines::new(MAX_OUTPUT);
    let mut buffer = vec![0; CHUNK];
    while progress.is_some() || stdout.is_some() || stderr.is_some() || stdin.is_some() {
        if expired(deadline) {
            stop(child);
            return Err(WorkerError::Timeout { stdout: output });
        }
        let only_stderr = progress.is_none() && stdout.is_none() && stdin.is_none();
        if only_stderr && child.try_wait()?.is_some() {
            // The worker is gone; a helper it left behind may hold its stderr open. Keep what is
            // already written, never wait.
            if let (Some(pipe), Some(tail)) = (stderr.take(), errors.as_deref_mut()) {
                drain(pipe, tail)?;
            }
            break;
        }

        let ready = wait_ready([
            descriptor(&progress),
            descriptor(&stdout),
            descriptor(&stderr),
            descriptor(&stdin),
        ])?;

        let chunk = read_ready(&mut progress, ready[0], &mut buffer)?;
        events.feed(chunk, |line| guarded(|| on_event(line)));

        let chunk = read_ready(&mut stdout, ready[1], &mut buffer)?;
        keep_tail(&mut output, chunk, MAX_OUTPUT);
        if let Some(sink) = on_line.as_mut() {
            lines.feed(chunk, |line| {
                // A line without a sensible length is never a phase summary.
                if let Some(line) = line {
                    guarded(|| sink(line));
                    if job.restart_timeout_on_line {
                        deadline = from_now();
                    }
                }
            });
        }

        let chunk = read_ready(&mut stderr, ready[2], &mut buffer)?;
        if let Some(tail) = errors.as_deref_mut() {
            keep_tail(tail, chunk, MAX_STDERR);
        }

        if let Some(pipe) = stdin.as_mut().filter(|_| ready[3]) {
            match pipe.write(&input[..input.len().min(CHUNK)]) {
                Ok(written) => input = &input[written..],
                Err(error) => match error.kind() {
                    ErrorKind::WouldBlock | ErrorKind::Interrupted => {}
                    // The worker does not want the rest.
                    ErrorKind::BrokenPipe => input = &[],
                    _ => return Err(error.into()),
                },
            }
            if input.is_empty() {
                stdin = None;
            }
        }
    }

    // Its streams are closed; the process normally exits right away.
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Finished {
                code: exit_code(status),
                stdout: output,
            });
        }
        if expired(deadline) {
            stop(child);
            return Err(WorkerError::Timeout { stdout: output });
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// A started worker. It never outlives the call that started it.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        stop(&mut self.0);
    }
}

/// Start the worker; returns it with the reading end of its progress pipe.
fn start(job: &Job<'_>, keep_stderr: bool) -> io::Result<(Running, File)> {
    let (program, args) = job
        .argv
        .split_first()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "the command is empty"))?;
    let piped = |wanted: bool| {
        if wanted {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    };

    let _one_at_a_time = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    let (read_end, write_end) = pipe()?;
    let inherited = write_end.as_raw_fd();
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(job.cwd)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .envs(job.env.iter().map(|(key, value)| (key, value)))
        .env(job.progress_env, inherited.to_string())
        .stdin(piped(job.input.is_some()))
        .stdout(Stdio::piped())
        .stderr(piped(keep_stderr));
    // SAFETY: the closure runs between fork and exec and only calls fcntl, which is
    // async-signal-safe. `write_end` is open until the spawn has returned.
    unsafe {
        command.pre_exec(move || check(libc::fcntl(inherited, libc::F_SETFD, 0)).map(drop));
    }
    let child = command.spawn()?;
    Ok((Running(child), File::from(read_end)))
}

/// Ask the worker to end, then make it.
fn stop(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    // SAFETY: the child has not been waited for, so its process id is still its own.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let asked = Instant::now();
    while asked.elapsed() < STOP_GRACE {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or(1))
}

fn expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Display and diagnostics never interrupt the worker.
fn guarded(call: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(call));
}

/// Splits a stream into lines and drops the ones that are too long.
struct Lines {
    limit: usize,
    pending: Vec<u8>,
    dropping: bool,
}

impl Lines {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            pending: Vec::new(),
            dropping: false,
        }
    }

    /// Calls `each` for every line `chunk` completes; `None` stands for one that was dropped.
    fn feed(&mut self, chunk: &[u8], mut each: impl FnMut(Option<&[u8]>)) {
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            if !self.dropping {
                self.pending.extend_from_slice(part);
                if self.pending.len() > self.limit {
                    self.pending.clear();
                    self.dropping = true;
                }
            }
            if part.ends_with(b"\n") {
                each((!self.dropping).then(|| without_line_end(&self.pending)));
                self.pending.clear();
                self.dropping = false;
            }
        }
    }
}

fn without_line_end(mut line: &[u8]) -> &[u8] {
    while let [rest @ .., b'\r' | b'\n'] = line {
        line = rest;
    }
    line
}

fn keep_tail(tail: &mut Vec<u8>, chunk: &[u8], limit: usize) {
    tail.extend_from_slice(chunk);
    if tail.len() > limit {
        tail.drain(..tail.len() - limit);
    }
}

/// Read once from a pipe that has something to say; at its end the pipe is closed.
fn read_ready<'b, R: Read>(
    pipe: &mut Option<R>,
    ready: bool,
    buffer: &'b mut [u8],
) -> io::Result<&'b [u8]> {
    let Some(open) = pipe.as_mut().filter(|_| ready) else {
        return Ok(&[]);
    };
    let count = loop {
        match open.read(buffer) {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            other => break other?,
        }
    };
    if count == 0 {
        *pipe = None;
    }
    Ok(&buffer[..count])
}

/// Read what a pipe already holds without waiting for its writer to close it.
fn drain(mut pipe: impl Read + AsRawFd, tail: &mut Vec<u8>) -> io::Result<()> {
    set_nonblocking(pipe.as_raw_fd())?;
    let mut buffer = vec![0; CHUNK];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => keep_tail(tail, &buffer[..count], MAX_STDERR),
            Err(error) => match error.kind() {
                ErrorKind::Interrupted => {}
                ErrorKind::WouldBlock => return Ok(()),
                _ => return Err(error),
            },
        }
    }
}

/// The descriptor to poll; poll ignores negative ones.
fn descriptor<T: AsRawFd>(pipe: &Option<T>) -> RawFd {
    pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd)
}

/// Wait a moment for any of three readers and one writer (the last).
fn wait_ready(descriptors: [RawFd; 4]) -> io::Result<[bool; 4]> {
    let mut polled = descriptors.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    polled[3].events = libc::POLLOUT;
    // SAFETY: `polled` is a valid array of that many entries for the whole call.
    let result = check(unsafe {
        libc::poll(
            polled.as_mut_ptr(),
            polled.len() as libc::nfds_t,
            POLL_MILLIS,
        )
    });
    match result {
        Ok(_) => Ok(polled.map(|entry| entry.revents != 0)),
        Err(error) if error.kind() == ErrorKind::Interrupted => Ok([false; 4]),
        Err(error) => Err(error),
    }
}

/// A pipe whose ends are both closed on exec: `(reader, writer)`.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    // SAFETY: `ends` has room for the two descriptors.
    check(unsafe { libc::pipe(ends.as_mut_ptr()) })?;
    // SAFETY: both descriptors were just created and belong to nobody else.
    let [reader, writer] = ends.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    for end in [&reader, &writer] {
        // SAFETY: the descriptor is open.
        check(unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok((reader, writer))
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: these calls only read and set the flags of an open descriptor.
    let flags = check(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
    check(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
    Ok(())
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// One JSON object; anything else is `None`. Unlike Python's parser this one refuses `NaN`,
/// `Infinity` and unpaired surrogates, which are not valid JSON text.
pub fn parse_object(line: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice(line) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// Parse the final stdout line as a JSON object of at most `limit` bytes.
pub fn last_json_line(output: &[u8], limit: usize) -> Option<Map<String, Value>> {
    let tail = output[output.len().saturating_sub(limit + 1)..].trim_ascii_end();
    let start = tail
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    let line = &tail[start..];
    // Without a line break in sight the start of the line may have been cut off.
    if line.len() > limit || (output.len() > limit && start == 0) {
        return None;
    }
    parse_object(line)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ENV: &str = "TEST_PROGRESS_FD";
    const LIMIT: usize = 2 * 1024 * 1024;

    struct Seen {
        result: Result<Finished, WorkerError>,
        events: Vec<Option<Vec<u8>>>,
        lines: Vec<Vec<u8>>,
        errors: Vec<Vec<u8>>,
    }

    impl Seen {
        fn finished(&self) -> &Finished {
            self.result.as_ref().expect("the worker ends by itself")
        }

        fn timed_out(&self) -> bool {
            matches!(self.result, Err(WorkerError::Timeout { .. }))
        }
    }

    fn run(script: &str, adjust: impl FnOnce(&mut Job<'_>)) -> Seen {
        let argv = ["/bin/bash", "-c", script].map(str::to_owned);
        let mut job = Job::new(&argv, Path::new("/"), ENV);
        job.timeout = Some(Duration::from_secs(10));
        adjust(&mut job);
        let (mut events, mut lines, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        let result = run_streamed(
            &job,
            Sinks {
                on_event: &mut |line| events.push(line.map(<[u8]>::to_vec)),
                on_line: Some(&mut |line| lines.push(line.to_vec())),
                on_stderr: Some(&mut |tail| errors.push(tail.to_vec())),
            },
        );
        Seen {
            result,
            events,
            lines,
            errors,
        }
    }

    #[test]
    fn events_are_delivered_and_only_the_end_of_the_output_is_kept() {
        let script = r#"
            printf 'not json\n{"kind":"plan"}\r\n' > /dev/fd/$TEST_PROGRESS_FD
            head -c 3000000 /dev/zero | tr '\0' x
            echo
            echo '{"execution":"complete"}'
        "#;
        let seen = run(script, |_| {});
        assert_eq!(
            seen.events,
            [
                Some(b"not json".to_vec()),
                Some(br#"{"kind":"plan"}"#.to_vec())
            ]
        );
        let finished = seen.finished();
        assert_eq!(finished.code, 0);
        assert_eq!(finished.stdout.len(), MAX_OUTPUT);
        assert_eq!(
            last_json_line(&finished.stdout, LIMIT).map(Value::Object),
            Some(json!({"execution": "complete"}))
        );
        // The line that was too long is not reported.
        assert_eq!(seen.lines, [br#"{"execution":"complete"}"#.to_vec()]);
    }

    #[test]
    fn an_event_that_is_too_long_is_reported_as_dropped() {
        let script = r#"
            { head -c 70000 /dev/zero | tr '\0' x; echo; echo '{}'; } > /dev/fd/$TEST_PROGRESS_FD
        "#;
        assert_eq!(run(script, |_| {}).events, [None, Some(b"{}".to_vec())]);
    }

    #[test]
    fn a_panicking_callback_cannot_abort_the_worker() {
        let script = "echo '{}' > /dev/fd/$TEST_PROGRESS_FD; echo done";
        let argv = ["/bin/bash", "-c", script].map(str::to_owned);
        let mut calls = 0;
        let result = run_streamed(
            &Job::new(&argv, Path::new("/"), ENV),
            Sinks {
                on_event: &mut |_| {
                    calls += 1;
                    panic!("expected in this test");
                },
                on_line: None,
                on_stderr: None,
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(
            result.unwrap(),
            Finished {
                code: 0,
                stdout: b"done\n".to_vec()
            }
        );
    }

    #[test]
    fn a_worker_that_runs_too_long_is_stopped() {
        let started = Instant::now();
        let seen = run("echo begun; exec sleep 20", |job| {
            job.timeout = Some(Duration::from_millis(500));
        });
        assert!(started.elapsed() < Duration::from_secs(5));
        match seen.result {
            Err(WorkerError::Timeout { stdout }) => assert_eq!(stdout, b"begun\n"),
            other => panic!("not a timeout: {other:?}"),
        }
    }

    #[test]
    fn unread_input_cannot_bypass_the_timeout() {
        static INPUT: [u8; 131_072] = [b'x'; 131_072];
        let seen = run("exec sleep 20", |job| {
            job.input = Some(&INPUT);
            job.timeout = Some(Duration::from_millis(200));
        });
        assert!(seen.timed_out());
    }

    #[test]
    fn input_is_delivered_and_then_closed() {
        static INPUT: [u8; 200_000] = [b'y'; 200_000];
        let seen = run("cat", |job| job.input = Some(&INPUT));
        assert_eq!(seen.finished().stdout, INPUT);
        let seen = run("cat; echo end", |job| job.input = Some(b""));
        assert_eq!(seen.finished().stdout, b"end\n");
        // A worker may end without reading its input.
        let seen = run("exec <&-; echo end", |job| job.input = Some(&INPUT));
        assert_eq!(seen.finished().stdout, b"end\n");
    }

    #[test]
    fn the_exit_code_tells_a_signal_from_an_exit() {
        assert_eq!(run("exit 3", |_| {}).finished().code, 3);
        assert_eq!(run("kill -9 $$", |_| {}).finished().code, -9);
    }

    #[test]
    fn the_environment_is_extended() {
        let env = [("TEST_EXTRA".to_owned(), "more".to_owned())];
        let argv = [
            "/bin/bash",
            "-c",
            "echo $TEST_EXTRA $PYTHONDONTWRITEBYTECODE; pwd",
        ]
        .map(str::to_owned);
        let job = Job {
            env: &env,
            ..Job::new(&argv, Path::new("/"), ENV)
        };
        let result = run_streamed(
            &job,
            Sinks {
                on_event: &mut |_| {},
                on_line: None,
                on_stderr: None,
            },
        );
        assert_eq!(result.unwrap().stdout, b"more 1\n/\n");
    }

    #[test]
    fn a_worker_that_cannot_start_is_an_io_error() {
        for (program, cwd) in [("/nonexistent/worker", "/"), ("/bin/bash", "/nonexistent")] {
            let argv = [program.to_owned()];
            let result = run_streamed(
                &Job::new(&argv, Path::new(cwd), ENV),
                Sinks {
                    on_event: &mut |_| {},
                    on_line: None,
                    on_stderr: None,
                },
            );
            match result {
                Err(WorkerError::Io(error)) => assert_eq!(error.kind(), ErrorKind::NotFound),
                other => panic!("it started: {other:?}"),
            }
        }
    }

    const THREE_LINES: &str = "for n in 0 1 2; do echo line $n; sleep 0.4; done";

    #[test]
    fn lines_arrive_while_running_and_restart_the_timeout() {
        let seen = run(THREE_LINES, |job| {
            job.timeout = Some(Duration::from_millis(900));
            job.restart_timeout_on_line = true;
        });
        assert_eq!(seen.finished().code, 0);
        assert_eq!(seen.lines, [b"line 0", b"line 1", b"line 2"]);
    }

    #[test]
    fn without_a_restart_the_timeout_bounds_the_whole_worker() {
        let seen = run(THREE_LINES, |job| {
            job.timeout = Some(Duration::from_millis(900));
        });
        assert!(seen.timed_out());
    }

    #[test]
    fn oversized_dropped_lines_do_not_restart_the_timeout() {
        // Each iteration prints a >2 MiB line every 0.25 s; with a 0.6 s timeout and
        // restart_timeout_on_line=true, dropped lines must not keep the worker alive.
        let script = r#"
            python3 -c '
import sys, time
big = "x" * (2 * 1024 * 1024 + 10) + "\n"
for _ in range(8):
    sys.stdout.write(big)
    sys.stdout.flush()
    time.sleep(0.25)
'
        "#;
        let seen = run(script, |job| {
            job.timeout = Some(Duration::from_millis(600));
            job.restart_timeout_on_line = true;
        });
        assert!(seen.timed_out());
        assert!(seen.lines.is_empty());
    }

    #[test]
    fn the_end_of_stderr_is_kept() {
        let script = r"
            head -c 40000 /dev/zero | tr '\0' x >&2
            echo 'Error: boom' >&2
            echo 1
        ";
        let seen = run(script, |_| {});
        assert_eq!(seen.finished().stdout, b"1\n");
        assert_eq!(seen.errors.len(), 1);
        assert_eq!(seen.errors[0].len(), MAX_STDERR);
        assert!(seen.errors[0].ends_with(b"xError: boom\n"));

        assert!(run("echo 1", |_| {}).errors.is_empty());
    }

    #[test]
    fn the_end_of_stderr_is_kept_after_a_timeout() {
        let seen = run("echo 'still working' >&2; exec sleep 20", |job| {
            job.timeout = Some(Duration::from_millis(1500));
        });
        assert!(seen.timed_out());
        assert_eq!(seen.errors, [b"still working\n"]);
    }

    #[test]
    fn a_helper_holding_stderr_open_does_not_delay_the_end() {
        // The helper gives up stdout and the progress pipe, but not stderr.
        let script = r#"
            eval "sleep 30 > /dev/null $TEST_PROGRESS_FD>&- &"
            echo 'left a helper' >&2
            echo $!
        "#;
        let started = Instant::now();
        let seen = run(script, |job| job.timeout = Some(Duration::from_secs(20)));
        let took = started.elapsed();
        let helper: libc::pid_t = String::from_utf8_lossy(&seen.finished().stdout)
            .trim()
            .parse()
            .unwrap();
        // SAFETY: this is the process the script just started.
        unsafe { libc::kill(helper, libc::SIGTERM) };
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert_eq!(seen.errors, [b"left a helper\n"]);
    }

    #[test]
    fn only_a_final_object_is_a_result() {
        let last = |output: &[u8]| last_json_line(output, LIMIT).map(Value::Object);
        assert_eq!(last(b"noise\n{\"a\": 1}\n"), Some(json!({"a": 1})));
        assert_eq!(last(b"{\"a\": 1}\r\n\n"), Some(json!({"a": 1})));
        assert_eq!(last(b"{\"a\": 1}\nnoise\n"), None);
        assert_eq!(last(b"[1]"), None);
        assert_eq!(last(b""), None);
        assert_eq!(last(b"\n"), None);
        // A line of exactly the limit is accepted, a longer one is not.
        assert!(last_json_line(b"noise\n{\"a\": 1}", 8).is_some());
        assert!(last_json_line(b"noise\n{\"a\": 1}", 7).is_none());
    }
}
