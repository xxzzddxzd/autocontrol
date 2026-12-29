//! Advisory `flock` locks.
//!
//! The console's own locks live in its private directory and are checked
//! strictly. Another program's account lock is only probed (`is_free`): the
//! console never creates, changes or holds it, so the probe needs no login and
//! cannot change game state.

use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

#[derive(Debug)]
pub enum LockError {
    /// Another process currently holds the lock (its file name).
    AlreadyRunning(String),
    /// The directory or the lock file fails the safety checks.
    Invalid(&'static str),
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning(name) => f.write_str(name),
            Self::Invalid(message) => f.write_str(message),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for LockError {}

impl From<io::Error> for LockError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A held lock; dropping it releases the lock.
#[derive(Debug)]
pub struct Lock {
    file: File,
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: the descriptor stays open for the whole call.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Take the exclusive lock without blocking; false when someone else holds it.
fn try_flock(file: &File) -> io::Result<bool> {
    match flock(file, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    }
}

impl Drop for Lock {
    /// Closing the file is not enough: a process that another thread is just starting has a copy
    /// of the descriptor until it runs its program, and would keep the lock that long.
    fn drop(&mut self) {
        let _ = flock(&self.file, libc::LOCK_UN);
    }
}

pub fn check_private_dir(path: &Path) -> Result<(), LockError> {
    let info = fs::symlink_metadata(path)?;
    if !info.is_dir() || info.uid() != effective_uid() || info.mode() & 0o7777 != 0o700 {
        return Err(LockError::Invalid(
            "runtime directory must be private (0700)",
        ));
    }
    Ok(())
}

/// Take the lock without blocking; it is held until the result is dropped.
pub fn acquire(path: &Path) -> Result<Lock, LockError> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(LockError::Invalid("invalid runtime lock"));
    };
    // The parent of a bare file name is empty and means the current directory.
    check_private_dir(if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    })?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file()
        || info.uid() != effective_uid()
        || info.nlink() != 1
        || info.mode() & 0o7777 != 0o600
    {
        return Err(LockError::Invalid("invalid runtime lock"));
    }
    if !try_flock(&file)? {
        return Err(LockError::AlreadyRunning(
            name.to_string_lossy().into_owned(),
        ));
    }
    Ok(Lock { file })
}

/// Take the lock, waiting for whoever holds it; it is held until the result is dropped.
///
/// Unlike [`acquire`], this does not check the directory, and it makes the file private instead
/// of refusing one with other permission bits.
pub fn wait(path: &Path) -> Result<Lock, LockError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != effective_uid() || info.nlink() != 1 {
        return Err(LockError::Invalid("invalid lock file"));
    }
    file.set_permissions(Permissions::from_mode(0o600))?;
    flock(&file, libc::LOCK_EX)?;
    Ok(Lock { file })
}

/// Probe a lock another program may hold, without creating or changing it.
///
/// Only whether someone holds the flock matters: the file belongs to that
/// program, so its permission bits are its own business. A missing file or
/// directory means free; anything but a regular file is an error.
pub fn is_free(path: &Path) -> Result<bool, LockError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(LockError::Invalid("account lock is not a regular file"));
    }
    Ok(try_flock(&file)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn a_copy_of_the_descriptor_does_not_keep_the_lock() {
        let folder = tempfile::tempdir().unwrap();
        set_mode(folder.path(), 0o700);
        let path = folder.path().join("round.lock");
        let lock = acquire(&path).unwrap();
        let copy = lock.file.try_clone().unwrap();
        assert!(!is_free(&path).unwrap());
        drop(lock);
        assert!(is_free(&path).unwrap());
        drop(copy);
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn private_dir() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        set_mode(root.path(), 0o700);
        root
    }

    #[test]
    fn a_lock_is_exclusive_until_dropped() {
        let root = private_dir();
        let path = root.path().join("console.lock");
        let lock = acquire(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        match acquire(&path) {
            Err(LockError::AlreadyRunning(name)) => assert_eq!(name, "console.lock"),
            other => panic!("unexpected result: {other:?}"),
        }
        drop(lock);
        acquire(&path).unwrap();
    }

    #[test]
    fn the_directory_must_be_private() {
        let root = private_dir();
        let path = root.path().join("console.lock");
        set_mode(root.path(), 0o755);
        assert!(matches!(acquire(&path), Err(LockError::Invalid(_))));
        assert!(!path.exists());
    }

    #[test]
    fn unsafe_lock_files_are_rejected() {
        let root = private_dir();

        let readable = root.path().join("readable.lock");
        fs::write(&readable, "").unwrap();
        set_mode(&readable, 0o644);
        assert!(matches!(acquire(&readable), Err(LockError::Invalid(_))));

        let linked = root.path().join("linked.lock");
        drop(acquire(&linked).unwrap());
        fs::hard_link(&linked, root.path().join("second-name")).unwrap();
        assert!(matches!(acquire(&linked), Err(LockError::Invalid(_))));

        let target = root.path().join("target");
        let link = root.path().join("symlink.lock");
        symlink(&target, &link).unwrap();
        assert!(matches!(acquire(&link), Err(LockError::Io(_))));
        assert!(!target.exists());
    }

    #[test]
    fn waiting_takes_the_lock_once_its_holder_is_done() {
        let root = private_dir();
        // Neither the directory's nor the file's permission bits are a reason to refuse.
        set_mode(root.path(), 0o755);
        let path = root.path().join("delivery.lock");
        fs::write(&path, "").unwrap();
        set_mode(&path, 0o644);
        let held = wait(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);

        let (sender, receiver) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let _lock = wait(&path).unwrap();
            sender.send(()).unwrap();
        });
        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
        drop(held);
        receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn waiting_rejects_links() {
        let root = private_dir();
        let linked = root.path().join("linked.lock");
        fs::write(&linked, "").unwrap();
        fs::hard_link(&linked, root.path().join("second-name")).unwrap();
        assert!(matches!(wait(&linked), Err(LockError::Invalid(_))));

        let target = root.path().join("target");
        let link = root.path().join("symlink.lock");
        symlink(&target, &link).unwrap();
        assert!(matches!(wait(&link), Err(LockError::Io(_))));
        assert!(!target.exists());
    }

    #[test]
    fn probing_reports_the_holder_without_touching_the_file() {
        let root = private_dir();
        let path = root.path().join("account.lock");
        assert!(is_free(&path).unwrap());
        assert!(!path.exists());
        assert!(is_free(&root.path().join("missing/account.lock")).unwrap());

        let lock = acquire(&path).unwrap();
        assert!(!is_free(&path).unwrap());
        drop(lock);

        // Another program's permission bits do not matter.
        set_mode(&path, 0o644);
        assert!(is_free(&path).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o644);
        // The probe itself does not keep the lock.
        assert!(is_free(&path).unwrap());
    }

    #[test]
    fn probing_rejects_anything_but_a_regular_file() {
        let root = private_dir();
        assert!(matches!(is_free(root.path()), Err(LockError::Invalid(_))));

        // Opening a FIFO without a writer must not block.
        let fifo = root.path().join("fifo");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(matches!(is_free(&fifo), Err(LockError::Invalid(_))));
    }
}
