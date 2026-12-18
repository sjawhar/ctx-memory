//! `scripts/eval run` refusing a case or an out directory before any run, and runs left with no
//! verdict: links in a case, an older ctx, an unreadable end state, thread state or window list,
//! and pointers the case's data cannot key.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result};

use super::rig::{tree_hash, Rig, CASE, RECORD};
use super::{printed_line_holds, real_command, refusal_holds, run_line_holds, support, text};

/// Checks that run 1 of case [`CASE`] had no verdict twice: the line of the attempt tried once more
/// and the error after the second, each naming `names` with the exit status 3 and then `figures`.
pub(super) fn no_verdict_twice(printed: &str, names: &[&str], figures: &[&str]) -> Result<()> {
    let mut all = vec!["3"];
    all.extend(figures);
    printed_line_holds(
        printed,
        &format!("eval: case {CASE} run 1: could not be set up "),
        names,
        &all,
    )?;
    printed_line_holds(
        printed,
        &format!("eval: case {CASE} run 1: error: "),
        names,
        &all,
    )
}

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
    no_verdict_twice(&printed, &["symlink", "tree/questions/elsewhere.md"], &[])?;
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// The case's `tree` or `data` being itself a symlink is refused too, and nothing is written
/// through it: a `tree` that links to a directory outside the case would otherwise be committed
/// there (its `.git` written into it), and a window that links out would take the deltas the
/// harness writes.
#[test]
fn a_case_whose_tree_or_data_is_a_link_writes_nothing_through_it() -> Result<()> {
    for (label, link, target, names) in [
        (
            "eval-case-tree-link",
            "tree",
            "real-tree",
            &["tree", "symlink"][..],
        ),
        (
            "eval-case-window-link",
            "data/windows/20261101T010000Z-0000",
            "real-window",
            &["symlink", "data/windows/20261101T010000Z-0000"][..],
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
        // No verdict twice (exit 3), naming the link.
        printed_line_holds(
            &printed,
            &format!("eval: case {CASE} run 1: error: "),
            names,
            &["3"],
        )
        .context(label)?;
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
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: error: "),
        &["symlink", "tree/questions/ext"],
        &["3"],
    )?;
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// A listing that fails is not a listing of none: a `find` that exits non-zero and prints nothing
/// while it lists the copy's symlinks, as one without `-printf` would, leaves the run with no
/// verdict, rather than read as a tree that holds no symlink.
#[test]
fn a_symlink_listing_that_fails_leaves_the_run_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-find-fails")?;
    support::write_executable(
        &rig.bin.join("find"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in\n*' -type l '*) exit 1 ;;\nesac\nexec '{}' \"$@\"\n",
            real_command("find")?.display()
        ),
    )?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    no_verdict_twice(&printed, &["symlinks", "tree"], &[])?;
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// The state a test reads of the repository at `repo`: its commits, its own config and its status.
fn repository_state(repo: &Path) -> Result<String> {
    let mut state = String::new();
    for args in [
        &["log", "--all", "--format=%H %s"][..],
        &["config", "--local", "--list"],
        &["status", "--porcelain"],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()?;
        anyhow::ensure!(output.status.success(), "git {args:?}: {}", text(&output));
        state.push_str(&String::from_utf8_lossy(&output.stdout));
    }
    Ok(state)
}

/// A `.git` anywhere in a case's tree is refused before any git command runs: a gitfile
/// (`gitdir: <path>`) would make the harness's `git init`, `config` and `commit` act on the
/// repository it names, and run that repository's hooks, as a `.git` directory's would. Either
/// leaves the run with no verdict; the repository the gitfile names is unchanged and its
/// pre-commit hook never runs.
#[test]
fn a_case_tree_holding_git_has_no_verdict_and_touches_no_repository() -> Result<()> {
    for (label, entry) in [
        ("eval-case-gitfile", "tree/.git"),
        ("eval-case-git-dir", "tree/questions/.git"),
    ] {
        let rig = Rig::new(label)?;
        let outside = rig.root.join("outside");
        fs::create_dir_all(&outside)?;
        let hook_ran = rig.root.join("hook-ran");
        let git = |args: &[&str]| -> Result<()> {
            let status = Command::new("git")
                .arg("-C")
                .arg(&outside)
                .args(args)
                .status()?;
            anyhow::ensure!(status.success(), "git {args:?}");
            Ok(())
        };
        git(&["init", "-q", "-b", "main"])?;
        fs::write(outside.join("kept.md"), "kept\n")?;
        git(&["add", "kept.md"])?;
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.org",
            "commit",
            "-qm",
            "kept",
        ])?;
        support::write_executable(
            &outside.join(".git/hooks/pre-commit"),
            &format!("#!/bin/sh\n: >'{}'\n", hook_ran.display()),
        )?;
        let entry_path = rig.cases.join(CASE).join(entry);
        if entry == "tree/.git" {
            fs::write(
                &entry_path,
                format!("gitdir: {}\n", outside.join(".git").display()),
            )?;
        } else {
            let copied = Command::new("cp")
                .arg("-R")
                .arg(outside.join(".git"))
                .arg(&entry_path)
                .status()?;
            anyhow::ensure!(copied.success(), "copying a .git into the case");
        }
        let before = repository_state(&outside)?;
        let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
        let printed = text(&output);
        assert_eq!(output.status.code(), Some(1), "{label}: {printed}");
        no_verdict_twice(&printed, &[entry], &[]).context(label)?;
        assert_eq!(rig.calls(), "", "{label}: no runner started: {printed}");
        assert_eq!(
            repository_state(&outside)?,
            before,
            "{label}: the repository changed"
        );
        assert!(!hook_ran.exists(), "{label}: the repository's hook ran");
    }
    Ok(())
}

