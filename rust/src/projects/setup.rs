//! What every project has: its checklist, its schedule and its files.

use std::env;
use std::fs;
use std::path::{self, Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jiff::ZonedDateTime;
use jiff::civil::Date;
use serde_json::{Map, Value};

use crate::board::card::CardRenderer;
use crate::board::catalog::Catalog;
use crate::board::projection::Projection;
use crate::lark::publisher::Render;
use crate::lark::store::{BoardStore, Sanitizer};
use crate::schedule::Schedule;

const MAX_SETTINGS: usize = 64 * 1024;

/// What the command line or the registry sets instead of the project's own defaults.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub workdir: Option<PathBuf>,
    pub private: Option<PathBuf>,
    /// Without one, workers run with the `python3` found on the path (the Python console used
    /// its own interpreter).
    pub python: Option<String>,
}

impl Options {
    pub(super) fn workdir_or(&self, default: PathBuf) -> PathBuf {
        chosen(self.workdir.as_deref(), default)
    }

    pub(super) fn private_or(&self, default: PathBuf) -> PathBuf {
        chosen(self.private.as_deref(), default)
    }

    pub(super) fn python(&self) -> String {
        self.python
            .clone()
            .filter(|python| !python.is_empty())
            .unwrap_or_else(|| "python3".to_owned())
    }
}

fn chosen(given: Option<&Path>, default: PathBuf) -> PathBuf {
    given
        .filter(|path| !path.as_os_str().is_empty())
        .map_or(default, expand_home)
}

/// The catalog and the schedule are shared with the card publisher's thread.
pub struct Setup {
    pub name: String,
    pub catalog: Arc<Catalog>,
    pub schedule: Arc<Schedule>,
    /// One full round, in execution order.
    pub phases: Vec<String>,
    /// Phases that may be run on their own.
    pub commands: Vec<String>,
    /// The read-only discovery phase.
    pub status_phase: String,
    pub workdir: PathBuf,
    pub private: PathBuf,
    pub python: String,
    /// Keeps the ids of this project's cards apart from those of others.
    pub uuid_namespace: String,
    pub phase_timeout: Option<Duration>,
    pub observe_timeout: Duration,
    pub manifest_path: Option<PathBuf>,
}

impl Setup {
    pub fn coordinator_lock(&self) -> PathBuf {
        self.private.join("coordinator.lock")
    }

    pub fn round_lock(&self) -> PathBuf {
        self.private.join("round.lock")
    }

    pub fn board_db(&self) -> PathBuf {
        self.private.join("daily_board.sqlite3")
    }

    pub fn metrics_db(&self) -> PathBuf {
        self.private.join("metrics.sqlite3")
    }

    pub fn renderer(&self) -> CardRenderer<'_> {
        CardRenderer::new(&self.catalog, &self.schedule)
    }

    /// Draws the cards of the publisher's thread.
    pub fn card_drawer(&self) -> Render {
        let (catalog, schedule) = (Arc::clone(&self.catalog), Arc::clone(&self.schedule));
        Box::new(move |snapshot, spinner| {
            CardRenderer::new(&catalog, &schedule)
                .render(snapshot, spinner)
                .ok()
        })
    }

    pub fn sanitizer(&self) -> Sanitizer {
        Sanitizer::for_catalog(&self.catalog)
    }

    /// The card last saved for a day.
    pub fn previous_display(&self, day: &str) -> Option<Value> {
        let saved = BoardStore::latest_snapshot(&self.board_db(), &self.catalog.project, day)?;
        self.sanitizer().clean(&saved).ok()
    }

    /// The day's board; with `restore` it goes on from the card saved for the day.
    pub fn new_projection(&self, now: &ZonedDateTime, restore: bool) -> Projection<'_> {
        let day = self.schedule.service_day(now);
        let previous = restore.then(|| self.previous_display(&day)).flatten();
        // On a new day, failure streaks go on from the last card of the day before.
        let earlier = if restore && previous.is_none() {
            day_before(&day).and_then(|day| self.previous_display(&day))
        } else {
            None
        };
        Projection::new(
            &self.catalog,
            &self.schedule,
            now,
            previous.as_ref(),
            earlier.as_ref(),
        )
    }

    /// The operator's settings, `<private>/autocontrol.json`; empty when the file is missing,
    /// too large or not a JSON object.
    pub fn settings(&self) -> Map<String, Value> {
        fs::read(self.private.join("autocontrol.json"))
            .ok()
            .filter(|raw| raw.len() <= MAX_SETTINGS)
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }
}

fn day_before(day: &str) -> Option<String> {
    let day = day.parse::<Date>().ok()?.yesterday().ok()?;
    Some(day.to_string())
}

pub(crate) fn home() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// The path with a leading `~` replaced (`~user` is not known).
pub(crate) fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), home()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// The absolute path with its links followed; the end of it need not exist.
pub(crate) fn resolve(path: &Path) -> PathBuf {
    let path = path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut real = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            real.pop();
            continue;
        }
        real.push(part);
        if let Ok(target) = real.canonicalize() {
            real = target;
        }
    }
    real
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_leading_tilde_is_the_home_directory() {
        let home = home().unwrap();
        assert_eq!(expand_home(Path::new("~/a/b")), home.join("a/b"));
        assert_eq!(expand_home(Path::new("~")), home);
        for path in ["/a/~", "a/b", "~other/a"] {
            assert_eq!(expand_home(Path::new(path)), Path::new(path));
        }
    }

    #[test]
    fn a_path_is_resolved_as_far_as_it_exists() {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().canonicalize().unwrap();
        fs::create_dir_all(base.join("real/inner")).unwrap();
        symlink(base.join("real/inner"), base.join("link")).unwrap();
        assert_eq!(
            resolve(&base.join("link/../missing/./x")),
            base.join("real/missing/x")
        );
    }

    #[test]
    fn the_day_before_crosses_months() {
        assert_eq!(day_before("2026-03-01").as_deref(), Some("2026-02-28"));
        assert_eq!(day_before("soon"), None);
    }
}
