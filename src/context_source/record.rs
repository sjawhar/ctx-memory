//! A record's tracked, record and raised reads from one run of the program.
//!
//! The three name many of the same items, so a run for each asks the systems behind the program
//! for the same items three times. [`read`] runs it once, on the subjects of all three, and gives
//! each scope the answer its own read would give: the items its subjects name, in their order,
//! cleaned and bounded as that read cleans and bounds them.
//!
//! The program does not say which subject an item answers, and it bounds its whole answer. So a
//! scope gets an answer only where the run shows what its own read would have given, and `None`
//! elsewhere: when the union has no room for its subjects, when an item may be one of theirs and
//! may not be, or when the other scopes' items may have taken room theirs would have had. Its
//! caller then reads that scope by itself.

use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    is_github, log_line, scope, Asks, Limits, Prepared, Ran, Scope, WindowContext, ACTIVITY_BYTES,
    ANSWER_BYTES, CLOSING_CHARS, ENTRIES_EACH_END, ITEM_BYTES, MAX_LATER_CHANGES, MAX_SUBJECTS,
    SUBJECT_BYTES,
};
use crate::settle::{is_the_items, is_the_items_elsewhere};

/// The answers of a record's three reads, as `GET /v1/context?scopes=<path>` gives them: each is
/// what its own read answers, or `None` where one run cannot show it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RecordContext {
    pub tracked: Option<WindowContext>,
    pub record: Option<WindowContext>,
    pub raised: Option<WindowContext>,
}

impl RecordContext {
    /// The answer for a tree with no context source: each read's is empty.
    #[must_use]
    pub fn empty(window: &str) -> Self {
        let empty = || Some(WindowContext::empty(window));
        Self {
            tracked: empty(),
            record: empty(),
            raised: empty(),
        }
    }

    /// Whether the program ran and gave no context.
    #[must_use]
    pub fn unavailable(&self) -> bool {
        [&self.tracked, &self.record, &self.raised]
            .into_iter()
            .flatten()
            .any(|answer| answer.unavailable.is_some())
    }
}

/// What the three reads of one record need, read from the tree by [`prepare`].
pub struct PreparedRecord {
    tracked: Prepared,
    record: Prepared,
    raised: Prepared,
}

/// Reads what each of the three reads of the record at `path` needs, while the tree is held.
/// Each asks for what `asks` names, but only the record read for later changes: its subjects hold
/// the other two's.
///
/// # Errors
///
/// As [`scope::prepare`].
pub fn prepare(
    context: &crate::context::Context,
    path: &str,
    limits: Limits,
    asks: Asks,
) -> Result<Option<PreparedRecord>> {
    let prepare = |scope: Scope<&str>, asks: Asks| -> Result<Option<Prepared>> {
        scope::prepare(context, scope, limits)?
            .map(|prepared| prepared.asking(context, asks))
            .transpose()
    };
    let states = Asks {
        later: false,
        ..asks
    };
    let (Some(tracked), Some(record), Some(raised)) = (
        prepare(Scope::Tracked(path), states)?,
        prepare(Scope::Record(path), asks)?,
        prepare(Scope::Raised(path), states)?,
    ) else {
        return Ok(None);
    };
    Ok(Some(PreparedRecord {
        tracked,
        record,
        raised,
    }))
}

/// Runs the program once for a record's three reads and answers each. One line on standard error
/// says what the run did.
#[must_use]
pub fn read(prepared: PreparedRecord) -> RecordContext {
    let started = Instant::now();
    let PreparedRecord {
        tracked,
        record,
        raised,
    } = prepared;
    let union = union(&tracked, &record, &raised);
    let ran = union.run();
    let elapsed = started.elapsed();
    let run = Run::of(&union, &ran);
    let later = record.asks.later;
    let tracked = run.answer(tracked);
    let record = run.answer(record);
    // A record read that left something out has the raised read ask for the later changes too,
    // which this run asked for the record read's subjects alone.
    let raised_asks_later =
        later && !raised.subjects.is_empty() && record.as_ref().is_none_or(WindowContext::left_out);
    let raised = (!raised_asks_later).then(|| run.answer(raised)).flatten();
    let detail = ran.detail.clone();
    eprintln!(
        "{}",
        log_line(&union.answer(ran), elapsed, detail.as_deref())
    );
    RecordContext {
        tracked,
        record,
        raised,
    }
}

