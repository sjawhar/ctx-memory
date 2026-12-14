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

/// A failed isolation check stops that round's reviews only: the thread still waiting after round
/// 1 gets its round-2 worker, and round 2 checks again and, its check passing, starts its review.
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
    h.put(
        "data/agent-sessions/prior.r1w1.threads.json",
        &json!({"replay":true,"threads":[{"thread_key":"B","stored_messages":1}]}),
    )?;
    let out = h.run(
        r#"review_isolation_check() {
    n=$(cat "$TEST_ROOT/checks" 2>/dev/null || echo 0)
    echo $((n+1)) > "$TEST_ROOT/checks"
    [ "$n" -ge 1 ] || { echo 'test isolation failure' >&2; return 1; }
}
replay_mode=true; run_threads || :"#,
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r2w1"), "{calls}");
    assert!(!calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(calls.contains("start trial-test.r2v1"), "{calls}");
    assert_eq!(std::fs::read_to_string(h.root.join("checks"))?.trim(), "2");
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

/// The lock closes only what can hold a transcript or a verdict: a session's directory and its
/// capture, result, round, notes and review map. Inputs that hold none stay as they are, whether
/// their session ended or not: a maintenance chunk's records and context (its retry and halves
/// read them again after it ends), a worker's assignment, a review's inputs. A cross step's round
/// file stays open while the retry that reads it runs. Each verdict file of an ended session is
/// the control, which the same call locks.
#[test]
fn the_lock_closes_only_what_can_hold_a_verdict() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new("review-lock-scope")?;
    let sessions = h.root.join("data/agent-sessions");
    for dir in [
        "pass.c1",
        "pass.c1r",
        "pass.c1a",
        "pass.c3",
        "trial-old.r1x",
        "trial-old.r1xr",
        "trial-old.r1w1",
        "trial-old.r1v1.inputs",
    ] {
        std::fs::create_dir(sessions.join(dir))?;
        std::fs::set_permissions(sessions.join(dir), std::fs::Permissions::from_mode(0o755))?;
    }
    for ended in [
        "pass.c1.ended",
        "pass.c3.ended",
        "trial-old.r1x.ended",
        "trial-old.r1w1.ended",
    ] {
        std::fs::write(sessions.join(ended), "100\n")?;
    }
    let kept = [
        "pass.c1.records.json",
        "pass.c1.context.json",
        "pass.c2.records.json",
        "pass.c2.context.json",
        "pass.c3.records.json",
        "pass.c3.context.json",
        "trial-old.r1w1.threads.json",
        "trial-old.r1x.round.json",
    ];
    let locked = [
        "trial-old.r1w1.events.json",
        "trial-old.r1w1.result.json",
        "trial-old.r1v1.review.json",
        "trial-old.r1w1.notes.json",
        "pass.c3.events.json",
    ];
    for name in kept.iter().chain(locked.iter()) {
        std::fs::write(sessions.join(name), "{}\n")?;
        std::fs::set_permissions(sessions.join(name), std::fs::Permissions::from_mode(0o644))?;
    }
    let out = h.run(
        r#"session_is_live() { case "${1##*/}" in pass.c1r | pass.c1a | trial-old.r1xr) return 0 ;; esac; return 1; }
lock_readable_sessions"#,
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mode = |name: &str| -> Result<u32> {
        Ok(std::fs::metadata(sessions.join(name))?.permissions().mode() & 0o777)
    };
    for name in kept {
        assert_eq!(mode(name)?, 0o644, "{name}");
    }
    assert_eq!(mode("trial-old.r1v1.inputs")?, 0o755);
    for name in locked {
        assert_eq!(mode(name)?, 0o600, "{name}");
    }
    for dir in ["trial-old.r1w1", "pass.c3"] {
        assert_eq!(mode(dir)?, 0o700, "{dir}");
    }
    for live in ["pass.c1r", "pass.c1a", "trial-old.r1xr"] {
        assert_eq!(mode(live)?, 0o755, "{live}");
    }
    Ok(())
}

/// A run whose lock of earlier sessions fails still says how many reviews it leaves waiting.
#[test]
fn a_run_whose_lock_fails_still_logs_the_reviews_left() -> Result<()> {
    let h = Harness::new("review-lock-fails-waiting")?;
    h.put("pending", &answer(&[], &[]))?;
    h.put(
        "data/agent-sessions/thread-state.json",
        &json!({
            "version":1,"handled":{},"failed":{},"notes":[],"review_waiting":[],
            "reviews":[{"record":"decisions/x.md","worker":"prior.r1w1","threads":["A"],"attempts":0}]
        }),
    )?;
    let out =
        h.run("lock_readable_sessions() { return 1; }; replay_mode=true; run_threads || :")?;
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("1 review(s) still waiting at the end of the run"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// A scan that `find` ends abnormally, with no error line (killed by a signal), has not read what
/// it was to read: no review starts.
#[test]
fn a_scan_that_find_ends_abnormally_stops_the_review() -> Result<()> {
    let h = Harness::new("review-scan-killed")?;
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("thread object")?
        .insert("records".into(), json!(["decisions/x.md"]));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))?;
    let out = h.run(
        r#"as_agent_user() {
    case "$*" in
    '/usr/bin/test -w'*) return 1 ;;
    '/usr/bin/test '*) return 0 ;;
    *find*) return 137 ;;
    *) "$@" ;;
    esac
}
run_thread_round 1"#,
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !h.calls().contains("start trial-test.r1v1"),
        "{}",
        h.calls()
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot scan"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// find quotes a path it refuses in its locale's quotes: under a UTF-8 locale, ‘…’. The scan reads
/// find's refusals in the C locale, so a refusal passes whatever the locale is.
#[test]
fn finds_refusals_pass_the_scan_in_any_locale() -> Result<()> {
    let h = Harness::new("review-scan-locale")?;
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("thread object")?
        .insert("records".into(), json!(["decisions/x.md"]));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))?;
    let out = h.run(
        r#"as_agent_user() {
    case "$*" in
    '/usr/bin/test -w'*) return 1 ;;
    '/usr/bin/test '*) return 0 ;;
    'env LC_ALL=C find '*) printf "find: '%s/closed': Permission denied\n" "$4" >&2; return 1 ;;
    *find*) printf "find: ‘%s/closed’: Permission denied\n" "$2" >&2; return 1 ;;
    *) "$@" ;;
    esac
}
run_thread_round 1"#,
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        h.calls().contains("start trial-test.r1v1"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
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
    // The refusal names the unlistable directory, not some other root the scan could not read.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("cannot scan {} as ctx-agent", hidden.display())),
        "{stderr}"
    );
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

