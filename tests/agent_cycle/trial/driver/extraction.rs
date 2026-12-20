//! The trial's stages on `ctx extract`: the overlay and the filter check, the reach stage and the
//! C3 subset before any full run, run W's exit from its end state, the ledger reset at run B's
//! start and kept for run C, run Cprime with the ledger removed, commits attributed to threads by
//! their `Ctx-Thread` trailer, the cost lines C5 reads, the turns counted from the `message_end`
//! lines, and the join 3 misses counted by zone.

use super::*;

/// One `message_end` line of thread `key` in session `session`, as `ctx extract` prints it.
fn turn(
    session: &str,
    key: &str,
    stop: &str,
    cost: f64,
    usage: [u64; 3],
    duration_ms: u64,
) -> Value {
    let [input, cache_read, cache_write] = usage;
    json!({"type":"message_end","severity":"INFO","session":session,"thread":key,"cost":cost,
        "usage":{"input":input,"cacheRead":cache_read,"cacheWrite":cache_write,"output":100},
        "message":{"role":"assistant","stopReason":stop},"tool_calls":0,"duration_ms":duration_ms})
}

/// The `extract_end` line that ends thread `key`'s lines.
fn ended(key: &str) -> Value {
    json!({"type":"extract_end","thread":key,"covered_through":"20261127T020000Z-0000"})
}

fn write_lines(rig: &Rig, name: &str, lines: &[Value]) -> Result<()> {
    std::fs::write(
        rig.root.join(name),
        lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )?;
    Ok(())
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A run W whose first cycle fails and whose second drains every window exits 0: its exit is the
/// state it ends in, not a failure it got past. The trial logs each cycle's exit and succeeds.
#[test]
fn w_with_one_failed_cycle_and_then_a_cycle_that_drains_exits_0() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("w-cycles"), "2")?;
    std::fs::write(rig.root.join("w-fail-at"), "1")?;
    let out = rig.run(false, false)?;
    succeeded(&out)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(summary.pointer("/runs/W/exit"), Some(&json!(0)));
    assert_eq!(summary.pointer("/runs/W/cycles"), Some(&json!(2)));
    assert_eq!(summary.pointer("/runs/W/windows_left"), Some(&json!(0)));
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in [
        "thread-trial: W cycle 1 exited 1\n",
        "thread-trial: W cycle 2 exited 0\n",
    ] {
        assert!(stdout.contains(line), "{stdout}");
    }
    Ok(())
}

/// A run W that leaves windows exits 1, and the trial fails: two cycles that moved neither the
/// marker nor its page stop it with a window still waiting.
#[test]
fn w_that_leaves_windows_exits_1() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("w-stuck"), "")?;
    let out = rig.run(false, false)?;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("moved neither the marker nor the page"));
    let summary = rig.json("summary.json")?;
    assert_eq!(summary.pointer("/runs/W/exit"), Some(&json!(1)));
    assert_eq!(summary.pointer("/runs/W/cycles"), Some(&json!(2)));
    assert_eq!(summary.pointer("/runs/W/windows_left"), Some(&json!(1)));
    Ok(())
}

/// C3's table reads run B's extraction from its lines and its ledger: `verdict_B` is each run-B
/// commit that changed the record, by the thread its trailer names and the status after it;
/// `omitted_B` the messages the cap left out of the settling thread's unit as run B built it;
/// `held_B` whether that thread has no ledger entry after run B. Control: a thread run B held,
/// whose unit left 3 messages out, gives the record no trace, `y` and 3, and the treatment
/// fails.
#[test]
fn c3_table_reads_run_bs_verdict_omitted_and_held_from_its_lines() -> Result<()> {
    for held in [false, true] {
        let rig = Rig::new()?;
        if held {
            std::fs::write(rig.root.join("held"), "B echo:C0EXAMPLE01\n")?;
            std::fs::write(rig.root.join("unit-omitted"), "3")?;
        }
        let out = rig.run(false, false)?;
        if held {
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(
                stderr(&out).contains(
                    "thread-trial: run B: 1 thread(s) have no ledger entry, held or never ended: echo:C0EXAMPLE01"
                ),
                "{}",
                stderr(&out)
            );
        } else {
            succeeded(&out)?;
        }
        let text = std::fs::read_to_string(rig.root.join("out/c3.tsv"))?;
        let header: Vec<&str> = text.lines().next().context("header")?.split('\t').collect();
        assert_eq!(
            header.get(VERDICT_B..=HELD_B),
            Some(&["verdict_B", "omitted_B", "held_B"][..])
        );
        assert!(
            !header.iter().any(|column| column.starts_with("review")),
            "{text}"
        );
        let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
        let expected = if held {
            ["-", "3", "y", "fail"]
        } else {
            ["echo:C0EXAMPLE01:answered", "0", "n", "candidate"]
        };
        assert_eq!(
            [
                c3_field(&row, VERDICT_B)?,
                c3_field(&row, OMITTED_B)?,
                c3_field(&row, HELD_B)?,
                c3_field(&row, TREATMENT)?
            ],
            expected,
            "held {held}: {text}"
        );
    }
    Ok(())
}

