use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

use serde::Serialize;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::tree::{parse_front, yaml_options, Front, QuoteEntry};

const MAX_LINE_SWAP_ATTEMPTS: usize = 32;

/// The work one settlement did. Tests count it to show that the settlement stays linear in
/// the record, without timing the machine.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
struct Work {
    /// Quotes deduplication looked at.
    keys: usize,
    /// Lines [`keep_lines`] matched or stored by their normalized form.
    lines: usize,
    /// Comparisons of one [`Key`] with another.
    comparisons: usize,
    /// Whole frontmatters parsed.
    parses: usize,
}

#[cfg(test)]
thread_local! {
    static WORK: std::cell::Cell<Work> = const {
        std::cell::Cell::new(Work { keys: 0, lines: 0, comparisons: 0, parses: 0 })
    };
}

/// Adds to this thread's [`Work`].
#[cfg(test)]
fn tally(add: impl FnOnce(&mut Work)) {
    WORK.with(|work| {
        let mut now = work.get();
        add(&mut now);
        work.set(now);
    });
}

/// What settlement looks up by equality: a quote's serialized form, or a line's normalized form.
struct Key(String);

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(test)]
        tally(|work| work.comparisons += 1);
        self.0 == other.0
    }
}

impl Eq for Key {}

impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

/// Parses a frontmatter as a YAML value.
fn parse_value(front: &str) -> Option<Value> {
    #[cfg(test)]
    tally(|work| work.parses += 1);
    serde_saphyr::from_str_with_options(front, yaml_options()).ok()
}

/// Parses a frontmatter as the typed view the tree reads.
fn parse_typed(front: &str) -> Option<Front> {
    #[cfg(test)]
    tally(|work| work.parses += 1);
    parse_front(front).ok()
}

pub(super) struct Settled<'a> {
    pub text: Cow<'a, str>,
    pub kept: Vec<&'static str>,
}

pub(super) fn settle<'a>(stored: &str, sent: &'a str) -> Settled<'a> {
    let unchanged = || Settled {
        text: Cow::Borrowed(sent),
        kept: Vec::new(),
    };
    if stored == sent {
        return unchanged();
    }
    let (Some((stored_front, stored_body)), Some((sent_front, sent_body))) =
        (parts(stored), parts(sent))
    else {
        return unchanged();
    };
    let Some(old) = parse_value(stored_front) else {
        return unchanged();
    };
    let Some(new) = parsed_sent_frontmatter(stored_front, sent_front, &old) else {
        return unchanged();
    };
    let floats = has_float(&old) || has_float(&new);
    // Float parsing can collapse distinct numbers, so it cannot prove equivalence.
    if !floats
        && equivalent_frontmatter(&old, &new)
        && stored_body.nfc().eq(sent_body.nfc())
        && (stored_front == sent_front || equivalent_typed_frontmatter(stored_front, sent_front))
    {
        return Settled {
            text: Cow::Owned(stored.to_owned()),
            kept: vec!["equivalent"],
        };
    }
    let old_front_end = stored.len() - stored_body.len();
    let new_front_end = sent.len() - sent_body.len();
    let (mut front, mut front_kept) =
        keep_lines(&stored[..old_front_end], &sent[..new_front_end], true);
    // An apparent escape can be literal in YAML, so check the whole parsed value.
    if front_kept {
        let Ok(sent_json) = serde_json::to_string(&new) else {
            return unchanged();
        };
        if !same_frontmatter(&front, &sent_json) {
            let (safe, kept) = safe_frontmatter(&front, &sent[..new_front_end], &sent_json);
            front = Cow::Owned(safe);
            front_kept = kept;
        }
    }
    let (body, body_kept) = keep_lines(stored_body, sent_body, false);
    if !front_kept && !body_kept {
        return unchanged();
    }
    let text = format!("{front}{body}");
    let kept = if text == stored {
        vec!["equivalent"]
    } else {
        vec!["unicode-spelling"]
    };
    Settled {
        text: Cow::Owned(text),
        kept,
    }
}

