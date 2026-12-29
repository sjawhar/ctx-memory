//! The trial's cheap stages, each a check that stops it before a run spends: the overlay and the
//! filter check, the settling map and the joined records it requires, the 1,000-thread guard, the
//! reach stage and its control, and the C3 subset's stop, with the settled rule it and the C3
//! table judge by.

use super::*;
use crate::fixtures::function_in;
use crate::jq_programs::jq_version;

/// The settling map is required: without `--c3-settling` the trial refuses with a usage error,
/// exit 2, before it starts a server or a run, so the reach stage and the subset are never
/// skipped while run B spends.
#[test]
fn the_trial_refuses_to_run_without_a_settling_map() -> Result<()> {
    let rig = Rig::new()?;
    let out = rig.trial_command(false, false, false, None)?.output()?;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("--c3-settling <map.tsv>"),
        "{}",
        stderr(&out)
    );
    for started in ["server-8181", "runs", "out"] {
        assert!(!rig.root.join(started).exists(), "{started}");
    }
    Ok(())
}

/// A run is one replay call, which takes at most 1000 threads, so 1001 trial threads stop the
/// trial before the reach stage and any run. Control: 1000 threads pass the guard, and the trial
/// goes on to the reach stage, which a settling pointer the share does not hold stops before any
/// run. The stand-in answers every pointer with one thread answer, built once.
#[test]
fn more_threads_than_one_replay_call_takes_stop_the_trial_before_the_reach_stage() -> Result<()> {
    for threads in [1001_usize, 1000] {
        let rig = Rig::new()?;
        let keys = std::iter::once("echo:C0EXAMPLE01".to_owned())
            .chain((2..=threads).map(|n| format!("echo:C0EXAMPLE{n:04}")));
        let answer = json!({"data":{"threads":keys
            .map(|key| json!({"thread_key":key,"records":[],"stored_messages":2}))
            .collect::<Vec<_>>()}});
        std::fs::write(rig.root.join("thread-answer"), answer.to_string())?;
        std::fs::write(
            rig.root.join("settling.txt"),
            "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE07/nowhere\n",
        )?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1), "{threads}: {}", stderr(&out));
        let guard = "thread-trial: 1001 trial threads are more than the 1000 one replay call takes";
        if threads > 1000 {
            assert!(stderr(&out).contains(guard), "{}", stderr(&out));
            assert!(!rig.root.join("out/settling.tsv").exists());
        } else {
            assert!(
                !stderr(&out).contains("one replay call takes"),
                "{}",
                stderr(&out)
            );
            assert!(
                stderr(&out).contains("thread-trial: C3 record decisions/other.md has no settling message its extraction reads (echo:C0EXAMPLE07/nowhere not-stored)"),
                "{}",
                stderr(&out)
            );
        }
        assert!(!rig.root.join("runs").exists(), "{threads}");
    }
    Ok(())
}

/// The filter check runs on the overlay's extract.toml and samples before any server starts or
/// any run spends, and a failing check stops the trial there. Control: a passing check is given
/// the overlay's own files, and the trial goes on.
#[test]
fn a_failing_filter_check_stops_the_trial_before_any_run() -> Result<()> {
    let rig = Rig::new()?;
    succeeded(&rig.run(false, false)?)?;
    let checked = std::fs::read_to_string(rig.root.join("filter-checked"))?;
    for file in ["extract.toml", "samples/filter.jsonl"] {
        let text = std::fs::read_to_string(rig.root.join("overlay").join(file))?;
        assert!(checked.contains(&text), "{file}: {checked}");
    }
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("filter-fails"), "")?;
    let out = rig.run(false, false)?;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains(
            "thread-trial: the filter check failed on the overlay; stopping before any run spends"
        ),
        "{}",
        stderr(&out)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 wrong"));
    assert!(!rig.root.join("runs").exists());
    assert!(!rig.root.join("server-8181").exists());
    Ok(())
}

/// The filter stage counts an extract.toml's rules as ctx parses the file: a `[[filter]]` header
/// with a comment after it is still a rule, so the check runs on it.
#[test]
fn a_filter_rule_whose_header_carries_a_comment_is_still_checked() -> Result<()> {
    let rig = Rig::new()?;
    let overlay = rig.root.join("overlay");
    std::fs::write(
        overlay.join("extract.toml"),
        "[meetings]\ntranscript_streams = [\"meet\"]\n\n[[filter]] # the farm's build requests\n\
         name = \"build requests\"\nchannel = \"C0EXAMPLE01\"\npattern = \"^Build request:\"\n",
    )?;
    git(&overlay, &["commit", "-qam", "a commented rule header"])?;
    let commented = git_output(&overlay, &["rev-parse", "HEAD"])?;
    let out = rig
        .command(false, false)?
        .args(["--overlay-commit", &commented])
        .output()?;
    succeeded(&out)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("thread-trial: filter check: 1 rule(s)\n"),
        "{stdout}"
    );
    assert!(rig.root.join("filter-checked").exists(), "{stdout}");
    Ok(())
}

/// When ctx's own `rules` answer for the overlaid tree fails, as it does when the user
/// configuration names a server, the trial stops before any server starts and names ctx's error,
/// which `ctx --json rules` prints on its standard output, not only that the read failed.
#[test]
fn a_failed_rules_read_of_the_overlay_names_ctxs_error() -> Result<()> {
    let rig = Rig::new()?;
    let config = rig.root.join("user-config");
    std::fs::create_dir_all(config.join("ctx"))?;
    std::fs::write(
        config.join("ctx/config.toml"),
        "server = \"http://127.0.0.1:9\"\n",
    )?;
    let out = rig
        .command(false, false)?
        .env("XDG_CONFIG_HOME", &config)
        .output()?;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(
            "thread-trial: ctx rules failed on the overlay's tree: {\"version\":1,\"command\":\"rules\",\"error\":{\"message\":\"--memory (or CTX_MEMORY) names the tree"
        ),
        "{}",
        stderr(&out)
    );
    assert!(!rig.root.join("server-8181").exists());
    Ok(())
}

