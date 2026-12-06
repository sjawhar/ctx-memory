//! The disposition ledger: after a session, the runner writes one line for each message it was
//! handed, from the session's `window-result` line, and moves the marker itself, only past the
//! windows each of whose listed messages has a line.
//!
//! These run `run-cycle.sh`'s post-session code on `outcome.rs`'s harness, whose `ctx` notes each
//! marker move with how many ledger lines were written by then.

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::outcome::{
    answer, ended_on_a_model_error, events, listed_pointer, paged_answer, pending_answer, prompt,
    verdict, Around, Attempt, Verdict, FIRST_PENDING,
};

const W1: &str = FIRST_PENDING;
const W2: &str = "20261101T020000Z-0002";

/// A session that ends on a final answer whose last line is `window-result <result>`.
fn reported(result: &Value) -> String {
    events(&[
        prompt(),
        answer(&format!("Handled the windows.\n\nwindow-result {result}")),
    ])
}

/// The runner's post-session code over one session that ended as `events`, with `around` set up.
fn after_one_session(events: &str, around: &Around<'_>) -> Result<Verdict> {
    verdict(None, &[Attempt { status: 0, events }], around)
}

/// The lines of `window`'s ledger file, each parsed.
fn ledger_lines(verdict: &Verdict, window: &str) -> Result<Vec<Value>> {
    verdict
        .ledger
        .get(window)
        .map_or("", String::as_str)
        .lines()
        .map(|line| serde_json::from_str(line).with_context(|| format!("ledger line {line}")))
        .collect()
}

/// The pointers `window`'s ledger lines name, in the order they were written.
fn ledger_pointers(verdict: &Verdict, window: &str) -> Result<Vec<String>> {
    Ok(ledger_lines(verdict, window)?
        .iter()
        .filter_map(|line| line.get("pointer").and_then(Value::as_str))
        .map(str::to_owned)
        .collect())
}

fn waiting_line(window: &str, missing: usize, listed: usize) -> String {
    format!(
        "run-cycle: window {window}: {missing} of its {listed} listed messages have no disposition; the marker waits before it"
    )
}

#[test]
fn the_runner_writes_one_ledger_line_per_listed_pointer_before_it_moves_the_marker() -> Result<()> {
    let pending = pending_answer(&[(W1, 2), (W2, 1)]);
    let result = json!({"windows": [
        {"window": W1, "dispositions": [
            {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]},
            {"reason": "nothing-new", "pointers": [listed_pointer(W1, 2), "echo:C0EXAMPLE09/not-listed"]}
        ]},
        {"window": W2, "dispositions": [
            {"reason": "already-recorded", "pointers": [listed_pointer(W2, 1)]}
        ]},
        {"window": "20261101T030000Z-0003", "dispositions": [
            {"reason": "nothing-new", "pointers": [listed_pointer("20261101T030000Z-0003", 1)]}
        ]}
    ]});
    let verdict = after_one_session(
        &reported(&result),
        &Around {
            pending: &[&pending],
            records: &["decisions/a.md"],
            ..Around::default()
        },
    )?;

    ensure!(
        verdict.status.success(),
        "a cycle whose every listed message has a disposition failed: {}",
        verdict.stderr
    );
    let stamp = regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$")?;
    let first = ledger_lines(&verdict, W1)?;
    let second = ledger_lines(&verdict, W2)?;
    ensure!(
        first.len() == 2 && second.len() == 1,
        "the ledger does not hold one line per listed message: {:?}",
        verdict.ledger
    );
    for line in first.iter().chain(&second) {
        ensure!(
            line.get("mode") == Some(&json!("windows"))
                && line.get("session") == Some(&json!("ctx-agent-test-1"))
                && line
                    .get("at")
                    .and_then(Value::as_str)
                    .is_some_and(|at| stamp.is_match(at)),
            "a ledger line is not of the runner's shape: {line}"
        );
    }
    ensure!(
        first.first()
            == Some(&json!({
                "pointer": listed_pointer(W1, 1), "window": W1,
                "at": first.first().and_then(|line| line.get("at")).cloned().unwrap_or_default(),
                "disposition": "record", "record": "decisions/a.md",
                "mode": "windows", "session": "ctx-agent-test-1"
            })),
        "the record line is not as written: {first:?}"
    );
    ensure!(
        first.get(1).and_then(|line| line.get("reason")) == Some(&json!("nothing-new"))
            && first.get(1).and_then(|line| line.get("disposition")) == Some(&json!("none"))
            && second.first().and_then(|line| line.get("reason"))
                == Some(&json!("already-recorded")),
        "the reasons are not as written: {first:?} {second:?}"
    );
    ensure!(
        verdict.ledger.len() == 2,
        "the runner wrote a ledger for a window the answer did not list: {:?}",
        verdict.ledger.keys()
    );
    ensure!(
        verdict.moves == [format!("marker advance {W2} (ledger 3)")],
        "the runner did not move the marker once, past both windows, after the three lines: {:?}",
        verdict.moves
    );
    Ok(())
}

