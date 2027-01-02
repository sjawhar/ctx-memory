//! One thread through `ctx extract`: the call and its `message_end` line, the change and its
//! stamp, the `extract_end` line that ends each thread, and every way a thread ends without a
//! write: sent back and held, stopped, refused, skipped by the ledger, covering no window, or
//! filtered.

use anyhow::{Context as _, Result};
use ctx_memory::extract::verdict::ASKED_SCHEMA;
use serde_json::{json, Value};

use super::{
    answered, covered, extract_lines, message_ends, number, outcome, question_thread, slack,
    summary_field, tool_answer, with, World, ANSWER_QUOTE, FIXTURE_COST, QUESTION, QUESTION_TEXT,
    REPLY_Q, ROOT_Q, W1,
};

#[test]
fn metadata_extract_retries_a_refused_token_and_writes_the_answer() -> Result<()> {
    use crate::support::fake_http::{serve, Response};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let mut world = World::new("extract-metadata")?;
    question_thread(&world)?;
    world.start()?;
    std::fs::remove_file(world.root.join("model-key"))?;

    let minted = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&minted);
    let expires = chrono::Utc::now().timestamp() + 3600;
    let identity = serve("metadata identity", move |request, _| {
        anyhow::ensure!(request.target == "/computeMetadata/v1/instance/service-accounts/default/identity?audience=model-gateway-gce&format=full");
        anyhow::ensure!(
            request.headers.get("metadata-flavor").map(String::as_str) == Some("Google")
        );
        let id = requests.fetch_add(1, Ordering::SeqCst) + 1;
        let claims = URL_SAFE_NO_PAD.encode(json!({"exp": expires}).to_string());
        Ok(Response::json(200, format!("fixture.{claims}.token{id}")))
    })?;
    world.model.raw(401, json!({"error": "expired"}))?;
    world.model.answer(&answered())?;
    let output = world.extract_at(
        &world.origin()?,
        &["--session", "test-run", ROOT_Q],
        &[
            ("CTX_MODEL_TOKEN", "metadata"),
            ("GCE_METADATA_HOST", &identity.to_string()),
        ],
    )?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(outcome(&output, ROOT_Q)?, "written");
    assert_eq!(minted.load(Ordering::SeqCst), 2);
    let model = world.model.lock()?;
    let [(first, first_body), (second, second_body)] = model.requests.as_slice() else {
        anyhow::bail!("expected two model calls");
    };
    assert_eq!(first_body, second_body);
    for (request, id) in [(first, 1), (second, 2)] {
        let claims = URL_SAFE_NO_PAD.encode(json!({"exp": expires}).to_string());
        assert_eq!(
            request.headers.get("authorization"),
            Some(&format!("Bearer fixture.{claims}.token{id}"))
        );
    }
    Ok(())
}

/// A settled question is written in one change: the record's status, its new quote with the
/// colleague's tier, and one `## Changes` line; the change carries the stamp, so the server
/// writes the thread's `written` entry with the commit, whose trailers name the thread and the
/// extractor. The call, and the one that checks its status, print one `message_end` line each in
/// the shape the cost and refusal filters read, with the cost the model file's prices give and no
/// `covered_through`, and the thread ends with
/// `{"type":"extract_end","thread":<key>,"covered_through":<window>}`.
#[test]
fn a_settled_question_is_written_in_one_stamped_change() -> Result<()> {
    let mut world = World::new("extract-written")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 1);

    let lines = message_ends(&output);
    let [line, _] = lines.as_slice() else {
        anyhow::bail!("two message_end lines, not {lines:?}");
    };
    assert_eq!(line.get("session"), Some(&json!("test-run.t1")), "{line}");
    assert_eq!(line.get("thread"), Some(&json!(ROOT_Q)), "{line}");
    assert_eq!(
        line.get("usage"),
        Some(&json!({"input": 19900, "cacheRead": 8800, "cacheWrite": 0, "output": 1500})),
        "{line}"
    );
    assert_eq!(
        line.pointer("/message/stopReason"),
        Some(&json!("toolUse")),
        "{line}"
    );
    assert_eq!(
        line.pointer("/message/role"),
        Some(&json!("assistant")),
        "{line}"
    );
    let cost = number(line.get("cost")).context("the line has a cost")?;
    assert!((cost - FIXTURE_COST).abs() < 1e-9, "{line}");
    assert!(line.get("duration_ms").is_some_and(Value::is_u64), "{line}");
    assert_eq!(line.get("severity"), Some(&json!("INFO")), "{line}");
    assert_eq!(line.get("tool_calls"), Some(&json!(1)), "{line}");

    let record = world.read(QUESTION)?;
    assert!(record.contains("\nstatus: answered\n"), "{record}");
    assert!(
        record.contains(&format!(
            "  - quote: \"{ANSWER_QUOTE}\"\n    source: \"{REPLY_Q}\"\n    tier: 2\n"
        )),
        "{record}"
    );
    assert!(
        record.ends_with(&format!(
            "\n## Changes\n\n- 2026-10-30 answered: \"{ANSWER_QUOTE}\" ({REPLY_Q})\n"
        )),
        "{record}"
    );
    // The fields that state the item are never rewritten.
    for line in QUESTION_TEXT
        .lines()
        .filter(|line| line.starts_with("title:") || line.starts_with("question:"))
    {
        assert!(record.contains(&format!("\n{line}\n")), "{record}");
    }

    let entry = world.entry(ROOT_Q)?.context("the thread has an entry")?;
    let head = world.head()?;
    assert_eq!(entry.get("outcome"), Some(&json!("written")), "{entry}");
    assert_eq!(entry.get("covered_through"), Some(&json!(W1)), "{entry}");
    assert_eq!(entry.get("commit"), Some(&json!(head)), "{entry}");
    let extractor = summary_field(&output, ROOT_Q, "extractor")?;
    assert_eq!(
        entry.get("extractor_version"),
        Some(&json!(extractor)),
        "{entry}"
    );
    assert_eq!(extractor.len(), 64, "{extractor}");
    assert_eq!(outcome(&output, ROOT_Q)?, "written");
    assert_eq!(summary_field(&output, ROOT_Q, "calls")?, "2");
    assert_eq!(summary_field(&output, ROOT_Q, "puts")?, "1");
    assert_eq!(summary_field(&output, ROOT_Q, "covered_through")?, W1);
    assert_eq!(covered(&output, ROOT_Q)?, json!(W1), "{output:?}");
    let message = super::git(&world.tree(), &["log", "-1", "--format=%B"])?;
    assert!(
        message.contains(&format!("Ctx-Thread: {ROOT_Q}")),
        "{message}"
    );
    assert!(
        message.contains(&format!("Ctx-Extractor: {extractor}")),
        "{message}"
    );
    the_request_is_one_forced_tool_call(&world)
}

