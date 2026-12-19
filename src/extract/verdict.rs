//! The answer the model gives for one unit: a verdict for each given record, the new records
//! no given record holds, and a disposition for each new message nothing else cites. The model
//! gives it as the input of one tool, `submit_verdicts`, whose input schema is [`schema`].

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The tool the model must call, whose input is the answer.
pub const TOOL: &str = "submit_verdicts";

/// What an evidence entry says its message does to the item.
pub const BEARS: &[&str] = &[
    "settles",
    "defers",
    "replaces",
    "withdraws",
    "changes-field",
    "progress",
    "none",
];

/// The fields a verdict may change, each with its pointer and quote.
pub const FIELDS: &[&str] = &[
    "owner",
    "waiting_on",
    "due",
    "revisit_by",
    "tracked_by",
    "date",
    "attendees",
];

pub const REASONS: &[&str] = &["nothing-new", "not-a-record", "already-recorded"];

/// The record types the model may mint.
pub const MINTABLE: &[&str] = &["question", "commitment", "decision", "meeting", "metric"];

/// The most characters a new record's title holds.
pub const TITLE_CHARS: usize = 120;

/// The whole answer.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    pub records: Vec<RecordVerdict>,
    pub new_records: Vec<NewRecord>,
    pub dispositions: Vec<Disposition>,
}

/// The verdict on one given record, by the id the unit gave it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordVerdict {
    pub id: String,
    pub evidence: Vec<Evidence>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub state_pointer: Option<String>,
    #[serde(default)]
    pub state_quote: Option<String>,
    #[serde(default)]
    pub changes: Vec<FieldChange>,
    #[serde(default)]
    pub rows: Vec<RowOutcome>,
    /// For a `replaced` item: the path of the record that replaces it, or the key of a new
    /// record of this answer.
    #[serde(default)]
    pub superseded_by: Option<String>,
}

impl RecordVerdict {
    /// Whether the verdict holds evidence and nothing else.
    /// The state's message and its quote, when the verdict names both.
    #[must_use]
    pub fn pointed(&self) -> Option<(&str, &str)> {
        self.state_pointer
            .as_deref()
            .zip(self.state_quote.as_deref())
    }

    #[must_use]
    pub fn evidence_only(&self) -> bool {
        self.state.is_none()
            && self.state_pointer.is_none()
            && self.state_quote.is_none()
            && self.changes.is_empty()
            && self.rows.is_empty()
            && self.superseded_by.is_none()
    }
}

/// One message that bears on an item, with its words.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub pointer: String,
    pub quote: String,
    pub bears: String,
}

/// One field a message changes.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FieldChange {
    pub field: String,
    pub value: Value,
    pub pointer: String,
    pub quote: String,
}

/// The outcome a message gives a meeting record's row.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RowOutcome {
    pub row: String,
    pub outcome: String,
    pub pointer: String,
    pub quote: String,
}

/// An item no given record holds.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NewRecord {
    /// The file name the record takes, under its type's folder.
    pub key: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    /// The question, promise, statement or meeting title, by type.
    pub item: String,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub owner_note: Option<String>,
    /// A date a source states for it: the review date, the due date, or a meeting's date.
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub waiting_on: Vec<String>,
    pub quotes: Vec<NewQuote>,
    pub state: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub attendees: Vec<String>,
    /// A meeting's Calendar event.
    #[serde(default)]
    pub event: Option<String>,
    /// The action row of a given meeting record that mints this commitment.
    #[serde(default)]
    pub from_row: Option<FromRow>,
}

/// A quote a new record carries.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NewQuote {
    pub pointer: String,
    pub quote: String,
}

/// An action row of a given meeting record, by the record's id and the row's.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FromRow {
    pub id: String,
    pub row: String,
}

/// Why a new message needs no record.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Disposition {
    pub pointer: String,
    pub reason: String,
}

