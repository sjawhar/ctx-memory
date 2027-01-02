//! The record types the thread ingest knows, in one table: for each type, the folder a new
//! record of it goes in, the fields that state its item and its date, the fields a verdict may
//! change, and the status each state the model gives sets. The checks, the renderer and the
//! verdict schema all read this table. A record whose type the table does not name is given
//! evidence only, as a hub or page is.

use serde::Serialize;

/// How a record of a type is written and what a verdict on it may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Shape {
    /// An item with an owner and a date: a question, commitment or decision. `item` is the
    /// field that states it, which is never rewritten, and `date` the field that holds its
    /// review or due date. `decided_by` says whether a new one may name who decided, and
    /// `from_row` whether a new one may be minted from a meeting's action row.
    Item {
        item: &'static str,
        date: &'static str,
        decided_by: bool,
        from_row: bool,
    },
    /// A meeting: its date, attendees, event and rows.
    Meeting,
    /// A metric value of a series, which a verdict gives evidence only and a newer value
    /// supersedes.
    Metric,
    /// A page a verdict gives evidence only and the extractor never mints: a project, ops,
    /// person, index, note or rules page.
    Page,
}

/// One record type.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct RecordType {
    pub name: &'static str,
    /// The folder a new record of this type goes in; `None` for a type the model may not mint.
    pub folder: Option<&'static str>,
    pub shape: Shape,
    /// The fields a verdict may change, each with its pointer and quote.
    pub changeable: &'static [&'static str],
    /// Each state the model may give, and the status code sets for it. A meeting's state is its
    /// status, and no state makes a meeting `closed`.
    pub states: &'static [(&'static str, &'static str)],
}

/// Every record type the extractor knows.
pub const TYPES: &[RecordType] = &[
    RecordType {
        name: "question",
        folder: Some("questions"),
        shape: Shape::Item {
            item: "question",
            date: "revisit_by",
            decided_by: false,
            from_row: false,
        },
        changeable: &["owner", "waiting_on", "revisit_by", "tracked_by"],
        states: &[
            ("open", "open"),
            ("answered", "answered"),
            ("deferred", "deferred"),
            ("withdrawn", "closed"),
            ("moot", "closed"),
            ("replaced", "superseded"),
        ],
    },
    RecordType {
        name: "commitment",
        folder: Some("commitments"),
        shape: Shape::Item {
            item: "what",
            date: "due",
            decided_by: false,
            from_row: true,
        },
        changeable: &["owner", "waiting_on", "due", "tracked_by"],
        states: &[
            ("open", "open"),
            ("done", "completed"),
            ("deferred", "deferred"),
            ("withdrawn", "closed"),
            ("replaced", "superseded"),
        ],
    },
    RecordType {
        name: "decision",
        folder: Some("decisions"),
        shape: Shape::Item {
            item: "statement",
            date: "revisit_by",
            decided_by: true,
            from_row: false,
        },
        changeable: &["owner", "waiting_on", "revisit_by", "tracked_by"],
        states: &[
            ("open", "open"),
            ("decided", "decided"),
            ("deferred", "deferred"),
            ("withdrawn", "closed"),
            ("replaced", "superseded"),
        ],
    },
    RecordType {
        name: "meeting",
        folder: Some("meetings"),
        shape: Shape::Meeting,
        changeable: &["date", "attendees"],
        states: &[
            ("scheduled", "scheduled"),
            ("held", "held"),
            ("unconfirmed", "unconfirmed"),
            ("cancelled", "cancelled"),
        ],
    },
    RecordType {
        name: "metric",
        folder: Some("metrics"),
        shape: Shape::Metric,
        changeable: &[],
        states: &[("current", "current")],
    },
    page("project"),
    page("ops"),
    page("person"),
    page("index"),
    page("note"),
    page("rules"),
];

const fn page(name: &'static str) -> RecordType {
    RecordType {
        name,
        folder: None,
        shape: Shape::Page,
        changeable: &[],
        states: &[],
    }
}

/// The type named `kind`, when the table names it.
#[must_use]
pub fn of(kind: &str) -> Option<&'static RecordType> {
    TYPES.iter().find(|record_type| record_type.name == kind)
}

/// The shape of a record of `kind`, when the table names the type.
#[must_use]
pub fn shape(kind: Option<&str>) -> Option<Shape> {
    kind.and_then(of).map(|record_type| record_type.shape)
}

/// The status a record of `kind` takes for `state`, or `None` when the type has no such state.
#[must_use]
pub fn status_of(kind: &str, state: &str) -> Option<&'static str> {
    of(kind)?
        .states
        .iter()
        .find(|(given, _)| *given == state)
        .map(|(_, status)| *status)
}

/// The state a new record of `kind` is written in when nothing shows `state`, which may be a status
/// too: an item is `open`, a meeting said to be held is `unconfirmed`, one said to be cancelled is
/// `scheduled`, and any other keeps `state`.
#[must_use]
pub fn unsettled<'s>(kind: &str, state: &'s str) -> &'s str {
    match shape(Some(kind)) {
        Some(Shape::Item { .. }) => "open",
        Some(Shape::Meeting) if state == "held" => "unconfirmed",
        Some(Shape::Meeting) if state == "cancelled" => "scheduled",
        _ => state,
    }
}

/// Where a new record of `kind` with `key` goes: its type's folder and the key, or `None` when
/// the model may not mint a record of that type.
#[must_use]
pub fn new_path(kind: &str, key: &str) -> Option<String> {
    of(kind)?.folder.map(|folder| format!("{folder}/{key}.md"))
}

/// Whether `state` moves a record of `kind` whose status is `status` to another status.
#[must_use]
pub fn changes_status(kind: Option<&str>, state: &str, status: Option<&str>) -> bool {
    kind.and_then(|kind| status_of(kind, state))
        .is_some_and(|to| Some(to) != status)
}

/// The fields a verdict may change on a record of `kind`.
#[must_use]
pub fn changeable(kind: Option<&str>) -> &'static [&'static str] {
    kind.and_then(of)
        .map_or(&[], |record_type| record_type.changeable)
}

/// Whether a record of type `kind` takes evidence only: a metric, a page, a type the table does
/// not name, or a record with no type.
#[must_use]
pub fn evidence_only(kind: Option<&str>) -> bool {
    kind.and_then(of)
        .is_none_or(|record_type| matches!(record_type.shape, Shape::Metric | Shape::Page))
}

/// Every `(type, state, status)` the table holds, in its order.
pub fn status_table() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    TYPES.iter().flat_map(|record_type| {
        record_type
            .states
            .iter()
            .map(|(state, status)| (record_type.name, *state, *status))
    })
}

/// The types the model may mint.
pub fn mintable() -> impl Iterator<Item = &'static str> {
    TYPES
        .iter()
        .filter(|record_type| record_type.folder.is_some())
        .map(|record_type| record_type.name)
}

/// The paths of `records`, each `(path, type)`, whose type the table does not name.
#[must_use]
pub fn unknown(records: &[(String, Option<String>)]) -> Vec<String> {
    records
        .iter()
        .filter(|(_, kind)| kind.as_deref().is_some_and(|kind| of(kind).is_none()))
        .map(|(path, _)| path.clone())
        .collect()
}
