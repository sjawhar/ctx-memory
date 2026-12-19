//! The linking pages: each new record is linked from its container's index page, and a new
//! page from `index.md`, so no write the thread ingest makes leaves an orphan.

use std::collections::BTreeSet;

use anyhow::{bail, Result};
use serde::Deserialize;

use super::render::{stem, NewFile};
use crate::protocol::{RecordFile, ABSENT};

/// The index page that links a thread's new records, and its title: one page per GitHub
/// repository and per Slack channel, and one a month for every other source, by the month of
/// the thread's newest message (`YYYY-MM`).
#[must_use]
pub fn container_page(thread_key: &str, month: &str) -> (String, String) {
    let safe = |text: &str| -> String {
        text.chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                    character
                } else {
                    '-'
                }
            })
            .collect()
    };
    let (scheme, rest) = thread_key.split_once(':').unwrap_or(("source", thread_key));
    match scheme {
        "github" => {
            let repository = rest.split(['#', '@']).next().unwrap_or(rest);
            (
                format!("indexes/github-{}.md", safe(&repository.replace('/', "-"))),
                format!("GitHub {repository}: records the thread ingest added"),
            )
        }
        "slack" => {
            let channel = rest.split('/').next().unwrap_or(rest);
            (
                format!("indexes/slack-{}.md", safe(channel)),
                format!("Slack {channel}: records the thread ingest added"),
            )
        }
        _ => {
            let (name, label) = match scheme {
                "gmail" => ("gmail", "Gmail"),
                "drive" => ("drive", "Drive"),
                "gcal" | "calendar" => ("calendar", "Calendar"),
                other => (other, other),
            };
            (
                format!("indexes/{}-{month}.md", safe(name)),
                format!("{label} {month}: records the thread ingest added"),
            )
        }
    }
}

/// A page as the change read it: its path, and what the tree holds there, or `None` when it
/// holds no record at the path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub path: String,
    pub shown: Option<Shown>,
}

/// A record's text and its SHA-256, as `record show` gives them.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Shown {
    pub text: String,
    pub sha256: String,
}

/// The puts that link `new` from the container `page` titled `title`, appending each link
/// line once; and, when the page is new, `index.md`'s put that links the page.
///
/// # Errors
///
/// Returns an error when the page is new and the tree has no `index.md` to link it from.
pub fn link_puts(
    new: &[NewFile],
    page: &Page,
    title: &str,
    index: &Page,
) -> Result<Vec<RecordFile>> {
    if new.is_empty() {
        return Ok(Vec::new());
    }
    let lines: Vec<String> = new
        .iter()
        .map(|file| format!("- [[{}]] — {}", stem(&file.path), file.title))
        .collect();
    let appended = |text: &str, sha256: &str, path: &str, lines: &[String]| {
        let content = append_lines(text, lines);
        (content != text).then(|| RecordFile {
            content,
            expect_sha256: Some(sha256.to_owned()),
            path: path.to_owned(),
        })
    };
    if let Some(shown) = &page.shown {
        return Ok(appended(&shown.text, &shown.sha256, &page.path, &lines)
            .into_iter()
            .collect());
    }
    let Some(index_shown) = &index.shown else {
        bail!(
            "the tree has no index.md to link the new page {} from",
            page.path
        );
    };
    let mut puts = vec![RecordFile {
        content: format!(
            "---\ntype: index\ntitle: {}\n---\n# {title}\n\n{}\n",
            serde_json::to_string(title).unwrap_or_default(),
            lines.join("\n")
        ),
        expect_sha256: Some(ABSENT.to_owned()),
        path: page.path.clone(),
    }];
    puts.extend(appended(
        &index_shown.text,
        &index_shown.sha256,
        &index.path,
        &[format!("- [[{}]]", stem(&page.path))],
    ));
    Ok(puts)
}

/// `text` with each of `lines` it does not hold appended.
fn append_lines(text: &str, lines: &[String]) -> String {
    let held: BTreeSet<&str> = text.lines().collect();
    let fresh: Vec<&String> = lines
        .iter()
        .filter(|line| !held.contains(line.as_str()))
        .collect();
    if fresh.is_empty() {
        return text.to_owned();
    }
    let mut appended = text.to_owned();
    if !appended.is_empty() && !appended.ends_with('\n') {
        appended.push('\n');
    }
    for line in fresh {
        appended.push_str(line);
        appended.push('\n');
    }
    appended
}
