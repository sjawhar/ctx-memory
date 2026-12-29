//! The edits to a record's text: its frontmatter, edited line by line so every field the edit
//! does not set keeps its bytes, and its body, which gets row outcomes, row links and
//! `## Changes` lines.

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::Value;

use super::{CitedSource, Edit, RowWrite, TieredQuote};
use crate::tree::parse_yaml;
use crate::unit::joins::normalized as one_line;
use crate::unit::meeting::{cell_outcome, numbered_outcome, row_lines, RowKind};

/// The fields written as plain YAML rather than quoted: an enum, or a date.
const PLAIN: &[&str] = &["type", "status", "due", "revisit_by", "date", "as_of"];

/// A YAML scalar: plain for an enum or a date, the literal `unassigned` and a number, and
/// double-quoted otherwise, which YAML reads as JSON writes it.
fn scalar(name: &str, value: &Value) -> String {
    match value {
        Value::String(text)
            if PLAIN.contains(&name) || (name == "owner" && text == "unassigned") =>
        {
            text.clone()
        }
        Value::String(text) => serde_json::to_string(text).unwrap_or_default(),
        Value::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

/// The lines of one top-level field. An empty list is written `[]`: YAML reads a name with nothing
/// after it as null, which no list field's schema accepts.
pub(super) fn field_lines(name: &str, value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) if items.is_empty() => vec![format!("{name}: []")],
        Value::Array(items) => {
            let mut lines = vec![format!("{name}:")];
            lines.extend(items.iter().map(|item| format!("  - {}", scalar("", item))));
            lines
        }
        other => vec![format!("{name}: {}", scalar(name, other))],
    }
}

/// A `quotes:` block, its items indented by `indent`.
pub(super) fn quote_block(quotes: &[TieredQuote], indent: usize) -> Vec<String> {
    let mut lines = vec!["quotes:".to_owned()];
    lines.extend(quote_items(quotes, indent));
    lines
}

fn quote_items(quotes: &[TieredQuote], indent: usize) -> Vec<String> {
    let pad = " ".repeat(indent);
    quotes
        .iter()
        .flat_map(|quote| {
            [
                format!(
                    "{pad}- quote: {}",
                    serde_json::to_string(&quote.quote).unwrap_or_default()
                ),
                format!(
                    "{pad}  source: {}",
                    serde_json::to_string(&quote.source).unwrap_or_default()
                ),
                format!("{pad}  tier: {}", quote.tier),
            ]
        })
        .collect()
}

pub(super) fn same_quote(left: &TieredQuote, right: &TieredQuote) -> bool {
    left.source == right.source && one_line(&left.quote) == one_line(&right.quote)
}

/// A `sources:` block, its items indented by `indent`.
pub(super) fn source_block(sources: &[CitedSource], indent: usize) -> Vec<String> {
    let mut lines = vec!["sources:".to_owned()];
    lines.extend(source_items(sources, indent));
    lines
}

fn source_items(sources: &[CitedSource], indent: usize) -> Vec<String> {
    let pad = " ".repeat(indent);
    sources
        .iter()
        .flat_map(|source| {
            [
                format!(
                    "{pad}- pointer: {}",
                    serde_json::to_string(&source.pointer).unwrap_or_default()
                ),
                format!("{pad}  tier: {}", source.tier),
            ]
        })
        .collect()
}

/// A record's text split at its frontmatter: the frontmatter's lines, and the body.
fn split(raw: &str) -> Result<(Vec<String>, String)> {
    let Some(rest) = raw.strip_prefix("---\n") else {
        bail!("the record has no frontmatter");
    };
    let end = if rest.starts_with("---\n") || rest == "---" {
        0
    } else {
        rest.find("\n---\n")
            .map(|at| at + 1)
            .or_else(|| rest.strip_suffix("\n---").map(|front| front.len() + 1))
            .ok_or_else(|| anyhow!("the record's frontmatter never closes"))?
    };
    let front = rest.get(..end).unwrap_or_default();
    let body = rest
        .get(end..)
        .and_then(|after| after.strip_prefix("---"))
        .map(|after| after.strip_prefix('\n').unwrap_or(after))
        .unwrap_or_default();
    Ok((front.lines().map(str::to_owned).collect(), body.to_owned()))
}

