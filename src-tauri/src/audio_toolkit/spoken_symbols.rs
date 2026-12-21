//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.
//!
//! Spoken symbols: whole spoken words for symbols become the characters,
//! joined to their neighbours as written text joins them: "hashtag release"
//! is "#release", "my underscore variable" is "my_variable", and "done comma
//! thanks" is "done, thanks". Matching ignores case and needs word boundaries,
//! so "commas" or "hashtags" stay as they are. The commas, periods, and spaces
//! a model puts around a spoken symbol go with it.
//!
//! French only takes phrases that never occur in ordinary prose: "point",
//! "virgule" or "tiret" alone are everyday words ("un point important"), so
//! they are left to the cleanup model.

use super::spoken_formatting::phrase_end;

/// Which neighbour a symbol attaches to.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Join {
    /// The next word: "#release".
    Next,
    /// Both words: "my_variable".
    Both,
    /// The previous word, with one space after: "done, thanks".
    Previous,
    /// Like `Both`, but a path starts after a preposition or article:
    /// "knowledge/understanding", yet "in /users/paul".
    Path,
}

/// Words after which a spoken slash starts a path rather than joining them.
/// "and"/"or" are not here: "and slash or" is "and/or".
const PATH_STARTERS: &[&str] = &[
    "in", "at", "on", "to", "from", "into", "under", "inside", "the", "a", "an", "my", "your",
    "of", "see", "open", "run", "type", "dans", "sur", "de", "du", "des", "le", "la", "les", "un",
    "une", "mon", "ma", "mes", "à", "en", "vers", "sous", "voir", "ouvre", "lance", "tape",
];

type Rule = (&'static [&'static str], char, Join);

const ENGLISH: &[Rule] = &[
    (&["hashtag"], '#', Join::Next),
    (&["hash", "sign"], '#', Join::Next),
    (&["at", "sign"], '@', Join::Next),
    (&["underscore"], '_', Join::Both),
    (&["hyphen"], '-', Join::Both),
    (&["slash"], '/', Join::Path),
    (&["comma"], ',', Join::Previous),
    (&["semicolon"], ';', Join::Previous),
    (&["colon"], ':', Join::Previous),
];

const FRENCH: &[Rule] = &[
    (&["hashtag"], '#', Join::Next),
    // Mostly dictated inside an email address: "paul arobase gmail".
    (&["arobase"], '@', Join::Both),
    (&["tiret", "du", "bas"], '_', Join::Both),
    (&["underscore"], '_', Join::Both),
    (&["barre", "oblique"], '/', Join::Path),
    (&["slash"], '/', Join::Path),
];

/// Whether `language` (a code such as "fr" or "fr-CA") is French.
pub(super) fn is_french(language: Option<&str>) -> bool {
    language
        .and_then(|language| language.split(['-', '_']).next())
        .is_some_and(|base| base.eq_ignore_ascii_case("fr"))
}