#[test]
fn a_window_whose_result_leaves_a_pointer_out_is_not_passed() -> Result<()> {
    let pending = pending_answer(&[(W1, 2), (W2, 1)]);
    let result = json!({"windows": [
        {"window": W1, "dispositions": [
            {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]}
        ]},
        {"window": W2, "dispositions": [
            {"reason": "already-recorded", "pointers": [listed_pointer(W2, 1)]}
        ]}
    ]});
    let verdict = after_one_session(
        &reported(&result),
        &Around {
            pending: &[&pending],
            records: &["decisions/a.md"],
            ..Around::default()
        },
    )?;

    ensure!(
        ledger_pointers(&verdict, W1)? == [listed_pointer(W1, 1)],
        "the ledger of {W1} does not hold the one disposition given: {:?}",
        verdict.ledger
    );
    ensure!(
        verdict.moves.is_empty(),
        "the runner moved the marker past a message with no disposition: {:?}",
        verdict.moves
    );
    ensure!(
        verdict
            .stderr
            .lines()
            .filter(|line| line.starts_with("run-cycle: window "))
            .collect::<Vec<_>>()
            == [waiting_line(W1, 1, 2)],
        "the runner did not name the one window that waits: {}",
        verdict.stderr
    );
    ensure!(
        verdict.status.code() == Some(1),
        "a cycle that left a window waiting exited {}",
        verdict.status
    );
    Ok(())
}

#[test]
fn a_disposition_naming_a_record_that_does_not_exist_keeps_its_window_waiting() -> Result<()> {
    let pending = pending_answer(&[(W1, 2)]);
    let result = json!({"windows": [
        {"window": W1, "dispositions": [
            {"record": "decisions/missing.md", "pointers": [listed_pointer(W1, 1)]},
            {"reason": "nothing-new", "pointers": [listed_pointer(W1, 2)]}
        ]}
    ]});
    let verdict = after_one_session(
        &reported(&result),
        &Around {
            pending: &[&pending],
            records: &["decisions/a.md"],
            ..Around::default()
        },
    )?;

    ensure!(
        ledger_pointers(&verdict, W1)? == [listed_pointer(W1, 2)],
        "a disposition naming no record the server holds reached the ledger: {:?}",
        verdict.ledger
    );
    ensure!(
        verdict.moves.is_empty() && verdict.stderr.contains(&waiting_line(W1, 1, 2)),
        "the window whose record does not exist did not wait: {:?} {}",
        verdict.moves,
        verdict.stderr
    );
    ensure!(verdict.status.code() == Some(1), "{}", verdict.status);
    Ok(())
}

