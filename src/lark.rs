//! Feishu (Lark) cards. Port of `autocontrol/lark/`, one module at a time.

pub mod assets;
pub mod client;
pub mod publisher;
pub mod store;
pub mod switch;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Open a file for reading, refusing a link in its place.
fn open_private(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Replace a private JSON file in one step, so readers never see half of it.
fn replace_private(path: &Path, value: &Value) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    let written = file
        .write_all(format!("{value}\n").as_bytes())
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// The SHA-256 in hex.
pub(crate) fn digest(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The first 16 hex digits of the SHA-256.
fn short_digest(data: &[u8]) -> String {
    let mut digest = digest(data);
    digest.truncate(16);
    digest
}
