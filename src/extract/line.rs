//! The lines `ctx extract` prints for the job log: one `message_end` line for each model call,
//! in the shape the runner's session summary writes (`runner/lib/sessions.sh`, `turn_line`), so
//! the cost metric, the refusal alert and `runner/thread-report.sh` take them as they take a
//! session's; a cost-0 line for a thread that makes no call; and one `extract_end` line when a
//! thread ends, which carries the window its ledger entry covers and which those readers pass
//! over, since its type is another and it has no cost.

use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Deserialize;
use serde_json::{json, Map, Value};

/// A call's tokens, by the names the `message_end` line gives them. A call is far below
/// 2^32 tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u32,
    pub cache_read: u32,
    pub cache_write: u32,
    pub output: u32,
}

impl Usage {
    /// The usage the Messages API answers with.
    #[must_use]
    pub fn from_api(usage: Option<&Value>) -> Self {
        let tokens = |name: &str| {
            usage
                .and_then(|usage| usage.get(name))
                .and_then(Value::as_u64)
                .map_or(0, |count| u32::try_from(count).unwrap_or(u32::MAX))
        };
        Self {
            input: tokens("input_tokens"),
            cache_read: tokens("cache_read_input_tokens"),
            cache_write: tokens("cache_creation_input_tokens"),
            output: tokens("output_tokens"),
        }
    }

    fn json(self) -> Value {
        json!({
            "input": self.input, "cacheRead": self.cache_read,
            "cacheWrite": self.cache_write, "output": self.output
        })
    }
}

/// A model's prices in dollars per million tokens, as the runner's model file writes them.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Prices {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

#[derive(Deserialize)]
struct ModelsFile {
    providers: std::collections::BTreeMap<String, Provider>,
}

#[derive(Deserialize)]
struct Provider {
    #[serde(default)]
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    id: String,
    #[serde(default)]
    cost: Option<Prices>,
}

impl Prices {
    /// The prices the model file at `path` gives the model `model`, which names its provider
    /// first, as `CTX_MODEL` does (`anthropic/example-model`).
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read or parsed, or names no such model with
    /// prices.
    pub fn from_models_file(path: &Path, model: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading the model file {}", path.display()))?;
        let file: ModelsFile = serde_saphyr::from_str(&text)
            .with_context(|| format!("parsing the model file {}", path.display()))?;
        let (provider, id) = model
            .split_once('/')
            .ok_or_else(|| anyhow!("{model} does not name its provider, as provider/model"))?;
        let Some(provider) = file.providers.get(provider) else {
            bail!(
                "the model file {} has no provider for {model}",
                path.display()
            );
        };
        provider
            .models
            .iter()
            .find(|candidate| candidate.id == id)
            .and_then(|candidate| candidate.cost)
            .ok_or_else(|| {
                anyhow!(
                    "the model file {} gives no prices for {model}",
                    path.display()
                )
            })
    }
}

/// A call's cost: its usage times the prices, in dollars.
#[must_use]
pub fn cost(usage: &Usage, prices: &Prices) -> f64 {
    (f64::from(usage.input) * prices.input
        + f64::from(usage.cache_read) * prices.cache_read
        + f64::from(usage.cache_write) * prices.cache_write
        + f64::from(usage.output) * prices.output)
        / 1_000_000.0
}

/// The name a `message_end` line gives the API's `stop_reason`.
#[must_use]
pub fn stop_reason(api: &str) -> String {
    match api {
        "tool_use" => "toolUse",
        "end_turn" => "stop",
        "max_tokens" => "length",
        other => other,
    }
    .to_owned()
}

/// What one `message_end` line says of one call, or of a thread that made none.
pub struct Turn<'a> {
    pub session: &'a str,
    pub thread: &'a str,
    pub cost: f64,
    pub usage: Usage,
    pub stop_reason: &'a str,
    /// The API's `stop_details`, of a refusal: only its `type` and `category` go on, each
    /// `(withheld)` unless it is name-shaped, as the runner's session summary keeps them.
    pub stop_details: Option<&'a Value>,
    /// The HTTP status of a call that failed.
    pub error_status: Option<u16>,
    pub tool_calls: usize,
    pub duration_ms: u128,
}

/// The `message_end` line of `turn`, as JSON.
#[must_use]
pub fn message_end(turn: &Turn<'_>) -> Value {
    let mut message = Map::new();
    message.insert("role".to_owned(), json!("assistant"));
    message.insert("stopReason".to_owned(), json!(turn.stop_reason));
    if let Some(status) = turn.error_status {
        message.insert("errorStatus".to_owned(), json!(status));
    }
    if let Some(details) = turn.stop_details.and_then(Value::as_object) {
        let kept: Map<String, Value> = ["type", "category"]
            .iter()
            .filter_map(|name| {
                let value = details.get(*name).filter(|value| !value.is_null())?;
                let shown = value
                    .as_str()
                    .filter(|text| name_shaped(text))
                    .unwrap_or("(withheld)");
                Some(((*name).to_owned(), json!(shown)))
            })
            .collect();
        message.insert("stopDetails".to_owned(), Value::Object(kept));
    }
    let quiet = matches!(
        turn.stop_reason,
        "toolUse" | "stop" | "skipped" | "filtered"
    );
    let cost = if turn.cost == 0.0 {
        json!(0)
    } else {
        json!(turn.cost)
    };
    json!({
        "type": "message_end",
        "severity": if quiet { "INFO" } else { "WARNING" },
        "session": turn.session,
        "thread": turn.thread,
        "cost": cost,
        "usage": turn.usage.json(),
        "message": Value::Object(message),
        "tool_calls": turn.tool_calls,
        "duration_ms": turn.duration_ms
    })
}

/// The `extract_end` line that ends thread `thread`'s lines, its fields in this order:
/// `{"type":"extract_end","thread":<key>,"covered_through":<window|null>}`, the window its
/// ledger entry covers once it ended, or null when it has none.
#[must_use]
pub fn extract_end(thread: &str, covered_through: Option<&str>) -> String {
    format!(
        r#"{{"type":"extract_end","thread":{},"covered_through":{}}}"#,
        quoted(thread),
        json!(covered_through)
    )
}

/// `text` as a JSON string: how a log line names a string the model may have chosen, so no text
/// of it reads as a field of the line.
#[must_use]
pub fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

/// Whether `text` is shaped as a name, as `runner/lib/sessions.sh` tests one: a letter, then at
/// most 63 letters, digits, `_` or `-`. Only a name-shaped value goes on a log line; prose,
/// which may quote source text, never does.
#[must_use]
pub fn name_shaped(text: &str) -> bool {
    let mut characters = text.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && text.len() <= 64
        && characters
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
}
