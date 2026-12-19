//! A meeting record's rows: each numbered item under a heading that holds "Decision", and each
//! table row under a heading that holds "Action". A row is open unless it carries an outcome
//! the thread ingest wrote — an indented `Outcome <date>:` line under a numbered row, or
//! `; outcome <date>:` in a table row's last cell — or, for an action row, a link it holds names
//! a record whose status is not `open`.

use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::pattern;
use crate::tree::{wikilinks, Doc, Resolution, Tree};

/// One row, with the id a unit gives it (`d1`, `d2`, …, `a1`, …).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Row {
    pub id: String,
    pub text: String,
    pub open: bool,
}

static NUMBERED: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"^[0-9]+[.)]\s+(.*)$"));

static ROW_OUTCOME: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"^Outcome [0-9]{4}-[0-9]{2}-[0-9]{2}:"));

static CELL_OUTCOME: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r";\s*outcome [0-9]{4}-[0-9]{2}-[0-9]{2}:"));

/// The line the thread ingest writes under a numbered row for its outcome, which
/// [`ROW_OUTCOME`] reads back: `text` is `<date>: <outcome> (<pointer>)`.
#[must_use]
pub fn numbered_outcome(text: &str) -> String {
    format!("   Outcome {text}")
}

/// What the thread ingest appends to a table row's last cell for its outcome, which
/// [`CELL_OUTCOME`] reads back: `text` is `<date>: <outcome> (<pointer>)`.
#[must_use]
pub fn cell_outcome(text: &str) -> String {
    format!("; outcome {text}")
}

static SEPARATOR: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"^\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)*\|?$"));

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Decisions,
    Actions,
    Other,
}

/// How a row is written: a numbered item, whose outcome goes on an indented line under it, or a
/// table row, whose outcome goes at the end of its last cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Numbered,
    Table,
}

/// One row as a body holds it: its id, the index of its line in the body's lines, how it is
/// written, its text, and whether it carries an outcome the thread ingest wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowLine {
    pub id: String,
    pub line: usize,
    pub kind: RowKind,
    pub text: String,
    pub settled: bool,
}

/// The rows of the meeting record `doc`, in the order its body holds them.
///
/// # Errors
///
/// Returns an error when a row pattern does not build.
pub fn rows(doc: &Doc, tree: &Tree) -> Result<Vec<Row>> {
    let lines: Vec<&str> = doc.body().lines().collect();
    Ok(row_lines(doc.body())?
        .into_iter()
        .map(|row| {
            let linked = !row.settled
                && row.kind == RowKind::Table
                && lines
                    .get(row.line)
                    .is_some_and(|line| links_a_settled_record(doc, tree, line));
            Row {
                id: row.id,
                text: row.text,
                open: !row.settled && !linked,
            }
        })
        .collect())
}

/// The rows of a meeting record's `body`, each with its line: each numbered item under a
/// heading that holds "Decision", and each table row under a heading that holds "Action".
///
/// # Errors
///
/// Returns an error when a row pattern does not build.
pub fn row_lines(body: &str) -> Result<Vec<RowLine>> {
    let numbered = pattern(&NUMBERED, "the numbered row pattern")?;
    let row_outcome = pattern(&ROW_OUTCOME, "the row outcome pattern")?;
    let cell_outcome = pattern(&CELL_OUTCOME, "the cell outcome pattern")?;
    let separator = pattern(&SEPARATOR, "the table separator pattern")?;
    let mut rows: Vec<RowLine> = Vec::new();
    let mut section = Section::Other;
    let (mut decisions, mut actions) = (0, 0);
    // The table rows seen in this section so far: its first is the header, its second the
    // separator.
    let mut table_lines = 0;
    for (index, line) in body.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let heading = trimmed.to_lowercase();
            section = if heading.contains("decision") {
                Section::Decisions
            } else if heading.contains("action") {
                Section::Actions
            } else {
                Section::Other
            };
            table_lines = 0;
            continue;
        }
        match section {
            Section::Decisions => {
                let indented = line.starts_with(char::is_whitespace);
                if !indented {
                    if let Some(text) = numbered.captures(trimmed).and_then(|found| found.get(1)) {
                        decisions += 1;
                        rows.push(RowLine {
                            id: format!("d{decisions}"),
                            line: index,
                            kind: RowKind::Numbered,
                            text: text.as_str().trim().to_owned(),
                            settled: false,
                        });
                    }
                } else if row_outcome.is_match(trimmed) {
                    if let Some(row) = rows.last_mut().filter(|row| row.kind == RowKind::Numbered) {
                        row.settled = true;
                    }
                }
            }
            Section::Actions if trimmed.starts_with('|') => {
                table_lines += 1;
                if table_lines == 1 || separator.is_match(trimmed) {
                    continue;
                }
                let cells: Vec<&str> = trimmed
                    .trim_matches('|')
                    .split('|')
                    .map(str::trim)
                    .collect();
                actions += 1;
                rows.push(RowLine {
                    id: format!("a{actions}"),
                    line: index,
                    kind: RowKind::Table,
                    text: cells.join(" | "),
                    settled: cells.last().is_some_and(|last| cell_outcome.is_match(last)),
                });
            }
            Section::Actions | Section::Other => {}
        }
    }
    Ok(rows)
}

/// Whether a link in `line` names a record whose status is not `open`.
fn links_a_settled_record(doc: &Doc, tree: &Tree, line: &str) -> bool {
    wikilinks(line)
        .iter()
        .any(|link| match tree.resolve(doc, &link.target) {
            Resolution::Found(index) => tree
                .docs
                .get(index)
                .and_then(|linked| linked.front.status.as_deref())
                .is_some_and(|status| status != "open"),
            Resolution::Missing | Resolution::Ambiguous(_) => false,
        })
}