/// A case's data is its windows and what the fetch writes beside them, never the runner's own
/// state: the harness reads a run's work from `agent-sessions/` and the markers, so a case that
/// held them would start with work done. A stale session result that finished the case's thread,
/// a marker and a page record each leave the run with no verdict, though the runner here starts
/// no session and moves no marker.
#[test]
fn a_case_whose_data_holds_runner_output_has_no_verdict() -> Result<()> {
    for (label, held, body) in [
        (
            "eval-data-sessions",
            "agent-sessions/cycle-old.result.json",
            r#"{"session":"cycle-old","kind":"worker","threads":["echo:C0EXAMPLE01/100"],"done":[{"thread":"echo:C0EXAMPLE01/100","dispositions":[]}],"status":0,"cost":0.01,"turns":1}"#,
        ),
        (
            "eval-data-marker",
            "marker.json",
            r#"{"version":1,"window":"20261125T030000Z-0000","advanced_at":"2026-01-01T00:00:00Z","by":"old"}"#,
        ),
        (
            "eval-data-page",
            "marker-page.json",
            r#"{"version":1,"window":"w","worked":1,"last":{"ts":"2026-01-01T00:00:00Z","pointer":"echo:C0EXAMPLE01/100"},"recorded_at":"2026-01-01T00:00:00Z","by":"old"}"#,
        ),
    ] {
        let rig = Rig::new(label)?;
        let file = rig.cases.join(CASE).join("data").join(held);
        fs::create_dir_all(file.parent().context("a parent")?)?;
        fs::write(&file, format!("{body}\n"))?;
        let output = rig.run(
            "out",
            "1",
            &["--max-cost", "5"],
            &[("STUB_WRITE", "1"), ("STUB_NO_RESULT", "1")],
        )?;
        let printed = text(&output);
        assert_eq!(output.status.code(), Some(1), "{label}: {printed}");
        let named = format!("data/{}", held.split('/').next().unwrap_or(held));
        no_verdict_twice(&printed, &[&named], &[]).context(label)?;
        assert_eq!(rig.calls(), "", "{label}: no runner started: {printed}");
    }
    Ok(())
}

/// Under the windows engine the run starts only once `ctx pending` lists a message of each of the
/// case's threads, when its answer is whole: a whole answer that lists another thread and none of
/// the case's, as one whose marker is already past them would, leaves the run with no verdict
/// before the runner starts, where a run that then did nothing would be read as having nothing
/// left to do.
#[test]
fn a_windows_run_whose_pending_lists_none_of_the_cases_threads_has_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-pending-threads")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5", "--engine", "windows"],
        &[("STUB_WRITE", "1"), ("STUB_PENDING_NO_THREADS", "1")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    no_verdict_twice(&printed, &["pending", "echo:C0EXAMPLE01/100"], &[])?;
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}

/// Only a whole `ctx pending` answer is read for the case's threads. The tree's `[ingest]
/// page_messages = 2` cuts the first answer to the oldest two messages, before the window that
/// holds the case's thread, and leaves the later windows for the next answer; the thread is
/// pending all the same. Such a run reaches the runner and is scored as any other.
#[test]
fn a_windows_run_whose_first_pending_answer_is_cut_reaches_the_runner() -> Result<()> {
    let rig = Rig::new("eval-pending-cut")?;
    let config = rig.cases.join(CASE).join("tree/ctx.toml");
    let mut settings = fs::read_to_string(&config)?;
    settings.push_str("\n[ingest]\npage_messages = 2\n");
    fs::write(&config, settings)?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5", "--engine", "windows"],
        &[("STUB_WRITE", "1"), ("STUB_WINDOWS_SEQ", "0")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    // 2 of 2 expectations met.
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: pass "),
        &[],
        &["2", "2"],
    )?;
    assert_ne!(rig.calls(), "", "the runner never started: {printed}");
    Ok(())
}

