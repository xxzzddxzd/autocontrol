//! The console's project list: which projects the one console process runs.
//!
//! Port of `autocontrol/registry.py`; both read and write the same `projects.json`.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::projects::manifest::ManifestProject;
use crate::projects::{Options, Project, Setup, expand_home, home, resolve};

const VERSION: u32 = 1;

#[derive(Debug)]
pub enum RegistryError {
    /// The project list is unreadable or an entry is invalid.
    Invalid(String),
    /// The list could not be written.
    Io(io::Error),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RegistryError {}

impl From<io::Error> for RegistryError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Result<T> = std::result::Result<T, RegistryError>;

fn invalid(message: impl Into<String>) -> RegistryError {
    RegistryError::Invalid(message.into())
}

/// One registered project. The field order is the key order in the file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    pub private: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub python: Option<String>,
    pub enabled: bool,
}

impl Entry {
    pub fn parse(item: &Value) -> Result<Self> {
        let item = item
            .as_object()
            .ok_or_else(|| invalid("invalid project entry"))?;
        // An explicit null counts as absent, except for `enabled`.
        let given = |key: &str| item.get(key).filter(|value| !value.is_null());
        let name = given("name")
            .and_then(Value::as_str)
            .filter(|name| valid_name(name))
            .ok_or_else(|| invalid("invalid project name"))?;
        if given("manifest").is_some() == given("project").is_some() {
            return Err(invalid(format!(
                "{name}: give exactly one of manifest / project"
            )));
        }
        let project = match given("project") {
            None => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Err(invalid(format!("{name}: invalid project"))),
        };
        let absolute = |key: &str| -> Result<Option<String>> {
            match given(key) {
                None => Ok(None),
                Some(Value::String(text)) if text.starts_with('/') => Ok(Some(text.clone())),
                Some(_) => Err(invalid(format!("{name}: {key} must be an absolute path"))),
            }
        };
        let manifest = absolute("manifest")?;
        let workdir = absolute("workdir")?;
        let private = absolute("private")?;
        let python = absolute("python")?;
        let private = private.ok_or_else(|| invalid(format!("{name}: private is required")))?;
        let enabled = match item.get("enabled") {
            None => true,
            Some(Value::Bool(enabled)) => *enabled,
            Some(_) => return Err(invalid(format!("{name}: enabled must be true or false"))),
        };
        Ok(Self {
            name: name.to_owned(),
            project,
            manifest,
            workdir,
            private,
            python,
            enabled,
        })
    }

    /// The project this entry names, loaded as the command line would; the error says why not.
    pub fn open(&self) -> std::result::Result<Box<dyn Project>, String> {
        let options = Options {
            workdir: self.workdir.as_deref().map(PathBuf::from),
            private: Some(PathBuf::from(&self.private)),
            python: self.python.clone(),
        };
        let Some(manifest) = &self.manifest else {
            let name = self.project.as_deref().unwrap_or_default();
            return crate::projects::load(name, &options);
        };
        match ManifestProject::open(Path::new(manifest), &options) {
            Ok(project) => Ok(Box::new(project)),
            Err(error) => Err(format!("ManifestError: {error}")),
        }
    }

    /// Apply the file's rules to an entry built in code.
    fn checked(&self) -> Result<Self> {
        Self::parse(&serde_json::to_value(self).expect("an entry is plain JSON"))
    }
}

/// `[a-z][a-z0-9_-]{0,31}`
pub(crate) fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= 32
        && bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// The entry that runs a project as the command line loaded it.
pub fn entry_for(setup: &Setup, python: Option<&str>, enabled: bool) -> Result<Entry> {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let manifest = setup
        .manifest_path
        .as_deref()
        .map(|path| text(&resolve(path)));
    Entry {
        name: setup.name.clone(),
        project: manifest.is_none().then(|| setup.name.clone()),
        manifest,
        workdir: Some(text(&resolve(&setup.workdir))),
        private: text(&resolve(&setup.private)),
        python: python
            .filter(|python| !python.is_empty())
            .map(|python| text(&expand_home(Path::new(python)))),
        enabled,
    }
    .checked()
}

pub fn default_path() -> Result<PathBuf> {
    let home = home().ok_or_else(|| invalid("HOME is not set"))?;
    Ok(home.join(".config/autocontrol/console/projects.json"))
}

/// Registered projects in order; a missing file is an empty list.
pub fn load(path: &Path) -> Result<Vec<Entry>> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(invalid(format!("unreadable registry: {}", error.kind()))),
    };
    let data: Value =
        serde_json::from_slice(&raw).map_err(|_| invalid("unreadable registry: invalid JSON"))?;
    if data.get("version").and_then(Value::as_f64) != Some(f64::from(VERSION)) {
        return Err(invalid("unsupported registry version"));
    }
    let projects = data
        .get("projects")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("invalid registry"))?;
    let mut entries = Vec::with_capacity(projects.len());
    let mut seen = HashSet::new();
    for item in projects {
        let entry = Entry::parse(item)?;
        if !seen.insert(entry.name.clone()) {
            return Err(invalid(format!("duplicate project {}", entry.name)));
        }
        entries.push(entry);
    }
    Ok(entries)
}

