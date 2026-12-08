//! The operator's replay of listed threads and release of a pending one.

use std::path::PathBuf;

use anyhow::{ensure, Result};
use serde_json::json;

use crate::thread_fixtures::{answer, field, stage_round, thread, Harness};

fn replay_fixture(h: &Harness) -> Result<PathBuf> {
    let path = h.root.join("replay.txt");
    std::fs::write(
        &path,
        "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE01/record\necho:C0EXAMPLE02/record\n",
    )?;
    h.put("thread-answer",&json!({"data":{"threads":[{"thread_key":"echo:C0EXAMPLE01","records":[],"stored_messages":2},{"thread_key":"echo:C0EXAMPLE02","records":[],"stored_messages":1}]}}))?;
    Ok(path)
}

#[test]
fn replay_runs_the_listed_threads_and_moves_no_marker() -> Result<()> {
    let h = Harness::new("thread-replay")?;
    let file = replay_fixture(&h)?;
    let out = h.run(&format!(
        "replay_file='{}'; read_replay_threads \"$replay_file\"; run_threads",
        file.display()
    ))?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!h.calls().contains("marker advance"));
    assert!(!h.calls().contains("pending"));
    let assigned = h.get("data/agent-sessions/trial-test.r1w1.threads.json")?;
    assert_eq!(assigned.get("replay"), Some(&json!(true)));
    assert_eq!(
        field(&assigned, "/threads")?.as_array().map(Vec::len),
        Some(2)
    );
    Ok(())
}

#[test]
fn replay_refuses_a_threads_file_with_a_line_that_is_not_a_pointer() -> Result<()> {
    let h = Harness::new("thread-replay-bad")?;
    let file = h.root.join("replay.txt");
    std::fs::write(&file, "echo:C0EXAMPLE01/record\nnot a pointer\n")?;
    let out = h.run(&format!("read_replay_threads '{}'", file.display()))?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("pointer"));
    assert!(!h.calls().contains("start "));
    Ok(())
}

#[test]
fn release_records_its_reason_and_lets_the_next_cycle_pass_the_window() -> Result<()> {
    let h = Harness::new("thread-release")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("A", 2, &["w1"])]),
    )?;
    let out=h.run("release_thread A nothing-new; marker_action \"$pending\" \"$(passable_windows \"$pending\" \"$(done_thread_keys \"$pending\")\")\"")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("advance w1"));
    assert_eq!(
        field(
            &h.get("data/agent-sessions/thread-state.json")?,
            "/handled/A/outcome"
        )?,
        &json!("released:nothing-new")
    );
    assert!(!h.calls().contains("start "));
    Ok(())
}

#[test]
fn release_refuses_a_key_the_pending_answer_does_not_list_and_a_reason_not_in_the_list(
) -> Result<()> {
    let h = Harness::new("thread-release-bad")?;
    stage_round(&h)?;
    for command in ["release_thread Z nothing-new", "release_thread A maybe"] {
        assert!(!h.run(command)?.status.success());
    }
    assert!(!h.calls().contains("start "));
    Ok(())
}

#[test]
fn a_replay_that_handles_a_blocked_key_unblocks_it() -> Result<()> {
    let h = Harness::new("thread-replay-unblock")?;
    let file = replay_fixture(&h)?;
    h.put("data/agent-sessions/thread-state.json",&json!({"version":1,"handled":{},"failed":{"echo:C0EXAMPLE01":{"count":2,"window":"w1","since":"2026-01-01T00:00:00Z","sessions":["earlier"]}}}))?;
    let out = h.run(&format!(
        "replay_file='{}'; read_replay_threads \"$replay_file\"; run_threads",
        file.display()
    ))?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        field(&h.get("data/agent-sessions/thread-state.json")?, "/failed")?,
        &json!({})
    );
    Ok(())
}

#[test]
fn a_replay_that_succeeds_after_a_prior_failure_does_not_keep_a_transient_blocked_exit(
) -> Result<()> {
    let h = Harness::new("thread-replay-recovered")?;
    let file = replay_fixture(&h)?;
    h.put("data/agent-sessions/thread-state.json", &json!({
        "version":1,"handled":{},"failed":{
            "echo:C0EXAMPLE01":{"count":1,"window":"w1","since":"2026-01-01T00:00:00Z","sessions":["earlier"]}
        }
    }))?;
    h.put("answers", &json!([{"stop":"error"}, {}, {}]))?;
    let out = h.run(&format!(
        "replay_file='{}'; read_replay_threads \"$replay_file\"; run_threads",
        file.display()
    ))?;
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(state.get("failed"), Some(&json!({})), "{state}");
    ensure!(
        out.status.success(),
        "all replay keys recovered but the replay failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
