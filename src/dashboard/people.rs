//! Who has asked to see the board, and who has been seen: `board_people.json` (0600).
//!
//! Port of `autocontrol/dashboard/people.py`; both read and write the same file. A request's id is
//! random: the approval link names it, never the open_id. An entry that cannot be read is dropped
//! at the next save.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::url_token;
use crate::storage;

pub const NAME: &str = "board_people.json";
/// The owner hears about the same person at most once a day.
const NOTIFY_EVERY: f64 = 24.0 * 3600.0;
/// How long a refusal keeps things quiet.
const DENIED_QUIET: f64 = 7.0 * 24.0 * 3600.0;
const MAX_REQUESTS: usize = 200;
const MAX_BYTES: u64 = 256 * 1024;
/// A person's visits within this many seconds are noted once.
const SEEN_EVERY: f64 = 300.0;
pub(super) const NAMELESS: &str = "未命名";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pending,
    Approved,
    Denied,
}

/// Someone who was turned away. The field order is the key order in the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// The key of its entry in the file.
    #[serde(skip)]
    pub id: String,
    pub open_id: String,
    #[serde(default)]
    pub name: String,
    /// Times are epoch seconds.
    #[serde(default)]
    pub asked: f64,
    /// When the owner was last told.
    pub notified: Option<f64>,
    pub status: Status,
    pub decided: Option<f64>,
    #[serde(default)]
    pub last: f64,
}

/// Someone who may see the board.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Person {
    pub name: String,
    #[serde(default)]
    pub seen: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Data {
    /// By id.
    pub requests: BTreeMap<String, Request>,
    /// By open_id.
    pub people: BTreeMap<String, Person>,
}

impl Data {
    fn name(&self, open_id: &str) -> Option<&str> {
        let person = self.people.get(open_id).map(|person| &person.name);
        let asked = self
            .requests
            .values()
            .filter(|item| item.open_id == open_id)
            .map(|item| &item.name);
        person
            .into_iter()
            .chain(asked)
            .find(|name| !name.is_empty())
            .map(String::as_str)
    }

    /// Forget the oldest requests beyond the limit.
    fn trim(&mut self) {
        while self.requests.len() > MAX_REQUESTS {
            let oldest = self
                .requests
                .iter()
                .min_by(|(_, one), (_, other)| one.asked.total_cmp(&other.asked))
                .map(|(id, _)| id.clone());
            if let Some(id) = oldest {
                self.requests.remove(&id);
            }
        }
    }
}

fn items<T: DeserializeOwned>(data: &Value, key: &str) -> BTreeMap<String, T> {
    data[key]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, item)| Some((id.clone(), serde_json::from_value(item.clone()).ok()?)))
        .collect()
}

pub type Clock = Box<dyn Fn() -> f64 + Send + Sync>;

/// Safe to share between request threads.
pub struct People {
    path: PathBuf,
    clock: Clock,
    turn: Mutex<()>,
}

impl People {
    pub fn new(path: &Path, clock: Clock) -> Self {
        Self {
            path: path.to_owned(),
            clock,
            turn: Mutex::new(()),
        }
    }