/// Whether a frontmatter line starts a top-level field, and its name.
fn key_of(line: &str) -> Option<&str> {
    let (name, _) = line.split_once(':')?;
    (!name.is_empty()
        && !line.starts_with([' ', '\t', '-', '#'])
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-')))
    .then_some(name)
}

/// The lines of the field `name`: its key line and every line under it.
fn block(front: &[String], name: &str) -> Option<std::ops::Range<usize>> {
    let start = front.iter().position(|line| key_of(line) == Some(name))?;
    let end = front
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| {
            !(line.starts_with([' ', '\t'])
                || line.starts_with("- ")
                || line.as_str() == "-"
                || line.is_empty())
        })
        .map_or(front.len(), |(index, _)| index);
    let mut end = end;
    while end > start + 1 && front.get(end - 1).is_some_and(String::is_empty) {
        end -= 1;
    }
    Some(start..end)
}

/// Sets the field `name` to `lines`, where it stands or at the end.
fn set_field(front: &mut Vec<String>, name: &str, lines: Vec<String>) {
    match block(front, name) {
        Some(range) => {
            front.splice(range, lines);
        }
        None => front.extend(lines),
    }
}

/// Appends `quotes` the record does not hold yet to its `quotes` list.
fn append_quotes(front: &mut Vec<String>, quotes: &[TieredQuote]) -> Result<()> {
    let text = front.join("\n");
    let parsed = if text.trim().is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        parse_yaml::<Value>(&text).context("reading the record's frontmatter")?
    };
    let text_of =
        |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().to_owned();
    let listed: Vec<TieredQuote> = parsed
        .get("quotes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| TieredQuote {
            quote: text_of(item.get("quote")),
            source: text_of(item.get("source")),
            tier: item
                .get("tier")
                .and_then(Value::as_u64)
                .and_then(|tier| u8::try_from(tier).ok())
                .unwrap_or(1),
        })
        .collect();
    let singular = parsed.get("source").map(|source| TieredQuote {
        quote: text_of(parsed.get("quote")),
        source: text_of(Some(source)),
        tier: 1,
    });
    let fresh: Vec<TieredQuote> = quotes
        .iter()
        .filter(|quote| {
            !listed
                .iter()
                .chain(singular.iter())
                .any(|known| same_quote(known, quote))
        })
        .cloned()
        .collect();
    if fresh.is_empty() {
        return Ok(());
    }
    match block(front, "quotes") {
        Some(range)
            if front
                .get(range.start)
                .is_some_and(|line| line.trim_end() == "quotes:") =>
        {
            let indent = front
                .get(range.start + 1..range.end)
                .and_then(|lines| {
                    lines
                        .iter()
                        .find(|line| line.trim_start().starts_with('-'))
                        .map(|line| line.len() - line.trim_start().len())
                })
                .unwrap_or(2);
            let at = range.end;
            front.splice(at..at, quote_items(&fresh, indent));
        }
        Some(inline) => {
            let mut all = listed;
            all.extend(fresh);
            front.splice(inline, quote_block(&all, 2));
        }
        None => front.extend(quote_block(&fresh, 2)),
    }
    Ok(())
}

/// One block item for a `sources` entry the record already holds, written from the entry's own
/// keys, so rewriting a list keeps every field it carries. The keys come out in the order the
/// parser gives, which is the same every time, rather than the record's order. A nested value
/// has no one-line form here: it is refused, never dropped.
fn entry_lines(entry: &serde_json::Map<String, Value>, indent: usize) -> Result<Vec<String>> {
    let pad = " ".repeat(indent);
    let mut lines = Vec::new();
    for (key, value) in entry {
        if value.is_array() || value.is_object() {
            bail!("the record's `sources` entry has a `{key}` this cannot write back");
        }
        let lead = if lines.is_empty() { "- " } else { "  " };
        lines.push(format!("{pad}{lead}{key}: {}", scalar(key, value)));
    }
    if lines.is_empty() {
        bail!("the record's `sources` list has an entry with no fields");
    }
    Ok(lines)
}

