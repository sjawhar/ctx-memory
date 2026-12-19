//! What the pass decides for a commitment or a question from the context of what it tracks, with
//! no read and no write: which subjects weigh, which item answers each, and whether the items
//! close the record, leave it open, or leave it unreadable.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use chrono::{DateTime, SecondsFormat};
use regex::Regex;

use super::{unreadable, Verdict, CLOSED, CLOSED_BY_STATE};
use crate::config::SettleConfig;
use crate::context_source::{CitedMessage, Item, WindowContext, MAX_SUBJECTS};
use crate::tree::Doc;

/// `table`'s `not_items`, compiled.
///
/// # Errors
///
/// Returns an error naming the first pattern that is no regular expression.
pub(super) fn not_items(table: &SettleConfig) -> Result<Vec<Regex>> {
    table
        .not_items
        .iter()
        .map(|pattern| {
            Regex::new(pattern).with_context(|| format!("[settle] not_items pattern {pattern:?}"))
        })
        .collect()
}

/// The rules a record is judged by: its type's map, the `open` list and the `not_items` patterns.
pub(super) struct Rule<'a> {
    pub(super) kind: &'a str,
    pub(super) map: &'a BTreeMap<String, String>,
    pub(super) open: &'a [String],
    pub(super) not_items: &'a [Regex],
}

/// The status `document` takes by `rule` and the items that settle it, as `context`, the context
/// of what it tracks, answers them; or what the pass decides when it does not close.
pub(super) fn decide(
    rule: &Rule<'_>,
    document: &Doc,
    context: &WindowContext,
) -> std::result::Result<(String, Vec<Item>), Verdict> {
    if let Some(why) = &context.unavailable {
        return Err(unreadable(format!(
            "the context source is unavailable: {why}"
        )));
    }
    if context.dropped > 0 {
        return Err(unreadable(format!(
            "the context source left out {} item(s)",
            context.dropped
        )));
    }
    if context.subjects_dropped > 0 {
        return Err(unreadable(format!(
            "the server left out {} subject(s) past one read's limits, so an item of the \
             record's may be among them",
            context.subjects_dropped
        )));
    }
    // The 30-subject cap is over every subject the read sent, those that are no item among them.
    if context.subjects.len() >= MAX_SUBJECTS {
        return Err(unreadable(format!(
            "its context names {} subjects, as many as one read sends, so an item of the \
             record's may be left out",
            context.subjects.len()
        )));
    }
    let subjects: Vec<&String> = context
        .subjects
        .iter()
        .filter(|subject| {
            !rule
                .not_items
                .iter()
                .any(|pattern| pattern.is_match(subject))
        })
        .collect();
    if subjects.is_empty() {
        return Err(Verdict::Left);
    }
    let mut items: Vec<&Item> = Vec::new();
    for subject in subjects {
        let Some(item) = answering(&context.items, subject) else {
            return Err(unreadable(format!("{subject} came back with no item")));
        };
        if !items.iter().any(|known| known.reference == item.reference) {
            items.push(item);
        }
    }
    if items.iter().any(|item| rule.open.contains(&item.status)) {
        return Err(Verdict::Left);
    }
    if let Some(item) = items.iter().find(|item| item.status == "unknown") {
        return Err(unreadable(format!("{} is unknown", item.reference)));
    }
    let mut mapped = Vec::with_capacity(items.len());
    for item in &items {
        let Some(status) = rule.map.get(&item.status) else {
            return Err(unreadable(format!(
                "{} is {}, which [settle] maps to no status for a {} and does not list as open",
                item.reference, item.status, rule.kind
            )));
        };
        mapped.push((*item, status));
    }
    let statuses: BTreeSet<&String> = mapped
        .iter()
        .map(|(_, status)| *status)
        .filter(|status| status.as_str() != CLOSED)
        .collect();
    let status = match statuses.into_iter().collect::<Vec<_>>()[..] {
        [] => CLOSED.to_owned(),
        [status] => status.clone(),
        _ => {
            let each: Vec<String> = mapped
                .iter()
                .map(|(item, status)| format!("{} {} ({status})", item.reference, item.status))
                .collect();
            return Err(unreadable(format!(
                "its items settle to more than one status: {}",
                each.join(", ")
            )));
        }
    };
    says_more_than_its_items(document, &items, context.newest_cited.as_ref())?;
    Ok((status, items.into_iter().cloned().collect()))
}

