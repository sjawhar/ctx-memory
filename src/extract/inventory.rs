//! The record types the thread ingest knows: those whose verdicts it renders by the status
//! table, the metric series, and the hubs and pages it gives evidence only. A tree that holds a
//! type this list does not name holds records the extractor would treat as hubs without anyone
//! having decided so, so the inventory reports them.

/// Every record type the extractor names, a record with no type among them.
pub const KNOWN_TYPES: &[&str] = &[
    "question",
    "commitment",
    "decision",
    "meeting",
    "metric",
    "project",
    "ops",
    "person",
    "index",
    "note",
    "rules",
];

/// The types whose verdicts hold evidence and nothing else: code writes nothing to them.
pub const EVIDENCE_ONLY: &[&str] = &[
    "metric", "project", "ops", "person", "index", "note", "rules",
];

/// Whether a record of type `kind` takes evidence only; a record with no type does.
#[must_use]
pub fn evidence_only(kind: Option<&str>) -> bool {
    kind.is_none_or(|kind| EVIDENCE_ONLY.contains(&kind) || !KNOWN_TYPES.contains(&kind))
}

/// The paths of `records`, each `(path, type)`, whose type [`KNOWN_TYPES`] does not name.
#[must_use]
pub fn unknown(records: &[(String, Option<String>)]) -> Vec<String> {
    records
        .iter()
        .filter(|(_, kind)| {
            kind.as_deref()
                .is_some_and(|kind| !KNOWN_TYPES.contains(&kind))
        })
        .map(|(path, _)| path.clone())
        .collect()
}
