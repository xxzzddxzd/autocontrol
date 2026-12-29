//! Private result archive: one atomic, fixed-field JSON file per phase run.
//!
//! Port of `autocontrol/storage.py`. Files live in `<private>/results/<civil date>/`. They are
//! an audit trail for people, never an input to execution: the worker always re-reads the
//! server. The tail of a worker's stderr may be kept beside them in
//! `<private>/logs/<civil date>/` for a few days, for people only as well.
//!
//! Every step below the private directory works on open directories, so a path that is
//! swapped for a link meanwhile is never followed.

use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use jiff::civil::Date;
use jiff::{SignedDuration, ZonedDateTime};
use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};
use serde_json::{Map, Value};

/// How many civil days of stderr tails are kept, today included.
pub const LOG_DAYS: i64 = 7;

const FILE_MODE: libc::c_uint = 0o600;
const DIRECTORY_MODE: libc::mode_t = 0o700;
const MAX_LABEL: usize = 40;

/// Open a 0700 directory owned by us, without following a link.
pub fn open_private_directory(path: &Path) -> io::Result<File> {
    require_private(
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?,
    )
}

/// The same for an entry of an open directory, optionally creating it.
fn open_private_child(parent: &File, name: &CStr, create: bool) -> io::Result<File> {
    if create {
        // SAFETY: `name` is NUL-terminated and `parent` is open.
        let made =
            check(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), DIRECTORY_MODE) });
        if let Err(error) = made {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
    }
    require_private(open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)?)
}

fn require_private(directory: File) -> io::Result<File> {
    let info = directory.metadata()?;
    // SAFETY: `geteuid` has no preconditions.
    if info.uid() != unsafe { libc::geteuid() } || info.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "result directory must be private",
        ));
    }
    Ok(directory)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_at(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and `parent` is open.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags, FILE_MODE) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// A new 0600 file; fails when the name exists.
fn create_file(directory: &File, name: &CStr) -> io::Result<File> {
    open_at(
        directory,
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )
}

fn unlink_at(directory: &File, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `directory` is open.
    check(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), flags) })
}

/// The entries of an open directory. One that cannot be read further ends early.
fn entries(directory: &File) -> io::Result<Vec<CString>> {
    // `closedir` closes the descriptor it was given, so the stream gets its own.
    let fd = directory.try_clone()?.into_raw_fd();
    // SAFETY: `fd` is an open directory and is handed over to the stream.
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: no stream took `fd` over, so it is still ours to close.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
        return Err(error);
    }
    let mut found = Vec::new();
    // SAFETY: the stream is open until `closedir`, and each name is copied before the next
    // `readdir` may overwrite it.
    unsafe {
        libc::rewinddir(stream);
        loop {
            let entry = libc::readdir(stream);
            if entry.is_null() {
                break;
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr());
            if !matches!(name.to_bytes(), b"." | b"..") {
                found.push(name.to_owned());
            }
        }
        libc::closedir(stream);
    }
    Ok(found)
}

/// The layout of Python's `json.dump`: `, ` and `: ` between items, ASCII only.
struct PythonLayout;

impl Formatter for PythonLayout {
    fn begin_array_value<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        for character in fragment.chars() {
            if (' '..='~').contains(&character) {
                write!(writer, "{character}")?;
            } else {
                for unit in character.encode_utf16(&mut [0; 2]) {
                    write!(writer, "\\u{unit:04x}")?;
                }
            }
        }
        Ok(())
    }
}

/// `HHMMSS-microseconds`, the start of every file name.
fn stamp(started: &ZonedDateTime) -> String {
    let time = started.datetime();
    format!(
        "{:02}{:02}{:02}-{:06}",
        time.hour(),
        time.minute(),
        time.second(),
        time.subsec_nanosecond() / 1000
    )
}