/// Appends the sources the record does not cite yet to its `sources` list. A pointer the
/// record already names under `source` or in a `sources` entry is left as it stands, so the
/// same verdict written twice writes the same bytes.
///
/// # Errors
///
/// Returns an error rather than write the record without the pointer: a `sources` list this
/// cannot write back leaves the citation nowhere, and the extractor hands the error to the
/// model instead of dropping it.
fn append_sources(front: &mut Vec<String>, sources: &[CitedSource]) -> Result<()> {
    let text = front.join("\n");
    let parsed = if text.trim().is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        parse_yaml::<Value>(&text).context("reading the record's frontmatter")?
    };
    let mut entries: Vec<&serde_json::Map<String, Value>> = Vec::new();
    let mut named: Vec<&str> = Vec::new();
    let mut strings = false;
    match parsed.get("sources") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                match item {
                    // A string entry names its pointer, and is counted, so a pointer the record
                    // already cites that way is not cited twice.
                    Value::String(pointer) => {
                        strings = true;
                        named.push(pointer);
                    }
                    Value::Object(entry) => {
                        named.extend(
                            ["pointer", "source"]
                                .into_iter()
                                .filter_map(|key| entry.get(key).and_then(Value::as_str)),
                        );
                        entries.push(entry);
                    }
                    _ => bail!("the record's `sources` list has an entry this cannot read"),
                }
            }
        }
        Some(_) => bail!("the record's `sources` is not a list"),
    }
    let singular = match parsed.get("source") {
        Some(Value::Array(values)) => values.iter().map(Some).collect(),
        value => vec![value],
    };
    named.extend(
        singular
            .into_iter()
            .filter_map(|value| value.and_then(Value::as_str)),
    );
    let fresh: Vec<CitedSource> = sources
        .iter()
        .filter(|source| !named.contains(&source.pointer.as_str()))
        .cloned()
        .collect();
    if fresh.is_empty() {
        return Ok(());
    }
    // ctx reads a `sources` entry as a map, so a list that holds a plain string is one no
    // record of this tree can carry: adding a map to it would write a record the tree cannot
    // load back.
    if strings {
        bail!("the record's `sources` list holds a plain string, which is not an entry");
    }
    match block(front, "sources") {
        Some(range)
            if front
                .get(range.start)
                .is_some_and(|line| line.trim_end() == "sources:") =>
        {
            let indent = front
                .get(range.start + 1..range.end)
                .and_then(|lines| {
                    lines
                        .iter()
                        .find(|line| line.trim_start().starts_with('-'))
                        .map(|line| line.len() - line.trim_start().len())
                })
                .unwrap_or(2);
            let at = range.end;
            front.splice(at..at, source_items(&fresh, indent));
        }
        // The list is written on the field's own line, as `sources: []` or `sources: [{…}]`,
        // or its name carries a comment. Nothing can be appended to those lines, so the field
        // is written again as a block, from the entries it holds and the ones this adds.
        Some(inline) => {
            let mut lines = vec!["sources:".to_owned()];
            for entry in &entries {
                lines.extend(entry_lines(entry, 2)?);
            }
            lines.extend(source_items(&fresh, 2));
            front.splice(inline, lines);
        }
        None => front.extend(source_block(&fresh, 2)),
    }
    Ok(())
}

/// `edit` written on the record text `raw`. A record that already holds everything the edit
/// writes comes back byte for byte. A byte-order mark is kept, and a record written with CRLF
/// line ends is edited, and written back, with them.
///
/// # Errors
///
/// Returns an error when the record has no frontmatter, or its frontmatter does not parse.
pub fn apply(raw: &str, edit: &Edit) -> Result<String> {
    let (bom, text) = raw
        .strip_prefix('\u{feff}')
        .map_or(("", raw), |text| ("\u{feff}", text));
    let crlf = text.contains("\r\n");
    let lf = if crlf {
        text.replace("\r\n", "\n")
    } else {
        text.to_owned()
    };
    let written = apply_lf(&lf, edit)?;
    if written == lf {
        return Ok(raw.to_owned());
    }
    let written = if crlf {
        written.replace('\n', "\r\n")
    } else {
        written
    };
    Ok(format!("{bom}{written}"))
}

/// [`apply`] on a record with no byte-order mark and LF line ends.
fn apply_lf(raw: &str, edit: &Edit) -> Result<String> {
    let (original_front, body) = split(raw)?;
    let mut front = original_front.clone();
    if let Some(status) = &edit.status {
        set_field(
            &mut front,
            "status",
            field_lines("status", &Value::String(status.clone())),
        );
    }
    for (name, value) in &edit.fields {
        let lines = if value.is_null() {
            Vec::new()
        } else {
            field_lines(name, value)
        };
        let same = block(&front, name).and_then(|range| front.get(range)) == Some(lines.as_slice());
        if !same {
            set_field(&mut front, name, lines);
        }
    }
    if !edit.quotes.is_empty() {
        append_quotes(&mut front, &edit.quotes)?;
    }
    if !edit.sources.is_empty() {
        append_sources(&mut front, &edit.sources)?;
    }
    let new_body = edit_body(&body, edit)?;
    if front == original_front && new_body == body {
        return Ok(raw.to_owned());
    }
    let front_text = if front == original_front {
        raw.strip_prefix("---\n")
            .and_then(|rest| rest.get(..rest.len() - body.len()))
            .map_or_else(|| format!("{}\n---\n", front.join("\n")), str::to_owned)
    } else {
        format!("{}\n---\n", front.join("\n"))
    };
    Ok(format!("---\n{front_text}{new_body}"))
}