/// A commit with no `Ctx-Thread` trailer, or one naming a thread that is not of its run, counts as
/// unexplained and fails the trial; the same commit with its thread's trailer does not.
#[test]
fn a_commit_with_no_trailer_counts_as_unexplained_and_one_with_a_trailer_does_not() -> Result<()> {
    for (trailer, unexplained) in [(None, 0), (Some(""), 1), (Some("echo:C0EXAMPLE99"), 1)] {
        let rig = Rig::new()?;
        if let Some(thread) = trailer {
            std::fs::write(rig.root.join("trailer-B"), thread)?;
        }
        let out = rig.run(false, false)?;
        assert_eq!(
            rig.json("summary.json")?
                .pointer("/runs/B/commits_unexplained"),
            Some(&json!(unexplained)),
            "{trailer:?}"
        );
        if unexplained == 0 {
            succeeded(&out)?;
        } else {
            assert_eq!(out.status.code(), Some(1), "{trailer:?}");
            assert!(
                stderr(&out).contains(
                    "thread-trial: run B has 1 commit(s) with no Ctx-Thread trailer naming a thread of the run"
                ),
                "{}",
                stderr(&out)
            );
        }
    }
    Ok(())
}

/// Run B starts from an empty ledger, though the subset left an entry for its thread, and makes
/// a request for every thread; run C, with B's ledger kept, makes none and costs only cost-0
/// skipped lines; run Cprime, with the ledger removed, makes a request for every thread again.
#[test]
fn run_c_with_the_kept_ledger_makes_no_request() -> Result<()> {
    let rig = Rig::new()?;
    succeeded(&rig.run(false, false)?)?;
    let requests = rig.lines("requests");
    let of = |execution: &str| -> Vec<String> {
        requests
            .iter()
            .filter_map(|line| line.strip_prefix(&format!("{execution} ")))
            .map(str::to_owned)
            .collect()
    };
    let every = ["echo:C0EXAMPLE01", "echo:C0EXAMPLE02"];
    assert_eq!(of("trial-subset-B"), ["echo:C0EXAMPLE01"], "{requests:?}");
    assert!(of("trial-subset-C").is_empty(), "{requests:?}");
    assert_eq!(of("trial-B"), every, "{requests:?}");
    assert!(of("trial-C").is_empty(), "{requests:?}");
    assert_eq!(of("trial-Cprime"), every, "{requests:?}");
    let summary = rig.json("summary.json")?;
    assert_eq!(summary.pointer("/runs/C/model_turns"), Some(&json!(0)));
    assert_eq!(summary.pointer("/runs/C/cost"), Some(&json!(0)));
    assert_eq!(summary.pointer("/runs/C/complete"), Some(&json!(true)));
    let report = std::fs::read_to_string(rig.root.join("out/report-C.tsv"))?;
    for key in every {
        assert!(
            report.contains(&format!("{key}\ttrial-C.t")) && report.contains("\tskipped\t0\t"),
            "{report}"
        );
    }
    Ok(())
}

/// Run Cprime, the second extraction with the ledger removed, fails the trial when it adds a
/// record, which a second run must not write; a record it only changes is reported in its
/// changed puts and fails nothing.
#[test]
fn run_cprime_fails_when_it_writes_a_new_record() -> Result<()> {
    for (case, fails) in [("cprime-new", true), ("cprime-change", false)] {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join(case), "")?;
        let out = rig.run(false, false)?;
        let summary = rig.json("summary.json")?;
        if fails {
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(
                stderr(&out).contains(
                    "thread-trial: run Cprime, with the ledger removed, added records a second run must not write: decisions/new.md"
                ),
                "{}",
                stderr(&out)
            );
            assert_eq!(
                summary.get("cprime_new_records"),
                Some(&json!(["decisions/new.md"]))
            );
            assert_eq!(summary.pointer("/runs/Cprime/new_records"), Some(&json!(1)));
        } else {
            succeeded(&out)?;
            assert_eq!(summary.get("cprime_new_records"), Some(&json!([])));
            assert_eq!(summary.pointer("/runs/Cprime/new_records"), Some(&json!(0)));
            assert_eq!(
                summary.pointer("/runs/Cprime/changed_puts"),
                Some(&json!(1))
            );
        }
    }
    Ok(())
}

