//! Thread ingest's runner contract, exercised through the actual shell functions with the
//! thread runner's harness (`super::harness`), whose stand-in `ctx` stores entries independently
//! per thread and records marker moves.

use std::process::Command;

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use super::harness::{preamble, Harness, W1};
use crate::fixtures::{remove_scratch, scratch};

const W2: &str = "20261030T121500Z-0000";
const A: &str = "echo:A";
const B: &str = "echo:B";
const C: &str = "echo:C";
const D: &str = "echo:D";

#[test]
fn marker_waits_when_only_one_of_two_threads_is_covered() -> Result<()> {
    let h = Harness::new("extract-marker", &[A, B], &json!({(B):"held"}))?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(h.lines("moves").is_empty(), "{:?}", h.lines("moves"));
    assert_eq!(h.lines("calls").len(), 2);
    Ok(())
}

#[test]
fn a_held_thread_holds_its_window_until_release() -> Result<()> {
    let h = Harness::new("extract-release", &[A], &json!({(A):"held"}))?;
    let out =
        h.succeeded("run_threads || :; release_thread 'echo:A' 'operator checked'; run_threads")?;
    assert_eq!(h.lines("releases"), vec![A]);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    assert!(
        out.contains("run-cycle: the session was stopped by a model refusal:"),
        "{out}"
    );
    Ok(())
}

/// A held thread's human lines carry text the model chose, such as the pointer of a refused
/// answer, which can end the way a summary line names its window. The runner takes coverage only
/// from the thread's last `message_end` line, whose `covered_through` is null for a held thread,
/// so the window waits and the runner reads the thread's entry instead.
#[test]
fn a_held_line_that_ends_in_a_window_moves_no_marker() -> Result<()> {
    let h = Harness::new(
        "extract-crafted-pointer",
        &[A],
        &json!({(A): "held-crafted"}),
    )?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(h.lines("moves"), Vec::<String>::new(), "{out:?}");
    assert_eq!(h.lines("unit-reads"), vec![A], "{out:?}");
    Ok(())
}

/// A thread held before any model call prints no `message_end` line, only its human lines. The
/// runner then reads the thread's entry, once, and the window waits.
#[test]
fn a_thread_held_before_any_call_is_read_once_and_waits() -> Result<()> {
    let h = Harness::new("extract-held-early", &[A], &json!({(A): "held-early"}))?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(h.lines("moves"), Vec::<String>::new(), "{out:?}");
    assert_eq!(h.lines("unit-reads"), vec![A], "{out:?}");
    Ok(())
}

/// A model can refuse without a stop-details object; the refusal alert must still get its line.
#[test]
fn a_refusal_without_details_prints_the_refusal_line() -> Result<()> {
    let h = Harness::new(
        "extract-refusal-no-details",
        &[A],
        &json!({(A):"held-no-details"}),
    )?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8(out.stdout)?;
    assert!(
        text.contains("run-cycle: the session was stopped by a model refusal: runner-test.t1"),
        "{text}"
    );
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    Ok(())
}

