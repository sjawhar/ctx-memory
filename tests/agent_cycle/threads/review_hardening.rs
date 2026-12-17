use std::os::unix::fs::PermissionsExt as _;

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use super::review::review_assignment;
use crate::thread_fixtures::{answer, field, Harness};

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
        // The state below is what it was before the review, so the review must have run.
        assert!(
            h.calls().contains("start trial-test.r1v1"),
            "{label}: {}",
            h.calls()
        );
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

/// An overloaded API, like a rate limit, ends the run's reviews: retrying them at once would meet
/// the same failure, so no review session starts in a later round, and the records wait.
#[test]
fn an_overloaded_review_ends_the_runs_review_rounds() -> Result<()> {
    let h = Harness::new("review-overloaded-ends")?;
    let paths: Vec<String> = (0..25).map(|n| format!("decisions/{n:02}.md")).collect();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    review_assignment(&h, &refs)?;
    h.put(
        "answers",
        &json!([{}, {}, {"stop":"error","errorStatus":529,"text":""}]),
    )?;
    let out = h.run("replay_mode=true; CTX_REVIEW_WORKERS=2; run_threads")?;
    ensure!(out.status.success(), "{}", stderr(&out));
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v2"), "{calls}");
    assert!(!calls.contains("start trial-test.r2v"), "{calls}");
    assert!(
        stderr(&out).contains("(errorClass overloaded); no further review starts in this run"),
        "{}",
        stderr(&out)
    );
    Ok(())
}