/// C5 reads a cost line for every thread a run takes. A filtered thread's cost-0 `message_end`
/// line is its cost line, so a run of one called thread and one filtered thread passes; the
/// control, the same run with the filtered line removed, has a thread with no cost line, and
/// fails C5 and the trial, naming it.
#[test]
fn a_thread_with_no_cost_line_fails_c5_and_a_filtered_cost_0_line_passes_it() -> Result<()> {
    for filtered_line in [true, false] {
        let rig = Rig::new()?;
        let mut lines = vec![
            turn(
                "trial-B.t1",
                "echo:C0EXAMPLE01",
                "toolUse",
                0.5,
                [1000, 0, 0],
                30000,
            ),
            ended("echo:C0EXAMPLE01"),
        ];
        if filtered_line {
            lines.push(turn(
                "trial-B.t2",
                "echo:C0EXAMPLE02",
                "filtered",
                0.0,
                [0, 0, 0],
                200,
            ));
        }
        lines.push(ended("echo:C0EXAMPLE02"));
        write_lines(&rig, "lines-B", &lines)?;
        let out = rig.run(false, false)?;
        let summary = rig.json("summary.json")?;
        if filtered_line {
            succeeded(&out)?;
            assert_eq!(summary.pointer("/runs/B/no_cost_line"), Some(&json!([])));
            assert_eq!(summary.pointer("/runs/B/complete"), Some(&json!(true)));
        } else {
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(
                stderr(&out)
                    .contains("thread-trial: run B has no cost line for:\necho:C0EXAMPLE02\n"),
                "{}",
                stderr(&out)
            );
            assert_eq!(
                summary.pointer("/runs/B/no_cost_line"),
                Some(&json!(["echo:C0EXAMPLE02"]))
            );
            assert_eq!(summary.pointer("/runs/B/complete"), Some(&json!(false)));
        }
    }
    Ok(())
}

/// Run B's turns are its model calls: of five `message_end` lines (two calls of one thread, a
/// call of another that ended in a 429, a skipped thread and a filtered one), three are calls,
/// one of them rate limited, and each call's input a minute is its own tokens over its own
/// minutes, so the median and the most come from the three calls' usage alone. The per-thread
/// report gives the skipped and the filtered thread 0 turns. Counting every line would give 5
/// turns and a median of 0.
#[test]
fn turns_input_per_minute_and_rate_limits_count_only_model_calls() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
        rig.root.join("threads.txt"),
        (1..=4)
            .map(|n| format!("echo:C0EXAMPLE0{n}/reply"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )?;
    let lines = [
        turn(
            "trial-B.t1",
            "echo:C0EXAMPLE01",
            "toolUse",
            0.25,
            [1000, 3000, 200],
            60000,
        ),
        turn(
            "trial-B.t1",
            "echo:C0EXAMPLE01",
            "toolUse",
            0.25,
            [2000, 6000, 0],
            30000,
        ),
        ended("echo:C0EXAMPLE01"),
        json!({"type":"message_end","severity":"WARNING","session":"trial-B.t2","thread":"echo:C0EXAMPLE02",
            "cost":0,"usage":{"input":0,"cacheRead":0,"cacheWrite":0,"output":0},
            "message":{"role":"assistant","stopReason":"error","errorStatus":429},"tool_calls":0,"duration_ms":6000}),
        ended("echo:C0EXAMPLE02"),
        turn(
            "trial-B.t3",
            "echo:C0EXAMPLE03",
            "skipped",
            0.0,
            [0, 0, 0],
            1000,
        ),
        ended("echo:C0EXAMPLE03"),
        turn(
            "trial-B.t4",
            "echo:C0EXAMPLE04",
            "filtered",
            0.0,
            [0, 0, 0],
            1000,
        ),
        ended("echo:C0EXAMPLE04"),
    ];
    write_lines(&rig, "lines-B", &lines)?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    let b = summary.pointer("/runs/B").context("run B")?;
    assert_eq!(b.get("model_turns"), Some(&json!(3)), "{b}");
    assert_eq!(b.get("rate_limited"), Some(&json!(1)), "{b}");
    assert_eq!(
        b.get("input_per_minute"),
        Some(&json!({"uncached_per_minute":{"median":1200,"max":4000},
            "cache_read_per_minute":{"median":3000,"max":12000}})),
        "{b}"
    );
    let report = std::fs::read_to_string(rig.root.join("out/report-B.tsv"))?;
    let turns: Vec<(&str, &str, &str)> = report
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            Some((*fields.first()?, *fields.get(2)?, *fields.get(5)?))
        })
        .collect();
    assert_eq!(
        turns,
        [
            ("echo:C0EXAMPLE01", "called", "2"),
            ("echo:C0EXAMPLE02", "called", "1"),
            ("echo:C0EXAMPLE03", "skipped", "0"),
            ("echo:C0EXAMPLE04", "filtered", "0"),
            ("total", "", "3")
        ],
        "{report}"
    );
    Ok(())
}

