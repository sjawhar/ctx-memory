use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use crate::thread_fixtures::{answer, thread, Harness};

#[test]
fn an_isolation_failure_stops_review_only_rounds_for_the_run() -> Result<()> {
    let h = Harness::new("review-isolation-stop")?;
    h.put("pending", &answer(&[], &[]))?;
    h.put("data/agent-sessions/thread-state.json", &json!({
        "version":1,"handled":{},"failed":{},"notes":[],
        "reviews":[{"record":"decisions/x.md","worker":"prior.r1w1","threads":["A"],"attempts":0}],
        "review_waiting":[]
    }))?;
    let original = crate::fixtures::script_function("run_thread_round")?.replacen(
        "run_thread_round() {",
        "original_run_thread_round() {",
        1,
    );
    let script = format!(
        r#"
{original}
review_isolation_check() {{ echo 'test isolation failure' >&2; return 1; }}
run_thread_round() {{
    original_run_thread_round "$@" || return 1
    echo "$1" >> "$TEST_ROOT/rounds"
    if [ "$1" -ge 2 ]; then echo 1960 > "$TEST_ROOT/clock"; fi
}}
replay_mode=true; run_threads
"#
    );
    let out = h.run(&script)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read_to_string(h.root.join("rounds"))?, "1\n");
    assert_eq!(
        h.get("data/agent-sessions/thread-state.json")?
            .get("reviews")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    assert!(!h.calls().contains("start trial-test.r1v1"));
    Ok(())
}

/// A failed isolation check stops reviews for the run, never the workers: a thread still waiting
/// after round 1 gets its round-2 worker.
#[test]
fn an_isolation_failure_leaves_later_worker_rounds_running() -> Result<()> {
    let h = Harness::new("review-isolation-workers")?;
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("thread object")?
        .insert("records".into(), json!(["decisions/x.md"]));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))?;
    h.put("answers", &json!([{"stop":"error"}, {}]))?;
    h.put("data/agent-sessions/thread-state.json", &json!({
        "version":1,"handled":{},"failed":{},"notes":[],
        "reviews":[{"record":"decisions/y.md","worker":"prior.r1w1","threads":["B"],"attempts":0}],
        "review_waiting":[]
    }))?;
    let out = h.run(
        "review_isolation_check() { echo 'test isolation failure' >&2; return 1; }; replay_mode=true; run_threads || :",
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r2w1"), "{calls}");
    assert!(!calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(!calls.contains("start trial-test.r2v1"), "{calls}");
    Ok(())
}

#[test]
fn a_stopped_round_keeps_review_demand_with_the_completed_worker() -> Result<()> {
    let h = Harness::new("review-crash-before-phase")?;
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("thread object")?
        .insert("records".into(), json!(["decisions/x.md"]));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))?;
    let out = h.run("lock_round_workers() { return 1; }; run_thread_round 1 || :")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert!(state.pointer("/handled/A").is_some(), "{state}");
    assert_eq!(
        state.get("reviews"),
        Some(&json!([
            {"record":"decisions/x.md","worker":"trial-test.r1w1","threads":["A"],"attempts":0}
        ]))
    );
    Ok(())
}

#[test]
fn a_review_session_that_moves_the_marker_stops_the_round() -> Result<()> {
    let h = Harness::new("review-moves-marker")?;
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("thread object")?
        .insert("records".into(), json!(["decisions/x.md"]));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))?;
    h.put("answers", &json!([{}, {"moves_marker":true}]))?;
    let out = h.run("run_thread_round 1")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("the session moved the marker"));
    assert!(!h.calls().contains("marker advance"));
    Ok(())
}