/// A gate that fails after a cross step that finished is named as the gate, and no line says the
/// cross step did not finish or that the gate was skipped.
#[test]
fn a_cite_gate_that_fails_after_a_finished_cross_step_says_so() -> Result<()> {
    let h = Harness::new("review-gate-after-cross")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let changed = json!({"record":"decisions/x.md","verdict":"changed","reason":"settled","evidence":["echo:C0EXAMPLE01/1"]});
    h.put(
        "answers",
        &json!([
            {"notes":[{"thread":"A","record":"decisions/other.md","pointer":"echo:C0EXAMPLE01/1","change":"update"}]},
            {"text":format!("review-verdict {changed}")},
            {},
            {"moves_marker":true}
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    assert!(!out.status.success(), "{}", stderr(&out));
    let calls = h.calls();
    assert!(
        calls.contains("start trial-test.r1x") && calls.contains("start trial-test.r1g"),
        "{calls}"
    );
    assert!(
        stderr(&out).contains("the cite gate of round 1 did not finish"),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("the cross-thread step of round 1 did not finish"));
    assert!(!stderr(&out).contains("cite gate skipped"));
    Ok(())
}

/// Each kind of thread-mode session is given its own stop threshold, under which `ctx_resolve`'s
/// parts are refused, as `threads.sh` sets them: a worker 10 minutes, a review 7.5, a cross-thread
/// chunk 7.5 and a cite gate 6. Its control: a session given another, or none, fails the check.
#[test]
fn each_thread_session_kind_is_given_its_stop_threshold() -> Result<()> {
    let h = Harness::new("thread-stop-thresholds")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let changed = json!({"record":"decisions/x.md","verdict":"changed","reason":"settled","evidence":["echo:C0EXAMPLE01/1"]});
    h.put(
        "answers",
        &json!([
            {"notes":[{"thread":"A","record":"decisions/other.md","pointer":"echo:C0EXAMPLE01/1","change":"update"}]},
            {"text":format!("review-verdict {changed}")},
            {},
            {}
        ]),
    )?;
    let out = h.run("run_thread_round 1 || :")?;
    let stops = std::fs::read_to_string(h.root.join("stops")).unwrap_or_default();
    let given: Vec<&str> = stops.lines().collect();
    for kind in [
        "trial-test.r1w1 10",
        "trial-test.r1v1 7.5",
        "trial-test.r1x 7.5",
        "trial-test.r1g 6",
    ] {
        ensure!(
            given.contains(&kind),
            "no session was started as {kind:?}: {given:?}\n{}",
            stderr(&out)
        );
    }
    Ok(())
}

/// A closed path may be a file: it is closed when the review user cannot read it, whatever the
/// directory above it lets that user list.
#[test]
fn a_closed_path_that_is_a_file_is_closed_unless_the_review_user_can_read_it() -> Result<()> {
    for (file_mode, reviewed) in [(0o600, true), (0o644, false)] {
        let h = Harness::new("review-closed-file")?;
        review_assignment(&h, &["decisions/x.md"])?;
        let closed = h.root.join("archive.tar");
        std::fs::write(&closed, "archive\n")?;
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(file_mode))?;
        let out =
            h.run("CTX_REVIEW_CLOSED_PATHS=\"$TEST_ROOT/archive.tar\"; run_thread_round 1")?;
        ensure!(out.status.success(), "{}", stderr(&out));
        assert_eq!(
            h.calls().contains("start trial-test.r1v1"),
            reviewed,
            "{file_mode:o}: {}",
            stderr(&out)
        );
    }
    Ok(())
}

/// A ledger line says what a worker made of a message, the record it found it in among them: a
/// verdict, which no session may read. The runner, as root, is the ledger's only reader, so each
/// file is written closed.
#[test]
fn the_disposition_ledger_is_written_closed_to_the_session_user() -> Result<()> {
    let h = Harness::new("review-ledger-closed")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let out = h.run("run_thread_round 1")?;
    ensure!(out.status.success(), "{}", stderr(&out));
    assert_eq!(mode(&h, "data/dispositions/w1.jsonl")?, 0o600);
    Ok(())
}

/// The run a failing gateway gives: a worker, then every review answered 529 (overloaded). One
/// review session starts, then no other in the run, and the record waits for the next run.
#[test]
fn an_api_that_stays_overloaded_gets_one_review_session_a_run() -> Result<()> {
    let h = Harness::new("review-overloaded-run")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let mut answers = vec![json!({})];
    answers.extend((0..12).map(|_| json!({"stop":"error","errorStatus":529,"text":""})));
    h.put("answers", &json!(answers))?;
    let out = h.run("replay_mode=true; run_threads")?;
    ensure!(out.status.success(), "{}", stderr(&out));
    let calls = h.calls();
    let reviews = calls
        .lines()
        .filter(|line| line.starts_with("start trial-test.r") && line.contains('v'))
        .count();
    assert_eq!(reviews, 1, "{calls}");
    assert!(
        stderr(&out).contains("1 review(s) still waiting at the end of the run"),
        "{}",
        stderr(&out)
    );
    Ok(())
}

/// A review-only round whose sessions gave no verdict ends the drain: no further round runs only
/// to review, and the record waits for the next run with its attempt counted.
#[test]
fn a_review_only_round_with_no_verdict_ends_the_drain() -> Result<()> {
    let h = Harness::new("review-drain-no-verdict")?;
    h.put("pending", &answer(&[], &[]))?;
    h.put(
        "data/agent-sessions/thread-state.json",
        &json!({
            "version":1,"handled":{},"failed":{},"notes":[],"review_waiting":[],
            "reviews":[{"record":"decisions/x.md","worker":"prior.r1w1","threads":["A"],"attempts":0}]
        }),
    )?;
    h.put(
        "data/agent-sessions/prior.r1w1.threads.json",
        &json!({"replay":true,"threads":[{"thread_key":"A","stored_messages":1}]}),
    )?;
    h.put("answers", &json!([{"text":"no verdict"}]))?;
    let out = h.run("replay_mode=true; run_threads")?;
    ensure!(out.status.success(), "{}", stderr(&out));
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(!calls.contains("start trial-test.r2v1"), "{calls}");
    assert!(
        stderr(&out)
            .contains("the review-only round got no verdict; no further review-only round starts"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        field(
            &h.get("data/agent-sessions/thread-state.json")?,
            "/reviews/0/attempts"
        )?,
        &json!(1)
    );
    Ok(())
}

/// A state with `records` waiting for review, all from one earlier worker whose assignment holds
/// thread A.
fn waiting_reviews(h: &Harness, records: &[&str]) -> Result<()> {
    let reviews: Vec<_> = records
        .iter()
        .map(|record| json!({"record":record,"worker":"prior.r1w1","threads":["A"],"attempts":0}))
        .collect();
    h.put(
        "data/agent-sessions/thread-state.json",
        &json!({"version":1,"handled":{},"failed":{},"notes":[],"review_waiting":[],"reviews":reviews}),
    )?;
    h.put(
        "data/agent-sessions/prior.r1w1.threads.json",
        &json!({"replay":true,"threads":[{"thread_key":"A","stored_messages":1}]}),
    )
}

/// The leading whole number of the line of runner file `file` that begins with `prefix`.
fn runner_number(file: &str, prefix: &str) -> Result<usize> {
    let text = crate::fixtures::runner(file)?;
    let rest = text
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(prefix))
        .with_context(|| format!("runner/{file} has no line beginning {prefix:?}"))?;
    rest.chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .with_context(|| format!("runner/{file}: no number after {prefix:?}"))
}

/// What `ctx` says on standard error when it sends a request as session `name`, to a server that
/// is not there.
fn ctx_request_as(name: &str) -> Result<String> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["record", "rm", "--", "decisions/x.md"])
        .env_remove("CTX_MEMORY")
        .env("CTX_SERVER", "http://127.0.0.1:9")
        .env("CTX_SESSION", name)
        .output()?;
    Ok(stderr(&out))
}

