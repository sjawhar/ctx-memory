//! The ledger when a read is refused or returned in parts: a session that could not read the rules
//! page ends without its result line; a message whose answer is over the read limit comes back in
//! parts, and gets its disposition once the session has read every part; a message whose parts a
//! session could not all read keeps its window waiting until the operator releases its thread
//! (`skill://ctx-memory-ingest/references/long-reads.md`).

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use super::{after_one_session, reported, waiting_line, W1};
use crate::fixtures::resolve_parts;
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

/// The events of a session that read the message `pointer` names in parts, as `ctx_resolve`
/// returns an answer over its read limit (`runner/ctx-record.ts`): ctx's answer cut into 2 parts,
/// of which it read the first `read`, each a model turn that asks for it, omp's tool events and
/// the result, then ended on a final answer whose last line is `window-result <result>`.
fn read_in_parts(pointer: &str, read: usize, result: &Value) -> String {
    let answer_text = json!({"version": 1, "command": "resolve", "data": {"results": [{
        "input": pointer, "pointer": pointer, "text": "FIXTURE a long document",
        "records": [{"pointer": pointer, "ts": "2026-11-01T00:30:00.000000000Z"}], "error": null
    }]}})
    .to_string();
    let mut messages = vec![prompt()];
    for (index, call) in resolve_parts(pointer, &answer_text, 2)
        .into_iter()
        .take(read)
        .enumerate()
    {
        let id = format!("toolu_{index}");
        let content = json!([{"type": "text", "text": call.text}]);
        messages.extend([
            json!({
                "role": "assistant", "stopReason": "toolUse",
                "content": [{"type": "toolCall", "id": id, "name": "ctx_resolve",
                    "arguments": call.args}]
            }),
            json!({"type": "tool_execution_start", "toolCallId": id, "toolName": "ctx_resolve",
                "args": call.args}),
            json!({"type": "tool_execution_end", "toolCallId": id, "toolName": "ctx_resolve",
                "result": {"content": content, "details": call.details}, "isError": false}),
            json!({"role": "toolResult", "toolCallId": id, "toolName": "ctx_resolve",
                "content": content, "isError": false}),
        ]);
    }
    messages.push(answer(&format!(
        "Handled the windows.\n\nwindow-result {result}"
    )));
    events(&messages)
}

/// A message whose answer is over the read limit comes back in parts, and the session gives it
/// its disposition once it has read every part, so the window passes like any other. Its control,
/// in the same test: the same session, ending with a result line that gives that message no
/// disposition, leaves the window waiting, so the check above can see a message left out.
///
/// This pins only the runner's behaviour: the runner reads the session's result line, not its
/// reads, so this passes with the read tool's old refusal too. That the tool returns the parts is
/// `live_session::long_message`'s test. No test in this repository checks that a session follows
/// the skill, which only a real model can show.
#[test]
fn a_message_read_in_parts_gets_its_disposition_and_passes_its_window() -> Result<()> {
    let pending = pending_answer(&[(W1, 2)]);
    let pendings = [pending.as_str()];
    let records = ["decisions/a.md"];
    let around = Around {
        pending: &pendings,
        records: &records,
        ..Around::default()
    };
    let long = listed_pointer(W1, 2);
    let both = json!({"windows": [{"window": W1, "dispositions": [
        {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]},
        {"reason": "not-a-record", "pointers": [&long]}
    ]}]});
    let passed = after_one_session(&read_in_parts(&long, 2, &both), &around)?;
    ensure!(
        passed.status.success() && passed.moves == [format!("marker advance {W1} (ledger 2)")],
        "the window whose message the session read in parts was not passed: {:?} {}",
        passed.moves,
        passed.stderr
    );

    let one = json!({"windows": [{"window": W1, "dispositions": [
        {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]}
    ]}]});
    let left_out = after_one_session(&read_in_parts(&long, 2, &one), &around)?;
    ensure!(
        left_out.moves.is_empty() && left_out.stderr.contains(&waiting_line(W1, 1, 2)),
        "control: a window with a message given no disposition was passed: {:?} {}",
        left_out.moves,
        left_out.stderr
    );
    Ok(())
}

