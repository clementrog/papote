//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.
//!
//! Spoken formatting: whole spoken phrases ("new line", "new paragraph",
//! "open quote", "à la ligne", "ouvrez les guillemets") become line breaks and
//! quotation marks. Matching ignores case and needs word boundaries, so
//! "newline" or "new liner" stay as they are. The commas, periods, and spaces
//! a model puts around a command go with it.
//!
//! French line commands are also ordinary words ("je reviens à la ligne 12",
//! "trop de sauts à la ligne, et"), so they only fire with punctuation (or the
//! start or end of the dictation) on both sides, which is how Whisper writes a
//! dictated command ("Bonjour. À la ligne. Je…"). Quotes only take the
//! "vous" imperative ("ouvrez les guillemets"): "ouvre"/"ferme" are also the
//! third person of ordinary prose ("il ferme les guillemets").

#[derive(Clone, Copy)]
enum Command {
    Break(&'static str),
    OpenQuote,
    CloseQuote,
}

/// A phrase, what it does, and whether it needs punctuation (or the start or
/// end of the text) on both sides.
type Rule = (&'static [&'static str], Command, bool);

const ENGLISH: &[Rule] = &[
    (&["new", "paragraph"], Command::Break("\n\n"), false),
    (&["new", "line"], Command::Break("\n"), false),
    (&["line", "break"], Command::Break("\n"), false),
    (&["open", "quote"], Command::OpenQuote, false),
    (&["close", "quote"], Command::CloseQuote, false),
];

const FRENCH: &[Rule] = &[
    (&["nouveau", "paragraphe"], Command::Break("\n\n"), true),
    (&["retour", "à", "la", "ligne"], Command::Break("\n"), true),
    (&["à", "la", "ligne"], Command::Break("\n"), true),
    (&["ouvrez", "les", "guillemets"], Command::OpenQuote, false),
    (&["fermez", "les", "guillemets"], Command::CloseQuote, false),
];

/// No-break space inside French guillemets: « comme ça ».
const NBSP: char = '\u{a0}';

/// `text` with its spoken formatting phrases applied, using the rules of
/// `language` (French for "fr", English otherwise).
pub fn apply(text: &str, language: Option<&str>) -> String {
    let french = super::spoken_symbols::is_french(language);
    let rules = if french { FRENCH } else { ENGLISH };
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        if let Some((command, end)) = command_at(&chars, index, rules) {
            index = emit(&mut out, command, &chars, end, french);
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn command_at(chars: &[char], start: usize, rules: &[Rule]) -> Option<(Command, usize)> {
    let boundary =
        |c: Option<&char>| c.is_none_or(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '\n'));
    rules.iter().find_map(|(words, command, strict)| {
        let end = phrase_end(chars, start, words)?;
        if *strict
            && !(boundary(chars[..start].iter().rev().find(|c| !is_space(**c)))
                && boundary(chars[end..].iter().find(|c| !is_space(**c))))
        {
            return None;
        }
        Some((*command, end))
    })
}

/// A character that continues a word, so a phrase can't start or end on it.
fn joins_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '\'' | '’')
}

/// Where `words`, separated by whitespace and matched without regard to
/// case, end when they start at `start` on a word boundary.
pub(super) fn phrase_end(chars: &[char], start: usize, words: &[&str]) -> Option<usize> {
    if start > 0 && joins_word(chars[start - 1]) {
        return None;
    }
    let mut position = start;
    for (number, word) in words.iter().enumerate() {
        if number > 0 {
            let spaces = chars
                .get(position..)?
                .iter()
                .take_while(|c| c.is_whitespace())
                .count();
            if spaces == 0 {
                return None;
            }
            position += spaces;
        }
        for expected in word.chars() {
            match chars.get(position) {
                Some(c) if c.to_lowercase().eq(std::iter::once(expected)) => position += 1,
                _ => return None,
            }
        }
    }
    chars
        .get(position)
        .is_none_or(|&next| !joins_word(next))
        .then_some(position)
}

fn is_space(c: char) -> bool {
    c.is_whitespace() && c != '\n'
}

fn trim_end(out: &mut String, also: &[char]) {
    while let Some(last) = out.chars().next_back() {
        if is_space(last) || also.contains(&last) {
            out.pop();
        } else {
            break;
        }
    }
}

fn skip(chars: &[char], mut index: usize, also: &[char]) -> usize {
    while chars
        .get(index)
        .is_some_and(|&c| is_space(c) || also.contains(&c))
    {
        index += 1;
    }
    index
}