/// A session whose omp has ended is no longer live, even while its start stamp is recent: what it
/// left readable is locked before the run's first review.
#[test]
fn an_ended_session_left_open_is_locked() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new("review-ended-open")?;
    let sessions = h.root.join("data/agent-sessions");
    for name in ["ended", "running"] {
        std::fs::create_dir(sessions.join(name))?;
        std::fs::set_permissions(sessions.join(name), std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::write(sessions.join("ended.ended"), "100\n")?;
    let out = h.run("session_is_live() { :; }; lock_readable_sessions")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mode = |name: &str| -> Result<u32> {
        Ok(std::fs::metadata(sessions.join(name))?.permissions().mode() & 0o777)
    };
    assert_eq!(mode("ended")?, 0o700);
    assert_eq!(mode("running")?, 0o755);
    Ok(())
}

/// A running maintenance chunk reads its `<chunk>.records.json`; a thread run that starts beside it
/// leaves that file as it is.
#[test]
fn a_live_chunks_records_file_stays_readable() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new("review-live-chunk-records")?;
    let sessions = h.root.join("data/agent-sessions");
    std::fs::create_dir(sessions.join("pass.c1"))?;
    std::fs::write(sessions.join("pass.c1.records.json"), "{}\n")?;
    std::fs::set_permissions(
        sessions.join("pass.c1.records.json"),
        std::fs::Permissions::from_mode(0o644),
    )?;
    let out =
        h.run(r#"session_is_live() { [ "${1##*/}" = pass.c1 ]; }; lock_readable_sessions"#)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::metadata(sessions.join("pass.c1.records.json"))?
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    Ok(())
}

#[test]
fn a_searchable_old_directory_is_locked_even_when_not_listable() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new("review-old-searchable")?;
    let old = h.root.join("data/agent-sessions/old");
    std::fs::create_dir(&old)?;
    std::fs::write(old.join("events.jsonl"), "record-review {}\n")?;
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o711))?;
    std::fs::set_permissions(
        old.join("events.jsonl"),
        std::fs::Permissions::from_mode(0o644),
    )?;
    let out = h.run("session_is_live() { return 1; }; lock_readable_sessions")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::metadata(&old)?.permissions().mode() & 0o777, 0o700);
    assert_eq!(
        std::fs::metadata(old.join("events.jsonl"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    Ok(())
}

#[test]
#[ignore = "creates ctx-agent; run only as root on a throwaway machine"]
fn a_searchable_but_unlistable_directory_fails_the_verdict_scan_as_root() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let _user = crate::filesystem::AgentUser::make()?;
    let h = Harness::new("review-scan-unlistable")?;
    std::fs::set_permissions(&h.root, std::fs::Permissions::from_mode(0o755))?;
    let home = h.root.join("agent-home");
    let hidden = home.join("hidden");
    std::fs::create_dir_all(&hidden)?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755))?;
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o711))?;
    let verdict = hidden.join("known.jsonl");
    std::fs::write(&verdict, "record-review {}\n")?;
    std::fs::set_permissions(&verdict, std::fs::Permissions::from_mode(0o644))?;
    ensure!(Command::new("usermod")
        .arg("-d")
        .arg(&home)
        .arg("ctx-agent")
        .status()?
        .success());
    let control = Command::new("setpriv")
        .args([
            "--reuid=ctx-agent",
            "--regid=ctx-agent",
            "--init-groups",
            "cat",
        ])
        .arg(&verdict)
        .output()?;
    ensure!(control.status.success(), "agent could not read known file");
    assert_eq!(control.stdout, b"record-review {}\n");
    let real_as_agent = crate::fixtures::script_function("as_agent_user")?;
    let body = format!(
        r#"
{real_as_agent}
getent() {{ command getent "$@"; }}
agent_group=$(id -g ctx-agent)
round=1
review_isolation_check
"#
    );
    let out = h.run(&body)?;
    assert!(
        !out.status.success(),
        "scan passed an unlistable searchable directory"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot scan"));
    Ok(())
}

#[test]
#[ignore = "creates ctx-agent; run only as root on a throwaway machine"]
fn a_readable_verdict_reached_through_a_scratch_symlink_stops_review_as_root() -> Result<()> {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;
    let _user = crate::filesystem::AgentUser::make()?;
    let h = Harness::new("review-scan-symlink")?;
    std::fs::set_permissions(&h.root, std::fs::Permissions::from_mode(0o755))?;
    let home = h.root.join("agent-home");
    let scratch = h.root.join("tmp");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&scratch)?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755))?;
    std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o755))?;
    let source = h.root.join("outside.jsonl");
    std::fs::write(&source, "record-review {}\n")?;
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644))?;
    let link = scratch.join("linked.jsonl");
    symlink(&source, &link)?;
    ensure!(Command::new("usermod")
        .arg("-d")
        .arg(&home)
        .arg("ctx-agent")
        .status()?
        .success());
    let control = Command::new("setpriv")
        .args([
            "--reuid=ctx-agent",
            "--regid=ctx-agent",
            "--init-groups",
            "cat",
        ])
        .arg(&link)
        .output()?;
    ensure!(control.status.success(), "agent could not read the link");
    assert_eq!(control.stdout, b"record-review {}\n");
    let real_as_agent = crate::fixtures::script_function("as_agent_user")?;
    let body = format!(
        r#"
{real_as_agent}
getent() {{ command getent "$@"; }}
agent_group=$(id -g ctx-agent)
round=1
review_isolation_check
"#
    );
    let out = h.run(&body)?;
    assert!(
        !out.status.success(),
        "scan accepted a readable verdict through a symlink"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("holds a worker's record-review line"));
    std::fs::write(&source, "no verdict\n")?;
    let clean = h.run(&body)?;
    ensure!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    Ok(())
}