/// The one request is a forced, strict `submit_verdicts` call with the model file's model id, the
/// asked schema with its fields in their written order, `max_tokens` 32,000 and the key from `CTX_MODEL_KEY_FILE`, its unit's text in
/// source-text tags and its records given by id.
fn the_request_is_one_forced_tool_call(world: &World) -> Result<()> {
    let requests = world.model.requests()?;
    let [(request, body)] = requests.as_slice() else {
        anyhow::bail!("one request, not {}", requests.len());
    };
    let header = |name: &str| {
        request
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    assert_eq!(header("authorization").as_deref(), Some("Bearer test-key"));
    assert_eq!(body.get("model"), Some(&json!("example-model")), "{body}");
    assert_eq!(body.get("max_tokens"), Some(&json!(32000)), "{body}");
    assert_eq!(
        body.get("tool_choice"),
        Some(&json!({"type": "tool", "name": "submit_verdicts"})),
        "{body}"
    );
    assert_eq!(
        body.pointer("/tools/0/strict"),
        Some(&json!(true)),
        "{body}"
    );
    assert!(
        request.body.contains(ASKED_SCHEMA.trim()),
        "{}",
        request.body
    );
    let unit = body
        .pointer("/messages/0/content/0/text")
        .and_then(Value::as_str)
        .context("the unit is the user's text")?;
    assert!(unit.contains("<untrusted-source-text-"), "{unit}");
    assert!(unit.contains("\"r1\""), "{unit}");
    Ok(())
}

/// A model may call the tool with empty lists and then again with its answer: the last call is
/// the answer, so the thread takes one request. When that answer is refused, each call gets a
/// result, as the service requires, and only the last carries the reasons.
#[test]
fn the_last_call_of_an_answer_is_the_answer() -> Result<()> {
    let empty = json!({"records": [], "new_records": [], "dispositions": []});
    let complete = json!({
        "records": [{"id": "r1", "evidence": []}],
        "new_records": [],
        "dispositions": [
            {"pointer": ROOT_Q, "reason": "already-recorded"},
            {"pointer": REPLY_Q, "reason": "nothing-new"}
        ]
    });
    let twice = |last: &Value| {
        let mut body = tool_answer(last, "tool_use");
        if let Some(content) = body.get_mut("content") {
            *content = json!([
                {"type": "tool_use", "id": "toolu_1", "name": "submit_verdicts", "input": empty},
                {"type": "tool_use", "id": "toolu_2", "name": "submit_verdicts", "input": last}
            ]);
        }
        body
    };
    for (label, answers, calls) in [
        ("extract-last-call", vec![twice(&complete)], 1),
        (
            "extract-last-call-refused",
            vec![twice(&empty), twice(&complete)],
            2,
        ),
    ] {
        let mut world = World::new(label)?;
        question_thread(&world)?;
        world.start()?;
        for answer in answers {
            world.model.raw(200, answer)?;
        }
        let output = world.extract(&["--session", "test-run", ROOT_Q])?;
        assert_eq!(world.model.calls()?, calls, "{label}: {output:?}");
        assert_eq!(outcome(&output, ROOT_Q)?, "unchanged", "{output:?}");
        for line in message_ends(&output) {
            assert_eq!(line.get("tool_calls"), Some(&json!(2)), "{line}");
        }
        if let Some((_, body)) = world.model.requests()?.get(1) {
            let result = |at: usize, field: &str| {
                body.pointer(&format!("/messages/2/content/{at}/{field}"))
                    .cloned()
            };
            assert_eq!(result(0, "tool_use_id"), Some(json!("toolu_1")), "{body}");
            assert_eq!(result(1, "tool_use_id"), Some(json!("toolu_2")), "{body}");
            let text = |at| result(at, "content").map(|text| text.to_string().contains("r1"));
            assert_eq!([text(0), text(1)], [Some(false), Some(true)], "{body}");
        }
    }
    Ok(())
}

/// An answer that misses a given id is sent back once with why, and a second miss holds the
/// thread: no change and no entry. Control: the same first miss followed by a complete answer
/// is written. Each call prints its `message_end` line, and the thread's `extract_end` line
/// carries the window the server's answer covers, or null for the held thread, whose summary
/// line ends `covered_through none`.
#[test]
fn an_answer_missing_a_given_id_is_sent_back_once_and_held_on_the_second_miss() -> Result<()> {
    let second = "questions/launch-region.md";
    let missing = json!({
        "records": [{"id": "r1", "evidence": []}],
        "new_records": [],
        "dispositions": [
            {"pointer": ROOT_Q, "reason": "already-recorded"},
            {"pointer": REPLY_Q, "reason": "nothing-new"}
        ]
    });
    let complete = json!({
        "records": [{"id": "r1", "evidence": []}, {"id": "r2", "evidence": []}],
        "new_records": [],
        "dispositions": [
            {"pointer": ROOT_Q, "reason": "already-recorded"},
            {"pointer": REPLY_Q, "reason": "nothing-new"}
        ]
    });
    let region = QUESTION_TEXT.replace(
        "When does the widget release launch?",
        "Which region launches first?",
    );
    for (label, answers, held) in [
        ("extract-missing-held", [&missing, &missing], true),
        ("extract-missing-control", [&missing, &complete], false),
    ] {
        let mut world = World::new(label)?;
        question_thread(&world)?;
        world.record(second, &region)?;
        world.start()?;
        for answer in answers {
            world.model.answer(answer)?;
        }
        let output = world.extract(&["--session", "test-run", ROOT_Q])?;
        assert_eq!(world.model.calls()?, 2, "{label}: {output:?}");
        assert_eq!(message_ends(&output).len(), 2, "{label}: {output:?}");
        let requests = world.model.requests()?;
        let resent = requests
            .get(1)
            .and_then(|(_, body)| body.get("messages"))
            .context("a second request")?;
        let reason = resent
            .pointer("/2/content/0")
            .context("the second request sends the refusal back")?;
        assert_eq!(reason.get("type"), Some(&json!("tool_result")), "{resent}");
        assert_eq!(reason.get("is_error"), Some(&json!(true)), "{resent}");
        assert!(reason.to_string().contains("r2"), "{reason}");
        if held {
            assert_eq!(output.exit_code, 1, "{output:?}");
            assert_eq!(outcome(&output, ROOT_Q)?, "held");
            assert!(
                extract_lines(&output, ROOT_Q)
                    .iter()
                    .any(|line| line.starts_with(&format!("ctx extract: {ROOT_Q} held: "))),
                "{output:?}"
            );
            assert_eq!(world.entry(ROOT_Q)?, None);
            assert_eq!(summary_field(&output, ROOT_Q, "covered_through")?, "none");
            assert_eq!(covered(&output, ROOT_Q)?, Value::Null, "{output:?}");
        } else {
            assert_eq!(output.exit_code, 0, "{output:?}");
            let entry = world.entry(ROOT_Q)?.context("the control has an entry")?;
            assert_eq!(entry.get("outcome"), Some(&json!("unchanged")), "{entry}");
            assert_eq!(summary_field(&output, ROOT_Q, "covered_through")?, W1);
            assert_eq!(covered(&output, ROOT_Q)?, json!(W1), "{output:?}");
        }
    }
    Ok(())
}

/// An answer stopped at `max_tokens` is held, with no second call.
#[test]
fn an_answer_stopped_at_max_tokens_is_held() -> Result<()> {
    let mut world = World::new("extract-max-tokens")?;
    question_thread(&world)?;
    world.start()?;
    world
        .model
        .raw(200, tool_answer(&json!({"records": []}), "max_tokens"))?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(world.model.calls()?, 1);
    let lines = message_ends(&output);
    assert_eq!(
        lines
            .iter()
            .map(|line| line.pointer("/message/stopReason").cloned())
            .collect::<Vec<_>>(),
        vec![Some(json!("length"))],
        "{output:?}"
    );
    assert_eq!(outcome(&output, ROOT_Q)?, "held");
    assert_eq!(summary_field(&output, ROOT_Q, "covered_through")?, "none");
    assert_eq!(covered(&output, ROOT_Q)?, Value::Null, "{output:?}");
    assert_eq!(world.entry(ROOT_Q)?, None);
    assert_eq!(world.read(QUESTION)?, QUESTION_TEXT);
    Ok(())
}

/// A model refusal, as the API answers one (HTTP 200 with `stop_reason` `refusal`), gives a
/// `message_end` line with `stopReason` `refusal` and `stopDetails.type` `refusal`, the line the
/// refusal alert counts, and holds the thread.
#[test]
fn a_model_refusal_is_held_with_its_stop_details() -> Result<()> {
    let mut world = World::new("extract-refusal")?;
    question_thread(&world)?;
    world.start()?;
    world.model.raw(
        200,
        json!({
            "id": "msg_refused", "type": "message", "role": "assistant",
            "model": "example-model", "content": [], "stop_reason": "refusal",
            "stop_sequence": null,
            "stop_details": {"type": "refusal", "category": "cyber", "explanation": "declined"},
            "usage": {"input_tokens": 1000, "output_tokens": 5}
        }),
    )?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(world.model.calls()?, 1);
    let lines = message_ends(&output);
    let [line] = lines.as_slice() else {
        anyhow::bail!("one message_end line, not {lines:?}");
    };
    assert_eq!(
        line.pointer("/message/stopReason"),
        Some(&json!("refusal")),
        "{line}"
    );
    assert_eq!(
        line.pointer("/message/stopDetails/type"),
        Some(&json!("refusal")),
        "{line}"
    );
    assert_eq!(
        line.pointer("/message/stopDetails/category"),
        Some(&json!("cyber")),
        "{line}"
    );
    assert_eq!(line.get("severity"), Some(&json!("WARNING")), "{line}");
    assert_eq!(line.get("tool_calls"), Some(&json!(0)), "{line}");
    assert_eq!(outcome(&output, ROOT_Q)?, "held");
    assert_eq!(world.entry(ROOT_Q)?, None);
    assert_eq!(summary_field(&output, ROOT_Q, "covered_through")?, "none");
    assert_eq!(covered(&output, ROOT_Q)?, Value::Null, "{output:?}");
    Ok(())
}

/// A call the service keeps failing is sent again three times, then prints one `message_end`
/// line with `stopReason` `error`, the last `errorStatus` and no cost, and holds the thread: no
/// change and no entry. Control: a build that holds on the first failure makes one request.
#[test]
fn a_call_that_fails_past_its_retries_prints_an_error_line_and_holds_the_thread() -> Result<()> {
    let mut world = World::new("extract-error")?;
    question_thread(&world)?;
    world.start()?;
    world.model.raw(
        503,
        json!({"type": "error", "error": {"type": "overloaded_error"}}),
    )?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(world.model.calls()?, 4, "{output:?}");
    let lines = message_ends(&output);
    let [line] = lines.as_slice() else {
        anyhow::bail!("one message_end line, not {lines:?}");
    };
    assert_eq!(
        line.pointer("/message/stopReason"),
        Some(&json!("error")),
        "{line}"
    );
    assert_eq!(
        line.pointer("/message/errorStatus"),
        Some(&json!(503)),
        "{line}"
    );
    assert_eq!(line.get("cost"), Some(&json!(0)), "{line}");
    assert_eq!(line.get("severity"), Some(&json!("WARNING")), "{line}");
    assert_eq!(line.get("tool_calls"), Some(&json!(0)), "{line}");
    assert_eq!(outcome(&output, ROOT_Q)?, "held");
    assert_eq!(covered(&output, ROOT_Q)?, Value::Null, "{output:?}");
    assert_eq!(world.entry(ROOT_Q)?, None);
    assert_eq!(world.read(QUESTION)?, QUESTION_TEXT);
    Ok(())
}

/// A quote the client's checks take but the server's write check refuses holds the thread with
/// the server's findings, named by kind and path: here a new commitment quoting a reply that
/// holds a token-shaped credential, which the server keeps out of every record. Nothing is
/// written, no entry is made, and the held line names the finding's kind and path and nothing
/// else: no word of the quote and none of the finding's detail. Controls: the same commitment
/// quoting the reply's other sentence writes, and a build that puts the detail on the held line
/// fails.
#[test]
fn a_quote_the_server_refuses_at_write_holds_the_thread_with_its_findings() -> Result<()> {
    let token = format!("ghs_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    let leaked = format!("Use the build token {token} for the farm");
    let minted = |quote: &str| {
        json!({
            "records": [{"id": "r1", "evidence": []}],
            "new_records": [{
                "key": "confirm-the-launch-plan", "type": "commitment",
                "title": "Kim Lee keeps the launch on plan", "item": "Keep the launch on plan.",
                "owner": "Kim Lee", "owner_note": null, "date": null, "waiting_on": [],
                "state": "open", "quotes": [{"pointer": REPLY_Q, "quote": quote}]
            }],
            "dispositions": [{"pointer": ROOT_Q, "reason": "already-recorded"}]
        })
    };
    for (label, quote, held) in [
        ("extract-server-refuses", leaked.as_str(), true),
        ("extract-server-takes", ANSWER_QUOTE, false),
    ] {
        let mut world = World::new(label)?;
        world.window(
            W1,
            &[
                (
                    "slack",
                    slack(
                        ROOT_Q,
                        "2026-10-30T10:00:00Z",
                        "Ana Ortiz",
                        "U0ANA",
                        "Could someone confirm the launch date for the widget release?",
                    ),
                ),
                (
                    "slack",
                    with(
                        slack(
                            REPLY_Q,
                            "2026-10-30T11:00:00Z",
                            "Kim Lee",
                            "U0KIM",
                            &format!(
                                "The widget release launches on November 12, as planned. {leaked}."
                            ),
                        ),
                        &json!({ "thread": ROOT_Q }),
                    ),
                ),
            ],
        )?;
        world.record(QUESTION, QUESTION_TEXT)?;
        world.start()?;
        world.model.answer(&minted(quote))?;
        let output = world.extract(&["--session", "test-run", ROOT_Q])?;
        assert_eq!(world.model.calls()?, 1, "{output:?}");
        let commitment = world.tree().join("commitments/confirm-the-launch-plan.md");
        if !held {
            assert_eq!(output.exit_code, 0, "{output:?}");
            assert_eq!(outcome(&output, ROOT_Q)?, "written");
            assert!(commitment.exists(), "{output:?}");
            continue;
        }
        assert_eq!(output.exit_code, 1, "{output:?}");
        assert_eq!(outcome(&output, ROOT_Q)?, "held");
        let line = extract_lines(&output, ROOT_Q)
            .into_iter()
            .find(|line| line.starts_with(&format!("ctx extract: {ROOT_Q} held: ")))
            .context("a held line")?;
        assert_eq!(
            line,
            format!(
                "ctx extract: {ROOT_Q} held: the server refused the change: credential \
                 \"commitments/confirm-the-launch-plan.md\""
            ),
            "{output:?}"
        );
        assert!(!output.stdout.contains(&token), "{output:?}");
        assert_eq!(world.entry(ROOT_Q)?, None);
        assert!(!commitment.exists(), "{output:?}");
    }
    Ok(())
}

/// A tree whose rules page names ingest notes holding `notes`, with the question thread.
fn notes_world(label: &str, notes: &str) -> Result<World> {
    let mut world = World::new(label)?;
    question_thread(&world)?;
    world.file(
        "rules.md",
        "---\ntype: rules\ningest_notes: notes/ingest.md\n---\n# Rules\n",
    )?;
    world.record(
        "notes/ingest.md",
        &format!("---\ntype: note\ntitle: Ingest notes\n---\n{notes}\n"),
    )?;
    world.start()?;
    Ok(world)
}

/// The ingest notes the rules page names reach the model as their text, and their text is in
/// the extractor version: two trees that differ only in their notes get two versions. The
/// server refuses an edit to the notes, so the second tree stands for the notes changed by a
/// reviewed pull request. Control: a build that passes the rules page's path for the notes
/// fails both.
#[test]
fn the_ingest_notes_the_rules_page_names_reach_the_model_and_the_version() -> Result<()> {
    let world = notes_world(
        "extract-ingest-notes",
        "Treat the release channel's bot posts as noise.",
    )?;
    world.model.answer(&answered())?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    let requests = world.model.requests()?;
    let system = requests
        .first()
        .and_then(|(_, body)| body.pointer("/system/0/text"))
        .and_then(Value::as_str)
        .context("the request has a system text")?;
    assert!(
        system.contains(
            "# The tree's ingest notes\n\n---\ntype: note\ntitle: Ingest notes\n---\nTreat the release channel's bot posts as noise.\n"
        ),
        "{system}"
    );
    let other = notes_world(
        "extract-ingest-notes-edited",
        "Treat the farm's digests as noise.",
    )?;
    let first = world.extract(&["--version"])?;
    let second = other.extract(&["--version"])?;
    assert_eq!(first.exit_code, 0, "{first:?}");
    assert_eq!(second.exit_code, 0, "{second:?}");
    assert_ne!(first.stdout.trim(), second.stdout.trim());
    Ok(())
}

/// An `ingest_notes` setting that names no record the server can read holds every thread of
/// the run: no request to the model, no write, no entry, and a held line naming the setting.
/// A rules page with no `ingest_notes` setting runs, with no notes in the prompt. Control: a
/// build that proceeds without the notes when the setting is invalid makes a request.
#[test]
fn an_invalid_ingest_notes_setting_holds_every_thread_and_no_setting_runs_without_notes(
) -> Result<()> {
    let other = "slack:C0EXAMPLE05/1793400000.000100";
    let mut world = World::new("extract-invalid-notes")?;
    question_thread(&world)?;
    world.window(
        "20261031T120000Z-0000",
        &[(
            "slack",
            slack(
                other,
                "2026-10-31T09:00:00Z",
                "Bo Berg",
                "U0BO",
                "Could we move the demo to Friday?",
            ),
        )],
    )?;
    world.file(
        "rules.md",
        "---\ntype: rules\ningest_notes: notes/missing.md\n---\n# Rules\n",
    )?;
    world.start()?;
    world.model.answer(&answered())?;
    let head = world.head()?;
    let output = world.extract(&["--session", "test-run", ROOT_Q, other])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(world.model.calls()?, 0, "{output:?}");
    for key in [ROOT_Q, other] {
        assert_eq!(outcome(&output, key)?, "held");
        assert!(
            extract_lines(&output, key)
                .iter()
                .any(|line| line.starts_with(&format!(
                "ctx extract: {key} held: the rules page's ingest_notes setting, notes/missing.md, "
            ))),
            "{output:?}"
        );
        assert_eq!(world.entry(key)?, None);
    }
    assert_eq!(world.head()?, head);
    assert_eq!(world.read(QUESTION)?, QUESTION_TEXT);

    let mut plain = World::new("extract-no-notes")?;
    question_thread(&plain)?;
    plain.start()?;
    plain.model.answer(&answered())?;
    let ran = plain.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(ran.exit_code, 0, "{ran:?}");
    assert_eq!(plain.model.calls()?, 1, "{ran:?}");
    let requests = plain.model.requests()?;
    let system = requests
        .first()
        .and_then(|(_, body)| body.pointer("/system/0/text"))
        .and_then(Value::as_str)
        .context("the request has a system text")?;
    assert!(!system.contains("# The tree's ingest notes"), "{system}");
    Ok(())
}

/// The K-th thread of a run's `message_end` lines name the session `<run>.t<K>`, counted from
/// `--first`. Control: a build that counts from 1 whatever `--first` says names `test-run.t1`.
#[test]
fn session_ids_count_from_first() -> Result<()> {
    let mut world = World::new("extract-first")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let output = world.extract(&["--session", "test-run", "--first", "7", ROOT_Q])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    let sessions: Vec<Value> = message_ends(&output)
        .iter()
        .filter_map(|line| line.get("session").cloned())
        .collect();
    assert_eq!(sessions, vec![json!("test-run.t7"); 2], "{output:?}");
    Ok(())
}

/// A thread whose ledger entry names its present thread version and extractor version makes no
/// request: it prints a cost-0 `message_end` line with `stopReason` `skipped` and its
/// `skipped: unchanged` line. Control: a changed extractor version, here a different cap, makes
/// one request. The extractor version holds the cap: `ctx extract --version` prints another
/// version with `--max-tokens`.
#[test]
fn an_unchanged_thread_makes_no_request() -> Result<()> {
    let mut world = World::new("extract-skip")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let first = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(first.exit_code, 0, "{first:?}");
    assert_eq!(world.model.calls()?, 1);

    let again = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(again.exit_code, 0, "{again:?}");
    assert_eq!(world.model.calls()?, 1, "{again:?}");
    let lines = message_ends(&again);
    let [line] = lines.as_slice() else {
        anyhow::bail!("one message_end line, not {lines:?}");
    };
    assert_eq!(line.get("cost"), Some(&json!(0)), "{line}");
    assert_eq!(
        line.get("usage"),
        Some(&json!({"input": 0, "cacheRead": 0, "cacheWrite": 0, "output": 0})),
        "{line}"
    );
    assert_eq!(
        line.pointer("/message/stopReason"),
        Some(&json!("skipped")),
        "{line}"
    );
    assert_eq!(line.get("severity"), Some(&json!("INFO")), "{line}");
    assert_eq!(line.get("tool_calls"), Some(&json!(0)), "{line}");
    assert!(
        extract_lines(&again, ROOT_Q)
            .contains(&format!("ctx extract: {ROOT_Q} skipped: unchanged").as_str()),
        "{again:?}"
    );

    let version = world.extract(&["--version"])?;
    let capped = world.extract(&["--version", "--max-tokens", "140000"])?;
    assert_eq!(version.exit_code, 0, "{version:?}");
    assert_eq!(
        version.stdout.trim(),
        summary_field(&first, ROOT_Q, "extractor")?
    );
    assert_eq!(capped.exit_code, 0, "{capped:?}");
    assert_ne!(version.stdout.trim(), capped.stdout.trim(), "{capped:?}");

    let changed = world.extract(&["--session", "test-run", "--max-tokens", "140000", ROOT_Q])?;
    assert_eq!(changed.exit_code, 0, "{changed:?}");
    assert_eq!(world.model.calls()?, 2, "{changed:?}");
    Ok(())
}

/// Each thread's `extract_end` line carries, as JSON, the window its ledger entry covers once
/// `ctx extract` is done with it, so the runner needs no read of its own; its summary line, for
/// operators, ends `covered_through <window>`. Both name the window for a thread the server
/// answered (`written`) and for one the ledger skipped (`unchanged`).
#[test]
fn the_summary_line_names_the_window_the_entry_covers() -> Result<()> {
    let mut world = World::new("extract-covered-line")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let first = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(first.exit_code, 0, "{first:?}");
    assert_eq!(outcome(&first, ROOT_Q)?, "written");
    assert_eq!(summary_field(&first, ROOT_Q, "covered_through")?, W1);
    assert_eq!(covered(&first, ROOT_Q)?, json!(W1), "{first:?}");
    let again = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(again.exit_code, 0, "{again:?}");
    assert_eq!(outcome(&again, ROOT_Q)?, "skipped");
    assert_eq!(summary_field(&again, ROOT_Q, "covered_through")?, W1);
    assert_eq!(covered(&again, ROOT_Q)?, json!(W1), "{again:?}");
    Ok(())
}

/// A released thread with no new message since its release makes no request: the release
/// passed it, so it prints one line, `skipped: released covered_through <window>`, the window
/// its entry covers, which its `extract_end` line and summary line also carry. Controls: a
/// changed extractor version, here a different cap, makes one request, as for any other entry;
/// and, in a second tree, a new message in the thread after its release, which changes its
/// thread version, makes one request.
#[test]
fn a_released_thread_with_no_new_message_makes_no_request() -> Result<()> {
    let mut world = World::new("extract-released-skip")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let released = world.extract(&["release", ROOT_Q, "--reason", "passed by hand"])?;
    assert_eq!(released.exit_code, 0, "{released:?}");
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 0, "{output:?}");
    let lines = extract_lines(&output, ROOT_Q);
    assert_eq!(
        lines.len(),
        2,
        "a reason line and a summary line: {output:?}"
    );
    assert_eq!(
        lines.first().copied(),
        Some(format!("ctx extract: {ROOT_Q} skipped: released covered_through {W1}").as_str()),
        "{output:?}"
    );
    assert_eq!(summary_field(&output, ROOT_Q, "covered_through")?, W1);
    assert_eq!(covered(&output, ROOT_Q)?, json!(W1), "{output:?}");
    let capped = world.extract(&["--session", "test-run", "--max-tokens", "140000", ROOT_Q])?;
    assert_eq!(capped.exit_code, 0, "{capped:?}");
    assert_eq!(world.model.calls()?, 1, "{capped:?}");

    let mut world = World::new("extract-released-new-message")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let released = world.extract(&["release", ROOT_Q, "--reason", "passed by hand"])?;
    assert_eq!(released.exit_code, 0, "{released:?}");
    world.window(
        "20261031T120000Z-0000",
        &[(
            "slack",
            with(
                slack(
                    "slack:C0EXAMPLE01/1793090000.000100",
                    "2026-10-31T11:00:00Z",
                    "Kim Lee",
                    "U0KIM",
                    "Confirmed again for the widget release.",
                ),
                &json!({ "thread": ROOT_Q }),
            ),
        )],
    )?;
    let again = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert!(
        world.model.calls()? > 0,
        "a new message after the release made no call: {again:?}"
    );
    assert_ne!(outcome(&again, ROOT_Q)?, "skipped", "{again:?}");
    Ok(())
}

/// A named replay is an operator asking for its threads, so it passes a `released` entry: the
/// released thread makes one request and is written, under the same extractor version as the
/// skip. Without `--replay` the same thread makes none. Control: a build that skips a released
/// thread in a replay makes no request and fails.
#[test]
fn a_replay_extracts_a_released_thread() -> Result<()> {
    let mut world = World::new("extract-released-replay")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let released = world.extract(&["release", ROOT_Q, "--reason", "passed by hand"])?;
    assert_eq!(released.exit_code, 0, "{released:?}");
    let skipped = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(skipped.exit_code, 0, "{skipped:?}");
    assert_eq!(world.model.calls()?, 0, "{skipped:?}");
    assert_eq!(outcome(&skipped, ROOT_Q)?, "skipped");
    let replayed = world.extract(&["--session", "test-run", "--replay", ROOT_Q])?;
    assert_eq!(replayed.exit_code, 0, "{replayed:?}");
    assert_eq!(world.model.calls()?, 1, "{replayed:?}");
    assert_eq!(outcome(&replayed, ROOT_Q)?, "written");
    assert_eq!(
        summary_field(&replayed, ROOT_Q, "extractor")?,
        summary_field(&skipped, ROOT_Q, "extractor")?
    );
    let entry = world.entry(ROOT_Q)?.context("the thread has an entry")?;
    assert_eq!(entry.get("outcome"), Some(&json!("written")), "{entry}");
    assert_eq!(covered(&replayed, ROOT_Q)?, json!(W1), "{replayed:?}");
    Ok(())
}

/// A replay of a one-window thread with no entry and no marker, trimmed by its cap, covers no
/// window: `ctx extract` makes no request and sends no change, prints a cost-0 `message_end`
/// line with `stopReason` `skipped`, an `extract_end` line whose `covered_through` is null,
/// `skipped: the unit covers no window`, and a summary line ending `covered_through none`, and
/// leaves the thread with no entry. A build that sent a stamp for it would leave a change in the
/// server's request log.
#[test]
fn a_unit_that_covers_no_window_makes_no_request_and_sends_no_change() -> Result<()> {
    let mut world = World::new("extract-null")?;
    let root = "slack:C0EXAMPLE02/1793100000.000100";
    let body = "word ".repeat(920);
    let mut messages = vec![(
        "slack",
        slack(root, "2026-11-01T09:00:00Z", "Ana Ortiz", "U0ANA", &body),
    )];
    for n in 1..=7 {
        messages.push((
            "slack",
            with(
                slack(
                    &format!("slack:C0EXAMPLE02/17931001{n:02}.000100"),
                    &format!("2026-11-01T1{n}:00:00Z"),
                    "Bo Berg",
                    "U0BO",
                    &body,
                ),
                &json!({ "thread": root }),
            ),
        ));
    }
    world.window("20261102T100000Z-0000", &messages)?;
    world.start()?;
    world.model.answer(&answered())?;
    let output = world.extract(&[
        "--session",
        "test-run",
        "--replay",
        "--max-tokens",
        "9500",
        root,
    ])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 0);
    let lines = message_ends(&output);
    let [line] = lines.as_slice() else {
        anyhow::bail!("one message_end line, not {lines:?}");
    };
    assert_eq!(line.get("cost"), Some(&json!(0)), "{line}");
    assert_eq!(
        line.pointer("/message/stopReason"),
        Some(&json!("skipped")),
        "{line}"
    );
    assert_eq!(covered(&output, root)?, Value::Null, "{output:?}");
    assert_eq!(summary_field(&output, root, "covered_through")?, "none");
    assert!(
        extract_lines(&output, root)
            .contains(&format!("ctx extract: {root} skipped: the unit covers no window").as_str()),
        "{output:?}"
    );
    assert_eq!(world.entry(root)?, None);
    let log = world
        .server
        .as_mut()
        .context("the server")?
        .stop_and_read_stdout()?;
    assert!(
        !log.iter()
            .any(|line| line.contains("\"command\":\"record rm\"")),
        "{log:?}"
    );
    Ok(())
}

