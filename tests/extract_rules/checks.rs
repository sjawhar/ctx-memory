//! What code checks in an answer before anything is written, each case with the answer that
//! passes beside it.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use ctx_memory::extract::verdict::Reason;
use ctx_memory::extract::{check, mend, render, verdict};
use ctx_memory::extract_toml::Config;
use ctx_memory::unit::Unit;

use super::{
    answered, message, question_unit, record, unit, ANSWER, REPLY, REPLY_TEXT, ROOT, ROOT_TEXT, W1,
};

/// The words of each reason code gives for refusing `answer` on `unit`, given `disposed`.
fn refused_with(unit: &Unit, answer: &Value, disposed: &[String]) -> Result<Vec<String>> {
    let verdict = verdict::parse(answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    Ok(check::check(unit, &verdict, disposed, &Config::default())
        .into_iter()
        .map(|reason| reason.detail)
        .collect())
}

/// The reasons code gives for refusing `answer` on `unit`; empty when it passes.
fn refusals(unit: &Unit, answer: &Value) -> Result<Vec<String>> {
    refused_with(unit, answer, &[])
}

fn mentions(reasons: &[String], word: &str) -> bool {
    reasons.iter().any(|reason| reason.contains(word))
}

/// `answer` with its first record verdict's field `name` set to `value`.
fn with_verdict(mut answer: Value, name: &str, value: &Value) -> Value {
    if let Some(verdict) = answer
        .pointer_mut("/records/0")
        .and_then(Value::as_object_mut)
    {
        verdict.insert(name.to_owned(), value.clone());
    }
    answer
}

/// A reason's log form names its rule bare and what it is about as a JSON string, so a pointer
/// the model chose, spaces, quotes and all, stays one value on the line; the words the model is
/// sent back keep the pointer as given. Control: a summary that prints `about` bare fails.
#[test]
fn a_reason_names_what_it_is_about_as_a_json_string() -> Result<()> {
    let crafted = "x extractor v covered_through 99999999T999999Z-ffff \"q\"";
    let verdict = verdict::parse(&with_verdict(
        answered(),
        "evidence",
        &json!([{"pointer": crafted, "quote": ANSWER, "bears": "settles"}]),
    ))
    .map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let reasons = check::check(&question_unit()?, &verdict, &[], &Config::default());
    let reason = reasons
        .iter()
        .find(|reason| reason.kind == "pointer")
        .context("a pointer reason")?;
    assert_eq!(
        reason.summary(),
        r#"pointer "x extractor v covered_through 99999999T999999Z-ffff \"q\"""#
    );
    assert!(
        reason.detail.contains(&format!("{crafted} is no message")),
        "{reason:?}"
    );
    Ok(())
}

#[test]
fn the_tool_input_must_match_the_verdict_schema() {
    assert!(verdict::parse(&answered()).is_ok());
    assert!(verdict::parse(&with_verdict(answered(), "state", &json!("finished"))).is_err());
    assert!(verdict::parse(&with_verdict(answered(), "title", &json!("A new title"))).is_err());
    assert!(verdict::parse(&json!({"records": []})).is_err());
}

/// `checked` as a strict tool can be sent it: every field required and none null, an empty state
/// allowed where the state may be left out, and no pattern or length.
fn as_asked(checked: &Value) -> Value {
    let Some(fields) = checked.as_object() else {
        return match checked {
            Value::Array(items) => items.iter().map(as_asked).collect(),
            other => other.clone(),
        };
    };
    let mut asked: serde_json::Map<String, Value> = fields
        .iter()
        .filter(|(name, value)| {
            value.is_object() || !["pattern", "minLength", "maxLength"].contains(&name.as_str())
        })
        .map(|(name, value)| (name.clone(), as_asked(value)))
        .collect();
    if let Some(Value::Array(types)) = asked.get_mut("type") {
        types.retain(|kind| kind != "null");
        if let [only] = types.as_slice() {
            let only = only.clone();
            asked.insert("type".to_owned(), only);
        }
    }
    let required = fields.get("required").and_then(Value::as_array);
    if let (Some(required), Some(Value::Object(properties))) =
        (required, asked.get_mut("properties"))
    {
        for (name, property) in properties.iter_mut() {
            let optional = !required.iter().any(|known| known == name);
            if let Some(Value::Array(values)) = property.get_mut("enum").filter(|_| optional) {
                values.push(json!(""));
            }
        }
        let names: Vec<String> = properties.keys().cloned().collect();
        asked.insert("required".to_owned(), json!(names));
    }
    Value::Object(asked)
}

/// `schema` with each list of required names sorted, since their order there means nothing.
fn sorted_required(mut schema: Value) -> Value {
    match &mut schema {
        Value::Object(fields) => {
            if let Some(Value::Array(names)) = fields.get_mut("required") {
                names.sort_by_key(ToString::to_string);
            }
            for value in fields.values_mut() {
                *value = sorted_required(value.take());
            }
        }
        Value::Array(items) => {
            for item in items {
                *item = sorted_required(item.take());
            }
        }
        _ => {}
    }
    schema
}

/// The schema the model is sent is the one its answer is checked against, less what the service
/// cannot compile, so neither changes alone.
#[test]
fn the_asked_schema_is_the_checked_schema_with_every_field_required() -> Result<()> {
    let asked: Value = serde_json::from_str(verdict::ASKED_SCHEMA)?;
    let expected = sorted_required(as_asked(verdict::schema()));
    assert_eq!(sorted_required(asked), expected, "expected: {expected}");
    Ok(())
}

/// The model fills a strict tool's fields in the order the schema gives them, so it reads a
/// record and says what of it is not shown yet before it judges it, and disposes of a message last.
#[test]
fn the_asked_schema_has_what_remains_before_the_state_and_the_dispositions_last() -> Result<()> {
    let at = |field: &str| {
        verdict::ASKED_SCHEMA
            .find(&format!("{field}: {{"))
            .with_context(|| format!("{field} is in the asked schema"))
    };
    for [first, then] in [
        ["\"records\"", "\"new_records\""],
        ["\"new_records\"", "\"dispositions\""],
        ["\"evidence\"", "\"remains\""],
        ["\"remains\"", "\"state\""],
        ["\"state\"", "\"changes\""],
        ["\"item\"", "\"quotes\""],
    ] {
        assert!(at(first)? < at(then)?, "{first} comes before {then}");
    }
    // A meeting row's words come before its outcome.
    let row = verdict::ASKED_SCHEMA
        .split("\"row\": {")
        .nth(2)
        .context("the asked schema has a row's fields")?;
    assert!(row.find("\"quote\"").context("quote")? < row.find("\"outcome\"").context("outcome")?);
    Ok(())
}

/// What remains is the model's own step and no part of a record: an evidence-only record's verdict
/// may give it, where a state is refused. Control: the same verdict with a state.
#[test]
fn what_remains_is_taken_on_a_record_that_takes_only_evidence() -> Result<()> {
    let unit = unit(&json!({
        "messages": [message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT)],
        "records": [record("projects/widget.md", "project", "open", (ROOT, ROOT_TEXT))]
    }))?;
    let with = |field: &str, value: &str| {
        let mut verdict = json!({"id": "r1", "evidence": []});
        if let Some(fields) = verdict.as_object_mut() {
            fields.insert(field.to_owned(), json!(value));
        }
        json!({
            "records": [verdict], "new_records": [],
            "dispositions": [{"pointer": ROOT, "reason": "nothing-new"}]
        })
    };
    let remains = with("remains", "The launch date is not named.");
    assert_eq!(refusals(&unit, &remains)?, Vec::<String>::new());
    let refused = refusals(&unit, &with("state", "open"))?;
    assert!(
        mentions(&refused, "evidence and nothing else"),
        "{refused:?}"
    );
    Ok(())
}

/// The model answers every open row of a meeting record; one it gives no outcome is dropped, with
/// whatever words it found near it. Control: a row with an outcome and no words is refused.
#[test]
fn a_row_with_no_outcome_is_dropped() -> Result<()> {
    let with_rows = |rows: Value| with_verdict(answered(), "rows", &rows);
    let kept =
        json!({"row": "d2", "pointer": REPLY, "quote": ANSWER, "outcome": "The date is set."});
    let parsed = verdict::parse(&with_rows(json!([
        {"row": "d1", "pointer": "", "quote": "", "outcome": ""},
        kept,
        {"row": "a1", "pointer": REPLY, "quote": ANSWER, "outcome": ""}
    ])))
    .map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let rows: Vec<&str> = parsed
        .records
        .iter()
        .flat_map(|record| &record.rows)
        .map(|row| row.row.as_str())
        .collect();
    assert_eq!(rows, ["d2"]);
    let wordless = json!([{"row": "d1", "pointer": "", "quote": "", "outcome": "Done."}]);
    assert!(verdict::parse(&with_rows(wordless)).is_err());
    Ok(())
}

