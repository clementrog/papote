//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.
//!
//! Removes hesitation words a model writes down verbatim ("um", "euh") with
//! no model involved. A filler matches as a whole word, lowercase or with only
//! its first letter capitalised, so "umbrella", "Uhura", "uh-huh" and "ER" stay
//! as they are. The comma or ellipsis that comes with a filler goes with it,
//! the spaces around it close up, and a capitalised filler that started a
//! sentence hands its capital to the next word. Line breaks are kept.
//!
//! Tokens that are no word in any language ("uhm", "hmm") are also matched in
//! capitals, as are a user's own fillers: only real words need the case rule.

/// A filler to remove, and whether it also matches in capitals ("UHM").
pub struct Filler<'a> {
    pub word: &'a str,
    pub any_case: bool,
}

/// `text` without `fillers`.
pub fn apply(text: &str, fillers: &[Filler]) -> String {
    let fillers: Vec<(Vec<char>, bool)> = fillers
        .iter()
        .map(|filler| {
            (
                filler.word.to_lowercase().chars().collect(),
                filler.any_case,
            )
        })
        .filter(|(word, _): &(Vec<char>, bool)| !word.is_empty())
        .collect();
    if fillers.is_empty() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    // A filler was just removed: the next text decides the spacing.
    let mut removed = false;
    let mut capitalize = false;
    let mut index = 0;
    while index < chars.len() {
        if let Some(end) = filler_at(&chars, index, &fillers) {
            trim_end(&mut out, &[]);
            if !removed {
                capitalize = chars[index].is_uppercase() && sentence_start(&out);
            }
            index = after_filler(&chars, end);
            removed = true;
            continue;
        }
        let c = chars[index];
        index += 1;
        if removed {
            if is_space(c) {
                continue;
            }
            if c == '\n' {
                removed = false;
                capitalize = false;
                out.push(c);
                continue;
            }
            if matches!(c, '.' | '!' | '?' | ',') && sentence_start(&out) {
                continue;
            }
            removed = false;
            let closing = matches!(
                c,
                '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '”' | '’' | '…'
            ) || (c == '"'
                && chars.get(index).is_none_or(|next| !next.is_alphanumeric()));
            if closing {
                trim_end(&mut out, &[',']);
                // French typography puts a space before ; : ! ? — keep the
                // one the transcript already had.
                if matches!(c, ';' | ':' | '!' | '?')
                    && index >= 2
                    && chars[index - 2].is_whitespace()
                    && !out.is_empty()
                {
                    out.push(' ');
                }
                capitalize = false;
            } else {
                if needs_space(&out) {
                    out.push(' ');
                }
                if std::mem::take(&mut capitalize) {
                    out.extend(c.to_uppercase());
                    continue;
                }
            }
        }
        out.push(c);
    }
    if removed {
        trim_end(&mut out, &[',']);
    }
    out
}

fn joins_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '\'' | '’')
}

/// Where the filler starting at `start` ends, if one does.
fn filler_at(chars: &[char], start: usize, fillers: &[(Vec<char>, bool)]) -> Option<usize> {
    if start > 0 && joins_word(chars[start - 1]) {
        return None;
    }
    fillers.iter().find_map(|(word, any_case)| {
        let end = start + word.len();
        let candidate = chars.get(start..end)?;
        let matches = candidate
            .iter()
            .zip(word)
            .enumerate()
            .all(|(number, (&c, &expected))| {
                c == expected
                    || ((number == 0 || *any_case)
                        && c.to_lowercase().eq(std::iter::once(expected)))
            });
        let ends = chars.get(end).is_none_or(|&next| !joins_word(next));
        (matches && ends).then_some(end)
    })
}

/// Where the text continues after a filler ending at `end`, past its own
/// comma or ellipsis, or a period the sentence carries on past ("uh. that").
fn after_filler(chars: &[char], end: usize) -> usize {
    let mut index = skip_spaces(chars, end);
    match chars.get(index) {
        Some(',' | '…') => index += 1,
        Some('.')
            if chars.get(index + 1) != Some(&'.')
                && chars
                    .get(skip_spaces(chars, index + 1))
                    .is_some_and(|c| c.is_lowercase()) =>
        {
            index += 1
        }
        Some('.') if chars.get(index + 1) == Some(&'.') && chars.get(index + 2) == Some(&'.') => {
            index += 3
        }
        _ => {}
    }
    skip_spaces(chars, index)
}

fn is_space(c: char) -> bool {
    c.is_whitespace() && c != '\n'
}