/// A thread held on one cycle is tried again on the next; the new entry lets its window pass.
#[test]
fn a_held_thread_can_recover_on_the_next_cycle() -> Result<()> {
    let h = Harness::new("extract-recovery", &[A], &json!({(A):"held"}))?;
    let first = h.run("run_threads")?;
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    std::fs::write(h.root.join("outcomes"), json!({(A):"written"}).to_string())?;
    let second = h.run("run_threads")?;
    assert!(second.status.success(), "{second:?}");
    assert_eq!(h.lines("calls"), vec![A, A]);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

#[test]
fn a_filtered_thread_passes_its_window() -> Result<()> {
    let h = Harness::new("extract-filtered", &[A], &json!({(A):"filtered"}))?;
    h.succeeded("run_threads")?;
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

#[test]
fn four_workers_run_at_once_and_each_thread_goes_to_one_worker() -> Result<()> {
    let h = Harness::new("extract-workers", &[A, B, C, D], &json!({}))?;
    std::fs::write(h.root.join("barrier"), "")?;
    h.succeeded("run_threads")?;
    let mut calls = h.lines("calls");
    calls.sort();
    assert_eq!(calls, vec![A, B, C, D]);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

/// Threads whose extracts find nothing changed still pass their window. That such an extract asks
/// no model is `ctx extract`'s, which the `extract` tests' runner flow checks against the server.
#[test]
fn unchanged_threads_move_the_marker() -> Result<()> {
    let h = Harness::new(
        "extract-unchanged",
        &[A, B],
        &json!({(A):"unchanged", (B):"unchanged"}),
    )?;
    h.succeeded("run_threads")?;
    assert_eq!(h.lines("calls").len(), 2);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

/// A thread whose entry covers only an earlier window holds every later window it has a message
/// in: A has messages in W1 and W2 and its entry covers only W1, as when its unit was cut to fit
/// the token cap, so the marker passes W1 and stops before W2, though B, W2's other thread,
/// covers W2. Control, in the same test: with A covering W2 too, the marker passes W2.
#[test]
fn a_thread_covered_through_an_earlier_window_holds_its_later_window() -> Result<()> {
    for (a_covers, moves) in [
        (W1, vec![format!("advance {W1}")]),
        (W2, vec![format!("advance {W2}")]),
    ] {
        let h = Harness::new("extract-partial-cover", &[], &json!({}))?;
        h.pending(&json!({"data":{
            "windows":[{"window":W1,"listed_pointers":[format!("{A}/1")]},
                       {"window":W2,"listed_pointers":[format!("{A}/2"),format!("{B}/1")]}],
            "threads":[{"thread_key":A,"new_pointers":[format!("{A}/1"),format!("{A}/2")],"windows":[W1,W2]},
                       {"thread_key":B,"new_pointers":[format!("{B}/1")],"windows":[W2]}]
        }}))?;
        h.covered_through(A, Some(a_covers))?;
        h.covered_through(B, Some(W2))?;
        h.succeeded("run_threads")?;
        let mut calls = h.lines("calls");
        calls.sort();
        assert_eq!(calls, vec![A, B], "A covers {a_covers}");
        assert_eq!(h.lines("moves"), moves, "A covers {a_covers}");
    }
    Ok(())
}

/// A thread whose last `message_end` line names no window is read from the server, and a read that
/// fails covers nothing, whatever it printed, so the thread's window waits and the runner says
/// why. That line names no window when the extract wrote its entry but named its window only in
/// the human summary line (`uncovered`), which the runner does not read, and when the extract
/// failed; the failed one's entry is an earlier cycle's. Controls, in the same test: each read
/// succeeding lets the window pass, and a thread whose unit covers no window, so its extract
/// writes no entry, holds the window with a read that succeeded.
#[test]
fn a_thread_whose_ledger_read_fails_holds_its_window() -> Result<()> {
    let waits = "run-cycle: could not read the ledger for echo:B; its windows wait";
    for (outcome, read_fails, moves) in [
        ("uncovered", true, vec![]),
        ("uncovered", false, vec![format!("advance {W1}")]),
        ("failed", true, vec![]),
        ("failed", false, vec![format!("advance {W1}")]),
        ("none", false, vec![]),
    ] {
        let what = format!("{outcome}, read fails: {read_fails}");
        let h = Harness::new("extract-failed-read", &[A, B], &json!({}))?;
        if outcome == "none" {
            h.covered_through(B, None)?;
        } else {
            std::fs::write(h.root.join("outcomes"), json!({(B): outcome}).to_string())?;
        }
        if outcome == "failed" {
            h.entry(B, W1)?;
        }
        if read_fails {
            h.fail_unit_read(B)?;
        }
        let out = h.run("run_threads")?;
        let stderr = String::from_utf8(out.stderr)?;
        assert_eq!(h.lines("unit-reads"), vec![B], "{what}");
        assert_eq!(h.lines("moves"), moves, "{what}: {stderr}");
        assert_eq!(stderr.contains(waits), read_fails, "{what}: {stderr}");
    }
    Ok(())
}

/// `run-cycle.sh`'s thread-mode branch, from its comment to the windows-mode setup after it.
fn thread_branch() -> Result<String> {
    let script = crate::fixtures::runner("run-cycle.sh")?;
    let (_, branch) = script
        .split_once("# Thread mode makes no agent sessions.")
        .context("thread mode branch")?;
    let (_, branch) = branch.split_once('\n').context("thread mode comment")?;
    let (branch, _) = branch
        .split_once("# The session's transcript directory")
        .context("end of thread mode branch")?;
    Ok(branch.to_owned())
}

/// Thread mode does not intercept a maintenance pass. The branch below is taken directly from
/// the entrypoint, so the test fails if maintenance starts extract instead of continuing.
#[test]
fn maintenance_in_thread_mode_does_not_start_extraction() -> Result<()> {
    let branch = thread_branch()?;
    let script = format!(
        "set -eu\nCTX_INGEST_MODE=threads\npass=waiting-on\nrelease_key=\nreplay_file=\n\
         prepare_model_key() {{ :; }}\nrun_threads() {{ echo extraction-started; }}\n\
         {branch}\necho maintenance-continues\n"
    );
    let output = Command::new("sh").arg("-c").arg(script).output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        "maintenance-continues"
    );
    Ok(())
}

/// `ctx extract` reads the model key from `CTX_MODEL_KEY_FILE`, so the thread branch must name
/// the key file it wrote, to the processes it starts. Without it every extraction of a real run
/// is held for a missing key.
#[test]
fn thread_mode_names_the_key_file_for_ctx_extract() -> Result<()> {
    let branch = thread_branch()?;
    let program = format!(
        "set -eu\nCTX_INGEST_MODE=threads\npass=\nrelease_key=\nreplay_file=\n\
         KEY_FILE=/run/ctx-agent/model-key\nunset CTX_MODEL_KEY_FILE\n\
         prepare_model_key() {{ :; }}\n\
         run_threads() {{ sh -c 'printf %s \"${{CTX_MODEL_KEY_FILE-unset}}\"'; }}\n{branch}\n"
    );
    let output = Command::new("sh").arg("-c").arg(program).output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "/run/ctx-agent/model-key"
    );
    Ok(())
}

/// Every literal ingest-skill reference in `text` whose target under `skill` is missing.
fn missing_references(text: &str, skill: &std::path::Path) -> Result<Vec<String>> {
    let pattern = regex::Regex::new(r"skill://ctx-memory-ingest/references/([a-zA-Z0-9_-]+\.md)")?;
    Ok(pattern
        .captures_iter(text)
        .filter_map(|capture| capture.get(1))
        .filter(|name| !skill.join("references").join(name.as_str()).is_file())
        .map(|name| name.as_str().to_owned())
        .collect())
}

/// The phrases that name a procedure of the earlier thread mode, which this runner deleted.
const DELETED_PROCEDURES: [&str; 5] = [
    "cross-thread procedure",
    "cross-thread note procedure",
    "thread-citation boundary",
    "run-cycle.sh review",
    "the `review` verb",
];

/// Each phrase of [`DELETED_PROCEDURES`] that `text` holds.
fn deleted_procedures(text: &str) -> Vec<&'static str> {
    DELETED_PROCEDURES
        .into_iter()
        .filter(|phrase| text.contains(phrase))
        .collect()
}

/// `text` without the Markdown section headed `heading`, which runs to the next heading of its
/// level or higher.
fn without_section(text: &str, heading: &str) -> String {
    let level = heading.chars().take_while(|c| *c == '#').count();
    let mut kept = String::new();
    let mut inside = false;
    for line in text.lines() {
        let depth = line.chars().take_while(|c| *c == '#').count();
        if line == heading {
            inside = true;
        } else if inside && depth > 0 && depth <= level && line[depth..].starts_with(' ') {
            inside = false;
        }
        if !inside {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

/// The trial driver's section of the deployment guide, which still describes the earlier thread
/// mode's sessions: the trial driver moves onto `ctx extract` in its own change.
const TRIAL_SECTION: &str = "### Measuring the thread ingest on a copy";

/// The old thread-only procedures are gone, every remaining prompt, skill and guide reference has
/// a target, and no kept file names a deleted procedure. Controls: a missing `threads.md` planted
/// in a fixture is found while a real target is not, a planted deleted-procedure phrase is found,
/// and one outside the trial driver's section is still found once that section is cut.
#[test]
fn no_prompt_or_skill_references_a_missing_file() -> Result<()> {
    let root = scratch("extract-skill-links")?;
    let fixture = root.join("fixture");
    std::fs::create_dir_all(fixture.join("references"))?;
    std::fs::write(fixture.join("references/windows.md"), "fixture")?;
    let planted = "skill://ctx-memory-ingest/references/threads.md";
    assert_eq!(missing_references(planted, &fixture)?, vec!["threads.md"]);
    assert_eq!(
        missing_references("skill://ctx-memory-ingest/references/windows.md.", &fixture)?,
        Vec::<String>::new()
    );
    remove_scratch(&root)?;
    assert_eq!(
        deleted_procedures("never one the thread-citation boundary forbids"),
        vec!["thread-citation boundary"]
    );
    let guide = format!(
        "## A\nthe cross-thread procedure\n{TRIAL_SECTION}\nrun-cycle.sh review\n### B\nkept\n"
    );
    assert_eq!(
        deleted_procedures(&without_section(&guide, TRIAL_SECTION)),
        vec!["cross-thread procedure"]
    );

    let repo = crate::fixtures::repo();
    let skill = repo.join("skills/ctx-memory-ingest");
    for name in [
        "threads.md",
        "review.md",
        "cross-thread.md",
        "other-thread.md",
    ] {
        assert!(
            !skill.join("references").join(name).exists(),
            "{name} still exists"
        );
    }
    let mut files = vec![repo.join("runner/run-cycle.sh"), skill.join("SKILL.md")];
    for directory in [
        repo.join("runner/lib"),
        skill.join("references"),
        skill.join("maintenance"),
        repo.join("docs"),
    ] {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let trial = name.to_string_lossy().starts_with("trial-");
            if entry.file_type()?.is_file() && !trial {
                files.push(entry.path());
            }
        }
    }
    for file in files {
        let text = std::fs::read_to_string(&file)?;
        let missing = missing_references(&text, &skill)?;
        assert!(missing.is_empty(), "{}: {missing:?}", file.display());
        let named = deleted_procedures(&without_section(&text, TRIAL_SECTION));
        assert!(named.is_empty(), "{} names {named:?}", file.display());
    }
    Ok(())
}

/// A release follows the deployment's mode; it must not force thread mode at argument parsing.
#[test]
fn release_respects_windows_mode() -> Result<()> {
    let script = crate::fixtures::runner("run-cycle.sh")?;
    let (_, section) = script
        .split_once("# The run's mode:")
        .context("mode setup")?;
    let (_, section) = section.split_once('\n').context("mode comment")?;
    let (section, _) = section
        .split_once("# The execution's name")
        .context("mode end")?;
    let program = format!(
        "set -eu\nCTX_INGEST_MODE=windows\nset -- release '{A}' nothing-new\n{section}\nprintf '%s\\n' \"$CTX_INGEST_MODE\"\n"
    );
    let output = Command::new("sh").arg("-c").arg(program).output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout)?.trim(), "windows");
    Ok(())
}

/// The lease supervisor stops in-flight extract processes before it returns the lease. An
/// unsupervised shell is the control: its child writes the completion marker after it is killed.
#[test]
fn termination_stops_an_in_flight_extract_before_the_lease_returns() -> Result<()> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    use std::time::Duration;
    let h = Harness::new("extract-termination", &[A], &json!({}))?;
    let script = format!(
        r#"{}
job_ctx() {{
    if [ "${{1-}}" = extract ]; then
        sh -c 'sleep 2; printf done > "$TEST_ROOT/completed"' &
        printf started > "$TEST_ROOT/started"
        wait "$!"
    else
        ctx "$@"
    fi
}}
run_threads
"#,
        preamble()
    );
    let mut command = if std::env::var_os("CTX_TEST_NO_LEASE_CONTROL").is_some() {
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        command
    } else {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
        command.args(["lease", "run", "ingest", "--", "sh", "-c", &script]);
        command
    };
    let mut child = h
        .environment(&mut command)
        .env_remove("CTX_LEASE_BUCKET")
        .env_remove("CTX_SERVER")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let started = h.root.join("started");
    if let Err(stall) =
        crate::progress::wait_until(&mut child, &h.root, "extraction to start", || {
            started.exists()
        })
    {
        let stderr = crate::progress::stop(child, &h.root);
        anyhow::bail!("{stall:#}: {stderr}");
    }
    let signal = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    assert!(signal.success());
    let status = crate::progress::wait_for_child(child, &h.root)?.status;
    assert!(!status.success(), "{status}");
    std::thread::sleep(Duration::from_millis(2400));
    assert!(
        !h.root.join("completed").exists(),
        "an extract child survived lease shutdown"
    );
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    Ok(())
}

