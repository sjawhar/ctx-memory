//! The answer the model gives for one unit: a verdict for each given record, the new records
//! no given record holds, and a disposition for each new message nothing else cites. The model
//! gives it as the input of one tool, `submit_verdicts`. The tool is strict, so the service holds
//! the input to the schema it is sent, [`ASKED_SCHEMA`]; code then checks it against [`schema`].

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::inventory;

/// The tool the model must call, whose input is the answer.
pub const TOOL: &str = "submit_verdicts";

/// The input schema the tool is sent with. The service compiles a strict tool's schema, and
/// refuses [`schema`] itself as too large: each field that may be left out or null multiplies what
/// it compiles. So this one requires every field and takes an empty one for none, which [`parse`]
/// drops, and it holds no pattern or length, which [`schema`] checks and a description tells. The model writes the fields
/// in the order they stand here, so a verdict's evidence and what remains come before its state, and
/// the dispositions come last.
pub const ASKED_SCHEMA: &str = include_str!("asked-schema.json");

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

pub const REASONS: &[&str] = &["nothing-new", "not-a-record", "already-recorded"];

/// What the model reads of a new meeting's `event`.
const EVENT: &str = "A meeting's Calendar event, by its pointer. For the one meeting that a message of the unit holds the notes or the transcript of, that message's pointer: code puts the event in its place. Empty for every other meeting, such as one that the notes only speak of.";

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
    /// What the item promises or asks that no message shows yet. Nothing is written from it: the
    /// model gives it between the evidence and the state so that it compares the two before it
    /// says whether the item is settled, which it otherwise calls `progress` when a message shows
    /// the result of a promise without naming the promise.
    #[serde(default)]
    pub remains: Option<String>,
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
    /// The state's message and its quote, when the verdict names both.
    #[must_use]
    pub fn pointed(&self) -> Option<(&str, &str)> {
        self.state_pointer
            .as_deref()
            .zip(self.state_quote.as_deref())
    }

    /// Whether the verdict holds evidence and nothing else that would be written.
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

/// The outcome a message gives a meeting record's row. The model answers every open row, the words
/// before the outcome, and gives an empty outcome when they show none; [`parse`] drops such a row.
/// Asked only for the rows that have an outcome, it passes over a message that does not name them.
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
    /// Who decided, for a new decision.
    #[serde(default)]
    pub decided_by: Option<String>,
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

/// The schema an answer is checked against, its empty optional fields dropped.
#[must_use]
pub fn schema() -> &'static Value {
    &SCHEMA
}

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    let mut states: Vec<&str> = inventory::status_table()
        .map(|(_, state, _)| state)
        .collect();
    states.sort_unstable();
    states.dedup();
    let mut fields: Vec<&str> = Vec::new();
    for field in inventory::TYPES.iter().flat_map(|kind| kind.changeable) {
        if !fields.contains(field) {
            fields.push(field);
        }
    }
    let mintable: Vec<&str> = inventory::mintable().collect();
    let text = json!({"type": "string", "minLength": 1});
    let pointer = json!({"type": "string", "minLength": 1, "description": "A pointer the unit gives: a message of the thread or a cited excerpt."});
    let quote = json!({"type": "string", "minLength": 1, "description": "Words copied verbatim from the pointer's text, at most 30."});
    let nullable = json!({"type": ["string", "null"]});
    let day = json!({"type": ["string", "null"], "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$", "description": "YYYY-MM-DD."});
    let new_record = json!({
        "type": "object", "additionalProperties": false,
        "required": ["key", "type", "title", "item", "quotes", "state"],
        "properties": {
            "key": {"type": "string", "pattern": "^[a-z0-9]+(-[a-z0-9]+)*$", "maxLength": 80,
                    "description": "Lower-case words and digits joined by hyphens, at most 80 characters."},
            "type": {"enum": mintable},
            "title": {"type": "string", "minLength": 1, "maxLength": TITLE_CHARS,
                      "description": format!("At most {TITLE_CHARS} characters.")},
            "item": text,
            "owner": nullable,
            "owner_note": nullable,
            "date": day,
            "waiting_on": {"type": "array", "items": text},
            "decided_by": nullable,
            "quotes": {"type": "array", "minItems": 1, "items": {
                "type": "object", "additionalProperties": false,
                "required": ["pointer", "quote"],
                "properties": {"pointer": pointer, "quote": quote}
            }},
            "state": {"enum": states},
            "name": nullable,
            "value": {"type": ["number", "string", "null"]},
            "unit": {"type": ["string", "null"], "description": "What the value counts or measures. A metric always has one."},
            "as_of": day,
            "attendees": {"type": "array", "items": text},
            "event": {"type": ["string", "null"], "description": EVENT},
            "from_row": {
                "type": ["object", "null"], "additionalProperties": false,
                "description": "The action row of a given meeting record that the commitment comes from: the record's id and the row's, or both empty when it comes from none. A meeting that is a new record of the answer has no rows.",
                "required": ["id", "row"],
                "properties": {"id": {"type": "string", "pattern": "^r[0-9]+$"},
                               "row": {"type": "string", "pattern": "^a[0-9]+$"}}
            }
        }
    });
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
                    "remains": {"type": ["string", "null"], "description": "What the item promises or asks that no message shows yet; empty when nothing remains."},
                    "state": {"enum": states},
                    "state_pointer": {"type": ["string", "null"], "description": "Given together with state_quote, or both empty."},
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
                    "field": {"enum": fields},
                    "value": {"type": ["string", "array"], "items": text},
                    "pointer": pointer, "quote": quote
                }
            },
            "row": {
                "type": "object", "additionalProperties": false,
                "required": ["row", "outcome", "pointer", "quote"],
                "properties": {
                    "row": {"type": "string", "pattern": "^[da][0-9]+$"},
                    "outcome": {"type": "string", "minLength": 1, "maxLength": 300, "description": "At most 300 characters."},
                    "pointer": pointer, "quote": quote
                }
            },
            "new_record": new_record,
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