#[test]
fn a_page_is_recorded_only_when_each_pointer_of_the_page_has_a_line() -> Result<()> {
    let pending = paged_answer(&[(W1, 7, Some((0, 3)))]);
    let page: Vec<String> = (1..=3).map(|n| listed_pointer(W1, n)).collect();
    let whole = json!({"windows": [{"window": W1, "dispositions": [
        {"reason": "nothing-new", "pointers": page}
    ]}]});
    let partial = json!({"windows": [{"window": W1, "dispositions": [
        {"reason": "nothing-new", "pointers": page.get(..2).unwrap_or_default()}
    ]}]});
    let recorded = after_one_session(
        &reported(&whole),
        &Around {
            pending: &[&pending],
            ..Around::default()
        },
    )?;
    let unrecorded = after_one_session(
        &reported(&partial),
        &Around {
            pending: &[&pending],
            ..Around::default()
        },
    )?;

    ensure!(
        recorded.status.success()
            && recorded.moves
                == [format!(
                    "marker page {W1} {} (ledger 3)",
                    listed_pointer(W1, 3)
                )],
        "the runner did not record the page once each of its messages had a line: {:?} {}",
        recorded.moves,
        recorded.stderr
    );
    ensure!(
        unrecorded.moves.is_empty() && unrecorded.stderr.contains(&waiting_line(W1, 1, 3)),
        "the runner recorded a page one of whose messages has no line: {:?} {}",
        unrecorded.moves,
        unrecorded.stderr
    );
    Ok(())
}

#[test]
fn a_partial_page_stops_the_run_before_a_later_disposed_window() -> Result<()> {
    let result = json!({"windows": [
        {"window": W1, "dispositions": [
            {"reason": "nothing-new", "pointers": [listed_pointer(W1, 1)]}
        ]},
        {"window": W2, "dispositions": [
            {"reason": "nothing-new", "pointers": [listed_pointer(W2, 1)]}
        ]}
    ]});
    for (total, expected) in [
        (
            2,
            format!("marker page {W1} {} (ledger 2)", listed_pointer(W1, 1)),
        ),
        (1, format!("marker advance {W2} (ledger 2)")),
    ] {
        let pending = paged_answer(&[(W1, total, Some((0, 1))), (W2, 1, None)]);
        let verdict = after_one_session(
            &reported(&result),
            &Around {
                pending: &[&pending],
                ..Around::default()
            },
        )?;
        ensure!(
            verdict.status.success() && verdict.moves == [expected],
            "the run did not stop at its first non-final page (total {total}): {:?} {}",
            verdict.moves,
            verdict.stderr
        );
    }
    Ok(())
}

#[test]
fn the_runner_never_moves_the_marker_past_a_pointer_without_a_line() -> Result<()> {
    let pending = pending_answer(&[(W1, 2)]);
    let earlier = json!({
        "pointer": listed_pointer(W1, 1), "window": W1, "at": "2026-11-01T01:30:00Z",
        "disposition": "none", "reason": "nothing-new", "mode": "windows",
        "session": "ctx-agent-earlier"
    })
    .to_string()
        + "\n";
    let ledger = [(W1, earlier.as_str())];
    let first_again = json!({"windows": [{"window": W1, "dispositions": [
        {"reason": "nothing-new", "pointers": [listed_pointer(W1, 1)]}
    ]}]});
    let second_only = json!({"windows": [{"window": W1, "dispositions": [
        {"reason": "nothing-new", "pointers": [listed_pointer(W1, 2)]}
    ]}]});
    let around = Around {
        pending: &[&pending],
        ledger: &ledger,
        ..Around::default()
    };
    let held = after_one_session(&reported(&first_again), &around)?;
    let passed = after_one_session(&reported(&second_only), &around)?;

    ensure!(
        held.moves.is_empty() && held.status.code() == Some(1),
        "the runner moved the marker past {} with no line: {:?} {}",
        listed_pointer(W1, 2),
        held.moves,
        held.stderr
    );
    ensure!(
        passed.moves == [format!("marker advance {W1} (ledger 2)")] && passed.status.success(),
        "a line an earlier cycle wrote did not count for the window: {:?} {}",
        passed.moves,
        passed.stderr
    );
    Ok(())
}

