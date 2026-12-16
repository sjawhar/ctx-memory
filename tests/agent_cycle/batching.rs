//! The batching gate: an ingest cycle starts its session only once the oldest waiting message is
//! `CTX_BATCH_MIN_AGE_SECONDS` old, so one session handles what several short cycles would have,
//! each of which pays a session's fixed cost. A younger backlog starts nothing and exits 0, after
//! its backlog line; an age the pending answer does not give starts a session, as before; and
//! with the minimum unset the runner batches nothing.

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::filesystem::{assert_refused, CycleRig};
use crate::fixtures::write_executable;

/// The minimum the deployment sets: 45 minutes.
const MINIMUM: &str = "2700";

/// What `date +%s` answers in these cycles, so the age the runner reads is the age a test gives.
const CLOCK: i64 = 1_797_041_880;

/// The start of the refusal of a malformed minimum.
const MALFORMED: &str = "CTX_BATCH_MIN_AGE_SECONDS, when it is set, must be a whole number of seconds from 0 to 86400, written without a leading zero";

/// Pending window `w1` with `messages` new messages, which ended `age` seconds before [`CLOCK`];
/// `None` gives it no `window_end`, so its age is unknown.
fn window(age: Option<i64>, messages: usize) -> Result<Value> {
    let pointers: Vec<String> = (1..=messages)
        .map(|n| format!("echo:C0EXAMPLE01/w1.{n}"))
        .collect();
    let mut window = json!({
        "window": "w1", "dir": "windows/w1", "status": "ok", "new_messages": messages,
        "listed_messages": messages, "listed_pointers": pointers
    });
    if let (Some(age), Some(fields)) = (age, window.as_object_mut()) {
        let end = chrono::DateTime::from_timestamp(CLOCK - age, 0)
            .context("the window end is out of range")?
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        fields.insert("window_end".to_owned(), json!(end));
    }
    Ok(window)
}

/// A `ctx pending --json` answer listing `windows`.
fn pending(windows: &[Value]) -> String {
    json!({
        "version": 1, "command": "pending",
        "data": {"marker": {"version": 1, "window": null}, "windows": windows, "later_windows": 0}
    })
    .to_string()
}

/// A `ctx pending --json` answer whose one window lists one new message `age` seconds old.
fn pending_aged(age: Option<i64>) -> Result<String> {
    Ok(pending(&[window(age, 1)?]))
}

/// What one cycle did.
struct Cycle {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
    /// Each `ctx` call the cycle made past its protocol check and its lease, one line each.
    calls: Vec<String>,
    /// The roles whose lease the cycle took, one line each.
    leases: String,
    omp_started: bool,
    /// Whether the cycle made its own transcript directory, which it does only past the gate, on
    /// its way to a session.
    session_dir: bool,
}

impl Cycle {
    /// The `run-cycle: batching:` lines the cycle wrote.
    fn batching_lines(&self) -> Vec<&str> {
        self.stdout
            .lines()
            .chain(self.stderr.lines())
            .filter(|line| line.starts_with("run-cycle: batching:"))
            .collect()
    }

    /// Whether the cycle wrote `backlog` on standard error and went on past the gate to its
    /// session, with no batching line.
    fn went_on_to_its_session(&self, backlog: &str) -> bool {
        self.stderr.contains(backlog)
            && self.batching_lines().is_empty()
            && self.omp_started
            && self
                .stdout
                .contains("1 pending window(s); starting the ingest session as ctx-agent")
    }

    /// Whether the cycle held its windows back: `backlog`, then the batching line for `age`, on
    /// standard error and nothing else of the kind, exit 0, no session, no transcript directory,
    /// no `ctx` call past the server's first read and the pending read `pending_call`, and the
    /// ingest lease taken.
    fn batched(&self, backlog: &str, age: i64, pending_call: &str) -> bool {
        let batching = format!(
            "run-cycle: batching: oldest waiting message {age} s old, under {MINIMUM} s; no session\n"
        );
        self.status.success()
            && self.stderr.contains(&format!("{backlog}\n{batching}"))
            && self.batching_lines().len() == 1
            && !self.omp_started
            && !self.stdout.contains("starting the ingest session")
            && !self.session_dir
            && self.calls == ["marker show --json", pending_call]
            && self.leases == "ingest\n"
    }
}