/// The trial's stop lines print what they quote whole, under the `sh` it runs with: an
/// extract.toml line holding `\c`, which dash's `echo` reads as "print nothing more", reaches
/// the job log in ctx's parse error, and so does the text after it; a usage error quoting an
/// argument with `\c` prints the argument whole too.
#[test]
fn a_stop_line_prints_a_quoted_backslash_c_whole() -> Result<()> {
    let mut rig = Rig::new()?;
    let overlay = rig.root.join("overlay");
    std::fs::write(
        overlay.join("extract.toml"),
        "[meetings]\ntranscript_streams = [\"meet\"]\nzone = \"Pacific\\cTime after the backslash\"\n",
    )?;
    git(&overlay, &["commit", "-qam", "a zone with a backslash-c"])?;
    rig.overlay_commit = git_output(&overlay, &["rev-parse", "HEAD"])?;
    let out = rig.run(false, false)?;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    for whole in [
        "zone = \"Pacific\\cTime after the backslash\"",
        "invalid escape sequence",
    ] {
        assert!(stderr(&out).contains(whole), "{whole}: {}", stderr(&out));
    }
    assert!(!rig.root.join("server-8181").exists());
    let out = rig
        .command(false, false)?
        .args(["--overlay-commit", "abc\\cdef"])
        .output()?;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("'abc\\cdef'"), "{}", stderr(&out));
    Ok(())
}

/// The overlay puts the other repository's schemas, extract.toml, filter samples, ingest notes
/// and rules.md, at the commit the trial names, in place of the base tree's, in one commit on
/// the base, which every run starts from: a schema the base alone holds goes, a file the overlay
/// does not name stays the base's, and the base's records are untouched.
#[test]
fn the_overlay_replaces_the_base_trees_files_in_one_commit_on_the_base() -> Result<()> {
    let rig = Rig::new()?;
    let base = rig.root.join("base");
    std::fs::create_dir_all(base.join("schemas"))?;
    std::fs::write(base.join("schemas/old.yaml"), "type: object\n")?;
    std::fs::write(
        base.join("rules.md"),
        "---\ntype: rules\n---\nBase rules.\n",
    )?;
    std::fs::write(base.join("README.md"), "The base's own.\n")?;
    git(&base, &["add", "."])?;
    git(&base, &["commit", "-qm", "base rules and schemas"])?;
    let original = git_output(&base, &["rev-parse", "HEAD"])?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    let overlaid = summary
        .get("base")
        .and_then(Value::as_str)
        .context("base")?;
    assert_eq!(
        summary.get("overlay_commit"),
        Some(&json!(rig.overlay_commit))
    );
    let tree = rig.root.join("tree-B");
    let cloned = Command::new("git")
        .arg("clone")
        .arg("-q")
        .arg(rig.root.join("out/tree-B.bundle"))
        .arg(&tree)
        .status()?;
    ensure!(cloned.success(), "could not clone tree-B.bundle");
    assert_eq!(
        git_output(&tree, &["rev-parse", &format!("{overlaid}^")])?,
        original
    );
    let show = |path: &str| git_output(&tree, &["show", &format!("{overlaid}:{path}")]);
    for path in [
        "rules.md",
        "extract.toml",
        "ingest-notes.md",
        "samples/filter.jsonl",
        "schemas/meeting.yaml",
    ] {
        assert_eq!(
            show(path)?,
            std::fs::read_to_string(rig.root.join("overlay").join(path))?.trim_end(),
            "{path}"
        );
    }
    assert!(
        show("schemas/old.yaml").is_err(),
        "the base's own schema stayed"
    );
    assert_eq!(show("README.md")?, "The base's own.");
    assert_eq!(
        show("decisions/example.md")?,
        "---\ntype: question\nstatus: open\nsource: echo:C0EXAMPLE01/old\n---\n# Record"
    );
    Ok(())
}

/// An overlay commit the overlay's remote does not hold, and one that lacks a file the overlay
/// names, stop the trial before any server starts.
#[test]
fn the_trial_refuses_an_overlay_commit_it_cannot_read_whole() -> Result<()> {
    let rig = Rig::new()?;
    let missing = "0".repeat(40);
    let out = rig
        .command(false, false)?
        .args(["--overlay-commit", &missing])
        .output()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains(&format!("the overlay remote holds no commit {missing}")),
        "{}",
        stderr(&out)
    );
    let rig = Rig::new()?;
    let overlay = rig.root.join("overlay");
    git(&overlay, &["rm", "-q", "ingest-notes.md"])?;
    git(&overlay, &["commit", "-qm", "no ingest notes"])?;
    let lacking = git_output(&overlay, &["rev-parse", "HEAD"])?;
    let out = rig
        .command(false, false)?
        .args(["--overlay-commit", &lacking])
        .output()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains(&format!("the overlay commit {lacking} lacks one of")),
        "{}",
        stderr(&out)
    );
    assert!(!rig.root.join("server-8181").exists());
    Ok(())
}