/// What only looks closed to the review user stops the scan: a directory or a file of its own
/// that it shut (it can open it again, being its owner), and a directory named like a review's
/// inputs that is not one, nested inside a session's directory. The control is a directory of
/// root's that the review user can neither list nor enter, which the same scan passes.
#[test]
#[ignore = "creates ctx-agent; run only as root on a throwaway machine"]
fn paths_that_only_look_closed_to_a_review_stop_the_scan_as_root() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let _user = crate::filesystem::AgentUser::make()?;
    let id = |flag: &str| -> Result<u32> {
        let out = Command::new("id").args([flag, "ctx-agent"]).output()?;
        Ok(String::from_utf8(out.stdout)?.trim().parse()?)
    };
    let (uid, gid) = (id("-u")?, id("-g")?);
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
    let verdict = "record-review {\"verdict\":\"unchanged\"}\n";
    for (case, stops) in [
        ("own-dir", true),
        ("own-file", true),
        ("nested-inputs", true),
        ("root-dir", false),
    ] {
        let h = Harness::new(&format!("review-scan-looks-closed-{case}"))?;
        let mode = |path: &std::path::Path, bits: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
        };
        let home = h.root.join("agent-home");
        let tmp = h.root.join("tmp");
        let sessions = h.root.join("data/agent-sessions");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&tmp)?;
        std::fs::create_dir_all(&sessions)?;
        for dir in [
            h.root.clone(),
            home.clone(),
            tmp.clone(),
            h.root.join("data"),
            sessions.clone(),
        ] {
            mode(&dir, 0o755)?;
        }
        let planted = match case {
            "own-dir" => {
                let dir = tmp.join("shut");
                std::fs::create_dir(&dir)?;
                std::fs::write(dir.join("verdicts.txt"), verdict)?;
                std::os::unix::fs::chown(&dir, Some(uid), Some(gid))?;
                std::os::unix::fs::chown(dir.join("verdicts.txt"), Some(uid), Some(gid))?;
                mode(&dir, 0o000)?;
                dir
            }
            "own-file" => {
                let file = tmp.join("verdicts.txt");
                std::fs::write(&file, verdict)?;
                std::os::unix::fs::chown(&file, Some(uid), Some(gid))?;
                mode(&file, 0o000)?;
                file
            }
            "nested-inputs" => {
                let dir = sessions.join("pass.c1/scratch.inputs");
                std::fs::create_dir_all(&dir)?;
                std::fs::write(dir.join("v.jsonl"), verdict)?;
                for path in [sessions.join("pass.c1"), dir.clone()] {
                    mode(&path, 0o755)?;
                }
                mode(&dir.join("v.jsonl"), 0o644)?;
                dir.join("v.jsonl")
            }
            _ => {
                let dir = tmp.join("closed");
                std::fs::create_dir(&dir)?;
                std::fs::write(dir.join("verdicts.txt"), verdict)?;
                mode(&dir, 0o700)?;
                dir
            }
        };
        ensure!(Command::new("usermod")
            .arg("-d")
            .arg(&home)
            .arg("ctx-agent")
            .status()?
            .success());
        let out = h.run(&body)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(!out.status.success(), stops, "{case}: {stderr}");
        if stops {
            assert!(
                stderr.contains(&planted.display().to_string())
                    && stderr.contains("no review this round"),
                "{case}: {stderr}"
            );
        }
    }
    Ok(())
}