/// The item of `items` the context source answered for `subject`: the one whose reference it is,
/// or else the one with the longest web address it starts with, followed by nothing, a fragment, a
/// query or a page under it, as the context source reads an address with a path after the item's.
/// The longest address wins, so an ask's page is the ask's and not its issue's.
pub(super) fn answering<'a>(items: &'a [Item], subject: &str) -> Option<&'a Item> {
    if let Some(item) = items.iter().find(|item| item.reference == subject) {
        return Some(item);
    }
    items
        .iter()
        .filter_map(|item| {
            item.links
                .iter()
                .filter(|link| {
                    subject
                        .strip_prefix(link.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['#', '?', '/']))
                })
                .map(String::len)
                .max()
                .map(|length| (length, item))
        })
        .max_by_key(|(length, _)| *length)
        .map(|(_, item)| item)
}

/// Leaves `document` open, with the reason, when it says more than its items do, which is what
/// the ingest skill's rule says of a newer source. A record whose text already holds a
/// [`CLOSED_BY_STATE`] line for one of `items` was closed by a pass and reopened since. One that
/// cites a stored message written after an item's `updated_at`, `newest_cited` being the newest it
/// cites, rests on a source newer than that item's state. Unreadable when an item gives no
/// `updated_at` to weigh a cited message against, or one that is no RFC 3339 time.
fn says_more_than_its_items(
    document: &Doc,
    items: &[&Item],
    newest_cited: Option<&CitedMessage>,
) -> std::result::Result<(), Verdict> {
    if let Some(item) = items.iter().find(|item| {
        document
            .raw
            .contains(&format!("{CLOSED_BY_STATE} {} is ", item.reference))
    }) {
        return Err(Verdict::Kept(format!(
            "it already holds a `{CLOSED_BY_STATE}` line for {}, so it was reopened after a \
             pass closed it",
            item.reference
        )));
    }
    let Some(cited) = newest_cited else {
        return Ok(());
    };
    let written = cited.ts.to_rfc3339_opts(SecondsFormat::Secs, true);
    for item in items {
        let updated_at = item.updated_at.as_deref().ok_or_else(|| {
            unreadable(format!(
                "{} gives no updated_at to weigh {}, written at {written}, against",
                item.reference, cited.pointer
            ))
        })?;
        let updated = DateTime::parse_from_rfc3339(updated_at).map_err(|_| {
            unreadable(format!(
                "{}'s updated_at is {updated_at}, which is no RFC 3339 time",
                item.reference
            ))
        })?;
        if cited.ts > updated {
            return Err(Verdict::Kept(format!(
                "it cites {}, written at {written}, after {} last changed at {updated_at}",
                cited.pointer, item.reference
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::answering;
    use crate::context_source::Item;

    fn item(reference: &str, links: &[&str]) -> Item {
        Item {
            reference: reference.to_owned(),
            title: "A fix".to_owned(),
            status: "merged".to_owned(),
            updated_at: None,
            links: links.iter().map(|link| (*link).to_owned()).collect(),
        }
    }

    /// An item answers a subject that is its reference or one of its web addresses, alone or with
    /// a fragment, a query or a page under it after it, as the context source reads an address:
    /// another number is another item.
    #[test]
    fn an_item_answers_its_reference_its_addresses_and_the_pages_under_them() {
        let items = [item("o/r#5", &["https://code.example/o/r/pull/5"])];
        for subject in [
            "o/r#5",
            "https://code.example/o/r/pull/5",
            "https://code.example/o/r/pull/5#discussion_r1",
            "https://code.example/o/r/pull/5?tab=files",
            "https://code.example/o/r/pull/5/files",
        ] {
            assert!(answering(&items, subject).is_some(), "{subject}");
        }
        for subject in ["o/r#50", "https://code.example/o/r/pull/50"] {
            assert!(answering(&items, subject).is_none(), "{subject}");
        }
    }

    /// Of the items whose address a subject starts with, the one with the longest address answers
    /// it, so an ask's page is the ask's whatever the order the issue and the ask came in.
    #[test]
    fn the_item_with_the_longest_address_answers_a_subject() {
        let issue = item("OPS-4", &["https://tracker.example/OPS-4"]);
        let ask = item(
            "tracker://OPS-4/ask/1",
            &[
                "https://tracker.example/OPS-4/asks/1",
                "https://tracker.example/OPS-4",
            ],
        );
        let page = "https://tracker.example/OPS-4/asks/1";
        for items in [[issue.clone(), ask.clone()], [ask, issue]] {
            assert_eq!(
                answering(&items, page).map(|item| item.reference.as_str()),
                Some("tracker://OPS-4/ask/1")
            );
        }
    }
}
