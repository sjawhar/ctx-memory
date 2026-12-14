use std::os::unix::fs::PermissionsExt as _;

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use crate::thread_fixtures::{answer, field, thread, Harness};

fn review_assignment(h: &Harness, records: &[&str]) -> Result<()> {
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("assigned thread")?
        .insert("records".into(), json!(records));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn mode(h: &Harness, path: &str) -> Result<u32> {
    Ok(std::fs::metadata(h.root.join(path))?.permissions().mode() & 0o777)
}

/// A missing assignment is a fault of that worker's reviews alone: they count an attempt, and the
/// wave reviews the next worker's records.
#[test]
fn a_review_whose_worker_assignment_is_gone_counts_an_attempt_and_the_wave_goes_on() -> Result<()> {
    let h = Harness::new("review-assignment-gone")?;
    h.put("pending", &answer(&[], &[]))?;
    h.put(
        "data/agent-sessions/thread-state.json",
        &json!({
            "version":1,"handled":{},"failed":{},"notes":[],"review_waiting":[],
            "reviews":[
                {"record":"decisions/gone.md","worker":"prior.r1w1","threads":["A"],"attempts":0},
                {"record":"decisions/kept.md","worker":"prior.r1w2","threads":["B"],"attempts":0}
            ]
        }),
    )?;
    h.put(
        "data/agent-sessions/prior.r1w2.threads.json",
        &json!({"replay":true,"threads":[{"thread_key":"B","stored_messages":1}]}),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("could not build the inputs of review trial-test.r1v1"),
        "{}",
        stderr(&out)
    );
    let calls = h.calls();
    assert!(!calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(calls.contains("start trial-test.r1v2"), "{calls}");
    assert_eq!(
        field(&h.get("data/agent-sessions/thread-state.json")?, "/reviews")?,
        &json!([{"record":"decisions/gone.md","worker":"prior.r1w1","threads":["A"],"attempts":1}])
    );
    Ok(())
}

/// A session the runner terminated, or one a transient model error stopped, says nothing about its
/// records: they wait with no attempt counted.
#[test]
fn a_terminated_or_overloaded_review_counts_no_attempt() -> Result<()> {
    for (label, review) in [
        (
            "terminated",
            json!({"terminated":true,"exit":143,"text":"partial"}),
        ),
        (
            "overloaded",
            json!({"stop":"error","errorStatus":529,"text":""}),
        ),
    ] {
        let h = Harness::new(&format!("review-no-attempt-{label}"))?;
        review_assignment(&h, &["decisions/x.md"])?;
        h.put("answers", &json!([{}, review]))?;
        let out = h.run("run_thread_round 1 || :")?;
        let state = h.get("data/agent-sessions/thread-state.json")?;
        assert_eq!(
            field(&state, "/reviews")?,
            &json!([{"record":"decisions/x.md","worker":"trial-test.r1w1","threads":["A"],"attempts":0}]),
            "{label}: {}",
            stderr(&out)
        );
    }
    Ok(())
}

/// Each session's limit comes from the clock when it starts, so a session started late in a wave
/// cannot run into the cross step's minutes, and none starts below five minutes.
#[test]
fn each_review_session_gets_the_minutes_left_when_it_starts() -> Result<()> {
    let h = Harness::new("review-minutes-per-session")?;
    let paths: Vec<String> = (0..17).map(|n| format!("decisions/{n:02}.md")).collect();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    review_assignment(&h, &refs)?;
    h.put("answers", &json!([{"elapsed":900}]))?;
    std::fs::write(
        h.root.join("on-review-start"),
        "c=$(cat \"$TEST_ROOT/clock\"); echo $((c + 600)) > \"$TEST_ROOT/clock\"\n",
    )?;
    let out = h.run("run_started=100; run_thread_round 1")?;
    ensure!(out.status.success(), "{}", stderr(&out));
    let minutes = |session: &str| {
        std::fs::read_to_string(
            h.root
                .join(format!("data/agent-sessions/{session}.minutes")),
        )
        .map(|text| text.trim().to_owned())
    };
    assert_eq!(minutes("trial-test.r1v1")?, "15");
    assert_eq!(minutes("trial-test.r1v2")?, "10");
    assert!(minutes("trial-test.r1v3").is_err(), "{}", h.calls());
    Ok(())
}

/// The map names the worker, and the sessions already started in the wave run as the same user, so
/// it is 0600 from the moment it is written, not only once root owns it.
#[test]
fn the_review_map_is_never_readable_to_the_running_wave() -> Result<()> {
    let h = Harness::new("review-map-mode")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let out = h.run(
        r#"chown() { case "${2-}" in *.review.json) stat -c %a "$2" >> "$TEST_ROOT/map-modes" ;; esac; }
run_thread_round 1"#,
    )?;
    ensure!(out.status.success(), "{}", stderr(&out));
    assert_eq!(std::fs::read_to_string(h.root.join("map-modes"))?, "600\n");
    Ok(())
}

/// A failed run still says how many reviews it leaves waiting.
#[test]
fn a_run_that_fails_still_logs_the_reviews_left() -> Result<()> {
    let h = Harness::new("review-failed-run-waiting")?;
    review_assignment(&h, &["decisions/x.md"])?;
    h.put(
        "data/agent-sessions/thread-state.json",
        &json!({
            "version":1,"handled":{},"failed":{},"notes":[],"review_waiting":[],
            "reviews":[{"record":"decisions/old.md","worker":"prior.r1w1","threads":["Z"],"attempts":0}]
        }),
    )?;
    h.put("answers", &json!([{"moves_marker":true}]))?;
    let out = h.run("run_threads || :")?;
    assert!(
        stderr(&out).contains("review(s) still waiting at the end of the run"),
        "{}",
        stderr(&out)
    );
    Ok(())
}

/// When no cross session ran, a gate that does not finish is named as the gate.
#[test]
fn a_cite_gate_that_does_not_finish_without_a_cross_session_says_so() -> Result<()> {
    let h = Harness::new("review-gate-unfinished")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let changed = json!({"record":"decisions/x.md","verdict":"changed","reason":"settled","evidence":["echo:C0EXAMPLE01/1"]});
    h.put(
        "answers",
        &json!([{}, {"text":format!("review-verdict {changed}")}, {"moves_marker":true}]),
    )?;
    let out = h.run("run_thread_round 1")?;
    assert!(!out.status.success());
    assert!(h.calls().contains("start trial-test.r1g"), "{}", h.calls());
    assert!(!h.calls().contains("start trial-test.r1x"), "{}", h.calls());
    assert!(
        stderr(&out).contains("the cite gate of round 1 did not finish"),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("the cross-thread step of round 1 did not finish"));
    Ok(())
}

/// A closed path the review user can enter is not closed: it could open a file there by name.
#[test]
fn a_closed_path_the_review_user_can_enter_stops_the_review() -> Result<()> {
    for (closed_mode, reviewed) in [(0o711, false), (0o700, true)] {
        let h = Harness::new("review-closed-enterable")?;
        review_assignment(&h, &["decisions/x.md"])?;
        let closed = h.root.join("archive");
        std::fs::create_dir(&closed)?;
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(closed_mode))?;
        let out = h.run("CTX_REVIEW_CLOSED_PATHS=\"$TEST_ROOT/archive\"; run_thread_round 1")?;
        ensure!(out.status.success(), "{}", stderr(&out));
        assert_eq!(
            h.calls().contains("start trial-test.r1v1"),
            reviewed,
            "{closed_mode:o}: {}",
            stderr(&out)
        );
        if !reviewed {
            assert!(
                stderr(&out).contains("is readable by ctx-agent"),
                "{}",
                stderr(&out)
            );
        }
    }
    Ok(())
}

/// Only the scan's own per-path refusals are expected; any other error from find leaves the scan
/// unread, so the review does not start.
#[test]
fn an_error_of_the_scan_itself_stops_the_review() -> Result<()> {
    let h = Harness::new("review-scan-exec-error")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let out = h.run(
        r#"as_agent_user() {
    case "${1-} ${2-}" in
    '/usr/bin/test -w') return 1 ;;
    '/usr/bin/test '*) return 0 ;;
    'find '*) echo "find: 'sh': Permission denied" >&2; return 1 ;;
    *) "$@" ;;
    esac
}
run_thread_round 1"#,
    )?;
    ensure!(out.status.success(), "{}", stderr(&out));
    assert!(
        !h.calls().contains("start trial-test.r1v1"),
        "{}",
        h.calls()
    );
    assert!(stderr(&out).contains("cannot scan"), "{}", stderr(&out));
    Ok(())
}

/// After a retried cross step, the first cross session is locked too.
#[test]
fn a_retried_cross_step_locks_both_cross_sessions() -> Result<()> {
    let h = Harness::new("review-cross-retry-lock")?;
    review_assignment(&h, &["decisions/x.md"])?;
    h.put(
        "answers",
        &json!([
            {"notes":[{"thread":"A","record":"decisions/other.md","pointer":"echo:C0EXAMPLE01/1","change":"update"}]},
            {},
            {"stop":"error"},
            {}
        ]),
    )?;
    let out = h.run("run_thread_round 1 || :")?;
    assert!(
        h.calls().contains("start trial-test.r1xr"),
        "{}",
        stderr(&out)
    );
    for path in [
        "data/agent-sessions/trial-test.r1x.round.json",
        "data/agent-sessions/trial-test.r1x.threads.json",
        "data/agent-sessions/trial-test.r1xr.threads.json",
    ] {
        assert_eq!(mode(&h, path)?, 0o600, "{path}");
    }
    Ok(())
}
