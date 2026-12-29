//! Protocol projects: an automation script described by an `autocontrol.json`.
//!
//! Port of `autocontrol/projects/manifest.py`.

mod build;
mod run;
mod validate;

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use serde_json::ser::{Formatter, Serializer};

use super::{expand_home, os_error_name};
use crate::lark::digest;

pub use run::{Details, Invocation, ManifestProject, Mode};
use validate::Object;
pub use validate::validate_manifest;

const MAX_MANIFEST: usize = 256 * 1024;

/// The manifest does not describe a valid protocol project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    pub problems: Vec<String>,
}

impl ManifestError {
    fn one(problem: impl Into<String>) -> Self {
        Self {
            problems: vec![problem.into()],
        }
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.problems.join("; "))
    }
}

impl std::error::Error for ManifestError {}

/// A manifest that passed every check.
#[derive(Debug, Clone)]
pub struct Manifest {
    data: Object,
    digest: String,
    slot_order: Vec<String>,
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self, ManifestError> {
        let path = expand_home(path);
        let raw = fs::read(&path).map_err(|error| {
            ManifestError::one(format!("cannot read manifest: {}", os_error_name(&error)))
        })?;
        Self::parse(&raw)
    }

    pub fn parse(raw: &[u8]) -> Result<Self, ManifestError> {
        if raw.len() > MAX_MANIFEST {
            return Err(ManifestError::one("manifest larger than 256 KiB"));
        }
        let data: Value = serde_json::from_slice(raw)
            .map_err(|_| ManifestError::one("manifest is not valid JSON"))?;
        let problems = validate_manifest(&data);
        let digest = digest_of(&data);
        match data {
            Value::Object(data) if problems.is_empty() => Ok(Self {
                slot_order: slot_order(raw),
                data,
                digest,
            }),
            _ => Err(ManifestError { problems }),
        }
    }

    /// The content digest an admission record is bound to.
    pub fn digest(&self) -> &str {
        &self.digest
    }
}

/// The phases of `schedule.phases` as the file lists them, which is their order on the card. A
/// JSON object read as a value does not keep it.
fn slot_order(raw: &[u8]) -> Vec<String> {
    serde_json::from_slice::<Order>(raw)
        .unwrap_or_default()
        .schedule
        .phases
        .0
}

#[derive(Default, Deserialize)]
struct Order {
    #[serde(default)]
    schedule: ScheduleOrder,
}

#[derive(Default, Deserialize)]
struct ScheduleOrder {
    #[serde(default)]
    phases: Keys,
}

/// The keys of an object in the order they are written.
#[derive(Default)]
struct Keys(Vec<String>);

impl<'de> Deserialize<'de> for Keys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeysVisitor;

        impl<'de> Visitor<'de> for KeysVisitor {
            type Value = Keys;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Keys, A::Error> {
                let mut keys = Vec::new();
                while let Some((key, IgnoredAny)) = map.next_entry::<String, IgnoredAny>()? {
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                Ok(Keys(keys))
            }
        }

        deserializer.deserialize_map(KeysVisitor)
    }
}

/// A manifest file's digest as it is now, without validating it; `None` if unreadable.
pub fn manifest_digest(path: &Path) -> Option<String> {
    let path = expand_home(path);
    let raw = fs::read(&path)
        .ok()
        .filter(|raw| raw.len() <= MAX_MANIFEST)?;
    serde_json::from_slice(&raw).ok().as_ref().map(digest_of)
}

fn digest_of(data: &Value) -> String {
    digest(&python_json(data))
}

/// The text `json.dumps(data, sort_keys=True, ensure_ascii=False)` gives, so that admission
/// records written by the Python console stay valid.
fn python_json(data: &Value) -> Vec<u8> {
    let mut text = Vec::new();
    data.serialize(&mut Serializer::with_formatter(&mut text, PythonStyle))
        .expect("a JSON value can be written to memory");
    text
}

/// Python's default separators: `", "` and `": "`.
struct PythonStyle;

impl PythonStyle {
    fn separate<W: ?Sized + io::Write>(writer: &mut W, first: bool) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }
}

impl Formatter for PythonStyle {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        Self::separate(writer, first)
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        Self::separate(writer, first)
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}

/// The example worker's manifest.
#[cfg(test)]
pub(crate) fn demo() -> Value {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../examples/demo_worker/autocontrol.json"
    )))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_digest_is_taken_from_pythons_text() {
        let data = json!({"b": [1, 2.5, null], "a": {"x": "很\n\u{1f}"}, "c": [], "d": {}});
        assert_eq!(
            String::from_utf8(python_json(&data)).unwrap(),
            r#"{"a": {"x": "很\n\u001f"}, "b": [1, 2.5, null], "c": [], "d": {}}"#
        );
    }

    #[test]
    fn the_digest_follows_the_content_not_the_layout() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("autocontrol.json");
        fs::write(&path, serde_json::to_string_pretty(&demo()).unwrap()).unwrap();
        let loaded = Manifest::load(&path).unwrap();
        let compact = Manifest::parse(demo().to_string().as_bytes()).unwrap();
        assert_eq!(loaded.digest(), compact.digest());
        assert_eq!(manifest_digest(&path).as_deref(), Some(loaded.digest()));

        let mut changed = demo();
        changed["display_name"] = json!("其他");
        let changed = Manifest::parse(changed.to_string().as_bytes()).unwrap();
        assert_ne!(changed.digest(), loaded.digest());
    }

    #[test]
    fn an_unusable_file_is_one_problem() {
        let folder = tempfile::tempdir().unwrap();
        let missing = folder.path().join("missing.json");
        assert_eq!(
            Manifest::load(&missing).unwrap_err().to_string(),
            "cannot read manifest: FileNotFoundError"
        );
        assert_eq!(manifest_digest(&missing), None);
        assert_eq!(
            Manifest::load(folder.path()).unwrap_err().to_string(),
            "cannot read manifest: IsADirectoryError"
        );
        assert_eq!(
            Manifest::parse(b"{").unwrap_err().to_string(),
            "manifest is not valid JSON"
        );
        assert_eq!(
            Manifest::parse(&vec![b' '; MAX_MANIFEST + 1])
                .unwrap_err()
                .to_string(),
            "manifest larger than 256 KiB"
        );
    }

    #[test]
    fn an_invalid_manifest_lists_its_problems() {
        let mut data = demo();
        data["protocol"] = json!(2);
        data["name"] = json!("Bad Name");
        let error = Manifest::parse(data.to_string().as_bytes()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "protocol must be 1; name must match [a-z][a-z0-9_-]{0,31}"
        );
    }

    #[test]
    fn load_and_digest_expand_home_tilde() {
        let Some(home) = super::super::home() else {
            return;
        };
        // `~` resolves to $HOME (a directory), not a literal missing file named "~".
        if home.is_dir() {
            assert_eq!(
                Manifest::load(Path::new("~")).unwrap_err().to_string(),
                "cannot read manifest: IsADirectoryError"
            );
            assert_eq!(manifest_digest(Path::new("~")), None);
        }
        let demo_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/demo_worker/autocontrol.json");
        if let Ok(canonical) = fs::canonicalize(&demo_path) {
            if let Ok(rel) = canonical.strip_prefix(&home) {
                let tilde = Path::new("~").join(rel);
                let from_tilde = Manifest::load(&tilde).unwrap();
                let from_abs = Manifest::load(&canonical).unwrap();
                assert_eq!(from_tilde.digest(), from_abs.digest());
                assert_eq!(manifest_digest(&tilde), manifest_digest(&canonical));
            }
        }
    }
}
