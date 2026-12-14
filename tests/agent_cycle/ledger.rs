//! The disposition ledger: after a session, the runner writes one line for each message it was
//! handed, from the session's `window-result` line, and moves the marker itself, only past the
//! windows each of whose listed messages has a line.
//!
//! Most run `run-cycle.sh`'s post-session code on `outcome.rs`'s harness, whose `ctx` notes each
//! marker move with how many ledger lines were written by then; those that use a `CycleRig` run
//! the whole runner on `filesystem.rs`'s rig.

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::filesystem::{assert_refused, share_ledger_lines, CycleRig};
use crate::fixtures::{contract_value, write_executable};
use crate::outcome::{
    answer, ended_on_a_model_error, events, listed_pointer, paged_answer, pending_answer, prompt,
    verdict, wrote, Around, Attempt, Verdict, FIRST_PENDING,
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
    verdict(&[Attempt { status: 0, events }], around)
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

/// A session that ends on a final answer that holds no `window-result` line, as a session whose
/// `ctx_rules` read was refused as too long ends
/// (`skill://ctx-memory-ingest/references/long-reads.md`).
fn reported_nothing(text: &str) -> String {
    events(&[prompt(), answer(text)])
}

/// A session that could not read the rules page ends without its result line, so the runner
/// writes no ledger line, passes no window and moves no marker: a run that read no rules looks
/// incomplete, and the backlog is the operator's signal. Control, in the same test: the same
/// session, ending with the result line its prompt otherwise orders, passes the window.
#[test]
fn a_session_that_read_no_rules_ends_without_its_result_line_and_passes_no_window() -> Result<()> {
    let pending = pending_answer(&[(W1, 1)]);
    let pendings = [pending.as_str()];
    let report = "ctx_rules refused the rules page as too long: 300000 bytes, over the \
                  262144-byte limit. I wrote nothing and read no rules.";
    let around = Around {
        pending: &pendings,
        records: &["decisions/a.md"],
        ..Around::default()
    };
    let silent = after_one_session(&reported_nothing(report), &around)?;
    ensure!(
        silent.moves.is_empty()
            && silent.ledger.is_empty()
            && silent.stderr.contains(&waiting_line(W1, 1, 1)),
        "a session that ended without its result line passed a window: {:?} {:?} {}",
        silent.moves,
        silent.ledger,
        silent.stderr
    );

    let result = json!({"windows": [{"window": W1, "dispositions": [
        {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]}
    ]}]});
    let spoken = after_one_session(&reported(&result), &around)?;
    ensure!(
        spoken.moves == [format!("marker advance {W1} (ledger 1)")],
        "control: the same session with its result line passed no window, so the check above \
         proves nothing: {:?} {}",
        spoken.moves,
        spoken.stderr
    );
    Ok(())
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

/// A message a session cannot read at all gets no disposition, so in windows mode its window
/// waits and the marker does not move. The operator's route out is the release: `release <key>
/// <reason>` runs that thread in thread mode and writes a ledger line for each of its new
/// messages, and the next windows cycle then passes the window. Its control, in the same test:
/// without those lines the second cycle leaves the marker where it was.
#[test]
fn a_refused_message_keeps_its_window_waiting_until_its_thread_is_released() -> Result<()> {
    let pending = pending_answer(&[(W1, 2)]);
    // The session read one of the two messages; `ctx_resolve` refused the other as too long.
    let result = json!({"windows": [
        {"window": W1, "dispositions": [
            {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]}
        ]}
    ]});
    let pendings = [pending.as_str()];
    let records = ["decisions/a.md"];
    let waiting = after_one_session(
        &reported(&result),
        &Around {
            pending: &pendings,
            records: &records,
            ..Around::default()
        },
    )?;
    ensure!(
        waiting.moves.is_empty() && waiting.stderr.contains(&waiting_line(W1, 1, 2)),
        "the window with a message the session could not read did not wait: {:?} {}",
        waiting.moves,
        waiting.stderr
    );

    // The operator releases the refused message's thread. The release runs in thread mode.
    let released = release_thread_of_window()?;
    ensure!(
        released
            .0
            .contains("run-cycle: released thread echo:C0EXAMPLE01 as nothing-new"),
        "the release did not name the thread it released: {}",
        released.0
    );
    let lines: Vec<Value> = released
        .1
        .lines()
        .map(|line| serde_json::from_str(line).with_context(|| format!("ledger line {line}")))
        .collect::<Result<_>>()?;
    let pointers: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.get("pointer").and_then(Value::as_str))
        .collect();
    ensure!(
        pointers == [listed_pointer(W1, 1), listed_pointer(W1, 2)],
        "the release wrote no ledger line for each of the thread's new messages: {lines:?}"
    );

    let passed = after_one_session(
        &reported(&result),
        &Around {
            pending: &pendings,
            records: &records,
            ledger: &[(W1, &released.1)],
            ..Around::default()
        },
    )?;
    ensure!(
        passed.moves == [format!("marker advance {W1} (ledger 3)")],
        "the windows cycle after the release did not pass the window: {:?} {}",
        passed.moves,
        passed.stderr
    );

    // Control: the same second cycle with no release, so the share holds only the line the first
    // cycle wrote. The marker stays before the window.
    let first_lines = waiting.ledger.get(W1).cloned().unwrap_or_default();
    let without = after_one_session(
        &reported(&result),
        &Around {
            pending: &pendings,
            records: &records,
            ledger: &[(W1, &first_lines)],
            ..Around::default()
        },
    )?;
    ensure!(
        without.moves.is_empty() && without.stderr.contains(&waiting_line(W1, 1, 2)),
        "control: with no release the second cycle passed the window: {:?} {}",
        without.moves,
        without.stderr
    );
    Ok(())
}