/// The reach stage takes a record a join found as reaching its settling message, and says how
/// many records reach theirs with the joins off. Control: with no join finding the record, it
/// reaches nothing, and the trial stops before any run spends, naming why.
#[test]
fn the_reach_stage_counts_joins_and_stops_on_a_record_no_unit_holds() -> Result<()> {
    for joined in [true, false] {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("settling.txt"),
            "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE02/reply\n",
        )?;
        if joined {
            std::fs::write(
                rig.root.join("candidates"),
                "echo:C0EXAMPLE02 decisions/other.md\n",
            )?;
        }
        let out = rig.run(false, false)?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if joined {
            succeeded(&out)?;
            assert!(
                stdout.contains("decisions/other.md\techo:C0EXAMPLE02/reply\ty\t20261127T030000Z-0000\techo:C0EXAMPLE02\ty\ty\tcandidate\tnone\t0\techo:C0EXAMPLE02\n"),
                "{stdout}"
            );
            assert!(
                stdout.contains("thread-trial: reach: 2 of 2 C3 records reach a settling message; with the joins off, 1 of 2\n"),
                "{stdout}"
            );
        } else {
            assert_eq!(out.status.code(), Some(1));
            assert!(
                stderr(&out).contains("thread-trial: C3 record decisions/other.md has no settling message its extraction reads (echo:C0EXAMPLE02/reply not-given); stopping before any run spends"),
                "{}",
                stderr(&out)
            );
            assert!(!rig.root.join("runs").exists());
        }
    }
    Ok(())
}

/// The reach stage takes a record the unit gives as an older value of a metric series, neither
/// given nor a candidate, as reaching its settling message, with the joins on or off: code
/// supersedes it with no verdict. Controls: the series' newest value, which nothing supersedes, a
/// series that holds other records, and another thread's series each reach nothing.
#[test]
fn an_older_value_of_its_threads_metric_series_reaches_its_settling_message() -> Result<()> {
    let newer = "echo:C0EXAMPLE02 metrics/newer.md 2026-11-27\n";
    for (series, reached) in [
        (
            format!("echo:C0EXAMPLE02 decisions/other.md 2026-11-26\n{newer}"),
            true,
        ),
        (
            "echo:C0EXAMPLE02 decisions/other.md 2026-11-28\n".to_owned() + newer,
            false,
        ),
        (
            "echo:C0EXAMPLE02 metrics/older.md 2026-11-26\n".to_owned() + newer,
            false,
        ),
        (
            "echo:C0EXAMPLE09 decisions/other.md 2026-11-26\n\
             echo:C0EXAMPLE09 metrics/newer.md 2026-11-27\n"
                .to_owned(),
            false,
        ),
    ] {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("settling.txt"),
            "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE02/reply\n",
        )?;
        std::fs::write(rig.root.join("series"), &series)?;
        let out = rig.run(false, false)?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if reached {
            succeeded(&out)?;
            assert!(
                stdout.contains("decisions/other.md\techo:C0EXAMPLE02/reply\ty\t20261127T030000Z-0000\techo:C0EXAMPLE02\ty\ty\tseries\tseries\t0\techo:C0EXAMPLE02\n"),
                "{stdout}"
            );
        } else {
            assert_eq!(out.status.code(), Some(1), "{series}");
            assert!(
                stderr(&out).contains("echo:C0EXAMPLE02/reply not-given"),
                "{series}: {}",
                stderr(&out)
            );
        }
    }
    Ok(())
}

/// The C3 subset runs before the windows control and the full runs, and stops the trial there
/// when run subset-B leaves a C3 record as it was or run subset-C, with subset-B's ledger kept,
/// commits. `settled` makes every base record already settled for its type, so a record subset-B
/// leaves as it was is caught by that alone, not by its status. Control: a subset whose records
/// changed and whose second run wrote nothing lets the trial go on to run W.
#[test]
fn the_c3_subset_stops_the_trial_when_a_record_is_unchanged_or_its_second_run_writes() -> Result<()>
{
    for (case, settled, stops) in [
        (None, false, false),
        (Some("subset-unchanged"), false, true),
        (Some("subset-unchanged"), true, true),
        (Some("force-subset-C"), false, true),
    ] {
        let rig = Rig::new()?;
        if let Some(file) = case {
            std::fs::write(rig.root.join(file), "")?;
        }
        if settled {
            for name in ["example", "other"] {
                std::fs::write(
                    rig.root.join(format!("base/decisions/{name}.md")),
                    c3_text("question", "answered", "echo:C0EXAMPLE01/old", "# Record"),
                )?;
            }
            git(
                &rig.root.join("base"),
                &["commit", "-qam", "settled base records"],
            )?;
        }
        let out = rig.run(false, false)?;
        let runs: Vec<String> = rig
            .lines("runs")
            .iter()
            .filter_map(|line| line.split('|').next().map(str::to_owned))
            .collect();
        if stops {
            assert_eq!(out.status.code(), Some(1), "{case:?} settled {settled}");
            let said = stderr(&out);
            assert!(
                said.contains("thread-trial: C3 subset: ")
                    && said.contains("stopping before the windows control and the full runs spend"),
                "{case:?} settled {settled}: {said}"
            );
            if settled {
                assert!(
                    said.contains(
                        "records run subset-B left as they were: decisions/example.md decisions/other.md"
                    ) && said.contains("in a status the settling map does not expect: -"),
                    "{said}"
                );
            }
            assert_eq!(
                runs,
                ["trial-subset-B", "trial-subset-C"],
                "{case:?} settled {settled}"
            );
            assert!(rig.root.join("out/subset.tsv").exists());
        } else {
            succeeded(&out)?;
            assert!(runs.contains(&"trial-W".to_owned()), "{runs:?}");
            assert_eq!(
                std::fs::read_to_string(rig.root.join("out/subset.tsv"))?,
                "record\tstatus_base\tstatus_subset_B\tchanged_subset_B\texpected\tas_expected_subset_B\n\
                 decisions/example.md\topen\tanswered\ty\tsettled\ty\n\
                 decisions/other.md\topen\tanswered\ty\tsettled\ty\n"
            );
        }
    }
    Ok(())
}

