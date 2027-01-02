//! What the pass decides for a commitment or a question from the context of what it tracks, with
//! no read and no write: which subjects weigh, which item answers each, and whether the items
//! are settled, so the model reads the record ([`super::matter`]), leave it open, or leave it
//! unreadable.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use chrono::{DateTime, SecondsFormat};
use regex::Regex;

use super::{
    matter, uncited, unreadable, Verdict, CLOSED, CLOSED_BY_STATE, REVISIT_CLOSED, STILL_OPEN,
};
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

/// A record whose every item is settled.
pub(super) struct Settled {
    /// The status the record takes if its items settle it.
    pub(super) status: String,
    pub(super) items: Vec<Item>,
    /// The subjects the record names that came back with no item: a work item the source cannot
    /// find, or a name of another thing in a key's form, such as `SHA-256`.
    pub(super) unread: Vec<String>,
    /// Whether the items are the ones the record was raised on, since it tracks nothing.
    pub(super) raised: bool,
}

/// The subjects of `context` that `rule` does not name as no item.
fn weighed<'a>(rule: &Rule<'_>, context: &'a WindowContext) -> Vec<&'a String> {
    context
        .subjects
        .iter()
        .filter(|subject| {
            !rule
                .not_items
                .iter()
                .any(|pattern| pattern.is_match(subject))
        })
        .collect()
}

/// Whether `context`, of what a record tracks, was read whole and names no item.
pub(super) fn tracks_nothing(rule: &Rule<'_>, context: &WindowContext) -> bool {
    read_whole(context).is_ok() && weighed(rule, context).is_empty()
}