/// The operator's `release echo:C0EXAMPLE01 nothing-new` for the thread of [`W1`]'s two messages,
/// run as `run-cycle.sh release` runs it, in thread mode. Answers what it printed and the ledger
/// file it wrote for `W1`.
fn release_thread_of_window() -> Result<(String, String)> {
    let h = crate::thread_fixtures::Harness::new("ledger-release")?;
    let thread = json!({
        "thread_key": "echo:C0EXAMPLE01",
        "new_pointers": [listed_pointer(W1, 1), listed_pointer(W1, 2)],
        "windows": [W1], "records": [], "stored_messages": 2, "streams": ["example"]
    });
    h.put(
        "pending",
        &crate::thread_fixtures::answer(&[(W1, None)], &[thread]),
    )?;
    let out = h.run("release_thread echo:C0EXAMPLE01 nothing-new")?;
    ensure!(
        out.status.success(),
        "the release failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ledger = std::fs::read_to_string(h.root.join(format!("data/dispositions/{W1}.jsonl")))
        .context("the release wrote no ledger file")?;
    Ok((String::from_utf8(out.stdout)?, ledger))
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

/// The one `run-cycle:` line saying `window` named `pointer` twice.
fn named_twice(window: &str, pointer: &str) -> String {
    format!("run-cycle: window {window}: pointer named twice: {pointer}")
}

/// A message that carries two items is the natural place for a session to name one pointer under
/// two dispositions. The pointer keeps the first, the line says so, and the rest of the window's
/// dispositions stand, so the window is passed.
#[test]
fn a_pointer_named_twice_in_a_window_keeps_its_first_disposition() -> Result<()> {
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

    let lines = ledger_lines(&verdict, W1)?;
    ensure!(
        ledger_pointers(&verdict, W1)? == [listed_pointer(W1, 1), listed_pointer(W1, 2)]
            && lines
                .iter()
                .all(|line| line.get("record") == Some(&json!("decisions/a.md"))),
        "the window's ledger does not hold each pointer once, with its first disposition: {lines:?}"
    );
    ensure!(
        verdict.status.success() && verdict.moves == [format!("marker advance {W1} (ledger 2)")],
        "the window was not passed on its first dispositions ({}): {:?} {}",
        verdict.status,
        verdict.moves,
        verdict.stderr
    );
    ensure!(
        verdict
            .lines_saying(&named_twice(W1, &listed_pointer(W1, 2)))
            .len()
            == 1,
        "the repeated pointer was not named once: {}",
        verdict.stderr
    );
    Ok(())
}

/// Entries that name one window are that window's one list of dispositions, so a pointer named in
/// two of them keeps the disposition of the first, as one named twice in a single disposition is
/// kept once; each repetition is named.
#[test]
fn repeated_window_entries_keep_the_first_disposition_of_each_pointer() -> Result<()> {
    let pending = pending_answer(&[(W1, 1)]);
    let across = json!({"windows": [
        {"window": W1, "dispositions": [
            {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]}
        ]},
        {"window": W1, "dispositions": [
            {"reason": "nothing-new", "pointers": [listed_pointer(W1, 1)]}
        ]}
    ]});
    let within = json!({"windows": [{"window": W1, "dispositions": [
        {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1), listed_pointer(W1, 1)]}
    ]}]});
    for (label, result) in [("across entries", across), ("in one disposition", within)] {
        let verdict = after_one_session(
            &reported(&result),
            &Around {
                pending: &[&pending],
                records: &["decisions/a.md"],
                ..Around::default()
            },
        )?;

        let lines = ledger_lines(&verdict, W1)?;
        ensure!(
            lines.len() == 1
                && lines.first().and_then(|line| line.get("record"))
                    == Some(&json!("decisions/a.md")),
            "{label}: the pointer did not keep its first disposition alone: {lines:?}"
        );
        ensure!(
            verdict.status.success()
                && verdict.moves == [format!("marker advance {W1} (ledger 1)")],
            "{label}: the window was not passed ({}): {:?} {}",
            verdict.status,
            verdict.moves,
            verdict.stderr
        );
        ensure!(
            verdict
                .lines_saying(&named_twice(W1, &listed_pointer(W1, 1)))
                .len()
                == 1,
            "{label}: the repeated pointer was not named once: {}",
            verdict.stderr
        );
    }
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

