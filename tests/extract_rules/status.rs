//! The statuses an answer proposes, what a check of them refuses, and what a second answer loses for
//! it.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use ctx_memory::extract::status::{self, Proposal};
use ctx_memory::extract::verdict::{NewQuote, Reason};
use ctx_memory::extract::{check, render, verdict};
use ctx_memory::extract_toml::Config;
use ctx_memory::unit::Unit;

use super::{answered, message, record, unit, ANSWER, REPLY, REPLY_TEXT, ROOT, ROOT_TEXT};

const TODAY: &str = "2026-12-19";
const QUESTION: &str = "questions/launch-date.md";
/// The whole text of a record, as `ctx record show` gives it.
const TEXT: &str = "---\ntype: question\nstatus: open\n---\nAsked in the release channel.\n";

/// The question thread's messages with `records` beside them, as `field` of the unit.
fn thread(field: &str, records: &Value) -> Result<Unit> {
    let mut fields = json!({"messages": [
        message(ROOT, "2026-10-30T10:00:00Z", "Ana Ortiz", "U0ANA", ROOT_TEXT),
        message(REPLY, "2026-10-30T11:00:00Z", "Kim Lee", "U0KIM", REPLY_TEXT)
    ]});
    if let Some(fields) = fields.as_object_mut() {
        fields.insert(field.to_owned(), records.clone());
    }
    unit(&fields)
}