/// The one read whose subjects are the record read's, then those only the tracked and the raised
/// read name. A scope whose subjects would take the union past the program's limits
/// ([`MAX_SUBJECTS`], [`SUBJECT_BYTES`]) adds none.
fn union(tracked: &Prepared, record: &Prepared, raised: &Prepared) -> Prepared {
    let mut subjects = record.subjects.clone();
    for scope in [tracked, raised] {
        let more: Vec<String> = scope
            .subjects
            .iter()
            .filter(|subject| !subjects.contains(subject))
            .cloned()
            .collect();
        let bytes: usize = subjects.iter().chain(&more).map(String::len).sum();
        if subjects.len() + more.len() <= MAX_SUBJECTS && bytes <= SUBJECT_BYTES {
            subjects.extend(more);
        }
    }
    Prepared {
        window: record.window.clone(),
        config: record.config.clone(),
        subjects,
        subjects_dropped: 0,
        schemes: record.schemes.clone(),
        seconds: record.seconds,
        newest_cited: None,
        closing: !(tracked.subjects.is_empty() && raised.subjects.is_empty()),
        asks: record.asks,
        later_of: record.later_of.clone(),
        authors: record.authors.clone(),
    }
}

/// What a subject of the union has in the run's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Named {
    /// No item, as its own run would give none.
    Nothing,
    /// The item at this place.
    Item(usize),
    /// An item may be its own, and it may not.
    Unsure,
}

/// What names an item, as the program printed it.
struct Name<'a> {
    reference: &'a str,
    /// Its own address, its first link.
    own: Option<&'a str>,
}

impl<'a> Name<'a> {
    fn of(item: &'a Value) -> Option<Self> {
        Some(Self {
            reference: item.get("ref")?.as_str()?.trim(),
            own: item
                .get("links")
                .and_then(|links| links.get(0))
                .and_then(Value::as_str)
                .map(str::trim),
        })
    }

    /// Whether `subject` is the item's reference or its own address.
    fn is(&self, subject: &str) -> bool {
        self.reference == subject
            || self.own.is_some_and(|own| {
                is_the_items(own, subject)
                    || github_item(own).is_some_and(|item| github_item(subject) == Some(item))
            })
    }

    /// Whether `subject` is the item's own address on another host.
    fn is_elsewhere(&self, subject: &str) -> bool {
        self.own
            .is_some_and(|own| is_the_items_elsewhere(self.reference, own, subject))
    }

    /// Whether the program may have answered `subject`, which is not known to be this item, with
    /// it: a GitHub item that moved comes back at its new address, and a page of an unknown form
    /// may be a page of the item whose key is part of its path.
    fn may_be(&self, subject: &str) -> bool {
        let key = self.reference.rsplit('/').next().unwrap_or_default();
        github_item(subject).is_some() && self.own.is_some_and(is_github)
            || subject
                .split(['/', '?', '#'])
                .any(|part| part.eq_ignore_ascii_case(key))
    }
}

/// The repository, in lower case, and the number of the issue or pull request whose page, or a
/// page under it, is `address`.
fn github_item(address: &str) -> Option<(String, &str)> {
    if !is_github(address) {
        return None;
    }
    let mut parts = address.splitn(4, '/').nth(3)?.split('/');
    let (owner, repository, kind, rest) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let number = rest.split(['?', '#']).next()?;
    let numbered = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
    (matches!(kind, "issues" | "pull") && numbered)
        .then(|| (format!("{owner}/{repository}").to_ascii_lowercase(), number))
}

/// One run for the union, and what it shows of each scope.
struct Run<'a> {
    union: &'a Prepared,
    ran: &'a Ran,
    /// What each subject of the union has, in their order.
    named: Vec<Named>,
    /// Whether some item is no subject's for certain, so that any scope may own it.
    stray: bool,
    /// The bytes of the answer without the items' activity and later changes.
    bytes: usize,
}

impl<'a> Run<'a> {
    fn of(union: &'a Prepared, ran: &'a Ran) -> Self {
        let known: Vec<Option<Name<'_>>> = ran.items.iter().map(Name::of).collect();
        let named: Vec<Named> = union
            .subjects
            .iter()
            .map(|subject| named(&known, subject))
            .collect();
        let stray = (0..known.len()).any(|place| !named.contains(&Named::Item(place)));
        let items: usize = ran.items.iter().map(state_bytes).sum();
        Self {
            bytes: ANSWER_BYTES.saturating_sub(union.budget()) + items,
            union,
            ran,
            named,
            stray,
        }
    }