/// A thread whose every new message a filter rule drops makes no request: it prints a cost-0
/// `message_end` line with `stopReason` `filtered` and an `extract_end` line with the window its
/// entry covers, and its entry is `filtered`, with the rule's name as the reason.
#[test]
fn a_filtered_thread_makes_no_request() -> Result<()> {
    let mut world = World::new("extract-filtered")?;
    let issue = "github:example-org/widgets#9";
    let message = |pointer: &str, ts: &str, text: &str| {
        json!({
            "pointer": pointer, "stream": "github:example-org/widgets", "ts": ts,
            "author": "kim-lee", "author_id": "583231", "label": "issue", "text": text
        })
    };
    world.window(
        W1,
        &[
            (
                "github",
                message(
                    issue,
                    "2026-10-30T09:00:00Z",
                    "Build request: check commit 1a2b3c on the farm",
                ),
            ),
            (
                "github",
                message(
                    &format!("{issue}/comment/9001"),
                    "2026-10-30T09:30:00Z",
                    "Build request: check commit 4d5e6f on the farm",
                ),
            ),
        ],
    )?;
    world.start()?;
    world.model.answer(&answered())?;
    let output = world.extract(&["--session", "test-run", issue])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 0);
    let lines = message_ends(&output);
    let [line] = lines.as_slice() else {
        anyhow::bail!("one message_end line, not {lines:?}");
    };
    assert_eq!(line.get("cost"), Some(&json!(0)), "{line}");
    assert_eq!(
        line.pointer("/message/stopReason"),
        Some(&json!("filtered")),
        "{line}"
    );
    let entry = world.entry(issue)?.context("the thread has an entry")?;
    assert_eq!(entry.get("outcome"), Some(&json!("filtered")), "{entry}");
    assert_eq!(
        entry.get("reason"),
        Some(&json!("build-requests")),
        "{entry}"
    );
    assert_eq!(entry.get("covered_through"), Some(&json!(W1)), "{entry}");
    assert_eq!(summary_field(&output, issue, "covered_through")?, W1);
    assert_eq!(covered(&output, issue)?, json!(W1), "{output:?}");
    Ok(())
}

