//! A message worked more than once, through the whole runner with the real `ctx`. A window that
//! holds a message twice, in both of its modes: two copies of the newest message the eligibility
//! rule keeps, which a fetch before 0.4.4 wrote and listed twice in the window's delta, and two
//! versions of a bot's comment whose newer one names the person. The runner asks a disposition for
//! each kept message once, writes one ledger line for each, and moves the marker past the window.
//! And a window a session its time limit stopped had begun: the next cycle is told which of its
//! messages already have a disposition, and no message is handed out again once it has one.

use std::process::Command;

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::filesystem::{ruled_tree, share_ledger_lines, CycleRig, RULED_WINDOW};

/// The person's first comment, the bot's comment and the person's second comment, the newest
/// message of [`RULED_WINDOW`], in the window's order.
const KEPT: [&str; 3] = [
    "github:example-org/tasks#7/comment/11",
    "github:example-org/tasks#7/comment/12",
    "github:example-org/tasks#7/comment/15",
];

/// The text of the bot comment's newer version, which names the person.
const NAMES_THE_PERSON: &str = "@example-person please take a look";

/// Reads a JSON Lines file, one value a line.
fn lines_of(path: &std::path::Path) -> Result<Vec<Value>> {
    std::fs::read_to_string(path)?
        .lines()
        .map(|line| serde_json::from_str(line).context("a JSON line"))
        .collect()
}

/// The place in `list` of the first entry whose `field` is `pointer`.
fn place_of(list: &[Value], field: &str, pointer: &str) -> Result<usize> {
    list.iter()
        .position(|entry| entry.pointer(field) == Some(&json!(pointer)))
        .with_context(|| format!("no entry for {pointer}"))
}

/// Rewrites [`RULED_WINDOW`] as a fetch before 0.4.4 could have: the bot's comment (`KEPT[1]`)
/// again right after itself, edited to name the person, and the person's second comment
/// (`KEPT[2]`) twice, each listed twice in the delta. No command has built the tree's store yet,
/// so the runner's `ctx` builds it from the window as it is now.
fn hold_twice(rig: &CycleRig) -> Result<()> {
    let [_, bot, newest] = KEPT;
    let dir = rig.data.join("windows").join(RULED_WINDOW);
    let mut records = lines_of(&dir.join("records.jsonl"))?;
    let at = place_of(&records, "/record/pointer", bot)?;
    let mut edited = records.get(at).cloned().context("the bot's record")?;
    *edited
        .pointer_mut("/record/text")
        .context("the record's text")? = json!(NAMES_THE_PERSON);
    records.insert(at + 1, edited);
    let at = place_of(&records, "/record/pointer", newest)?;
    let copy = records.get(at).cloned().context("the newest record")?;
    records.push(copy);
    let text = records.iter().map(Value::to_string).collect::<Vec<_>>();
    std::fs::write(dir.join("records.jsonl"), text.join("\n") + "\n")?;

    let path = dir.join("delta.json");
    let mut delta: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let messages = delta
        .get_mut("new_messages")
        .and_then(Value::as_array_mut)
        .context("the delta's messages")?;
    let at = place_of(messages, "/pointer", bot)?;
    let mut edited = messages.get(at).cloned().context("the bot's entry")?;
    *edited.get_mut("excerpt").context("the excerpt")? = json!(NAMES_THE_PERSON);
    messages.insert(at + 1, edited);
    let at = place_of(messages, "/pointer", newest)?;
    let copy = messages.get(at).cloned().context("the newest entry")?;
    messages.insert(at + 1, copy);
    std::fs::write(&path, delta.to_string())?;
    Ok(())
}

/// A stand-in session of the windows mode: it reads `ctx pending` and gives each listed message
/// of each window the reason `nothing-new`.
const WINDOWS_SESSION: &str = r#"#!/bin/sh
answer="$(ctx pending --json)"
result="$(printf '%s' "$answer" | jq -c '{windows: [.data.windows[] | {window, dispositions: [{reason: "nothing-new", pointers: .listed_pointers}]}]}')"
text="$(printf 'Handled the windows.\n\nwindow-result %s' "$result")"
jq -nc --arg text "$text" '{type: "message_end", message: {role: "assistant", stopReason: "stop", content: [{type: "text", text: $text}]}}'
"#;