/// What a row of a meeting record's body is given: an outcome, or a link to the record a row
/// minted.
enum RowChange<'e> {
    Outcome(&'e RowWrite),
    Link(&'e str),
}

/// The body with the edit's rows, row links, lines and `## Changes` lines written in.
fn edit_body(body: &str, edit: &Edit) -> Result<String> {
    let mut lines: Vec<String> = body.lines().map(str::to_owned).collect();
    let mut changed = false;
    if !edit.rows.is_empty() || !edit.row_links.is_empty() {
        let rows = row_lines(body)?;
        let mut writes: Vec<(usize, RowKind, RowChange<'_>)> = Vec::new();
        for write in &edit.rows {
            if let Some(row) = rows.iter().find(|row| row.id == write.id) {
                writes.push((row.line, row.kind, RowChange::Outcome(write)));
            }
        }
        for (id, wikilink) in &edit.row_links {
            if let Some(row) = rows
                .iter()
                .find(|row| row.id == *id && row.kind == RowKind::Table)
            {
                writes.push((row.line, row.kind, RowChange::Link(wikilink)));
            }
        }
        writes.sort_by_key(|write| std::cmp::Reverse(write.0));
        for (at, kind, write) in writes {
            changed |= match write {
                RowChange::Outcome(write) => write_outcome(&mut lines, at, kind, write),
                RowChange::Link(wikilink) => {
                    let held = lines.get(at).is_some_and(|row| row.contains(wikilink));
                    !held && end_cell(&mut lines, at, &format!(" {wikilink}"))
                }
            };
        }
    }
    for extra in &edit.lines {
        if !lines.iter().any(|line| line == extra) {
            if lines.last().is_some_and(|line| !line.is_empty()) {
                lines.push(String::new());
            }
            lines.push(extra.clone());
            changed = true;
        }
    }
    let fresh: Vec<String> = edit
        .changes
        .iter()
        .filter(|change| !lines.iter().any(|line| line == *change))
        .cloned()
        .collect();
    if !fresh.is_empty() {
        changed = true;
        append_changes(&mut lines, fresh);
    }
    if !changed {
        return Ok(body.to_owned());
    }
    Ok(format!("{}\n", lines.join("\n")))
}

/// Appends `fresh` to the body's `## Changes` section, which it starts at the end when the body
/// has none.
fn append_changes(lines: &mut Vec<String>, fresh: Vec<String>) {
    let Some(heading) = lines
        .iter()
        .position(|line| line.trim_end() == "## Changes")
    else {
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        lines.push("## Changes".to_owned());
        lines.push(String::new());
        lines.extend(fresh);
        return;
    };
    let next = lines
        .iter()
        .enumerate()
        .skip(heading + 1)
        .find(|(_, line)| line.starts_with('#'))
        .map_or(lines.len(), |(index, _)| index);
    let mut at = next;
    while at > heading + 1 && lines.get(at - 1).is_some_and(String::is_empty) {
        at -= 1;
    }
    lines.splice(at..at, fresh);
}

/// Writes `write`'s outcome in the row at line `at`: as one indented line under a numbered row,
/// or at the end of a table row's last cell; whether the body changed.
fn write_outcome(lines: &mut Vec<String>, at: usize, kind: RowKind, write: &RowWrite) -> bool {
    let marker = format!("({})", write.pointer);
    if kind == RowKind::Table {
        let held = lines
            .get(at)
            .is_some_and(|row| row.contains("; outcome ") && row.contains(&marker));
        return !held && end_cell(lines, at, &cell_outcome(&write.text));
    }
    let mut under = at + 1;
    while lines
        .get(under)
        .is_some_and(|next| !next.is_empty() && next.starts_with(char::is_whitespace))
    {
        under += 1;
    }
    let written = lines.get(at + 1..under).is_some_and(|below| {
        below
            .iter()
            .any(|line| line.trim_start().starts_with("Outcome ") && line.contains(&marker))
    });
    if written {
        return false;
    }
    lines.insert(under, numbered_outcome(&write.text));
    true
}

/// Appends `addition` to the end of the last cell of the table row at line `at`; whether the
/// row changed.
fn end_cell(lines: &mut [String], at: usize, addition: &str) -> bool {
    let Some(row) = lines.get_mut(at) else {
        return false;
    };
    let trimmed = row.trim_end();
    let open = trimmed.strip_suffix('|').unwrap_or(trimmed).trim_end();
    *row = format!("{open}{addition} |");
    true
}
