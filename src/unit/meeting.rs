//! A meeting record's rows: each numbered item under a heading that holds "Decision", and each
//! table row under a heading that holds "Action". A row is open unless it carries an outcome
//! the thread ingest wrote — an indented `Outcome <date>:` line under a numbered row, or
//! `; outcome <date>:` in a table row's last cell — or, for an action row, a link it holds names
//! a record whose status is not `open`.

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::tree::{wikilinks, Doc, Resolution, Tree};

/// One row, with the id a unit gives it (`d1`, `d2`, …, `a1`, …).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Row {
    pub id: String,
    pub text: String,
    pub open: bool,
}

static NUMBERED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[0-9]+[.)]\s+(.*)$").ok());

static ROW_OUTCOME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^Outcome [0-9]{4}-[0-9]{2}-[0-9]{2}:").ok());

static CELL_OUTCOME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r";\s*outcome [0-9]{4}-[0-9]{2}-[0-9]{2}:").ok());

static SEPARATOR: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)*\|?$").ok());

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Decisions,
    Actions,
    Other,
}

/// The rows of the meeting record `doc`, in the order its body holds them.
#[must_use]
pub fn rows(doc: &Doc, tree: &Tree) -> Vec<Row> {
    let (Some(numbered), Some(row_outcome), Some(cell_outcome), Some(separator)) = (
        NUMBERED.as_ref(),
        ROW_OUTCOME.as_ref(),
        CELL_OUTCOME.as_ref(),
        SEPARATOR.as_ref(),
    ) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    let mut section = Section::Other;
    let (mut decisions, mut actions) = (0, 0);
    // The table rows seen in this section so far: its first is the header, its second the
    // separator.
    let mut table_lines = 0;
    for line in doc.body().lines() {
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
                        rows.push(Row {
                            id: format!("d{decisions}"),
                            text: text.as_str().trim().to_owned(),
                            open: true,
                        });
                    }
                } else if row_outcome.is_match(trimmed) {
                    if let Some(row) = rows.last_mut().filter(|row| row.id.starts_with('d')) {
                        row.open = false;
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
                let settled = cells.last().is_some_and(|last| cell_outcome.is_match(last))
                    || links_a_settled_record(doc, tree, trimmed);
                actions += 1;
                rows.push(Row {
                    id: format!("a{actions}"),
                    text: cells.join(" | "),
                    open: !settled,
                });
            }
            Section::Actions | Section::Other => {}
        }
    }
    rows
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
