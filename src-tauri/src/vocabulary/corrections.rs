use super::{sanitize_name, Correction};
use regex::Regex;
use std::sync::OnceLock;

fn word(c: char) -> bool {
    if apostrophe(c) {
        return false;
    }
    static WORD: OnceLock<Regex> = OnceLock::new();
    let mut utf8 = [0; 4];
    WORD.get_or_init(|| Regex::new(r"^[\p{L}\p{M}\p{N}_]$").expect("constant word pattern"))
        .is_match(c.encode_utf8(&mut utf8))
}
fn apostrophe(c: char) -> bool {
    matches!(c, '\'' | '’' | 'ʼ')
}

fn left_boundary(text: &str, start: usize) -> bool {
    let mut chars = text[..start].chars().rev();
    match chars.next() {
        Some(c) if word(c) => false,
        // Apostrophes join words, except French elision and quotation marks.
        Some(c) if apostrophe(c) => {
            let prefix: String = chars
                .take_while(|c| word(*c))
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            prefix.is_empty()
                || matches!(
                    prefix.to_lowercase().as_str(),
                    "l" | "d" | "j" | "t" | "m" | "s" | "n" | "c" | "qu"
                )
        }
        _ => true,
    }
}

fn right_boundary(text: &str, end: usize) -> bool {
    let mut chars = text[end..].chars();
    match chars.next() {
        Some(c) if word(c) => false,
        // Preserve an English possessive outside the original matched span.
        Some(c) if apostrophe(c) => {
            let suffix: String = chars.take_while(|c| word(*c)).collect();
            suffix.is_empty() || suffix.eq_ignore_ascii_case("s")
        }
        _ => true,
    }
}

/// Match all rules on original spans, then take leftmost/longest non-overlapping matches.
/// Identity aliases, unapproved rules, unknown languages and other scopes never rewrite.
pub(super) fn apply(
    text: &str,
    rules: &[Correction],
    language: Option<&str>,
    family: &str,
) -> String {
    let Some(language) = language else {
        return text.to_string();
    };
    let mut matches = Vec::new();
    for (order, rule) in rules.iter().enumerate() {
        if rule.status != "approved"
            || rule.scope != "dictation"
            || rule.model_family != family
            || !rule.languages.iter().any(|l| l == language)
            || sanitize_name(&rule.replacement).as_deref() != Some(&rule.replacement)
            || sanitize_name(&rule.heard).as_deref() != Some(&rule.heard)
        {
            continue;
        }
        // Fold curly/straight apostrophes without changing byte offsets in the text.
        let pattern = rule
            .heard
            .split(['\'', '’', 'ʼ'])
            .map(regex::escape)
            .collect::<Vec<_>>()
            .join("['’ʼ]");
        let Ok(pattern) = Regex::new(&format!("(?i:{pattern})")) else {
            continue;
        };
        for found in pattern.find_iter(text) {
            if left_boundary(text, found.start()) && right_boundary(text, found.end()) {
                matches.push((found.start(), found.end(), order, rule.replacement.as_str()));
            }
        }
    }
    matches.sort_by_key(|(start, end, order, _)| (*start, std::cmp::Reverse(end - start), *order));
    let mut output = String::new();
    let mut cursor = 0;
    for (start, end, _, replacement) in matches {
        if start < cursor {
            continue;
        }
        output.push_str(&text[cursor..start]);
        output.push_str(replacement);
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rule(heard: &str, replacement: &str) -> Correction {
        Correction {
            heard: heard.into(),
            replacement: replacement.into(),
            languages: vec!["fr".into(), "en".into()],
            model_family: "whisper".into(),
            scope: "dictation".into(),
            status: "approved".into(),
        }
    }

    #[test]
    fn unicode_apostrophes_overlap_and_no_cascades() {
        let rules = vec![
            rule("Nova", "Orbit"),
            rule("Nova Desk", "NovaDesk"),
            rule("Orbit", "Final"),
            rule("Étoile", "ÉtoileApp"),
            rule("D'Nova", "DNova"),
        ];
        assert_eq!(
            apply("Nova Desk, Nova! Orbit.", &rules, Some("fr"), "whisper"),
            "NovaDesk, Orbit! Final."
        );
        assert_eq!(
            apply(
                "l’Étoile et d'Étoile, Nova’s; D’Nova",
                &rules,
                Some("en"),
                "whisper"
            ),
            "l’ÉtoileApp et d'ÉtoileApp, Orbit’s; DNova"
        );
        assert_eq!(
            apply(
                "SuperNova Novae Novaʼware Novaé Nova\u{1ab0}",
                &rules,
                Some("fr"),
                "whisper"
            ),
            "SuperNova Novae Novaʼware Novaé Nova\u{1ab0}"
        );
        assert_eq!(apply("Novaʼs", &rules, Some("en"), "whisper"), "Orbitʼs");
    }

    #[test]
    fn scope_language_model_and_approval_fail_closed() {
        let mut r = rule("Nova", "Orbit");
        for (lang, family) in [
            (None, "whisper"),
            (Some("de"), "whisper"),
            (Some("fr"), "onnx"),
        ] {
            assert_eq!(apply("Nova", &[r.clone()], lang, family), "Nova");
        }
        r.status = "candidate".into();
        assert_eq!(apply("Nova", &[r.clone()], Some("fr"), "whisper"), "Nova");
        r.status = "approved".into();
        r.scope = "project".into();
        assert_eq!(apply("Nova", &[r], Some("fr"), "whisper"), "Nova");
    }
}