/// Leaves a record unreadable when `context` may lack one of its items.
pub(super) fn read_whole(context: &WindowContext) -> std::result::Result<(), Verdict> {
    if let Some(why) = &context.unavailable {
        return Err(Verdict::Unavailable(format!(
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
    Ok(())
}

/// What [`decide`] does for a record that tracks nothing, from `context`, the context of where it
/// was raised. Left open unless each of those items came back, by its own address, and is a pull
/// request or an issue with what was written as it closed: that it closed does not say what was
/// decided or done in it. A cited message is weighed against those words, not against the close
/// after them, since they cannot answer what was written later.
pub(super) fn decide_raised(
    rule: &Rule<'_>,
    document: &Doc,
    context: &WindowContext,
) -> std::result::Result<Settled, Verdict> {
    read_whole(context)?;
    let answered = |subject: &String| {
        let pull = subject.replacen("/issues/", "/pull/", 1);
        context.items.iter().find(|item| {
            item.links
                .first()
                .is_some_and(|own| *own == pull || (own == subject && item.closing.is_some()))
        })
    };
    let items: Option<Vec<&Item>> = context.subjects.iter().map(answered).collect();
    let Some(items) = items.filter(|items| !items.is_empty()) else {
        return Err(Verdict::Left);
    };
    Ok(Settled {
        raised: true,
        ..settled(rule, document, &items, context, |item| {
            item.closing_at.as_deref().or(item.closed_at.as_deref())
        })?
    })
}

/// The status `document` takes by `rule` and its items, all settled, as `context`, the context
/// of what it tracks, answers them; or what the pass decides when they are not.
pub(super) fn decide(
    rule: &Rule<'_>,
    document: &Doc,
    context: &WindowContext,
) -> std::result::Result<Settled, Verdict> {
    read_whole(context)?;
    let subjects = weighed(rule, context);
    if subjects.is_empty() {
        return Err(Verdict::Left);
    }
    let mut items: Vec<&Item> = Vec::new();
    let mut unread = Vec::new();
    for subject in subjects {
        match answering(&context.items, subject).map_err(unreadable)? {
            Some(item) if items.iter().any(|known| known.reference == item.reference) => {}
            Some(item) => items.push(item),
            None => unread.push(subject.clone()),
        }
    }
    if let ([], [subject, ..]) = (&items[..], &unread[..]) {
        return Err(unreadable(format!("{subject} came back with no item")));
    }
    Ok(Settled {
        unread,
        ..settled(rule, document, &items, context, |item| {
            item.updated_at.as_deref()
        })?
    })
}

/// The status `document` takes by `rule` and `items`, when each of them is settled. `changed` is
/// the time a message the record cites is weighed against, for an item.
fn settled(
    rule: &Rule<'_>,
    document: &Doc,
    items: &[&Item],
    context: &WindowContext,
    changed: fn(&Item) -> Option<&str>,
) -> std::result::Result<Settled, Verdict> {
    if items.iter().any(|item| rule.open.contains(&item.status)) {
        return Err(Verdict::Left);
    }
    if let Some(item) = items.iter().find(|item| item.status == "unknown") {
        return Err(unreadable(format!("{} is unknown", item.reference)));
    }
    let mut mapped = Vec::with_capacity(items.len());
    for item in items {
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
    says_more_than_its_items(document, items, context.newest_cited.as_ref(), changed)?;
    Ok(Settled {
        status,
        items: items.iter().copied().cloned().collect(),
        unread: Vec::new(),
        raised: false,
    })
}

/// The pages under an item's own address that are that item, being pages with no state of their
/// own: a comment, an artifact, a message or the spec on an issue, a pull request's files, commits
/// or checks. Any other page under it, such as an ask's (`asks/<id>`), may be an item of its own.
const ITEM_PAGES: [&str; 7] = [
    "comments",
    "artifacts",
    "messages",
    "files",
    "commits",
    "checks",
    "spec",
];

/// The item of `items` the context source answered for `subject`: the one whose reference it is,
/// or else the one whose own address, its first link, the subject is, alone, with a fragment or a
/// query, or with one of [`ITEM_PAGES`] under it. Only the own address counts, since an item also
/// lists links it does not own, such as an ask its issue's page or an issue a pull request's.
/// When no own address answers, an item's own path on another host does
/// ([`is_the_items_elsewhere`]). `None` when no item answers it.
///
/// # Errors
///
/// Returns why, naming both, when two items answer it.
pub(super) fn answering<'a>(
    items: &'a [Item],
    subject: &str,
) -> std::result::Result<Option<&'a Item>, String> {
    if let Some(item) = items.iter().find(|item| item.reference == subject) {
        return Ok(Some(item));
    }
    let one = |answers: &dyn Fn(&Item, &str) -> bool| {
        let mut answer = items
            .iter()
            .filter(|item| item.links.first().is_some_and(|own| answers(item, own)));
        match (answer.next(), answer.next()) {
            (Some(one), Some(other)) => Err(format!(
                "{subject} is answered by both {} and {}",
                one.reference, other.reference
            )),
            (one, _) => Ok(one),
        }
    };
    if let Some(item) = one(&|_, own| is_the_items(own, subject))? {
        return Ok(Some(item));
    }
    one(&|item, own| is_the_items_elsewhere(&item.reference, own, subject))
}

/// Whether `subject` is the item whose own address is `own`: the address alone, with a fragment
/// or a query, or with one of [`ITEM_PAGES`] under it.
pub(crate) fn is_the_items(own: &str, subject: &str) -> bool {
    let Some(rest) = subject.strip_prefix(own) else {
        return false;
    };
    if rest.is_empty() || rest.starts_with(['#', '?']) {
        return true;
    }
    rest.strip_prefix('/').is_some_and(|page| {
        page.split(['/', '#', '?'])
            .next()
            .is_some_and(|segment| ITEM_PAGES.contains(&segment))
    })
}

/// Whether `subject` is the item `reference` at its own address `own` but for the host: a tracker
/// served on several hosts answers with one of them, and a record may hold another. Only for an
/// item whose reference and address have the same last part after a `/`, one that is no number, as
/// a key or an ask's id is: a pull request's number names nothing without its host. A tree has one
/// context source, so two trackers that give the same path and key are not told apart.
pub(crate) fn is_the_items_elsewhere(reference: &str, own: &str, subject: &str) -> bool {
    let last = reference.rsplit('/').next().unwrap_or_default();
    own.rsplit('/').next() == Some(last)
        && !last.bytes().all(|byte| byte.is_ascii_digit())
        && path_of(own)
            .zip(path_of(subject))
            .is_some_and(|(own, subject)| is_the_items(own, subject))
}

/// The path of a web address, without its host; `None` for an address of another scheme.
fn path_of(address: &str) -> Option<&str> {
    let (_, path) = address.strip_prefix("https://")?.split_once('/')?;
    Some(path)
}

/// Leaves `document` open, with the reason, when it says more than its items do, which is what
/// the ingest skill's rule says of a newer source. A record whose text already holds a
/// [`CLOSED_BY_STATE`] line for one of `items`, or a [`REVISIT_CLOSED`] line, was closed by a pass
/// and reopened since. One with a [`STILL_OPEN`] line for `items` in these states was read
/// against them already. One that cites a stored message written after the time `changed` gives
/// an item, `newest_cited` being the newest it cites, rests on a source newer than that item's
/// state. Unreadable when an item gives no such time to weigh a cited message against, or one
/// that is no RFC 3339 time.
fn says_more_than_its_items(
    document: &Doc,
    items: &[&Item],
    newest_cited: Option<&CitedMessage>,
    changed: fn(&Item) -> Option<&str>,
) -> std::result::Result<(), Verdict> {
    let text = uncited(&document.raw);
    if let Some(item) = items.iter().find(|item| {
        text.contains(&format!(
            "{CLOSED_BY_STATE} {} is ",
            uncited(&item.reference)
        ))
    }) {
        return Err(Verdict::Kept(format!(
            "it already holds a `{CLOSED_BY_STATE}` line for {}, so it was reopened after a \
             pass closed it",
            item.reference
        )));
    }
    if document
        .body()
        .lines()
        .any(|line| line.starts_with(REVISIT_CLOSED))
    {
        return Err(Verdict::Kept(format!(
            "it already holds a `{REVISIT_CLOSED}` line, so it was reopened after the revisit \
             judge closed it"
        )));
    }
    if matter::already_read(document, items) {
        return Err(Verdict::Kept(format!(
            "it already holds a `{STILL_OPEN}` line for its items, so they do not settle it"
        )));
    }
    let Some(cited) = newest_cited else {
        return Ok(());
    };
    let written = cited.ts.to_rfc3339_opts(SecondsFormat::Secs, true);
    for item in items {
        let updated_at = changed(item).ok_or_else(|| {
            unreadable(format!(
                "{} gives no time of its last change to weigh {}, written at {written}, against",
                item.reference, cited.pointer
            ))
        })?;
        let updated = DateTime::parse_from_rfc3339(updated_at).map_err(|_| {
            unreadable(format!(
                "{}'s last change is at {updated_at}, which is no RFC 3339 time",
                item.reference
            ))
        })?;
        if cited.ts > updated {
            return Err(Verdict::Kept(format!(
                "it cites {}, written at {written}, after {updated_at}, the time {} is read as of",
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
            closed_at: None,
            closing: None,
            closing_at: None,
            links: links.iter().map(|link| (*link).to_owned()).collect(),
            activity: Vec::new(),
            activity_omitted: 0,
            later_changes: Vec::new(),
            later_omitted: 0,
        }
    }

    /// The reference an item answers `subject` with, `None` for none.
    fn answer(items: &[Item], subject: &str) -> Result<Option<String>, String> {
        answering(items, subject).map(|item| item.map(|item| item.reference.clone()))
    }

    /// An item answers a subject that is its reference or its own address, alone, with a
    /// fragment or a query, or with a page under it that has no state of its own: another number
    /// is another item, and an ask's page under an issue is no page of the issue's.
    #[test]
    fn an_item_answers_its_reference_its_address_and_its_stateless_pages() {
        let items = [
            item("o/r#5", &["https://code.example/o/r/pull/5"]),
            item("OPS-4", &["https://tracker.example/OPS-4"]),
        ];
        for (subject, reference) in [
            ("o/r#5", "o/r#5"),
            ("https://code.example/o/r/pull/5", "o/r#5"),
            ("https://code.example/o/r/pull/5#discussion_r1", "o/r#5"),
            ("https://code.example/o/r/pull/5?tab=files", "o/r#5"),
            ("https://code.example/o/r/pull/5/files", "o/r#5"),
            ("https://code.example/o/r/pull/5/commits/0123abc", "o/r#5"),
            ("https://code.example/o/r/pull/5/checks", "o/r#5"),
            ("https://tracker.example/OPS-4/comments/1", "OPS-4"),
            ("https://tracker.example/OPS-4/artifacts/plan", "OPS-4"),
            ("https://tracker.example/OPS-4/messages/2#reply", "OPS-4"),
        ] {
            assert_eq!(
                answer(&items, subject),
                Ok(Some(reference.to_owned())),
                "{subject}"
            );
        }
        for subject in [
            "o/r#50",
            "https://code.example/o/r/pull/50",
            "https://code.example/o/r/pull/5files",
            "https://tracker.example/OPS-4/asks/1",
            "https://tracker.example/OPS-4/asks/1/comments/2",
        ] {
            assert_eq!(answer(&items, subject), Ok(None), "{subject}");
        }
    }

    /// A tracker answers with one address of an item it serves on several hosts, and a record may
    /// hold another: the same path on another host is the item, or its page, when the item's
    /// reference and address end in the same key or id. A number does not name an item without its
    /// host, and an item at the very address answers before one at the same path elsewhere.
    #[test]
    fn an_item_answers_its_address_on_another_host() {
        let items = [
            item("o/r#5", &["https://code.example/o/r/pull/5"]),
            item("code/o/r/6", &["https://code.example/o/r/pull/6"]),
            item("OPS-4", &["https://tracker.example/issues/OPS-4"]),
            item("other://OPS-4", &["https://other.example/issues/OPS-4"]),
            item(
                "tracker://OPS-4/ask/1a",
                &["https://tracker.example/issues/OPS-4/asks/1a"],
            ),
        ];
        for (subject, reference) in [
            ("https://tracker.example/issues/OPS-4", "OPS-4"),
            ("https://other.example/issues/OPS-4", "other://OPS-4"),
            (
                "https://old.example/issues/OPS-4/asks/1a",
                "tracker://OPS-4/ask/1a",
            ),
        ] {
            assert_eq!(
                answer(&items, subject),
                Ok(Some(reference.to_owned())),
                "{subject}"
            );
        }
        for subject in [
            "https://old.example/issues/OPS-40",
            "https://old.example/OPS-4",
            "https://old.example/issues/OPS-4/asks/2b",
            "https://old.example/o/r/pull/5",
            "https://old.example/o/r/pull/6",
            "http://old.example/issues/OPS-4",
        ] {
            assert_eq!(answer(&items, subject), Ok(None), "{subject}");
        }
        for subject in [
            "https://old.example/issues/OPS-4",
            "https://old.example/issues/OPS-4#b-1",
            "https://old.example/issues/OPS-4/comments/1",
            "https://old.example/issues/OPS-4/spec",
        ] {
            assert_eq!(
                answer(&items[2..3], subject),
                Ok(Some("OPS-4".to_owned())),
                "{subject}"
            );
            assert_eq!(
                answer(&items, subject),
                Err(format!(
                    "{subject} is answered by both OPS-4 and other://OPS-4"
                ))
            );
        }
    }

    /// Only an item's own address, its first link, answers for it: an ask lists its issue's page
    /// and an issue the pull requests that deliver it, and neither answers for those, whatever
    /// the order of the items. An ask's page is the ask's.
    #[test]
    fn only_an_items_own_address_answers_for_it() {
        let issue = item(
            "OPS-4",
            &[
                "https://tracker.example/OPS-4",
                "https://code.example/o/r/pull/5",
            ],
        );
        let ask = item(
            "tracker://OPS-4/ask/1",
            &[
                "https://tracker.example/OPS-4/asks/1",
                "https://tracker.example/OPS-4",
            ],
        );
        let pull = item("o/r#5", &["https://code.example/o/r/pull/5"]);
        for items in [
            [issue.clone(), ask.clone(), pull.clone()],
            [pull.clone(), ask.clone(), issue.clone()],
        ] {
            for (subject, reference) in [
                ("https://tracker.example/OPS-4/comments/1", "OPS-4"),
                ("https://code.example/o/r/pull/5", "o/r#5"),
                ("https://code.example/o/r/pull/5/files", "o/r#5"),
                (
                    "https://tracker.example/OPS-4/asks/1",
                    "tracker://OPS-4/ask/1",
                ),
            ] {
                assert_eq!(
                    answer(&items, subject),
                    Ok(Some(reference.to_owned())),
                    "{subject}"
                );
            }
        }
        let sibling = "https://tracker.example/OPS-4/asks/2";
        assert_eq!(answer(std::slice::from_ref(&ask), sibling), Ok(None));
        assert_eq!(
            answer(&[ask], "https://tracker.example/OPS-4/comments/1"),
            Ok(None)
        );
        assert_eq!(
            answer(&[issue], "https://code.example/o/r/pull/5"),
            Ok(None)
        );
    }

    /// Two items that both answer a subject leave no answer to pick: the subject is unreadable,
    /// naming both.
    #[test]
    fn two_items_answering_one_subject_are_refused() {
        let items = [
            item("OPS-4", &["https://tracker.example/OPS-4"]),
            item("OPS-4-copy", &["https://tracker.example/OPS-4"]),
        ];
        assert_eq!(
            answer(&items, "https://tracker.example/OPS-4/comments/1"),
            Err(
                "https://tracker.example/OPS-4/comments/1 is answered by both OPS-4 and \
                 OPS-4-copy"
                    .to_owned()
            )
        );
    }
}
