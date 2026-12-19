//! The change `ctx settle` makes to a record's text: its `status`, a line for each settled item
//! at the end of its body, and, for a closed record, each line as a claim in its `quotes`, with
//! every other line as it was.

use serde_json::Value;

use crate::tree::{front_and_body, Doc};

/// A claim a closed record gains in its `quotes`: its closing line, from the item's web address,
/// at tier 3.
pub(super) struct Quote<'a> {
    pub(super) line: &'a str,
    pub(super) source: &'a str,
}

/// `document`'s text with its frontmatter's `status` set to `status`, each of `quotes` added to
/// the end of its `quotes` list, and each of `lines` added to the end of its body as a paragraph
/// of its own, with every other line as it was. `None` when its frontmatter cannot be changed so
/// in place: it has no frontmatter or one that does not parse, a byte-order mark or a carriage
/// return, no one `status` line or `quotes` block list in the form this writes, or the changed
/// frontmatter does not read as the old one but for those changes.
pub(super) fn edited(
    document: &Doc,
    status: &str,
    quotes: &[Quote<'_>],
    lines: &[String],
) -> Option<String> {
    let text = document.raw.as_str();
    if text.starts_with('\u{feff}') || text.contains('\r') {
        return None;
    }
    let (front, body) = front_and_body(text)?;
    let mut front: Vec<String> = front.lines().map(str::to_owned).collect();

    let status_lines: Vec<usize> = front
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("status:"))
        .map(|(index, _)| index)
        .collect();
    let [status_line] = status_lines[..] else {
        return None;
    };
    *front.get_mut(status_line)? = format!("status: {status}");

    if !quotes.is_empty() {
        let mut entries = Vec::new();
        let opening = front.iter().position(|line| line.starts_with("quotes:"));
        let (at, indent) = if let Some(opening) = opening {
            if front.get(opening)?.trim_end() != "quotes:" {
                return None;
            }
            let block = front
                .iter()
                .skip(opening + 1)
                .take_while(|line| line.starts_with(' ') || line.starts_with('-'))
                .count();
            let first = front.get(opening + 1..=opening + block)?.first()?;
            let indent = first.len() - first.trim_start().len();
            if !first.trim_start().starts_with("- ") {
                return None;
            }
            (opening + 1 + block, " ".repeat(indent))
        } else {
            front.push("quotes:".to_owned());
            (front.len(), "  ".to_owned())
        };
        for quote in quotes {
            entries.push(format!("{indent}- quote: {}", yaml_string(quote.line)?));
            entries.push(format!("{indent}  source: {}", yaml_string(quote.source)?));
            entries.push(format!("{indent}  tier: 3"));
        }
        let after = front.split_off(at);
        front.extend(entries);
        front.extend(after);
    }

    let mut changed = String::with_capacity(text.len() + 256);
    changed.push_str("---\n");
    for line in &front {
        changed.push_str(line);
        changed.push('\n');
    }
    changed.push_str("---\n");
    let body = body.trim_end_matches('\n');
    changed.push_str(body);
    for (index, line) in lines.iter().enumerate() {
        if index > 0 || !body.trim().is_empty() {
            changed.push_str("\n\n");
        }
        changed.push_str(line);
    }
    changed.push('\n');

    // The changed frontmatter must read as the old one with only these changes.
    let mut expected = frontmatter(document)?;
    let fields = expected.as_object_mut()?;
    fields.insert("status".to_owned(), Value::String(status.to_owned()));
    if !quotes.is_empty() {
        let list = fields
            .entry("quotes")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()?;
        for quote in quotes {
            list.push(serde_json::json!({"quote": quote.line, "source": quote.source, "tier": 3}));
        }
    }
    let changed_document = Doc::from_text(document.rel.clone(), changed);
    (frontmatter(&changed_document)? == expected).then_some(changed_document.raw)
}

/// `text` as a YAML double-quoted scalar: JSON's string form, which YAML reads the same.
fn yaml_string(text: &str) -> Option<String> {
    serde_json::to_string(text).ok()
}

