//! The ledger lines and thread state of a windows-mode release, run through `ledger.sh` and
//! `threads.sh` directly: which lines count as complete, which pointers a threads-mode write
//! leaves alone, how a release splits a thread's lines by window, and the state file's mode.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use super::{W1, W2};
use crate::outcome::{listed_pointer, pending_answer};

/// The runner as `run-cycle.sh` sets it up for a release: its settings, its library, and
/// stand-ins for the steps only a deployment can take.
const THREAD_RUNNER: &str = include_str!("../../fixtures/thread-runner.sh");

/// The run name the runner's setup ([`THREAD_RUNNER`]) gives the release and the writes here,
/// which their ledger lines carry.
const RUN_NAME: &str = "runner-test";

/// A scratch root with `data/dispositions`, the ledger, and `data/agent-sessions`, where the
/// thread state is kept.
struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new(label: &str) -> Result<Self> {
        let root = crate::fixtures::scratch(label)?;
        std::fs::create_dir_all(root.join("data/agent-sessions"))?;
        std::fs::create_dir_all(root.join("data/dispositions"))?;
        Ok(Self { root })
    }

    /// `window`'s ledger file.
    fn ledger(&self, window: &str) -> PathBuf {
        self.root.join(format!("data/dispositions/{window}.jsonl"))
    }

    /// Runs `body` in `sh` after the runner's setup ([`THREAD_RUNNER`]), as root runs it: the
    /// session's user can write neither the ledger nor the thread state, `chown` changes nothing,
    /// the share is `data` in the root, and `ctx pending --threads --json` answers the file
    /// `pending` in the root.
    fn run(&self, body: &str) -> Result<Output> {
        Ok(Command::new("sh")
            .arg("-c")
            .arg(format!(
                "{THREAD_RUNNER}\njob_ctx() {{\n    [ \"$*\" = \"pending --threads --json\" ] || return 1\n    cat \"$TEST_ROOT/pending\"\n}}\n{body}\n"
            ))
            .env("RUNNER_LIB", crate::fixtures::runner_lib())
            .env("CTX_DATA_DIR", self.root.join("data"))
            .env("TEST_ROOT", &self.root)
            .output()?)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = crate::fixtures::remove_scratch(&self.root);
    }
}

/// A complete ledger line of an earlier session for `pointer` of `W1`, with `fields` in place of
/// its own (a null field left out).
fn earlier_line(pointer: &str, fields: &Value) -> Value {
    let mut line = json!({
        "pointer": pointer, "window": W1, "at": "2026-11-01T01:30:00Z",
        "disposition": "none", "reason": "nothing-new", "mode": "threads",
        "session": "ctx-agent-earlier"
    });
    if let (Some(line), Some(fields)) = (line.as_object_mut(), fields.as_object()) {
        for (key, value) in fields {
            if value.is_null() {
                line.remove(key);
            } else {
                line.insert(key.clone(), value.clone());
            }
        }
    }
    line
}

/// Writes `lines` as `window`'s ledger file, one JSON line each, and answers the text written.
fn write_ledger(rig: &Rig, window: &str, lines: &[Value]) -> Result<String> {
    let text: String = lines.iter().map(|line| line.to_string() + "\n").collect();
    std::fs::write(rig.ledger(window), &text)?;
    Ok(text)
}