/// Runs the whole runner, through its session, with `args`, on the answer `ctx pending` gives,
/// with `env` added to the job's environment, after `setup` on the rig.
fn cycle_after(
    label: &str,
    pending: &str,
    env: &[(&str, &str)],
    args: &[&str],
    setup: impl FnOnce(&CycleRig) -> Result<()>,
) -> Result<Cycle> {
    let rig = CycleRig::new(label)?;
    rig.pretend_root()?;
    write_executable(
        &rig.bin.join("date"),
        &format!(
            "#!/bin/sh\nif [ \"$*\" = +%s ]; then echo {CLOCK}; else exec /usr/bin/date \"$@\"; fi\n"
        ),
    )?;
    setup(&rig)?;
    let calls = rig.root.join("ctx-calls");
    let ctx = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n\
         *pending*) printf '%s\\n' '{pending}' ;;\n\
         *) printf '%s\\n' '{{\"ok\":true}}' ;;\nesac\n",
        calls.display()
    );
    let omp = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
        rig.omp_log.display()
    );
    let out = rig.session_command(&ctx, &omp, env)?.args(args).output()?;
    let cycle = Cycle {
        status: out.status,
        stdout: String::from_utf8(out.stdout)?,
        stderr: String::from_utf8(out.stderr)?,
        calls: std::fs::read_to_string(&calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
        leases: std::fs::read_to_string(rig.root.join("lease-roles")).unwrap_or_default(),
        omp_started: rig.omp_started(),
        session_dir: rig.data.join("agent-sessions/ctx-agent-test-1").exists(),
    };
    rig.remove()?;
    Ok(cycle)
}

/// [`cycle_after`] with nothing set up.
fn cycle(label: &str, pending: &str, env: &[(&str, &str)], args: &[&str]) -> Result<Cycle> {
    cycle_after(label, pending, env, args, |_| Ok(()))
}

/// Leaves one review waiting in the thread state, as an earlier thread-mode run leaves it.
fn a_review_waits(rig: &CycleRig) -> Result<()> {
    let sessions = rig.data.join("agent-sessions");
    std::fs::create_dir_all(&sessions)?;
    std::fs::write(
        sessions.join("thread-state.json"),
        json!({
            "version":1, "handled":{}, "failed":{}, "notes":[], "review_waiting":[],
            "reviews":[{"record":"decisions/x.md","worker":"earlier.r1w1","threads":["A"],"attempts":0}]
        })
        .to_string(),
    )?;
    Ok(())
}

/// The pending read's arguments in `mode`.
fn pending_call(mode: &str) -> &'static str {
    if mode == "threads" {
        "pending --json --threads"
    } else {
        "pending --json"
    }
}

/// A backlog whose oldest message is 600 s old, under the 2,700 s minimum, starts no session, in
/// either mode: the cycle writes its backlog line, then the batching line with the same age, and
/// exits 0. It takes the ingest lease, as every cycle does before it reads what is pending, and
/// makes nothing on the share: no transcript directory, and no `ctx` call past the server's first
/// read and the pending read, so no marker moves. 2,699 s, a second under the minimum, batches
/// too.
#[test]
fn a_backlog_younger_than_the_minimum_starts_no_session() -> Result<()> {
    for (mode, age) in [("windows", 600), ("threads", 600), ("windows", 2699)] {
        let run = cycle(
            "batching-young",
            &pending_aged(Some(age))?,
            &[
                ("CTX_BATCH_MIN_AGE_SECONDS", MINIMUM),
                ("CTX_INGEST_MODE", mode),
            ],
            &[],
        )?;
        ensure!(
            run.batched(
                &format!("run-cycle: backlog: oldest waiting message in window w1; 1 listed message(s) in 1 window(s), 0 later window(s); {age} s old"),
                age,
                pending_call(mode)
            ),
            "{mode} mode, {age} s: calls {:?}, leases {:?}, session directory {}: {}\n{}",
            run.calls,
            run.leases,
            run.session_dir,
            run.stdout,
            run.stderr
        );
    }
    Ok(())
}