/// The disposition ledger is the runner's record of what came of each message, and the marker
/// moves only past what it covers: a session that could write a line in it could pass a window
/// it never read. So a ledger directory the session's user can write starts no session, and one
/// it cannot write lets the session start. The session user's answer for the ledger is the
/// stand-in `setpriv`'s, as the kernel's is in the as-root test.
#[test]
fn a_ledger_directory_the_session_could_write_starts_no_session() -> Result<()> {
    let run = |label: &str, writable: bool| -> Result<(std::process::Output, bool)> {
        let rig = CycleRig::new(label)?;
        rig.pretend_root()?;
        write_executable(
            &rig.bin.join("setpriv"),
            &format!(
                "#!/bin/sh\nwhile [ \"${{1#--}}\" != \"$1\" ]; do shift; done\n\
                 case \"$1\" in\n\
                 /usr/bin/test) if [ \"$2\" = -w ]; then case \"$3\" in \
                 */agent-sessions/ctx-agent-test-1) exit 0 ;; */dispositions) exit {} ;; *) exit 1 ;; esac; fi ;;\n\
                 find) exit 0 ;;\n\
                 esac\nexec \"$@\"\n",
                u8::from(!writable)
            ),
        )?;
        let output = rig.run_with_stand_ins(
            "#!/bin/sh\ncase \"$*\" in\n\
             *pending*) printf '%s\\n' '{\"ok\":true,\"data\":{\"windows\":[{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}]}}' ;;\n\
             *) printf '%s\\n' '{\"ok\":true}' ;;\nesac\n",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                rig.omp_log.display()
            ),
        )?;
        let started = rig.omp_started();
        let refused = assert_refused(&rig, &output, "the disposition ledger");
        rig.remove()?;
        if writable {
            refused?;
        }
        Ok((output, started))
    };
    let (_, started) = run("ledger-writable", true)?;
    ensure!(!started, "a session started beside a ledger it could write");
    let (closed, started) = run("ledger-closed", false)?;
    ensure!(
        started,
        "a ledger the session cannot write stopped the session: {}",
        String::from_utf8_lossy(&closed.stderr)
    );
    Ok(())
}