fn skip_spaces(chars: &[char], mut index: usize) -> usize {
    while chars.get(index).is_some_and(|&c| is_space(c)) {
        index += 1;
    }
    index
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

fn sentence_start(out: &str) -> bool {
    out.chars()
        .next_back()
        .is_none_or(|last| matches!(last, '.' | '!' | '?' | '\n'))
}

fn needs_space(out: &str) -> bool {
    let mut reversed = out.chars().rev();
    match reversed.next() {
        None | Some('\n' | '(' | '[' | '{' | '“' | '‘') => false,
        Some('"') => reversed
            .next()
            .is_some_and(|before| !before.is_whitespace()),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::Filler;

    const EN: &[&str] = &["um", "umm", "uh", "uhh", "erm", "er", "ah"];
    const FR: &[&str] = &["euh", "heu", "hum"];

    fn apply(text: &str, words: &[&str]) -> String {
        let fillers: Vec<Filler> = words
            .iter()
            .map(|word| Filler {
                word,
                any_case: false,
            })
            .collect();
        super::apply(text, &fillers)
    }

    #[test]
    fn any_case_fillers_match_in_capitals() {
        let fillers = [
            Filler {
                word: "uhm",
                any_case: true,
            },
            Filler {
                word: "um",
                any_case: false,
            },
        ];
        assert_eq!(
            super::apply("UHM this is UM a test", &fillers),
            "This is UM a test"
        );
    }

    #[test]
    fn a_period_the_sentence_carries_on_past_goes_with_the_filler() {
        assert_eq!(
            apply("I think, uh. that's right", EN),
            "I think, that's right"
        );
        assert_eq!(apply("I left, uh. Then I came", EN), "I left. Then I came");
    }

    #[test]
    fn fillers_leave_with_their_commas_and_spaces() {
        assert_eq!(apply("So, um, we should go.", EN), "So, we should go.");
        assert_eq!(
            apply("I think uh we should go.", EN),
            "I think we should go."
        );
        assert_eq!(apply("I think, um.", EN), "I think.");
        assert_eq!(apply("Well umm... maybe", EN), "Well maybe");
        assert_eq!(apply("It was, er, erm, fine", EN), "It was, fine");
        assert_eq!(apply("Done, uh", EN), "Done");
        assert_eq!(apply("(um, aside)", EN), "(aside)");
    }

    #[test]
    fn a_filler_that_started_a_sentence_hands_on_its_capital() {
        assert_eq!(apply("Um, so I think", EN), "So I think");
        assert_eq!(
            apply("Hello. Uh, we left. Ah. Then", EN),
            "Hello. We left. Then"
        );
        assert_eq!(apply("Uh, um, okay", EN), "Okay");
    }

    #[test]
    fn line_breaks_are_kept() {
        assert_eq!(apply("First line.\nUm, second", EN), "First line.\nSecond");
        assert_eq!(apply("one um\ntwo", EN), "one\ntwo");
    }

    #[test]
    fn other_words_are_left_alone() {
        for text in [
            "The umbrella is ahead of the error.",
            "Uhura said uh-huh.",
            "Take him to the ER.",
            "UM is a university.",
            "drum, Ahab, ermine",
            "Plain text, nothing to do.",
            "",
        ] {
            assert_eq!(apply(text, EN), text);
        }
    }

    #[test]
    fn french_fillers_leave_cleanly() {
        assert_eq!(
            apply("Alors, euh, on part demain.", FR),
            "Alors, on part demain."
        );
        assert_eq!(apply("Euh, je pense que oui.", FR), "Je pense que oui.");
        assert_eq!(apply("C'est, heu... compliqué", FR), "C'est, compliqué");
        assert_eq!(apply("Hum. Écoute, ça marche", FR), "Écoute, ça marche");
        assert_eq!(apply("« euh, oui »", FR), "« oui »");
        assert_eq!(apply("« oui euh »", FR), "« oui »");
        assert_eq!(apply("Tu viens euh ?", FR), "Tu viens ?");
        assert_eq!(apply("Do you come uh?", EN), "Do you come?");
    }

    #[test]
    fn french_words_that_contain_fillers_stay() {
        for text in [
            "Il est deux heures, heureusement.",
            "Le humour de l'humain, humide.",
            "Ben, bah, bon, du coup on y va.",
            "Un peu d'heuristique.",
            "Peut-être qu'eux viendront.",
            "HUM est un sigle.",
        ] {
            assert_eq!(apply(text, FR), text);
        }
    }

    #[test]
    fn non_ascii_fillers_match_by_character() {
        assert_eq!(apply("Also äh wir gehen", &["äh"]), "Also wir gehen");
        assert_eq!(apply("Äh, gut", &["äh"]), "Gut");
        assert_eq!(apply("хм, да", &["хм"]), "да");
    }
}
