//! `scripts/eval run` refusing a case or an out directory before any run, and runs left with no
//! verdict: links in a case, an older ctx, an unreadable end state, thread state or window list,
//! and pointers the case's data cannot key.

use std::fs;

use anyhow::{Context as _, Result};

use super::rig::{tree_hash, Rig, CASE, RECORD};
use super::{support, text};

/// A case tree that holds a symlink is a case built wrong: `cp -R` keeps the link, so a read
/// through it would leave the copy. The run has no verdict before anything is served, and the
/// link is named by its path under the copy.
#[test]
fn a_case_tree_with_a_symlink_has_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-case-symlink")?;
    std::os::unix::fs::symlink(
        "../../../../etc/hostname",
        rig.cases.join(CASE).join("tree/questions/elsewhere.md"),
    )?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let why = "exit 3: eval-run: the case's tree holds the symlink(s): tree/questions/elsewhere.md";
    for line in [
        format!("eval: case {CASE} run 1: could not be set up ({why}); trying once more\n"),
        format!("eval: case {CASE} run 1: error: could not be set up twice ({why})\n"),
    ] {
        assert!(printed.contains(&line), "{line}: {printed}");
    }
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// The case's `tree` or `data` being itself a symlink is refused too, and nothing is written
/// through it: a `tree` that links to a directory outside the case would otherwise be committed
/// there (its `.git` written into it), and a window that links out would take the deltas the
/// harness writes.
#[test]
fn a_case_whose_tree_or_data_is_a_link_writes_nothing_through_it() -> Result<()> {
    for (label, link, target, why) in [
        (
            "eval-case-tree-link",
            "tree",
            "real-tree",
            "the case's tree is a symlink",
        ),
        (
            "eval-case-window-link",
            "data/windows/20261101T010000Z-0000",
            "real-window",
            "the case's data holds the symlink(s): data/windows/20261101T010000Z-0000",
        ),
    ] {
        let rig = Rig::new(label)?;
        let case = rig.cases.join(CASE);
        let outside = rig.root.join(target);
        // The link's target is a directory of its own, outside the case, named absolutely as a
        // case built by hand elsewhere would name it.
        fs::rename(case.join(link), &outside)?;
        std::os::unix::fs::symlink(&outside, case.join(link))?;
        let before = tree_hash(&outside)?;
        let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
        let printed = text(&output);
        assert_eq!(output.status.code(), Some(1), "{label}: {printed}");
        let why = format!("exit 3: eval-run: {why}");
        assert!(
            printed.contains(&format!(
                "eval: case {CASE} run 1: error: could not be set up twice ({why})\n"
            )),
            "{label}: {printed}"
        );
        assert_eq!(rig.calls(), "", "{label}: no runner started: {printed}");
        assert!(
            !outside.join(".git").exists(),
            "{label}: the harness wrote through the link"
        );
        assert_eq!(
            tree_hash(&outside)?,
            before,
            "{label}: the link's target changed"
        );
    }
    Ok(())
}