#[test]
fn a_window_that_names_a_pointer_twice_is_dropped_whole() -> Result<()> {
    let pending = pending_answer(&[(W1, 2)]);
    let result = json!({"windows": [{"window": W1, "dispositions": [
        {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1), listed_pointer(W1, 2)]},
        {"reason": "nothing-new", "pointers": [listed_pointer(W1, 2)]}
    ]}]});
    let verdict = after_one_session(
        &reported(&result),
        &Around {
            pending: &[&pending],
            records: &["decisions/a.md"],
            ..Around::default()
        },
    )?;

    ensure!(
        ledger_pointers(&verdict, W1)?.is_empty() && verdict.moves.is_empty(),
        "a window whose dispositions disagree reached the ledger: {:?} {:?}",
        verdict.ledger,
        verdict.moves
    );
    ensure!(
        verdict.stderr.contains(&waiting_line(W1, 2, 2)),
        "{}",
        verdict.stderr
    );
    Ok(())
}

#[test]
fn repeated_window_entries_with_conflicting_dispositions_are_dropped_whole() -> Result<()> {
    let pending = pending_answer(&[(W1, 1)]);
    let result = json!({"windows": [
        {"window": W1, "dispositions": [
            {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]}
        ]},
        {"window": W1, "dispositions": [
            {"reason": "nothing-new", "pointers": [listed_pointer(W1, 1)]}
        ]}
    ]});
    let verdict = after_one_session(
        &reported(&result),
        &Around {
            pending: &[&pending],
            records: &["decisions/a.md"],
            ..Around::default()
        },
    )?;

    ensure!(
        ledger_pointers(&verdict, W1)?.is_empty() && verdict.moves.is_empty(),
        "conflicting dispositions in repeated entries reached the ledger or marker: {:?} {:?}",
        verdict.ledger,
        verdict.moves
    );
    ensure!(
        verdict.stderr.contains(&waiting_line(W1, 1, 1)),
        "{}",
        verdict.stderr
    );
    ensure!(verdict.status.code() == Some(1), "{}", verdict.status);
    Ok(())
}

#[test]
fn a_window_session_that_moves_the_marker_fails_the_cycle() -> Result<()> {
    let pending = pending_answer(&[(W1, 1)]);
    let result = json!({"windows": [{"window": W1, "dispositions": [
        {"reason": "nothing-new", "pointers": [listed_pointer(W1, 1)]}
    ]}]});
    let verdict = after_one_session(
        &reported(&result),
        &Around {
            pending: &[&pending],
            marker_moves: &[(1, W1)],
            ..Around::default()
        },
    )?;

    ensure!(
        verdict.status.code() == Some(1)
            && verdict
                .lines_saying("the session moved the marker, which only the runner moves")
                .len()
                == 1,
        "a session that moved the marker did not fail the cycle saying so ({}): {}",
        verdict.status,
        verdict.stderr
    );
    ensure!(
        ledger_pointers(&verdict, W1)?.is_empty() && verdict.moves.is_empty(),
        "the runner went on after the session moved the marker: {:?} {:?}",
        verdict.ledger,
        verdict.moves
    );
    Ok(())
}

/// A window with no new message has nothing to dispose of, so the runner passes it whatever the
/// session reported; once every window the session was handed is passed, a model error at its end
/// gets no fresh session, since none is left for one.
#[test]
fn an_empty_window_is_passed_and_a_model_error_after_it_gets_no_retry() -> Result<()> {
    let pending = pending_answer(&[(W1, 0)]);
    let errored = ended_on_a_model_error(Some(500));
    let verdict = verdict(
        None,
        &[Attempt {
            status: 1,
            events: &errored,
        }],
        &Around {
            pending: &[&pending],
            ..Around::default()
        },
    )?;

    ensure!(
        verdict.moves == [format!("marker advance {W1} (ledger 0)")],
        "the runner did not pass the empty window: {:?} {}",
        verdict.moves,
        verdict.stderr
    );
    ensure!(
        verdict.sessions == 1,
        "a model error after every window was passed got a fresh session: {}",
        verdict.stderr
    );
    Ok(())
}