/// An answer cut only by a window's page is cut too. The case keeps one window, which holds a
/// message of another thread and, after it, the case's question and its reply (the messages the
/// record quotes); with `[ingest] page_messages = 1` the first answer lists that window by its
/// first page, which ends at the other thread's message, and leaves no later window. The case's
/// thread is pending all the same, so the run reaches the runner and is scored as any other.
#[test]
fn a_windows_run_whose_first_pending_answer_is_one_page_reaches_the_runner() -> Result<()> {
    let rig = Rig::new("eval-pending-page")?;
    let windows = rig.cases.join(CASE).join("data/windows");
    let records = |window: &str| windows.join(window).join("records.jsonl");
    let (question, reply) = ("20261120T010000Z-0000", "20261121T010000Z-0000");
    let own = format!(
        "{}{}",
        fs::read_to_string(records(question))?,
        fs::read_to_string(records(reply))?
    );
    anyhow::ensure!(
        own.contains("\"echo:C0EXAMPLE01/100\"") && own.contains("\"echo:C0EXAMPLE01/101\""),
        "{own}"
    );
    for entry in fs::read_dir(&windows)? {
        let entry = entry?;
        if entry.file_name() != reply {
            fs::remove_dir_all(entry.path())?;
        }
    }
    let other = r#"{"source":"echo","record":{"pointer":"echo:C0EXAMPLE01/700","stream":"C0EXAMPLE01","ts":"2026-11-19T23:00:00Z","author":"example-person","text":"Decision: all builds stay in one region."}}"#;
    fs::write(records(reply), format!("{other}\n{own}"))?;
    let config = rig.cases.join(CASE).join("tree/ctx.toml");
    let mut settings = fs::read_to_string(&config)?;
    settings.push_str("\n[ingest]\npage_messages = 1\n");
    fs::write(&config, settings)?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5", "--engine", "windows"],
        &[("STUB_WRITE", "1"), ("STUB_WINDOWS_SEQ", "0")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    // 2 of 2 expectations met.
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: pass "),
        &[],
        &["2", "2"],
    )?;
    assert_ne!(rig.calls(), "", "the runner never started: {printed}");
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
    // The image's ctx, 0.4.16, and the 0.4.18 the eval reads results by.
    no_verdict_twice(&printed, &["ctx"], &["0.4.16", "0.4.18"])?;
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
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: error: "),
        &["ctx record show", "frontmatter", "questions/broken.md"],
        &["3"],
    )?;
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
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: error: "),
        &["ctx pending", "failed"],
        &["3"],
    )?;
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
        refusal_holds(
            &output,
            2,
            &format!("eval: case {CASE}: "),
            &["labels.json", "source", "labeller"],
            &[],
        )
        .context(bad)?;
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
    // The line expect.txt cannot read, by its number, and what is wrong with it.
    for (n, (bad, names, line)) in [
        (
            format!("{RECORD}\t!changed\tYes\n"),
            &["expect.txt", "changed", "yes", "no"][..],
            "1",
        ),
        (
            format!("# a note\n  \n{RECORD}\tstatus\n"),
            &["expect.txt", "<path>"][..],
            "3",
        ),
    ]
    .iter()
    .enumerate()
    {
        fs::write(&expect, bad)?;
        let output = rig.run(&format!("out-{n}"), "1", &["--max-cost", "5"], &[])?;
        refusal_holds(&output, 2, &format!("eval: case {CASE}: "), names, &[*line])
            .with_context(|| format!("{bad:?}"))?;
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
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: error: "),
        &["thread state", "reviews"],
        &["3"],
    )?;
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

/// A `ctx pending` that answers a cycle with no window array leaves the run with no verdict. The
/// stand-in answers so only the windows the runner reads; the run's first read, of the threads
/// the case starts with (`--threads`), goes to the real ctx.
#[test]
fn a_pending_answer_without_a_window_array_has_no_verdict() -> Result<()> {
    let rig = Rig::new("eval-pending-shape")?;
    support::write_executable(
        &rig.bin.join("ctx"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in\n*' --threads '*) ;;\n*' pending '*) echo '{{\"data\":{{}}}}'; exit 0 ;;\nesac\nexec '{}' \"$@\"\n",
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
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: error: "),
        &["windows", "ctx pending"],
        &["3"],
    )?;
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
    no_verdict_twice(&printed, &["ctx thread", "failed"], &[])?;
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
    // The pointer whose thread the case's data holds no message of.
    no_verdict_twice(&printed, &["message", "echo:NOPE/1"], &[])?;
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
    no_verdict_twice(&printed, &["ctx thread", "no thread"], &[])?;
    assert!(!printed.contains("pass^k"), "{printed}");
    assert_eq!(rig.calls(), "", "no runner started: {printed}");
    Ok(())
}