/// Run B's join 3 misses are counted by zone from the two texts of the one `ctx thread:` form,
/// each zone with both counts: one `zone IST not in NOTES_ZONES` line and one `no event for zone
/// CST` line give IST 1 not in the table and CST 1 with no event. A line of another form that
/// names the same IST miss counts nothing, so IST stays 1.
#[test]
fn join_3_misses_are_counted_by_zone_from_the_two_texts_of_the_one_form() -> Result<()> {
    for other_form in [false, true] {
        let rig = Rig::new()?;
        let mut errors = String::from(
            "ctx thread: drive:notes-1 join 3: zone IST not in NOTES_ZONES\n\
             run-cycle: the server answered a read in 1s\n\
             ctx thread: drive:notes-2 join 3: no event for zone CST\n",
        );
        if other_form {
            errors.push_str(
                "run-cycle: ctx thread: drive:notes-1 join 3: zone IST not in NOTES_ZONES\n",
            );
        }
        std::fs::write(rig.root.join("errors-B"), &errors)?;
        // The subset's runs print misses too; the table counts run B's alone.
        std::fs::write(
            rig.root.join("errors-subset-B"),
            "ctx thread: drive:notes-9 join 3: zone IST not in NOTES_ZONES\n",
        )?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            std::fs::read_to_string(rig.root.join("out/join3-misses.tsv"))?,
            "zone\tnot_in_notes_zones\tno_event\nCST\t0\t1\nIST\t1\t0\n",
            "another form {other_form}"
        );
        assert_eq!(
            rig.json("summary.json")?.get("join3_misses"),
            Some(&json!({"CST":{"not_in_notes_zones":0,"no_event":1},
                "IST":{"not_in_notes_zones":1,"no_event":0}}))
        );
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

/// The C3 subset runs before the windows control and the full runs, and stops the trial there
/// when run subset-B leaves a C3 record as it was or run subset-C, with subset-B's ledger kept,
/// commits. Control: a subset whose records changed and whose second run wrote nothing lets the
/// trial go on to run W.
#[test]
fn the_c3_subset_stops_the_trial_when_a_record_is_unchanged_or_its_second_run_writes() -> Result<()>
{
    for (case, stops) in [
        (None, false),
        (Some("subset-unchanged"), true),
        (Some("subset-c-writes"), true),
    ] {
        let rig = Rig::new()?;
        if let Some(file) = case {
            std::fs::write(rig.root.join(file), "")?;
        }
        let out = rig.run(false, false)?;
        let runs: Vec<String> = rig
            .lines("runs")
            .iter()
            .filter_map(|line| line.split('|').next().map(str::to_owned))
            .collect();
        if stops {
            assert_eq!(out.status.code(), Some(1), "{case:?}");
            assert!(
                stderr(&out).contains("thread-trial: C3 subset: ")
                    && stderr(&out)
                        .contains("stopping before the windows control and the full runs spend"),
                "{case:?}: {}",
                stderr(&out)
            );
            assert_eq!(runs, ["trial-subset-B", "trial-subset-C"], "{case:?}");
            assert!(rig.root.join("out/subset.tsv").exists());
        } else {
            succeeded(&out)?;
            assert!(runs.contains(&"trial-W".to_owned()), "{runs:?}");
            assert_eq!(
                std::fs::read_to_string(rig.root.join("out/subset.tsv"))?,
                "record\tstatus_base\tstatus_subset_B\tchanged_subset_B\n\
                 decisions/example.md\topen\tanswered\ty\n\
                 decisions/other.md\topen\tanswered\ty\n"
            );
        }
    }
    Ok(())
}

/// The runner gets thread mode, four extraction workers and the first task attempt, and none of
/// the settings thread mode no longer reads: no threads a session, no review workers and no
/// closed paths for a review phase.
#[test]
fn the_replays_get_thread_modes_settings_and_none_it_ignores() -> Result<()> {
    let rig = Rig::new()?;
    succeeded(&rig.run(false, false)?)?;
    for run in REPLAYS {
        assert_eq!(
            std::fs::read_to_string(rig.root.join(format!("env-trial-{run}")))?,
            "CLOUD_RUN_TASK_ATTEMPT=0\nCTX_EXTRACT_WORKERS=4\nCTX_INGEST_MODE=threads\n",
            "{run}"
        );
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
