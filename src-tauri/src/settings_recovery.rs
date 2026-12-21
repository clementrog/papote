//! Settings that survive a bad file.
//!
//! - A stored field that fails to load falls back to its own default; every
//!   other field, nested ones included, keeps its value.
//! - Before Handy first overwrites a settings file it could not read cleanly,
//!   it keeps a byte-exact copy next to it.
//! - Keys this build doesn't know (written by a newer build) are kept on save.
//!
//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.

use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_path_to_error::Segment;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Deserializes `stored`, removing only the parts that fail. A removed field
/// takes its real serde default (field-level or container-level); a list or
/// map entry whose required fields can't be met is removed as a unit.
///
/// Returns the value, or `None` when even the top level can't load, and the
/// paths that fell back. Paths only: values may hold API keys.
pub fn decode_lenient<T: DeserializeOwned>(stored: &Value) -> (Option<T>, Vec<String>) {
    // Serde fills a struct from a JSON array by position: removing entries
    // until that "works" would yield shifted garbage, not settings.
    if !stored.is_object() {
        return (None, vec![".".to_string()]);
    }
    let mut value = stored.clone();
    let mut fell_back = Vec::new();
    loop {
        match serde_path_to_error::deserialize::<_, T>(&value) {
            Ok(decoded) => return (Some(decoded), fell_back),
            Err(error) => {
                fell_back.push(error.path().to_string());
                let path: Vec<&Segment> = error.path().iter().collect();
                // Each pass strictly shrinks the value, so this ends.
                if !remove_deepest(&mut value, &path) {
                    return (None, fell_back);
                }
            }
        }
    }
}

/// Removes the deepest existing part of an error path.
fn remove_deepest(value: &mut Value, path: &[&Segment]) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return false;
    };
    match (value, first) {
        (Value::Object(object), Segment::Map { key }) => {
            if let Some(child) = object.get_mut(key) {
                if remove_deepest(child, rest) {
                    return true;
                }
            }
            object.remove(key).is_some()
        }
        (Value::Array(array), Segment::Seq { index }) if *index < array.len() => {
            if !remove_deepest(&mut array[*index], rest) {
                array.remove(*index);
            }
            true
        }
        _ => false,
    }
}

/// Copies top-level keys of `previous` that `new` doesn't have into `new`.
/// `new` is this build's full serialization, so a missing key is one this
/// build doesn't know. Returns how many were kept.
pub fn keep_unknown_keys(new: &mut Value, previous: &Value) -> usize {
    let (Some(new), Some(previous)) = (new.as_object_mut(), previous.as_object()) else {
        return 0;
    };
    let mut kept = 0;
    for (key, value) in previous {
        if !new.contains_key(key) {
            new.insert(key.clone(), value.clone());
            kept += 1;
        }
    }
    kept
}

/// True when overwriting this store file would lose something Handy could
/// not read: the file isn't a JSON object, or its `key` entry doesn't load
/// cleanly as `T`. An empty file or one without `key` holds nothing to lose.
pub fn needs_backup<T: DeserializeOwned>(bytes: &[u8], key: &str) -> bool {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return false;
    }
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(bytes) else {
        return true;
    };
    map.get(key)
        .is_some_and(|value| serde_json::from_value::<T>(value.clone()).is_err())
}

/// `<file>.unreadable-<sha256 prefix>`: content-addressed, so the same bytes
/// are backed up once however many times Handy starts on them.
pub fn backup_path(path: &Path, bytes: &[u8]) -> PathBuf {
    let digest: String = Sha256::digest(bytes)
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".unreadable-{digest}"));
    path.with_file_name(name)
}

/// Writes an exact, owner-only copy of `bytes` next to `path`, once per
/// distinct content. Fails if a backup of that name exists with other bytes:
/// a damaged backup is no permission to overwrite the original.
pub fn backup(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let backup = backup_path(path, bytes);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&backup) {
        Ok(mut file) => {
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read(&backup)? != bytes {
                return Err(io::Error::other(format!(
                    "settings backup {} exists with different content",
                    backup.display()
                )));
            }
        }
        Err(error) => return Err(error),
    }
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Entry {
        id: String,
        #[serde(default)]
        flag: bool,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(default)]
    struct Doc {
        name: String,
        count: u32,
        entries: Vec<Entry>,
    }

    impl Default for Doc {
        fn default() -> Self {
            Self {
                name: "default".into(),
                count: 7,
                entries: Vec::new(),
            }
        }
    }

    #[test]
    fn bad_list_entry_field_falls_back_alone() {
        let stored = json!({
            "name": "kept",
            "entries": [{ "id": "a", "flag": "yes" }, { "id": "b", "flag": true }]
        });
        let (doc, fell_back) = decode_lenient::<Doc>(&stored);
        let doc = doc.unwrap();
        assert_eq!(doc.name, "kept");
        assert_eq!(
            doc.entries,
            vec![
                Entry {
                    id: "a".into(),
                    flag: false
                },
                Entry {
                    id: "b".into(),
                    flag: true
                }
            ]
        );
        assert_eq!(fell_back, vec!["entries[0].flag".to_string()]);
    }

    #[test]
    fn entry_missing_a_required_field_is_dropped_alone() {
        let stored = json!({ "count": 3, "entries": [{ "id": 42 }, { "id": "b" }] });
        let (doc, _) = decode_lenient::<Doc>(&stored);
        let doc = doc.unwrap();
        assert_eq!(doc.count, 3);
        assert_eq!(
            doc.entries,
            vec![Entry {
                id: "b".into(),
                flag: false
            }]
        );
    }

    #[test]
    fn non_object_gives_none() {
        let (doc, _) = decode_lenient::<Doc>(&json!(["not", "an", "object"]));
        assert!(doc.is_none());
    }

    #[test]
    fn unknown_keys_are_kept_known_ones_are_not_overwritten() {
        let mut new = json!({ "name": "new", "count": 1 });
        let previous = json!({ "name": "old", "from_newer_build": { "x": 1 } });
        assert_eq!(keep_unknown_keys(&mut new, &previous), 1);
        assert_eq!(
            new,
            json!({ "name": "new", "count": 1, "from_newer_build": { "x": 1 } })
        );
    }

    #[test]
    fn needs_backup_only_for_content_that_would_be_lost() {
        assert!(needs_backup::<Doc>(b"{ not json", "doc"));
        assert!(needs_backup::<Doc>(b"[1, 2]", "doc"));
        assert!(needs_backup::<Doc>(
            br#"{"doc": {"count": "seven"}}"#,
            "doc"
        ));
        assert!(!needs_backup::<Doc>(br#"{"doc": {"count": 3}}"#, "doc"));
        assert!(!needs_backup::<Doc>(br#"{"other": 1}"#, "doc"));
        assert!(!needs_backup::<Doc>(b"  \n", "doc"));
    }

    #[test]
    fn backup_is_exact_owner_only_and_written_once() {
        let dir =
            std::env::temp_dir().join(format!("handy-settings-backup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings_store.json");
        let bytes = b"{ \"settings\": { broken";

        let first = backup(&path, bytes).unwrap();
        let second = backup(&path, bytes).unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::read(&first).unwrap(), bytes);
        assert!(first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("settings_store.json.unreadable-"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&first).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        // A backup slot holding other bytes is an error, never overwritten.
        fs::write(&first, b"tampered").unwrap();
        assert!(backup(&path, bytes).is_err());
        assert_eq!(fs::read(&first).unwrap(), b"tampered");

        fs::remove_dir_all(&dir).unwrap();
    }
}