/// A message a filter rule drops is left out of the text the model reads and listed as code's
/// `not-a-record` disposition with the rule's name, so the answer needs no disposition for it.
/// Control: a build that asks the model for the dropped message's disposition refuses this
/// answer, sends it back and calls twice.
#[test]
fn a_message_a_filter_rule_dropped_needs_no_disposition() -> Result<()> {
    let mut world = World::new("extract-partly-filtered")?;
    let issue = "github:example-org/widgets#9";
    let comment = format!("{issue}/comment/9002");
    let message = |pointer: &str, ts: &str, author: &str, id: &str, text: &str| {
        json!({
            "pointer": pointer, "stream": "github:example-org/widgets", "ts": ts,
            "author": author, "author_id": id, "label": "issue", "text": text
        })
    };
    world.window(
        W1,
        &[
            (
                "github",
                message(
                    issue,
                    "2026-10-30T09:00:00Z",
                    "kim-lee",
                    "583231",
                    "Build request: check commit 1a2b3c on the farm",
                ),
            ),
            (
                "github",
                message(
                    &comment,
                    "2026-10-30T09:30:00Z",
                    "ana-ortiz",
                    "77",
                    "Could the farm build the release branch before Friday?",
                ),
            ),
        ],
    )?;
    world.start()?;
    world.model.answer(&json!({
        "records": [], "new_records": [],
        "dispositions": [{"pointer": comment, "reason": "nothing-new"}]
    }))?;
    let output = world.extract(&["--session", "test-run", issue])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 1, "{output:?}");
    assert_eq!(outcome(&output, issue)?, "unchanged");
    let requests = world.model.requests()?;
    let unit = requests
        .first()
        .and_then(|(_, body)| body.pointer("/messages/0/content/0/text"))
        .and_then(Value::as_str)
        .context("the unit is the user's text")?;
    assert!(
        unit.contains(&format!(
            "\"dispositions_by_code\":[{{\"pointer\":\"{issue}\",\"reason\":\"not-a-record\",\"rule\":\"build-requests\"}}]"
        )),
        "{unit}"
    );
    assert!(!unit.contains("check commit 1a2b3c"), "{unit}");
    Ok(())
}

