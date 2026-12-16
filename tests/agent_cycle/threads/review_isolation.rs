//! What keeps a review from reading a worker's verdict: the round's lock, the scan, closed
//! paths and the review's prompt.

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use super::review::review_assignment;
use crate::thread_fixtures::{answer, field, thread, Harness};

#[test]
fn a_missing_closed_path_stops_the_review() -> Result<()> {
    let h = Harness::new("review-missing-closed")?;
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("assigned thread")?
        .insert("records".into(), json!(["decisions/x.md"]));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))?;
    let out = h.run("CTX_REVIEW_CLOSED_PATHS=\"$TEST_ROOT/missing\"; run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not exist; no review this round"),
        "{stderr}"
    );
    assert!(!h.calls().contains("start trial-test.r1v1"));
    Ok(())
}

#[test]
fn a_closed_path_is_not_expanded_as_a_shell_glob() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new("review-closed-glob")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let closed = h.root.join("closed-actual");
    std::fs::create_dir(&closed)?;
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700))?;
    let out = h.run("CTX_REVIEW_CLOSED_PATHS=\"$TEST_ROOT/closed-*\"; run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("closed-* does not exist; no review this round"),
        "{stderr}"
    );
    assert!(
        !h.calls().contains("start trial-test.r1v1"),
        "{}",
        h.calls()
    );
    Ok(())
}

#[test]
fn review_prompt_names_only_its_inputs_not_the_worker_verdict() -> Result<()> {
    let h = Harness::new("review-prompt")?;
    review_assignment(&h, &["decisions/x.md"])?;
    // The worker leaves a note for another record, so the round runs its cross step, and the
    // review's place before it is checked too.
    let line = json!({"thread":"A","record":"decisions/x.md","verdict":"unchanged","reason":"current","evidence":["echo:C0EXAMPLE01/1"]});
    let result = json!({"done":[{"thread":"A","dispositions":[{"reason":"nothing-new","pointers":["A/0"]}]}],
        "notes":[{"thread":"A","record":"decisions/other.md","pointer":"echo:C0EXAMPLE01/1","change":"update"}]});
    h.put(
        "answers",
        &json!([{"text":format!("record-review {line}\nthread-result {result}")}, {}, {}]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    let worker = calls
        .find("start trial-test.r1w1")
        .context("worker start")?;
    let reviewer = calls
        .find("start trial-test.r1v1")
        .context("reviewer start")?;
    assert!(worker < reviewer, "{calls}");
    let cross = calls.find("start trial-test.r1x").context("cross start")?;
    assert!(reviewer < cross, "{calls}");
    let prompt = std::fs::read_to_string(h.root.join("trial-test.r1v1-prompt"))?;
    assert!(prompt.contains("references/review.md"), "{prompt}");
    assert!(prompt.contains("trial-test.r1v1.inputs"), "{prompt}");
    assert!(!prompt.contains("trial-test.r1w1"), "{prompt}");
    assert!(!prompt.contains("current"), "{prompt}");
    Ok(())
}

#[test]
fn the_round_locks_its_worker_sessions_before_the_first_review() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new("review-worker-lock")?;
    review_assignment(&h, &["decisions/x.md"])?;
    std::fs::write(
        h.root.join("on-review-start"),
        r#"#!/bin/sh
stat -c '%a' "$TEST_ROOT/data/agent-sessions/trial-test.r1w1" "$TEST_ROOT/data/agent-sessions/trial-test.r1w1/events.jsonl" "$TEST_ROOT/data/agent-sessions/trial-test.r1w1.threads.json" > "$TEST_ROOT/worker-modes"
"#,
    )?;
    let out = h.run("umask 022; run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(h.calls().contains("start trial-test.r1v1"), "{}", h.calls());
    assert_eq!(
        std::fs::read_to_string(h.root.join("worker-modes"))?,
        "700\n600\n600\n"
    );
    let result_mode = std::fs::metadata(
        h.root
            .join("data/agent-sessions/trial-test.r1w1.result.json"),
    )?
    .permissions()
    .mode()
        & 0o777;
    assert_eq!(result_mode, 0o600);
    Ok(())
}

#[test]
fn the_isolation_check_stops_the_review_when_a_verdict_is_readable() -> Result<()> {
    for planted in [false, true] {
        let h = Harness::new("review-readable-verdict")?;
        review_assignment(&h, &["decisions/x.md"])?;
        std::fs::create_dir_all(h.root.join("home"))?;
        if planted {
            std::fs::write(h.root.join("home/verdict"), "record-review {}\n")?;
        }
        let out = h.run("run_thread_round 1")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let calls = h.calls();
        assert_eq!(calls.contains("start trial-test.r1v1"), !planted, "{calls}");
        let round = h.get("data/agent-sessions/trial-test.r1.review-round.json")?;
        assert_eq!(
            field(&round, "/isolation")?,
            &json!(if planted { "failed" } else { "passed" })
        );
        if planted {
            assert!(String::from_utf8_lossy(&out.stderr)
                .contains("holds a worker's record-review line"));
        }
    }
    Ok(())
}

#[test]
fn a_run_locks_entries_earlier_runs_left_readable_but_not_a_live_session() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new("review-old-sessions")?;
    let sessions = h.root.join("data/agent-sessions");
    std::fs::create_dir(sessions.join("old"))?;
    std::fs::create_dir(sessions.join("live"))?;
    std::fs::write(sessions.join("old.events.json"), "old")?;
    for dir in ["old", "live"] {
        std::fs::set_permissions(sessions.join(dir), std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::set_permissions(
        sessions.join("old.events.json"),
        std::fs::Permissions::from_mode(0o644),
    )?;
    let out = h.run(r#"session_is_live() { [ "${1##*/}" = live ]; }; lock_readable_sessions"#)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mode = |p: &str| -> Result<u32> {
        Ok(std::fs::metadata(sessions.join(p))?.permissions().mode() & 0o777)
    };
    assert_eq!(mode("old")?, 0o700);
    assert_eq!(mode("old.events.json")?, 0o600);
    assert_eq!(mode("live")?, 0o755);
    assert!(String::from_utf8_lossy(&out.stderr).contains("locked 2 session entries left readable"));
    Ok(())
}
