//! The trial's runs on `ctx extract` and what it reads from them: run W's exit from its end state
//! and the windows it is given, the ledger reset at run B's start and kept for run C, run Cprime
//! with the ledger removed, run C's catch-up commits, commits attributed to threads by their
//! `Ctx-Thread` trailer, the cost lines C5 reads, the turns and the done and held threads read
//! from the run's own lines, C3's table, and the join 3 misses counted by zone.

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

/// C3's table reads run B's extraction from its lines: `verdict_B` is each run-B commit that
/// changed the record, by the thread its trailer names and the status after it; `omitted_B` the
/// messages the cap left out of the settling thread's unit as run B built it; `held_B` whether
/// that thread did not end in run B. Control: a thread run B held, whose unit left 3 messages
/// out, gives the record no trace, `y` and 3, and the treatment fails.
#[test]
fn c3_table_reads_run_bs_verdict_omitted_and_held_from_its_lines() -> Result<()> {
    for held in [false, true] {
        let rig = Rig::new()?;
        if held {
            std::fs::write(rig.root.join("held"), "B echo:C0EXAMPLE01\n")?;
            std::fs::write(rig.root.join("unit-omitted-B"), "3")?;
        }
        let out = rig.run(false, false)?;
        if held {
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(
                stderr(&out).contains(
                    "thread-trial: run B: 1 thread(s) held or never ended: echo:C0EXAMPLE01"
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
/// unexplained and fails the trial, and its record is no treatment candidate; the same commit with
/// its thread's trailer is explained, and its record is one.
#[test]
fn a_commit_with_no_trailer_counts_as_unexplained_and_one_with_a_trailer_does_not() -> Result<()> {
    for (trailer, unexplained, treatment) in [
        (None, 0, "candidate"),
        (Some(""), 1, "fail"),
        (Some("echo:C0EXAMPLE99"), 1, "fail"),
    ] {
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
        let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
        assert_eq!(c3_field(&row, TREATMENT)?, treatment, "{trailer:?}");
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
        let row: Vec<&str> = report
            .lines()
            .find(|line| line.starts_with(&format!("{key}\t")))
            .with_context(|| format!("no row for {key}: {report}"))?
            .split('\t')
            .collect();
        assert!(
            row.get(1)
                .is_some_and(|session| session.starts_with("trial-C.t")),
            "{report}"
        );
        assert_eq!(
            row.get(2..),
            Some(&["skipped", "0", "30", "0"][..]),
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
/// CST` line give IST 1 not in the table and CST 1 with no event. A line of another form carrying
/// either text, each for a message of its own, counts nothing, so IST and CST stay 1.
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
                "run-cycle: ctx thread: drive:notes-3 join 3: zone IST not in NOTES_ZONES\n\
                 run-cycle: ctx thread: drive:notes-4 join 3: no event for zone CST\n",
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

/// The windows run W reads, by name, each once.
fn w_windows(rig: &Rig) -> Vec<String> {
    let mut windows: Vec<String> = rig
        .lines("w-windows")
        .iter()
        .filter_map(|path| path.rsplit('/').next().map(str::to_owned))
        .collect();
    windows.sort();
    windows.dedup();
    windows
}

/// Run W picks its windows from the base tree, before the C3 subset writes. The stand-in answers a
/// record's threads from the citations of the tree it serves as it stands, as the real server
/// does; subset-B makes `decisions/example.md` cite another thread, `echo:C0EXAMPLE02`, whose
/// message is in window 03, and W still gets the one window it gets when subset-B cites the
/// record's own thread.
#[test]
fn run_w_picks_its_windows_from_the_base_tree_not_the_subsets_writes() -> Result<()> {
    let mut seen = Vec::new();
    for cited in ["echo:C0EXAMPLE01/reply", "echo:C0EXAMPLE02/reply"] {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("record-keys-from-tree"), "")?;
        std::fs::write(
            rig.root.join("subset-b-example"),
            c3_text("question", "answered", cited, "# Record"),
        )?;
        std::fs::write(
            rig.root.join("subset-b-other"),
            c3_text("question", "answered", "echo:C0EXAMPLE01/reply", "# Record"),
        )?;
        succeeded(&rig.run(false, false)?)?;
        seen.push(w_windows(&rig));
    }
    assert_eq!(
        seen.first(),
        Some(&vec!["20261127T020000Z-0000".to_owned()]),
        "{seen:?}"
    );
    assert_eq!(seen.first(), seen.get(1), "{seen:?}");
    Ok(())
}

/// A unit built twice, as after a 409 on a linking page, prints its join 3 lines twice, and each
/// distinct message counts once: the same IST `not in NOTES_ZONES` line twice, one IST and one CST
/// `no event` line, give IST 1 not in the table and 1 with no event, and CST 0 and 1.
#[test]
fn join_3_misses_count_each_distinct_message_once() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
        rig.root.join("errors-B"),
        "ctx thread: drive:notes-1 join 3: zone IST not in NOTES_ZONES\n\
         ctx thread: drive:notes-1 join 3: zone IST not in NOTES_ZONES\n\
         ctx thread: drive:notes-2 join 3: no event for zone IST\n\
         ctx thread: drive:notes-3 join 3: no event for zone CST\n",
    )?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
        std::fs::read_to_string(rig.root.join("out/join3-misses.tsv"))?,
        "zone\tnot_in_notes_zones\tno_event\nCST\t0\t1\nIST\t1\t1\n"
    );
    Ok(())
}

/// The run readings and the per-thread report read the `message_end` lines by one rule: a line
/// that names no session of the run counts in neither. Run B's lines hold one such line for
/// `echo:C0EXAMPLE01`, a $1 call of 30 seconds, and summary.json's cost, turns and seconds for run
/// B are the report's total.
#[test]
fn the_run_readings_and_the_report_read_a_line_with_no_session_alike() -> Result<()> {
    let rig = Rig::new()?;
    let mut stray = turn(
        "trial-B.t1",
        "echo:C0EXAMPLE01",
        "toolUse",
        1.0,
        [1000, 0, 0],
        30000,
    );
    stray.as_object_mut().context("line")?.remove("session");
    write_lines(
        &rig,
        "lines-B",
        &[
            turn(
                "trial-B.t1",
                "echo:C0EXAMPLE01",
                "toolUse",
                0.5,
                [1000, 0, 0],
                30000,
            ),
            stray,
            ended("echo:C0EXAMPLE01"),
            turn(
                "trial-B.t2",
                "echo:C0EXAMPLE02",
                "toolUse",
                0.25,
                [1000, 0, 0],
                30000,
            ),
            ended("echo:C0EXAMPLE02"),
        ],
    )?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    let b = summary.pointer("/runs/B").context("run B")?;
    let report = std::fs::read_to_string(rig.root.join("out/report-B.tsv"))?;
    let total: Vec<&str> = report
        .lines()
        .find(|line| line.starts_with("total\t"))
        .context("total")?
        .split('\t')
        .collect();
    assert_eq!(
        [b.get("cost"), b.get("thread_seconds"), b.get("model_turns")],
        [Some(&json!(0.75)), Some(&json!(60)), Some(&json!(2))],
        "{b}"
    );
    assert_eq!(total.get(3..), Some(&["0.75", "60", "2"][..]), "{report}");
    Ok(())
}

/// A run's `done` and `held` come from its own `extract_end` lines, not from the ledger it keeps:
/// run C, made to extract every thread again, holds `echo:C0EXAMPLE01`, and its readings say so
/// though run B's entry for that thread is still in the ledger. Run B finished both threads.
#[test]
fn a_run_reads_done_and_held_from_its_own_lines_not_the_kept_ledger() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("held"), "C echo:C0EXAMPLE01\n")?;
    let out = rig.run(true, false)?;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let summary = rig.json("summary.json")?;
    for (field, expected) in [
        ("/runs/B/done", json!(2)),
        ("/runs/B/held", json!([])),
        ("/runs/C/done", json!(1)),
        ("/runs/C/held", json!(["echo:C0EXAMPLE01"])),
        ("/runs/C/complete", json!(false)),
    ] {
        assert_eq!(
            summary.pointer(field),
            Some(&expected),
            "{field}: {summary}"
        );
    }
    Ok(())
}

/// A thread run B held and then extracted when the runner read it once more counts as done, with
/// the cost of both readings, and the trial passes. Control: one held both times is held, and the
/// trial fails.
#[test]
fn a_thread_extracted_at_its_second_reading_is_done() -> Result<()> {
    for held_twice in [false, true] {
        let rig = Rig::new()?;
        let held = if held_twice { "held" } else { "held-once" };
        std::fs::write(rig.root.join(held), "B echo:C0EXAMPLE01\n")?;
        std::fs::write(rig.root.join("read-again"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.success(), !held_twice, "{}", stderr(&out));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines = stdout
            .matches(r#"{"type":"extract_again","threads":1}"#)
            .count();
        assert_eq!(lines, 1, "{stdout}");
        let summary = rig.json("summary.json")?;
        let (done, held) = if held_twice {
            (1, json!(["echo:C0EXAMPLE01"]))
        } else {
            (2, json!([]))
        };
        for (field, expected) in [
            ("/runs/B/done", json!(done)),
            ("/runs/B/held", held),
            ("/runs/B/complete", json!(!held_twice)),
            ("/runs/B/cost", json!(1.5)),
        ] {
            assert_eq!(
                summary.pointer(field),
                Some(&expected),
                "{held_twice} {field}: {summary}"
            );
        }
    }
    Ok(())
}

/// `omitted_B` is read from the unit server B builds, not the one server A built for the reach
/// stage: the stand-in's units leave 7 messages out on server A and 3 on server B.
#[test]
fn omitted_b_is_read_from_server_b() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("unit-omitted-A"), "7")?;
    std::fs::write(rig.root.join("unit-omitted-B"), "3")?;
    succeeded(&rig.run(false, false)?)?;
    let reach = evidence_row(&rig, "settling.tsv", "decisions/example.md\t")?;
    assert_eq!(reach.get(9).map(String::as_str), Some("7"), "{reach:?}");
    let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
    assert_eq!(c3_field(&row, OMITTED_B)?, "3");
    Ok(())
}

/// Run C extracts each thread run B held, since B's ledger has no entry for it, and a commit of
/// such a thread catches up on B's work (design §8 step 6 (d)): with B holding
/// `echo:C0EXAMPLE01`, run C's commit for it, which puts both records, counts in none of run C's
/// three totals (`second_run_commits`, `runs.C.changed_puts`, `runs.C.commits_unexplained`) nor
/// in the C3 mechanical line, and is reported apart as `catch_up_commits` 1, with its 2 changed
/// puts and its thread. Every other run-C commit still counts in all three: a second commit of
/// run C with no `Ctx-Thread` trailer gives each total 1. Runs C and Cprime still run after B
/// failed, and the trial fails.
#[test]
fn run_cs_commits_for_threads_run_b_held_are_catch_up_commits() -> Result<()> {
    for (untrailered, second_run, puts, unexplained) in [(false, 0, 0, 0), (true, 1, 1, 1)] {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("held"), "B echo:C0EXAMPLE01\n")?;
        if untrailered {
            std::fs::write(rig.root.join("c-untrailered"), "")?;
        }
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        let summary = rig.json("summary.json")?;
        for (field, want) in [
            ("/second_run_commits", json!(second_run)),
            ("/runs/C/changed_puts", json!(puts)),
            ("/runs/C/commits_unexplained", json!(unexplained)),
            ("/catch_up_commits", json!(1)),
            ("/catch_up_changed_puts", json!(2)),
            ("/catch_up_threads", json!(["echo:C0EXAMPLE01"])),
            ("/catch_up_writes/0/thread", json!("echo:C0EXAMPLE01")),
        ] {
            assert_eq!(
                summary.pointer(field),
                Some(&want),
                "{field}, untrailered {untrailered}: {summary}"
            );
        }
        assert_eq!(
            summary.pointer("/second_run_writes/0/thread"),
            untrailered.then(|| json!("")).as_ref(),
            "{summary}"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&format!("second-run commits {second_run},")),
            "{stdout}"
        );
        let runs = rig.lines("runs");
        for run in ["trial-C|", "trial-Cprime|"] {
            assert!(runs.iter().any(|line| line.starts_with(run)), "{runs:?}");
        }
    }
    Ok(())
}

