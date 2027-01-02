//! Normalized source records and their human-readable rendering.

use std::borrow::Cow;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::eligibility::AuthorKind;

/// One source item stored locally for resolution, verification, and delta computation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub pointer: String,
    pub stream: String,
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub author_id: Option<String>,
    #[serde(default)]
    pub thread: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    pub text: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub context: bool,
    #[serde(default)]
    pub raw: serde_json::Value,
}

impl Record {
    #[must_use]
    pub fn thread_key(&self) -> String {
        crate::thread::record_key(self)
    }

    /// What the record says: its text, or, for a GitHub review submitted with no text, what the
    /// review did, as GitHub's own page words it for an approval. Every reader that shows the
    /// record, and every check of a quote of it, reads these words, so an approval with no comment
    /// can be read and quoted. The window keeps the text GitHub gave. A review that only comments
    /// says nothing without a text: what it says is in its review comments.
    #[must_use]
    pub fn words(&self) -> &str {
        if !self.text.trim().is_empty() || !self.pointer.contains("/review/") {
            return &self.text;
        }
        match self.label.as_deref() {
            Some("APPROVED") => "approved these changes",
            Some("CHANGES_REQUESTED") => "requested changes to this pull request",
            Some("DISMISSED") => "this review was dismissed",
            _ => &self.text,
        }
    }
}

/// Renders one record for `ctx resolve` output and a window's `rendered.md`, its author line
/// written as a [`Byline`] of `author_kind`, who wrote it as the eligibility rule tells
/// ([`crate::eligibility::Eligibility::author_kind`]). The record itself is not changed, so its
/// version is not.
#[must_use]
pub fn render(record: &Record, author_kind: AuthorKind) -> String {
    let byline = Byline(author_kind, record.author.as_deref());
    let mut rendered = match record.thread.as_deref() {
        Some(thread) => format!(
            "[{}] {byline} [reply in thread {thread}]\n{}",
            record.ts.to_rfc3339(),
            record.pointer
        ),
        None => format!(
            "[{}] {byline} [top-level]\n{}",
            record.ts.to_rfc3339(),
            record.pointer
        ),
    };
    if let Some(title) = record.title.as_deref() {
        rendered.push('\n');
        rendered.push_str(title);
    }
    rendered.push('\n');
    rendered.push_str(record.words());
    rendered
}

/// Who wrote a message, as every author line ctx writes for the ingest shows it: the kind in a
/// slot, `(person)`, `(agent)`, `(bot)` or `(unknown)`, then the author the source gave, or
/// `unknown`, on one line ([`flatten`]). The slot comes first, so whatever the name holds cannot
/// stand where it does, nor start a line, and reach a slot, of its own.
pub struct Byline<'a>(pub AuthorKind, pub Option<&'a str>);

impl std::fmt::Display for Byline<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let author = flatten(self.1.unwrap_or("unknown"));
        write!(formatter, "({}) {author}", self.0.name())
    }
}

/// `text` a source gave, a name or a label, on one line: each control character (a line break
/// among them) and each line or paragraph separator a space, so it cannot start a line of its
/// own on an author line, where a slot would stand. Unlike `redact::one_line`, it keeps the text
/// whole: nothing is cut or redacted.
#[must_use]
pub fn flatten(text: &str) -> Cow<'_, str> {
    let breaks =
        |character: char| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}');
    if text.contains(breaks) {
        Cow::Owned(text.replace(breaks, " "))
    } else {
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::{render, Record};
    use crate::eligibility::AuthorKind;

    /// A GitHub message at `pointer` with `label` and `text`.
    fn message(pointer: &str, label: &str, text: &str) -> Record {
        Record {
            pointer: pointer.to_owned(),
            stream: "github:example-org/widgets".to_owned(),
            ts: DateTime::UNIX_EPOCH,
            label: Some(label.to_owned()),
            author: Some("ada".to_owned()),
            author_id: None,
            thread: None,
            title: None,
            url: None,
            text: text.to_owned(),
            aliases: Vec::new(),
            context: false,
            raw: serde_json::Value::Null,
        }
    }

    /// A review submitted with no text says what it did, and its rendered message shows it. A
    /// review that only comments, one with a text of its own, and a message that is no review read
    /// as they are stored.
    #[test]
    fn a_review_with_no_text_says_what_it_did() {
        const REVIEW: &str = "github:example-org/widgets#9/review/9001";
        for (pointer, label, text, words) in [
            (REVIEW, "APPROVED", "", "approved these changes"),
            (REVIEW, "APPROVED", " \r\n", "approved these changes"),
            (
                REVIEW,
                "CHANGES_REQUESTED",
                "",
                "requested changes to this pull request",
            ),
            (REVIEW, "DISMISSED", "", "this review was dismissed"),
            (REVIEW, "COMMENTED", "", ""),
            (REVIEW, "APPROVED", "Ship it.", "Ship it."),
            ("github:example-org/widgets#9/comment/1", "APPROVED", "", ""),
        ] {
            let record = message(pointer, label, text);
            assert_eq!(record.words(), words, "{label} {text:?} at {pointer}");
            assert_eq!(record.text, text, "the stored text stays as it was");
            assert!(
                render(&record, AuthorKind::Person).ends_with(&format!("{pointer}\n{words}")),
                "{label} {text:?} at {pointer}"
            );
        }
    }
}