fn random_token() -> io::Result<String> {
    let mut bytes = [0u8; 12];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// One line of JSON with its keys in order.
fn record_text(record: &Map<String, Value>) -> io::Result<Vec<u8>> {
    let mut text = Vec::new();
    record.serialize(&mut Serializer::with_formatter(&mut text, PythonLayout))?;
    text.push(b'\n');
    Ok(text)
}

fn write_durably(mut file: File, text: &[u8]) -> io::Result<()> {
    file.write_all(text)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.sync_all()
}

/// Write `record` under a unique name; the final name appears atomically.
fn save_record(
    directory: &File,
    started: &ZonedDateTime,
    command: &str,
    record: &Map<String, Value>,
) -> io::Result<String> {
    let text = record_text(record)?;
    let name = format!("{}-{command}-{}.json", stamp(started), random_token()?);
    let target = CString::new(name.as_str())?;
    let temporary = CString::new(format!(".{name}.tmp"))?;
    let file = create_file(directory, &temporary)?;
    let saved = write_durably(file, &text).and_then(|()| {
        let fd = directory.as_raw_fd();
        // SAFETY: both names are NUL-terminated and `directory` is open.
        check(unsafe { libc::linkat(fd, temporary.as_ptr(), fd, target.as_ptr(), 0) })
    });
    let removed = unlink_at(directory, &temporary, 0);
    saved?;
    removed?;
    Ok(name)
}

/// Save one record below `private/results/<civil date>`.
pub fn archive(
    private: &Path,
    started: &ZonedDateTime,
    command: &str,
    record: &Map<String, Value>,
) -> io::Result<PathBuf> {
    let day = started.date().to_string();
    let results = open_private_child(&open_private_directory(private)?, c"results", true)?;
    let directory = open_private_child(&results, &CString::new(day.as_str())?, true)?;
    let name = save_record(&directory, started, command, record)?;
    Ok(private.join("results").join(day).join(name))
}

/// A label that is safe inside a file name.
fn safe_label(label: &str) -> String {
    let safe: String = label
        .to_lowercase()
        .chars()
        .map(|character| match character {
            'a'..='z' | '0'..='9' | '_' | '-' => character,
            _ => '_',
        })
        .take(MAX_LABEL)
        .collect();
    if safe.is_empty() {
        "worker".to_owned()
    } else {
        safe
    }
}

/// Best effort: save a worker's stderr tail below `private/logs/<civil date>`.
///
/// The file (0600) is for people diagnosing a failure; it is never published or read by the
/// console. Log days older than [`LOG_DAYS`] are removed. Returns the path, or `None` when
/// there was nothing to keep or it was not written.
pub fn keep_stderr(
    private: &Path,
    started: &ZonedDateTime,
    label: &str,
    data: &[u8],
) -> Option<PathBuf> {
    if data.is_empty() {
        return None;
    }
    let day = started.date().to_string();
    let name = format!("{}-{}.stderr.log", stamp(started), safe_label(label));
    let write = || -> io::Result<()> {
        let logs = open_private_child(&open_private_directory(private)?, c"logs", true)?;
        prune_logs(&logs, started.date())?;
        let directory = open_private_child(&logs, &CString::new(day.as_str())?, true)?;
        create_file(&directory, &CString::new(name.as_str())?)?.write_all(data)
    };
    write().ok()?;
    Some(private.join("logs").join(day).join(name))
}

/// The day a log directory is named after; `None` for anything else.
fn log_day(name: &CStr) -> Option<Date> {
    let text = name.to_str().ok()?;
    text.parse::<Date>()
        .ok()
        .filter(|day| day.to_string() == text)
}

fn prune_logs(logs: &File, today: Date) -> io::Result<()> {
    let oldest = today.saturating_sub(SignedDuration::from_secs((LOG_DAYS - 1) * 24 * 60 * 60));
    for name in entries(logs)? {
        if log_day(&name).is_none_or(|day| day >= oldest) {
            continue;
        }
        let Ok(directory) = open_private_child(logs, &name, false) else {
            continue;
        };
        // What cannot be removed stays; the next run tries again.
        for entry in entries(&directory)? {
            let _ = unlink_at(&directory, &entry, 0);
        }
        let _ = unlink_at(logs, &name, libc::AT_REMOVEDIR);
    }
    Ok(())
}

/// Make a private folder, unless there is one of that name.
pub(crate) fn private_folder(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

/// Replace a private JSON file in one step.
pub(crate) fn replace_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let mut hidden = std::ffi::OsString::from(".");
    hidden.push(name);
    hidden.push(".tmp");
    let temporary = path.with_file_name(hidden);
    let mut text = serde_json::to_vec_pretty(value)?;
    text.push(b'\n');
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?
        .write_all(&text)?;
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::{DirBuilderExt, symlink};

    use jiff::civil::date;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::schedule::beijing;

    fn started() -> ZonedDateTime {
        date(2026, 11, 18)
            .at(8, 0, 1, 956_713_000)
            .to_zoned_datetime(beijing())
            .unwrap()
    }

    fn directory(path: PathBuf, mode: u32) -> PathBuf {
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        path
    }

    fn private_dir(root: &TempDir) -> PathBuf {
        directory(root.path().join("private"), 0o700)
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn listing(path: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn record() -> Map<String, Value> {
        let value = json!({
            "title": "事件簿 😀\u{7f}\n",
            "b": [1, null, true],
            "a": {"x": 1.5, "empty": [], "none": {}},
        });
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_record_is_archived_privately_in_pythons_layout() {
        let root = TempDir::new().unwrap();
        let private = private_dir(&root);
        let path = archive(&private, &started(), "auto", &record()).unwrap();
        let day = private.join("results").join("2026-11-18");
        assert_eq!(path.parent(), Some(day.as_path()));

        let name = path.file_name().unwrap().to_str().unwrap();
        let token = name
            .strip_prefix("080001-956713-auto-")
            .and_then(|rest| rest.strip_suffix(".json"))
            .unwrap();
        assert_eq!(token.len(), 24);
        assert!(token.chars().all(|digit| digit.is_ascii_hexdigit()));

        let expected = r#"{"a": {"empty": [], "none": {}, "x": 1.5}, "b": [1, null, true], "title": "\u4e8b\u4ef6\u7c3f \ud83d\ude00\u007f\n"}"#;
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{expected}\n"));
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&day), 0o700);
        assert_eq!(mode(&private.join("results")), 0o700);
        assert_eq!(listing(&day), [name]); // no temporary file is left

        archive(&private, &started(), "auto", &record()).unwrap();
        assert_eq!(listing(&day).len(), 2); // the same moment gets another name
    }

    #[test]
    fn a_shared_or_linked_directory_is_refused() {
        let root = TempDir::new().unwrap();
        let shared = directory(root.path().join("shared"), 0o755);
        let error = archive(&shared, &started(), "auto", &record()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(listing(&shared).is_empty());

        let private = private_dir(&root);
        let elsewhere = directory(root.path().join("elsewhere"), 0o700);
        symlink(&elsewhere, private.join("results")).unwrap();
        assert!(archive(&private, &started(), "auto", &record()).is_err());
        assert!(listing(&elsewhere).is_empty());
    }

    #[test]
    fn a_stderr_tail_is_kept_privately_by_civil_day() {
        let root = TempDir::new().unwrap();
        let private = private_dir(&root);
        let path = keep_stderr(&private, &started(), "auto", b"Error: boom\n").unwrap();
        let day = private.join("logs").join("2026-11-18");
        assert_eq!(path, day.join("080001-956713-auto.stderr.log"));
        assert_eq!(fs::read(&path).unwrap(), b"Error: boom\n");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&day), 0o700);
        assert_eq!(mode(&private.join("logs")), 0o700);
    }

    #[test]
    fn nothing_is_written_for_an_empty_tail_or_a_shared_directory() {
        let root = TempDir::new().unwrap();
        let private = private_dir(&root);
        assert_eq!(keep_stderr(&private, &started(), "auto", b""), None);
        assert!(listing(&private).is_empty());
        let shared = directory(root.path().join("shared"), 0o755);
        assert_eq!(keep_stderr(&shared, &started(), "auto", b"x"), None);
        assert!(listing(&shared).is_empty());
    }

    #[test]
    fn a_label_cannot_leave_the_day_directory() {
        let root = TempDir::new().unwrap();
        let private = private_dir(&root);
        let path = keep_stderr(&private, &started(), "../../etc", b"x").unwrap();
        assert_eq!(
            path,
            private
                .join("logs")
                .join("2026-11-18")
                .join("080001-956713-______etc.stderr.log")
        );
        assert_eq!(safe_label(""), "worker");
        assert_eq!(safe_label("Auto-2"), "auto-2");
        assert_eq!(safe_label(&"x".repeat(60)).len(), MAX_LABEL);
    }

    #[test]
    fn only_the_last_seven_days_are_kept() {
        let root = TempDir::new().unwrap();
        let private = private_dir(&root);
        for days in [8, 7, 6] {
            let earlier = started()
                .checked_sub(SignedDuration::from_secs(days * 24 * 60 * 60))
                .unwrap();
            keep_stderr(&private, &earlier, "auto", b"x").unwrap();
        }
        let logs = private.join("logs");
        directory(logs.join("notes"), 0o700);
        keep_stderr(&private, &started(), "auto", b"x").unwrap();
        assert_eq!(listing(&logs), ["2026-11-12", "2026-11-18", "notes"]);
    }
}