/// A closed path that is a symbolic link is judged by what it links to: a link of root's to a
/// directory of `ctx-agent`'s own that it shut stops the review, since `ctx-agent` could open the
/// directory again. The control links to a directory of root's that `ctx-agent` can neither list
/// nor enter, which passes.
#[test]
#[ignore = "creates ctx-agent; run only as root on a throwaway machine"]
fn a_closed_path_linked_to_a_directory_of_the_review_users_stops_the_review_as_root() -> Result<()>
{
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let _user = crate::filesystem::AgentUser::make()?;
    let real_as_agent = crate::fixtures::script_function("as_agent_user")?;
    for (case, agents) in [("agent-dir", true), ("root-dir", false)] {
        let h = Harness::new(&format!("review-closed-link-{case}"))?;
        let mode = |path: &std::path::Path, bits: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
        };
        let home = h.root.join("agent-home");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(h.root.join("data/agent-sessions"))?;
        for dir in [
            h.root.clone(),
            home.clone(),
            h.root.join("data"),
            h.root.join("data/agent-sessions"),
        ] {
            mode(&dir, 0o755)?;
        }
        let target = h.root.join("archive-target");
        std::fs::create_dir(&target)?;
        if agents {
            ensure!(Command::new("chown")
                .arg("ctx-agent:ctx-agent")
                .arg(&target)
                .status()?
                .success());
            mode(&target, 0o000)?;
        } else {
            mode(&target, 0o700)?;
        }
        let link = h.root.join("archive");
        std::os::unix::fs::symlink(&target, &link)?;
        ensure!(Command::new("usermod")
            .arg("-d")
            .arg(&home)
            .arg("ctx-agent")
            .status()?
            .success());
        let body = format!(
            r#"
{real_as_agent}
getent() {{ command getent "$@"; }}
agent_group=$(id -g ctx-agent)
round=1
CTX_REVIEW_CLOSED_PATHS='{}'
review_isolation_check
"#,
            link.display()
        );
        let out = h.run(&body)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(!out.status.success(), agents, "{case}: {stderr}");
        if agents {
            assert!(
                stderr.contains(&format!(
                    "closed path {} is readable by ctx-agent",
                    link.display()
                )),
                "{case}: {stderr}"
            );
        }
    }
    Ok(())
}