/// Why code refuses an answer: what it is about (a given id, a new record's key, a pointer, a
/// path or a place in the answer), a short name for the rule it breaks, and the full words the
/// model is sent back. A log line names only the rule and what it is about, since the words
/// may quote source text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reason {
    pub about: String,
    pub kind: &'static str,
    pub detail: String,
}

impl Reason {
    #[must_use]
    pub fn new(kind: &'static str, about: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            about: about.into(),
            kind,
            detail: detail.into(),
        }
    }

    /// The rule and what it is about, as a log line names them: what it is about as a JSON
    /// string, since the model may have chosen it.
    #[must_use]
    pub fn summary(&self) -> String {
        format!("{} {}", self.kind, super::line::quoted(&self.about))
    }
}

/// `input` as `shape`, a part of [`schema`], describes it, without the optional fields it gives
/// empty: [`ASKED_SCHEMA`] has the model give every field.
fn without_empty(input: &Value, shape: &Value) -> Value {
    let named = shape
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|name| schema().pointer(name.trim_start_matches('#')));
    let shape = named.unwrap_or(shape);
    let part = |at: &str| shape.get(at).unwrap_or(&Value::Null);
    match input {
        Value::Array(items) => items
            .iter()
            .map(|item| without_empty(item, part("items")))
            .collect(),
        Value::Object(fields) => fields
            .iter()
            .filter(|(name, value)| {
                let required = part("required").as_array();
                required.is_some_and(|names| names.iter().any(|known| known == *name))
                    || part("properties").get(name).is_none()
                    || !is_empty(value)
            })
            .map(|(name, value)| {
                let shape = part("properties").get(name).unwrap_or(&Value::Null);
                (name.clone(), without_empty(value, shape))
            })
            .collect(),
        _ => input.clone(),
    }
}

/// `answer` without the rows its verdicts give an empty outcome: no message shows what came of them,
/// so nothing is written to them, whatever words the model found near them.
fn without_open_rows(mut answer: Value) -> Value {
    let verdicts = answer.get_mut("records").and_then(Value::as_array_mut);
    for verdict in verdicts.into_iter().flatten() {
        if let Some(rows) = verdict.get_mut("rows").and_then(Value::as_array_mut) {
            rows.retain(|row| row.get("outcome").is_none_or(|outcome| !is_empty(outcome)));
        }
    }
    answer
}

/// `answer` without each `from_row` that names a new record of the answer: a meeting it mints has no
/// action rows yet, so no commitment comes from one. One that names anything else is checked as it is,
/// and so is one with the form of a given record's id, which a new record's key may have too.
#[must_use]
pub fn without_unwritten_rows(mut answer: Value) -> Value {
    let given = |id: &Value| {
        id.as_str()
            .and_then(|id| id.strip_prefix('r'))
            .is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|digit| digit.is_ascii_digit())
            })
    };
    let new_records = answer.get_mut("new_records").and_then(Value::as_array_mut);
    if let Some(new_records) = new_records {
        let keys: Vec<Value> = new_records
            .iter()
            .filter_map(|new| new.get("key").cloned())
            .collect();
        for new in new_records.iter_mut().filter_map(Value::as_object_mut) {
            if new
                .get("from_row")
                .and_then(|from| from.get("id"))
                .is_some_and(|id| keys.contains(id) && !given(id))
            {
                new.remove("from_row");
            }
        }
    }
    answer
}

/// Whether `value` stands for no value: an empty text or list, or an object of nothing else.
fn is_empty(value: &Value) -> bool {
    match value {
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.values().all(is_empty),
        _ => false,
    }
}

/// The answer in a tool's input, its empty optional fields, its rows with no outcome and each
/// `from_row` onto a meeting it mints dropped, checked against [`schema`]
/// first: the reasons it does not match, one per error, when it does not.
///
/// # Errors
///
/// Returns the schema's errors, or why the input does not read as an answer.
pub fn parse(input: &Value) -> Result<Verdict, Vec<Reason>> {
    let validator = VALIDATOR
        .as_ref()
        .map_err(|why| vec![Reason::new("schema", "/", why.clone())])?;
    let input = &without_unwritten_rows(without_open_rows(without_empty(input, schema())));
    let errors: Vec<Reason> = validator
        .iter_errors(input)
        .map(|error| {
            let at = error.instance_path().to_string();
            let at = if at.is_empty() { "/".to_owned() } else { at };
            Reason::new("schema", at.clone(), format!("{at}: {error}"))
        })
        .collect();
    if !errors.is_empty() {
        return Err(errors);
    }
    Verdict::deserialize(input).map_err(|error| {
        vec![Reason::new(
            "schema",
            "/",
            format!("the answer does not read: {error}"),
        )]
    })
}