    /// What the read `scope` describes answers, or `None` where this run does not show it.
    fn answer(&self, scope: Prepared) -> Option<WindowContext> {
        if scope.subjects.is_empty() {
            return Some(scope.answer(Ran::default()));
        }
        let holds = |subject| self.union.subjects.contains(subject);
        if !scope.subjects.iter().all(holds) {
            return None;
        }
        if self.ran.unavailable.is_some() {
            return Some(scope.answer(self.ran.clone()));
        }
        let whole = scope.subjects == self.union.subjects;
        let same_closing = scope.closing == self.union.closing;
        let same_later = scope.asks.later == self.union.asks.later;
        // Room for one more item with closing words of the longest kind: the program left out
        // none for want of it.
        let full = self.bytes + ITEM_BYTES + 4 * CLOSING_CHARS > ANSWER_BYTES;
        if full && !(whole && same_closing && same_later) {
            return None;
        }
        let items = if whole {
            self.ran.items.clone()
        } else {
            self.items_of(&scope.subjects)?
        };
        // The items' activity and later changes had the room they have in the scope's own read,
        // whatever closing words took of the answer.
        let same_room =
            whole && same_later && (same_closing || self.bytes + ACTIVITY_BYTES <= ANSWER_BYTES);
        let asks = scope.asks != Asks::default();
        if asks
            && !same_room
            && (self.ran.activity_dropped > 0
                || items.iter().any(|item| gave_way(item, scope.asks)))
        {
            return None;
        }
        Some(scope.answer(Ran {
            items,
            activity_dropped: if asks { self.ran.activity_dropped } else { 0 },
            ..Ran::default()
        }))
    }

    /// The items `subjects` name, each at the first of them that names it, as the program orders
    /// them; `None` when one of the items may be theirs and may not be.
    fn items_of(&self, subjects: &[String]) -> Option<Vec<Value>> {
        if self.stray {
            return None;
        }
        let mut places: Vec<usize> = Vec::new();
        for subject in subjects {
            let known = self.union.subjects.iter().position(|one| one == subject)?;
            match self.named.get(known)? {
                Named::Nothing => {}
                Named::Item(place) if places.contains(place) => {}
                Named::Item(place) => places.push(*place),
                Named::Unsure => return None,
            }
        }
        places
            .into_iter()
            .map(|place| self.ran.items.get(place).cloned())
            .collect()
    }
}

/// What `subject` has among the items `names` names.
fn named(names: &[Option<Name<'_>>], subject: &str) -> Named {
    let places = |is: &dyn Fn(&Name<'_>) -> bool| -> Vec<usize> {
        names
            .iter()
            .enumerate()
            .filter(|(_, name)| name.as_ref().is_some_and(is))
            .map(|(place, _)| place)
            .collect()
    };
    let mut known = places(&|name| name.is(subject));
    if known.is_empty() {
        known = places(&|name| name.is_elsewhere(subject));
    }
    match known.as_slice() {
        [place] => Named::Item(*place),
        [] if places(&|name| name.may_be(subject)).is_empty() => Named::Nothing,
        _ => Named::Unsure,
    }
}

/// The bytes of `item` as JSON, without its activity and later changes.
fn state_bytes(item: &Value) -> usize {
    let extras = [
        "activity",
        "activity_omitted",
        "later_changes",
        "later_omitted",
    ];
    let extra: usize = extras
        .iter()
        .filter_map(|field| item.get(field))
        .map(json_bytes)
        .sum();
    json_bytes(item).saturating_sub(extra)
}

fn json_bytes(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |json| json.len())
}