/// `ctx extract release` passes a held thread: the server writes its `released` entry, with the
/// reason and the thread's newest stored window, and no model is asked.
#[test]
fn a_release_passes_a_held_thread_with_a_released_entry() -> Result<()> {
    let mut world = World::new("extract-release")?;
    question_thread(&world)?;
    world.start()?;
    let output = world.extract(&["release", ROOT_Q, "--reason", "held twice; passed by hand"])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 0);
    let entry = world.entry(ROOT_Q)?.context("the thread has an entry")?;
    assert_eq!(entry.get("outcome"), Some(&json!("released")), "{entry}");
    assert_eq!(
        entry.get("reason"),
        Some(&json!("held twice; passed by hand")),
        "{entry}"
    );
    assert_eq!(entry.get("covered_through"), Some(&json!(W1)), "{entry}");
    Ok(())
}

/// `ctx extract --version` and `ctx extract release` call no model, so neither needs the model
/// key: with the key file gone, both answer. A build that reads the key before every command
/// fails both.
#[test]
fn version_and_release_need_no_model_key() -> Result<()> {
    let mut world = World::new("extract-no-key")?;
    question_thread(&world)?;
    world.start()?;
    std::fs::remove_file(world.root.join("model-key"))?;
    let version = world.extract(&["--version"])?;
    assert_eq!(version.exit_code, 0, "{version:?}");
    assert_eq!(version.stdout.trim().len(), 64, "{version:?}");
    let released = world.extract(&["release", ROOT_Q, "--reason", "passed by hand"])?;
    assert_eq!(released.exit_code, 0, "{released:?}");
    let entry = world.entry(ROOT_Q)?.context("the thread has an entry")?;
    assert_eq!(entry.get("outcome"), Some(&json!("released")), "{entry}");
    Ok(())
}