/// A run's done and held threads come from its `extract_end` lines, by the runner's coverage rule
/// (`contract.jq`'s `extract_covered`): two threads whose line carries a window give done 2, and
/// one whose line carries `null`, one whose line carries `../x`, which is no window, and one that
/// printed two lines, the first carrying a window, are held. The run also prints the summary line
/// `ctx extract:` gives operators, saying the third thread was written, and the stand-in writes
/// every thread's ledger entry, so a count read from either says more.
#[test]
fn done_and_held_come_from_the_extract_end_lines_alone() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
        rig.root.join("threads.txt"),
        "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\necho:C0EXAMPLE03/reply\necho:C0EXAMPLE04/reply\necho:C0EXAMPLE05/reply\n",
    )?;
    let held = json!({"type":"extract_end","thread":"echo:C0EXAMPLE03","covered_through":null});
    let no_window =
        json!({"type":"extract_end","thread":"echo:C0EXAMPLE04","covered_through":"../x"});
    let second = json!({"type":"extract_end","thread":"echo:C0EXAMPLE05","covered_through":null});
    write_lines(
        &rig,
        "lines-B",
        &[
            turn(
                "trial-B.t1",
                "echo:C0EXAMPLE01",
                "toolUse",
                0.5,
                [1000, 0, 0],
                30000,
            ),
            ended("echo:C0EXAMPLE01"),
            turn(
                "trial-B.t2",
                "echo:C0EXAMPLE02",
                "toolUse",
                0.5,
                [1000, 0, 0],
                30000,
            ),
            ended("echo:C0EXAMPLE02"),
            turn(
                "trial-B.t3",
                "echo:C0EXAMPLE03",
                "toolUse",
                0.5,
                [1000, 0, 0],
                30000,
            ),
            held,
            turn(
                "trial-B.t4",
                "echo:C0EXAMPLE04",
                "toolUse",
                0.5,
                [1000, 0, 0],
                30000,
            ),
            no_window,
            turn(
                "trial-B.t5",
                "echo:C0EXAMPLE05",
                "toolUse",
                0.5,
                [1000, 0, 0],
                30000,
            ),
            ended("echo:C0EXAMPLE05"),
            second,
        ],
    )?;
    std::fs::write(
        rig.root.join("stdout-B"),
        "ctx extract: echo:C0EXAMPLE03 written calls 1 cost 0.5 seconds 30 puts 1 extractor x covered_through 20261127T020000Z-0000\n",
    )?;
    let _ = rig.run(false, false)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(
        summary.pointer("/runs/B/done"),
        Some(&json!(2)),
        "{summary}"
    );
    assert_eq!(
        summary.pointer("/runs/B/held"),
        Some(&json!([
            "echo:C0EXAMPLE03",
            "echo:C0EXAMPLE04",
            "echo:C0EXAMPLE05"
        ])),
        "{summary}"
    );
    Ok(())
}