/// The statuses `answer` proposes for `thread`, every record of which reads as [`TEXT`].
fn proposed(thread: &Unit, answer: &Value) -> Result<Vec<Proposal>> {
    let verdict = verdict::parse(answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let plan = render::plan(thread, &verdict, &Config::default(), TODAY.parse()?)?;
    let texts: BTreeMap<String, String> = plan
        .edits
        .iter()
        .map(|edit| (edit.path.clone(), TEXT.to_owned()))
        .collect();
    Ok(status::proposals(thread, &verdict, &plan, &texts))
}

/// A new record of `kind` in `state`, quoting each of `quotes`.
fn new(key: &str, kind: &str, state: &str, quotes: &[(&str, &str)]) -> Value {
    let quotes: Vec<Value> = quotes
        .iter()
        .map(|(pointer, quote)| json!({"pointer": pointer, "quote": quote}))
        .collect();
    json!({
        "key": key, "type": kind, "title": "The launch", "item": "Launch the widget release.",
        "state": state, "attendees": ["kim@example.com"], "quotes": quotes, "name": "launches",
        "value": 1, "unit": "launch", "as_of": "2026-10-30"
    })
}

/// [`answered`] with `state` in place of its state and `records` as its new records.
fn answer(state: &str, records: &[Value]) -> Value {
    let mut answer = answered();
    if let Some(given) = answer.pointer_mut("/records/0/state") {
        *given = json!(state);
    }
    if let Some(new_records) = answer.get_mut("new_records") {
        *new_records = json!(records);
    }
    answer
}

/// Each new status of a question, commitment, decision or meeting is proposed: a given record's with
/// the status the state sets, the one it has and its whole text, a candidate's as a record's, and a
/// new record's with every quote it gives. A state that is the record's status already is none, and
/// neither is a metric's.
#[test]
fn an_answer_proposes_each_status_it_changes() -> Result<()> {
    let question = record(QUESTION, "question", "open", (ROOT, ROOT_TEXT));
    let mut asks = question.clone();
    if let Some(asks) = asks.as_object_mut() {
        asks.insert("question".to_owned(), json!("When does it launch?"));
    }
    let given = Proposal {
        id: "r1".to_owned(),
        kind: "question".to_owned(),
        item: "When does it launch?".to_owned(),
        before: "open".to_owned(),
        now: "closed".to_owned(),
        pointer: REPLY.to_owned(),
        quote: ANSWER.to_owned(),
        other_quotes: Vec::new(),
        record: Some(TEXT.to_owned()),
    };
    let minted = [
        new(
            "announce",
            "commitment",
            "done",
            &[(ROOT, ROOT_TEXT), (REPLY, ANSWER)],
        ),
        new("launches", "metric", "current", &[(REPLY, ANSWER)]),
        new("review", "meeting", "scheduled", &[(REPLY, ANSWER)]),
    ];
    let announce = Proposal {
        id: "announce".to_owned(),
        kind: "commitment".to_owned(),
        item: "Launch the widget release.".to_owned(),
        before: "none".to_owned(),
        now: "completed".to_owned(),
        pointer: ROOT.to_owned(),
        quote: ROOT_TEXT.to_owned(),
        other_quotes: vec![NewQuote {
            pointer: REPLY.to_owned(),
            quote: ANSWER.to_owned(),
        }],
        record: None,
    };
    let review = Proposal {
        id: "review".to_owned(),
        kind: "meeting".to_owned(),
        now: "scheduled".to_owned(),
        pointer: REPLY.to_owned(),
        quote: ANSWER.to_owned(),
        other_quotes: Vec::new(),
        ..announce.clone()
    };
    let records = thread("records", &json!([asks]))?;
    assert_eq!(
        proposed(&records, &answer("moot", &minted))?,
        vec![given.clone(), announce, review]
    );
    assert_eq!(proposed(&records, &answer("open", &[]))?, vec![]);

    if let Some(asks) = asks.as_object_mut() {
        asks.insert(
            "found_by".to_owned(),
            json!([{"join": "author", "message": REPLY}]),
        );
    }
    let candidates = thread("candidates", &json!([asks]))?;
    assert_eq!(proposed(&candidates, &answer("moot", &[]))?, vec![given]);
    Ok(())
}

/// A meeting's status is proposed only when the answer's state sets it. Code makes a meeting whose
/// own notes are stored `held` whatever the answer says, makes a passed one with none `unconfirmed`,
/// and passes over a message an `unconfirmed` one already cites. Controls: `held` from a message with
/// no notes stored, and a cancellation, are the answer's.
#[test]
fn a_meeting_status_code_sets_is_not_proposed() -> Result<()> {
    for (present, notes, cited, state, proposes) in [
        ("scheduled", true, false, "held", None),
        ("scheduled", false, false, "unconfirmed", None),
        ("unconfirmed", false, true, "held", None),
        ("scheduled", false, false, "held", Some("held")),
        ("unconfirmed", false, false, "held", Some("held")),
        ("cancelled", true, false, "held", Some("held")),
        ("scheduled", true, false, "cancelled", Some("cancelled")),
    ] {
        let mut meeting = record(
            "meetings/launch.md",
            "meeting",
            present,
            (if cited { REPLY } else { ROOT }, ROOT_TEXT),
        );
        if let Some(meeting) = meeting.as_object_mut() {
            meeting.insert("date".to_owned(), json!("2026-10-30"));
            meeting.insert("notes_stored".to_owned(), json!(notes));
        }
        let thread = thread("records", &json!([meeting]))?;
        let now: Vec<String> = proposed(&thread, &answer(state, &[]))?
            .into_iter()
            .map(|proposal| proposal.now)
            .collect();
        assert_eq!(
            now,
            proposes.into_iter().collect::<Vec<_>>(),
            "{present}, notes {notes}, cited {cited}, to {state}"
        );
    }
    Ok(())
}

/// The status of the older value a new metric supersedes is code's, so its edit does not say that the
/// answer states it, and it is not proposed.
#[test]
fn a_superseded_metric_is_not_proposed() -> Result<()> {
    let series = json!([{"name": "launches", "as_of": "2026-10-29", "value": 0, "unit": "launch",
        "current": [{"path": "metrics/launches-0.md", "sha256": "2".repeat(64), "as_of": "2026-10-29"}]}]);
    let thread = thread("series", &series)?;
    let minted = [new("launches", "metric", "current", &[(REPLY, ANSWER)])];
    let mut answer = answer("open", &minted);
    if let Some(records) = answer.get_mut("records") {
        *records = json!([]);
    }
    let verdict = verdict::parse(&answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let plan = render::plan(&thread, &verdict, &Config::default(), TODAY.parse()?)?;
    let older = plan
        .edits
        .iter()
        .find(|edit| edit.path == "metrics/launches-0.md")
        .context("the older metric's edit")?;
    assert_eq!(
        (older.status.as_deref(), older.stated),
        (Some("superseded"), false)
    );
    assert_eq!(proposed(&thread, &answer)?, vec![]);
    Ok(())
}

/// The reasons a check that gives `checks` refuses the statuses of [`answer`]'s question and of a
/// new commitment `announce`, each as the id it is about and its words.
fn refused(checks: Option<&Value>) -> Result<Vec<(String, String)>> {
    let question = record(QUESTION, "question", "open", (ROOT, ROOT_TEXT));
    let thread = thread("records", &json!([question]))?;
    let minted = [new("announce", "commitment", "done", &[(REPLY, ANSWER)])];
    let proposals = proposed(&thread, &answer("answered", &minted))?;
    let input = checks.map(|checks| json!({ "checks": checks }));
    Ok(status::refusals(&proposals, input.as_ref())
        .into_iter()
        .map(|reason| {
            assert_eq!(reason.kind, "status-unsupported");
            (reason.about, reason.detail)
        })
        .collect())
}

/// A status passes only with exactly one entry of its own that supports it and names nothing missing.
/// Any other is refused for that proposal alone, in words that say why and what to do: an entry that
/// does not support it, none, two, an unknown id in its place, one that supports it and yet names what
/// is missing, and no answer at all, which refuses every proposal. Control: an entry for each.
#[test]
fn a_status_passes_only_with_one_entry_that_supports_it() -> Result<()> {
    let entry = |id: &str, missing: &str, supported: bool| {
        json!({"id": id, "parts": [{"part": "the launch", "pointer": REPLY}], "missing": missing,
               "supported": supported})
    };
    let other = entry("announce", "", true);
    let passed = json!([entry("r1", "", true), other]);
    assert_eq!(refused(Some(&passed))?, vec![]);
    for (checks, why) in [
        (
            json!([entry("r1", "the agreed date", false), other]),
            "the agreed date",
        ),
        (json!([entry("r1", "", false), other]), "not say what"),
        (json!([other]), "no entry"),
        (json!([entry("r9", "", true), other]), "no entry"),
        (
            json!([entry("r1", "", true), other, entry("r1", "", true)]),
            "2 entries",
        ),
        (
            json!([entry("r1", "the agreed date", true), other]),
            "the agreed date",
        ),
    ] {
        let reasons = refused(Some(&checks))?;
        let [(about, detail)] = reasons.as_slice() else {
            anyhow::bail!("{checks}: one reason, not {reasons:?}");
        };
        assert_eq!(about, "r1", "{checks}");
        for words in [why, "answered", "superseded_by", "evidence"] {
            assert!(detail.contains(words), "{words}: {detail}");
        }
    }
    for checks in [None, Some(json!("every status is supported"))] {
        let about: Vec<String> = refused(checks.as_ref())?
            .into_iter()
            .map(|(about, _)| about)
            .collect();
        assert_eq!(about, ["r1", "announce"], "{checks:?}");
    }
    Ok(())
}

/// What a check says is missing comes from a model that has read untrusted text, so a reason holds
/// its first 300 characters and no more, in quotation marks as a JSON string.
#[test]
fn a_reason_quotes_the_start_of_what_is_missing() -> Result<()> {
    let missing = format!("the \"agreed\" date\n{}", "é".repeat(400));
    let start: String = missing.chars().take(300).collect();
    for supported in [false, true] {
        let reasons = refused(Some(&json!([
            {"id": "r1", "parts": [], "missing": missing, "supported": supported},
            {"id": "announce", "parts": [], "missing": "", "supported": true}
        ])))?;
        let [(_, detail)] = reasons.as_slice() else {
            anyhow::bail!("one reason, not {reasons:?}");
        };
        assert!(detail.contains(&json!(start).to_string()), "{detail}");
    }
    Ok(())
}

/// The reason a status of `about` is refused for.
fn unsupported(about: &str) -> Reason {
    Reason::new(
        "status-unsupported",
        about,
        "the messages do not show its status",
    )
}

/// A given record loses a refused status and keeps the words as evidence and its field changes, which
/// name their own message; the answer that is left passes.
#[test]
fn a_given_record_loses_a_refused_status_alone() -> Result<()> {
    let question = record(QUESTION, "question", "open", (ROOT, ROOT_TEXT));
    let next = record("questions/next.md", "question", "open", (ROOT, ROOT_TEXT));
    let thread = thread("records", &json!([question, next]))?;
    let mut answer = answer("answered", &[]);
    let records = answer
        .get_mut("records")
        .and_then(Value::as_array_mut)
        .context("the answer's records")?;
    records.push(json!({"id": "r2", "evidence": []}));
    let first = records
        .first_mut()
        .and_then(Value::as_object_mut)
        .context("a verdict")?;
    let owner =
        json!([{"field": "owner", "value": "Kim Lee", "pointer": REPLY, "quote": REPLY_TEXT}]);
    first.insert("evidence".to_owned(), json!([]));
    first.insert("changes".to_owned(), owner.clone());
    let (rest, _) = check::without_refused(&thread, &answer, &[unsupported("r1")])
        .context("an answer without the status")?;
    let kept = rest.pointer("/records/0").context("a verdict")?;
    assert_eq!(kept.get("state"), None, "{rest}");
    assert_eq!(kept.get("changes"), Some(&owner), "{rest}");
    assert_eq!(
        kept.get("evidence"),
        Some(&json!([{"pointer": REPLY, "quote": ANSWER, "bears": "progress"}])),
        "{rest}"
    );
    let verdict = verdict::parse(&rest).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let still = check::check(&thread, &verdict, &[], &Config::default());
    assert!(still.is_empty(), "{still:?}");
    Ok(())
}

/// A verdict whose `superseded_by` names a record that loses its status loses its own state, and so
/// does one that names that verdict's record in turn, so no record is written as replaced by one that
/// is not in force. The lost status is a given record's, named by its path, or a new record's, named by
/// its key, and a new record left out as a duplicate counts too. Each verdict keeps its words as
/// evidence, and the reasons name it. Controls: a verdict that names another record keeps its state,
/// and so does every one when the new record is written in the state the answer gives it.
#[test]
fn a_verdict_loses_its_state_with_the_record_that_replaces_its_own() -> Result<()> {
    let given = ["a", "b", "c", "d"].map(|name| {
        let path = format!("questions/{name}.md");
        record(&path, "question", "open", (ROOT, ROOT_TEXT))
    });
    let thread = thread("records", &json!(given))?;
    let replaced = |id: &str, by: &str| {
        json!({"id": id, "evidence": [], "state": "replaced", "state_pointer": REPLY,
               "state_quote": ANSWER, "superseded_by": by})
    };
    // The verdict on `c` names the lost record, and the one on `b`, before it, names `c`.
    let answer = |first: &Value, by: &str, next: &str| {
        let quotes = [(REPLY, ANSWER)];
        json!({
            "records": [first, replaced("r2", "questions/c.md"), replaced("r3", by),
                        replaced("r4", "other")],
            "new_records": [new("next", "question", next, &quotes),
                            new("other", "question", "open", &quotes)],
            "dispositions": []
        })
    };
    let settled = json!({"id": "r1", "evidence": [], "state": "answered", "state_pointer": REPLY,
        "state_quote": ANSWER});
    let kept = json!({"id": "r1", "evidence": []});
    let duplicate = Reason::new("duplicate", "next", "it quotes only what is cited");
    for (case, answer, reason, loses) in [
        (
            "a given record",
            answer(&settled, "questions/a.md", "open"),
            unsupported("r1"),
            true,
        ),
        (
            "a new record",
            answer(&kept, "next", "answered"),
            unsupported("next"),
            true,
        ),
        (
            "a duplicate",
            answer(&kept, "next", "open"),
            duplicate,
            true,
        ),
        (
            "a new record as it is",
            answer(&kept, "next", "open"),
            unsupported("next"),
            false,
        ),
    ] {
        let (rest, resting) =
            check::without_refused(&thread, &answer, &[reason]).with_context(|| case.to_owned())?;
        let named: Vec<String> = resting.iter().map(Reason::summary).collect();
        let expected: &[&str] = if loses {
            &["replacement-lost \"r3\"", "replacement-lost \"r2\""]
        } else {
            &[]
        };
        assert_eq!(named, expected, "{case}");
        for (at, id) in [("/records/1", "r2"), ("/records/2", "r3")] {
            let evidence = json!([{"pointer": REPLY, "quote": ANSWER, "bears": "progress"}]);
            let left = json!({"id": id, "evidence": evidence});
            let expected = if loses {
                Some(&left)
            } else {
                answer.pointer(at)
            };
            assert_eq!(rest.pointer(at), expected, "{case}");
        }
        assert_eq!(
            rest.pointer("/records/3"),
            answer.pointer("/records/3"),
            "{case}"
        );
    }
    Ok(())
}

/// A new record whose status is refused is written in its type's unsettled state: an item `open`, a
/// meeting said to be held `unconfirmed`, one said to be cancelled `scheduled`, and any other meeting
/// as it is. Control: the record beside it, which no reason names, keeps its state.
#[test]
fn a_new_record_takes_its_unsettled_state() -> Result<()> {
    let thread = thread("records", &json!([]))?;
    for (kind, state, unsettled) in [
        ("question", "answered", "open"),
        ("commitment", "done", "open"),
        ("decision", "decided", "open"),
        ("decision", "open", "open"),
        ("meeting", "held", "unconfirmed"),
        ("meeting", "cancelled", "scheduled"),
        ("meeting", "scheduled", "scheduled"),
        ("meeting", "unconfirmed", "unconfirmed"),
    ] {
        let minted = [
            new("refused", kind, state, &[(REPLY, ANSWER)]),
            new("beside", kind, state, &[(REPLY, ANSWER)]),
        ];
        let (rest, _) = check::without_refused(
            &thread,
            &json!({"records": [], "new_records": minted, "dispositions": []}),
            &[unsupported("refused")],
        )
        .with_context(|| format!("{kind} {state}"))?;
        let state_at = |at: &str| rest.pointer(at).cloned();
        assert_eq!(state_at("/new_records/0/state"), Some(json!(unsettled)));
        assert_eq!(state_at("/new_records/1/state"), Some(json!(state)));
    }
    Ok(())
}