#[derive(Serialize)]
struct Document<'a> {
    version: u32,
    projects: &'a [Entry],
}

/// Replace the list atomically (0600, in a 0700 directory).
pub fn save(path: &Path, entries: &[Entry]) -> Result<()> {
    let clean = entries
        .iter()
        .map(Entry::checked)
        .collect::<Result<Vec<_>>>()?;
    let mut seen = HashSet::new();
    if !clean.iter().all(|entry| seen.insert(entry.name.as_str())) {
        return Err(invalid("duplicate project names"));
    }
    let (Some(directory), Some(file_name)) = (path.parent(), path.file_name()) else {
        return Err(invalid("invalid registry path"));
    };
    if let Some(above) = directory.parent() {
        fs::create_dir_all(above)?;
    }
    match DirBuilder::new().mode(0o700).create(directory) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && directory.is_dir() => {}
        result => result?,
    }
    fs::set_permissions(directory, Permissions::from_mode(0o700))?;

    let mut text = serde_json::to_string_pretty(&Document {
        version: VERSION,
        projects: &clean,
    })
    .expect("the registry is plain JSON");
    text.push('\n');
    let temporary = path.with_file_name(format!(".{}.tmp", file_name.to_string_lossy()));
    let mut output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    output.write_all(text.as_bytes())?;
    drop(output);
    fs::rename(&temporary, path)?;
    Ok(())
}

/// Add the project, or replace the entry of the same name in place.
pub fn upsert(path: &Path, entry: &Entry) -> Result<Vec<Entry>> {
    let mut entries = load(path)?;
    let entry = entry.checked()?;
    match entries
        .iter_mut()
        .find(|current| current.name == entry.name)
    {
        Some(current) => *current = entry,
        None => entries.push(entry),
    }
    save(path, &entries)?;
    Ok(entries)
}

/// Drop the project; false when it was not registered.
pub fn remove(path: &Path, name: &str) -> Result<bool> {
    let mut entries = load(path)?;
    let before = entries.len();
    entries.retain(|entry| entry.name != name);
    if entries.len() == before {
        return Ok(false);
    }
    save(path, &entries)?;
    Ok(true)
}

/// The built-in project whose old entry point is kept working.
const LEGACY_PROJECT: &str = "yslzm";

/// Old `run_scheduled.py <phase> [--full-checklist]` callers run a round of this program. It is a
/// Python script because they start it with an interpreter, which also runs the workers.
fn legacy_wrapper(program: &Path, entry: &Entry) -> String {
    let program = program.to_string_lossy();
    let mut arguments = vec![program.as_ref(), "once", "--project", entry.name.as_str()];
    if let Some(workdir) = &entry.workdir {
        arguments.extend(["--workdir", workdir.as_str()]);
    }
    arguments.extend(["--private", entry.private.as_str()]);
    // A JSON list of texts is a Python list as well.
    let arguments = serde_json::to_string(&arguments).expect("texts are plain JSON");
    format!(
        "#!/usr/bin/env python3\n\
         import os, sys\n\
         old = sys.argv[1:]\n\
         command = old[0] if old and not old[0].startswith(\"-\") else \"auto\"\n\
         arguments = {arguments} + [\"--python\", sys.executable]\n\
         if \"--full-checklist\" not in old: arguments += [\"--phase\", command]\n\
         os.execv(arguments[0], arguments)\n"
    )
}