/// The scratch directory's own name reaches no pattern: a `TMPDIR` holding `|`, which a `sed`
/// expression would read as its delimiter, refuses a symlinked case as any other does.
#[test]
fn a_symlink_is_refused_whatever_the_scratch_directory_is_named() -> Result<()> {
    let rig = Rig::new("eval-case-symlink-tmpdir")?;
    let scratch = rig.root.join("tmp|dir[1]");
    fs::create_dir_all(&scratch)?;
    let outside = rig.root.join("outside");
    fs::create_dir_all(&outside)?;
    std::os::unix::fs::symlink(&outside, rig.cases.join(CASE).join("tree/questions/ext"))?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_WRITE", "1"),
            ("TMPDIR", scratch.to_str().context("a UTF-8 path")?),
        ],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let why = "exit 3: eval-run: the case's tree holds the symlink(s): tree/questions/ext";
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: error: could not be set up twice ({why})\n"
        )),
        "{printed}"
    );
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// The image's ctx must be the one the eval reads results by: an older server refuses the
/// engine's correct write for a link the case already held, so the run would be no reading of the
/// engine. A ctx on PATH that answers `--version` with an older one stands in for such an image,
/// and the run has no verdict before the server starts.
#[test]
fn an_older_ctx_leaves_the_run_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-ctx-version")?;
    fs::rename(rig.bin.join("ctx"), rig.bin.join("ctx-rig"))?;
    support::write_executable(
        &rig.bin.join("ctx"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in\n*' --version '*) echo 'ctx 0.4.16'; exit 0 ;;\nesac\nexec '{}' \"$@\"\n",
            rig.bin.join("ctx-rig").display()
        ),
    )?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let why = "exit 3: eval-run: the image's ctx is 0.4.16, older than the 0.4.18 this eval reads results by";
    for line in [
        format!("eval: case {CASE} run 1: could not be set up ({why}); trying once more\n"),
        format!("eval: case {CASE} run 1: error: could not be set up twice ({why})\n"),
    ] {
        assert!(printed.contains(&line), "{line}: {printed}");
    }
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// A markdown record of the end state that ctx cannot read gives the run no verdict, so the eval
/// tries it once more and then stops incomplete: an empty record in its place would meet every
/// expectation of an absent field.
#[test]
fn an_unreadable_end_state_record_leaves_the_run_without_a_verdict() -> Result<()> {
    let rig = Rig::new("eval-run-unreadable")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[("STUB_BREAK_RECORD", "1")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: error: could not be set up twice (exit 3: eval-run: ctx record show could not read the frontmatter of questions/broken.md in the end state)"
        )),
        "{printed}"
    );
    assert!(!printed.contains("pass^k"), "{printed}");
    // Both attempts' turns count in the cost the eval spent.
    let retries = fs::read_to_string(rig.root.join("out/retries.tsv"))?;
    assert_eq!(retries.lines().count(), 2, "{retries}");
    Ok(())
}

/// A windows run whose `ctx pending` fails has no verdict: the windows left are unknown, which is
/// not the same as none.
#[test]
fn a_failed_pending_read_leaves_the_windows_run_without_a_verdict() -> Result<()> {
    let rig = Rig::new("eval-run-pending")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5", "--engine", "windows"],
        &[("STUB_PENDING_FAIL", "1"), ("STUB_WRITE", "1")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains("(exit 3: eval-run: ctx pending failed, so the windows left are unknown)"),
        "{printed}"
    );
    assert!(!printed.contains("pass^k"), "{printed}");
    Ok(())
}

/// A case whose labels.json does not name its source and its labeller is refused before any run.
#[test]
fn a_case_without_its_source_and_labeller_is_refused() -> Result<()> {
    let rig = Rig::new("eval-run-labels")?;
    let labels = rig.cases.join(CASE).join("labels.json");
    for bad in ["{}", "[]", r#"{"source": "an audit", "labeller": " "}"#] {
        fs::write(&labels, bad)?;
        let output = rig.run(
            &format!("out-{}", bad.len()),
            "1",
            &["--max-cost", "5"],
            &[],
        )?;
        let printed = text(&output);
        assert_eq!(output.status.code(), Some(2), "{bad}: {printed}");
        assert!(
            printed.contains(&format!(
                "eval: case {CASE}: labels.json is not an object naming its source and its labeller, each a non-empty string"
            )),
            "{bad}: {printed}"
        );
    }
    assert_eq!(rig.calls(), "", "no run started");
    Ok(())
}