/// A message whose parts a session could not all read gets no disposition, so in windows mode
/// its window waits and the marker does not move. The operator's route out is the release:
/// `release <key> <reason>` in windows mode writes a ledger line for each of the thread's new
/// messages, and the next windows cycle then passes the window. Its control, in the same
/// test: without those lines the second cycle leaves the marker where it was. Like the test above,
/// this pins only the runner's behaviour.
#[test]
fn a_message_not_read_in_every_part_keeps_its_window_waiting_until_its_thread_is_released(
) -> Result<()> {
    let pending = pending_answer(&[(W1, 2)]);
    // The session read one of the two messages, and only the first of the other's two parts.
    let result = json!({"windows": [
        {"window": W1, "dispositions": [
            {"record": "decisions/a.md", "pointers": [listed_pointer(W1, 1)]}
        ]}
    ]});
    let session = read_in_parts(&listed_pointer(W1, 2), 1, &result);
    let pendings = [pending.as_str()];
    let records = ["decisions/a.md"];
    let waiting = after_one_session(
        &session,
        &Around {
            pending: &pendings,
            records: &records,
            ..Around::default()
        },
    )?;
    ensure!(
        waiting.moves.is_empty() && waiting.stderr.contains(&waiting_line(W1, 1, 2)),
        "the window with a message the session could not read whole did not wait: {:?} {}",
        waiting.moves,
        waiting.stderr
    );
    // The operator releases the thread of the message not read whole in windows mode.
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

/// Runs the runner's windows-mode release over W1's two messages and reads its disposition ledger.
fn release_thread_of_window() -> Result<(String, String)> {
    let root = crate::fixtures::scratch("ledger-release")?;
    let data = root.join("data");
    std::fs::create_dir_all(data.join("agent-sessions"))?;
    std::fs::create_dir_all(data.join("dispositions"))?;
    let mut pending: Value = serde_json::from_str(&pending_answer(&[(W1, 2)]))?;
    pending
        .pointer_mut("/data")
        .and_then(Value::as_object_mut)
        .context("the pending answer has data")?
        .insert(
            "threads".to_owned(),
            json!([{
                "thread_key": "echo:C0EXAMPLE01",
                "new_pointers": [listed_pointer(W1, 1), listed_pointer(W1, 2)],
                "windows": [W1], "records": [], "stored_messages": 2, "streams": ["example"]
            }]),
        );
    std::fs::write(root.join("pending"), pending.to_string())?;
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(
            r#"
set -eu
runner_lib="$RUNNER_LIB"
ledger_dir="$CTX_DATA_DIR/dispositions"
run_name=ledger-release
AGENT_USER=ctx-agent
CTX_INGEST_MODE=windows
. "$runner_lib/ledger.sh"
. "$runner_lib/threads.sh"
as_agent_user() { return 1; }
chown() { :; }
refuse() { printf '%s\n' "$*" >&2; exit 1; }
validate_pending() { :; }
report_backlog() { :; }
job_ctx() {
    [ "$*" = "pending --threads --json" ] || return 1
    cat "$TEST_ROOT/pending"
}
release_thread echo:C0EXAMPLE01 nothing-new
"#,
        )
        .env("RUNNER_LIB", crate::fixtures::runner_lib())
        .env("CTX_DATA_DIR", &data)
        .env("TEST_ROOT", &root)
        .output()?;
    ensure!(
        out.status.success(),
        "the release failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ledger = std::fs::read_to_string(data.join(format!("dispositions/{W1}.jsonl")))
        .context("the release wrote no ledger file")?;
    Ok((String::from_utf8(out.stdout)?, ledger))
}
