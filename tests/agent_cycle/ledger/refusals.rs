//! The ledger when a read is refused: a session that could not read the rules page ends without
//! its result line, and a message no session can read keeps its window waiting until the operator
//! releases its thread (`skill://ctx-memory-ingest/references/long-reads.md`).

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use super::{after_one_session, reported, waiting_line, W1};
use crate::outcome::{answer, events, listed_pointer, pending_answer, prompt, Around};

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