/// `text` with its spoken symbols applied, using the rules of `language`
/// (French for "fr", English otherwise).
pub fn apply(text: &str, language: Option<&str>) -> String {
    let rules = if is_french(language) { FRENCH } else { ENGLISH };
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    // Where the last symbol written ends, so trimming never removes it.
    let mut floor = 0;
    let mut index = 0;
    while index < chars.len() {
        let found = rules.iter().find_map(|(words, symbol, join)| {
            phrase_end(&chars, index, words).map(|end| (*symbol, *join, end))
        });
        if let Some((symbol, join, end)) = found {
            index = emit(&mut out, &mut floor, symbol, join, &chars, end);
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn is_space(c: char) -> bool {
    c.is_whitespace() && c != '\n'
}

/// Removes trailing spaces and model commas, never below `floor`.
fn trim_end(out: &mut String, floor: usize) {
    while out.len() > floor {
        match out.chars().next_back() {
            Some(last) if is_space(last) || last == ',' => {
                out.pop();
            }
            _ => break,
        }
    }
}

fn skip(chars: &[char], mut index: usize) -> usize {
    while chars
        .get(index)
        .is_some_and(|&c| is_space(c) || matches!(c, ',' | '.'))
    {
        index += 1;
    }
    index
}

/// Writes `symbol` and returns where the text continues.
fn emit(
    out: &mut String,
    floor: &mut usize,
    symbol: char,
    join: Join,
    chars: &[char],
    end: usize,
) -> usize {
    if join != Join::Next {
        trim_end(out, *floor);
    }
    if join == Join::Path && out.len() > *floor {
        let last_word = out
            .rsplit(|c: char| c.is_whitespace())
            .next()
            .unwrap_or_default()
            .to_lowercase();
        if PATH_STARTERS.contains(&last_word.as_str()) {
            out.push(' ');
        }
    }
    out.push(symbol);
    *floor = out.len();
    let next = skip(chars, end);
    if join == Join::Previous
        && chars.get(next).is_some_and(|&c| {
            !matches!(
                c,
                '\n' | ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '"'
            )
        })
    {
        out.push(' ');
    }
    next
}

#[cfg(test)]
mod tests {
    use super::{apply, is_french};

    fn en(text: &str) -> String {
        apply(text, Some("en"))
    }

    fn fr(text: &str) -> String {
        apply(text, Some("fr"))
    }

    #[test]
    fn symbols_join_their_neighbours() {
        assert_eq!(en("hashtag release"), "#release");
        assert_eq!(en("my underscore variable"), "my_variable");
        assert_eq!(en("done comma thanks"), "done, thanks");
        assert_eq!(en("tag it hash sign release"), "tag it #release");
        assert_eq!(en("mail me at sign home"), "mail me @home");
        assert_eq!(en("well hyphen known"), "well-known");
        assert_eq!(en("and slash or"), "and/or");
        assert_eq!(
            en("knowledge slash understanding"),
            "knowledge/understanding"
        );
        assert_eq!(
            en("my notes in slash users slash paul slash notes"),
            "my notes in /users/paul/notes"
        );
        assert_eq!(en("slash projects slash media"), "/projects/media");
        assert_eq!(en("one semicolon two"), "one; two");
        assert_eq!(en("the list colon apples"), "the list: apples");
        assert_eq!(en("Done, Comma, thanks."), "Done, thanks.");
        assert_eq!(en("the list COLON."), "the list:");
        assert_eq!(en("a comma comma b"), "a,, b");
    }

    #[test]
    fn other_words_are_left_alone() {
        for text in [
            "commas",
            "slashed prices",
            "hashtags everywhere",
            "a hash browns sign",
            "the colonel",
            "Plain text, nothing to do.",
            "",
        ] {
            assert_eq!(en(text), text);
        }
    }

    #[test]
    fn french_symbols() {
        assert_eq!(fr("Le tag hashtag release"), "Le tag #release");
        assert_eq!(fr("paul arobase gmail.com"), "paul@gmail.com");
        assert_eq!(fr("ma tiret du bas variable"), "ma_variable");
        assert_eq!(fr("ma underscore variable"), "ma_variable");
        assert_eq!(fr("et slash ou"), "et/ou");
        assert_eq!(fr("et barre oblique ou"), "et/ou");
        assert_eq!(fr("sur exemple.fr slash contact"), "sur exemple.fr/contact");
        assert_eq!(fr("dans slash projets slash site"), "dans /projets/site");
        assert_eq!(fr("Hashtag, lancement."), "#lancement.");
    }

    #[test]
    fn french_prose_is_left_alone() {
        for text in [
            "C'est un point important, virgule ou pas.",
            "Mets un tiret entre les deux mots.",
            "Un colon est arrivé, deux points de plus.",
            "Le tiret du milieu reste.",
            "Point final.",
            "Les hashtags et les arobases.",
            "",
        ] {
            assert_eq!(fr(text), text);
        }
    }

    #[test]
    fn french_skips_english_only_symbols() {
        assert_eq!(fr("un colon arrive"), "un colon arrive");
        assert_eq!(fr("un comma"), "un comma");
    }

    #[test]
    fn french_language_codes() {
        assert!(is_french(Some("fr")));
        assert!(is_french(Some("fr-CA")));
        assert!(is_french(Some("FR")));
        assert!(!is_french(Some("en")));
        assert!(!is_french(None));
    }
}
