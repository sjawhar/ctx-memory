//! A window id names a ledger file, so only an id of the contract's shape (`window_id`) may.

use std::path::Path;
use std::process::Command;

use anyhow::{ensure, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, runner_lib, scratch};

/// Runs `body` with the runner's ledger and session libraries sourced, its ledger directory
/// under `root`, and answers its standard output as JSON.
fn json_of(root: &Path, body: &str) -> Result<Value> {
    let output = Command::new("sh")
        .arg("-eu")
        .arg("-c")
        .arg(format!(
            r#"runner_lib="$RUNNER_LIB"
ledger_dir="$TEST_ROOT/data/dispositions"
. "$RUNNER_LIB/sessions.sh"
. "$RUNNER_LIB/ledger.sh"
{body}"#
        ))
        .env("RUNNER_LIB", runner_lib())
        .env("TEST_ROOT", root)
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// `undisposed` opens `<window>.jsonl` only for a window id of the contract's shape
/// (`window_id`), so a window named `../outside` cannot be covered by a file beside the ledger
/// directory that holds a complete line for it. Control: a window id of the shape, whose file
/// holds such a line, is covered.
#[test]
fn a_window_id_of_another_shape_reads_no_ledger_file() -> Result<()> {
    let root = scratch("window-id-ledger")?;
    std::fs::create_dir_all(root.join("data/dispositions"))?;
    for (window, path) in [
        ("../outside", "data/outside.jsonl"),
        ("w1", "data/dispositions/w1.jsonl"),
    ] {
        let line = json!({"pointer":"p","window":window,"at":"2026-12-01T00:00:00Z",
            "disposition":"none","reason":"nothing-new","mode":"windows","session":"s"});
        std::fs::write(root.join(path), format!("{line}\n"))?;
    }
    let outside = json_of(&root, r#"printf %s "$(undisposed ../outside '["p"]')""#)?;
    let inside = json_of(&root, r#"printf %s "$(undisposed w1 '["p"]')""#)?;
    remove_scratch(&root)?;
    ensure!(
        outside == json!(1) && inside == json!(0),
        "a window id of another shape read a ledger file, or one of the shape did not: \
         outside {outside}, inside {inside}"
    );
    Ok(())
}

/// `window_result` keeps a window only when its id has the contract's shape, so
/// `write_dispositions` never appends to `<ledger>/../outside.jsonl`. Control: the same result
/// for a window of the shape is kept.
#[test]
fn window_result_keeps_only_window_ids_of_the_shape() -> Result<()> {
    let root = scratch("window-id-result")?;
    for (window, kept) in [("../outside", false), ("w1", true)] {
        let pending =
            json!({"data":{"windows":[{"window":window,"listed_pointers":["p"]}],"threads":[]}});
        let result = json!({"windows":[{"window":window,"dispositions":[{"reason":"nothing-new","pointers":["p"]}]}]});
        let event = json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":format!("done\n\nwindow-result {result}")}]}});
        std::fs::write(root.join("s.events.json"), format!("{event}\n"))?;
        std::fs::write(root.join("window-pending"), pending.to_string())?;
        let out = json_of(
            &root,
            r#"window_result "$TEST_ROOT/s" "$(cat "$TEST_ROOT/window-pending")" finished nonce"#,
        )?;
        let has = out
            .pointer("/windows/0/window")
            .is_some_and(|w| w == &json!(window));
        ensure!(
            has == kept,
            "window {window}: kept {has}, not {kept}: {out}"
        );
    }
    remove_scratch(&root)?;
    Ok(())
}