    fn turn(&self) -> MutexGuard<'_, ()> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self) -> Data {
        let raw = fs::File::open(&self.path).ok().and_then(|file| {
            let mut buf = Vec::new();
            file.take(MAX_BYTES + 1).read_to_end(&mut buf).ok()?;
            (buf.len() as u64 <= MAX_BYTES).then_some(buf)
        });
        let data: Value = raw
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        let mut requests: BTreeMap<String, Request> = items(&data, "requests");
        for (id, item) in &mut requests {
            item.id.clone_from(id);
        }
        Data {
            requests,
            people: items(&data, "people"),
        }
    }

    fn write(&self, mut data: Data) -> io::Result<()> {
        data.trim();
        if let Some(folder) = self
            .path
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
        {
            storage::private_folder(folder)?;
        }
        storage::replace_json(&self.path, &data)
    }

    pub fn snapshot(&self) -> Data {
        let _turn = self.turn();
        self.read()
    }

    /// Record that someone was turned away: the request, and whether to tell the owner now.
    pub fn ask(&self, open_id: &str, name: &str) -> io::Result<(Request, bool)> {
        let now = (self.clock)();
        let _turn = self.turn();
        let mut data = self.read();
        let known = data.requests.values().find(|item| item.open_id == open_id);
        let mut item = match known {
            Some(item) => item.clone(),
            None => Request {
                id: url_token::<12>()?,
                open_id: open_id.to_owned(),
                name: String::new(),
                asked: now,
                notified: None,
                status: Status::Pending,
                decided: None,
                last: now,
            },
        };
        if !name.is_empty() {
            name.clone_into(&mut item.name);
        } else if item.name.is_empty() {
            NAMELESS.clone_into(&mut item.name);
        }
        item.last = now;
        let tell = if item.status == Status::Denied {
            item.decided.is_none_or(|when| now - when >= DENIED_QUIET)
        } else {
            // An approved person who was removed again later asks anew.
            item.status = Status::Pending;
            item.notified.is_none_or(|when| now - when >= NOTIFY_EVERY)
        };
        if tell {
            item.status = Status::Pending;
            item.notified = Some(now);
        }
        data.requests.insert(item.id.clone(), item.clone());
        self.write(data)?;
        Ok((item, tell))
    }

    pub fn get(&self, id: &str) -> Option<Request> {
        self.snapshot().requests.remove(id)
    }

    /// Mark a request approved or denied; `None` when it is not known.
    pub fn decide(&self, id: &str, approved: bool) -> io::Result<Option<Request>> {
        let _turn = self.turn();
        let mut data = self.read();
        let Some(item) = data.requests.get_mut(id) else {
            return Ok(None);
        };
        item.status = if approved {
            Status::Approved
        } else {
            Status::Denied
        };
        item.decided = Some((self.clock)());
        let decided = item.clone();
        self.write(data)?;
        Ok(Some(decided))
    }

    /// Remember a permitted person's name.
    pub fn seen(&self, open_id: &str, name: &str) -> io::Result<()> {
        let now = (self.clock)();
        let _turn = self.turn();
        let mut data = self.read();
        let known = data.people.get(open_id);
        if known.is_some_and(|person| person.name == name && now - person.seen < SEEN_EVERY) {
            return Ok(());
        }
        let person = Person {
            name: name.to_owned(),
            seen: now,
        };
        data.people.insert(open_id.to_owned(), person);
        self.write(data)
    }

    pub fn name(&self, open_id: &str) -> Option<String> {
        self.snapshot().name(open_id).map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const OTHER: &str = "ou_other_0001";
    const DAY: u32 = 86400;

    fn store() -> (TempDir, Arc<AtomicU32>, People) {
        let folder = tempfile::tempdir().unwrap();
        let time = Arc::new(AtomicU32::new(100));
        let clock = Arc::clone(&time);
        let people = People::new(
            &folder.path().join(NAME),
            Box::new(move || f64::from(clock.load(Ordering::Relaxed))),
        );
        (folder, time, people)
    }

    #[test]
    fn the_owner_hears_about_a_person_once_a_day() {
        let (folder, time, people) = store();
        let (item, tell) = people.ask(OTHER, "同事").unwrap();
        assert!(tell && item.status == Status::Pending && item.id.len() == 16);
        let mode = fs::metadata(folder.path().join(NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let (again, tell) = people.ask(OTHER, "").unwrap();
        assert!(!tell);
        assert_eq!((again.id, again.name.as_str()), (item.id, "同事"));
        time.fetch_add(DAY, Ordering::Relaxed);
        assert!(people.ask(OTHER, "同事").unwrap().1);
    }

    #[test]
    fn a_refusal_keeps_quiet_for_a_week() {
        let (_folder, time, people) = store();
        let (item, _) = people.ask(OTHER, "同事").unwrap();
        let denied = people.decide(&item.id, false).unwrap().unwrap();
        assert_eq!(denied.status, Status::Denied);
        time.fetch_add(2 * DAY, Ordering::Relaxed);
        let (item, tell) = people.ask(OTHER, "同事").unwrap();
        assert!(!tell && item.status == Status::Denied);
        time.fetch_add(5 * DAY, Ordering::Relaxed);
        let (item, tell) = people.ask(OTHER, "同事").unwrap();
        assert!(tell && item.status == Status::Pending);
        assert_eq!(people.decide("unknown", true).unwrap(), None);
    }

    #[test]
    fn someone_removed_after_an_approval_asks_anew() {
        let (_folder, _, people) = store();
        let (item, _) = people.ask(OTHER, "").unwrap();
        assert_eq!(item.name, NAMELESS);
        people.decide(&item.id, true).unwrap();
        assert_eq!(people.get(&item.id).unwrap().status, Status::Approved);
        let (item, tell) = people.ask(OTHER, "同事").unwrap();
        assert!(!tell && item.status == Status::Pending);
    }

    #[test]
    fn names_come_from_visits_before_requests() {
        let (_folder, time, people) = store();
        assert_eq!(people.name(OTHER), None);
        people.ask(OTHER, "申请名").unwrap();
        assert_eq!(people.name(OTHER).as_deref(), Some("申请名"));
        people.seen(OTHER, "登录名").unwrap();
        assert_eq!(people.name(OTHER).as_deref(), Some("登录名"));
        time.fetch_add(10, Ordering::Relaxed);
        people.seen(OTHER, "登录名").unwrap();
        assert_eq!(people.snapshot().people[OTHER].seen, 100.0);
        time.fetch_add(300, Ordering::Relaxed);
        people.seen(OTHER, "登录名").unwrap();
        assert_eq!(people.snapshot().people[OTHER].seen, 410.0);
    }

    #[test]
    fn old_requests_and_unreadable_entries_go() {
        let (folder, _, people) = store();
        let mut requests = json!({"broken": 1});
        for index in 0..MAX_REQUESTS {
            requests[format!("r{index}")] = json!({
                "open_id": format!("ou_{index}"), "name": "x", "asked": index, "notified": null,
                "status": "pending", "decided": null, "last": 1.0,
            });
        }
        let path = folder.path().join(NAME);
        fs::write(&path, json!({"requests": requests}).to_string()).unwrap();
        assert_eq!(people.snapshot().requests.len(), MAX_REQUESTS);
        people.ask(OTHER, "同事").unwrap();
        let kept = people.snapshot().requests;
        assert_eq!(kept.len(), MAX_REQUESTS);
        assert!(!kept.contains_key("r0") && kept.contains_key("r1"));
        fs::write(&path, "{").unwrap();
        assert_eq!(people.snapshot(), Data::default());
    }

    #[test]
    fn oversized_people_file_is_ignored() {
        let (folder, _, people) = store();
        let path = folder.path().join(NAME);
        let prefix = r#"{"requests":{},"people":{"ou_other_0001":{"name":"同事","seen":1.0}}"#;
        let pad = (MAX_BYTES as usize) - prefix.len() - 1;
        fs::write(&path, format!("{prefix}{}}}", " ".repeat(pad))).unwrap();
        assert_eq!(people.name(OTHER).as_deref(), Some("同事"));

        // One byte over the 256 KiB cap is rejected cleanly.
        fs::write(&path, format!("{prefix}{}}}", " ".repeat(pad + 1))).unwrap();
        assert_eq!(people.snapshot(), Data::default());
    }

    #[test]
    fn bare_relative_filename_can_be_written() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
                if let Some(name) = self.0.file_name().and_then(|n| n.to_str()) {
                    let _ = fs::remove_file(self.0.with_file_name(format!(".{name}.tmp")));
                }
            }
        }
        let unique = format!(".autocontrol-people-test-{}.json", std::process::id());
        let path = PathBuf::from(&unique);
        assert_eq!(path.parent(), Some(Path::new("")));
        let _cleanup = Cleanup(path.clone());
        let people = People::new(&path, Box::new(|| 100.0));
        let (item, tell) = people.ask(OTHER, "同事").unwrap();
        assert!(tell && item.status == Status::Pending);
        assert_eq!(people.name(OTHER).as_deref(), Some("同事"));
    }
}