/// The lines of the ledger file at `path`, each parsed.
fn parsed_lines(path: &Path) -> Result<Vec<Value>> {
    std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .lines()
        .map(|line| serde_json::from_str(line).context("a ledger line is not JSON"))
        .collect()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A line of the earlier thread mode's declined handoff counts as a complete disposition when its
/// reason is `handoff-declined:` and one or more of the decline reasons: `undisposed` counts its
/// pointer as disposed. One that names a reason outside the list, alone or after a listed one, does
/// not cover its pointer, and each such line is named as incomplete.
#[test]
fn a_declined_handoff_line_still_counts_as_a_complete_disposition() -> Result<()> {
    let rig = Rig::new("ledger-handoff-declined")?;
    let [first, second, third] = [1, 2, 3].map(|n| listed_pointer(W1, n));
    write_ledger(
        &rig,
        W1,
        &[
            earlier_line(
                &first,
                &json!({"reason": "handoff-declined:conflict,unsupported"}),
            ),
            earlier_line(&second, &json!({"reason": "handoff-declined:bogus"})),
            earlier_line(
                &third,
                &json!({"reason": "handoff-declined:conflict,bogus"}),
            ),
        ],
    )?;
    let out = rig.run(&format!(
        "prepare_disposition_ledger\nundisposed '{W1}' '{}' pointers",
        json!([first, second, third])
    ))?;
    ensure!(out.status.success(), "undisposed failed: {}", stderr(&out));
    let undisposed: Value = serde_json::from_slice(&out.stdout)?;
    ensure!(
        undisposed == json!([second, third]),
        "undisposed did not count exactly the listed decline reasons as complete: {undisposed} {}",
        stderr(&out)
    );
    let said = stderr(&out);
    let incomplete = |line: usize| {
        said.contains(&format!(
            "run-cycle: window {W1}: ignoring incomplete disposition at line {line}"
        ))
    };
    ensure!(
        !incomplete(1) && incomplete(2) && incomplete(3),
        "undisposed did not name exactly the lines with an unlisted reason as incomplete: {said}"
    );
    Ok(())
}

/// A threads-mode write, as a release makes, keeps the first complete line of each pointer: a
/// pointer that already has one gets no second line, and the lines already there stay as they
/// were; a pointer whose only line is incomplete gets one, as does a pointer with none.
#[test]
fn a_threads_mode_write_adds_no_second_line_for_a_pointer_that_has_one() -> Result<()> {
    let rig = Rig::new("ledger-threads-once")?;
    let [first, second, third] = [1, 2, 3].map(|n| listed_pointer(W1, n));
    let before = write_ledger(
        &rig,
        W1,
        &[
            earlier_line(
                &first,
                &json!({"disposition": "record", "reason": null, "record": "decisions/earlier.md"}),
            ),
            earlier_line(&second, &json!({"session": null})),
        ],
    )?;
    let result = json!({"windows": [{"window": W1, "dispositions": [
        {"reason": "released:nothing-new", "pointers": [first, second, third]}
    ]}]});
    let out = rig.run(&format!(
        "prepare_disposition_ledger\nwrite_dispositions threads \"$run_name\" '{result}'"
    ))?;
    ensure!(
        out.status.success(),
        "write_dispositions failed: {}",
        stderr(&out)
    );
    let after = std::fs::read_to_string(rig.ledger(W1))?;
    ensure!(
        after.starts_with(&before),
        "the write changed the lines already in the ledger:\n{after}"
    );
    let added: Vec<Value> = parsed_lines(&rig.ledger(W1))?
        .split_off(2)
        .into_iter()
        .map(|line| {
            json!([
                line.get("pointer"),
                line.get("reason"),
                line.get("mode"),
                line.get("session")
            ])
        })
        .collect();
    let expected: Vec<Value> = [second, third]
        .iter()
        .map(|pointer| json!([pointer, "released:nothing-new", "threads", RUN_NAME]))
        .collect();
    ensure!(
        added == expected,
        "the write did not add one line for exactly the pointers with no complete line: \
         {added:?}\n{after}"
    );
    Ok(())
}

/// A windows-mode release of a thread with new messages in two windows writes each message's
/// line, with the release's reason, to its own window's file, and leaves the line another
/// thread's message of the first window already has as it was; both windows can then pass.
#[test]
fn a_windows_mode_release_writes_each_pointers_line_in_its_own_window() -> Result<()> {
    let rig = Rig::new("ledger-release-two-windows")?;
    let mut pending: Value = serde_json::from_str(&pending_answer(&[(W1, 2), (W2, 1)]))?;
    let (first, second) = (listed_pointer(W1, 1), listed_pointer(W2, 1));
    pending
        .pointer_mut("/data")
        .and_then(Value::as_object_mut)
        .context("the pending answer has data")?
        .insert(
            "threads".to_owned(),
            json!([{
                "thread_key": "echo:C0EXAMPLE01", "new_pointers": [first, second],
                "windows": [W1, W2], "records": [], "stored_messages": 2, "streams": ["example"]
            }]),
        );
    std::fs::write(rig.root.join("pending"), pending.to_string())?;
    let other = listed_pointer(W1, 2);
    let before = write_ledger(&rig, W1, &[earlier_line(&other, &json!({}))])?;
    let out = rig.run(
        "CTX_INGEST_MODE=windows\nrelease_thread echo:C0EXAMPLE01 nothing-new >&2\n\
         passable_windows \"$pending\"",
    )?;
    ensure!(out.status.success(), "the release failed: {}", stderr(&out));
    let after = std::fs::read_to_string(rig.ledger(W1))?;
    ensure!(
        after.starts_with(&before),
        "the release changed the line already in the ledger:\n{after}"
    );
    for (window, held, pointer) in [(W1, 1, &first), (W2, 0, &second)] {
        let written: Vec<Value> = parsed_lines(&rig.ledger(window))?
            .split_off(held)
            .into_iter()
            .map(|line| {
                json!([
                    line.get("pointer"),
                    line.get("window"),
                    line.get("reason"),
                    line.get("mode"),
                    line.get("session")
                ])
            })
            .collect();
        ensure!(
            written
                == [json!([
                    pointer,
                    window,
                    "released:nothing-new",
                    "threads",
                    RUN_NAME
                ])],
            "window {window} holds other lines from the release than its own message's: \
             {written:?}"
        );
    }
    let passable: Value = serde_json::from_slice(&out.stdout)?;
    ensure!(
        passable == json!([W1, W2]),
        "the windows the release covered cannot pass: {passable}"
    );
    Ok(())
}

/// The thread state names each released thread's messages and outcome, which only root reads, so
/// a save leaves it root's 0600, whatever mode the file it replaces had, and holds the state as
/// it was given.
#[test]
fn a_saved_thread_state_is_closed_to_all_but_its_owner() -> Result<()> {
    let rig = Rig::new("thread-state-mode")?;
    let file = rig.root.join("data/agent-sessions/thread-state.json");
    std::fs::write(&file, "{}\n")?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))?;
    let state = json!({"version": 1, "handled": {"echo:C0EXAMPLE01": {"outcome": "released:nothing-new"}},
        "failed": {}, "notes": [], "reviews": [], "review_waiting": []});
    let out = rig.run(&format!(
        "umask 022\nthread_state_file=\"$CTX_DATA_DIR/agent-sessions/thread-state.json\"\n\
         thread_state='{state}'\nsave_thread_state"
    ))?;
    ensure!(out.status.success(), "the save failed: {}", stderr(&out));
    let mode = std::fs::metadata(&file)?.permissions().mode() & 0o777;
    ensure!(mode == 0o600, "the saved thread state's mode is {mode:o}");
    let saved: Value = serde_json::from_slice(&std::fs::read(&file)?)?;
    ensure!(saved == state, "the save wrote {saved}, not the state");
    Ok(())
}