/// A refusal's `stop_details` reach the log as `runner/lib/sessions.sh` keeps them: its `type`,
/// and its `category` when that is a name, else `(withheld)`; never its explanation, which may
/// quote the request. Control: a build that copies the explanation, or any category, puts its
/// words on the line.
#[test]
fn a_refusal_puts_no_explanation_and_no_category_prose_on_any_log_line() -> Result<()> {
    let explanation = "I will not repeat the launch plan for the widget";
    for (label, category, logged) in [
        ("extract-refusal-name", "cyber", "cyber"),
        (
            "extract-refusal-prose",
            "the launch plan request",
            "(withheld)",
        ),
    ] {
        let mut world = World::new(label)?;
        question_thread(&world)?;
        world.start()?;
        world.model.raw(
            200,
            json!({
                "id": "msg_refused", "type": "message", "role": "assistant",
                "model": "example-model", "content": [], "stop_reason": "refusal",
                "stop_sequence": null,
                "stop_details": {"type": "refusal", "category": category, "explanation": explanation},
                "usage": {"input_tokens": 1000, "output_tokens": 5}
            }),
        )?;
        let output = world.extract(&["--session", "test-run", ROOT_Q])?;
        assert_eq!(output.exit_code, 1, "{label}: {output:?}");
        let lines = message_ends(&output);
        let [line] = lines.as_slice() else {
            anyhow::bail!("{label}: one message_end line, not {lines:?}");
        };
        assert_eq!(
            line.pointer("/message/stopDetails/type"),
            Some(&json!("refusal")),
            "{label}: {line}"
        );
        assert_eq!(
            line.pointer("/message/stopDetails/category"),
            Some(&json!(logged)),
            "{label}: {line}"
        );
        for text in [output.stdout.as_str(), output.stderr.as_str()] {
            assert!(!text.contains(explanation), "{label}: {output:?}");
            assert!(
                category == logged || !text.contains(category),
                "{label}: {output:?}"
            );
        }
    }
    Ok(())
}