/// Whether the program may have left out entries or changes of `item` for want of room, among
/// those `asks` asks for: it counts some left out and gives fewer than an item keeps.
fn gave_way(item: &Value, asks: Asks) -> bool {
    let short = |kept: &str, left_out: &str, most: usize| {
        let kept = item.get(kept).and_then(Value::as_array).map_or(0, Vec::len);
        let left_out = item.get(left_out).and_then(Value::as_u64).unwrap_or(0);
        left_out > 0 && kept < most
    };
    asks.since.is_some() && short("activity", "activity_omitted", 2 * ENTRIES_EACH_END)
        || asks.later && short("later_changes", "later_omitted", MAX_LATER_CHANGES)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::context_source::tests::config;
    use crate::eligibility::GithubAgents;
    use crate::pointer::Schemes;

    fn reading(subjects: &[&str], closing: bool, asks: Asks) -> Prepared {
        Prepared {
            window: "record:decisions/a.md".to_owned(),
            config: config(None, &[]),
            subjects: subjects
                .iter()
                .map(|subject| (*subject).to_owned())
                .collect(),
            subjects_dropped: 0,
            schemes: Schemes::new(Vec::new()),
            seconds: 60,
            newest_cited: None,
            closing,
            asks,
            later_of: Vec::new(),
            authors: GithubAgents::default(),
        }
    }

    fn item(reference: &str, own: &str) -> Value {
        json!({"ref": reference, "title": "The widget order", "status": "open", "links": [own]})
    }

    fn ran(items: Vec<Value>) -> Ran {
        Ran {
            items,
            ..Ran::default()
        }
    }

    /// The references of the items a read of `subjects` gets from a run on `union` that gave
    /// `items`; `None` when it gets no answer.
    fn given(union: &[&str], items: &[Value], subjects: &[&str]) -> Option<Vec<String>> {
        let union = reading(union, true, Asks::default());
        let ran = ran(items.to_vec());
        Run::of(&union, &ran)
            .answer(reading(subjects, true, Asks::default()))
            .map(|answer| {
                answer
                    .items
                    .into_iter()
                    .map(|item| item.reference)
                    .collect()
            })
    }

    const PULL: &str = "https://github.com/example-org/widgets/pull/12";
    const ISSUE: &str = "https://github.com/Example-Org/widgets/issues/12";

    /// An item is a subject's by its reference, its own address with a page under it, the other
    /// form of a GitHub item's address in any case, or its address on another host, and a scope
    /// gets its items in the order of its own subjects.
    #[test]
    fn a_scope_gets_the_items_its_subjects_name_in_their_order() {
        let items = [
            item("OPS-1", "https://tracker.example/OPS-1"),
            item("github:example-org/widgets#12", PULL),
            item("OPS-2", "https://tracker.example/OPS-2"),
        ];
        let union = [
            "OPS-1",
            ISSUE,
            "https://old-tracker.example/OPS-2",
            "OPS-3",
            "https://tracker.example/OPS-1/comments/4",
            "https://github.com/example-org/widgets/pull/12/files#r1",
        ];
        for (subjects, references) in [
            (
                vec!["https://old-tracker.example/OPS-2", "OPS-3", ISSUE],
                vec!["OPS-2", "github:example-org/widgets#12"],
            ),
            (
                vec![
                    "https://github.com/example-org/widgets/pull/12/files#r1",
                    ISSUE,
                    "https://tracker.example/OPS-1/comments/4",
                ],
                vec!["github:example-org/widgets#12", "OPS-1"],
            ),
            (vec!["OPS-3"], vec![]),
            (vec![], vec![]),
        ] {
            assert_eq!(
                given(&union, &items, &subjects),
                Some(references.into_iter().map(str::to_owned).collect()),
                "{subjects:?}"
            );
        }
        assert_eq!(given(&union, &items, &["OPS-4"]), None, "never asked");
    }

    /// A scope gets no answer when one of the items may be its own: one no subject names, a
    /// GitHub item that may be the moved form of one of its subjects, the item whose key a page of
    /// an unknown form holds, and two items that answer one subject. A scope that names none of
    /// these still gets its answer, but for an item no subject names, which may be any scope's.
    /// The scope whose subjects the run was asked gets every item.
    #[test]
    fn an_item_that_may_be_a_scopes_leaves_it_without_an_answer() {
        let ops = item("OPS-1", "https://tracker.example/OPS-1");
        let pull = item("github:example-org/widgets#12", PULL);
        let moved = "https://github.com/example-org/gadgets/issues/3";
        let page = "https://tracker.example/boards/ops-1/view";
        for (union, items, unsure) in [
            (
                vec!["OPS-1", ISSUE, moved],
                vec![ops.clone(), pull.clone()],
                moved,
            ),
            (
                vec!["OPS-1", ISSUE, page],
                vec![ops.clone(), pull.clone()],
                page,
            ),
            (
                vec!["OPS-1", ISSUE, "https://tracker.example/OPS-9"],
                vec![
                    ops.clone(),
                    pull.clone(),
                    item("OPS-9", "https://tracker.example/OPS-9"),
                    item("tracker://OPS-9", "https://tracker.example/OPS-9"),
                ],
                "https://tracker.example/OPS-9",
            ),
        ] {
            assert_eq!(given(&union, &items, &[unsure]), None, "{unsure}");
            assert!(given(&union, &items, &union).is_some(), "{unsure}");
        }
        let union = ["OPS-1", ISSUE, moved];
        let items = [ops.clone(), pull.clone()];
        assert_eq!(
            given(&union, &items, &["OPS-1"]),
            Some(vec!["OPS-1".to_owned()])
        );
        for stray in [
            item(
                "github:example-org/gizmos#8",
                "https://github.com/example-org/gizmos/issues/8",
            ),
            json!({"title": "It has no reference", "status": "open"}),
            json!("no object"),
        ] {
            let items = [ops.clone(), pull.clone(), stray];
            assert_eq!(given(&["OPS-1", ISSUE], &items, &["OPS-1"]), None);
        }
    }

    /// What the program left out for want of room it may have had room for in a scope's own read:
    /// an item past a full answer, and activity that is short of what an item keeps. A read that
    /// asks for no activity has none missing, and an item that keeps all it may lost the entries
    /// between to no other item.
    #[test]
    fn room_the_other_scopes_took_leaves_a_scope_without_an_answer() -> Result<()> {
        let since = Asks {
            since: Some("2026-11-01T00:00:00Z".parse()?),
            later: false,
        };
        let entries = |count: usize| {
            (0..count)
                .map(|minute| {
                    json!({"at": format!("2026-11-02T10:{minute:02}:00Z"), "author": "ada",
                           "text": "Still owed."})
                })
                .collect::<Vec<_>>()
        };
        let busy = |kept: usize| {
            let mut busy = item("OPS-1", "https://tracker.example/OPS-1");
            if let Some(fields) = busy.as_object_mut() {
                fields.insert("activity".to_owned(), json!(entries(kept)));
                fields.insert("activity_omitted".to_owned(), json!(4));
            }
            busy
        };
        let quiet = item("OPS-2", "https://tracker.example/OPS-2");
        let subjects = ["OPS-1", "OPS-2"];
        let answered = |asks: Asks, ran: &Ran, scope: &[&str]| {
            let union = reading(&subjects, true, asks);
            Run::of(&union, ran)
                .answer(reading(scope, true, asks))
                .is_some()
        };
        let short = ran(vec![busy(3), quiet.clone()]);
        assert!(!answered(since, &short, &["OPS-1"]));
        assert!(answered(since, &short, &["OPS-2"]));
        assert!(answered(since, &short, &subjects));
        assert!(answered(Asks::default(), &short, &["OPS-1"]));
        let kept = ran(vec![busy(2 * ENTRIES_EACH_END), quiet.clone()]);
        assert!(answered(since, &kept, &["OPS-1"]));
        let dropped = Ran {
            activity_dropped: 1,
            ..kept
        };
        assert!(!answered(since, &dropped, &["OPS-2"]));
        assert!(answered(since, &dropped, &subjects));

        let mut long = quiet;
        if let Some(fields) = long.as_object_mut() {
            fields.insert(
                "closing".to_owned(),
                json!("e".repeat(ANSWER_BYTES - 8_000)),
            );
        }
        let full = ran(vec![item("OPS-1", "https://tracker.example/OPS-1"), long]);
        assert!(!answered(Asks::default(), &full, &["OPS-1"]));
        assert!(answered(Asks::default(), &full, &subjects));
        Ok(())
    }

    /// The union is the record read's subjects, then what the others add, and a scope that would
    /// take it past the program's limit of subjects or of bytes adds nothing.
    #[test]
    fn the_union_stays_within_the_programs_limits() {
        let union_of = |tracked: &[&str], record: &[&str], raised: &[&str]| {
            union(
                &reading(tracked, true, Asks::default()),
                &reading(record, false, Asks::default()),
                &reading(raised, true, Asks::default()),
            )
        };
        let both = union_of(&["OPS-2", "OPS-3"], &["OPS-1", "OPS-2"], &[ISSUE]);
        assert_eq!(both.subjects, ["OPS-1", "OPS-2", "OPS-3", ISSUE]);
        assert!(both.closing);
        assert!(!union_of(&[], &["OPS-1"], &[]).closing);

        let keys: Vec<String> = (0..MAX_SUBJECTS - 1).map(|n| format!("OPS-{n}")).collect();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let full = union_of(&["OPS-100", "OPS-101"], &keys, &[ISSUE]);
        assert_eq!(full.subjects.len(), MAX_SUBJECTS);
        assert_eq!(full.subjects.last().map(String::as_str), Some(ISSUE));

        let long = "x".repeat(SUBJECT_BYTES - 4);
        let heavy = union_of(&["OPS-1"], &[&long], &["AB-1"]);
        assert_eq!(heavy.subjects, [long.as_str(), "AB-1"]);
    }
}