/// An unreadable oldest thread gets a worker before newer work even if its key sorts last.
#[test]
fn an_oldest_held_thread_is_not_starved_by_newer_keys() -> Result<()> {
    let h = Harness::new("extract-oldest", &[A], &json!({("echo:Z"):"held"}))?;
    let later = "20261030T121500Z-0000";
    let pending = json!({"data":{
        "windows":[{"window":W1,"listed_pointers":["echo:Z"]},
                   {"window":later,"listed_pointers":[A]}],
        "threads":[{"thread_key":A,"new_pointers":[A],"windows":[later]},
                   {"thread_key":"echo:Z","new_pointers":["echo:Z"],"windows":[W1]}]
    }});
    h.pending(&pending)?;
    let out = h.run("CTX_EXTRACT_WORKERS=1; run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(h.lines("calls"), vec!["echo:Z", A]);
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    Ok(())
}

/// A worker slot is refilled as soon as it frees: with four workers, the fifth extract starts
/// while three of the first four still run. Each of those three waits for the fifth to start, and
/// notes itself starved if it does not within 5 s, as a pool that waits for a whole batch does.
#[test]
fn a_fifth_extract_starts_while_three_of_the_first_four_run() -> Result<()> {
    let keys = ["echo:E1", "echo:E2", "echo:E3", "echo:E4", "echo:E5"];
    let wait = json!("wait:echo:E5");
    let h = Harness::new(
        "extract-refill",
        &keys,
        &json!({"echo:E2": wait, "echo:E3": wait, "echo:E4": wait}),
    )?;
    h.succeeded("run_threads")?;
    assert_eq!(h.lines("starved"), Vec::<String>::new());
    let mut calls = h.lines("calls");
    calls.sort();
    assert_eq!(calls, keys);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

/// A page of 12 threads whose every unit read takes 3 s finishes within a 60 s job, which leaves
/// 30 s for `ctx` calls: the runner reads no unit of its own, since each `ctx extract` names the
/// window its entry covers, so the four workers' extracts are all the page costs. A runner that
/// read every thread's unit before and after the extracts, one at a time, spends 72 s on reads
/// alone and never moves the marker.
#[test]
fn a_page_of_slow_units_finishes_within_the_job() -> Result<()> {
    let keys: Vec<String> = (1..=12).map(|n| format!("echo:T{n:02}")).collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let h = Harness::new("extract-budget", &keys, &json!({}))?;
    let out = h.run_timed(60, "UNIT_SECONDS=3; export UNIT_SECONDS; run_threads")?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")], "{out:?}");
    assert_eq!(h.lines("unit-reads"), Vec::<String>::new());
    assert_eq!(h.lines("calls").len(), 12);
    Ok(())
}

/// A thread key is passed as one word whatever it holds: a key with `*` names one thread even
/// when files that it would match as a pattern lie in the working directory.
#[test]
fn a_key_with_a_pattern_character_is_one_key() -> Result<()> {
    let key = "echo:k*";
    let h = Harness::new("extract-glob", &[key], &json!({}))?;
    let work = h.root.join("work");
    std::fs::create_dir_all(&work)?;
    for name in ["echo:ka", "echo:kb"] {
        std::fs::write(work.join(name), "")?;
    }
    let out = h.run_in(&work, "run_threads")?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(h.lines("calls"), vec![key]);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

/// A key that is not a thread key holds only its own windows: the runner names it and goes on
/// with the page, so an earlier window of a good thread still passes. Two shapes are refused: no
/// scheme at all, and a scheme followed by a space.
#[test]
fn a_key_of_the_wrong_shape_holds_only_its_windows() -> Result<()> {
    let later = "20261030T121500Z-0000";
    for (label, bad) in [
        ("extract-bad-key", "not a key"),
        ("extract-bad-key-space", "echo:two words"),
    ] {
        let h = Harness::new(label, &[A], &json!({}))?;
        h.page(&[(A, W1), (bad, later)])?;
        let out = h.run("run_threads")?;
        assert_eq!(out.status.code(), Some(1), "{bad}: {out:?}");
        assert_eq!(h.lines("calls"), vec![A], "{bad}");
        assert_eq!(h.lines("moves"), vec![format!("advance {W1}")], "{bad}");
        let stderr = String::from_utf8(out.stderr)?;
        assert!(
            stderr.contains(&format!(
                "run-cycle: thread key \"{bad}\" is not a thread key; its windows wait"
            )),
            "{bad}: {stderr}"
        );
    }
    Ok(())
}

/// The runner reads a thread's entry only when its last `message_end` line names no window, and
/// then only that thread's: a written thread costs no read.
#[test]
fn only_a_thread_whose_extract_names_no_window_is_read() -> Result<()> {
    let h = Harness::new("extract-read-once", &[A, B], &json!({(B): "uncovered"}))?;
    h.succeeded("run_threads")?;
    assert_eq!(h.lines("unit-reads"), vec![B]);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

/// A replay's pointers go to `ctx thread` one word each, whatever they hold: a pointer with `*`
/// is one pointer even when files it would match as a pattern lie in the working directory.
#[test]
fn a_replay_pointer_with_a_pattern_character_is_one_pointer() -> Result<()> {
    let h = Harness::new("replay-glob", &[A], &json!({}))?;
    let work = h.root.join("work");
    std::fs::create_dir_all(&work)?;
    for name in ["echo:ka", "echo:kb"] {
        std::fs::write(work.join(name), "")?;
    }
    std::fs::write(h.root.join("pointers"), "echo:k*\n")?;
    let out = h.run_in(
        &work,
        r#"job_ctx() { printf '%s\n' "$@" >> "$TEST_ROOT/replay-args"; printf '{"data":{"threads":[]}}'; }
read_replay_threads "$TEST_ROOT/pointers""#,
    )?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(h.lines("replay-args"), vec!["thread", "--json", "echo:k*"]);
    Ok(())
}