/// A ledger line names the record a worker found a message in, a verdict no session may read, and
/// the runner, as root, is the ledger's only reader. So its directory is root's 0700, one that an
/// earlier release made 0755 too.
#[test]
fn the_ledger_directory_is_closed_to_the_session_user() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let rig = CycleRig::new("ledger-dir-closed")?;
    rig.pretend_root()?;
    let ledger = rig.data.join("dispositions");
    std::fs::create_dir_all(&ledger)?;
    std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(0o755))?;
    write_executable(
        &rig.bin.join("setpriv"),
        "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\n\
         case \"$1\" in\n\
         /usr/bin/test) if [ \"$2\" = -w ]; then case \"$3\" in \
         */agent-sessions/ctx-agent-test-1) exit 0 ;; *) exit 1 ;; esac; fi ;;\n\
         find) exit 0 ;;\n\
         esac\nexec \"$@\"\n",
    )?;
    let output = rig.run_with_stand_ins(
        "#!/bin/sh\ncase \"$*\" in\n\
         *pending*) printf '%s\\n' '{\"ok\":true,\"data\":{\"windows\":[{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}]}}' ;;\n\
         *) printf '%s\\n' '{\"ok\":true}' ;;\nesac\n",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            rig.omp_log.display()
        ),
    )?;
    let started = rig.omp_started();
    let mode = std::fs::metadata(&ledger)?.permissions().mode() & 0o777;
    rig.remove()?;
    ensure!(
        started && mode == 0o700,
        "ledger mode {mode:o}, session started {started}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn a_pending_window_without_a_pointer_array_starts_no_session() -> Result<()> {
    let window = "20261102T080000Z-0001";
    for pointers in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!({})),
        Some(serde_json::json!("pointer")),
    ] {
        let rig = CycleRig::new("pending-pointer-array")?;
        rig.pretend_root()?;
        let mut pending: serde_json::Value = serde_json::from_str(&pending_answer(&[(window, 1)]))?;
        let entry = pending
            .pointer_mut("/data/windows/0")
            .and_then(serde_json::Value::as_object_mut)
            .context("the pending fixture has no window")?;
        match pointers {
            Some(value) => {
                entry.insert("listed_pointers".to_owned(), value);
            }
            None => {
                entry.remove("listed_pointers");
            }
        }
        std::fs::write(rig.root.join("pending"), pending.to_string())?;
        let marker = rig.root.join("marker-moved");
        let output = rig.run_through_the_session(
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n*pending*) cat '{}/pending' ;;\n*marker*advance* | *marker*page*) touch '{}' ;;\n*marker*) printf '%s\\n' '{{\"data\":{{\"marker\":null}}}}' ;;\n*context*) printf '%s\\n' '{{\"data\":{{\"subjects\":[],\"items\":[]}}}}' ;;\nesac\n",
                rig.root.display(), marker.display()
            ),
            &format!("#!/bin/sh\ntouch '{}'\nprintf '%s\\n' '{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"Done.\"}}]}}}}'\n", rig.omp_log.display()),
        )?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(
            output.status.code() == Some(1) && !rig.omp_started() && !marker.exists()
                && stderr.contains(window) && stderr.contains("listed_pointers"),
            "a malformed pointer list did not stop before the session and marker ({}, started {}, moved {}): {stderr}",
            output.status, rig.omp_started(), marker.exists()
        );
        rig.remove()?;
    }
    Ok(())
}