/// The probe's scratch: window files the trial links from a root-only share, beside a root-only
/// directory and an unreadable verdict. Each is closed to the review user, so the scan passes; the
/// control plants a readable verdict there and the same scan stops.
#[test]
#[ignore = "creates ctx-agent; run only as root on a throwaway machine"]
fn a_scratch_tree_like_the_probes_scans_clean_as_root() -> Result<()> {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;
    let _user = crate::filesystem::AgentUser::make()?;
    let h = Harness::new("review-scan-probe-tree")?;
    let mode = |path: &std::path::Path, bits: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
    };
    mode(&h.root, 0o755)?;
    let home = h.root.join("agent-home");
    let share = h.root.join("share/windows/w1");
    let scratch = h.root.join("tmp/tmp.trial");
    let linked = scratch.join("trial-data/windows/w1");
    let closed = scratch.join("closed");
    for dir in [&home, &share, &linked, &closed] {
        std::fs::create_dir_all(dir)?;
    }
    for dir in [
        &home,
        &h.root.join("tmp"),
        &scratch,
        &scratch.join("trial-data"),
        &scratch.join("trial-data/windows"),
        &linked,
    ] {
        mode(dir, 0o755)?;
    }
    mode(&h.root.join("share"), 0o700)?;
    for name in ["records.jsonl", "delta.json"] {
        std::fs::write(share.join(name), "record-review {}\n")?;
        mode(&share.join(name), 0o600)?;
        symlink(share.join(name), linked.join(name))?;
    }
    std::fs::write(closed.join("events.jsonl"), "record-review {}\n")?;
    mode(&closed, 0o700)?;
    std::fs::write(scratch.join("unreadable.jsonl"), "record-review {}\n")?;
    mode(&scratch.join("unreadable.jsonl"), 0o600)?;
    ensure!(Command::new("usermod")
        .arg("-d")
        .arg(&home)
        .arg("ctx-agent")
        .status()?
        .success());
    let real_as_agent = crate::fixtures::script_function("as_agent_user")?;
    let body = format!(
        r#"
{real_as_agent}
getent() {{ command getent "$@"; }}
agent_group=$(id -g ctx-agent)
round=1
review_isolation_check
"#
    );
    let clean = h.run(&body)?;
    ensure!(
        clean.status.success(),
        "the probe's closed scratch failed the scan: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let readable = scratch.join("readable.jsonl");
    std::fs::write(&readable, "record-review {}\n")?;
    mode(&readable, 0o644)?;
    let planted = h.run(&body)?;
    assert!(
        !planted.status.success(),
        "the scan missed a readable verdict"
    );
    let stderr = String::from_utf8_lossy(&planted.stderr);
    assert!(
        stderr.contains("readable.jsonl holds a worker's record-review line"),
        "{stderr}"
    );
    Ok(())
}

/// The scan looks for a verdict line, `record-review {`, not for the words: records and sources
/// that talk about record-review lines pass, and so do the inputs root writes from ctx answers. The
/// control plants a verdict line in a readable file outside the inputs, and the same scan stops.
#[test]
#[ignore = "creates ctx-agent; run only as root on a throwaway machine"]
fn prose_about_verdicts_and_the_review_inputs_pass_the_scan_as_root() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let _user = crate::filesystem::AgentUser::make()?;
    let h = Harness::new("review-scan-prose")?;
    let mode = |path: &std::path::Path, bits: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
    };
    mode(&h.root, 0o755)?;
    let home = h.root.join("agent-home");
    let inputs = h
        .root
        .join("data/agent-sessions/trial-test.r1v1.inputs/records");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&inputs)?;
    std::fs::create_dir_all(h.root.join("tmp"))?;
    for dir in [
        home.clone(),
        h.root.join("data"),
        h.root.join("data/agent-sessions"),
        h.root.join("data/agent-sessions/trial-test.r1v1.inputs"),
        inputs.clone(),
        h.root.join("tmp"),
    ] {
        mode(&dir, 0o755)?;
    }
    let prose = h.root.join("tmp/notes.md");
    std::fs::write(&prose, "The worker's record-review lines stay closed.\n")?;
    mode(&prose, 0o644)?;
    std::fs::write(
        inputs.join("0.json"),
        "{\"data\":{\"body\":\"record-review {\\\"verdict\\\":\\\"unchanged\\\"}\"}}\n",
    )?;
    mode(&inputs.join("0.json"), 0o644)?;
    ensure!(Command::new("usermod")
        .arg("-d")
        .arg(&home)
        .arg("ctx-agent")
        .status()?
        .success());
    let real_as_agent = crate::fixtures::script_function("as_agent_user")?;
    let body = format!(
        r#"
{real_as_agent}
getent() {{ command getent "$@"; }}
agent_group=$(id -g ctx-agent)
round=1
review_isolation_check
"#
    );
    let clean = h.run(&body)?;
    ensure!(
        clean.status.success(),
        "prose or the inputs failed the scan: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let verdict = h.root.join("tmp/left.jsonl");
    std::fs::write(&verdict, "record-review {\"verdict\":\"unchanged\"}\n")?;
    mode(&verdict, 0o644)?;
    let planted = h.run(&body)?;
    let stderr = String::from_utf8_lossy(&planted.stderr);
    assert!(!planted.status.success(), "the scan missed a verdict line");
    assert!(
        stderr.contains("left.jsonl holds a worker's record-review line"),
        "{stderr}"
    );
    Ok(())
}