/// The C3 subset also stops the trial when run subset-B leaves a C3 record in a status that is
/// not settled for its type, though it changed it: both records rewritten and left `open` stop it
/// after subset-C, before W and B. Control: the same rewrite to `answered`, settled for a
/// question, lets the trial go on.
#[test]
fn the_c3_subset_stops_the_trial_when_subset_b_leaves_a_record_unsettled() -> Result<()> {
    for (status, stops) in [("open", true), ("answered", false)] {
        let rig = Rig::new()?;
        for name in ["example", "other"] {
            std::fs::write(
                rig.root.join(format!("subset-b-{name}")),
                c3_text("question", status, "echo:C0EXAMPLE01/reply", "# Rewritten"),
            )?;
        }
        let out = rig.run(false, false)?;
        let runs: Vec<String> = rig
            .lines("runs")
            .iter()
            .filter_map(|line| line.split('|').next().map(str::to_owned))
            .collect();
        if stops {
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(
                stderr(&out).contains(
                    "records it left in a status the settling map does not expect: decisions/example.md:open decisions/other.md:open"
                ),
                "{}",
                stderr(&out)
            );
            assert_eq!(runs, ["trial-subset-B", "trial-subset-C"]);
        } else {
            succeeded(&out)?;
            assert!(runs.contains(&"trial-B".to_owned()), "{runs:?}");
        }
    }
    Ok(())
}

/// A settling map line may name the statuses its record must end in, `expect=<status>[,<status>]`,
/// and the C3 subset judges the record by them in place of the statuses settled for its type: a
/// record the map expects `open` or `deferred` passes when the run changed it and left it so, and
/// one it expects `open` stops the trial when the run closed it. A record left as it was still
/// stops the trial when its status is the expected one: the run did nothing to it.
#[test]
fn the_c3_subset_judges_a_record_by_the_status_its_map_line_expects() -> Result<()> {
    for (expected, status, stops) in [
        ("open", Some("open"), None),
        ("deferred", Some("deferred"), None),
        ("answered,closed", Some("closed"), None),
        (
            "open",
            Some("answered"),
            Some("does not expect: decisions/example.md:answered;"),
        ),
        (
            "answered",
            Some("open"),
            Some("does not expect: decisions/example.md:open;"),
        ),
        (
            "open",
            None,
            Some("left as they were: decisions/example.md decisions/other.md;"),
        ),
    ] {
        let rig = Rig::new()?;
        // A second line that names the same statuses in another order agrees with the first.
        let again = expected.rsplit(',').collect::<Vec<_>>().join(",");
        std::fs::write(
            rig.root.join("settling.txt"),
            format!(
                "decisions/example.md\techo:C0EXAMPLE01/reply\texpect={expected}\n\
                 decisions/example.md\techo:C0EXAMPLE01/reply\texpect={again}\n\
                 decisions/other.md\techo:C0EXAMPLE01/reply\n"
            ),
        )?;
        match status {
            Some(status) => std::fs::write(
                rig.root.join("subset-b-example"),
                c3_text("question", status, "echo:C0EXAMPLE01/reply", "# Rewritten"),
            )?,
            None => std::fs::write(rig.root.join("subset-unchanged"), "")?,
        }
        let out = rig.run(false, false)?;
        let ran_b = rig
            .lines("runs")
            .iter()
            .any(|line| line.starts_with("trial-B|"));
        match stops {
            Some(why) => {
                assert_eq!(out.status.code(), Some(1), "{expected} {status:?}");
                assert!(
                    stderr(&out).contains(why),
                    "{expected} {status:?}: {}",
                    stderr(&out)
                );
                assert!(!ran_b, "{expected} {status:?}");
            }
            None => {
                succeeded(&out).with_context(|| format!("{expected} {status:?}"))?;
                assert!(ran_b, "{expected} {status:?}");
            }
        }
    }
    Ok(())
}

/// A settling map line whose `expect=` names no status, or a record two lines expect different
/// statuses of, stops the trial before any server starts.
#[test]
fn a_malformed_or_conflicting_expected_status_stops_the_trial() -> Result<()> {
    let line = "decisions/example.md\techo:C0EXAMPLE01/reply";
    for (map, error) in [
        (format!("{line}\texpect=\n"), "c3-settling line 1 is not"),
        (format!("{line}\tjoined\n"), "c3-settling line 1 is not"),
        (
            format!("{line}\texpect=open\n{line}\texpect=closed\ndecisions/other.md\techo:C0EXAMPLE01/reply\n"),
            "the settling map expects different statuses of 1 record(s)",
        ),
    ] {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("settling.txt"), &map)?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1), "{map}");
        assert!(stderr(&out).contains(error), "{map}: {}", stderr(&out));
        assert!(rig.lines("server-starts").is_empty(), "{map}");
    }
    Ok(())
}