/// A case whose expect.txt the scorer cannot read is refused before any run spends anything: the
/// eval reads each case's expect.txt with the scorer's own reader, evals/expect.jq. The scored
/// runs of runs.rs are the control: the unchanged case passes that read and runs.
#[test]
fn a_case_whose_expect_txt_the_scorer_cannot_read_is_refused() -> Result<()> {
    let rig = Rig::new("eval-run-expect")?;
    let expect = rig.cases.join(CASE).join("expect.txt");
    for (n, (bad, want)) in [
        (
            format!("{RECORD}\t!changed\tYes\n"),
            "expect.txt line 1: changed is yes or no",
        ),
        (
            format!("# a note\n  \n{RECORD}\tstatus\n"),
            "expect.txt line 3 is not <path>",
        ),
    ]
    .iter()
    .enumerate()
    {
        fs::write(&expect, bad)?;
        let output = rig.run(&format!("out-{n}"), "1", &["--max-cost", "5"], &[])?;
        let printed = text(&output);
        assert_eq!(output.status.code(), Some(2), "{bad}: {printed}");
        assert!(
            printed.contains(&format!("eval: case {CASE}: {want}")),
            "{bad}: {printed}"
        );
    }
    assert_eq!(rig.calls(), "", "no run started");
    Ok(())
}

#[test]
fn an_invalid_review_array_has_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-reviews-shape")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_WRITE", "1"),
            ("STUB_REVIEWS", r#"{"reviews":"none"}"#),
        ],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains("cannot read the thread state's reviews"),
        "{printed}"
    );
    assert!(!printed.contains("pass^k"), "{printed}");
    // The runner reads an absent reviews list as none (runner/lib/threads.sh, load_thread_state),
    // and so does the harness: that state leaves the run its verdict.
    let absent = rig.run(
        "out-absent",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_WRITE", "1"),
            ("STUB_REVIEWS", r#"{"version":1,"handled":{},"failed":{}}"#),
        ],
    )?;
    let printed = text(&absent);
    assert_eq!(absent.status.code(), Some(0), "{printed}");
    assert!(
        printed.contains(&format!("eval: case {CASE} run 1: pass")),
        "{printed}"
    );
    Ok(())
}

#[test]
fn a_pending_answer_without_a_window_array_has_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-pending-shape")?;
    support::write_executable(
        &rig.bin.join("ctx"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in\n*' pending '*) echo '{{\"data\":{{}}}}'; exit 0 ;;\nesac\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_ctx")
        ),
    )?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5", "--engine", "windows"],
        &[("STUB_WRITE", "1")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains("cannot read the windows ctx pending lists"),
        "{printed}"
    );
    assert!(!printed.contains("pass^k"), "{printed}");
    Ok(())
}

#[test]
fn readiness_requires_the_runs_own_server_to_bind() -> Result<()> {
    let rig = Rig::new("eval-server-identity")?;
    support::write_executable(
        &rig.bin.join("ctx"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in\n*' serve '*) sleep 2; exit 1 ;;\n*' protocol '*) exit 0 ;;\nesac\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_ctx")
        ),
    )?;
    fs::write(
        rig.cases.join(CASE).join("expect.txt"),
        format!("{RECORD}\tchanged\tno\n"),
    )?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert_eq!(
        rig.calls(),
        "",
        "the runner must not use an unrelated listener: {printed}"
    );
    assert!(!printed.contains("pass^k"), "{printed}");
    Ok(())
}

#[test]
fn an_output_directory_claimed_during_startup_is_not_reused() -> Result<()> {
    let rig = Rig::new("eval-output-claim")?;
    let out = rig.root.join("out");
    fs::create_dir(&out)?;
    support::write_executable(
        &rig.bin.join("mkdir"),
        r#"#!/bin/sh
for arg do
    if [ "$arg" = "$EVAL_TEST_OUT" ] || [ "$arg" = "$EVAL_TEST_OUT/runs" ]; then
        printf '%s\n' keep >"$EVAL_TEST_OUT/other-run.txt"
    fi
done
exec /usr/bin/mkdir "$@"
"#,
    )?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[("EVAL_TEST_OUT", out.to_str().context("a UTF-8 out path")?)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(2), "{printed}");
    assert_eq!(fs::read_to_string(out.join("other-run.txt"))?, "keep\n");
    assert!(!out.join("plan.json").exists(), "{printed}");
    assert_eq!(rig.calls(), "");
    Ok(())
}

