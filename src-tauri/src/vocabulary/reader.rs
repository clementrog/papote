use super::Correction;
use serde::Deserialize;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_EXPORT_BYTES: u64 = 1_048_576;

#[derive(Clone, Deserialize)]
pub(super) struct Entry {
    pub canonical: String,
    pub kind: String,
    pub sources: Vec<String>,
    pub last_seen: u64,
    pub corrections: Vec<Correction>,
}

#[derive(Clone, Deserialize)]
pub(super) struct Export {
    pub schema_version: u32,
    pub generation: String,
    pub revision: u64,
    pub generated_at: u64,
    pub expires_at: u64,
    pub legacy_managed: Vec<String>,
    pub exclusions: Vec<String>,
    pub entries: Vec<Entry>,
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Export {
    fn valid(&self, time: u64) -> bool {
        self.schema_version == 1
            && !self.generation.is_empty()
            && self.revision > 0
            && self.generated_at <= time + 60
            && self.generated_at < self.expires_at
            && self.expires_at > time
            && self.expires_at - self.generated_at <= 7 * 86400
            && self.entries.len() <= 4096
            && self.legacy_managed.len() <= 4096
            && self.exclusions.len() <= 4096
            && self.entries.iter().all(|e| {
                e.kind == "project"
                    && !e.sources.is_empty()
                    && e.last_seen <= time + 60
                    && e.corrections.len() <= 32
            })
    }
}

fn load(path: &Path, time: u64) -> Option<Export> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_EXPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_EXPORT_BYTES {
        return None;
    }
    let export: Export = serde_json::from_slice(&bytes).ok()?;
    export.valid(time).then_some(export)
}

/// Polls off the recording path. Snapshot never touches disk or waits on the reader.
pub struct VocabularyCache {
    current: Arc<Mutex<Option<Export>>>,
}

impl VocabularyCache {
    /// Without a path there is nothing to read, and no thread.
    pub fn new(path: Option<PathBuf>) -> Self {
        let current = Arc::new(Mutex::new(None));
        let Some(path) = path else {
            return Self { current };
        };
        let weak = Arc::downgrade(&current);
        std::thread::spawn(move || loop {
            let Some(current) = weak.upgrade() else { break };
            let next = load(&path, now());
            if let Ok(mut cached) = current.lock() {
                *cached = next;
            }
            drop(current);
            std::thread::sleep(Duration::from_secs(2));
        });
        Self { current }
    }

    pub(super) fn snapshot(&self) -> Option<Export> {
        self.current
            .try_lock()
            .ok()?
            .as_ref()
            .filter(|e| e.valid(now()))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_json(time: u64) -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1, "generation": "fixture", "revision": 1,
            "generated_at": time, "expires_at": time + 86400,
            "legacy_managed": [], "exclusions": [],
            "entries": [{"canonical":"Nebula Desk", "kind":"project", "sources":["fixture"], "last_seen":time, "corrections":[]}]
        })
    }

    fn fixture(time: u64) -> Export {
        serde_json::from_value(fixture_json(time)).unwrap()
    }

    #[test]
    fn rejects_missing_corrupt_expired_and_future_exports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vocabulary.json");
        assert!(load(&path, 100).is_none());
        std::fs::write(&path, serde_json::to_vec(&fixture_json(100)).unwrap()).unwrap();
        assert_eq!(load(&path, 100).unwrap().revision, 1);
        let mut updated = fixture_json(100);
        updated["revision"] = 2.into();
        updated["entries"] = serde_json::json!([]);
        let next = dir.path().join("next.json");
        std::fs::write(&next, serde_json::to_vec(&updated).unwrap()).unwrap();
        std::fs::rename(&next, &path).unwrap();
        let updated = load(&path, 100).unwrap();
        assert_eq!(updated.revision, 2);
        assert!(updated.entries.is_empty());
        std::fs::write(&path, b"broken").unwrap();
        assert!(load(&path, 100).is_none());
        let mut e = fixture(100);
        assert!(e.valid(100));
        assert!(!e.valid(100 + 86400));
        assert!(!e.valid(1));
        e.schema_version = 2;
        assert!(!e.valid(100));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cache_updates_without_mutating_a_recording_and_never_waits() {
        let cache = VocabularyCache {
            current: Arc::new(Mutex::new(Some(fixture(now())))),
        };
        let frozen = cache.snapshot().unwrap();
        *cache.current.lock().unwrap() = None;
        assert!(cache.snapshot().is_none());
        assert_eq!(frozen.entries.len(), 1);
        let _busy = cache.current.lock().unwrap();
        assert!(cache.snapshot().is_none());
    }

    #[test]
    fn no_shared_file_is_read_unless_the_settings_name_one() {
        let cache = VocabularyCache::new(None);
        assert!(cache.snapshot().is_none());
        // Only the caller holds the cache: no reader thread was started.
        assert_eq!(Arc::weak_count(&cache.current), 0);
    }
}