/// The longest name the runner gives a session, an execution name of the most characters
/// `run-cycle.sh` takes, at attempt 99, in round `LAST_ROUND` and review session
/// `MAX_ROUND_REVIEWS`, is one `ctx` sends as the session's id. One character more is not.
#[test]
fn the_longest_session_name_fits_a_session_id() -> Result<()> {
    let execution = "a".repeat(runner_number("run-cycle.sh", "[ \"${#execution}\" -le ")?);
    let last_round = runner_number("lib/threads.sh", "LAST_ROUND=")?;
    let last_review = runner_number("lib/threads.sh", "MAX_ROUND_REVIEWS=")?;
    let longest = format!("{execution}.a99.r{last_round}v{last_review}");
    assert_eq!(
        crate::fixtures::contract_value(&format!(
            "{} | session_name({})",
            json!(longest),
            json!(execution)
        ))?,
        "true"
    );
    let sent = ctx_request_as(&longest)?;
    ensure!(
        !sent.contains("is not sent to the server as this session's id"),
        "{} characters: {sent}",
        longest.len()
    );
    let unsent = ctx_request_as(&format!("{longest}0"))?;
    ensure!(
        unsent.contains("CTX_SESSION is not sent to the server as this session's id"),
        "the control, one character longer, was sent as the session's id: {unsent}"
    );
    Ok(())
}

/// A round starts review sessions up to `MAX_ROUND_REVIEWS`, so that each one's name fits a
/// session id; the records past them wait for a later round with no attempt counted, and the log
/// says so.
#[test]
fn reviews_past_a_rounds_last_session_number_wait() -> Result<()> {
    let h = Harness::new("review-session-number-limit")?;
    h.put("pending", &answer(&[], &[]))?;
    waiting_reviews(&h, &["decisions/a.md", "decisions/b.md", "decisions/c.md"])?;
    let out = h.run("MAX_ROUND_REVIEWS=2; REVIEW_RECORDS_PER_SESSION=1; run_thread_round 1")?;
    ensure!(out.status.success(), "{}", stderr(&out));
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(calls.contains("start trial-test.r1v2"), "{calls}");
    assert!(!calls.contains("start trial-test.r1v3"), "{calls}");
    assert!(
        stderr(&out).contains(
            "round 1: 1 review session(s) past v2 would not fit a session id; their records wait for a later round"
        ),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        field(&h.get("data/agent-sessions/thread-state.json")?, "/reviews")?,
        &json!([{"record":"decisions/c.md","worker":"prior.r1w1","threads":["A"],"attempts":0}])
    );
    Ok(())
}

