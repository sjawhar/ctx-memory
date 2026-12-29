//! The change `ctx settle` makes to a record's text: its `status`, a line for each settled item
//! at the end of its body, and, for a closed record, each line as a claim in its `quotes`, with
//! every other line as it was. The revisit judge may also set `revisit_by` and add to
//! `tracked_by` ([`Fields`]).

use chrono::NaiveDate;
use serde_json::Value;

use crate::tree::{front_and_body, Doc};

/// A claim a closed record gains in its `quotes`: its closing line, from the item's web address,
/// at tier 3.
pub(super) struct Quote<'a> {
    pub(super) line: &'a str,
    pub(super) source: &'a str,
}

/// The frontmatter fields a change sets beside `status`: a new `revisit_by`, and references
/// `tracked_by` gains, each one it does not list yet added at its end.
#[derive(Default)]
pub(super) struct Fields<'a> {
    pub(super) revisit_by: Option<NaiveDate>,
    pub(super) tracked_by: &'a [String],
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
    revised(document, status, &Fields::default(), quotes, lines)
}

/// [`edited`], with `fields` set too: `revisit_by` replaces the one `revisit_by` line or is
/// added after the other fields, and `tracked_by` gains the references it does not list, in a
/// block list, a flow list on one line or a new block list. `None` as for [`edited`], and when
/// the record has two `revisit_by` or `tracked_by` lines or a `tracked_by` that is no list.
pub(super) fn revised(
    document: &Doc,
    status: &str,
    fields: &Fields<'_>,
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
    if let Some(day) = fields.revisit_by {
        set_revisit_by(&mut front, day)?;
    }
    let added: Vec<&String> = fields
        .tracked_by
        .iter()
        .filter(|reference| !document.front.tracked_by.contains(reference))
        .fold(Vec::new(), |mut kept, reference| {
            if !kept.contains(&reference) {
                kept.push(reference);
            }
            kept
        });
    if !added.is_empty() {
        add_tracked_by(&mut front, &added)?;
    }

    if !quotes.is_empty() {
        add_quotes(&mut front, quotes)?;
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
    let named = expected.as_object_mut()?;
    named.insert("status".to_owned(), Value::String(status.to_owned()));
    if let Some(day) = fields.revisit_by {
        named.insert("revisit_by".to_owned(), Value::String(day.to_string()));
    }
    if !added.is_empty() {
        let list = named
            .entry("tracked_by")
            .or_insert_with(|| Value::Array(Vec::new()));
        if list.is_null() {
            *list = Value::Array(Vec::new());
        }
        let list = list.as_array_mut()?;
        list.extend(
            added
                .iter()
                .map(|reference| Value::String((*reference).clone())),
        );
    }
    if !quotes.is_empty() {
        let list = named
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

/// The index of the one line of `front` that starts `key:`, `None` when there is none, or `Err`
/// when there are two.
fn one_line_of(front: &[String], key: &str) -> Result<Option<usize>, ()> {
    let prefix = format!("{key}:");
    let mut found = front
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with(&prefix))
        .map(|(index, _)| index);
    match (found.next(), found.next()) {
        (_, Some(_)) => Err(()),
        (one, None) => Ok(one),
    }
}

/// Adds each of `quotes` at the end of the `quotes` block list, in its indentation, or as a new
/// block list after the other fields.
fn add_quotes(front: &mut Vec<String>, quotes: &[Quote<'_>]) -> Option<()> {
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
    Some(())
}

/// Sets `revisit_by` to `day`: its one line replaced, or a line added after the other fields.
fn set_revisit_by(front: &mut Vec<String>, day: NaiveDate) -> Option<()> {
    let line = format!("revisit_by: {day}");
    match one_line_of(front, "revisit_by").ok()? {
        Some(index) => *front.get_mut(index)? = line,
        None => front.push(line),
    }
    Some(())
}

/// Adds `added` at the end of `tracked_by`: after its block list's entries in their own
/// indentation, before the `]` of a flow list on its one line, in place of an empty list, or as a
/// new block list after the other fields.
fn add_tracked_by(front: &mut Vec<String>, added: &[&String]) -> Option<()> {
    let quoted: Vec<String> = added
        .iter()
        .map(|reference| yaml_string(reference))
        .collect::<Option<_>>()?;
    let Some(index) = one_line_of(front, "tracked_by").ok()? else {
        front.push("tracked_by:".to_owned());
        front.extend(quoted.iter().map(|reference| format!("  - {reference}")));
        return Some(());
    };
    let value = front.get(index)?["tracked_by:".len()..].trim().to_owned();
    if value.is_empty() {
        let block = front
            .iter()
            .skip(index + 1)
            .take_while(|line| line.starts_with(' ') || line.starts_with('-'))
            .count();
        let indent = match front.get(index + 1..=index + block)?.first() {
            Some(first) if first.trim_start().starts_with("- ") => {
                " ".repeat(first.len() - first.trim_start().len())
            }
            Some(_) => return None,
            None => "  ".to_owned(),
        };
        let at = index + 1 + block;
        let after = front.split_off(at);
        front.extend(
            quoted
                .iter()
                .map(|reference| format!("{indent}- {reference}")),
        );
        front.extend(after);
    } else if value.replace(' ', "") == "[]" {
        "tracked_by:".clone_into(front.get_mut(index)?);
        let after = front.split_off(index + 1);
        front.extend(quoted.iter().map(|reference| format!("  - {reference}")));
        front.extend(after);
    } else if value.starts_with('[') && value.ends_with(']') {
        let inner = value[1..value.len() - 1].trim_end();
        *front.get_mut(index)? = format!("tracked_by: [{inner}, {}]", quoted.join(", "));
    } else {
        return None;
    }
    Some(())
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

    use super::{Doc, Fields, Quote};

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

    /// [`super::revised`] of the record whose text is `text`, with `revisit_by` and `tracked_by`.
    fn revised(text: &str, revisit_by: Option<&str>, tracked_by: &[&str]) -> Option<String> {
        let document = Doc::from_text(PathBuf::from("questions/a.md"), text.to_owned());
        let tracked_by: Vec<String> = tracked_by.iter().map(|one| (*one).to_owned()).collect();
        let fields = Fields {
            revisit_by: revisit_by.map(|day| day.parse().unwrap_or_default()),
            tracked_by: &tracked_by,
        };
        super::revised(
            &document,
            "open",
            &fields,
            &[],
            &["Revisited: noted.".to_owned()],
        )
    }

    /// `revisit_by` replaces its one line, or is added after the other fields.
    #[test]
    fn revisit_by_replaces_its_line_or_is_added() {
        assert_eq!(
            revised("---\ntype: question\nstatus: open\nrevisit_by: 2026-11-01\nowner: Ada\n---\nAsked.\n", Some("2027-01-15"), &[]).as_deref(),
            Some("---\ntype: question\nstatus: open\nrevisit_by: 2027-01-15\nowner: Ada\n---\nAsked.\n\nRevisited: noted.\n")
        );
        assert_eq!(
            revised("---\ntype: question\nstatus: open\n---\nAsked.\n", Some("2027-01-15"), &[]).as_deref(),
            Some("---\ntype: question\nstatus: open\nrevisit_by: 2027-01-15\n---\nAsked.\n\nRevisited: noted.\n")
        );
        assert_eq!(
            revised("---\ntype: question\nstatus: open\nrevisit_by: 2026-11-01\nrevisit_by: 2026-11-02\n---\nTwo.\n", Some("2027-01-15"), &[]),
            None
        );
    }

    /// `tracked_by` gains each reference it does not list, in the list's own form: a block list in
    /// its indentation, a flow list on one line, an empty list, or none at all; one it lists
    /// already is not added again, and a `tracked_by` that is no list is left.
    #[test]
    fn tracked_by_gains_the_references_it_does_not_list() {
        let cases = [
            (
                "---\ntype: question\nstatus: open\ntracked_by:\n  - ACME-1\nowner: Ada\n---\nAsked.\n",
                "---\ntype: question\nstatus: open\ntracked_by:\n  - ACME-1\n  - \"ACME-2\"\nowner: Ada\n---\nAsked.\n\nRevisited: noted.\n",
            ),
            (
                "---\ntype: question\nstatus: open\ntracked_by:\n- ACME-1\n---\nAsked.\n",
                "---\ntype: question\nstatus: open\ntracked_by:\n- ACME-1\n- \"ACME-2\"\n---\nAsked.\n\nRevisited: noted.\n",
            ),
            (
                "---\ntype: question\nstatus: open\ntracked_by: [ACME-1]\n---\nAsked.\n",
                "---\ntype: question\nstatus: open\ntracked_by: [ACME-1, \"ACME-2\"]\n---\nAsked.\n\nRevisited: noted.\n",
            ),
            (
                "---\ntype: question\nstatus: open\ntracked_by: []\n---\nAsked.\n",
                "---\ntype: question\nstatus: open\ntracked_by:\n  - \"ACME-1\"\n  - \"ACME-2\"\n---\nAsked.\n\nRevisited: noted.\n",
            ),
            (
                "---\ntype: question\nstatus: open\n---\nAsked.\n",
                "---\ntype: question\nstatus: open\ntracked_by:\n  - \"ACME-1\"\n  - \"ACME-2\"\n---\nAsked.\n\nRevisited: noted.\n",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(
                revised(text, None, &["ACME-1", "ACME-2"]).as_deref(),
                Some(expected),
                "{text}"
            );
        }
        assert_eq!(
            revised(
                "---\ntype: question\nstatus: open\ntracked_by: ACME-1\n---\nA scalar.\n",
                None,
                &["ACME-2"]
            ),
            None
        );
    }
}