/// Pending windows that hold no message have nothing to batch and nothing a session must read:
/// the backlog reads 0, under the minimum, and the cycle starts no session; the windows pass with
/// the session that a later message starts. So does a thread-mode cycle with no review waiting.
#[test]
fn empty_windows_wait_for_a_message() -> Result<()> {
    for mode in ["windows", "threads"] {
        let run = cycle(
            "batching-empty",
            &pending(&[window(Some(600), 0)?]),
            &[
                ("CTX_BATCH_MIN_AGE_SECONDS", MINIMUM),
                ("CTX_INGEST_MODE", mode),
            ],
            &[],
        )?;
        ensure!(
            run.batched(
                "run-cycle: backlog: no message waits; 0 s old",
                0,
                pending_call(mode)
            ),
            "{mode} mode: calls {:?}: {}\n{}",
            run.calls,
            run.stdout,
            run.stderr
        );
    }
    Ok(())
}

/// At or past the minimum, a session starts: 2,800 s, and 2,700 s itself, since only "under"
/// batches.
#[test]
fn a_backlog_at_or_past_the_minimum_starts_a_session() -> Result<()> {
    for age in [2800, 2700] {
        let run = cycle(
            "batching-old",
            &pending_aged(Some(age))?,
            &[("CTX_BATCH_MIN_AGE_SECONDS", MINIMUM)],
            &[],
        )?;
        ensure!(
            run.went_on_to_its_session(&format!("; {age} s old\n")),
            "{age} s: {}\n{}",
            run.stdout,
            run.stderr
        );
    }
    Ok(())
}

/// The control: the same 600 s backlog that batches under the minimum starts a session with the
/// minimum unset, and with it set to 0, so the default keeps the cycle as it was.
#[test]
fn with_no_minimum_a_young_backlog_starts_a_session() -> Result<()> {
    for env in [&[][..], &[("CTX_BATCH_MIN_AGE_SECONDS", "0")][..]] {
        let run = cycle("batching-unset", &pending_aged(Some(600))?, env, &[])?;
        ensure!(
            run.went_on_to_its_session("; 600 s old\n"),
            "{env:?}: {}\n{}",
            run.stdout,
            run.stderr
        );
    }
    Ok(())
}

/// An age the pending answer does not give is unknown, and an unknown age starts a session: the
/// gate holds back only a backlog it knows to be young.
#[test]
fn an_unknown_age_starts_a_session() -> Result<()> {
    let run = cycle(
        "batching-unknown",
        &pending_aged(None)?,
        &[("CTX_BATCH_MIN_AGE_SECONDS", MINIMUM)],
        &[],
    )?;
    ensure!(
        run.went_on_to_its_session(
            "run-cycle: backlog: unknown: the pending answer gives no readable window_end\n"
        ),
        "{}\n{}",
        run.stdout,
        run.stderr
    );
    Ok(())
}

/// An operator's release of a thread is not a cycle's session, so a young backlog does not hold it
/// back: it goes on past the gate to its own work.
#[test]
fn a_release_is_not_batched() -> Result<()> {
    let run = cycle(
        "batching-release",
        &pending_aged(Some(600))?,
        &[("CTX_BATCH_MIN_AGE_SECONDS", MINIMUM)],
        &["release", "echo:C0EXAMPLE01", "nothing-new"],
    )?;
    ensure!(
        run.stderr.contains("; 600 s old\n") && run.batching_lines().is_empty() && run.session_dir,
        "the release stopped at the batching gate: {}\n{}",
        run.stdout,
        run.stderr
    );
    Ok(())
}