/// When the C3 subset stops the trial, what it wrote is kept: `subset-diffs.txt`, in the output
/// and in the job log, holds each C3 record's change in run subset-B and in run subset-C. A commit
/// of subset-C for a thread subset-B held is that thread's first extraction, so it is counted
/// apart from the commits of threads subset-B finished, which a second run must not write.
#[test]
fn a_stopped_c3_subset_keeps_its_diffs_and_counts_a_held_threads_commit_apart() -> Result<()> {
    for (held, commits, b, c) in [
        (
            true,
            "commits of run subset-C: 0, and 1 more for threads run subset-B held;",
            "(no change)",
            "+status: answered",
        ),
        (
            false,
            "commits of run subset-C: 1, and 0 more for threads run subset-B held;",
            "+status: answered",
            "+second run",
        ),
    ] {
        let rig = Rig::new()?;
        if held {
            std::fs::write(rig.root.join("held"), "subset-B echo:C0EXAMPLE01\n")?;
        } else {
            std::fs::write(rig.root.join("force-subset-C"), "")?;
        }
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1), "held {held}");
        assert!(
            stderr(&out).contains(commits),
            "held {held}: {}",
            stderr(&out)
        );
        let diffs = std::fs::read_to_string(rig.root.join("out/subset-diffs.txt"))?;
        let example = diffs
            .split("=== ")
            .find(|section| section.starts_with("decisions/example.md\n"))
            .context("no section of the record")?;
        let (first, second) = example
            .split_once("--- subset-C subset-B..subset-C\n")
            .context("no subset-C part")?;
        assert!(
            first.contains("--- subset-B base..subset-B\n") && first.contains(b),
            "{diffs}"
        );
        assert!(second.contains(c), "{diffs}");
        let printed = String::from_utf8_lossy(&out.stdout);
        assert!(
            printed.contains("thread-trial: begin subset-diffs.txt\n=== decisions/"),
            "{printed}"
        );
    }
    Ok(())
}

/// The overlay commit may hold C3 records as they stood before a message settled them, under
/// `trial/c3-base/` as `<record path>.txt`, for a record the base tree has since settled: the trial
/// lays each over its base, so the runs have something to do. A file there under a record's own
/// name, which the tree that holds it would read as a second record, stops the trial, and so does
/// one that names no record of the base tree, or one the settling map does not hold.
#[test]
fn a_c3_record_is_laid_over_the_base_as_it_stood_before_it_was_settled() -> Result<()> {
    let earlier = c3_text("question", "open", "echo:C0EXAMPLE01/old", "# Before");
    for (path, error) in [
        ("decisions/example.md.txt", None),
        (
            "decisions/example.md",
            Some("trial/c3-base holds 1 file(s) not named <record path>.txt"),
        ),
        (
            "decisions/nowhere.md.txt",
            Some("trial/c3-base holds 1 file(s) that are no record of the base tree"),
        ),
        (
            "decisions/notes.md.txt",
            Some("trial/c3-base holds 1 record(s) the settling map does not name"),
        ),
    ] {
        let mut rig = Rig::new()?;
        let settled = c3_text("question", "answered", "echo:C0EXAMPLE01/old", "# Settled");
        for name in ["example", "notes"] {
            std::fs::write(rig.root.join(format!("base/decisions/{name}.md")), &settled)?;
        }
        git(&rig.root.join("base"), &["add", "."])?;
        git(&rig.root.join("base"), &["commit", "-qm", "settled since"])?;
        let file = rig.root.join("overlay/trial/c3-base").join(path);
        std::fs::create_dir_all(file.parent().context("a folder")?)?;
        std::fs::write(&file, &earlier)?;
        rig.overlay_private(Some("# No private C3 row, and a record to lay.\n"))?;
        let out = rig.run(false, false)?;
        match error {
            Some(error) => {
                assert_eq!(out.status.code(), Some(1), "{path}");
                assert!(stderr(&out).contains(error), "{path}: {}", stderr(&out));
                assert!(rig.lines("server-starts").is_empty(), "{path}");
            }
            None => {
                succeeded(&out)?;
                let subset = std::fs::read_to_string(rig.root.join("out/subset.tsv"))?;
                assert!(
                    subset.contains("decisions/example.md\topen\tanswered\ty\tsettled\ty\n"),
                    "{subset}"
                );
            }
        }
    }
    Ok(())
}

/// The reach stage's control: with the joins off, it must miss each record `--joined-records`
/// names. `decisions/other.md`, which only a join reaches, passes it, and summary.json and the
/// C3 line say the control ran; `decisions/example.md`, which its own thread's unit holds, stops
/// the trial before any run, named with the settling message and the thread that reached it.
#[test]
fn the_reach_control_stops_the_trial_when_the_joins_off_reach_reaches_a_joined_record() -> Result<()>
{
    for (joined, stops) in [
        ("decisions/other.md", false),
        ("decisions/example.md", true),
    ] {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("settling.txt"),
            "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE02/reply\n",
        )?;
        std::fs::write(
            rig.root.join("candidates"),
            "echo:C0EXAMPLE02 decisions/other.md\n",
        )?;
        std::fs::write(rig.root.join("joined.txt"), format!("{joined}\n"))?;
        let out = rig.run(false, false)?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let reached = u8::from(stops);
        assert!(
            stdout.contains(&format!(
                "thread-trial: reach control: with the joins off, {reached} of 1 joined records reach a settling message\n"
            )),
            "{stdout}"
        );
        if stops {
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(
                stderr(&out).contains(
                    "thread-trial: reach control: with the joins off, decisions/example.md reaches its settling message echo:C0EXAMPLE01/reply through thread echo:C0EXAMPLE01 (record); only a join may reach it"
                ),
                "{}",
                stderr(&out)
            );
            assert!(!rig.root.join("runs").exists());
        } else {
            succeeded(&out)?;
            assert_eq!(
                rig.json("summary.json")?.get("reach_control"),
                Some(&json!({"run": true, "named": 1, "reached": 0}))
            );
            assert!(stdout.contains(", reach control: run\n"), "{stdout}");
        }
    }
    Ok(())
}