fn parsed_sent_frontmatter<'a>(
    stored_front: &str,
    sent_front: &str,
    old: &'a Value,
) -> Option<Cow<'a, Value>> {
    if stored_front == sent_front {
        Some(Cow::Borrowed(old))
    } else {
        parse_value(sent_front).map(Cow::Owned)
    }
}

fn safe_frontmatter(candidate: &str, sent: &str, sent_json: &str) -> (String, bool) {
    let mut lines: Vec<&str> = sent.split_inclusive('\n').collect();
    let mut kept = false;
    let mut attempts = 0;
    for (index, replacement) in candidate.split_inclusive('\n').enumerate() {
        let Some(original) = lines.get(index).copied() else {
            break;
        };
        if replacement == original {
            continue;
        }
        // Bound whole-document reparses under the tree lock; later lines stay as sent.
        if attempts == MAX_LINE_SWAP_ATTEMPTS {
            break;
        }
        attempts += 1;
        if let Some(line) = lines.get_mut(index) {
            *line = replacement;
        }
        if same_frontmatter(&lines.concat(), sent_json) {
            kept = true;
        } else if let Some(line) = lines.get_mut(index) {
            *line = original;
        }
    }
    (lines.concat(), kept)
}

fn same_frontmatter(candidate: &str, sent_json: &str) -> bool {
    let Some((front, _)) = parts(candidate) else {
        return false;
    };
    let Some(candidate) = parse_value(front) else {
        return false;
    };
    let Ok(candidate) = serde_json::to_string(&candidate) else {
        return false;
    };
    candidate.nfc().eq(sent_json.nfc())
}

