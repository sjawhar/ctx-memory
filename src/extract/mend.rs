//! Puts back the link marks a quote dropped. The model reads `the [review](https://example.com)` and
//! quotes `the review`, which is not in the text, and asked again it often does the same. Its words
//! are right, so code takes the text's own, link and all, and every quote stays word for word.

use super::given::sources;
use super::verdict::Verdict;
use crate::resolve::{long_enough, plain, quote_holds};
use crate::unit::Unit;

/// Makes each quote of `verdict` that its message holds but for link marks the message's own words.
/// Any other quote stays as it is, for the check to refuse, and so does one too short to count, which
/// a link's target would make long.
pub fn mend(unit: &Unit, verdict: &mut Verdict) {
    let sources = sources(unit);
    let mend = |pointer: &str, quote: &mut String| {
        let Some(source) = sources.get(pointer) else {
            return;
        };
        if long_enough(quote) && !quote_holds(source.text, quote) {
            if let Some(words) = linked(source.text, quote) {
                *quote = words.to_owned();
            }
        }
    };
    for record in &mut verdict.records {
        for evidence in &mut record.evidence {
            mend(&evidence.pointer, &mut evidence.quote);
        }
        if let (Some(pointer), Some(quote)) = (&record.state_pointer, &mut record.state_quote) {
            mend(pointer, quote);
        }
        for change in &mut record.changes {
            mend(&change.pointer, &mut change.quote);
        }
        for row in &mut record.rows {
            mend(&row.pointer, &mut row.quote);
        }
    }
    for new in &mut verdict.new_records {
        for words in &mut new.quotes {
            mend(&words.pointer, &mut words.quote);
        }
    }
}

/// Whether the message's `text` does not hold `quote`, with or without its link marks: a quote
/// [`mend`] leaves for the check to refuse.
#[must_use]
pub fn misquotes(text: &str, quote: &str) -> bool {
    let mended = || long_enough(quote) && linked(text, quote).is_some();
    !(quote_holds(text, quote) || mended())
}

/// The most bytes a link's target is read for.
const TARGET: usize = 2048;

/// The words of `text` that `quote` gives without their link marks, each link whole; none when
/// `text` does not hold them. A quote may keep a link's brackets and leave out its target.
fn linked<'t>(text: &'t str, quote: &str) -> Option<&'t str> {
    let Shown { characters, links } = shown(text, false);
    let found = [false, true].into_iter().find_map(|bare| {
        let words: String = shown(quote, bare)
            .characters
            .iter()
            .map(|shown| shown.read)
            .collect();
        let words: Vec<char> = words.trim().chars().collect();
        if words.is_empty() {
            return None;
        }
        characters.windows(words.len()).find(|window| {
            window
                .iter()
                .zip(&words)
                .all(|(shown, word)| shown.read == *word)
        })
    })?;
    let mut start = found.first()?.start;
    let mut end = found.last()?.end;
    for link in &links {
        if link.open < start && start < link.close {
            start = link.open;
        }
        if link.open < end && end <= link.close {
            end = link.end;
        }
    }
    text.get(start..end)
        .filter(|words| quote_holds(text, words))
}

/// A text as a quote of it is compared, without its link marks, and where its links stand.
struct Shown {
    characters: Vec<Character>,
    links: Vec<Link>,
}

/// One character, and the bytes of the text it was read from.
struct Character {
    read: char,
    start: usize,
    end: usize,
}

/// A link, `[label](target)`: where its `[` and its `]` stand, and where it ends.
struct Link {
    open: usize,
    close: usize,
    end: usize,
}

/// `text` without its links' brackets and targets. `bare` leaves out the brackets round other words
/// too, but not those of a check box, `[x]`.
fn shown(text: &str, bare: bool) -> Shown {
    let mut characters: Vec<Character> = Vec::new();
    let mut links = Vec::new();
    // Where each open bracket stands in the text, and which of `characters` it is.
    let mut opened: Vec<(usize, usize)> = Vec::new();
    let mut left_out = Vec::new();
    let mut read_to = 0;
    for (start, character) in text.char_indices() {
        if start < read_to {
            continue;
        }
        let end = start + character.len_utf8();
        if character == '[' {
            opened.push((start, characters.len()));
        }
        if character == ']' {
            if let Some((open, index)) = opened.pop() {
                if let Some(target) = text.get(end..).and_then(target) {
                    read_to = end + target;
                    links.push(Link {
                        open,
                        close: start,
                        end: read_to,
                    });
                    left_out.push(index);
                    continue;
                }
                let label = characters.get(index + 1..).unwrap_or_default();
                let check_box = match label {
                    [] => true,
                    [mark] => matches!(mark.read, ' ' | 'x'),
                    _ => false,
                };
                if bare && !check_box {
                    left_out.push(index);
                    continue;
                }
            }
        }
        for read in plain(&character.to_string()).chars() {
            let spaced = characters.last().is_some_and(|last| last.read == ' ');
            if read != ' ' || !spaced {
                characters.push(Character { read, start, end });
            }
        }
    }
    left_out.sort_unstable();
    let mut index = 0;
    characters.retain(|_| {
        index += 1;
        left_out.binary_search(&(index - 1)).is_err()
    });
    Shown { characters, links }
}

/// How many bytes the `(target)` at the start of `text` takes; none when it starts with no link's
/// target, which holds no white space.
fn target(text: &str) -> Option<usize> {
    let mut depth = 0_usize;
    for (at, character) in text.char_indices().take_while(|(at, _)| *at < TARGET) {
        match character {
            '(' => depth += 1,
            _ if depth == 0 || character.is_whitespace() => return None,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{linked, quote_holds, target, TARGET};

    const TEXT: &str = "**Order [as asked](https://example.com/a_(b)#c). Take the second.** I\u{2019}d \
                        finish the [three `edits`](https://example.com/1) here [sic] (soon). \
                        - [x] Deploy the [guide](https://example.com/2), step [1](https://example.com/3).";

    #[test]
    fn a_quote_without_its_link_marks_gets_the_text_s_own_words() {
        for (quote, words) in [
            (
                "Order as asked. Take the second.",
                "Order [as asked](https://example.com/a_(b)#c). Take the second.",
            ),
            (
                "I'd finish the [three edits] here",
                "I\u{2019}d finish the [three `edits`](https://example.com/1) here",
            ),
            (
                "finish the three",
                "finish the [three `edits`](https://example.com/1)",
            ),
            (
                "edits here [sic]",
                "[three `edits`](https://example.com/1) here [sic]",
            ),
            (
                "[x] Deploy the guide",
                "[x] Deploy the [guide](https://example.com/2)",
            ),
            (
                "guide, step [1].",
                "[guide](https://example.com/2), step [1](https://example.com/3).",
            ),
        ] {
            assert!(!quote_holds(TEXT, quote), "{quote}: needs no mending");
            assert_eq!(linked(TEXT, quote), Some(words), "{quote}");
            assert!(quote_holds(TEXT, words), "{words}");
        }
    }

    #[test]
    fn a_quote_of_other_words_gets_none() {
        for quote in [
            "Take the third.",
            "finish thethree edits",
            "here sic (soon)",
            "[ ] Deploy the guide",
            "as asked(https://example.com/a_(b)#c)",
            " ",
            "[]",
        ] {
            assert_eq!(linked(TEXT, quote), None, "{quote}");
        }
    }

    #[test]
    fn a_target_is_read_for_so_many_bytes_and_no_more() {
        assert_eq!(target(&format!("({})", "a".repeat(100))), Some(102));
        assert_eq!(target(&format!("({})", "a".repeat(TARGET))), None);
    }
}
