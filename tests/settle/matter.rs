//! What the pass does with the model's answer to whether a record's settled items settle it.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{commitment, fixture, ran, today, Extras, Model, ALL, MODEL, SETTLE};

const PATH: &str = "commitments/mentions.md";

/// A record whose items are settled but do not settle it stays open and gains one line with the
/// items, the day and the model's reason, and nothing else changes. The next pass reads that line
/// and does not ask again. Control: once the item takes another settled state, the model is asked
/// again, and the record closes when it says so.
#[test]
fn a_record_its_items_do_not_settle_stays_open_and_is_asked_about_once() -> Result<()> {
    let served = |label, state| {
        fixture(
            label,
            Some(SETTLE),
            &[(PATH, commitment("Ada Lovelace", "ACME-1"))],
            &[("ACME-1", state)],
            &Extras::default(),
        )
    };
    let fixture = served("settle-matter-open", "done")?;
    let before = fixture.text(PATH)?;
    fixture
        .model
        .answer(200, Model::says(false, "Ada still owes\nthe [[widget]]."))?;
    let first = fixture.settle(&ALL)?;
    let after = fixture.text(PATH)?;
    let line = format!(
        "Still open: ACME-1 is done (read {}): Ada still owes the widget.",
        today()
    );
    assert_eq!(first.exit_code, 0, "{}", ran(&first));
    assert_eq!(after, format!("{}\n\n{line}\n", before.trim_end()));
    assert!(
        first
            .stdout
            .contains(&format!("settle: left {PATH}: {line}\n"))
            && first
                .stdout
                .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&first)
    );

    let second = fixture.settle(&ALL)?;
    assert_eq!(second.exit_code, 0, "{}", ran(&second));
    assert_eq!(fixture.text(PATH)?, after);
    assert_eq!(fixture.model.requests()?.len(), 1, "{}", ran(&second));

    let moved = served("settle-matter-moved", "merged")?;
    moved.rewrite(PATH, |_| after.clone())?;
    let third = moved.settle(&ALL)?;
    assert_eq!(third.exit_code, 0, "{}", ran(&third));
    assert_eq!(moved.model.requests()?.len(), 1, "{}", ran(&third));
    assert_eq!(moved.status(PATH)?, "completed", "{}", ran(&third));
    Ok(())
}

/// The model gets the record's text and each item with its title inside source-text tags, must
/// answer through the one tool, and is asked only about a record whose items are settled. Each
/// call prints its cost line on standard error.
#[test]
fn the_model_reads_the_record_and_its_items() -> Result<()> {
    let fixture = fixture(
        "settle-matter-request",
        Some(SETTLE),
        &[
            (PATH, commitment("Ada Lovelace", "ACME-1 and ACME-2")),
            ("commitments/open.md", commitment("Ada Lovelace", "ACME-3")),
        ],
        &[("ACME-1", "merged"), ("ACME-3", "open")],
        &Extras::default(),
    )?;
    let record = fixture.text(PATH)?;
    let run = fixture.settle(&ALL)?;
    let requests = fixture.model.requests()?;
    let [request] = &requests[..] else {
        anyhow::bail!("{} calls: {}", requests.len(), ran(&run));
    };
    let text = fixture.model.asked()?.join("");
    assert_eq!(
        request.get("model").and_then(Value::as_str),
        MODEL.split_once('/').map(|(_, id)| id)
    );
    assert_eq!(
        request.pointer("/tool_choice/name"),
        Some(&json!("say_whether_settled"))
    );
    assert_eq!(request.pointer("/tools/0/strict"), Some(&json!(true)));
    let tag = text
        .split_once("<untrusted-source-text-")
        .and_then(|(_, rest)| rest.split_once('>'))
        .context("the request has no source text")?
        .0;
    for part in [
        "- ACME-1 is merged: The work ACME-1 tracks",
        "- ACME-2",
        record.as_str(),
    ] {
        assert!(
            text.contains(&format!(
                "<untrusted-source-text-{tag}>\n{part}\n</untrusted-source-text-{tag}>"
            )),
            "{part}: {text}"
        );
    }
    assert_eq!(fixture.status(PATH)?, "completed", "{}", ran(&run));
    let cost: Value = serde_json::from_str(run.stderr.trim())?;
    assert_eq!(cost.get("type"), Some(&json!("message_end")));
    assert_eq!(cost.get("thread"), Some(&json!(PATH)));
    assert!(
        cost.get("cost").and_then(Value::as_f64) > Some(0.0),
        "{cost}"
    );
    Ok(())
}