/// An empty `--joined-records` file names no record, so the reach control is not run: the trial
/// says so, goes on with the exit it would have had, and records it in summary.json and on the C3
/// line, so whoever reads C3 sees the control did not run.
#[test]
fn an_empty_joined_records_file_runs_no_reach_control_and_says_so() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("joined.txt"), "")?;
    let out = rig.run(false, false)?;
    succeeded(&out)?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        stdout.contains("thread-trial: reach control not run: --joined-records names no record\n"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("joined records reach a settling message"),
        "{stdout}"
    );
    assert_eq!(
        rig.json("summary.json")?.get("reach_control"),
        Some(&json!({"run": false, "named": 0, "reached": 0}))
    );
    assert!(stdout.contains(", reach control: not run\n"), "{stdout}");
    Ok(())
}

/// The overlay commit's `trial/c3-private.txt` holds C3 rows that no file of this repository may
/// name, in the settling map's line format, and the trial merges it before the reach stage: its
/// records join the C3 records and the records list, its lines the settling map, and each record
/// a line marks `joined` the reach control, beside the records `--joined-records` names. Here two
/// synthetic records with three settling pointers: `decisions/private-a.md`, which only a join
/// reaches, and `decisions/private-b.md`, which its own thread's unit holds. Marked, private-a
/// passes the control, which then names 2 records, unmarked private-b not among them, and every
/// list holds both; marked instead, private-b stops the trial before any run, as a joined record
/// the joins-off reach reaches. `decisions/notes.md` is in `--records` and not in `--c3-records`:
/// it stays a row of `records.tsv` and is no C3 record of `subset.tsv`.
#[test]
fn trial_c3_private_txt_is_merged_into_the_lists_and_its_joined_rows_into_the_reach_control(
) -> Result<()> {
    for marked in ["decisions/private-a.md", "decisions/private-b.md"] {
        let rig = rig_with_two_private_rows(marked)?;
        let out = rig.run(false, false)?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            stdout.contains(&format!(
                "thread-trial: trial/c3-private.txt of {}: 2 C3 records, 3 settling pointers, 1 joined\n",
                rig.overlay_commit
            )),
            "{stdout}"
        );
        let pairs: Vec<String> = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?
            .lines()
            .skip(1)
            .map(|line| line.split('\t').take(2).collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            pairs,
            [
                "decisions/example.md echo:C0EXAMPLE01/reply",
                "decisions/other.md echo:C0EXAMPLE02/reply",
                "decisions/private-a.md echo:C0EXAMPLE02/reply",
                "decisions/private-b.md echo:C0EXAMPLE01/reply",
                "decisions/private-b.md echo:C0EXAMPLE02/reply",
            ]
        );
        assert!(
            stdout.contains("thread-trial: reach: 4 of 4 C3 records reach a settling message; with the joins off, 2 of 4\n"),
            "{stdout}"
        );
        let reached = u8::from(marked == "decisions/private-b.md");
        assert!(
            stdout.contains(&format!(
                "thread-trial: reach control: with the joins off, {reached} of 2 joined records reach a settling message\n"
            )),
            "{stdout}"
        );
        if reached == 1 {
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(
                stderr(&out).contains(
                    "thread-trial: reach control: with the joins off, decisions/private-b.md reaches its settling message echo:C0EXAMPLE01/reply through thread echo:C0EXAMPLE01 (record); only a join may reach it"
                ),
                "{}",
                stderr(&out)
            );
            assert!(!rig.root.join("runs").exists());
            continue;
        }
        succeeded(&out)?;
        assert_eq!(
            rig.json("summary.json")?.get("reach_control"),
            Some(&json!({"run": true, "named": 2, "reached": 0}))
        );
        let first_column = |file: &str| -> Result<Vec<String>> {
            Ok(std::fs::read_to_string(rig.root.join("out").join(file))?
                .lines()
                .skip(1)
                .filter_map(|line| line.split('\t').next().map(str::to_owned))
                .collect())
        };
        assert_eq!(
            first_column("records.tsv")?,
            [
                "decisions/example.md",
                "decisions/other.md",
                "decisions/notes.md",
                "decisions/private-a.md",
                "decisions/private-b.md",
            ]
        );
        assert_eq!(
            first_column("subset.tsv")?,
            [
                "decisions/example.md",
                "decisions/other.md",
                "decisions/private-a.md",
                "decisions/private-b.md",
            ]
        );
    }
    Ok(())
}