/// A run starts no round after `LAST_ROUND`, so that each session's name fits a session id,
/// though reviews still wait: they are for the next run.
#[test]
fn a_run_starts_no_round_after_its_last() -> Result<()> {
    let h = Harness::new("review-last-round")?;
    waiting_reviews(&h, &["decisions/a.md", "decisions/b.md"])?;
    let out = h.run(
        "LAST_ROUND=1; MAX_ROUND_REVIEWS=1; REVIEW_RECORDS_PER_SESSION=1; replay_mode=true; run_threads",
    )?;
    ensure!(out.status.success(), "{}", stderr(&out));
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(!calls.contains("start trial-test.r2"), "{calls}");
    let log = stderr(&out);
    assert!(
        log.contains("round 1 is the last a run's session names leave room for; no new round"),
        "{log}"
    );
    assert!(
        log.contains("1 review(s) still waiting at the end of the run"),
        "{log}"
    );
    Ok(())
}

/// What starting a session named `name` with `start_session` (the runner's function, or `function`
/// in its place) leaves: the start's output, whether the session's program ran, and what `ctx`
/// said on standard error when that program sent a request as the session.
fn start_session_named(
    root: &std::path::Path,
    function: &str,
    name: &str,
) -> Result<(std::process::Output, bool, String)> {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(root.join("agent-sessions"))?;
    // The session's program in setpriv's place: it notes that it ran and sends one request as
    // the session, to a server that is not there.
    crate::fixtures::write_executable(
        &bin.join("setpriv"),
        "#!/bin/sh\n: > \"$STUB_ROOT/ran\"\n\
         env -u CTX_MEMORY CTX_SERVER=http://127.0.0.1:9 \"$TEST_CTX_BIN\" record rm -- decisions/x.md 2> \"$STUB_ROOT/ctx-stderr\" || :\n",
    )?;
    let script = format!(
        "{function}\n{}\n{}\nsummarize_events() {{ cat >/dev/null; }}\nterminate_sessions() {{ :; }}\nseal_opened_sessions() {{ :; }}\nseal_session() {{ :; }}\n\
         AGENT_USER=$(id -un)\nagent_group=$(id -g)\nrunner_root=/nonexistent\nCTX_MODEL=example/model\n\
         start_session \"$STUB_ROOT/agent-sessions/$1\" 1 prompt && wait_sessions\n",
        crate::fixtures::script_function("wait_session_process")?,
        crate::fixtures::script_function("wait_sessions")?,
    );
    let out = std::process::Command::new("sh")
        .args(["-eu", "-c"])
        .arg(&script)
        .args(["sh", name])
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("STUB_ROOT", root)
        .env("TEST_CTX_BIN", env!("CARGO_BIN_EXE_ctx"))
        .output()?;
    let ran = root.join("ran").exists();
    let said = std::fs::read_to_string(root.join("ctx-stderr")).unwrap_or_default();
    Ok((out, ran, said))
}

/// `start_session` starts nothing for a name longer than the 128 characters a session id holds,
/// and says so: ctx would send that session's requests and commits under no session id. The
/// control starts the same name with the limit in the refusal raised past it, and its request
/// goes with no id.
#[test]
fn a_session_name_longer_than_a_session_id_starts_nothing() -> Result<()> {
    let function = crate::fixtures::script_function("start_session")?;
    let limit = "[ \"${#start_name}\" -gt 128 ]";
    ensure!(
        function.contains(limit),
        "start_session no longer holds the limit this test raises: {function}"
    );
    let name = "a".repeat(129);
    let refused_root = crate::fixtures::scratch("session-name-refused")?;
    let refused = start_session_named(&refused_root, &function, &name);
    let started_root = crate::fixtures::scratch("session-name-control")?;
    let started = start_session_named(
        &started_root,
        &function.replace(limit, "[ \"${#start_name}\" -gt 100000 ]"),
        &name,
    );
    let refused_dir = refused_root.join("agent-sessions").join(&name).exists();
    crate::fixtures::remove_scratch(&refused_root)?;
    crate::fixtures::remove_scratch(&started_root)?;
    let (out, ran, _) = refused?;
    ensure!(
        !out.status.success() && !ran && !refused_dir,
        "a 129-character name started a session (exit {}, ran {ran}, directory {refused_dir}): {}",
        out.status,
        stderr(&out)
    );
    // The refusal names the session and its length, whatever its wording.
    let said = stderr(&out);
    assert!(said.contains(&name) && said.contains("129"), "{said}");
    let (out, ran, said) = started?;
    ensure!(
        out.status.success() && ran,
        "the control did not start its session (exit {}): {}",
        out.status,
        stderr(&out)
    );
    ensure!(
        said.contains("CTX_SESSION is not sent to the server as this session's id"),
        "the control's session sent its request with an id: {said}"
    );
    Ok(())
}