/// A thread-mode cycle in which no message waits drains the reviews earlier runs left waiting. No
/// message's age measures that work, so the gate does not hold it back, whether no window is
/// pending or only windows that hold no message are.
#[test]
fn a_thread_cycle_with_reviews_and_no_message_is_not_batched() -> Result<()> {
    for (label, windows) in [
        ("no window", Vec::new()),
        ("an empty window", vec![window(Some(600), 0)?]),
    ] {
        let run = cycle_after(
            "batching-review-only",
            &pending(&windows),
            &[
                ("CTX_INGEST_MODE", "threads"),
                ("CTX_BATCH_MIN_AGE_SECONDS", MINIMUM),
            ],
            &[],
            a_review_waits,
        )?;
        ensure!(
            run.stderr
                .contains("run-cycle: backlog: no message waits; 0 s old\n")
                && run.batching_lines().is_empty()
                && !run.stdout.contains("nothing to ingest")
                && run.session_dir,
            "{label}: the review-only cycle did not go on to its rounds: {}\n{}",
            run.stdout,
            run.stderr
        );
    }
    Ok(())
}

/// With a young message waiting, waiting reviews do not start a session of their own: they drain
/// in the session the batch starts.
#[test]
fn a_young_message_holds_back_waiting_reviews_too() -> Result<()> {
    let run = cycle_after(
        "batching-reviews-young",
        &pending_aged(Some(600))?,
        &[
            ("CTX_INGEST_MODE", "threads"),
            ("CTX_BATCH_MIN_AGE_SECONDS", MINIMUM),
        ],
        &[],
        a_review_waits,
    )?;
    ensure!(
        run.batched(
            "run-cycle: backlog: oldest waiting message in window w1; 1 listed message(s) in 1 window(s), 0 later window(s); 600 s old",
            600,
            "pending --json --threads"
        ),
        "calls {:?}: {}\n{}",
        run.calls,
        run.stdout,
        run.stderr
    );
    Ok(())
}

/// A minimum that is not a whole number of seconds from 0 to 86,400, written without a leading
/// zero, refuses the cycle with a line naming the variable, before it takes the lease, rather
/// than batching by a number nobody meant or not batching at all. The control: in the same rig,
/// well-formed minimums of every length the pattern takes, up to the largest, are not refused.
#[test]
fn a_malformed_minimum_refuses_the_cycle() -> Result<()> {
    let rig = CycleRig::new("batching-malformed")?;
    rig.pretend_root()?;
    rig.nothing_pending()?;
    let result = (|| {
        for value in [
            "", "abc", "-1", "2700s", " 2700", "2700 ", "0600", "00", "1e3", "86401", "100000",
            "45m",
        ] {
            let out = rig
                .command()?
                .env("CTX_BATCH_MIN_AGE_SECONDS", value)
                .output()?;
            assert_refused(&rig, &out, MALFORMED)
                .with_context(|| format!("CTX_BATCH_MIN_AGE_SECONDS={value:?}"))?;
            ensure!(
                !rig.root.join("lease-roles").exists(),
                "CTX_BATCH_MIN_AGE_SECONDS={value:?}: the cycle took its lease before it refused"
            );
        }
        for value in ["0", "1", "45", "600", "2700", "86400"] {
            let out = rig
                .command()?
                .env("CTX_BATCH_MIN_AGE_SECONDS", value)
                .output()?;
            ensure!(
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout)
                        .contains("run-cycle: no pending windows; nothing to ingest"),
                "control: CTX_BATCH_MIN_AGE_SECONDS={value:?} did not run the cycle: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    })();
    rig.remove()?;
    result
}