#[test]
fn a_pending_answer_larger_than_one_argument_keeps_its_dispositions() -> Result<()> {
    let mut pending: Value = serde_json::from_str(&pending_answer(&[(W1, 1)]))?;
    pending
        .pointer_mut("/data")
        .and_then(Value::as_object_mut)
        .context("the pending fixture has no data object")?
        .insert(
            "delta".to_owned(),
            json!({"text": "x".repeat(23 * 1024 * 1024)}),
        );
    let pending = pending.to_string();
    ensure!(pending.len() > 131_072 && pending.len() < 24 * 1024 * 1024);
    let result = json!({"windows": [{"window": W1, "dispositions": [
        {"reason": "nothing-new", "pointers": [listed_pointer(W1, 1)]}
    ]}]});
    let verdict = after_one_session(
        &reported(&result),
        &Around {
            pending: &[&pending],
            ..Around::default()
        },
    )?;
    ensure!(
        verdict.status.success() && verdict.moves == [format!("marker advance {W1} (ledger 1)")],
        "a supported pending answer lost its disposition ({:?}): {}",
        verdict.moves,
        verdict.stderr
    );
    Ok(())
}

#[test]
fn only_complete_dispositions_for_the_ledgers_window_count() -> Result<()> {
    let pending = pending_answer(&[(W1, 1)]);
    let complete = json!({
        "pointer": listed_pointer(W1, 1), "window": W1, "at": "2026-11-01T01:30:00Z",
        "disposition": "none", "reason": "nothing-new", "mode": "windows",
        "session": "ctx-agent-earlier"
    });
    let mut invalid = Vec::new();
    for key in ["window", "at", "disposition", "reason", "mode", "session"] {
        let mut line = complete.clone();
        line.as_object_mut()
            .context("the fixture is not an object")?
            .remove(key);
        invalid.push((format!("missing {key}"), line));
    }
    for (key, value) in [
        ("window", json!(W2)),
        ("at", json!("not-a-time")),
        ("mode", json!("other")),
        ("session", json!("")),
        ("reason", json!("")),
        ("disposition", json!("unknown")),
        ("pointer", json!(null)),
    ] {
        let mut line = complete.clone();
        line.as_object_mut()
            .context("the fixture is not an object")?
            .insert(key.to_owned(), value);
        invalid.push((format!("invalid {key}"), line));
    }
    let mut no_record = complete.clone();
    no_record
        .as_object_mut()
        .context("the fixture is not an object")?
        .insert("disposition".to_owned(), json!("record"));
    no_record
        .as_object_mut()
        .context("the fixture is not an object")?
        .remove("reason");
    invalid.push(("missing record".to_owned(), no_record));
    for (label, line) in invalid {
        let ledger = format!("{line}\n");
        let verdict = after_one_session(
            &reported(&json!({"windows": []})),
            &Around {
                pending: &[&pending],
                ledger: &[(W1, &ledger)],
                ..Around::default()
            },
        )?;
        ensure!(
            verdict.status.code() == Some(1)
                && verdict.moves.is_empty()
                && verdict.stderr.contains(&format!(
                    "window {W1}: ignoring incomplete disposition at line 1"
                ))
                && verdict.stderr.contains(&waiting_line(W1, 1, 1)),
            "{label} counted as a complete disposition or had no warning: {:?} {}",
            verdict.moves,
            verdict.stderr
        );
    }
    for disposition in [
        complete,
        json!({"pointer": listed_pointer(W1, 1), "window": W1, "at": "2026-11-01T01:30:00Z",
            "disposition": "record", "record": "decisions/existing.md",
            "mode": "threads", "session": "ctx-agent-earlier"}),
    ] {
        let ledger = format!("{disposition}\n");
        let verdict = after_one_session(
            &reported(&json!({"windows": []})),
            &Around {
                pending: &[&pending],
                ledger: &[(W1, &ledger)],
                ..Around::default()
            },
        )?;
        ensure!(
            verdict.status.success() && verdict.moves.len() == 1 && verdict.stderr.is_empty(),
            "a complete disposition was not accepted: {:?} {}",
            verdict.moves,
            verdict.stderr
        );
    }
    Ok(())
}