/// Write `<private>/run_scheduled.py` for the project that had one.
pub fn write_legacy_wrapper(program: &Path, entry: &Entry) -> io::Result<()> {
    if entry.project.as_deref() != Some(LEGACY_PROJECT) {
        return Ok(());
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(Path::new(&entry.private).join("run_scheduled.py"))?;
    output.set_permissions(Permissions::from_mode(0o600))?;
    output.write_all(legacy_wrapper(program, entry).as_bytes())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use serde_json::json;

    fn entry(name: &str) -> Entry {
        Entry::parse(&json!({
            "name": name,
            "manifest": "/work/演示/autocontrol.json",
            "private": "/private/demo",
        }))
        .unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn missing_file_is_an_empty_list() {
        let root = tempfile::tempdir().unwrap();
        assert!(load(&root.path().join("projects.json")).unwrap().is_empty());
    }

    #[test]
    fn file_layout_matches_python() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config/console/projects.json");
        save(&path, &[entry("demo")]).unwrap();
        let expected = r#"{
  "version": 1,
  "projects": [
    {
      "name": "demo",
      "manifest": "/work/演示/autocontrol.json",
      "private": "/private/demo",
      "enabled": true
    }
  ]
}
"#;
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(load(&path).unwrap(), [entry("demo")]);
    }

    #[test]
    fn invalid_entries_are_rejected() {
        let cases = [
            (json!([]), "invalid project entry"),
            (json!({"name": "Demo"}), "invalid project name"),
            (json!({"name": "a".repeat(33)}), "invalid project name"),
            (
                json!({"name": "demo", "private": "/p"}),
                "demo: give exactly one of manifest / project",
            ),
            (
                json!({"name": "demo", "project": "demo", "manifest": "/m", "private": "/p"}),
                "demo: give exactly one of manifest / project",
            ),
            (
                json!({"name": "demo", "project": 1, "private": "/p"}),
                "demo: invalid project",
            ),
            (
                json!({"name": "demo", "manifest": "m.json", "private": "/p"}),
                "demo: manifest must be an absolute path",
            ),
            (
                json!({"name": "demo", "manifest": "/m"}),
                "demo: private is required",
            ),
            (
                json!({"name": "demo", "manifest": "/m", "private": "/p", "enabled": null}),
                "demo: enabled must be true or false",
            ),
        ];
        for (item, message) in cases {
            assert_eq!(Entry::parse(&item).unwrap_err().to_string(), message);
        }
    }

    #[test]
    fn invalid_files_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("projects.json");
        let item = json!({"name": "demo", "project": "demo", "private": "/p"});
        let cases = [
            ("{".to_owned(), "unreadable registry: invalid JSON"),
            (
                json!({"version": 2, "projects": []}).to_string(),
                "unsupported registry version",
            ),
            (json!({"version": 1}).to_string(), "invalid registry"),
            (
                json!({"version": 1, "projects": [item, item]}).to_string(),
                "duplicate project demo",
            ),
        ];
        for (text, message) in cases {
            fs::write(&path, text).unwrap();
            assert_eq!(load(&path).unwrap_err().to_string(), message);
        }
    }

    #[test]
    fn upsert_keeps_the_order_and_remove_reports_a_miss() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("console/projects.json");
        upsert(&path, &entry("one")).unwrap();
        upsert(&path, &entry("two")).unwrap();
        let mut changed = entry("one");
        changed.enabled = false;
        upsert(&path, &changed).unwrap();
        assert_eq!(load(&path).unwrap(), [changed, entry("two")]);
        assert!(remove(&path, "one").unwrap());
        assert!(!remove(&path, "one").unwrap());
        assert_eq!(load(&path).unwrap(), [entry("two")]);
    }

    #[test]
    fn an_entry_names_the_project_as_it_was_loaded() {
        let root = tempfile::tempdir().unwrap();
        let options = Options {
            workdir: Some(root.path().join("a/../work")),
            private: Some(root.path().join("private")),
            python: None,
        };
        let project = crate::projects::load("yslzm", &options).unwrap();
        let entry = entry_for(project.setup(), Some("~/bin/python"), false).unwrap();
        let real = root.path().canonicalize().unwrap();
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        let expected = Entry {
            name: "yslzm".to_owned(),
            project: Some("yslzm".to_owned()),
            manifest: None,
            workdir: Some(text(real.join("work"))),
            private: text(real.join("private")),
            python: Some(text(home().unwrap().join("bin/python"))),
            enabled: false,
        };
        assert_eq!(entry, expected);
        assert_eq!(
            entry_for(project.setup(), Some(""), true).unwrap().python,
            None
        );
        let relative = entry_for(project.setup(), Some("python3"), true);
        assert_eq!(
            relative.unwrap_err().to_string(),
            "yslzm: python must be an absolute path"
        );
    }

    #[test]
    fn old_callers_run_a_round_of_this_program() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("it's \"私有\"");
        fs::create_dir(&private).unwrap();
        let folder = private.to_str().unwrap();
        let entry = |project: &str| {
            Entry::parse(&json!({
                "name": project, "project": project, "workdir": "/work", "private": folder,
            }))
            .unwrap()
        };
        let program = Path::new("/bin/echo");
        let wrapper = private.join("run_scheduled.py");
        write_legacy_wrapper(program, &entry("other")).unwrap();
        assert!(!wrapper.exists());
        write_legacy_wrapper(program, &entry("yslzm")).unwrap();
        assert_eq!(mode(&wrapper), 0o600);

        let start = format!("once --project yslzm --workdir /work --private {folder} --python ");
        let run = |arguments: &[&str]| {
            let done = Command::new("python3")
                .arg(&wrapper)
                .args(arguments)
                .output()
                .unwrap();
            assert!(done.status.success(), "{done:?}");
            let said = String::from_utf8(done.stdout).unwrap();
            assert!(said.starts_with(&start), "{said}");
            said.trim_end().to_owned()
        };
        let day = ["--not-before-game-day", "2026-11-17"];
        assert!(run(&["cardbook", day[0], day[1]]).ends_with(" --phase cardbook"));
        assert!(run(&[]).ends_with(" --phase auto"));
        assert!(!run(&["auto", day[0], day[1], "--full-checklist"]).contains(" --phase"));

        let victim = root.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        fs::remove_file(&wrapper).unwrap();
        std::os::unix::fs::symlink(&victim, &wrapper).unwrap();
        assert!(write_legacy_wrapper(program, &entry("yslzm")).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[test]
    fn a_symlinked_temporary_file_is_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("console");
        fs::create_dir(&directory).unwrap();
        let victim = root.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, directory.join(".projects.json.tmp")).unwrap();
        assert!(save(&directory.join("projects.json"), &[entry("demo")]).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }
}