/// A `ctx thread` that fails leaves a windows run no verdict, as it does a replay: the case's
/// thread keys, and so its units, are unknown. The run is tried once more, and the eval stops
/// incomplete with no summary. A ctx on PATH that fails `thread` stands in for an image whose ctx
/// lacks it.
#[test]
fn a_failed_ctx_thread_leaves_a_windows_run_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-windows-no-thread")?;
    // The rig's own ctx stand-in answers every other call, `ctx pending` among them, so a run that
    // went on past the failed `ctx thread` would drain its windows and pass.
    fs::rename(rig.bin.join("ctx"), rig.bin.join("ctx-rig"))?;
    support::write_executable(
        &rig.bin.join("ctx"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in\n*' thread '*) echo 'error: unrecognized subcommand' >&2; exit 2 ;;\nesac\nexec '{}' \"$@\"\n",
            rig.bin.join("ctx-rig").display()
        ),
    )?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5", "--engine", "windows"],
        &[("STUB_WRITE", "1"), ("STUB_WINDOWS_SEQ", "0")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let why = "exit 3: eval-run: ctx thread failed, so the thread keys of the case's pointers are unknown";
    for line in [
        format!("eval: case {CASE} run 1: could not be set up ({why}); trying once more\n"),
        format!("eval: case {CASE} run 1: error: could not be set up twice ({why})\n"),
    ] {
        assert!(printed.contains(&line), "{line}: {printed}");
    }
    assert!(!printed.contains("pass^k"), "{printed}");
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// A case whose threads.txt names a pointer its own data holds no message of is built wrong: ctx
/// keys such a pointer as itself and stores no message of it, so the case would be joined by that
/// pointer alone, and its end state scored though the engine saw nothing. The run has no verdict,
/// is tried once more, and the eval stops incomplete.
#[test]
fn a_pointer_the_cases_data_lacks_leaves_the_run_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-unstored-pointer")?;
    // The probe's data holds no message of this thread, as `ctx thread` shows: it answers with the
    // pointer as its own key and no stored message.
    fs::write(
        rig.cases.join(CASE).join("threads.txt"),
        "echo:C0EXAMPLE01/100\necho:NOPE/1\n",
    )?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let why = "exit 3: eval-run: the case's data holds no message of the thread(s) of: echo:NOPE/1";
    for line in [
        format!("eval: case {CASE} run 1: could not be set up ({why}); trying once more\n"),
        format!("eval: case {CASE} run 1: error: could not be set up twice ({why})\n"),
    ] {
        assert!(printed.contains(&line), "{line}: {printed}");
    }
    assert!(!printed.contains("pass^k"), "{printed}");
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// An answer that names no key at all leaves the run no verdict, before the engine runs: a ctx
/// whose `thread` answers with an empty thread list stands in for one that names none.
#[test]
fn an_answer_naming_no_thread_leaves_the_run_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-keyless-thread")?;
    fs::rename(rig.bin.join("ctx"), rig.bin.join("ctx-rig"))?;
    support::write_executable(
        &rig.bin.join("ctx"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in\n*' thread '*) echo '{{\"data\":{{\"threads\":[]}}}}'; exit 0 ;;\nesac\nexec '{}' \"$@\"\n",
            rig.bin.join("ctx-rig").display()
        ),
    )?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let why = "exit 3: eval-run: ctx thread names no thread for the case's pointers";
    for line in [
        format!("eval: case {CASE} run 1: could not be set up ({why}); trying once more\n"),
        format!("eval: case {CASE} run 1: error: could not be set up twice ({why})\n"),
    ] {
        assert!(printed.contains(&line), "{line}: {printed}");
    }
    assert!(!printed.contains("pass^k"), "{printed}");
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}