/// The runner's own scan, its find and grep, run as this test user standing in for `ctx-agent`
/// over a tree that is all that user's and readable: a verdict line is found whatever space comes
/// before its `{`, as the parser reads it then too, and prose that names verdict lines is not.
#[test]
fn the_runners_own_scan_finds_a_verdict_line() -> Result<()> {
    let mut wrong = Vec::new();
    for (label, text, found) in [
        (
            "one-space",
            "record-review {\"verdict\":\"unchanged\"}\n",
            true,
        ),
        (
            "two-spaces",
            "record-review  {\"verdict\":\"unchanged\"}\n",
            true,
        ),
        ("tab", "record-review \t{\"verdict\":\"unchanged\"}\n", true),
        ("prose", "A worker prints record-review lines.\n", false),
    ] {
        let h = Harness::new(&format!("review-own-scan-{label}"))?;
        std::fs::create_dir_all(h.root.join("home/notes"))?;
        std::fs::write(h.root.join("home/notes/kept.txt"), text)?;
        let out = h.run(
            "as_agent_user() { \"$@\"; }\nAGENT_USER=$(id -un)\nround=1\nreview_isolation_check",
        )?;
        let log = stderr(&out);
        let stopped = !out.status.success()
            && log.contains("kept.txt")
            && log.contains("holds a worker's record-review line");
        if stopped != found || (!found && !out.status.success()) {
            wrong.push(format!("{label}: {log}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// omp keeps its database and logs in the run-time directories under `XDG_DATA_HOME`,
/// `XDG_STATE_HOME` and `XDG_CACHE_HOME`, which sessions can write, so the scan reads them too.
#[test]
fn a_verdict_in_omps_run_time_directories_stops_the_review() -> Result<()> {
    let mut missed = Vec::new();
    for variable in ["XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"] {
        let h = Harness::new(&format!("review-scan-{}", variable.to_lowercase()))?;
        let out = h.run(&format!(
            "mkdir -p \"${variable}/omp/logs\"\nprintf '%s\\n' 'record-review {{}}' > \"${variable}/omp/logs/session.log\"\nround=1\nreview_isolation_check"
        ))?;
        let log = stderr(&out);
        if out.status.success() || !log.contains("omp/logs/session.log") {
            missed.push(format!("{variable}: {log}"));
        }
    }
    assert!(missed.is_empty(), "{missed:#?}");
    Ok(())
}

/// Stand-ins for the scan's grep and, when `find_says` is set, its find, in `racebin` under the
/// harness root, first on the round's `PATH`, each running the real program under its own name
/// (the rest of `PATH`), as the scan runs it. The grep deletes a listed file named
/// `vanishing.txt` and shuts one named `shut.txt` before it reads them, as another process could
/// between find listing a file and grep opening it; given `silent.txt` it exits 2 saying nothing,
/// and given `odd.txt` it exits 3 saying nothing. The find, after the real one, says
/// `find_says` of a file under the review user's home, as find does when a file it read from a
/// directory is gone before it looks at it.
fn racing_scan(h: &Harness, find_says: Option<&str>) -> Result<()> {
    let bin = h.root.join("racebin");
    std::fs::create_dir_all(&bin)?;
    crate::fixtures::write_executable(
        &bin.join("grep"),
        "#!/bin/sh\nfor arg do\n  case \"$arg\" in\n  */vanishing.txt) rm -f \"$arg\" ;;\n  */shut.txt) [ ! -e \"$arg\" ] || chmod 000 \"$arg\" ;;\n  */silent.txt) exit 2 ;;\n  */odd.txt) exit 3 ;;\n  esac\ndone\nPATH=\"${PATH#*/racebin:}\"\nexec grep \"$@\"\n",
    )?;
    if let Some(says) = find_says {
        crate::fixtures::write_executable(
            &bin.join("find"),
            &format!(
                "#!/bin/sh\nPATH=\"${{PATH#*/racebin:}}\"\nfind \"$@\"; status=$?\ncase \"$1\" in */home) echo \"find: '$1/notes/gone.txt': {says}\" >&2; [ \"$status\" -ne 0 ] || status=1 ;; esac\nexit \"$status\"\n"
            ),
        )?;
    }
    Ok(())
}

/// A file the scan listed that is gone when grep opens it is absent, as find counts a file gone
/// before it reads it, so the round's review starts. The scan runs the runner's own find and grep
/// as this test user standing in for `ctx-agent`. Any other error of grep's or find's still stops
/// the review, and so does a verdict in a file beside the one that went.
#[test]
fn a_file_gone_before_the_scan_reads_it_leaves_the_review_running() -> Result<()> {
    let mut wrong = Vec::new();
    for (case, files, find_says, reviewed, refusal) in [
        ("grep-gone", &["vanishing.txt"][..], None, true, ""),
        (
            "find-gone",
            &[][..],
            Some("No such file or directory"),
            true,
            "",
        ),
        (
            "verdict-beside-gone",
            &["vanishing.txt", "kept.txt"][..],
            None,
            false,
            "kept.txt holds a worker's record-review line",
        ),
        (
            "grep-shut",
            &["shut.txt"][..],
            None,
            false,
            "shut.txt: Permission denied",
        ),
        (
            "grep-silent",
            &["silent.txt"][..],
            None,
            false,
            "grep exited 2",
        ),
        (
            "grep-odd-status",
            &["odd.txt"][..],
            None,
            false,
            "grep exited 3",
        ),
        (
            "find-error",
            &[][..],
            Some("Input/output error"),
            false,
            "Input/output error",
        ),
    ] {
        let h = Harness::new(&format!("review-scan-race-{case}"))?;
        h.put("pending", &answer(&[], &[]))?;
        waiting_reviews(&h, &["decisions/a.md"])?;
        let notes = h.root.join("home/notes");
        std::fs::create_dir_all(&notes)?;
        for file in files {
            let text = if *file == "kept.txt" {
                "record-review {\"verdict\":\"unchanged\"}\n"
            } else {
                "A note.\n"
            };
            std::fs::write(notes.join(file), text)?;
        }
        racing_scan(&h, find_says)?;
        let out = h.run(
            r#"as_agent_user() {
    case "${1-} ${2-}" in
    '/usr/bin/test -w') return 1 ;;
    *) "$@" ;;
    esac
}
AGENT_USER=$(id -un)
PATH="$TEST_ROOT/racebin:$PATH"
run_thread_round 1"#,
        )?;
        let log = stderr(&out);
        let started = h.calls().contains("start trial-test.r1v1");
        let refused = log.contains("no review this round");
        if !out.status.success()
            || started != reviewed
            || refused == reviewed
            || (!reviewed && !log.contains(refusal))
        {
            wrong.push(format!("{case}: started {started}: {log}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// A closed path that is gone when the scan reads its owner stops the review, as one that is gone
/// before the scan looks does: the deployment names it, so it must be there and closed. The
/// control, the same path left in place, lets the review start.
#[test]
fn a_closed_path_gone_before_its_owner_is_read_stops_the_review() -> Result<()> {
    for (goes, reviewed) in [(true, false), (false, true)] {
        let h = Harness::new("review-closed-gone")?;
        review_assignment(&h, &["decisions/x.md"])?;
        let closed = h.root.join("archive");
        std::fs::create_dir(&closed)?;
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700))?;
        let vanish = if goes {
            "stat() { [ \"${4-}\" != \"$TEST_ROOT/archive\" ] || rmdir \"$4\"; command stat \"$@\"; }\n"
        } else {
            ""
        };
        let out = h.run(&format!(
            "{vanish}CTX_REVIEW_CLOSED_PATHS=\"$TEST_ROOT/archive\"; run_thread_round 1"
        ))?;
        ensure!(out.status.success(), "{}", stderr(&out));
        assert_eq!(
            h.calls().contains("start trial-test.r1v1"),
            reviewed,
            "goes {goes}: {}",
            stderr(&out)
        );
        if goes {
            assert!(
                stderr(&out).contains(&format!(
                    "closed path {} does not exist; no review this round",
                    closed.display()
                )),
                "{}",
                stderr(&out)
            );
        }
    }
    Ok(())
}