/// The whole runner, through a stand-in session that ends on its final answer, whose last line
/// reports a disposition for messages of the one pending window. The runner writes one ledger
/// line for each, and moves the marker past the window only when every message the answer listed
/// of it has one: a session that left one out fails the cycle with one line naming the window,
/// and leaves the marker before it. A session that moved the marker itself fails the cycle too,
/// whatever it reported.
#[test]
fn a_whole_cycle_passes_only_the_windows_its_ledger_covers() -> Result<()> {
    let window = "20261102T080000Z-0001";
    let pointers: Vec<String> = (1..=3).map(|n| format!("echo:C0EXAMPLE01/{n}")).collect();
    let run = |label: &str, reported: &[String], moves_itself: bool| {
        let rig = CycleRig::new(label)?;
        rig.pretend_root()?;
        let marker = rig.root.join("marker");
        let session = rig.root.join("session-events");
        let result = serde_json::json!({"windows": [{"window": window, "dispositions": [
            {"reason": "nothing-new", "pointers": reported}
        ]}]});
        std::fs::write(
            &session,
            wrote(
                &[("ctx_record_put", true)],
                answer(&format!("Handled 1 window.\n\nwindow-result {result}")),
            ),
        )?;
        let pending = serde_json::json!({"version": 1, "command": "pending", "data": {
            "marker": null, "later_windows": 0, "windows": [{
                "window": window, "dir": format!("windows/{window}"), "new_messages": 3,
                "listed_messages": 3, "listed_pointers": pointers
            }]
        }});
        let output = rig.run_through_the_session(
            &format!(
                "#!/bin/sh\n[ \"$1\" != --json ] || shift\ncase \"$*\" in\n\
                 *pending*) printf '%s\\n' '{pending}' ;;\n\
                 'marker advance '*) printf '%s' \"$3\" > '{marker}'; printf '%s\\n' '{{\"version\":1,\"command\":\"marker advance\"}}' ;;\n\
                 *marker*) if [ -f '{marker}' ]; then printf '{{\"version\":1,\"command\":\"marker show\",\"data\":{{\"marker\":{{\"version\":1,\"window\":\"%s\"}}}}}}\\n' \"$(cat '{marker}')\"; else printf '%s\\n' '{{\"version\":1,\"command\":\"marker show\",\"data\":{{\"marker\":null}}}}'; fi ;;\n\
                 *context*) printf '%s\\n' '{{\"version\":1,\"command\":\"context\",\"data\":{{\"window\":\"{window}\",\"subjects\":[],\"items\":[]}}}}' ;;\n\
                 *) printf '%s\\n' '{{\"version\":1}}' ;;\nesac\n",
                marker = marker.display()
            ),
            &format!(
                "#!/bin/sh\n{}cat '{}'\n",
                if moves_itself {
                    format!("ctx marker advance {window} >/dev/null\n")
                } else {
                    String::new()
                },
                session.display()
            ),
        )?;
        let moved = std::fs::read_to_string(&marker).unwrap_or_default();
        let lines = share_ledger_lines(&rig, window);
        rig.remove()?;
        Ok::<_, anyhow::Error>((output, moved, lines))
    };

    let (covered, moved, lines) = run("ledger-covered", &pointers, false)?;
    ensure!(
        covered.status.success() && moved == window && lines.len() == 3,
        "the cycle whose session gave each message a disposition did not pass the window with \
         three ledger lines ({}, marker {moved:?}, {lines:?}): {}",
        covered.status,
        String::from_utf8_lossy(&covered.stderr)
    );

    let (short, moved, lines) = run("ledger-short", pointers.get(..2).unwrap_or_default(), false)?;
    let stderr = String::from_utf8_lossy(&short.stderr);
    let waiting = format!(
        "run-cycle: window {window}: 1 of its 3 listed messages have no disposition; the marker waits before it"
    );
    ensure!(
        !short.status.success()
            && moved.is_empty()
            && lines.len() == 2
            && stderr.lines().filter(|line| *line == waiting).count() == 1,
        "the cycle whose session left a message out passed the window, or did not say so once \
         ({}, marker {moved:?}, {lines:?}): {stderr}",
        short.status
    );

    let (moved_itself, _, lines) = run("ledger-session-moved", &pointers, true)?;
    let stderr = String::from_utf8_lossy(&moved_itself.stderr);
    ensure!(
        !moved_itself.status.success()
            && lines.is_empty()
            && stderr.contains("the session moved the marker, which only the runner moves"),
        "a session that moved the marker itself did not fail the cycle ({}, {lines:?}): {stderr}",
        moved_itself.status
    );
    Ok(())
}

