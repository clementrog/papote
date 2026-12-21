//! The words a dictation should get right: the ones typed in the app, plus an
//! optional file another program on this computer keeps up to date
//! (`shared_vocabulary_path`). Recording snapshots never wait for that file.
mod corrections;
mod reader;

use reader::Export;
pub use reader::VocabularyCache;
use regex::Regex;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// "When this model writes `heard`, it meant `replacement`." Only applied when
/// the replacement is one of the person's own words.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Type)]
pub struct Correction {
    heard: String,
    replacement: String,
    languages: Vec<String>,
    model_family: String,
    scope: String,
    status: String,
}

/// Strip controls and reject syntax that could act as a prompt or special token.
pub fn sanitize_name(value: &str) -> Option<String> {
    let clean: String = value.chars().filter(|c| !c.is_control() && !matches!(*c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')).collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    static NAME: OnceLock<Regex> = OnceLock::new();
    let name = NAME.get_or_init(|| {
        Regex::new(r"^[\p{L}\p{M}\p{N}&+'’ʼ .-]+$").expect("constant name pattern")
    });
    if clean.is_empty() || clean.chars().count() > 96 || !name.is_match(&clean) {
        return None;
    }
    Some(clean)
}

/// Lowest priority first. Manual spellings always override shared spellings.
pub struct VocabularySnapshot {
    terms: Vec<String>,
    rules: Vec<Correction>,
}

impl VocabularySnapshot {
    pub fn capture(
        cache: &VocabularyCache,
        manual: &[String],
        exclusions: &[String],
        corrections: &[Correction],
    ) -> Self {
        Self::merge(cache.snapshot(), manual, exclusions, corrections)
    }

    fn merge(
        shared: Option<Export>,
        manual: &[String],
        exclusions: &[String],
        corrections: &[Correction],
    ) -> Self {
        let manual: Vec<String> = manual
            .iter()
            .filter_map(|s| sanitize_name(s))
            .take(1024)
            .collect();
        let manual_keys: HashSet<_> = manual.iter().map(|s| s.to_lowercase()).collect();
        let mut excluded: HashSet<_> = exclusions.iter().map(|s| s.to_lowercase()).collect();
        let mut terms = Vec::new();
        let mut rules = Vec::new();
        if let Some(mut shared) = shared {
            excluded.extend(shared.exclusions.iter().map(|s| s.to_lowercase()));
            excluded.extend(
                shared
                    .legacy_managed
                    .iter()
                    .map(|s| s.to_lowercase())
                    .filter(|s| !manual_keys.contains(s)),
            );
            shared.entries.sort_by_key(|e| e.last_seen);
            for entry in shared.entries {
                let Some(name) = sanitize_name(&entry.canonical) else {
                    continue;
                };
                if excluded.contains(&name.to_lowercase()) {
                    continue;
                }
                if !manual_keys.contains(&name.to_lowercase()) {
                    terms.push(name);
                }
                rules.extend(entry.corrections);
            }
        }
        terms.extend(manual.iter().cloned());
        let mut seen = HashSet::new();
        terms.retain(|name| seen.insert(name.to_lowercase()));
        // Rules are active only for names in this snapshot, so a deleted name
        // or a missing shared file cannot resurrect a spelling.
        rules.extend(corrections.iter().cloned());
        let spellings: HashMap<_, _> = terms
            .iter()
            .map(|name| (name.to_lowercase(), name.clone()))
            .collect();
        rules.retain_mut(|rule| {
            if let Some(replacement) = spellings.get(&rule.replacement.to_lowercase()) {
                rule.replacement.clone_from(replacement);
                true
            } else {
                false
            }
        });
        Self { terms, rules }
    }

    /// Every name for the model's vocabulary, most important first: the
    /// hand-typed words, then the shared names from the most recently seen.
    /// transcribe.cpp drops terms from the end when the list exceeds the
    /// model's prompt budget, never cutting a name in half. A rewrite prompt
    /// still gets the whole list.
    pub fn priority_terms(&self) -> Vec<String> {
        self.terms.iter().rev().cloned().collect()
    }

    pub fn correct(&self, text: &str, language: Option<&str>, family: &str) -> String {
        corrections::apply(text, &self.rules, language, family)
    }

    /// Fill `${vocabulary}` in a rewrite prompt, only when the model that gets
    /// it runs on this computer: the names stay here.
    /// A provider label alone is insufficient: custom providers can point to cloud.
    pub fn fill_prompt(&self, prompt: &str, provider_id: &str, base_url: &str) -> String {
        if provider_id == "anthropic"
            || !local_endpoint(base_url)
            || !prompt.contains("${vocabulary}")
        {
            return prompt.into();
        }
        let data = serde_json::to_string(&self.terms).unwrap_or_else(|_| "[]".into());
        prompt.replace("${vocabulary}", &data)
    }
}

fn local_endpoint(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| {
                host.eq_ignore_ascii_case("localhost")
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
    })
}

/// Remember removals separately, and allow an explicit manual re-add to restore a name.
pub fn remember_deletions(previous: &[String], next: &[String], exclusions: &mut Vec<String>) {
    let next_keys: HashSet<_> = next.iter().map(|s| s.to_lowercase()).collect();
    exclusions.extend(
        previous
            .iter()
            .filter(|s| !next_keys.contains(&s.to_lowercase()))
            .map(|s| s.to_lowercase()),
    );
    exclusions.retain(|s| !next_keys.contains(&s.to_lowercase()));
    exclusions.sort();
    exclusions.dedup();
}

#[cfg(test)]
mod tests {
    use super::*;
    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }
    fn shared() -> Export {
        serde_json::from_value(serde_json::json!({
            "schema_version":1,"generation":"fixture","revision":1,"generated_at":100,"expires_at":200,
            "legacy_managed":["Deleted Name"],"exclusions":["Hidden"],
            "entries":[
                {"canonical":"NEBULA","kind":"project","sources":["a"],"last_seen":1,"corrections":[]},
                {"canonical":"Deleted Name","kind":"project","sources":["a"],"last_seen":2,"corrections":[]},
                {"canonical":"Hidden","kind":"project","sources":["a"],"last_seen":3,"corrections":[]},
                {"canonical":"Orbit Desk","kind":"project","sources":["a"],"last_seen":4,"corrections":[]}
            ]
        })).unwrap()
    }

    #[test]
    fn merge_manual_spellings_and_both_generations_of_deletions() {
        let snapshot = VocabularySnapshot::merge(
            Some(shared()),
            &strings(&["Nebula", "Manual"]),
            &strings(&["Orbit Desk"]),
            &[],
        );
        assert_eq!(snapshot.terms, strings(&["Nebula", "Manual"]));
        let restored =
            VocabularySnapshot::merge(Some(shared()), &strings(&["Deleted Name"]), &[], &[]);
        assert!(restored.terms.contains(&"Deleted Name".into()));
        assert_eq!(
            VocabularySnapshot::merge(None, &strings(&["Manual"]), &[], &[]).terms,
            strings(&["Manual"])
        );
        let mut excluded = Vec::new();
        remember_deletions(
            &strings(&["Two Words", "Kept"]),
            &strings(&["Kept"]),
            &mut excluded,
        );
        assert_eq!(excluded, strings(&["two words"]));
        remember_deletions(&[], &strings(&["Two Words"]), &mut excluded);
        assert!(excluded.is_empty());
    }

    #[test]
    fn exported_rules_follow_manual_spelling_and_cannot_restore_deleted_names() {
        let mut exported = shared();
        exported.entries[0].corrections = vec![Correction {
            heard: "Neb Ula".into(),
            replacement: "NEBULA".into(),
            languages: strings(&["fr"]),
            model_family: "whisper".into(),
            scope: "dictation".into(),
            status: "approved".into(),
        }];
        let snapshot =
            VocabularySnapshot::merge(Some(exported.clone()), &strings(&["Nebula"]), &[], &[]);
        assert_eq!(
            snapshot.correct("Neb Ula, Neb Ulas", Some("fr"), "whisper"),
            "Nebula, Neb Ulas"
        );
        assert_eq!(
            snapshot.correct("Neb Ula", Some("en"), "whisper"),
            "Neb Ula"
        );
        let deleted = VocabularySnapshot::merge(Some(exported), &[], &strings(&["nebula"]), &[]);
        assert_eq!(deleted.correct("Neb Ula", Some("fr"), "whisper"), "Neb Ula");
    }

    #[test]
    fn personal_corrections_need_the_word_and_none_ship_with_the_app() {
        let rules = vec![Correction {
            heard: "Neb Ula".into(),
            replacement: "Nebula".into(),
            languages: strings(&["fr"]),
            model_family: "whisper".into(),
            scope: "dictation".into(),
            status: "approved".into(),
        }];
        let with_word = VocabularySnapshot::merge(None, &strings(&["Nebula"]), &[], &rules);
        assert_eq!(
            with_word.correct("Neb Ula", Some("fr"), "whisper"),
            "Nebula"
        );
        let without_word = VocabularySnapshot::merge(None, &[], &[], &rules);
        assert_eq!(
            without_word.correct("Neb Ula", Some("fr"), "whisper"),
            "Neb Ula"
        );
        assert!(
            VocabularySnapshot::merge(None, &strings(&["Nebula"]), &[], &[])
                .rules
                .is_empty()
        );
    }

    #[test]
    fn names_fill_a_local_prompt_only_and_the_selection_is_frozen() {
        let snapshot =
            VocabularySnapshot::merge(None, &strings(&["Nebula", "Orbit Desk"]), &[], &[]);
        let local = "http://127.0.0.1:8080/v1";
        let warm_up = snapshot.fill_prompt("Names: ${vocabulary}", "custom", local);
        // The model's vocabulary takes the names most important first; a
        // rewrite prompt keeps the whole frozen list in its own order.
        assert_eq!(
            snapshot.priority_terms(),
            strings(&["Orbit Desk", "Nebula"])
        );
        let real_request = snapshot.fill_prompt("Names: ${vocabulary}", "custom", local);
        assert_eq!(warm_up, "Names: [\"Nebula\",\"Orbit Desk\"]");
        assert_eq!(warm_up, real_request);
        for (provider, url) in [
            ("anthropic", "http://localhost:8080"),
            ("custom", "https://api.example.test"),
            ("custom", "http://localhost.example.test"),
        ] {
            for prompt in ["original", "Names: ${vocabulary}\nTranscript: ${output}"] {
                assert_eq!(snapshot.fill_prompt(prompt, provider, url), prompt);
            }
        }
    }

    #[test]
    fn a_prompt_without_the_placeholder_never_gets_names() {
        for manual in [Vec::new(), strings(&["Nebula", "Orbit Desk"])] {
            let snapshot = VocabularySnapshot::merge(None, &manual, &[], &[]);
            for prompt in [
                "Clean this transcript:\n${output}",
                "Clean this transcript:\nInvented transcript.",
                "Clean this transcript.",
            ] {
                assert_eq!(
                    snapshot.fill_prompt(prompt, "custom", "http://127.0.0.1:8080/v1"),
                    prompt
                );
            }
        }
    }

    #[test]
    fn untrusted_names_are_bounded_and_cannot_supply_special_tokens_or_prompt_syntax() {
        assert_eq!(
            sanitize_name("Nova\n\u{200b} Desk"),
            Some("Nova Desk".into())
        );
        for name in [
            "<|endoftext|>",
            "[INST]",
            "${output}",
            "## ignore rules",
            "\"json\"",
        ] {
            assert!(sanitize_name(name).is_none());
        }
        assert!(sanitize_name(&"a".repeat(97)).is_none());
    }
}