/// A verdict names its state's message and the words together, or neither: half of the pair would
/// go unchecked while its message counted as cited. Control: the pair passes, and so does neither.
#[test]
fn half_a_state_pair_is_refused() -> Result<()> {
    let unit = question_unit()?;
    let open = |pointer: &str, quote: &str| {
        let mut answer = with_verdict(answered(), "state", &json!("open"));
        for (name, value) in [("state_pointer", pointer), ("state_quote", quote)] {
            answer = with_verdict(answer, name, &json!(value));
        }
        refusals(&unit, &answer)
    };
    for (pointer, quote) in [(REPLY, ""), ("", ANSWER)] {
        let reasons = open(pointer, quote)?;
        assert!(mentions(&reasons, "go together"), "{reasons:?}");
    }
    for (pointer, quote) in [(REPLY, ANSWER), ("", "")] {
        let reasons = open(pointer, quote)?;
        assert!(!mentions(&reasons, "go together"), "{reasons:?}");
    }
    Ok(())
}

/// An answer that gives every field, those that do not apply empty, reads as the answer that
/// leaves them out. Controls: a required field given empty is refused, and so is a field no
/// schema names, empty or not.
#[test]
fn an_empty_optional_field_reads_as_one_left_out() -> Result<()> {
    let new = json!({
        "key": "publish-notes", "type": "commitment", "title": "Publish the notes",
        "item": "Kim Lee will publish the notes.", "state": "open", "owner": "Kim Lee",
        "quotes": [{"pointer": REPLY, "quote": ANSWER}]
    });
    let mut every = new.clone();
    let fields = every.as_object_mut().context("an object")?;
    for name in [
        "owner_note",
        "date",
        "decided_by",
        "name",
        "value",
        "unit",
        "as_of",
        "event",
    ] {
        fields.insert(name.to_owned(), json!(""));
    }
    for name in ["waiting_on", "attendees"] {
        fields.insert(name.to_owned(), json!([]));
    }
    fields.insert("from_row".to_owned(), json!({"id": "", "row": ""}));
    let answer = |new: &Value| {
        let mut answer = answered();
        if let Some(records) = answer.get_mut("new_records") {
            *records = json!([new]);
        }
        answer
    };
    let mut given = answer(&every);
    for (name, empty) in [
        ("changes", json!([])),
        ("rows", json!([])),
        ("superseded_by", json!("")),
    ] {
        given = with_verdict(given, name, &empty);
    }
    let read =
        |answer: &Value| verdict::parse(answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"));
    assert_eq!(read(&given)?, read(&answer(&new))?);

    let mut untitled = every.clone();
    if let Some(title) = untitled.get_mut("title") {
        *title = json!("");
    }
    assert!(read(&answer(&untitled)).is_err());
    assert!(read(&with_verdict(given, "purpose", &json!(""))).is_err());
    Ok(())
}

/// The ids of the answer's verdicts are exactly the given ids: one missing, one repeated or one
/// extra is refused. Control: the complete answer passes.
#[test]
fn an_answer_missing_repeating_or_adding_an_id_is_refused() -> Result<()> {
    let two = unit(&json!({
        "messages": [
            message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
            message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
        ],
        "records": [
            record("questions/launch-date.md", "question", "open", (ROOT, ROOT_TEXT)),
            record("questions/launch-region.md", "question", "open", (ROOT, ROOT_TEXT))
        ]
    }))?;
    let second = json!({"id": "r2", "evidence": []});
    let complete = {
        let mut answer = answered();
        if let Some(records) = answer.get_mut("records").and_then(Value::as_array_mut) {
            records.push(second.clone());
        }
        answer
    };
    assert_eq!(refusals(&two, &complete)?, Vec::<String>::new());
    let missing = refusals(&two, &answered())?;
    assert!(mentions(&missing, "r2"), "{missing:?}");
    let mut repeated = complete.clone();
    if let Some(records) = repeated.get_mut("records").and_then(Value::as_array_mut) {
        records.push(second.clone());
    }
    let repeated = refusals(&two, &repeated)?;
    assert!(mentions(&repeated, "r2"), "{repeated:?}");
    let mut extra = complete;
    if let Some(records) = extra.get_mut("records").and_then(Value::as_array_mut) {
        records.push(json!({"id": "r9", "evidence": []}));
    }
    let extra = refusals(&two, &extra)?;
    assert!(mentions(&extra, "r9"), "{extra:?}");
    Ok(())
}

/// An evidence-only record, such as a project page, takes evidence and nothing else: a state on
/// it is refused, and so is any other field, such as `superseded_by`, which no other check
/// reads for it. Control: its evidence alone passes.
#[test]
fn a_state_on_an_evidence_only_record_is_refused() -> Result<()> {
    let project = unit(&json!({
        "messages": [
            message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
            message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
        ],
        "records": [record("projects/widget.md", "project", "active", (ROOT, ROOT_TEXT))]
    }))?;
    let evidence = json!({
        "records": [{"id": "r1", "evidence": [{"pointer": REPLY, "quote": ANSWER, "bears": "progress"}]}],
        "new_records": [],
        "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
    });
    assert_eq!(refusals(&project, &evidence)?, Vec::<String>::new());
    let stated = refusals(
        &project,
        &with_verdict(evidence.clone(), "state", &json!("open")),
    )?;
    assert!(mentions(&stated, "r1"), "{stated:?}");
    let replaced = refusals(
        &project,
        &with_verdict(evidence, "superseded_by", &json!("projects/gadget.md")),
    )?;
    assert!(
        replaced
            .iter()
            .any(|reason| reason.contains("r1") && reason.contains("evidence and nothing else")),
        "{replaced:?}"
    );
    Ok(())
}

/// Every quote is verbatim in its pointer's text once whitespace is normalised, and every
/// pointer is in the unit. Controls: the reply's words with other spacing pass.
#[test]
fn a_quote_not_in_its_pointer_s_text_is_refused_and_whitespace_differences_pass() -> Result<()> {
    let question = question_unit()?;
    assert_eq!(refusals(&question, &answered())?, Vec::<String>::new());
    let spaced = "The widget release   launches\non November 12";
    let respaced = with_verdict(
        with_verdict(answered(), "state_quote", &json!(spaced)),
        "evidence",
        &json!([{"pointer": REPLY, "quote": spaced, "bears": "settles"}]),
    );
    assert_eq!(refusals(&question, &respaced)?, Vec::<String>::new());
    let misquoted = refusals(
        &question,
        &with_verdict(
            answered(),
            "state_quote",
            &json!("The release launches on December 1"),
        ),
    )?;
    assert!(mentions(&misquoted, REPLY), "{misquoted:?}");
    let elsewhere = refusals(
        &question,
        &with_verdict(
            answered(),
            "state_pointer",
            &json!("slack:C0EXAMPLE01/1799999999.000100"),
        ),
    )?;
    assert!(
        mentions(&elsewhere, "slack:C0EXAMPLE01/1799999999.000100"),
        "{elsewhere:?}"
    );
    Ok(())
}

/// A state change names its message and quote, and its message is no older than the record's
/// first source. Control: the reply, after the question, passes.
#[test]
fn a_state_change_needs_its_pointer_and_a_message_no_older_than_the_first_source() -> Result<()> {
    let early = "slack:C0EXAMPLE01/1792990000.000100";
    let early_text = "The widget release launches on November 12, said the old plan.";
    let question = unit(&json!({
        "messages": [
            message(early, "2026-10-29T08:00:00Z", "Kim Lee", "U0KIM", early_text),
            message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
            message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
        ],
        "records": [record("questions/launch-date.md", "question", "open", (ROOT, ROOT_TEXT))]
    }))?;
    let mut answer = answered();
    if let Some(dispositions) = answer.get_mut("dispositions").and_then(Value::as_array_mut) {
        dispositions.push(json!({"pointer": early, "reason": "nothing-new"}));
    }
    assert_eq!(refusals(&question, &answer)?, Vec::<String>::new());
    let mut unpointed = answer.clone();
    if let Some(verdict) = unpointed
        .pointer_mut("/records/0")
        .and_then(Value::as_object_mut)
    {
        verdict.remove("state_pointer");
        verdict.remove("state_quote");
    }
    let unpointed = refusals(&question, &unpointed)?;
    assert!(mentions(&unpointed, "state_pointer"), "{unpointed:?}");
    let older = refusals(
        &question,
        &with_verdict(answer, "state_pointer", &json!(early)),
    )?;
    assert!(mentions(&older, early), "{older:?}");
    Ok(())
}

/// A GitHub issue closed with a comment is dated a second after that comment, and the comment still
/// settles it, as does a message elsewhere written after the issue's first comment; so does a message
/// before a Calendar event's start. Controls: a message older than all of the issue's comments, a file
/// edited after the message, and a comment dated after the settling one each refuse it.
#[test]
fn a_first_source_is_as_old_as_its_own_comments() -> Result<()> {
    let issue = "github:example-org/widgets#7";
    let comment = "github:example-org/widgets#7/comment/1";
    let closing = "github:example-org/widgets#7/comment/2";
    for (first, kind, settling, at, refused) in [
        (issue, "github", closing, "2026-10-30T11:00:00Z", false),
        (issue, "github", REPLY, "2026-10-30T10:30:00Z", false),
        (issue, "github", REPLY, "2026-10-30T09:00:00Z", true),
        (
            "gcal:primary/example",
            "calendar",
            REPLY,
            "2026-10-30T09:00:00Z",
            false,
        ),
        (
            "drive:1ExampleFile",
            "drive",
            REPLY,
            "2026-10-30T09:00:00Z",
            true,
        ),
        (closing, "github", REPLY, "2026-10-30T09:00:00Z", true),
    ] {
        let from = |pointer: &str, kind: &str, ts: &str, text: &str| {
            let mut message = message(pointer, ts, "Kim Lee", "U0KIM", text);
            if let Some(object) = message.as_object_mut() {
                object.insert("kind".to_owned(), json!(kind));
            }
            message
        };
        let question = unit(&json!({
            "messages": [
                from(first, kind, "2026-10-30T11:00:01Z", ROOT_TEXT),
                from(comment, "github", "2026-10-30T10:00:00Z", "Looking into it."),
                from(settling, "github", at, REPLY_TEXT)
            ],
            "records": [record("questions/launch-date.md", "question", "open", (first, ROOT_TEXT))]
        }))?;
        let reasons = refusals(
            &question,
            &json!({
                "records": [{
                    "id": "r1",
                    "evidence": [{"pointer": settling, "quote": ANSWER, "bears": "settles"}],
                    "state": "answered", "state_pointer": settling, "state_quote": ANSWER
                }],
                "new_records": [],
                "dispositions": [
                    {"pointer": first, "reason": "already-recorded"},
                    {"pointer": comment, "reason": "nothing-new"}
                ]
            }),
        )?;
        let case = format!("{first} settled by {settling} at {at}: {reasons:?}");
        assert_eq!(mentions(&reasons, "older"), refused, "{case}");
        assert_eq!(reasons.is_empty(), !refused, "{case}");
    }
    Ok(())
}

/// No message older than the newest one a settled record cites and the unit leaves out makes the
/// record open or deferred, and neither does the thread's first message, whatever time it bears.
/// Controls: a message of that time or later does, as does an older one when the unit names no such
/// time, and an older one still changes how the record was settled.
#[test]
fn no_older_message_undoes_a_settled_record() -> Result<()> {
    let root_time = "2026-10-30T10:00:00Z";
    let changed_since = "2026-10-30T11:30:00Z";
    for (root_at, unseen, state, by, refused) in [
        (root_time, Some("2026-10-30T11:00:01Z"), "open", REPLY, true),
        (
            root_time,
            Some("2026-10-30T11:00:01Z"),
            "deferred",
            REPLY,
            true,
        ),
        (
            changed_since,
            Some("2026-10-30T11:00:01Z"),
            "open",
            ROOT,
            true,
        ),
        (
            root_time,
            Some("2026-10-30T11:00:00Z"),
            "open",
            REPLY,
            false,
        ),
        (
            root_time,
            Some("2026-10-30T10:59:59Z"),
            "open",
            REPLY,
            false,
        ),
        (root_time, None, "open", REPLY, false),
        (
            root_time,
            Some("2026-10-30T11:00:01Z"),
            "moot",
            REPLY,
            false,
        ),
    ] {
        let mut held = record(
            "questions/launch-date.md",
            "question",
            "answered",
            (ROOT, ROOT_TEXT),
        );
        if let (Some(held), Some(unseen)) = (held.as_object_mut(), unseen) {
            held.insert("newest_unseen".to_owned(), json!(unseen));
        }
        let question = unit(&json!({
            "messages": [
                message(ROOT, root_at, "Ana Ortiz", "U0ANA", ROOT_TEXT),
                message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
            ],
            "records": [held]
        }))?;
        let words = if by == ROOT { ROOT_TEXT } else { ANSWER };
        let mut answer = with_verdict(answered(), "state", &json!(state));
        answer = with_verdict(answer, "state_pointer", &json!(by));
        answer = with_verdict(answer, "state_quote", &json!(words));
        let reasons = refusals(&question, &answer)?;
        let case = format!("{state} by {by}, unseen {unseen:?}: {reasons:?}");
        assert_eq!(mentions(&reasons, "undo"), refused, "{case}");
        assert_eq!(reasons.is_empty(), !refused, "{case}");
    }
    Ok(())
}

/// No message older than the newest one of another thread that a settled record cites undoes its
/// status, whichever thread is read last: not to `open` or `deferred`, nor to `decided` once it was
/// superseded or closed. Controls: a message of that time does, as does an older one when the record
/// names no such time, and an older one still settles a deferred record.
#[test]
fn no_message_older_than_one_of_another_thread_undoes_a_status() -> Result<()> {
    const CHANGED: &str = "launches on November 12, as planned.";
    let later = Some("2026-10-30T11:00:01Z");
    for (kind, status, state, elsewhere, refused) in [
        ("commitment", "completed", "open", later, true),
        ("commitment", "completed", "deferred", later, true),
        ("decision", "superseded", "decided", later, true),
        ("decision", "closed", "decided", later, true),
        (
            "commitment",
            "completed",
            "open",
            Some("2026-10-30T11:00:00Z"),
            false,
        ),
        ("commitment", "completed", "open", None, false),
        ("commitment", "deferred", "done", later, false),
        ("decision", "deferred", "decided", later, false),
    ] {
        let mut held = record("items/launch-date.md", kind, status, (ROOT, ROOT_TEXT));
        if let (Some(held), Some(elsewhere)) = (held.as_object_mut(), elsewhere) {
            held.insert("newest_elsewhere".to_owned(), json!(elsewhere));
        }
        let thread = unit(&json!({
            "messages": [
                message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
                message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
            ],
            "records": [held]
        }))?;
        let mut answer = with_verdict(answered(), "state", &json!(state));
        answer = with_verdict(answer, "state_pointer", &json!(REPLY));
        answer = with_verdict(answer, "state_quote", &json!(REPLY_TEXT));
        answer = with_verdict(
            answer,
            "changes",
            &json!([
                {"field": "owner", "value": "Kim Lee", "pointer": REPLY, "quote": CHANGED},
                {"field": "waiting_on", "value": ["Ana Ortiz"], "pointer": ROOT, "quote": ROOT_TEXT},
            ]),
        );
        let verdict = verdict::parse(&answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
        let reasons = check::check(&thread, &verdict, &[], &Config::default());
        let case = format!("{kind} {status} to {state}, elsewhere {elsewhere:?}: {reasons:?}");
        assert_eq!(
            reasons.iter().map(|reason| reason.kind).collect::<Vec<_>>(),
            if refused { vec!["undone"] } else { vec![] },
            "{case}"
        );
        let Some((rest, _)) = check::without_refused(&thread, &answer, &reasons) else {
            assert!(!refused, "{case}");
            continue;
        };
        assert!(refused, "{case}");
        let rest = verdict::parse(&rest).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
        let left = check::check(&thread, &rest, &[], &Config::default());
        assert!(left.is_empty(), "{case}: {left:?}");
        let kept = rest.records.first().context("the record's verdict")?;
        assert_eq!((&kept.state, kept.pointed()), (&None, None), "{case}");
        let changed: Vec<&str> = kept.changes.iter().map(|change| &*change.field).collect();
        assert_eq!(changed, vec!["waiting_on"], "{case}");
        let quotes: Vec<(&str, &str)> = kept
            .evidence
            .iter()
            .map(|evidence| (&*evidence.pointer, &*evidence.quote))
            .collect();
        assert_eq!(
            quotes,
            vec![(REPLY, ANSWER), (REPLY, REPLY_TEXT), (REPLY, CHANGED)],
            "{case}"
        );
    }
    Ok(())
}

/// A verdict that names a record as its replacement loses its own state when that record's state is
/// refused for its age, since neither of the two would then be in force: both keep their status, and
/// the reasons name the verdict. The words of a state are kept when the only evidence that quotes
/// them bears nothing, which is not written. Control: with no such verdict the state alone is left
/// out.
#[test]
fn a_verdict_that_rests_on_a_state_left_out_loses_its_own() -> Result<()> {
    let mut old = record(
        "decisions/old.md",
        "decision",
        "superseded",
        (ROOT, ROOT_TEXT),
    );
    if let Some(old) = old.as_object_mut() {
        old.insert("newest_elsewhere".to_owned(), json!("2026-10-30T11:00:01Z"));
    }
    let new = record("decisions/new.md", "decision", "decided", (ROOT, ROOT_TEXT));
    let thread = unit(&json!({
        "messages": [
            message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
            message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
        ],
        "records": [old, new]
    }))?;
    for rests in [true, false] {
        let mut second = json!({"id": "r2", "evidence": []});
        if rests {
            second = json!({"id": "r2", "evidence": [], "state": "replaced",
                "state_pointer": REPLY, "state_quote": ANSWER, "superseded_by": "decisions/old.md"});
        }
        let answer = json!({
            "records": [{"id": "r1",
                "evidence": [{"pointer": REPLY, "quote": ANSWER, "bears": "none"}],
                "state": "decided", "state_pointer": REPLY, "state_quote": ANSWER}, second],
            "new_records": [],
            "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
        });
        let verdict = verdict::parse(&answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
        let reasons = check::check(&thread, &verdict, &[], &Config::default());
        let kinds: Vec<_> = reasons.iter().map(|reason| reason.kind).collect();
        assert_eq!(kinds, vec!["undone"], "rests {rests}: {reasons:?}");
        let (rest, resting) = check::without_refused(&thread, &answer, &reasons)
            .context("an answer without the state")?;
        assert_eq!(
            rest.pointer("/records/0/evidence"),
            Some(&json!([
                {"pointer": REPLY, "quote": ANSWER, "bears": "none"},
                {"pointer": REPLY, "quote": ANSWER, "bears": "progress"}
            ]))
        );
        let named: Vec<String> = resting.iter().map(Reason::summary).collect();
        let mut second = json!({"id": "r2", "evidence": []});
        if rests {
            assert_eq!(named, ["replacement-lost \"r2\""]);
            second = json!({"id": "r2",
                "evidence": [{"pointer": REPLY, "quote": ANSWER, "bears": "progress"}]});
        } else {
            assert!(named.is_empty(), "{named:?}");
        }
        assert_eq!(rest.pointer("/records/1"), Some(&second));
    }
    Ok(())
}

/// The reasons `answer` is refused for in `thread`.
fn refused(thread: &Unit, answer: &Value) -> Result<Vec<Reason>> {
    let verdict = verdict::parse(answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    Ok(check::check(thread, &verdict, &[], &Config::default()))
}

/// Words of the reply with the ones between them left out, which its text does not hold.
const JOINED: &str = "The widget release launches as planned";

/// A new record of `kind` at `key` that quotes `words` of the reply, with `fields` besides.
fn minted(kind: &str, key: &str, words: &str, fields: &Value) -> Value {
    let mut new = json!({
        "key": key, "type": kind, "title": "The launch", "item": "The launch.", "owner": "Kim Lee",
        "state": if kind == "meeting" { "held" } else { "open" },
        "quotes": [{"pointer": REPLY, "quote": words}]
    });
    if let (Some(new), Some(fields)) = (new.as_object_mut(), fields.as_object()) {
        new.extend(fields.clone());
    }
    new
}

/// A link to a row of a meeting the answer mints is dropped, since that meeting has no rows yet; one
/// with the form of a given record's id stays, though a new record has the same key.
#[test]
fn only_a_row_link_to_a_meeting_being_minted_is_dropped() -> Result<()> {
    for (key, kept) in [("launch-review", false), ("r1", true)] {
        let mut answer = answered();
        *answer.pointer_mut("/new_records").context("the list")? = json!([
            minted("meeting", key, ANSWER, &json!({"attendees": ["Kim Lee"]})),
            minted(
                "commitment",
                "announce-the-launch",
                ANSWER,
                &json!({"from_row": {"id": key, "row": "a1"}})
            )
        ]);
        let verdict = verdict::parse(&answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
        let commitment = verdict.new_records.last().context("the commitment")?;
        assert_eq!(commitment.from_row.is_some(), kept, "{key}");
    }
    Ok(())
}

/// A new meeting that goes, for a misquote, takes the link to its rows with it: the commitment beside
/// it is left, and the rest passes.
#[test]
fn a_new_meeting_that_goes_leaves_no_row_link_behind() -> Result<()> {
    let thread = question_unit()?;
    let mut answer = answered();
    *answer.pointer_mut("/new_records").context("the list")? = json!([
        minted(
            "meeting",
            "launch-review",
            JOINED,
            &json!({"attendees": ["Kim Lee"]})
        ),
        minted(
            "commitment",
            "announce-the-launch",
            ANSWER,
            &json!({"from_row": {"id": "launch-review", "row": "a1"}})
        )
    ]);
    let reasons = refused(&thread, &answer)?;
    let kinds: Vec<_> = reasons.iter().map(|reason| reason.kind).collect();
    assert_eq!(kinds, ["quote"], "{reasons:?}");
    let (rest, _) = check::without_refused(&thread, &answer, &reasons).context("the rest")?;
    let still = refused(&thread, &rest)?;
    assert!(still.is_empty(), "{still:?}");
    let rest = verdict::parse(&rest).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let keys: Vec<&str> = rest.new_records.iter().map(|new| &*new.key).collect();
    assert_eq!(keys, ["announce-the-launch"]);
    Ok(())
}

/// A state refused for its age and for its quote goes once, and its words, which the message does not
/// hold, do not stay as evidence. A field change and a row's outcome with such a quote go too, and
/// those beside them stay.
#[test]
fn each_part_with_a_misquote_goes_and_the_parts_beside_it_stay() -> Result<()> {
    let mut held = record(
        "commitments/launch.md",
        "commitment",
        "completed",
        (ROOT, ROOT_TEXT),
    );
    if let Some(held) = held.as_object_mut() {
        held.insert("newest_elsewhere".to_owned(), json!("2026-10-30T11:00:01Z"));
    }
    let mut meeting = record("meetings/launch.md", "meeting", "held", (ROOT, ROOT_TEXT));
    if let Some(meeting) = meeting.as_object_mut() {
        meeting.insert(
            "rows".to_owned(),
            json!([{"id": "a1", "text": "Bo | Book the room", "open": true},
                {"id": "a2", "text": "Kim | Tell the team", "open": true}]),
        );
    }
    let thread = unit(&json!({
        "messages": [
            message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
            message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
        ],
        "records": [held, meeting]
    }))?;
    let row = |row: &str, quote: &str| json!({"row": row, "outcome": "Done.", "pointer": REPLY, "quote": quote});
    let answer = json!({
        "records": [
            {
                "id": "r1", "evidence": [{"pointer": REPLY, "quote": ANSWER, "bears": "progress"}],
                "state": "open", "state_pointer": REPLY, "state_quote": JOINED,
                "changes": [
                    {"field": "owner", "value": "Bo Berg", "pointer": ROOT, "quote": JOINED},
                    {"field": "waiting_on", "value": ["Ana Ortiz"], "pointer": ROOT, "quote": ROOT_TEXT}
                ]
            },
            {"id": "r2", "evidence": [], "rows": [row("a1", JOINED), row("a2", ANSWER)]}
        ],
        "new_records": [],
        "dispositions": []
    });
    let reasons = refused(&thread, &answer)?;
    let kinds: BTreeSet<_> = reasons.iter().map(|reason| reason.kind).collect();
    assert_eq!(kinds, BTreeSet::from(["quote", "undone"]), "{reasons:?}");
    assert_eq!(
        left(&thread, &answer, &reasons)?,
        Some((vec!["waiting_on".to_owned()], vec![ANSWER.to_owned()]))
    );
    let (rest, _) = check::without_refused(&thread, &answer, &reasons).context("the rest")?;
    assert_eq!(
        rest.pointer("/records/1/rows"),
        Some(&json!([row("a2", ANSWER)]))
    );
    Ok(())
}

/// The fields the first record's verdict still changes and the words it still quotes once what
/// `reasons` refuse is left out of `answer`, which then passes; none when nothing can be left out.
fn left(
    thread: &Unit,
    answer: &Value,
    reasons: &[Reason],
) -> Result<Option<(Vec<String>, Vec<String>)>> {
    let Some((rest, _)) = check::without_refused(thread, answer, reasons) else {
        return Ok(None);
    };
    let still = refused(thread, &rest)?;
    assert!(still.is_empty(), "{still:?}");
    let rest = verdict::parse(&rest).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let verdict = rest.records.first().context("the record's verdict")?;
    assert_eq!(
        (&verdict.state, verdict.pointed(), &verdict.superseded_by),
        (&None, None, &None)
    );
    let changes = verdict.changes.iter().map(|change| change.field.clone());
    let quotes = verdict.evidence.iter().map(|given| given.quote.clone());
    Ok(Some((changes.collect(), quotes.collect())))
}

/// A state with no message goes alone, of a record of the thread or of another one's that a message
/// here found, and the record keeps the field changes, which name their own message, even when
/// another verdict rests on it. A given record its schema refuses loses its state and every field
/// change, whose words stay as evidence. Controls: nothing is left out when the state gives a message
/// or words the verdict writes nowhere else, when the schema refused a new record, or when the refused
/// verdict holds nothing but evidence.
#[test]
fn a_record_loses_the_state_its_check_or_its_schema_refuses() -> Result<()> {
    const PATH: &str = "questions/launch-date.md";
    let schema = |path: &str| Reason::new("record-schema", path, "it fails its type's schema");
    let words = |all: &[&str]| {
        all.iter()
            .map(|text| (*text).to_owned())
            .collect::<Vec<_>>()
    };
    let owner =
        json!([{"field": "owner", "value": "Kim Lee", "pointer": REPLY, "quote": REPLY_TEXT}]);
    let messages = json!([
        message(
            ROOT,
            "2026-10-30T10:00:00Z",
            "Ana Ortiz",
            "U0ANA",
            ROOT_TEXT
        ),
        message(
            REPLY,
            "2026-10-30T11:00:00Z",
            "Kim Lee",
            "U0KIM",
            REPLY_TEXT
        )
    ]);
    let question = record(PATH, "question", "open", (ROOT, ROOT_TEXT));
    let next = record(
        "questions/next-date.md",
        "question",
        "closed",
        (ROOT, ROOT_TEXT),
    );
    let thread = unit(&json!({"messages": messages, "records": [question.clone()]}))?;
    let both = unit(&json!({"messages": messages, "records": [question.clone(), next]}))?;
    let mut found = question.clone();
    if let Some(found) = found.as_object_mut() {
        found.insert(
            "found_by".to_owned(),
            json!([{"join": "author", "message": REPLY}]),
        );
    }
    let other = unit(&json!({"messages": messages, "candidates": [found]}))?;

    let pointed = with_verdict(answered(), "changes", &owner);
    let no_words = with_verdict(pointed.clone(), "state_quote", &json!(""));
    let no_message = with_verdict(no_words.clone(), "state_pointer", &json!(""));
    let replaced = with_verdict(
        with_verdict(no_message.clone(), "state", &json!("replaced")),
        "superseded_by",
        &json!("questions/next-date.md"),
    );
    let beside = |mut answer: Value, second: Value| {
        if let Some(records) = answer.get_mut("records").and_then(Value::as_array_mut) {
            records.push(second);
        }
        answer
    };
    let replaced = beside(replaced, json!({"id": "r2", "evidence": []}));
    let rests = json!({"id": "r2", "evidence": [], "state": "replaced", "state_pointer": REPLY,
        "state_quote": ANSWER, "superseded_by": PATH});
    let rests = beside(no_message.clone(), rests);
    for (case, unit, answer) in [
        ("no words", &thread, &no_words),
        ("no message", &thread, &no_message),
        ("replaced", &both, &replaced),
        ("another thread's", &other, &no_message),
        ("another verdict rests on it", &both, &rests),
    ] {
        let reasons = refused(unit, answer)?;
        let kinds: Vec<_> = reasons.iter().map(|reason| reason.kind).collect();
        assert_eq!(kinds, vec!["state-pointer"], "{case}: {reasons:?}");
        assert_eq!(
            left(unit, answer, &reasons)?,
            Some((words(&["owner"]), words(&[ANSWER]))),
            "{case}"
        );
    }
    assert_eq!(
        left(&thread, &pointed, &[schema(PATH)])?,
        Some((vec![], words(&[ANSWER, REPLY_TEXT])))
    );

    let unwritten = json!([{"pointer": REPLY, "quote": ANSWER, "bears": "none"}]);
    for field in ["state_pointer", "state_quote"] {
        let mut half = with_verdict(answered(), "evidence", &unwritten);
        half = with_verdict(half, field, &json!(""));
        let reasons = refused(&thread, &half)?;
        let kinds: Vec<_> = reasons.iter().map(|reason| reason.kind).collect();
        assert_eq!(kinds, vec!["state-pointer"], "{field}: {reasons:?}");
        assert_eq!(left(&thread, &half, &reasons)?, None, "{field}");
    }
    assert_eq!(
        left(&thread, &pointed, &[schema("questions/new.md")])?,
        None
    );
    let mut bare = with_verdict(no_message, "state", &json!(""));
    bare = with_verdict(bare, "changes", &json!([]));
    assert_eq!(left(&thread, &bare, &[schema(PATH)])?, None);
    Ok(())
}

/// A quote that leaves out a link's marks passes wherever an answer holds one: evidence, a state, a
/// field change, a row and a new record. Controls: before the marks are put back each is refused, and
/// words too short to count stay refused, though the link's target would make them long.
#[test]
fn link_marks_are_put_back_in_every_quote_an_answer_holds() -> Result<()> {
    let text =
        "The widget release [launches](https://example.com/plan) on November 12, as planned.";
    let mut meeting = record(
        "meetings/launch.md",
        "meeting",
        "scheduled",
        (ROOT, ROOT_TEXT),
    );
    if let Some(object) = meeting.as_object_mut() {
        object.insert(
            "rows".to_owned(),
            json!([{"id": "a1", "text": "Set the date", "open": true}]),
        );
    }
    let thread = unit(&json!({
        "messages": [
            message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
            message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", text)
        ],
        "records": [meeting]
    }))?;
    let answer = |quote: &str| {
        json!({
            "records": [{
                "id": "r1",
                "evidence": [{"pointer": REPLY, "quote": quote, "bears": "settles"}],
                "state": "held", "state_pointer": REPLY, "state_quote": quote,
                "changes": [{"field": "date", "value": "2026-11-12", "pointer": REPLY, "quote": quote}],
                "rows": [{"row": "a1", "pointer": REPLY, "quote": quote, "outcome": "The date is set."}]
            }],
            "new_records": [{
                "key": "launch-on-november-12", "type": "decision", "title": "Launch on November 12",
                "item": "Launch on November 12", "owner": "Kim Lee", "decided_by": "Kim Lee",
                "waiting_on": [], "state": "decided", "quotes": [{"pointer": REPLY, "quote": quote}]
            }],
            "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
        })
    };
    let misquotes = |quote: &str, mended: bool| -> Result<usize> {
        let mut verdict =
            verdict::parse(&answer(quote)).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
        if mended {
            mend::mend(&thread, &mut verdict);
        }
        let reasons = check::check(&thread, &verdict, &[], &Config::default());
        Ok(reasons
            .iter()
            .filter(|reason| reason.kind == "quote")
            .count())
    };
    assert_eq!(misquotes(ANSWER, false)?, 5);
    assert_eq!(misquotes(ANSWER, true)?, 0);
    assert_eq!(misquotes("launches on", true)?, 5);
    Ok(())
}

/// A candidate found by join 1 may be changed by the message that found it, by its owner, or by
/// whoever raised it, but a change by an unrelated author is refused. Control: the same change
/// by Bo is taken once the record names Bo as `raised_by`, which a build that ignores
/// `raised_by` refuses.
#[test]
fn a_candidate_s_change_by_an_unrelated_author_is_refused() -> Result<()> {
    let elsewhere = "slack:C0EXAMPLE01/1792000000.000100";
    let by_bo = "slack:C0EXAMPLE01/1793007200.000100";
    let bo_text = "The widget release launches on November 12 is what I heard too.";
    let mut candidate = record(
        "questions/launch-plan.md",
        "question",
        "open",
        (elsewhere, "When is the launch?"),
    );
    if let Some(object) = candidate.as_object_mut() {
        object.insert(
            "found_by".to_owned(),
            json!([{"join": "author", "message": REPLY}]),
        );
        object.insert("owner".to_owned(), json!("Ana Ortiz"));
    }
    let messages = json!([
        message(
            ROOT,
            "2026-10-30T10:00:00Z",
            "Ana Ortiz",
            "U0ANA",
            ROOT_TEXT
        ),
        message(
            REPLY,
            "2026-10-30T11:00:00Z",
            "Kim Lee",
            "U0KIM",
            REPLY_TEXT
        ),
        message(by_bo, "2026-10-30T12:00:00Z", "Bo Berg", "U0BO", bo_text)
    ]);
    let mut raised = candidate.clone();
    if let Some(object) = raised.as_object_mut() {
        object.insert("raised_by".to_owned(), json!("Bo Berg"));
    }
    let thread = unit(&json!({"messages": messages, "candidates": [candidate]}))?;
    let raised_by_bo = unit(&json!({"messages": messages, "candidates": [raised]}))?;
    let mut answer = answered();
    if let Some(dispositions) = answer.get_mut("dispositions").and_then(Value::as_array_mut) {
        dispositions.push(json!({"pointer": by_bo, "reason": "nothing-new"}));
    }
    assert_eq!(refusals(&thread, &answer)?, Vec::<String>::new());
    let mut unrelated = with_verdict(
        with_verdict(answer.clone(), "state_pointer", &json!(by_bo)),
        "evidence",
        &json!([{"pointer": by_bo, "quote": ANSWER, "bears": "settles"}]),
    );
    if let Some(dispositions) = unrelated
        .get_mut("dispositions")
        .and_then(Value::as_array_mut)
    {
        dispositions.push(json!({"pointer": REPLY, "reason": "nothing-new"}));
    }
    let refused = refusals(&thread, &unrelated)?;
    assert!(mentions(&refused, "r1"), "{refused:?}");
    assert_eq!(refusals(&raised_by_bo, &unrelated)?, Vec::<String>::new());
    // The record's owner may change it from any message of the thread.
    let by_owner = with_verdict(
        with_verdict(answer, "state_pointer", &json!(ROOT)),
        "state_quote",
        &json!("Could someone confirm the launch date"),
    );
    assert_eq!(refusals(&thread, &by_owner)?, Vec::<String>::new());
    Ok(())
}

/// The candidate of [`a_candidate_s_change_by_an_unrelated_author_is_refused`], found by join 1
/// through Kim's reply, owned by Ana; and the thread with Bo's message beside theirs.
fn kim_found(bo: &str, bo_text: &str) -> Result<Unit> {
    let mut candidate = record(
        "questions/launch-plan.md",
        "question",
        "open",
        ("slack:C0EXAMPLE01/1792000000.000100", "When is the launch?"),
    );
    if let Some(object) = candidate.as_object_mut() {
        object.insert(
            "found_by".to_owned(),
            json!([{"join": "author", "message": REPLY}]),
        );
        object.insert("owner".to_owned(), json!("Ana Ortiz"));
    }
    unit(&json!({
        "messages": [
            message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
            message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT),
            message(bo, "2026-10-30T12:00:00Z", "Bo Berg", "U0BO", bo_text)
        ],
        "candidates": [candidate]
    }))
}

/// An evidence quote the answer would add to a candidate is a write to it, so it comes only from
/// a message check 5 lets change it: Bo's, an unrelated author's, is refused. Controls: the same
/// evidence from Kim's reply, which found the candidate, passes, and so does Bo's message marked
/// `none`, which adds no quote. A build that checks only a candidate's state, fields and rows
/// takes Bo's quote.
#[test]
fn a_candidate_s_evidence_by_an_unrelated_author_is_refused() -> Result<()> {
    let bo = "slack:C0EXAMPLE01/1793007200.000100";
    let thread = kim_found(
        bo,
        "The widget release launches on November 12 is what I heard too.",
    )?;
    let with_evidence = |pointer: &str, quote: &str, bears: &str| {
        json!({
            "records": [{"id": "r1", "evidence": [{"pointer": pointer, "quote": quote, "bears": bears}]}],
            "new_records": [],
            "dispositions": [
                {"pointer": ROOT, "reason": "nothing-new"},
                {"pointer": REPLY, "reason": "nothing-new"},
                {"pointer": bo, "reason": "nothing-new"}
            ]
        })
    };
    let refused = refusals(
        &thread,
        &with_evidence(bo, "is what I heard too", "progress"),
    )?;
    assert!(
        mentions(&refused, "r1") && mentions(&refused, bo),
        "{refused:?}"
    );
    assert_eq!(
        refusals(&thread, &with_evidence(REPLY, ANSWER, "progress"))?,
        Vec::<String>::new()
    );
    assert_eq!(
        refusals(&thread, &with_evidence(bo, "is what I heard too", "none"))?,
        Vec::<String>::new()
    );
    // Never rendered: past the check too, the renderer writes no quote of Bo's into it.
    let render = |answer: &Value| -> Result<usize> {
        let verdict = verdict::parse(answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
        Ok(
            render::plan(&thread, &verdict, &Config::default(), "2026-12-19".parse()?)?
                .edits
                .len(),
        )
    };
    assert_eq!(
        render(&with_evidence(bo, "is what I heard too", "progress"))?,
        0
    );
    assert_eq!(render(&with_evidence(REPLY, ANSWER, "progress"))?, 1);
    Ok(())
}

/// A later message by the author whose post fired join 1 may change the candidate's state, as
/// the unit records every firing message
/// (`thread_unit::joins::every_message_that_fires_join_one_or_two_is_recorded`).
#[test]
fn a_later_message_of_the_author_who_found_a_candidate_may_change_its_state() -> Result<()> {
    let later = "slack:C0EXAMPLE01/1793010800.000100";
    let later_text = "Update: the widget release launches on November 12 for sure.";
    let mut thread = kim_found(later, later_text)?;
    let both = json!([
        {"join": "author", "message": REPLY},
        {"join": "author", "message": later}
    ]);
    thread
        .candidates
        .first_mut()
        .context("the unit has its candidate")?
        .found_by = serde_json::from_value(both)?;
    let answer = json!({
        "records": [{
            "id": "r1",
            "evidence": [{"pointer": later, "quote": "the widget release launches on November 12", "bears": "settles"}],
            "state": "answered", "state_pointer": later,
            "state_quote": "the widget release launches on November 12"
        }],
        "new_records": [],
        "dispositions": [
            {"pointer": ROOT, "reason": "nothing-new"},
            {"pointer": REPLY, "reason": "nothing-new"}
        ]
    });
    assert_eq!(refusals(&thread, &answer)?, Vec::<String>::new());
    Ok(())
}

/// Join 3: the notes of a meeting's own event may change its record's status, `date`,
/// `attendees` and rows; the notes of a later meeting of its series may set an earlier record's
/// row outcome, but not its status. Control: the status change on the earlier record is refused.
#[test]
fn join_three_lets_a_meeting_s_own_notes_change_it_and_a_later_one_s_only_its_rows() -> Result<()> {
    let notes = "drive:1notes000000000000000000000";
    let event = "gcal:primary/weeklysync0000_20261030T173000Z";
    let notes_text = "\u{feff}Please rate these notes\nDecisions\nShip the beta on Monday, agreed by all.\nAttendees: kim@example.com, bo@example.com";
    let meeting = |path: &str, date: &str, status: &str, found: &str| {
        let mut view = record(path, "meeting", status, (event, "Weekly sync"));
        if let Some(object) = view.as_object_mut() {
            object.insert("date".to_owned(), json!(date));
            object.insert(
                "rows".to_owned(),
                json!([{"id": "d1", "text": "Ship the beta", "open": true}]),
            );
            object.insert(
                "found_by".to_owned(),
                json!([{"join": "series", "message": notes, "event": event, "meeting": found}]),
            );
        }
        view
    };
    let thread = unit(&json!({
        "thread_key": notes,
        "messages": [{
            "pointer": notes, "window": W1, "ts": "2026-10-30T18:40:00Z", "stream": "drive",
            "kind": "drive", "author": "Kim Lee", "author_kind": "person",
            "title": "Weekly sync - 2026/10/30 10:28 PDT - Notes by Gemini",
            "text": notes_text, "new": true, "cited": false
        }],
        "candidates": [
            meeting("meetings/2026-10-30-weekly-sync.md", "2026-10-30", "scheduled", "own"),
            meeting("meetings/2026-10-23-weekly-sync.md", "2026-10-23", "held", "earlier")
        ]
    }))?;
    let quote = "Ship the beta on Monday, agreed by all.";
    let row = json!([{"row": "d1", "outcome": "Agreed: the beta ships on Monday", "pointer": notes, "quote": quote}]);
    let answer = json!({
        "records": [
            {
                "id": "r1", "evidence": [{"pointer": notes, "quote": quote, "bears": "settles"}],
                "state": "held", "state_pointer": notes, "state_quote": quote,
                "changes": [
                    {"field": "date", "value": "2026-10-30", "pointer": notes, "quote": quote},
                    {"field": "attendees", "value": ["kim@example.com", "bo@example.com"], "pointer": notes, "quote": "Attendees: kim@example.com, bo@example.com"}
                ],
                "rows": row
            },
            {"id": "r2", "evidence": [{"pointer": notes, "quote": quote, "bears": "settles"}], "rows": row}
        ],
        "new_records": [],
        "dispositions": []
    });
    assert_eq!(refusals(&thread, &answer)?, Vec::<String>::new());
    let mut taken = answer;
    if let Some(verdict) = taken
        .pointer_mut("/records/1")
        .and_then(Value::as_object_mut)
    {
        verdict.insert("state".to_owned(), json!("cancelled"));
        verdict.insert("state_pointer".to_owned(), json!(notes));
        verdict.insert("state_quote".to_owned(), json!(quote));
    }
    let taken = refusals(&thread, &taken)?;
    assert!(mentions(&taken, "r2"), "{taken:?}");
    Ok(())
}

/// Every new message is cited by evidence, a new record or a disposition. Control: a message
/// code disposed of itself, as a filter rule's, needs no disposition from the model.
#[test]
fn a_new_message_with_no_citation_or_disposition_is_refused() -> Result<()> {
    let question = question_unit()?;
    let mut answer = answered();
    if let Some(object) = answer.as_object_mut() {
        object.insert("dispositions".to_owned(), json!([]));
    }
    let uncited = refusals(&question, &answer)?;
    assert!(mentions(&uncited, ROOT), "{uncited:?}");
    assert_eq!(
        refused_with(&question, &answer, &[ROOT.to_owned()])?,
        Vec::<String>::new()
    );
    Ok(())
}

/// A new record whose quotes cite only pointers a given record already cites is refused as a
/// duplicate. Control: one that quotes a message no given record cites passes.
#[test]
fn a_duplicate_new_record_is_refused() -> Result<()> {
    let question = question_unit()?;
    let minted = |pointer: &str, quote: &str| {
        let mut answer = answered();
        if let Some(object) = answer.as_object_mut() {
            object.insert(
                "new_records".to_owned(),
                json!([{
                    "key": "confirm-the-launch-date", "type": "question",
                    "title": "Confirm the launch date", "item": "Confirm the launch date?",
                    "owner": null, "owner_note": null, "date": null, "waiting_on": [],
                    "state": "open", "quotes": [{"pointer": pointer, "quote": quote}]
                }]),
            );
        }
        answer
    };
    let duplicate = refusals(
        &question,
        &minted(ROOT, "Could someone confirm the launch date"),
    )?;
    assert!(
        mentions(&duplicate, "confirm-the-launch-date"),
        "{duplicate:?}"
    );
    assert_eq!(
        refusals(&question, &minted(REPLY, ANSWER))?,
        Vec::<String>::new()
    );
    Ok(())
}

/// A new question of the question thread with the key `key`, quoting the reply's `quote`.
fn new_question(key: &str, quote: &str) -> Value {
    json!({
        "key": key, "type": "question", "title": "Confirm the launch",
        "item": "Confirm the launch?", "owner": null, "owner_note": null, "date": null,
        "waiting_on": [], "state": "open", "quotes": [{"pointer": REPLY, "quote": quote}]
    })
}

/// `answer` with `new` added to its new records.
fn with_new(mut answer: Value, new: Value) -> Value {
    if let Some(minted) = answer.get_mut("new_records").and_then(Value::as_array_mut) {
        minted.push(new);
    }
    answer
}

/// `superseded_by` comes only with the state `replaced`, and names a given record, a current
/// value of one of the unit's series, or a new record of this answer by its key, never the
/// record itself. Control: the key of a new record passes. A build that takes any value with a
/// `/` takes `../../../etc/passwd`, and one that takes any given record takes the record's own
/// path.
#[test]
fn superseded_by_comes_only_with_replaced_and_names_a_record_the_answer_can_name() -> Result<()> {
    let question = question_unit()?;
    let minted = |answer: Value| with_new(answer, new_question("confirm-the-launch", ANSWER));
    let replaced = |by: &str| {
        minted(with_verdict(
            with_verdict(answered(), "state", &json!("replaced")),
            "superseded_by",
            &json!(by),
        ))
    };
    assert_eq!(
        refusals(&question, &replaced("confirm-the-launch"))?,
        Vec::<String>::new()
    );
    for by in [
        "../../../etc/passwd",
        "anything/at-all",
        "questions/launch-date.md",
    ] {
        let refused = refusals(&question, &replaced(by))?;
        assert!(mentions(&refused, by), "{by}: {refused:?}");
    }
    let answered_and_replaced = minted(with_verdict(
        answered(),
        "superseded_by",
        &json!("confirm-the-launch"),
    ));
    let refused = refusals(&question, &answered_and_replaced)?;
    assert!(mentions(&refused, "replaced"), "{refused:?}");
    Ok(())
}

/// The answer that gives the decision `r1` as replaced by `by`, or by nothing it names, beside `second`
/// and a new decision `new-plan` in the state `minted`.
fn replacing(by: Option<&str>, second: &Value, minted: &str) -> Value {
    let mut first = json!({"id": "r1", "evidence": [], "state": "replaced",
        "state_pointer": REPLY, "state_quote": ANSWER});
    if let (Some(first), Some(by)) = (first.as_object_mut(), by) {
        first.insert("superseded_by".to_owned(), json!(by));
    }
    let mut new = new_question("new-plan", ANSWER);
    if let Some(new) = new.as_object_mut() {
        new.insert("type".to_owned(), json!("decision"));
        new.insert("state".to_owned(), json!(minted));
    }
    json!({"records": [first, second], "new_records": [new],
           "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]})
}

/// A decision is replaced only by a decision that is decided once the whole answer is applied: a new
/// one given as `decided`, or a given one that stays or becomes so. One the answer gives `open`, leaves
/// `open`, puts off or replaces in turn is refused, and so is a record of another type, or none. The
/// decision then loses its state alone and keeps the words as evidence, and what is left passes.
/// Controls: a decision that is superseded already, given as replaced again by nothing, writes nothing
/// and passes; a question is replaced by one that is `open`, as the test above has it.
#[test]
fn a_decision_is_replaced_only_by_one_that_is_decided_after_the_answer() -> Result<()> {
    const NEXT: Option<&str> = Some("items/next.md");
    const NEW: Option<&str> = Some("new-plan");
    let plan = |kind: &str, status: &str, first: &str| {
        unit(&json!({
            "messages": [
                message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
                message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
            ],
            "records": [record("items/first.md", "decision", first, (ROOT, ROOT_TEXT)),
                        record("items/next.md", kind, status, (ROOT, ROOT_TEXT))]
        }))
    };
    for (by, (kind, status, state), minted, passes) in [
        (NEW, ("decision", "open", None), "decided", true),
        (NEW, ("decision", "decided", None), "open", false),
        (NEW, ("decision", "decided", None), "deferred", false),
        (NEXT, ("decision", "decided", None), "open", true),
        (NEXT, ("decision", "decided", Some("decided")), "open", true),
        (NEXT, ("decision", "open", Some("decided")), "open", true),
        (NEXT, ("decision", "open", None), "decided", false),
        (
            NEXT,
            ("decision", "decided", Some("open")),
            "decided",
            false,
        ),
        (
            NEXT,
            ("decision", "decided", Some("replaced")),
            "decided",
            false,
        ),
        (NEXT, ("question", "open", None), "decided", false),
        (None, ("decision", "decided", None), "decided", false),
    ] {
        let case = format!("{by:?}, {kind} {status} to {state:?}, new {minted}");
        let thread = plan(kind, status, "decided")?;
        let mut second = json!({"id": "r2", "evidence": []});
        if let (Some(second), Some(state)) = (second.as_object_mut(), state) {
            second.insert("state".to_owned(), json!(state));
            second.insert("state_pointer".to_owned(), json!(REPLY));
            second.insert("state_quote".to_owned(), json!(ANSWER));
            if state == "replaced" {
                second.insert("superseded_by".to_owned(), json!("new-plan"));
            }
        }
        let answer = replacing(by, &second, minted);
        let reasons = refused(&thread, &answer)?;
        let named: Vec<String> = reasons.iter().map(Reason::summary).collect();
        if passes {
            assert!(named.is_empty(), "{case}: {named:?}");
            continue;
        }
        assert_eq!(named, ["replacement-not-in-force \"r1\""], "{case}");
        let detail = reasons.first().map_or("", |reason| reason.detail.as_str());
        for words in [by.unwrap_or("names none"), "decided", "evidence"] {
            assert!(detail.contains(words), "{case}: {words}: {detail}");
        }
        let (rest, resting) = check::without_refused(&thread, &answer, &reasons)
            .with_context(|| format!("{case}: an answer without the state"))?;
        assert!(resting.is_empty(), "{case}: {resting:?}");
        let evidence = json!([{"pointer": REPLY, "quote": ANSWER, "bears": "progress"}]);
        assert_eq!(
            rest.get("records"),
            Some(&json!([{"id": "r1", "evidence": evidence}, second])),
            "{case}"
        );
        assert_eq!(rest.get("new_records"), answer.get("new_records"), "{case}");
        let still = refused(&thread, &rest)?;
        assert!(still.is_empty(), "{case}: {still:?}");
    }
    let settled = plan("decision", "decided", "superseded")?;
    let quiet = json!({"id": "r2", "evidence": []});
    let replaced = json!({
        "id": "r2", "evidence": [], "state": "replaced", "state_pointer": REPLY,
        "state_quote": ANSWER, "superseded_by": "new-plan"
    });
    for (by, second, minted) in [(None, &quiet, "open"), (NEXT, &replaced, "decided")] {
        let reasons = refused(&settled, &replacing(by, second, minted))?;
        assert!(reasons.is_empty(), "{by:?}: {reasons:?}");
    }
    Ok(())
}

/// A `from_row` link onto a candidate meeting's action row is a write to that meeting, so check
/// 5 governs it: a commitment minted from Bo's message, which may not change the meeting, is
/// refused. Control: the same commitment quoting the meeting's own notes passes. A build that
/// checks `from_row` only against given meetings takes Bo's.
#[test]
fn a_from_row_onto_a_candidate_meeting_s_row_passes_check_five() -> Result<()> {
    let notes = "drive:1notes000000000000000000000";
    let event = "gcal:primary/weeklysync0000_20261030T173000Z";
    let bo = "slack:C0EXAMPLE01/1793007200.000100";
    let mut meeting = record(
        "meetings/2026-10-30-weekly-sync.md",
        "meeting",
        "held",
        (event, "Weekly sync"),
    );
    if let Some(object) = meeting.as_object_mut() {
        object.insert("date".to_owned(), json!("2026-10-30"));
        object.insert(
            "rows".to_owned(),
            json!([{"id": "a1", "text": "Bo | Book the room", "open": true}]),
        );
        object.insert(
            "found_by".to_owned(),
            json!([{"join": "series", "message": notes, "event": event, "meeting": "own"}]),
        );
    }
    let thread = unit(&json!({
        "thread_key": notes,
        "messages": [
            {
                "pointer": notes, "window": W1, "ts": "2026-10-30T18:40:00Z", "stream": "drive",
                "kind": "drive", "author": "Kim Lee", "author_kind": "person",
                "title": "Weekly sync - 2026/10/30 10:28 PDT - Notes by Gemini",
                "text": "\u{feff}Please rate these notes\nActions\nBo books the room for Monday.",
                "new": true, "cited": false
            },
            message(bo, "2026-10-30T19:00:00Z", "Bo Berg", "U0BO", "I will book the room for the Monday review.")
        ],
        "candidates": [meeting]
    }))?;
    let minted = |pointer: &str, quote: &str, disposed: &str| {
        json!({
            "records": [{"id": "r1", "evidence": []}],
            "new_records": [{
                "key": "book-the-room", "type": "commitment", "title": "Bo books the room",
                "item": "Book the room.", "owner": "Bo Berg", "owner_note": null, "date": null,
                "waiting_on": [], "state": "open", "quotes": [{"pointer": pointer, "quote": quote}],
                "from_row": {"id": "r1", "row": "a1"}
            }],
            "dispositions": [{"pointer": disposed, "reason": "nothing-new"}]
        })
    };
    let refused = refusals(&thread, &minted(bo, "I will book the room", notes))?;
    assert!(mentions(&refused, "row a1"), "{refused:?}");
    assert_eq!(
        refusals(&thread, &minted(notes, "Bo books the room for Monday.", bo))?,
        Vec::<String>::new()
    );
    // Only a commitment is minted from an action row: the same row minting a question is
    // refused, by the type table's `from_row`.
    let mut question = minted(notes, "Bo books the room for Monday.", bo);
    if let Some(new) = question
        .pointer_mut("/new_records/0")
        .and_then(Value::as_object_mut)
    {
        new.insert("type".to_owned(), json!("question"));
    }
    let refused = refusals(&thread, &question)?;
    assert!(mentions(&refused, "not a commitment"), "{refused:?}");
    Ok(())
}

/// A new record's key may not name an instruction file (`agents`, `claude`, `gemini`, `skill`),
/// which the server refuses with a `400`, nor take a given record's path, which one change would
/// then name twice. Each is refused back to the model with its reason. Control: another key
/// passes.
#[test]
fn a_new_key_naming_an_instruction_file_or_a_given_record_s_path_is_refused() -> Result<()> {
    let question = question_unit()?;
    for key in ["agents", "claude", "gemini", "skill", "launch-date"] {
        let refused = refusals(&question, &with_new(answered(), new_question(key, ANSWER)))?;
        assert!(
            mentions(&refused, &format!("new record {key}:")),
            "{key}: {refused:?}"
        );
    }
    assert_eq!(
        refusals(
            &question,
            &with_new(answered(), new_question("confirm-the-launch", ANSWER))
        )?,
        Vec::<String>::new()
    );
    Ok(())
}

/// A new metric's `as_of` is no later than the day after its newest quoted message, since the
/// series rule supersedes by it: a far-future day is refused. Controls: the message's day, and
/// the day after, which a source may state, pass.
#[test]
fn a_new_metric_as_of_after_its_source_is_refused() -> Result<()> {
    let spend = "slack:C0EXAMPLE06/1794600000.000100";
    let text = "Daily spend: 120 USD for November 13.";
    let thread = unit(&json!({
        "thread_key": spend,
        "messages": [message(spend, "2026-11-13T09:00:00Z", "Bo Berg", "U0BO", text)]
    }))?;
    let minted = |as_of: &str| {
        json!({
            "records": [],
            "new_records": [{
                "key": "daily-spend-2026-11-13", "type": "metric", "title": "Daily spend",
                "item": "Daily spend: 120 USD.", "owner": null, "owner_note": null,
                "date": null, "waiting_on": [], "state": "current", "name": "daily spend",
                "value": 120, "unit": "USD", "as_of": as_of,
                "quotes": [{"pointer": spend, "quote": text}]
            }],
            "dispositions": []
        })
    };
    let refused = refusals(&thread, &minted("2099-01-01"))?;
    assert!(mentions(&refused, "2099-01-01"), "{refused:?}");
    for as_of in ["2026-11-13", "2026-11-14"] {
        assert_eq!(
            refusals(&thread, &minted(as_of))?,
            Vec::<String>::new(),
            "{as_of}"
        );
    }
    Ok(())
}

/// A `tracked_by` item is the reference of an item the unit's context answer gives, whole: a
/// fragment such as `https:` is refused, and so is any item while the answer is marked
/// unavailable. Control: the item's reference passes. A build that reads `tracked_by` as a
/// substring of the context takes `https:`.
#[test]
fn tracked_by_names_only_an_item_of_an_available_context_answer() -> Result<()> {
    let thread = |unavailable: Option<&str>| {
        unit(&json!({
            "messages": [
                message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
                message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
            ],
            "records": [record("questions/launch-date.md", "question", "open", (ROOT, ROOT_TEXT))],
            "context": {
                "window": W1, "subjects": [], "unavailable": unavailable,
                "items": [{
                    "ref": "EXAMPLE-42", "title": "Launch the widget", "status": "open",
                    "links": ["https://tracker.example.com/EXAMPLE-42"]
                }]
            }
        }))
    };
    let tracked = |item: &str| {
        with_verdict(
            answered(),
            "changes",
            &json!([{"field": "tracked_by", "value": [item], "pointer": REPLY, "quote": ANSWER}]),
        )
    };
    assert_eq!(
        refusals(&thread(None)?, &tracked("EXAMPLE-42"))?,
        Vec::<String>::new()
    );
    let fragment = refusals(&thread(None)?, &tracked("https:"))?;
    assert!(mentions(&fragment, "https:"), "{fragment:?}");
    let unavailable = refusals(&thread(Some("the program failed"))?, &tracked("EXAMPLE-42"))?;
    assert!(mentions(&unavailable, "EXAMPLE-42"), "{unavailable:?}");
    Ok(())
}

/// A new record whose only quote of a person's words is one word is refused before the write,
/// as the server's write check would refuse it, so the model can quote more instead of the
/// thread being held. Control: three words pass.
#[test]
fn a_new_record_whose_only_quote_of_a_person_is_too_short_is_refused() -> Result<()> {
    let question = question_unit()?;
    let refused = refusals(
        &question,
        &with_new(answered(), new_question("confirm-the-launch", "launches")),
    )?;
    assert!(mentions(&refused, "confirm-the-launch"), "{refused:?}");
    assert_eq!(
        refusals(
            &question,
            &with_new(
                answered(),
                new_question("confirm-the-launch", "launches on November")
            )
        )?,
        Vec::<String>::new()
    );
    Ok(())
}