/// The rig of the merge test above: `decisions/private-a.md`, `decisions/private-b.md` and
/// `decisions/notes.md` committed to the base, notes in `--records` only, the two private records
/// in the overlay's `trial/c3-private.txt` with three settling pointers (`marked` carrying
/// `joined`), a public settling map and joined records of their own, and `--c3-expected 4`.
fn rig_with_two_private_rows(marked: &str) -> Result<Rig> {
    let mut rig = Rig::new()?;
    let base = rig.root.join("base");
    for name in ["private-a", "private-b", "notes"] {
        std::fs::write(
            base.join(format!("decisions/{name}.md")),
            c3_text("question", "open", "echo:C0EXAMPLE01/old", "# Record"),
        )?;
    }
    git(&base, &["add", "decisions"])?;
    git(&base, &["commit", "-qm", "three more records"])?;
    std::fs::write(
        rig.root.join("records.txt"),
        "decisions/example.md\ndecisions/other.md\ndecisions/notes.md\n",
    )?;
    rig.c3_expected = Some(4);
    std::fs::write(
        rig.root.join("settling.txt"),
        "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE02/reply\n",
    )?;
    std::fs::write(rig.root.join("joined.txt"), "decisions/other.md\n")?;
    std::fs::write(
        rig.root.join("candidates"),
        "echo:C0EXAMPLE02 decisions/other.md\necho:C0EXAMPLE02 decisions/private-a.md\n",
    )?;
    std::fs::write(rig.root.join("more-records"), "private-a private-b\n")?;
    let mark = |record: &str| if record == marked { "\tjoined" } else { "" };
    rig.overlay_private(Some(&format!(
        "# Two synthetic rows.\n\
         decisions/private-a.md\techo:C0EXAMPLE02/reply{}\n\
         decisions/private-b.md\techo:C0EXAMPLE01/reply{}\n\
         decisions/private-b.md\techo:C0EXAMPLE02/reply\n",
        mark("decisions/private-a.md"),
        mark("decisions/private-b.md"),
    )))?;
    Ok(rig)
}

/// The overlay commit must hold a readable `trial/c3-private.txt` that brings the settling map to
/// exactly the `--c3-expected` C3 records: without one, with a line that is not
/// `<record path><TAB><pointer>` with an optional `<TAB>joined`, with a line on a record the base
/// tree does not hold, with a record the public settling map already names, with one that leaves
/// rows out (only comments, against an expected 15) or with one that adds a record the count does
/// not have, the trial stops before it starts a server or asks a model anything. Without
/// `--c3-expected` it refuses with a usage error.
#[test]
fn the_trial_stops_before_any_request_without_a_readable_trial_c3_private_txt() -> Result<()> {
    let public = "decisions/example.md\ndecisions/other.md\n";
    for (text, expected, records, error) in [
        (None, 2, public, "has no trial/c3-private.txt".to_owned()),
        (
            Some("# One row.\ndecisions/example.md\techo:C0EXAMPLE01/reply\tjoin-only\n"),
            2,
            public,
            "trial/c3-private.txt line 2 is not \"<record path><TAB><pointer>\" with an optional \"<TAB>joined\"".to_owned(),
        ),
        (
            Some("# Every private row is left out.\n"),
            15,
            public,
            "the settling map holds 2 C3 records with trial/c3-private.txt's, not the 15 --c3-expected names; stopping before any server starts".to_owned(),
        ),
        (
            Some("decisions/private-d.md\techo:C0EXAMPLE01/reply\n"),
            2,
            public,
            "the settling map holds 3 C3 records with trial/c3-private.txt's, not the 2 --c3-expected names; stopping before any server starts".to_owned(),
        ),
        (
            Some("decisions/nowhere.md\techo:C0EXAMPLE01/reply\n"),
            3,
            public,
            "trial/c3-private.txt line 1 names a record the base tree does not hold".to_owned(),
        ),
        (
            Some("decisions/other.md\techo:C0EXAMPLE02/reply\n"),
            2,
            public,
            "trial/c3-private.txt names 1 record(s) a public list names too".to_owned(),
        ),
        (
            Some("decisions/private-d.md\techo:C0EXAMPLE01/reply\n"),
            3,
            "decisions/example.md\ndecisions/other.md\ndecisions/private-d.md\n",
            "trial/c3-private.txt names 1 record(s) a public list names too".to_owned(),
        ),
    ] {
        let mut rig = Rig::new()?;
        let base = rig.root.join("base");
        std::fs::write(
            base.join("decisions/private-d.md"),
            c3_text("question", "open", "echo:C0EXAMPLE01/old", "# Record"),
        )?;
        git(&base, &["add", "decisions"])?;
        git(&base, &["commit", "-qm", "a record no public list names"])?;
        std::fs::write(rig.root.join("records.txt"), records)?;
        rig.overlay_private(text)?;
        rig.c3_expected = Some(expected);
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        let error = if text.is_none() {
            format!("the overlay commit {} {error}", rig.overlay_commit)
        } else {
            error
        };
        assert!(stderr(&out).contains(&error), "{}", stderr(&out));
        for started in ["server-8181", "runs", "extracts"] {
            assert!(!rig.root.join(started).exists(), "{started}");
        }
    }
    let mut rig = Rig::new()?;
    rig.c3_expected = None;
    let out = rig.run(false, false)?;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("--c3-expected <n>"),
        "{}",
        stderr(&out)
    );
    assert!(!rig.root.join("server-8181").exists());
    // A count is a whole number without a leading zero: 0 is one (an empty population, which
    // C3 reads as UNKNOWN), and letters and 015 are usage errors. An empty value is the missing
    // flag above.
    let rig = Rig::new()?;
    for value in ["15x", "015"] {
        let out = rig
            .command(false, false)?
            .args(["--c3-expected", value])
            .output()?;
        assert_eq!(out.status.code(), Some(2), "{value:?}: {}", stderr(&out));
        assert!(
            stderr(&out).contains(&format!(
                "--c3-expected must be a whole number with no leading zero: '{value}'"
            )),
            "{value:?}: {}",
            stderr(&out)
        );
    }
    assert!(!rig.root.join("server-8181").exists());
    Ok(())
}