/// A record's frontmatter as JSON, as the tree reads it; `None` when it does not parse.
fn frontmatter(document: &Doc) -> Option<Value> {
    if document.front_error.is_some() {
        return None;
    }
    document.frontmatter_json().ok()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Doc, Quote};

    const LINE: &str = "Closed by state: ACME-1 is merged (read 2026-12-19)";
    const SOURCE: &str = "https://tracker.example/ACME-1";

    fn quote() -> [Quote<'static>; 1] {
        [Quote {
            line: LINE,
            source: SOURCE,
        }]
    }

    fn line() -> [String; 1] {
        [LINE.to_owned()]
    }

    /// [`super::edited`] of the record whose text is `text`.
    fn edited(text: &str, status: &str, quotes: &[Quote<'_>], lines: &[String]) -> Option<String> {
        let document = Doc::from_text(PathBuf::from("commitments/a.md"), text.to_owned());
        super::edited(&document, status, quotes, lines)
    }

    /// A record with no `quotes` gains a list holding the new claim, after every other field.
    #[test]
    fn a_record_with_a_single_quote_gains_a_quotes_list() {
        let text = "---\ntype: commitment\nstatus: open\nquote: \"I will.\"\nsource: a call\ntier: 3\n---\nTracked by ACME-1.\n";
        assert_eq!(
            edited(text, "completed", &quote(), &line()).as_deref(),
            Some(
                "---\ntype: commitment\nstatus: completed\nquote: \"I will.\"\nsource: a call\ntier: 3\n\
                 quotes:\n  - quote: \"Closed by state: ACME-1 is merged (read 2026-12-19)\"\n    \
                 source: \"https://tracker.example/ACME-1\"\n    tier: 3\n---\nTracked by ACME-1.\n\n\
                 Closed by state: ACME-1 is merged (read 2026-12-19)\n"
            )
        );
    }

    /// The claim joins a `quotes` list at the end, in the list's own indentation, whether its
    /// entries are indented under the key or start at the margin, and fields after it stay.
    #[test]
    fn the_claim_joins_a_quotes_list_in_its_own_indentation() {
        for indent in ["", "  "] {
            let text = format!(
                "---\ntype: question\nstatus: open\nquotes:\n{indent}- quote: \"Which first?\"\n{indent}  source: a call\n{indent}  tier: 3\nowner: Ada\n---\nAsked.\n"
            );
            let changed = edited(&text, "answered", &quote(), &line());
            assert_eq!(
                changed,
                Some(format!(
                    "---\ntype: question\nstatus: answered\nquotes:\n{indent}- quote: \"Which first?\"\n{indent}  source: a call\n{indent}  tier: 3\n\
                     {indent}- quote: \"{LINE}\"\n{indent}  source: \"{SOURCE}\"\n{indent}  tier: 3\nowner: Ada\n---\nAsked.\n\n{LINE}\n"
                ))
            );
        }
    }

    /// A frontmatter this cannot change in place is left: no `status` line, two of them, a
    /// `quotes` written as a flow list, none at all, carriage returns, or a byte-order mark.
    #[test]
    fn a_frontmatter_it_cannot_change_in_place_is_left() {
        for text in [
            "---\ntype: commitment\n---\nNo status.\n",
            "---\ntype: commitment\nstatus: open\nstatus: open\n---\nTwo.\n",
            "---\ntype: commitment\nstatus: open\nquotes: [{quote: a, source: b, tier: 3}]\n---\nFlow.\n",
            "No frontmatter at all.\n",
            "---\r\ntype: commitment\r\nstatus: open\r\n---\r\nCarriage returns.\r\n",
            "\u{feff}---\ntype: commitment\nstatus: open\n---\nA byte-order mark.\n",
        ] {
            assert_eq!(edited(text, "completed", &quote(), &line()), None, "{text}");
        }
    }

    /// A meeting changes its status and gains its line, and nothing else.
    #[test]
    fn a_meeting_changes_only_its_status_and_gains_its_line() {
        let text = "---\ntype: meeting\nstatus: scheduled\ndate: 2026-11-18\n---\n";
        assert_eq!(
            edited(text, "unconfirmed", &[], &["Date passed.".to_owned()]).as_deref(),
            Some("---\ntype: meeting\nstatus: unconfirmed\ndate: 2026-11-18\n---\nDate passed.\n")
        );
    }
}
