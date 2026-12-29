//! JSON Schemas (draft 2020-12) of worker protocol v1, so that scripts in any language can check
//! their manifest, events and result.
//!
//! Port of `autocontrol/schemas.py`. Python generates the files in `docs/schemas/` from its
//! constants; here those files are part of the program, and the tests keep them in agreement with
//! the constants. The validators in [`crate::protocol`] and [`crate::projects::manifest`] remain
//! the authority.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Every schema's file name and text.
pub const SCHEMAS: [(&str, &str); 3] = [
    (
        "manifest.schema.json",
        include_str!("../../docs/schemas/manifest.schema.json"),
    ),
    (
        "event.schema.json",
        include_str!("../../docs/schemas/event.schema.json"),
    ),
    (
        "result.schema.json",
        include_str!("../../docs/schemas/result.schema.json"),
    ),
];

/// Write every schema into a folder; the files written.
pub fn export(directory: &Path) -> io::Result<Vec<PathBuf>> {
    fs::create_dir_all(directory)?;
    SCHEMAS
        .iter()
        .map(|(name, text)| {
            let path = directory.join(name);
            fs::write(&path, text)?;
            Ok(path)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Value, json};

    use super::*;
    use crate::board::catalog::{Demand, Endpoint, TaskKind};
    use crate::projects::manifest::validate_manifest;
    use crate::protocol::{
        EVENT_KINDS, MAX_EVENT_BYTES, MAX_TASKS, MAX_WAKES, METRIC_KEYS, OUTCOMES, STATUSES,
        TASK_FIELDS, VERSION, WORKER_FAILURE_STAGES,
    };

    fn properties(name: &str) -> Value {
        schema(name)["properties"].clone()
    }

    fn schema(name: &str) -> Value {
        let (_, text) = SCHEMAS.iter().find(|(file, _)| *file == name).unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn events_and_results_agree_with_the_protocol() {
        let event = properties("event.schema.json");
        let result = properties("result.schema.json");
        assert_eq!(event["kind"]["enum"], json!(EVENT_KINDS));
        assert_eq!(result["outcome"]["enum"], json!(OUTCOMES));
        assert_eq!(
            result["failure_stage"]["enum"],
            json!(WORKER_FAILURE_STAGES)
        );
        let limit = schema("event.schema.json")["description"].to_string();
        assert!(limit.contains(&format!(" {MAX_EVENT_BYTES} ")), "{limit}");

        let fields: BTreeSet<&str> = TASK_FIELDS.iter().copied().collect();
        for each in [&event, &result] {
            assert_eq!(each["v"]["const"], json!(VERSION));
            assert_eq!(each["next_wake"]["maxItems"], json!(MAX_WAKES));
            let state = &each["tasks"]["additionalProperties"]["properties"];
            assert_eq!(state["status"]["enum"], json!(STATUSES));
            let named: BTreeSet<&str> = state
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(named, fields);
        }

        let metrics = result["metrics"]["properties"].as_object().unwrap();
        assert_eq!(metrics.len(), METRIC_KEYS.len());
        for (key, text) in METRIC_KEYS {
            assert_eq!(metrics[*key]["description"], *text);
        }
    }

    #[test]
    fn the_manifest_schema_agrees_with_the_catalog() {
        let manifest = properties("manifest.schema.json");
        assert_eq!(manifest["protocol"]["const"], json!(VERSION));
        let tasks = &manifest["tasks"];
        assert_eq!(tasks["maxItems"], json!(MAX_TASKS));
        let task = &tasks["items"]["properties"];
        let kinds: Vec<_> = TaskKind::ALL.iter().map(|word| word.as_str()).collect();
        let demands: Vec<_> = Demand::ALL.iter().map(|word| word.as_str()).collect();
        let endpoints: Vec<_> = Endpoint::ALL.iter().map(|word| word.as_str()).collect();
        assert_eq!(task["kind"]["enum"], json!(kinds));
        assert_eq!(task["demand"]["enum"], json!(demands));
        assert_eq!(task["endpoint"]["enum"], json!(endpoints));

        // Verify top-level MANIFEST_KEYS and per-task TASK_KEYS agree with validate_manifest.
        let manifest_keys: BTreeSet<&str> = manifest
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let task_keys: BTreeSet<&str> = task
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut all_top = serde_json::Map::new();
        for key in &manifest_keys {
            all_top.insert((*key).to_owned(), Value::Null);
        }
        let problems = validate_manifest(&Value::Object(all_top));
        assert!(
            !problems.iter().any(|p| p.starts_with("unknown field:")),
            "schema top-level key rejected by validate_manifest: {problems:?}"
        );
        let extra = validate_manifest(&json!({"__unlisted_manifest_key__": 1}));
        assert!(
            extra
                .iter()
                .any(|p| p == "unknown field: __unlisted_manifest_key__"),
            "{extra:?}"
        );

        let mut all_task = serde_json::Map::new();
        for key in &task_keys {
            all_task.insert((*key).to_owned(), Value::Null);
        }
        all_task.insert("id".to_owned(), json!("demo_task"));
        let task_problems = validate_manifest(&json!({"tasks": [all_task]}));
        assert!(
            !task_problems
                .iter()
                .any(|p| p.starts_with("each task needs id and title")),
            "schema task key rejected by validate_manifest: {task_problems:?}"
        );
        let bad_task = validate_manifest(&json!({
            "tasks": [{"id": "demo_task", "title": "演示", "__unlisted_task_key__": 1}]
        }));
        assert!(
            bad_task
                .iter()
                .any(|p| p.starts_with("each task needs id and title")),
            "{bad_task:?}"
        );
    }

    #[test]
    fn every_schema_is_written() {
        let folder = tempfile::tempdir().unwrap();
        let out = folder.path().join("docs/schemas");
        let paths = export(&out).unwrap();
        assert_eq!(paths.len(), SCHEMAS.len());
        for (path, (name, text)) in paths.iter().zip(SCHEMAS) {
            assert_eq!(*path, out.join(name));
            assert_eq!(fs::read_to_string(path).unwrap(), text);
        }
    }
}
