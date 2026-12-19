//! What code checks in an answer before anything is written, each case with the answer that
//! passes beside it.

use anyhow::Result;
use serde_json::{json, Value};

use ctx_memory::extract::{check, verdict};
use ctx_memory::unit::Unit;

use super::{
    answered, message, question_unit, record, unit, ANSWER, REPLY, REPLY_TEXT, ROOT, ROOT_TEXT, W1,
};

/// The reasons code gives for refusing `answer` on `unit`; empty when it passes.
fn refusals(unit: &Unit, answer: &Value) -> Result<Vec<String>> {
    let verdict = verdict::parse(answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    Ok(check::check(unit, &verdict, &[]))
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

#[test]
fn the_tool_input_must_match_the_verdict_schema() {
    assert!(verdict::parse(&answered()).is_ok());
    assert!(verdict::parse(&with_verdict(answered(), "state", &json!("finished"))).is_err());
    assert!(verdict::parse(&with_verdict(answered(), "title", &json!("A new title"))).is_err());
    assert!(verdict::parse(&json!({"records": []})).is_err());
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
    let verdict = verdict::parse(&answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let uncited = check::check(&question, &verdict, &[]);
    assert!(mentions(&uncited, ROOT), "{uncited:?}");
    assert_eq!(
        check::check(&question, &verdict, &[ROOT.to_owned()]),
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