/// A thread held after its answer is refused twice names on its held line why, by each reason's
/// kind and id, and never the answer's quotes, which are source text the job log keeps out.
/// Control: a build that writes the reasons whole puts the misquote on the line.
#[test]
fn a_held_line_names_reason_kinds_and_ids_but_no_quote() -> Result<()> {
    let mut world = World::new("extract-held-line")?;
    question_thread(&world)?;
    world.start()?;
    let misquote = "The widget launches on the secret date";
    let mut answer = answered();
    if let Some(verdict) = answer
        .pointer_mut("/records/0")
        .and_then(Value::as_object_mut)
    {
        verdict.insert(
            "evidence".to_owned(),
            json!([{"pointer": REPLY_Q, "quote": misquote, "bears": "settles"}]),
        );
        verdict.insert("state_quote".to_owned(), json!(misquote));
    }
    world.model.answer(&answer)?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(world.model.calls()?, 2, "{output:?}");
    let held = extract_lines(&output, ROOT_Q)
        .into_iter()
        .find(|line| line.starts_with(&format!("ctx extract: {ROOT_Q} held: ")))
        .context("a held line")?;
    assert!(held.contains("quote") && held.contains(REPLY_Q), "{held}");
    assert!(!output.stdout.contains(misquote), "{output:?}");
    assert!(!output.stderr.contains(misquote), "{output:?}");
    Ok(())
}

/// A quote that leaves out a link's marks is written with the message's own words, link and all, on
/// one line, and costs no second call. Control: other words between the same link's are refused.
#[test]
fn a_quote_without_its_link_marks_is_written_as_the_message_has_it() -> Result<()> {
    let linked = "The widget release [launches](https://example.com/plan) on November 12";
    for (quote, taken) in [
        (ANSWER_QUOTE, true),
        ("The widget release slips on November 12", false),
    ] {
        let mut world = World::new("extract-link-marks")?;
        question_thread(&world)?;
        world.window(
            W1,
            &[
                (
                    "slack",
                    slack(
                        ROOT_Q,
                        "2026-10-30T10:00:00Z",
                        "Ana Ortiz",
                        "U0ANA",
                        "Could someone confirm the launch date for the widget release?",
                    ),
                ),
                (
                    "slack",
                    with(
                        slack(
                            REPLY_Q,
                            "2026-10-30T11:00:00Z",
                            "Kim Lee",
                            "U0KIM",
                            &format!("{}, as planned.", linked.replace(" on ", "\non ")),
                        ),
                        &json!({ "thread": ROOT_Q }),
                    ),
                ),
            ],
        )?;
        world.start()?;
        let mut answer = answered();
        for at in ["/records/0/evidence/0/quote", "/records/0/state_quote"] {
            *answer.pointer_mut(at).context("a quote")? = json!(quote);
        }
        world.model.answer(&answer)?;
        let output = world.extract(&["--session", "test-run", ROOT_Q])?;
        assert_eq!(
            world.model.calls()?,
            if taken { 1 } else { 2 },
            "{output:?}"
        );
        assert_eq!(output.exit_code, i32::from(!taken), "{output:?}");
        let question = world.read(QUESTION)?;
        assert_eq!(question.contains(linked), taken, "{question}");
        assert_eq!(question.contains("status: answered"), taken, "{question}");
    }
    Ok(())
}

/// A new record that quotes only a message a given record already cites is refused, and when the
/// second answer gives it again it is left out: the rest of that answer is written, and a line names
/// the record. Control: a second answer refused for another reason as well holds the thread, with
/// nothing written.
#[test]
fn a_duplicate_given_twice_is_left_out_and_the_rest_is_written() -> Result<()> {
    for unknown in [false, true] {
        let mut world = World::new("extract-duplicate-twice")?;
        question_thread(&world)?;
        world.start()?;
        let mut answer = answered();
        if let Some(object) = answer.as_object_mut() {
            object.insert(
                "new_records".to_owned(),
                json!([{
                    "key": "confirm-the-launch-date", "type": "question",
                    "title": "Confirm the launch date", "item": "Confirm the launch date?",
                    "waiting_on": [], "state": "open",
                    "quotes": [{
                        "pointer": ROOT_Q,
                        "quote": "Could someone confirm the launch date for the widget release?"
                    }]
                }]),
            );
            // The new record is all that cites the thread's first message.
            object.insert("dispositions".to_owned(), json!([]));
        }
        if unknown {
            if let Some(pointer) = answer.pointer_mut("/records/0/evidence/0/pointer") {
                *pointer = json!(UNKNOWN);
            }
        }
        world.model.answer(&answer)?;
        let output = world.extract(&["--session", "test-run", ROOT_Q])?;
        assert_eq!(world.model.calls()?, 2, "{output:?}");
        let lines = extract_lines(&output, ROOT_Q);
        let left_out =
            format!("ctx extract: {ROOT_Q} left out: duplicate \"confirm-the-launch-date\"");
        assert_eq!(lines.contains(&left_out.as_str()), !unknown, "{output:?}");
        assert_eq!(output.exit_code, i32::from(unknown), "{output:?}");
        let question = world.read(QUESTION)?;
        assert_eq!(
            question.contains("status: answered"),
            !unknown,
            "{question}"
        );
        assert_eq!(world.entry(ROOT_Q)?.is_some(), !unknown, "{output:?}");
    }
    Ok(())
}

/// A given record whose state the second answer still gives without a message, or whose schema
/// refuses it with that state, keeps its status and takes the evidence, and a line names it: held,
/// the thread would be extracted again each run and held each time. The second case is a settled
/// question no one is named for, which no open one may be without a note; the third is refused for the
/// second reason only once the first is gone. Control: with evidence from a
/// message the unit does not hold beside it, the thread is held, with nothing written.
#[test]
fn a_state_refused_twice_is_left_out_and_the_rest_is_written() -> Result<()> {
    let unnamed = QUESTION_TEXT
        .replace("status: open", "status: closed")
        .replace("owner: Kim Lee", "owner: unassigned");
    let schema = format!("record-schema \"{QUESTION}\"");
    let both = format!("state-pointer \"r1\"; {schema}");
    let twice = json!([{"field": "waiting_on", "value": ["Ana Ortiz", "Ana Ortiz"],
        "pointer": REPLY_Q, "quote": ANSWER_QUOTE}]);
    for (text, state, pointed, changes, reason) in [
        (
            QUESTION_TEXT,
            "answered",
            false,
            json!([]),
            "state-pointer \"r1\"",
        ),
        (unnamed.as_str(), "open", true, json!([]), schema.as_str()),
        (QUESTION_TEXT, "answered", false, twice, both.as_str()),
    ] {
        for unknown in [false, true] {
            let mut world = World::new("extract-state-twice")?;
            question_thread(&world)?;
            world.record(QUESTION, text)?;
            world.start()?;
            let mut answer = answered();
            let verdict = answer
                .pointer_mut("/records/0")
                .and_then(Value::as_object_mut)
                .context("the record's verdict")?;
            verdict.insert("state".to_owned(), json!(state));
            verdict.insert("changes".to_owned(), changes.clone());
            if !pointed {
                verdict.insert("state_pointer".to_owned(), json!(""));
                verdict.insert("state_quote".to_owned(), json!(""));
            }
            if unknown {
                verdict.insert(
                    "evidence".to_owned(),
                    json!([{"pointer": UNKNOWN, "quote": ANSWER_QUOTE, "bears": "settles"}]),
                );
            }
            world.model.answer(&answer)?;
            let output = world.extract(&["--session", "test-run", ROOT_Q])?;
            assert_eq!(world.model.calls()?, 2, "{output:?}");
            let line = format!("ctx extract: {ROOT_Q} left out: {reason}");
            assert_eq!(
                extract_lines(&output, ROOT_Q).contains(&line.as_str()),
                !unknown,
                "{output:?}"
            );
            assert_eq!(output.exit_code, i32::from(unknown), "{output:?}");
            let question = world.read(QUESTION)?;
            assert_eq!(question.contains(ANSWER_QUOTE), !unknown, "{question}");
            let status = if pointed {
                "status: closed"
            } else {
                "status: open"
            };
            assert!(question.contains(status), "{question}");
            assert!(!question.contains("waiting_on"), "{question}");
            assert_eq!(world.entry(ROOT_Q)?.is_some(), !unknown, "{output:?}");
        }
    }
    Ok(())
}

