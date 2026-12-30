//! Thread ingest's runner contract, exercised through the actual shell functions with the
//! thread runner's harness (`super::harness`), whose stand-in `ctx` stores entries independently
//! per thread and records marker moves.

use std::process::Command;

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use super::harness::{preamble, Harness, W1};
use crate::fixtures::{remove_scratch, runner, scratch};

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
    let mut calls = h.lines("calls");
    calls.sort();
    assert_eq!(calls, vec![A, B, B]);
    Ok(())
}

/// Two threads held while four workers ran are read once more after every other thread has ended,
/// one at a time, and their entries then let the window pass in the same run, which succeeds. The
/// job log parts the two readings with one `extract_again` line. Control, in the same test: with
/// no thread held, each is read once and no such line is printed.
#[test]
fn a_held_thread_is_read_once_more_alone_after_the_others() -> Result<()> {
    for held in [true, false] {
        let outcomes = if held {
            json!({(A):"held-once", (C):"held-once"})
        } else {
            json!({})
        };
        let h = Harness::new("extract-again", &[A, B, C, D], &outcomes)?;
        let out = h.succeeded("EXTRACT_SECONDS=1; run_threads")?;
        let again: Vec<&str> = out
            .lines()
            .filter(|line| line.contains("extract_again"))
            .collect();
        assert_eq!(h.lines("moves"), vec![format!("advance {W1}")], "{out}");
        let events = h.lines("events");
        let second = events.get(8..).context("the first reading's events")?;
        if held {
            assert_eq!(again, vec![r#"{"type":"extract_again","threads":2}"#]);
            let alone: Vec<String> = [A, C]
                .iter()
                .flat_map(|key| [format!("start {key}"), format!("end {key}")])
                .collect();
            assert_eq!(second, alone, "{events:?}");
        } else {
            assert_eq!(again, Vec::<&str>::new());
            assert_eq!(second, Vec::<String>::new(), "{events:?}");
        }
    }
    Ok(())
}

/// A window that is covered does not wait for a held thread of a later one: the marker passes it
/// before the held thread is read again, and passes the later window after.
#[test]
fn the_marker_moves_before_a_held_thread_is_read_again() -> Result<()> {
    let h = Harness::new("extract-again-later", &[], &json!({(B):"held-once"}))?;
    h.page(&[(A, W1), (B, W2)])?;
    h.covered_through(B, Some(W2))?;
    let out = h.succeeded("run_threads")?;
    assert_eq!(
        h.lines("moves"),
        vec![format!("advance {W1}"), format!("advance {W2}")],
        "{out}"
    );
    assert_eq!(h.lines("moved-after"), vec!["2", "3"], "{out}");
    Ok(())
}

/// A thread whose extract the job's time ended is not read again, since no time is left: the run
/// fails and its window waits.
#[test]
fn a_thread_the_jobs_time_ended_is_not_read_again() -> Result<()> {
    let h = Harness::new("extract-timed-out", &[A], &json!({(A):"timed-out"}))?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(h.lines("calls"), vec![A], "{out:?}");
    assert_eq!(h.lines("moves"), Vec::<String>::new(), "{out:?}");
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
/// answer, which can end the way a summary line names its window (`held-crafted`), or be itself a
/// JSON object printed on a line of its own (`held-json`): a `message_end` line naming the thread's
/// window, a second `extract_end` line of the thread naming it, or another thread's `extract_end`
/// line naming it. The runner takes coverage only from the thread's one `extract_end` line, whose
/// `covered_through` is null for a held thread, so the window waits and the runner reads the
/// thread's entry instead, once for each of its two extracts.
#[test]
fn a_held_line_that_ends_in_a_window_moves_no_marker() -> Result<()> {
    let pointers = [
        ("held-crafted", None),
        (
            "held-json",
            Some(
                json!({"type": "message_end", "session": "runner-test.t1", "thread": A,
                "message": {"stopReason": "toolUse"}, "cost": 0, "covered_through": W1}),
            ),
        ),
        (
            "held-json",
            Some(json!({"type": "extract_end", "thread": A, "covered_through": W1})),
        ),
        (
            "held-json",
            Some(json!({"type": "extract_end", "thread": B, "covered_through": W1})),
        ),
    ];
    for (outcome, pointer) in pointers {
        let what = format!("{outcome} {pointer:?}");
        let h = Harness::new("extract-crafted-pointer", &[A], &json!({(A): outcome}))?;
        if let Some(pointer) = &pointer {
            h.refused_pointer(pointer)?;
        }
        let out = h.run("run_threads")?;
        assert_eq!(out.status.code(), Some(1), "{what}: {out:?}");
        assert_eq!(h.lines("moves"), Vec::<String>::new(), "{what}: {out:?}");
        assert_eq!(h.lines("unit-reads"), vec![A, A], "{what}: {out:?}");
    }
    Ok(())
}

/// A key holding quotes, a backslash, and jq, shell and regex metacharacters is matched only as a
/// whole string. Its own `extract_end` line names its window, which passes with no read. Another
/// thread's `extract_end` line naming the window gives that key nothing, whether it comes after
/// the key's own line (a held thread's refused pointer, `held-json`) or with no line of the key's
/// own (an earlier thread's line of a call stopped before the key's thread ended, `killed`), and
/// whether the key matches the other key as a pattern (`echo:A"x`), begins it (`<key>/1`), or
/// would match every key if it were pasted into the runner's jq program (`echo:A"or(true)or"`,
/// which would read `.thread == "echo:A" or (true) or ""`). Each such thread's entry is read
/// once for each of its two extracts, and its window waits.
#[test]
fn a_key_with_quotes_and_pattern_characters_is_matched_whole() -> Result<()> {
    let pattern = r#"echo:A"\.*[$(x)]"#;
    let pasted = r#"echo:A"or(true)or""#;
    for (key, others) in [
        (
            pattern,
            vec![r#"echo:A"x"#.to_owned(), format!("{pattern}/1")],
        ),
        (pasted, vec![B.to_owned()]),
    ] {
        let h = Harness::new("extract-crafted-key", &[key], &json!({}))?;
        let out = h.succeeded("run_threads")?;
        assert_eq!(h.lines("unit-reads"), Vec::<String>::new(), "{key}: {out}");
        assert_eq!(
            h.lines("moves"),
            vec![format!("advance {W1}")],
            "{key}: {out}"
        );
        for other in others {
            let line = json!({"type": "extract_end", "thread": other, "covered_through": W1});
            for outcome in ["held-json", "killed"] {
                let what = format!("{key}, {other}, {outcome}");
                let h = Harness::new("extract-crafted-key", &[key], &json!({(key): outcome}))?;
                h.refused_pointer(&line)?;
                h.foreign_line(&line)?;
                let out = h.run("run_threads")?;
                assert_eq!(out.status.code(), Some(1), "{what}: {out:?}");
                assert_eq!(h.lines("moves"), Vec::<String>::new(), "{what}: {out:?}");
                assert_eq!(h.lines("unit-reads"), vec![key, key], "{what}: {out:?}");
            }
        }
    }
    Ok(())
}

/// A thread held before any model call prints no `message_end` line, only its `extract_end` line,
/// whose `covered_through` is null, and its human lines. The runner then reads the thread's entry,
/// once for each of its two extracts, and the window waits.
#[test]
fn a_thread_held_before_any_call_has_its_entry_read_and_waits() -> Result<()> {
    let h = Harness::new("extract-held-early", &[A], &json!({(A): "held-early"}))?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(h.lines("moves"), Vec::<String>::new(), "{out:?}");
    assert_eq!(h.lines("unit-reads"), vec![A, A], "{out:?}");
    Ok(())
}

/// An extract stopped after its model call and before its change is answered has printed its
/// call's `message_end` line, which the runner passes on to the job log, and no `extract_end`
/// line. The runner then reads the thread's entry, once for each of its two extracts; the thread has
/// none, so its window waits.
#[test]
fn a_thread_stopped_before_its_end_line_has_its_entry_read_and_waits() -> Result<()> {
    let h = Harness::new("extract-killed", &[A], &json!({(A): "killed"}))?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(h.lines("moves"), Vec::<String>::new(), "{out:?}");
    assert_eq!(h.lines("unit-reads"), vec![A, A], "{out:?}");
    let cost_lines: Vec<serde_json::Value> = String::from_utf8(out.stdout)?
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|line: &serde_json::Value| line["type"] == "message_end")
        .collect();
    let line = |session: &str| {
        json!({"type": "message_end", "session": session, "thread": A,
            "message": {"stopReason": "toolUse"}, "cost": 0})
    };
    assert_eq!(
        cost_lines,
        vec![line("runner-test.t1"), line("runner-test.t2")]
    );
    Ok(())
}

/// An `extract_end` line whose `covered_through` does not have the shape of a window id, such as
/// the path `../x`, gives no coverage: the runner reads the thread's entry, once, and the entry's
/// window passes. Control, in the same test: a written thread's `extract_end` line names its
/// window, which the runner takes with no read.
#[test]
fn an_end_line_whose_coverage_is_no_window_is_read_from_the_ledger() -> Result<()> {
    for (outcome, reads) in [("path-shaped", vec![A]), ("written", vec![])] {
        let h = Harness::new("extract-path-shaped", &[A], &json!({(A): outcome}))?;
        let out = h.run("run_threads")?;
        assert!(out.status.success(), "{outcome}: {out:?}");
        assert_eq!(h.lines("unit-reads"), reads, "{outcome}: {out:?}");
        assert_eq!(h.lines("moves"), vec![format!("advance {W1}")], "{outcome}");
    }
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

/// A thread held at both readings of one cycle is tried again on the next; the new entry lets its window pass.
#[test]
fn a_held_thread_can_recover_on_the_next_cycle() -> Result<()> {
    let h = Harness::new("extract-recovery", &[A], &json!({(A):"held"}))?;
    let first = h.run("run_threads")?;
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    std::fs::write(h.root.join("outcomes"), json!({(A):"written"}).to_string())?;
    let second = h.run("run_threads")?;
    assert!(second.status.success(), "{second:?}");
    assert_eq!(h.lines("calls"), vec![A, A, A]);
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

/// A thread whose `extract_end` line names no window, or that printed none, is read from the
/// server, and a read that fails covers nothing, whatever it printed, so the thread's window waits
/// and the runner says why. That line names no window when the extract wrote its entry but named
/// its window only in the human summary line (`uncovered`), which the runner does not read; there
/// is no such line when the extract failed or was stopped before its change was answered
/// (`killed`). The failed and the stopped one's entry is an earlier cycle's, and it is read for each
/// of their two extracts. Controls, in the same
/// test: each read succeeding lets the window pass, and a thread whose unit covers no window, so
/// its extract writes no entry, holds the window with a read that succeeded.
#[test]
fn a_thread_whose_ledger_read_fails_holds_its_window() -> Result<()> {
    let waits = "run-cycle: could not read the ledger for echo:B; its windows wait";
    for (outcome, read_fails, moves) in [
        ("uncovered", true, vec![]),
        ("uncovered", false, vec![format!("advance {W1}")]),
        ("failed", true, vec![]),
        ("failed", false, vec![format!("advance {W1}")]),
        ("killed", true, vec![]),
        ("killed", false, vec![format!("advance {W1}")]),
        ("none", false, vec![]),
    ] {
        let what = format!("{outcome}, read fails: {read_fails}");
        let h = Harness::new("extract-failed-read", &[A, B], &json!({}))?;
        if outcome == "none" {
            h.covered_through(B, None)?;
        } else {
            std::fs::write(h.root.join("outcomes"), json!({(B): outcome}).to_string())?;
        }
        if outcome == "failed" || outcome == "killed" {
            h.entry(B, W1)?;
        }
        if read_fails {
            h.fail_unit_read(B)?;
        }
        let out = h.run("run_threads")?;
        let stderr = String::from_utf8(out.stderr)?;
        let extracts = if matches!(outcome, "failed" | "killed") {
            2
        } else {
            1
        };
        assert_eq!(h.lines("unit-reads"), vec![B; extracts], "{what}");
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

/// `run-cycle.sh`'s own text of its function `name`, whole.
fn runner_function(name: &str) -> Result<String> {
    let source = runner("run-cycle.sh")?;
    let (_, body) = source
        .split_once(&format!("\n{name}() {{\n"))
        .with_context(|| format!("the start of {name}"))?;
    let (body, _) = body
        .split_once("\n}\n")
        .with_context(|| format!("the end of {name}"))?;
    Ok(format!("{name}() {{\n{body}\n}}\n"))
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
    let give = runner_function("give_ctx_the_model_credential")?;
    let program = format!(
        "set -eu\nCTX_INGEST_MODE=threads\npass=\nrelease_key=\nreplay_file=\n\
         KEY_FILE=/run/ctx-agent/model-key\nunset CTX_MODEL_KEY_FILE\n\
         prepare_model_key() {{ :; }}\n{give}\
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

#[test]
fn thread_mode_passes_the_metadata_switch_not_a_key_file() -> Result<()> {
    let branch = thread_branch()?;
    let prepare = runner_function("prepare_model_key")?;
    let give = runner_function("give_ctx_the_model_credential")?;
    let root = scratch("metadata-key-file")?;
    let key_file = root.join("model-key");
    let program = format!(
        "set -eu\nCTX_INGEST_MODE=threads\npass=\nreplay_file=\n\
         CTX_MODEL_TOKEN=metadata\n\
         unset ANTHROPIC_API_KEY CTX_MODEL_KEY_FILE\n\
         {prepare}{give}\
         run_threads() {{ sh -c 'printf \"%s:%s\" \"$CTX_MODEL_TOKEN\" \"${{CTX_MODEL_KEY_FILE-unset}}\"'; }}\n{branch}\n"
    );
    let output = Command::new("sh")
        .arg("-c")
        .arg(program)
        .env("KEY_FILE", &key_file)
        .output()?;
    let wrote_key = key_file.exists();
    remove_scratch(&root)?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout)?, "metadata:unset");
    assert!(!wrote_key, "metadata authentication wrote a key file");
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

/// The lease supervisor stops in-flight extract processes before it returns the lease. The
/// stand-in extract's child waits for a release file that the test writes only once the lease run
/// has exited, so it cannot end on its own first, however late a loaded machine lets the test see
/// it start; a child still alive then writes the completion marker and ends. It also ends, with
/// no marker, once the test's root is gone, so a test that fails first leaves no child behind. An
/// unsupervised shell is the control (`CTX_TEST_NO_LEASE_CONTROL`): its child outlives it and
/// writes the marker.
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
        sh -c 'while [ -d "$TEST_ROOT" ] && [ ! -e "$TEST_ROOT/release" ]; do sleep 0.1; done; [ ! -e "$TEST_ROOT/release" ] || printf done > "$TEST_ROOT/completed"' &
        printf '%s\n' "$!" > "$TEST_ROOT/child"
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
    // Control: `ps` sees the child while it runs, so a child it no longer lists below has ended.
    let pid = std::fs::read_to_string(h.root.join("child"))?
        .trim()
        .to_owned();
    if !process_runs(&pid)? {
        let stderr = crate::progress::stop(child, &h.root);
        anyhow::bail!("control: ps does not see the stand-in extract's child {pid}: {stderr}");
    }
    let signal = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    assert!(signal.success());
    let status = crate::progress::wait_for_child(child, &h.root)?.status;
    assert!(!status.success(), "{status}");
    std::fs::write(h.root.join("release"), "")?;
    let mut progress = crate::progress::Progress::new(&h.root);
    while process_runs(&pid)? {
        progress
            .check(0)
            .map_err(|stall| stall.context("waiting for the stand-in extract's child to end"))?;
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !h.root.join("completed").exists(),
        "an extract child survived lease shutdown"
    );
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    Ok(())
}

/// Whether process `pid` still runs: `ps` lists it, and not as a zombie. A `ps` that fails with
/// an error of its own fails the test rather than read as an ended process; procps exits 1 with
/// nothing on standard error for a process that is gone.
fn process_runs(pid: &str) -> Result<bool> {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()?;
    ensure!(
        out.status.success() || out.stderr.is_empty(),
        "ps -o stat= -p {pid} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    Ok(!stat.is_empty() && !stat.starts_with('Z'))
}

/// An unreadable oldest thread gets a worker before newer work even if its key sorts last, and its
/// second reading comes after that work.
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
    assert_eq!(h.lines("calls"), vec!["echo:Z", A, "echo:Z"]);
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    Ok(())
}

/// A worker slot is refilled as soon as it frees: with four workers, the fifth extract starts
/// while three of the first four still run. Each of those three waits for the fifth to start, so
/// the fifth starts before any of them ends. A pool that waits for a whole batch never starts the
/// fifth while they wait: each gives up after 100 s and ends first.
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
    let events = h.lines("events");
    let at = |event: String| {
        events
            .iter()
            .position(|line| *line == event)
            .with_context(|| format!("no `{event}` among {events:?}"))
    };
    let fifth = at("start echo:E5".to_owned())?;
    for key in ["echo:E2", "echo:E3", "echo:E4"] {
        ensure!(
            fifth < at(format!("end {key}"))?,
            "{key} ended before echo:E5 started: {events:?}"
        );
    }
    let mut calls = h.lines("calls");
    calls.sort();
    assert_eq!(calls, keys);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

/// A page of 12 threads whose every unit read and extract takes 3 s extracts every thread and
/// moves the marker within the job, with no unit read of the runner's own: each `ctx extract`
/// names the window its entry covers on its `extract_end` line, so the four workers' extracts are
/// all the page costs. The test counts reads rather than time: a runner that read every thread's
/// unit before and after the extracts, one at a time, makes 24 reads, 72 s of them, however loaded
/// the machine is. The job's timeout, 400 s, which bounds each `ctx` call through the runner's
/// `job_ctx`, is one only a hang reaches.
#[test]
fn a_page_of_slow_units_finishes_within_the_job() -> Result<()> {
    let keys: Vec<String> = (1..=12).map(|n| format!("echo:T{n:02}")).collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let h = Harness::new("extract-budget", &keys, &json!({}))?;
    let out = h.run_timed(400, "UNIT_SECONDS=3; export UNIT_SECONDS; run_threads")?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(h.lines("unit-reads"), Vec::<String>::new(), "{out:?}");
    let mut calls = h.lines("calls");
    calls.sort();
    assert_eq!(calls, keys, "{out:?}");
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")], "{out:?}");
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

/// A key that is not a thread key holds only its own windows: the runner names it, as a JSON
/// string, and goes on with the page, so an earlier window of a good thread still passes. The
/// shapes refused: no scheme at all, a scheme followed by a space, a control character (ESC), and
/// a trailing newline, which would otherwise reach the worker pool as the key without it.
#[test]
fn a_key_of_the_wrong_shape_holds_only_its_windows() -> Result<()> {
    let later = "20261030T121500Z-0000";
    for (label, bad) in [
        ("extract-bad-key", "not a key"),
        ("extract-bad-key-space", "echo:two words"),
        ("extract-bad-key-escape", "echo:B\u{1b}[2J"),
        ("extract-bad-key-newline", "echo:B\n"),
    ] {
        let h = Harness::new(label, &[A], &json!({}))?;
        h.page(&[(A, W1), (bad, later)])?;
        let out = h.run("run_threads")?;
        assert_eq!(out.status.code(), Some(1), "{bad:?}: {out:?}");
        assert_eq!(h.lines("calls"), vec![A], "{bad:?}");
        assert_eq!(h.lines("moves"), vec![format!("advance {W1}")], "{bad:?}");
        let stderr = String::from_utf8(out.stderr)?;
        let named = format!(
            "run-cycle: thread key {} is not a thread key; its windows wait",
            serde_json::to_string(bad)?
        );
        assert!(stderr.contains(&named), "{bad:?}: {stderr}");
    }
    Ok(())
}

/// The runner reads a thread's entry only when its `extract_end` line names no window, and then
/// only that thread's: a written thread costs no read.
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