/// A private row must name a record, a file of the base tree: a folder whose name looks like a
/// record's stops the trial before any server starts, as a missing record does.
#[test]
fn a_private_row_on_a_folder_of_the_base_tree_stops_the_trial() -> Result<()> {
    let mut rig = Rig::new()?;
    let base = rig.root.join("base");
    std::fs::create_dir_all(base.join("decisions/folder.md"))?;
    std::fs::write(
        base.join("decisions/folder.md/inner.md"),
        c3_text("question", "open", "echo:C0EXAMPLE01/old", "# Record"),
    )?;
    git(&base, &["add", "decisions"])?;
    git(&base, &["commit", "-qm", "a folder named like a record"])?;
    rig.overlay_private(Some("decisions/folder.md\techo:C0EXAMPLE01/reply\n"))?;
    rig.c3_expected = Some(3);
    let out = rig.run(false, false)?;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out)
            .contains("trial/c3-private.txt line 1 names a record the base tree does not hold"),
        "{}",
        stderr(&out)
    );
    assert!(!rig.root.join("server-8181").exists());
    Ok(())
}

/// `ctx thread --record` refuses a record the tree does not hold, with its error on standard
/// output. A record of the records list the tree lacks stops the trial, naming the record and
/// ctx's answer, where the trial used to end with no line saying why.
#[test]
fn a_records_list_record_the_tree_lacks_stops_the_trial_named() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
        rig.root.join("records.txt"),
        "decisions/example.md\ndecisions/other.md\ndecisions/nowhere.md\n",
    )?;
    let out = rig.run(false, false)?;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(
            "thread-trial: ctx refused the threads of record decisions/nowhere.md: {\"version\":1,\"command\":\"thread\",\"error\":{\"message\":\"decisions/nowhere.md names no record of this tree\"}}"
        ),
        "{}",
        stderr(&out)
    );
    assert!(!rig.root.join("runs").exists());
    Ok(())
}

/// Each record `--joined-records` names must be a record of the settling map: one that is not
/// stops the trial before it starts a server.
#[test]
fn the_trial_refuses_a_joined_record_the_settling_map_does_not_name() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("joined.txt"), "decisions/nowhere.md\n")?;
    let out = rig.run(false, false)?;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(
            "thread-trial: joined-records names records the settling map does not: decisions/nowhere.md"
        ),
        "{}",
        stderr(&out)
    );
    assert!(!rig.root.join("server-8181").exists());
    Ok(())
}

/// What `settled($type; $status)`, as `runner/thread-trial.sh`'s `settled_def` prints it, answers
/// for each `[type, status]` pair of `values`, in order, under the jq this suite runs.
fn trial_settled(values: &[Value]) -> Result<Vec<bool>> {
    let script = std::fs::read_to_string(repo().join("runner/thread-trial.sh"))?;
    let function =
        function_in(&script, "settled_def")?.context("thread-trial.sh defines no settled_def")?;
    let definition = Command::new("sh")
        .arg("-c")
        .arg(format!("{function}\nsettled_def"))
        .output()?;
    ensure!(definition.status.success(), "settled_def failed");
    let out = Command::new("jq")
        .arg("-nc")
        .args(["--argjson", "values"])
        .arg(serde_json::to_string(values)?)
        .arg(format!(
            "{} $values | map(settled(.[0]; .[1]))",
            String::from_utf8(definition.stdout)?
        ))
        .output()
        .context("running jq")?;
    ensure!(
        out.status.success(),
        "jq failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Vec<bool> = serde_json::from_slice(&out.stdout)?;
    ensure!(answers.len() == values.len(), "jq answered {answers:?}");
    Ok(answers)
}

/// The trial's `settled($type; $status)` (`thread-trial.sh`, `settled_def`) takes a
/// status that ends a record's item and no other, for each record type. The rows are every
/// status the tree's record schemas (`schemas/<type>.yaml`) list for the type, and the ones the
/// extractor's status table writes (`src/extract/inventory.rs`). Settled: a commitment
/// `completed`, a question `answered`, a decision `decided`, any of them `closed` or
/// `superseded`; a meeting `held`, `cancelled` or `unconfirmed`; a metric `superseded`. Not
/// settled: what `ctx open` still lists (`open` and `deferred`, and a meeting `open` or
/// `scheduled`), a metric `current`, and a question `not_found`, which records a search that
/// found nothing rather than a message that settled it.
#[test]
fn settled_takes_the_statuses_that_end_each_types_item_and_no_other() -> Result<()> {
    let cases = [
        ("commitment", "open", false),
        ("commitment", "completed", true),
        ("commitment", "deferred", false),
        ("commitment", "superseded", true),
        ("commitment", "closed", true),
        ("question", "open", false),
        ("question", "answered", true),
        ("question", "deferred", false),
        ("question", "superseded", true),
        ("question", "closed", true),
        ("question", "not_found", false),
        ("decision", "open", false),
        ("decision", "decided", true),
        ("decision", "deferred", false),
        ("decision", "superseded", true),
        ("decision", "closed", true),
        ("meeting", "scheduled", false),
        ("meeting", "held", true),
        ("meeting", "cancelled", true),
        ("meeting", "unconfirmed", true),
        ("meeting", "open", false),
        ("metric", "current", false),
        ("metric", "superseded", true),
        ("person", "open", false),
        ("person", "superseded", true),
    ];
    let values: Vec<Value> = cases
        .iter()
        .map(|(kind, status, _)| json!([kind, status]))
        .collect();
    let taken = trial_settled(&values)?;
    let wrong: Vec<String> = cases
        .iter()
        .zip(&taken)
        .filter(|((_, _, want), got)| want != *got)
        .map(|((kind, status, want), _)| format!("{kind} {status}: want {want}"))
        .collect();
    ensure!(
        wrong.is_empty(),
        "under {}, settled:\n{}",
        jq_version()?,
        wrong.join("\n")
    );
    Ok(())
}