/// A stand-in worker of the thread mode: it gives each new pointer of each thread it is
/// assigned the reason `nothing-new`.
const THREAD_SESSION: &str = r#"#!/bin/sh
dir=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --session-dir ]; then dir="$2"; shift; fi
    shift
done
[ -n "$dir" ] || dir="$CTX_DATA_DIR/agent-sessions/$CTX_SESSION"
result=$(jq -c '{done:[.threads[]|{thread:.thread_key,dispositions:[{reason:"nothing-new",pointers:.new_pointers}]}],notes:[]}' "$dir.threads.json")
jq -nc --arg text "thread-result $result" '{type:"message_end",message:{role:"assistant",stopReason:"stop",content:[{type:"text",text:$text}],usage:{cost:{total:0.1}}}}'
"#;

#[test]
fn the_whole_runner_asks_once_for_a_message_the_window_holds_twice() -> Result<()> {
    for (mode, session) in [("windows", WINDOWS_SESSION), ("threads", THREAD_SESSION)] {
        let rig = CycleRig::new(&format!("repeats-{mode}"))?;
        rig.pretend_root()?;
        ruled_tree(&rig)?;
        hold_twice(&rig)?;
        let output = rig.run_through_the_session_with(
            &std::fs::read_to_string(rig.root.join("real-ctx"))?,
            session,
            &[("CTX_INGEST_MODE", mode)],
        )?;
        let mut disposed = share_ledger_lines(&rig, RULED_WINDOW)
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|line| {
                line.get("pointer")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>();
        disposed.sort();
        let shown = Command::new("sh")
            .arg(rig.root.join("real-ctx"))
            .args(["--json", "marker", "show"])
            .env("CTX_DATA_DIR", &rig.data)
            .output()?;
        let shown: Value = serde_json::from_slice(&shown.stdout)?;
        rig.remove()?;
        ensure!(
            output.status.success()
                && disposed == KEPT
                && shown.pointer("/data/marker/window") == Some(&json!(RULED_WINDOW)),
            "{mode}: the runner did not give each kept message one ledger line and pass the \
             window ({}, ledger {disposed:?}, marker {shown}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// A stand-in session of the windows mode that its time limit stops: it reads `ctx pending`,
/// gives each listed message of the first window but the last the reason `nothing-new` in a line
/// of its own, and is still asking for a tool when the limit passes, so it gives no final answer.
const STOPPED_SESSION: &str = r#"#!/bin/sh
answer="$(ctx pending --json)"
result="$(printf '%s' "$answer" | jq -c '{windows: [.data.windows[0] | {window, dispositions: [{reason: "nothing-new", pointers: .listed_pointers[:-1]}]}]}')"
text="$(printf 'That window is nearly done.\n\nwindow-result %s' "$result")"
jq -nc --arg text "$text" '{type: "message_end", message: {role: "assistant", stopReason: "toolUse", content: [{type: "text", text: $text}, {type: "toolCall", id: "toolu_1", name: "ctx_pending", arguments: {}}]}}'
jq -nc '{type: "message_end", message: {role: "assistant", stopReason: "toolUse", content: [{type: "toolCall", id: "toolu_2", name: "ctx_pending", arguments: {}}]}}'
"#;

/// A stand-in session of the windows mode that does what its prompt says of the messages that
/// already have a disposition: it keeps its prompt, omp's last argument, at `prompt`, and gives
/// each listed message its prompt does not name, quoted, the reason `nothing-new`.
fn following_session(prompt: &std::path::Path) -> String {
    format!(
        r#"#!/bin/sh
for prompt; do :; done
printf '%s' "$prompt" > '{prompt}'
answer="$(ctx pending --json)"
result="$(printf '%s' "$answer" | jq -c --arg prompt "$prompt" '{{windows: [.data.windows[] | {{window, dispositions: [{{reason: "nothing-new", pointers: [.listed_pointers[] | select(. as $p | $prompt | contains("\"" + $p + "\"") | not)]}}]}}]}}')"
text="$(printf 'Handled the windows.\n\nwindow-result %s' "$result")"
jq -nc --arg text "$text" '{{type: "message_end", message: {{role: "assistant", stopReason: "stop", content: [{{type: "text", text: $text}}]}}}}'
"#,
        prompt = prompt.display()
    )
}