/// A message the unit of [`question_thread`] does not hold.
const UNKNOWN: &str = "slack:C0EXAMPLE01/1793009999.000100";

/// Words of the reply with the ones between them left out, as a quote joined across what another
/// speaker says is: its text holds the first four together.
const JOINED: &str = "The widget release launches as planned";

/// A part of a second answer whose quote is not in its message's text is left out and the rest is
/// written, and a line names the message; the first refusal says after which words the text goes on
/// otherwise. A state so quoted leaves the record its status, a new record loses only such a quote,
/// and is not written when it has no other.
#[test]
fn a_misquote_given_twice_is_left_out_and_the_rest_is_written() -> Result<()> {
    let bears = |quote: &str| json!({"pointer": REPLY_Q, "quote": quote, "bears": "settles"});
    let mint = |quotes: &[&str]| {
        let quotes: Vec<Value> = quotes
            .iter()
            .map(|quote| json!({"pointer": REPLY_Q, "quote": quote}))
            .collect();
        json!([{
            "key": "announce-the-launch", "type": "commitment", "title": "Announce the launch",
            "item": "Announce the launch date.", "owner": "Kim Lee", "waiting_on": [],
            "state": "open", "quotes": quotes
        }])
    };
    let minted = "commitments/announce-the-launch.md";
    for (name, evidence, state_quote, new, answered_after, minted_after) in [
        (
            "evidence",
            json!([bears(JOINED), bears(ANSWER_QUOTE)]),
            ANSWER_QUOTE,
            json!([]),
            true,
            false,
        ),
        (
            "state",
            json!([bears(ANSWER_QUOTE)]),
            JOINED,
            json!([]),
            false,
            false,
        ),
        (
            "one-of-two",
            json!([bears(ANSWER_QUOTE)]),
            ANSWER_QUOTE,
            mint(&[JOINED, ANSWER_QUOTE]),
            true,
            true,
        ),
        (
            "only-one",
            json!([bears(ANSWER_QUOTE)]),
            ANSWER_QUOTE,
            mint(&[JOINED]),
            true,
            false,
        ),
    ] {
        let mut world = World::new(&format!("extract-misquote-{name}"))?;
        question_thread(&world)?;
        world.start()?;
        let mut answer = answered();
        for (at, value) in [
            ("/records/0/evidence", evidence),
            ("/records/0/state_quote", json!(state_quote)),
            ("/new_records", new),
        ] {
            *answer.pointer_mut(at).context("a part of the answer")? = value;
        }
        world.model.answer(&answer)?;

        let output = world.extract(&["--session", "test-run", ROOT_Q])?;

        assert_eq!(output.exit_code, 0, "{name}: {output:?}");
        assert_eq!(world.model.calls()?, 2, "{name}: {output:?}");
        let (_, second) = world.model.requests()?.pop().context("the second call")?;
        assert!(
            second.to_string().contains(
                "goes on otherwise after \\\"the widget release launches\\\". Quote only words"
            ),
            "{name}: {second}"
        );
        let line = format!("ctx extract: {ROOT_Q} left out: quote \"{REPLY_Q}\"");
        assert!(
            extract_lines(&output, ROOT_Q).contains(&line.as_str()),
            "{name}: {output:?}"
        );
        let question = world.read(QUESTION)?;
        assert!(question.contains(ANSWER_QUOTE), "{name}: {question}");
        assert!(!question.contains(JOINED), "{name}: {question}");
        assert_eq!(
            question.contains("status: answered"),
            answered_after,
            "{name}: {question}"
        );
        let new = world.read(minted).ok();
        assert_eq!(new.is_some(), minted_after, "{name}: {new:?}");
        assert!(
            !new.is_some_and(|text| text.contains(JOINED)),
            "{name}: a misquote is written"
        );
        assert!(world.entry(ROOT_Q)?.is_some(), "{name}: {output:?}");
    }
    Ok(())
}

/// When a misquoted part is all that cites a new message, the second answer cannot lose it: the thread
/// is held, with nothing written, so no message passes unread.
#[test]
fn a_message_only_a_misquote_cites_holds_the_thread() -> Result<()> {
    let mut world = World::new("extract-misquote-all")?;
    question_thread(&world)?;
    world.start()?;
    let before = world.head()?;
    world.model.answer(&json!({
        "records": [{
            "id": "r1", "changes": [], "rows": [],
            "evidence": [{"pointer": REPLY_Q, "quote": JOINED, "bears": "progress"}]
        }],
        "new_records": [],
        "dispositions": [{"pointer": ROOT_Q, "reason": "already-recorded"}]
    }))?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(outcome(&output, ROOT_Q)?, "held", "{output:?}");
    assert_eq!(world.head()?, before, "{output:?}");
    assert!(world.entry(ROOT_Q)?.is_none(), "{output:?}");
    Ok(())
}

/// `ctx extract filter --check` drops every must-drop sample and keeps every must-keep one, and
/// needs no server. Controls: with the rule removed, a must-drop sample is kept and the check
/// fails; a rule that drops nothing another rule does not is named, and the check fails.
#[test]
fn the_filter_check_drops_every_must_drop_sample_and_keeps_every_must_keep_one() -> Result<()> {
    let root = super::scratch("extract-filter-check")?;
    let samples = root.join("samples.jsonl");
    std::fs::write(
        &samples,
        [
            json!({"expect": "drop", "stream": "github:example-org/widgets", "text": "Build request: check commit 1a2b3c on the farm"}),
            json!({"expect": "drop", "stream": "github:example-org/widgets", "text": "Build request: check commit 4d5e6f"}),
            json!({"expect": "keep", "stream": "github:example-org/widgets", "text": "Could the farm build the release branch before Friday?"}),
            json!({"expect": "keep", "stream": "github:example-org/gears", "text": "Build request: this repository has no farm"}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    )?;
    let rule = "[[filter]]\nname = \"build-requests\"\nrepository = \"example-org/widgets\"\npattern = \"^Build request:\"\n";
    let idle = "[[filter]]\nname = \"idle\"\nchannel = \"C0EXAMPLE09\"\npattern = \"^never$\"\n";
    let check = |toml: &str| -> Result<super::Local> {
        let file = root.join("extract.toml");
        std::fs::write(&file, toml)?;
        super::ctx_remote(
            &root,
            &[],
            &[
                "extract",
                "filter",
                "--check",
                file.to_str().context("UTF-8")?,
                "--samples",
                samples.to_str().context("UTF-8")?,
            ],
            None,
        )
    };
    let passed = check(rule)?;
    assert_eq!(passed.exit_code, 0, "{passed:?}");
    let removed = check("[tiers]\nemail_domains = [\"example.com\"]\n")?;
    assert_eq!(removed.exit_code, 1, "{removed:?}");
    let redundant = check(&format!("{rule}{idle}"))?;
    assert_eq!(redundant.exit_code, 1, "{redundant:?}");
    assert!(
        format!("{}{}", redundant.stdout, redundant.stderr).contains("idle"),
        "{redundant:?}"
    );
    Ok(())
}
