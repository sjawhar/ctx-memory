//! A window that holds a message twice, through the whole runner with the real `ctx`, in both of
//! its modes: two copies of the newest message the eligibility rule keeps, which a fetch before
//! 0.4.4 wrote and listed twice in the window's delta, and two versions of a bot's comment whose
//! newer one names the person. The runner asks a disposition for each kept message once, writes
//! one ledger line for each, and moves the marker past the window.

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
