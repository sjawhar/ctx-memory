//! The rules `ctx extract` applies without the model, tested on units and answers built here:
//! the checks of an answer, the statuses it proposes and what a check of them refuses, the renderer,
//! quote tiers, the record-type inventory, and the cost of a call.

#[path = "extract_rules/checks.rs"]
mod checks;
#[path = "extract_rules/golden.rs"]
mod golden;
#[path = "extract_rules/render.rs"]
mod render;
#[path = "extract_rules/status.rs"]
mod status;
#[path = "extract_rules/tiers.rs"]
mod tiers;

use std::path::Path;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use ctx_memory::extract::{inventory, line, model};
use ctx_memory::tree::Doc;
use ctx_memory::unit::Unit;

const W1: &str = "20261030T120000Z-0000";
const ROOT: &str = "slack:C0EXAMPLE01/1793000000.000100";
const ROOT_TEXT: &str = "Could someone confirm the launch date for the widget release?";
const REPLY: &str = "slack:C0EXAMPLE01/1793003600.000100";
const REPLY_TEXT: &str = "The widget release launches on November 12, as planned.";
const ANSWER: &str = "The widget release launches on November 12";

/// A message of the unit, of a Slack person.
fn message(pointer: &str, ts: &str, author: &str, id: &str, text: &str) -> Value {
    json!({
        "pointer": pointer, "window": W1, "ts": ts, "stream": "C0EXAMPLE01", "kind": "slack",
        "author": author, "author_id": id, "author_kind": "person", "text": text,
        "new": true, "cited": false
    })
}

/// A record as the unit gives it, raised by `first`.
fn record(path: &str, kind: &str, status: &str, first: (&str, &str)) -> Value {
    json!({
        "path": path, "sha256": "0".repeat(64), "type": kind, "status": status,
        "first_source": {"pointer": first.0, "quote": first.1},
        "quotes": [{"pointer": first.0, "quote": first.1}], "other_quotes": []
    })
}

/// `fields` over a unit with nothing in it.
fn unit(fields: &Value) -> Result<Unit> {
    let mut base = json!({
        "thread_key": ROOT, "thread_version": "v", "stored_messages": 2, "replay": false,
        "covered_through": W1, "messages": [], "omitted": 0, "omitted_from": null,
        "omitted_to": null, "records": [], "cited": [], "cited_omitted": 0, "candidates": [],
        "series": [], "context": null, "context_withheld": false, "zone_misses": [],
        "ledger": null
    });
    if let (Some(base), Some(fields)) = (base.as_object_mut(), fields.as_object()) {
        for (name, value) in fields {
            base.insert(name.clone(), value.clone());
        }
    }
    serde_json::from_value(base).context("a unit")
}

/// The question thread: a question, and a colleague's reply that answers it.
fn question_unit() -> Result<Unit> {
    unit(&json!({
        "messages": [
            message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
            message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
        ],
        "records": [record("questions/launch-date.md", "question", "open", (ROOT, ROOT_TEXT))]
    }))
}

/// The answer that settles the question with the reply.
fn answered() -> Value {
    json!({
        "records": [{
            "id": "r1",
            "evidence": [{"pointer": REPLY, "quote": ANSWER, "bears": "settles"}],
            "state": "answered", "state_pointer": REPLY, "state_quote": ANSWER
        }],
        "new_records": [],
        "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
    })
}

fn fixture_schemas() -> Result<Vec<(String, String)>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reads-tree/tree/schemas");
    let mut schemas = Vec::new();
    for kind in ["question", "commitment", "decision", "meeting", "metric"] {
        schemas.push((
            kind.to_owned(),
            std::fs::read_to_string(dir.join(format!("{kind}.yaml")))?,
        ));
    }
    Ok(schemas)
}

/// The inventory reads the type of every record of a fixture tree and names none the status
/// table does not; a type it does not name is reported, and a record with no type is one it
/// names.
#[test]
fn the_inventory_fails_on_a_type_the_table_does_not_name() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reads-tree/tree");
    let mut types = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                let rel = path.strip_prefix(&root)?.to_path_buf();
                let doc = Doc::from_text(rel.clone(), std::fs::read_to_string(&path)?);
                types.push((rel.to_string_lossy().into_owned(), doc.front.kind.clone()));
            }
        }
    }
    assert!(types.len() > 3, "{types:?}");
    assert_eq!(
        inventory::unknown(&types),
        Vec::<String>::new(),
        "{types:?}"
    );
    types.push(("widgets/one.md".to_owned(), Some("widget".to_owned())));
    types.push(("notes/untyped.md".to_owned(), None));
    assert_eq!(
        inventory::unknown(&types),
        vec!["widgets/one.md".to_owned()]
    );
    Ok(())
}

/// A call's cost is its usage times the model file's prices, and the API's stop reasons read as
/// the names the readers of `message_end` lines know.
#[test]
fn a_call_costs_its_usage_at_the_model_file_s_prices() -> Result<()> {
    let prices = line::Prices::from_models_file(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("runner/models.example.yml"),
        "anthropic/example-model",
    )?;
    let usage = line::Usage {
        input: 19_900,
        cache_read: 8_800,
        cache_write: 1_000,
        output: 1_500,
    };
    // 19,900 × $3 + 8,800 × $0.30 + 1,000 × $3.75 + 1,500 × $15, per million.
    assert!((line::cost(&usage, &prices) - 0.08859).abs() < 1e-9);
    for (api, name) in [
        ("tool_use", "toolUse"),
        ("end_turn", "stop"),
        ("max_tokens", "length"),
        ("refusal", "refusal"),
    ] {
        assert_eq!(line::stop_reason(api), name);
    }
    assert!(line::Prices::from_models_file(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("runner/models.example.yml"),
        "anthropic/no-such-model",
    )
    .is_err());
    Ok(())
}

/// The model key is read from `CTX_MODEL_KEY_FILE` when it is set, and from the runner's
/// `/run/ctx-agent/model-key` when it is not. The end-to-end tests set the variable, so a build
/// that reads only the default path fails them too.
#[test]
fn the_model_key_comes_from_ctx_model_key_file_or_the_runner_s_file() {
    assert_eq!(
        model::key_file(Some("/tmp/key".to_owned())),
        "/tmp/key".to_owned()
    );
    assert_eq!(model::key_file(None), "/run/ctx-agent/model-key".to_owned());
    assert_eq!(
        model::key_file(Some("  ".to_owned())),
        "/run/ctx-agent/model-key".to_owned()
    );
}