fn parts(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let front = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    let mut offset = 0;
    for line in front.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some((&front[..offset], &front[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn has_float(value: &Value) -> bool {
    match value {
        Value::Number(number) => !number.is_u64() && !number.is_i64(),
        Value::Array(items) => items.iter().any(has_float),
        Value::Object(fields) => fields.values().any(has_float),
        _ => false,
    }
}

fn equivalent_typed_frontmatter(stored: &str, sent: &str) -> bool {
    let (Some(mut stored), Some(mut sent)) = (parse_typed(stored), parse_typed(sent)) else {
        return false;
    };
    deduplicate_typed_quotes(&mut stored.quotes);
    deduplicate_typed_quotes(&mut sent.quotes);
    stored == sent
}

fn deduplicate_typed_quotes(quotes: &mut Vec<QuoteEntry>) {
    if quotes.len() < 2 {
        return;
    }
    let mut seen = HashSet::with_capacity(quotes.len());
    quotes.retain(|quote| first_occurrence(&mut seen, quote));
}

fn equivalent_frontmatter(old: &Value, new: &Value) -> bool {
    if old == new {
        return true;
    }
    let (Some(old), Some(new)) = (old.as_object(), new.as_object()) else {
        return false;
    };
    old.len() == new.len()
        && old.iter().all(|(key, value)| {
            let Some(other) = new.get(key) else {
                return false;
            };
            if key == "quotes" {
                if let (Some(left), Some(right)) = (value.as_array(), other.as_array()) {
                    return unique_quotes(left) == unique_quotes(right);
                }
            }
            value == other
        })
}

fn unique_quotes(quotes: &[Value]) -> Vec<&Value> {
    let mut seen = HashSet::with_capacity(quotes.len());
    quotes
        .iter()
        .filter(|quote| first_occurrence(&mut seen, *quote))
        .collect()
}

fn first_occurrence<T: Serialize + ?Sized>(seen: &mut HashSet<Key>, value: &T) -> bool {
    #[cfg(test)]
    tally(|work| work.keys += 1);
    match serde_json::to_string(value) {
        Ok(key) => seen.insert(Key(key)),
        Err(_) => true,
    }
}

fn keep_lines<'a>(stored: &str, sent: &'a str, front: bool) -> (Cow<'a, str>, bool) {
    if stored == sent {
        return (Cow::Borrowed(sent), false);
    }
    let mut old: HashMap<Key, VecDeque<&str>> = HashMap::new();
    for line in stored.split_inclusive('\n') {
        old.entry(line_key(line, front))
            .or_default()
            .push_back(line);
    }
    let mut text = String::with_capacity(sent.len());
    let mut kept = false;
    for line in sent.split_inclusive('\n') {
        if let Some(original) = old
            .get_mut(&line_key(line, front))
            .and_then(VecDeque::pop_front)
        {
            text.push_str(original);
            kept |= original != line;
        } else {
            text.push_str(line);
        }
    }
    (Cow::Owned(text), kept)
}

/// The key [`keep_lines`] matches `line` by.
fn line_key(line: &str, front: bool) -> Key {
    #[cfg(test)]
    tally(|work| work.lines += 1);
    Key(normalized_line(line, front))
}

fn normalized_line(line: &str, front: bool) -> String {
    if !front {
        return line.nfc().collect();
    }
    let mut output = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut quoted = false;
    let mut single_quoted = false;
    while let Some(c) = chars.next() {
        if c == '\'' && !quoted {
            single_quoted = !single_quoted;
            output.push(c);
        } else if c == '"' && !single_quoted {
            quoted = !quoted;
            output.push(c);
        } else if c == '\\' && quoted {
            let Some(next) = chars.next() else {
                output.push(c);
                break;
            };
            let count = match next {
                'u' => 4,
                'U' => 8,
                _ => 0,
            };
            if count == 0 {
                output.push(c);
                output.push(next);
                continue;
            }
            let digits: String = chars.by_ref().take(count).collect();
            if digits.len() == count {
                if let Ok(value) = u32::from_str_radix(&digits, 16) {
                    if let Some(decoded) = char::from_u32(value) {
                        output.push(decoded);
                        continue;
                    }
                }
            }
            output.push(c);
            output.push(next);
            output.push_str(&digits);
        } else {
            output.push(c);
        }
    }
    output.nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::{
        keep_lines, parsed_sent_frontmatter, settle, Settled, Work, MAX_LINE_SWAP_ATTEMPTS, WORK,
    };
    use serde_json::json;
    use std::borrow::Cow;

    #[test]
    fn identical_frontmatter_reuses_the_parsed_value() {
        let old = json!({"value": 1});
        let same = parsed_sent_frontmatter("value: 1", "value: 1", &old);
        assert!(matches!(same, Some(Cow::Borrowed(value)) if std::ptr::eq(value, &raw const old)));
        let different = parsed_sent_frontmatter("value: 1", "value: 2", &old);
        assert!(matches!(different, Some(Cow::Owned(value)) if value == json!({"value": 2})));
    }

    #[test]
    fn identical_lines_are_borrowed_without_normalizing() {
        for front in [false, true] {
            let sent = "cafe\u{301}\nnext\n";
            let (text, kept) = keep_lines(sent, sent, front);
            assert!(matches!(text, Cow::Borrowed(_)));
            assert_eq!(text.as_ptr(), sent.as_ptr());
            assert!(!kept);
        }
    }

    #[test]
    fn changed_lines_still_keep_the_stored_spelling() {
        let (text, kept) = keep_lines("café\n", "cafe\u{301}\n", false);
        assert!(matches!(text, Cow::Owned(_)));
        assert_eq!(text, "café\n");
        assert!(kept);
    }

    const STORED: &str = "---\nstatus: open\nquotes:\n  - quote: \"aren\\u2019t blocked\"\n    source: echo:x/1\n---\nBody\n";
    const SENT: &str = "---\nstatus: open\nquotes:\n  - quote: \"aren’t blocked\"\n    source: echo:x/1\n---\nBody\n";

    #[test]
    fn a_unicode_escape_in_a_single_quoted_scalar_is_literal() {
        let stored = "---\nvalue: '\"aren\\u2019t\"'\n---\nold\n";
        let sent = "---\nvalue: '\"aren’t\"'\n---\nnew\n";
        assert_eq!(settle(stored, sent).text, sent);
    }

    #[test]
    fn a_unicode_escape_in_a_block_scalar_is_literal() {
        let stored = "---\nvalue: |\n  \"aren\\u2019t\"\n---\nold\n";
        let sent = "---\nvalue: |\n  \"aren’t\"\n---\nnew\n";
        assert_eq!(settle(stored, sent).text, sent);
    }

    #[test]
    fn a_literal_escape_does_not_prevent_keeping_another_line() {
        let stored = "---\ntitle: \"aren\\u2019t\"\nvalue: |\n  \"aren\\u2019t\"\n---\nold\n";
        let sent = "---\ntitle: \"aren’t\"\nvalue: |\n  \"aren’t\"\n---\nnew\n";
        let result = settle(stored, sent);
        assert_eq!(
            result.text,
            "---\ntitle: \"aren\\u2019t\"\nvalue: |\n  \"aren’t\"\n---\nnew\n"
        );
        assert_eq!(result.kept, ["unicode-spelling"]);
    }

    #[test]
    fn settle_keeps_the_stored_spelling_of_a_yaml_unicode_escape() {
        let sent = SENT.replace(
            "---\nBody",
            "  - quote: new\n    source: echo:x/2\n---\nBody",
        );
        let result = settle(STORED, &sent);
        assert!(result.text.contains("quote: \"aren\\u2019t blocked\""));
        assert!(result.text.contains("source: echo:x/2"));
        assert_eq!(result.kept, ["unicode-spelling"]);
    }

    #[test]
    fn a_put_whose_frontmatter_parses_the_same_writes_nothing() {
        let sent = "---\nquotes:\n  - source: echo:x/1\n    quote: 'aren’t blocked'\nstatus: 'open'\n---\nBody\n";
        let result = settle(STORED, sent);
        assert_eq!(result.text, STORED);
        assert_eq!(result.kept, ["equivalent"]);
    }

    #[test]
    fn a_put_that_repeats_a_quote_entry_already_present_writes_nothing() {
        let sent = SENT.replace(
            "---\nBody",
            "  - quote: \"aren’t blocked\"\n    source: echo:x/1\n---\nBody",
        );
        assert_eq!(settle(STORED, &sent).text, STORED);
    }

    /// How many quotes [`many_quote_entries`] writes.
    const MANY: usize = 20_000;

    fn many_quote_entries() -> Result<String, std::fmt::Error> {
        use std::fmt::Write as _;
        let mut quotes = String::new();
        for index in 0..MANY {
            write!(&mut quotes, "  - quote: \"statement with a shared repeated prefix {index:05}\"\n    source: \"echo:x/{index:05}\"\n")?;
        }
        Ok(quotes)
    }

    /// Settles `stored` against `sent`, with the work this thread counted while it did.
    fn counted<'a>(stored: &str, sent: &'a str) -> (Settled<'a>, Work) {
        WORK.with(|work| work.set(Work::default()));
        let settled = settle(stored, sent);
        let work = WORK.with(std::cell::Cell::get);
        eprintln!("settlement work: {work:?}");
        (settled, work)
    }

    /// Asserts that the settlement compared each quote key or line key with another only a
    /// few times. A hash table compares two keys only when they are equal or seven bits of
    /// their hashes match, about one unequal key in 128, so these tests average under two
    /// comparisons a key; four leaves a margin random hashes cannot reach. A scan of the keys
    /// seen so far would compare each with every earlier one: thousands a key here.
    fn assert_linear(work: Work) {
        assert!(
            work.comparisons <= 4 * (work.keys + work.lines),
            "{} comparisons for {} quote keys and {} line keys: {work:?}",
            work.comparisons,
            work.keys,
            work.lines
        );
    }

    #[test]
    fn many_quotes_with_a_status_change_are_bounded() -> Result<(), std::fmt::Error> {
        let quotes = many_quote_entries()?;
        let stored = format!("---\nquotes:\n{quotes}status: open\n---\nBody\n");
        let sent = format!("---\nquotes:\n{quotes}status: closed\n---\nBody\n");
        let (result, work) = counted(&stored, &sent);
        assert_eq!(result.text, sent);
        // Each side's quotes are deduplicated, and each side's frontmatter lines (two per
        // quote, the `---` lines, `quotes:` and `status:`) matched by their normalized form.
        assert_eq!(work.keys, 2 * MANY, "{work:?}");
        assert_eq!(work.lines, 2 * (2 * MANY + 4), "{work:?}");
        assert_linear(work);
        // Each side's frontmatter is parsed once.
        assert_eq!(work.parses, 2, "{work:?}");
        Ok(())
    }

    #[test]
    fn many_quotes_with_reordered_keys_are_bounded() -> Result<(), std::fmt::Error> {
        let quotes = many_quote_entries()?;
        let stored = format!("---\nstatus: open\nquotes:\n{quotes}---\nBody\n");
        let sent = format!("---\nquotes:\n{quotes}status: open\n---\nBody\n");
        let (result, work) = counted(&stored, &sent);
        assert_eq!(result.text, stored);
        assert_eq!(result.kept, ["equivalent"]);
        // Each side's typed quotes are deduplicated.
        assert_eq!(work.keys, 2 * MANY, "{work:?}");
        assert_eq!(work.lines, 0, "{work:?}");
        assert_linear(work);
        // Each side's frontmatter is parsed once as a value and once as its typed view.
        assert_eq!(work.parses, 4, "{work:?}");
        Ok(())
    }

    #[test]
    fn duplicate_quotes_keep_their_first_seen_order() {
        let stored = "---\nstatus: open\nquotes:\n  - quote: alpha\n    source: echo:x/1\n  - quote: beta\n    source: echo:x/2\n  - source: echo:x/1\n    quote: alpha\n---\nBody\n";
        let sent = "---\nquotes:\n  - quote: alpha\n    source: echo:x/1\n  - quote: beta\n    source: echo:x/2\nstatus: open\n---\nBody\n";
        let reversed = "---\nquotes:\n  - quote: beta\n    source: echo:x/2\n  - quote: alpha\n    source: echo:x/1\nstatus: open\n---\nBody\n";
        assert_eq!(settle(stored, sent).text, stored);
        assert_eq!(settle(stored, reversed).text, reversed);
    }

    #[test]
    fn an_nfc_equal_body_writes_nothing() {
        let stored = "---\nstatus: open\n---\ncafé\n";
        let sent = "---\nstatus: open\n---\ncafe\u{301}\n";
        assert_eq!(settle(stored, sent).text, stored);
    }

    #[test]
    fn numeric_spellings_in_text_fields_are_written_in_both_directions() {
        let pairs = [
            ("title", "+1", "1"),
            ("title", "0x10", "16"),
            ("title", "0o10", "8"),
            ("title", "1_000", "1000"),
            ("title", "-0", "0"),
            ("quote", "+1", "1"),
        ];
        let mut dropped = Vec::new();
        for (field, first, second) in pairs {
            for (before, after) in [(first, second), (second, first)] {
                let stored = format!("---\n{field}: {before}\n---\nBody\n");
                let sent = format!("---\n{field}: {after}\n---\nBody\n");
                if settle(&stored, &sent).text != sent {
                    dropped.push(format!("{field}: {before} -> {after}"));
                }
            }
        }
        assert!(dropped.is_empty(), "dropped text changes: {dropped:?}");
    }

    #[test]
    fn a_large_block_scalar_has_bounded_reparses() {
        let stored = format!(
            "---\nvalue: |\n{}---\nBody\n",
            "  \"\\u2019\"\n".repeat(16_000)
        );
        let sent = format!("---\nvalue: |\n{}---\nBody\n", "  \"’\"\n".repeat(16_000));
        let (result, work) = counted(&stored, &sent);
        assert_eq!(result.text, sent);
        // Each side's 16,003 frontmatter lines are matched by their normalized form.
        assert_eq!(work.lines, 2 * 16_003, "{work:?}");
        assert_eq!(work.keys, 0, "{work:?}");
        assert_linear(work);
        // Each side is parsed once, the kept spelling once, and each line swap tried reparses
        // the whole frontmatter: at most MAX_LINE_SWAP_ATTEMPTS of the 16,000 lines.
        assert_eq!(work.parses, 3 + MAX_LINE_SWAP_ATTEMPTS, "{work:?}");
    }

    #[test]
    fn swaps_after_the_attempt_limit_keep_the_submitted_spelling() {
        let stored = format!(
            "---\nvalue: |\n{}title: \"aren\\u2019t\"\n---\nBody\n",
            "  \"\\u2019\"\n".repeat(33)
        );
        let sent = format!(
            "---\nvalue: |\n{}title: \"aren’t\"\n---\nBody\n",
            "  \"’\"\n".repeat(33)
        );
        let result = settle(&stored, &sent);
        assert_eq!(result.text, sent);
        assert_eq!(result.kept, [] as [&str; 0]);
    }

    #[test]
    fn distinct_large_numeric_values_are_written() {
        let first = "---\nvalue: 100000000000000000001\n---\nBody\n";
        let second = "---\nvalue: 100000000000000000000\n---\nBody\n";
        assert_eq!(settle(first, second).text, second);
        assert_eq!(settle(second, first).text, first);
    }

    #[test]
    fn signed_zero_change_is_written() {
        let first = "---\nvalue: 0.0\n---\nBody\n";
        let second = "---\nvalue: -0.0\n---\nBody\n";
        assert_eq!(settle(first, second).text, second);
        assert_eq!(settle(second, first).text, first);
    }

    #[test]
    fn a_float_record_with_only_an_escape_respelling_is_equivalent() {
        let stored = "---\nvalue: 1.5\ntitle: \"aren\\u2019t\"\n---\nBody\n";
        let sent = "---\nvalue: 1.5\ntitle: \"aren’t\"\n---\nBody\n";
        let result = settle(stored, sent);
        assert_eq!(result.text, stored);
        assert_eq!(result.kept, ["equivalent"]);
    }

    #[test]
    fn a_changed_float_record_keeps_its_stored_escape() {
        let stored = "---\nvalue: 1.5\ntitle: \"aren\\u2019t\"\n---\nBody\n";
        let sent = "---\nvalue: 1.5\ntitle: \"aren’t\"\n---\nBody\nNew fact.\n";
        let result = settle(stored, sent);
        assert_eq!(result.text, format!("{stored}New fact.\n"));
        assert_eq!(result.kept, ["unicode-spelling"]);
    }

    #[test]
    fn an_nfc_equal_frontmatter_is_labelled_equivalent() {
        let stored = "---\ntitle: café\n---\nBody\n";
        let sent = "---\ntitle: cafe\u{301}\n---\nBody\n";
        let result = settle(stored, sent);
        assert_eq!(result.text, stored);
        assert_eq!(result.kept, ["equivalent"]);
    }

    #[test]
    fn an_unchanged_put_borrows_its_input() {
        let result = settle(STORED, STORED);
        assert_eq!(result.text.as_ptr(), STORED.as_ptr());
    }

    #[test]
    fn a_one_letter_change_in_a_quote_is_written() {
        let sent = STORED.replace("blocked", "blocks");
        assert_eq!(settle(STORED, &sent).text, sent);
    }

    #[test]
    fn a_new_quote_from_an_already_cited_source_is_written() {
        let sent = STORED.replace(
            "---\nBody",
            "  - quote: new\n    source: echo:x/1\n---\nBody",
        );
        assert_eq!(settle(STORED, &sent).text, sent);
    }

    #[test]
    fn a_status_change_with_an_already_cited_source_is_written() {
        let sent = STORED.replace("status: open", "status: closed");
        assert_eq!(settle(STORED, &sent).text, sent);
    }

    #[test]
    fn a_body_escape_is_text_not_spelling() {
        let stored = "---\nstatus: open\n---\naren\\u2019t\n";
        let sent = "---\nstatus: open\n---\naren’t\n";
        assert_eq!(settle(stored, sent).text, sent);
    }

    #[test]
    fn an_unparsable_frontmatter_is_written_as_sent() {
        let sent = "---\nstatus: [\n---\naren’t\n";
        assert_eq!(settle(STORED, sent).text, sent);
    }
}