/// The whole runner across a time limit. A session the limit stops after it gave all but the
/// last of the window's kept messages a disposition, in a line of its own, keeps those, and the
/// window waits. The next cycle's prompt names those messages, its session gives only the last
/// one a disposition, and the runner passes the window. The cycle after that is handed nothing,
/// so no message is worked again.
#[test]
fn the_whole_runner_keeps_what_a_stopped_session_finished_and_hands_on_only_the_rest() -> Result<()>
{
    let rig = CycleRig::new("repeats-time-limit")?;
    rig.pretend_root()?;
    let kept = ruled_tree(&rig)?;
    let ctx = std::fs::read_to_string(rig.root.join("real-ctx"))?;
    let prompt_file = rig.root.join("prompt");
    let stopped = rig.run_through_the_session(&ctx, STOPPED_SESSION)?;
    let after_stop = share_ledger_lines(&rig, RULED_WINDOW);
    let next = rig.run_through_the_session(&ctx, &following_session(&prompt_file))?;
    let prompt = std::fs::read_to_string(&prompt_file).unwrap_or_default();
    let after_next = share_ledger_lines(&rig, RULED_WINDOW);
    let shown = Command::new("sh")
        .arg(rig.root.join("real-ctx"))
        .args(["--json", "marker", "show"])
        .env("CTX_DATA_DIR", &rig.data)
        .output()?;
    let idle = rig.run_through_the_session(&ctx, STOPPED_SESSION)?;
    rig.remove()?;

    let (last, first) = kept
        .split_last()
        .context("the ruled window keeps no message")?;
    ensure!(
        !first.is_empty(),
        "the ruled window keeps one message alone"
    );
    let pointers = |lines: &[String]| -> Vec<String> {
        lines
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|line| {
                line.get("pointer")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
    };
    let stopped_out = String::from_utf8_lossy(&stopped.stdout);
    ensure!(
        !stopped.status.success()
            && pointers(&after_stop) == first
            && stopped_out.contains(&format!(
                "run-cycle: kept {} disposition(s) in 1 window(s) from a session the time limit stopped",
                first.len()
            )),
        "the session its time limit stopped did not keep the messages it gave a disposition \
         ({}, ledger {after_stop:?}): {stopped_out}{}",
        stopped.status,
        String::from_utf8_lossy(&stopped.stderr)
    );
    let quoted = |pointer: &str| format!("\"{pointer}\"");
    ensure!(
        first
            .iter()
            .all(|pointer| prompt.contains(&quoted(pointer)))
            && !prompt.contains(&quoted(last)),
        "the next prompt does not name exactly the messages that already have a line: {prompt}"
    );
    let mut disposed = pointers(&after_next);
    disposed.sort();
    let mut expected = kept.clone();
    expected.sort();
    let shown: Value = serde_json::from_slice(&shown.stdout)?;
    ensure!(
        next.status.success()
            && disposed == expected
            && shown.pointer("/data/marker/window") == Some(&json!(RULED_WINDOW)),
        "the next cycle did not give the last message its line alone and pass the window ({}, \
         ledger {disposed:?}, marker {shown}): {}",
        next.status,
        String::from_utf8_lossy(&next.stderr)
    );
    ensure!(
        idle.status.success()
            && String::from_utf8_lossy(&idle.stdout)
                .contains("run-cycle: no pending windows; nothing to ingest"),
        "the cycle after the window passed was handed something again ({}): {}",
        idle.status,
        String::from_utf8_lossy(&idle.stderr)
    );
    Ok(())
}