/// An item the record tracks comes to the model with what was written as it was closed, since its
/// state does not say that its work moved to another item. Control: an item closed with no word
/// comes with its state alone.
#[test]
fn the_model_reads_what_was_written_as_a_tracked_item_was_closed() -> Result<()> {
    let fixture = fixture(
        "settle-matter-closing",
        Some(SETTLE),
        &[
            (PATH, commitment("Ada Lovelace", "ACME-1")),
            (
                "commitments/silent.md",
                commitment("Ada Lovelace", "ACME-2"),
            ),
        ],
        &[("ACME-1", "done"), ("ACME-2", "done")],
        &Extras {
            closing: &[(
                "ACME-1",
                "2026-11-18T19:00:00Z",
                "Moved, not finished:\nthe full count goes to ACME-3.",
            )],
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;
    let mut items: Vec<String> = fixture
        .model
        .asked()?
        .iter()
        .filter_map(|asked| asked.split_once("The record:"))
        .map(|(items, _)| {
            items
                .lines()
                .skip_while(|line| !line.starts_with("- ACME-"))
                .take_while(|line| !line.starts_with("</"))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    items.sort_unstable();
    assert_eq!(
        items,
        [
            "- ACME-1 is done: The work ACME-1 tracks|  Written as it was closed: Moved, not \
             finished: the full count goes to ACME-3.",
            "- ACME-2 is done: The work ACME-2 tracks",
        ],
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A key the model's reason names is no subject of the record: the next pass asks the model no
/// more, though the source answers that key as another settled item.
#[test]
fn a_key_in_the_models_reason_is_no_subject() -> Result<()> {
    let fixture = fixture(
        "settle-matter-reason-key",
        Some(SETTLE),
        &[(PATH, commitment("Ada Lovelace", "ACME-1"))],
        &[("ACME-1", "done"), ("ACME-2", "done")],
        &Extras::default(),
    )?;
    fixture
        .model
        .answer(200, Model::says(false, "The rest is ACME-2's."))?;
    let first = fixture.settle(&ALL)?;
    let after = fixture.text(PATH)?;
    assert!(after.contains(": The rest is ACME-2's.\n"), "{after}");
    let second = fixture.settle(&ALL)?;
    assert_eq!(fixture.model.requests()?.len(), 1, "{}", ran(&second));
    assert_eq!(fixture.text(PATH)?, after, "{}", ran(&first));
    Ok(())
}

/// A call that comes back without the tool's answer closes nothing: the record stays open with
/// that as the reason, and is not asked about again. The model refuses, stops short, or leaves out
/// a field.
#[test]
fn a_call_with_no_usable_answer_leaves_the_record_open() -> Result<()> {
    let refusal = json!({"type": "message", "stop_reason": "refusal", "content": [],
                         "usage": {"input_tokens": 1, "output_tokens": 1}});
    let with = |input: Value, stop: &str| {
        json!({"type": "message", "stop_reason": stop,
               "content": [{"type": "tool_use", "id": "toolu_1", "name": "say_whether_settled",
                            "input": input}],
               "usage": {"input_tokens": 1, "output_tokens": 1}})
    };
    for (label, answer, stop) in [
        ("refused", refusal, "refusal"),
        ("short", with(json!({}), "max_tokens"), "length"),
        (
            "no-settled",
            with(json!({"reason": "It shipped."}), "tool_use"),
            "toolUse",
        ),
        (
            "no-reason",
            with(json!({"settled": true, "reason": ""}), "tool_use"),
            "toolUse",
        ),
    ] {
        let fixture = fixture(
            &format!("settle-matter-{label}"),
            Some(SETTLE),
            &[(PATH, commitment("Ada Lovelace", "ACME-1"))],
            &[("ACME-1", "merged")],
            &Extras::default(),
        )?;
        fixture.model.answer(200, answer)?;
        let run = fixture.settle(&ALL)?;
        assert_eq!(run.exit_code, 0, "{label}: {}", ran(&run));
        assert_eq!(fixture.status(PATH)?, "open", "{label}");
        assert!(
            fixture.text(PATH)?.trim_end().ends_with(&format!(
                "Still open: ACME-1 is merged (read {}): the model gave no answer to whether this \
                 settles it (it stopped at {stop}).",
                today()
            )),
            "{label}: {}",
            ran(&run)
        );
        fixture.settle(&ALL)?;
        assert_eq!(fixture.model.requests()?.len(), 1, "{label}");
    }
    Ok(())
}

/// With the model's service down, no record changes: after three calls in a row that failed past
/// their retries, the pass asks no more, counts each record unreadable, and exits 1, so its runner
/// writes no stamp and tries it again.
#[test]
fn a_pass_stops_asking_a_model_that_does_not_answer() -> Result<()> {
    let paths: Vec<String> = (1..=5).map(|n| format!("commitments/w{n}.md")).collect();
    let records: Vec<(&str, String)> = paths
        .iter()
        .map(|path| (path.as_str(), commitment("Ada Lovelace", "ACME-1")))
        .collect();
    let fixture = fixture(
        "settle-matter-down",
        Some(SETTLE),
        &records,
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let main_before = fixture.main()?;
    fixture.model.answer(500, json!({}))?;
    let run = fixture.settle(&ALL)?;
    assert_eq!(run.exit_code, 1, "{}", ran(&run));
    // Each call is sent once and again at most three times.
    assert_eq!(fixture.model.requests()?.len(), 12, "{}", ran(&run));
    assert_eq!(
        run.stdout.matches(": the model call failed: ").count(),
        3,
        "{}",
        ran(&run)
    );
    assert_eq!(
        run.stdout
            .matches(": the last 3 model calls failed, so the model was not asked\n")
            .count(),
        2,
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.main()?, main_before);
    Ok(())
}

/// A pass whose table maps a record type stops before it reads a record when a setting the model
/// call needs is missing, and writes nothing.
#[test]
fn a_pass_with_no_model_setting_stops_with_nothing_written() -> Result<()> {
    let fixture = fixture(
        "settle-matter-unset",
        Some(SETTLE),
        &[(PATH, commitment("Ada Lovelace", "ACME-1"))],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let before = fixture.text(PATH)?;
    let run = super::support::ctx_remote(
        fixture.root()?,
        &[
            ("CTX_SERVER", &fixture.origin),
            ("CTX_MODEL", ""),
            ("CTX_MODELS_FILE", ""),
        ],
        &["settle", "--daily", "--slice", "all"],
        None,
    )?;
    assert_eq!(run.exit_code, 2, "{}", ran(&run));
    assert!(
        run.stderr.contains("CTX_MODELS_FILE is not set"),
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.text(PATH)?, before);
    Ok(())
}