/// What the runner keeps of a window-result line it writes to the ledger, and what it then reads
/// back from the ledger as a complete disposition, rest on one definition of a record path, of
/// the reasons and of a window id, in `contract.jq`. So every disposition the runner keeps, at the
/// edges of each shape and with each reason the contract defines, counts as complete: no line is
/// ignored as incomplete, and every window is passed.
#[test]
fn every_disposition_the_runner_keeps_counts_as_complete_in_the_ledger() -> Result<()> {
    let reasons: Vec<String> = serde_json::from_str(&contract_value("worker_reasons")?)?;
    let longest_window = format!("20261101T020000Z-{}", "9".repeat(64 - 17));
    let records = [
        "a.md".to_owned(),
        format!("_{}.md", "x".repeat(250)),
        "decisions/sub-dir/a_b.c.md".to_owned(),
    ];
    let pending = pending_answer(&[(W1, records.len()), (&longest_window, reasons.len())]);
    let by_record = records.iter().enumerate().map(
        |(index, record)| json!({"record": record, "pointers": [listed_pointer(W1, index + 1)]}),
    );
    let by_reason = reasons.iter().enumerate().map(|(index, reason)| {
        json!({"reason": reason, "pointers": [listed_pointer(&longest_window, index + 1)]})
    });
    let result = json!({"windows": [
        {"window": W1, "dispositions": by_record.collect::<Vec<_>>()},
        {"window": longest_window, "dispositions": by_reason.collect::<Vec<_>>()}
    ]});
    let known: Vec<&str> = records.iter().map(String::as_str).collect();
    let verdict = after_one_session(
        &reported(&result),
        &Around {
            pending: &[&pending],
            records: &known,
            ..Around::default()
        },
    )?;

    let written =
        ledger_pointers(&verdict, W1)?.len() + ledger_pointers(&verdict, &longest_window)?.len();
    ensure!(
        written == records.len() + reasons.len(),
        "the runner did not keep every disposition: {:?}",
        verdict.ledger
    );
    ensure!(
        !verdict.stderr.contains("ignoring incomplete disposition"),
        "a disposition the runner kept was read back as incomplete: {}",
        verdict.stderr
    );
    ensure!(
        verdict.status.success()
            && verdict.moves
                == [format!(
                    "marker advance {longest_window} (ledger {written})"
                )],
        "the runner did not pass every window on the lines it wrote ({}): {:?} {}",
        verdict.status,
        verdict.moves,
        verdict.stderr
    );
    Ok(())
}

/// A pointer keeps the first disposition the runner can keep, so records are checked before a
/// repeated pointer is dropped: a first naming that cites a record the server does not hold
/// leaves the pointer to the valid naming after it, and is not a repetition. Control: with both
/// namings valid, the first holds and the second is named as a repetition.
#[test]
fn a_valid_later_naming_survives_a_first_naming_of_a_missing_record() -> Result<()> {
    let pending = pending_answer(&[(W1, 2)]);
    for (first, repeated) in [("decisions/a.md", 1), ("decisions/missing.md", 0)] {
        let result = json!({"windows": [{"window": W1, "dispositions": [
            {"record": first, "pointers": [listed_pointer(W1, 1)]},
            {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1), listed_pointer(W1, 2)]}
        ]}]});
        let verdict = after_one_session(
            &reported(&result),
            &Around {
                pending: &[&pending],
                records: &["decisions/a.md"],
                ..Around::default()
            },
        )?;

        let lines = ledger_lines(&verdict, W1)?;
        ensure!(
            ledger_pointers(&verdict, W1)? == [listed_pointer(W1, 1), listed_pointer(W1, 2)]
                && lines
                    .iter()
                    .all(|line| line.get("record") == Some(&json!("decisions/a.md"))),
            "first {first}: the ledger does not hold each pointer once, with a record the server \
             holds: {lines:?}"
        );
        ensure!(
            verdict.status.success()
                && verdict.moves == [format!("marker advance {W1} (ledger 2)")],
            "first {first}: the window was not passed ({}): {:?} {}",
            verdict.status,
            verdict.moves,
            verdict.stderr
        );
        ensure!(
            verdict
                .lines_saying(&named_twice(W1, &listed_pointer(W1, 1)))
                .len()
                == repeated,
            "first {first}: the repeated pointer was not named {repeated} time(s): {}",
            verdict.stderr
        );
    }
    Ok(())
}
