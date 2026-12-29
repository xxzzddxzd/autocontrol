//! A request to stop that a signal handler can make and that ends a wait at once.

use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};
use std::{mem, ptr};

/// Where the signal handler writes; -1 before [`Stop::on_signals`].
static REQUEST: AtomicI32 = AtomicI32::new(-1);

/// Once set it stays set: the byte written for a request is never read.
pub struct Stop {
    request: UnixStream,
    heard: UnixStream,
}

impl Stop {
    pub fn new() -> io::Result<Self> {
        let (request, heard) = UnixStream::pair()?;
        // Repeated requests must never block.
        request.set_nonblocking(true)?;
        Ok(Self { request, heard })
    }

    /// The process's own stop, set by SIGTERM and SIGINT.
    pub fn on_signals() -> io::Result<&'static Self> {
        static STOP: OnceLock<Stop> = OnceLock::new();
        let stop = match STOP.get() {
            Some(stop) => stop,
            None => {
                let new = Self::new()?;
                STOP.get_or_init(|| new)
            }
        };
        REQUEST.store(stop.request.as_raw_fd(), Ordering::Release);
        for signal in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: the action is fully initialised and its handler only makes
            // async-signal-safe calls.
            let failed = unsafe {
                let mut action: libc::sigaction = mem::zeroed();
                action.sa_sigaction = request_stop as extern "C" fn(libc::c_int) as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, ptr::null_mut()) != 0
            };
            if failed {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(stop)
    }

    pub fn set(&self) {
        // A full buffer means that the request was made long ago.
        let _ = (&self.request).write_all(&[1]);
    }

    pub fn is_set(&self) -> bool {
        self.wait(Duration::ZERO)
    }

    /// Wait for a request for at most `timeout`; whether there is one.
    pub fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let milliseconds = i32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
            let mut entry = libc::pollfd {
                fd: self.heard.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid entry, for a descriptor this value owns.
            if unsafe { libc::poll(&mut entry, 1, milliseconds) } > 0 {
                return true;
            }
            if left.is_zero() {
                return false;
            }
        }
    }
}

extern "C" fn request_stop(_: libc::c_int) {
    let request = REQUEST.load(Ordering::Acquire);
    // SAFETY: `write` may be called in a signal handler; the descriptor is never closed, and the
    // interrupted code finds its errno unchanged.
    unsafe {
        let errno = errno();
        let saved = *errno;
        libc::write(request, [1_u8].as_ptr().cast(), 1);
        *errno = saved;
    }
}

#[cfg(target_os = "macos")]
unsafe fn errno() -> *mut libc::c_int {
    unsafe { libc::__error() }
}

#[cfg(not(target_os = "macos"))]
unsafe fn errno() -> *mut libc::c_int {
    unsafe { libc::__errno_location() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_ends_a_wait_and_stays() {
        let stop = Stop::new().unwrap();
        assert!(!stop.is_set());
        assert!(!stop.wait(Duration::from_millis(5)));
        let began = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                stop.set();
            });
            assert!(stop.wait(Duration::from_secs(20)));
        });
        assert!(began.elapsed() < Duration::from_secs(10));
        assert!(stop.is_set());
        assert!(stop.is_set());
    }

    #[test]
    fn a_signal_is_a_request() {
        let stop = Stop::on_signals().unwrap();
        assert!(!stop.is_set());
        // SAFETY: the handler for this signal was just installed.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert!(stop.wait(Duration::from_secs(5)));
    }
}