/// The tool's input schema.
#[must_use]
pub fn schema() -> &'static Value {
    &SCHEMA
}

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    let mut states: Vec<&str> = super::render::STATUS_TABLE
        .iter()
        .map(|(_, state, _)| *state)
        .collect();
    states.push("current");
    states.sort_unstable();
    states.dedup();
    let text = json!({"type": "string", "minLength": 1});
    let pointer = json!({"type": "string", "minLength": 1, "description": "A pointer the unit gives: a message of the thread or a cited excerpt."});
    let quote = json!({"type": "string", "minLength": 1, "description": "Words copied verbatim from the pointer's text, at most 30."});
    let nullable = json!({"type": ["string", "null"]});
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["records", "new_records", "dispositions"],
        "properties": {
            "records": {"type": "array", "items": {"$ref": "#/$defs/verdict"},
                        "description": "Exactly one verdict for each given id, records and candidates together."},
            "new_records": {"type": "array", "items": {"$ref": "#/$defs/new_record"}},
            "dispositions": {"type": "array", "items": {"$ref": "#/$defs/disposition"}}
        },
        "$defs": {
            "evidence": {
                "type": "object", "additionalProperties": false,
                "required": ["pointer", "quote", "bears"],
                "properties": {"pointer": pointer, "quote": quote, "bears": {"enum": BEARS}}
            },
            "verdict": {
                "type": "object", "additionalProperties": false,
                "required": ["id", "evidence"],
                "properties": {
                    "id": {"type": "string", "pattern": "^r[0-9]+$"},
                    "evidence": {"type": "array", "items": {"$ref": "#/$defs/evidence"}},
                    "state": {"enum": states},
                    "state_pointer": nullable,
                    "state_quote": nullable,
                    "changes": {"type": "array", "items": {"$ref": "#/$defs/change"}},
                    "rows": {"type": "array", "items": {"$ref": "#/$defs/row"}},
                    "superseded_by": nullable
                }
            },
            "change": {
                "type": "object", "additionalProperties": false,
                "required": ["field", "value", "pointer", "quote"],
                "properties": {
                    "field": {"enum": FIELDS},
                    "value": {"type": ["string", "array"], "items": text},
                    "pointer": pointer, "quote": quote
                }
            },
            "row": {
                "type": "object", "additionalProperties": false,
                "required": ["row", "outcome", "pointer", "quote"],
                "properties": {
                    "row": {"type": "string", "pattern": "^[da][0-9]+$"},
                    "outcome": {"type": "string", "minLength": 1, "maxLength": 300},
                    "pointer": pointer, "quote": quote
                }
            },
            "new_record": {
                "type": "object", "additionalProperties": false,
                "required": ["key", "type", "title", "item", "quotes", "state"],
                "properties": {
                    "key": {"type": "string", "pattern": "^[a-z0-9]+(-[a-z0-9]+)*$", "maxLength": 80},
                    "type": {"enum": MINTABLE},
                    "title": {"type": "string", "minLength": 1, "maxLength": TITLE_CHARS},
                    "item": text,
                    "owner": nullable,
                    "owner_note": nullable,
                    "date": {"type": ["string", "null"], "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$"},
                    "waiting_on": {"type": "array", "items": text},
                    "quotes": {"type": "array", "minItems": 1, "items": {
                        "type": "object", "additionalProperties": false,
                        "required": ["pointer", "quote"],
                        "properties": {"pointer": pointer, "quote": quote}
                    }},
                    "state": {"enum": states},
                    "name": nullable,
                    "value": {"type": ["number", "string", "null"]},
                    "unit": nullable,
                    "as_of": {"type": ["string", "null"], "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$"},
                    "attendees": {"type": "array", "items": text},
                    "event": nullable,
                    "from_row": {
                        "type": ["object", "null"], "additionalProperties": false,
                        "required": ["id", "row"],
                        "properties": {"id": {"type": "string", "pattern": "^r[0-9]+$"},
                                       "row": {"type": "string", "pattern": "^a[0-9]+$"}}
                    }
                }
            },
            "disposition": {
                "type": "object", "additionalProperties": false,
                "required": ["pointer", "reason"],
                "properties": {"pointer": pointer, "reason": {"enum": REASONS}}
            }
        }
    })
});

/// The validator of [`schema`], built once, or why it does not build.
static VALIDATOR: LazyLock<Result<jsonschema::Validator, String>> = LazyLock::new(|| {
    jsonschema::draft202012::options()
        .build(schema())
        .map_err(|error| format!("the verdict schema does not build: {error}"))
});

/// The answer in a tool's input, checked against [`schema`] first: the reasons it does not
/// match, one per error, when it does not.
///
/// # Errors
///
/// Returns the schema's errors, or why the input does not read as an answer.
pub fn parse(input: &Value) -> Result<Verdict, Vec<String>> {
    let validator = VALIDATOR.as_ref().map_err(|why| vec![why.clone()])?;
    let errors: Vec<String> = validator
        .iter_errors(input)
        .map(|error| {
            let at = error.instance_path().to_string();
            let at = if at.is_empty() { "/".to_owned() } else { at };
            format!("{at}: {error}")
        })
        .collect();
    if !errors.is_empty() {
        return Err(errors);
    }
    Verdict::deserialize(input).map_err(|error| vec![format!("the answer does not read: {error}")])
}