/// Writes `command` and returns where the text continues.
fn emit(out: &mut String, command: Command, chars: &[char], end: usize, french: bool) -> usize {
    match command {
        Command::Break(breaks) => {
            trim_end(out, &[',', ';']);
            out.push_str(breaks);
            skip(chars, end, &[',', '.', ';', ':'])
        }
        Command::OpenQuote => {
            trim_end(out, &[]);
            if out
                .chars()
                .next_back()
                .is_some_and(|last| !matches!(last, '\n' | '(' | '[' | '"'))
            {
                out.push(' ');
            }
            if french {
                out.push('«');
                out.push(NBSP);
            } else {
                out.push('"');
            }
            skip(chars, end, &[',', '.'])
        }
        Command::CloseQuote => {
            trim_end(out, &[',']);
            if french {
                out.push(NBSP);
                out.push('»');
            } else {
                out.push('"');
            }
            let next = skip(chars, end, &[]);
            if chars.get(next).is_some_and(|c| c.is_alphanumeric()) {
                out.push(' ');
            }
            next
        }
    }
}

#[cfg(test)]
mod tests {
    use super::apply;

    fn en(text: &str) -> String {
        apply(text, Some("en"))
    }

    fn fr(text: &str) -> String {
        apply(text, Some("fr"))
    }

    #[test]
    fn breaks_replace_their_phrases_and_the_punctuation_around_them() {
        assert_eq!(en("Hello. New line. Next"), "Hello.\nNext");
        assert_eq!(en("One. New paragraph. Two."), "One.\n\nTwo.");
        assert_eq!(en("one, line break, two"), "one\ntwo");
        assert_eq!(en("a NEW LINE new line b"), "a\n\nb");
    }

    #[test]
    fn quotes_become_quotation_marks() {
        assert_eq!(en("He said open quote hi close quote."), "He said \"hi\".");
        assert_eq!(
            en("He said, Open quote, hello, close quote, and left."),
            "He said, \"hello\", and left."
        );
        assert_eq!(en("open quote yes close quote then"), "\"yes\" then");
    }

    #[test]
    fn other_words_are_left_alone() {
        for text in [
            "The newline character",
            "a new liner",
            "renew line items",
            "line breaker",
            "open quotes",
            "a brand-new line of products",
            "Plain text, nothing to do.",
            "",
        ] {
            assert_eq!(en(text), text);
        }
    }

    #[test]
    fn unknown_language_uses_english_rules() {
        assert_eq!(apply("Hello. New line. Next", None), "Hello.\nNext");
        assert_eq!(
            apply("Bonjour. À la ligne. Suite", None),
            "Bonjour. À la ligne. Suite"
        );
    }

    #[test]
    fn french_breaks() {
        assert_eq!(
            fr("Bonjour. À la ligne. Je voulais"),
            "Bonjour.\nJe voulais"
        );
        assert_eq!(fr("Bonjour, à la ligne, je voulais"), "Bonjour\nje voulais");
        assert_eq!(
            fr("Merci. Retour à la ligne. Cordialement"),
            "Merci.\nCordialement"
        );
        assert_eq!(fr("Un. Nouveau paragraphe. Deux."), "Un.\n\nDeux.");
        assert_eq!(fr("Fin du message, à la ligne"), "Fin du message\n");
    }

    #[test]
    fn french_quotes_use_guillemets() {
        assert_eq!(
            fr("Il a dit ouvrez les guillemets bonjour fermez les guillemets."),
            "Il a dit «\u{a0}bonjour\u{a0}»."
        );
        assert_eq!(
            fr("Il a dit, ouvrez les guillemets, salut, fermez les guillemets, puis il est parti."),
            "Il a dit, «\u{a0}salut\u{a0}», puis il est parti."
        );
        assert_eq!(
            fr("Ouvrez les guillemets oui fermez les guillemets et voilà"),
            "«\u{a0}oui\u{a0}» et voilà"
        );
    }

    #[test]
    fn french_prose_is_left_alone() {
        for text in [
            "Je reviens à la ligne 12 du fichier.",
            "Il est revenu à la ligne de départ.",
            "On a un nouveau paragraphe de la loi à lire.",
            "Le retour à la ligne de métro est prévu.",
            "Jusqu'à la ligne d'arrivée, on court.",
            "Une nouvelle ligne de produits.",
            "Il faut ouvrir les guillemets proprement",
            "Il ferme les guillemets à la fin.",
            "Les guillemets sont jolis.",
            "Voilà la ligne.",
            "Sans qu'il y ait trop de sauts à la ligne, ni de titres.",
            "Un nouveau paragraphe.",
            "Bonjour à la ligne.",
            "",
        ] {
            assert_eq!(fr(text), text);
        }
    }

    #[test]
    fn french_rules_skip_english_phrases() {
        assert_eq!(fr("Une new line ici"), "Une new line ici");
    }
}
