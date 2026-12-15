//! What the trial reports of each session's reads: `reads.tsv`, `c3-reads.tsv` and the sessions
//! whose reads are UNKNOWN. The rig and its helpers come from the parent module.

use super::*;

/// One call's start event and, unless `end` is `None`, its end event, which holds `end`'s
/// answer text, details and `isError`.
fn read_call(id: &str, tool: &str, args: &Value, end: Option<(&str, Value, bool)>) -> String {
    let start = json!({"type":"tool_execution_start","toolCallId":id,"toolName":tool,"args":args});
    match end {
        None => format!("{start}\n"),
        Some((text, details, is_error)) => format!(
            "{start}\n{}\n",
            json!({"type":"tool_execution_end","toolCallId":id,"toolName":tool,"result":{"content":[{"type":"text","text":text}],"details":details},"isError":is_error})
        ),
    }
}

/// A bash call of `command` answered with ctx's `output`, as omp records it: `isError` and
/// the exit code when ctx failed.
fn bash_answer(id: &str, command: &str, output: &Output) -> String {
    let code = output.status.code();
    read_call(
        id,
        "bash",
        &json!({"command": command}),
        Some((
            &String::from_utf8_lossy(&output.stdout),
            json!({"exitCode": code}),
            code != Some(0),
        )),
    )
}

/// A read tool call answered with ctx's `output`, as `runner/ctx-record.ts` reports it: the
/// answer less its final newline, `{exitCode, bytes}`, and `isError` when ctx failed.
fn tool_answer(id: &str, tool: &str, args: &Value, output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let code = output.status.code();
    read_call(
        id,
        tool,
        args,
        Some((
            text,
            json!({"exitCode": code, "bytes": text.len()}),
            code != Some(0),
        )),
    )
}

/// The real `ctx`'s answer to `args` over the rig's resolve tree, with the echo source on
/// `PATH` answering no resolve: a pointer resolves only from the tree's stored window.
fn real_answer(rig: &Rig, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_ctx"))
        .arg("--memory")
        .arg(rig.root.join("resolve-tree"))
        .args(args)
        .env("CTX_DATA_DIR", rig.root.join("resolve-data"))
        .env("CTX_STATE_DIR", rig.root.join("answer-state"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                repo().join("tests/fixtures").display(),
                std::env::var("PATH")?
            ),
        )
        .env("ECHO_RESOLVE", "empty")
        .env_remove("CTX_SERVER")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA")
        .env_remove("CTX_MEMORY")
        .env_remove("CTX_MEMORY_REMOTE")
        .output()?)
}

/// The fields of the row of tab-separated `table` whose first fields are `key`.
fn table_row<'a>(table: &'a str, key: &[&str]) -> Result<Vec<&'a str>> {
    table
        .lines()
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .find(|row| row.get(..key.len()) == Some(key))
        .with_context(|| format!("no row {key:?} in {table}"))
}

#[test]
fn thread_trial_names_who_read_each_settling_pointer() -> Result<()> {
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    let resolved = json!({"version":1,"command":"resolve","data":{"results":[{"input":"echo:C0EXAMPLE01/reply","pointer":"echo:C0EXAMPLE01/reply","text":"Settled source","records":[{"pointer":"echo:C0EXAMPLE01/reply","ts":"2026-11-27T02:00:00.000000000Z"}],"error":null}]}});
    let events = [
            bash_call(
                "read-1",
                "ctx resolve echo:C0EXAMPLE01/reply --json",
                &resolved.to_string(),
            ),
            bash_call(
                "read-2",
                "ctx search 'token-example secret-value'",
                "decisions/example.md  Record",
            ),
            bash_call(
                "read-3",
                "ctx record show decisions/example.md --json",
                "{}",
            ),
            // A show that failed showed nothing.
            format!(
                "{}\n{}\n",
                json!({"type":"tool_execution_start","toolCallId":"read-4","toolName":"bash","args":{"command":"ctx record show decisions/other.md --json"}}),
                json!({"type":"tool_execution_end","toolCallId":"read-4","toolName":"bash","result":{"content":[{"type":"text","text":"{}"}],"details":{"exitCode":2}},"isError":true})
            ),
        ]
        .concat();
    std::fs::write(rig.root.join("read-events-trial-B"), events)?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let rows: Vec<Vec<&str>> = reads.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(
        rows.first().cloned().unwrap_or_default(),
        [
            "run",
            "record",
            "pointer",
            "read_by",
            "thread_read_by",
            "shown_by",
            "found_by",
            "reviewed_by"
        ]
    );
    let b_example = rows
        .iter()
        .find(|r| r.first() == Some(&"B") && r.get(1) == Some(&"decisions/example.md"))
        .context(reads.clone())?;
    assert_eq!(
        b_example.as_slice(),
        [
            "B",
            "decisions/example.md",
            "echo:C0EXAMPLE01/reply",
            "trial-B.r1w1",
            "-",
            "trial-B.r1w1",
            "trial-B.r1w1",
            "trial-B.r1w1"
        ]
    );
    let a_example = rows
        .iter()
        .find(|r| r.first() == Some(&"A") && r.get(1) == Some(&"decisions/example.md"))
        .context(reads.clone())?;
    assert_eq!(a_example.get(3), Some(&"-"), "{reads}");
    let b_other = rows
        .iter()
        .find(|r| r.first() == Some(&"B") && r.get(1) == Some(&"decisions/other.md"))
        .context(reads.clone())?;
    assert_eq!(b_other.get(5), Some(&"-"), "{reads}");
    let table = std::fs::read_to_string(rig.root.join("out/reads.tsv"))?;
    assert!(
        table.contains("\tsearch\tq:sha256:e69d85f980c8 words:2\tok\t"),
        "{table}"
    );
    assert!(!table.contains("token-example"), "{table}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("thread-trial: begin reads.tsv"), "{stdout}");
    assert!(
        stdout.contains("thread-trial: begin c3-reads.tsv"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn thread_trial_marks_a_session_with_no_resolve_row_unknown() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
        rig.root.join("read-events-trial-B"),
        bash_call(
            "read-1",
            "ctx resolve echo:C0EXAMPLE01/reply",
            "Settled source",
        ),
    )?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let unknown = rig.json("summary.json")?;
    assert_eq!(
        unknown.pointer("/reads_unknown"),
        Some(&json!({"A":["trial-A.r1w1"],"B":[],"C":["trial-C.r1w1"]}))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "thread-trial: reads: trial-A.r1w1 has no resolve row; what it read is UNKNOWN"
        ),
        "{stderr}"
    );
    assert!(
        !stderr.contains("trial-B.r1w1 has no resolve row"),
        "{stderr}"
    );
    Ok(())
}

/// omp cuts the long answer of a record show; the session saw part of the record, and may
/// read it whole through the artifact omp names. So a `cut` show counts in `shown_by`, marked
/// `(cut)`, and its session is UNKNOWN even when its resolves were read whole.
#[test]
fn thread_trial_counts_a_cut_record_show() -> Result<()> {
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    let answer = real_answer(&rig, &["--json", "resolve", "echo:C0EXAMPLE01/reply"])?;
    ensure!(
        answer.status.success(),
        "{}",
        String::from_utf8_lossy(&answer.stderr)
    );
    std::fs::write(
            rig.root.join("read-events-trial-B"),
            [
                bash_answer("read-1", "ctx --json resolve echo:C0EXAMPLE01/reply", &answer),
                format!(
                    "{}\n{}\n",
                    json!({"type":"tool_execution_start","toolCallId":"show-1","toolName":"bash","args":{"command":"ctx record show decisions/example.md --json"}}),
                    json!({"type":"tool_execution_end","toolCallId":"show-1","toolName":"bash","result":{"content":[{"type":"text","text":"{\"version\":1,\"comm…\n\n\n[Some lines truncated to 768 bytes. Use artifact://0:raw:1-1 to read line 1 whole]"}],"details":{"meta":{"limits":{"columnTruncated":{"maxColumn":768}}}}},"isError":false})
                ),
            ]
            .concat(),
        )?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let row = table_row(&reads, &["B", "decisions/example.md"])?;
    assert_eq!(row.get(3), Some(&"trial-B.r1w1"), "{reads}");
    assert_eq!(row.get(5), Some(&"trial-B.r1w1(cut)"), "{reads}");
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown/B"),
        Some(&json!(["trial-B.r1w1"]))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "thread-trial: reads: trial-B.r1w1 has a cut record show; what it read is UNKNOWN"
        ),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn thread_trial_marks_a_session_whose_resolve_was_cut_unknown() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
        rig.root.join("read-events-trial-B"),
        format!(
            "{}\n{}\n",
            json!({"type":"tool_execution_start","toolCallId":"cut-1","toolName":"bash","args":{"command":"ctx resolve --thread echo:C0EXAMPLE01/reply --json"}}),
            json!({"type":"tool_execution_end","toolCallId":"cut-1","toolName":"bash","result":{"content":[{"type":"text","text":"{\"version\":1,\"comm…\n\n\n[Some lines truncated to 768 bytes. Use artifact://0:raw:1-1 to read line 1 whole]"}],"details":{"meta":{"limits":{"columnTruncated":{"maxColumn":768}}}}},"isError":false})
        ),
    )?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown/B"),
        Some(&json!(["trial-B.r1w1"]))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
            stderr.contains("thread-trial: reads: trial-B.r1w1 has a resolve that ended cut; what it read is UNKNOWN"),
            "{stderr}"
        );
    Ok(())
}

#[test]
fn thread_trial_marks_a_worker_with_no_events_unknown() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("eventless-worker"), "")?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown/B"),
        Some(&json!(["trial-B.r1w1", "trial-B.r2w1"]))
    );
    Ok(())
}

/// A cross chunk and a review session read the settling pointer too (cross-thread.md), and a
/// review session whose result file was never written is still a session that read. So each
/// is UNKNOWN when its resolve cannot be read, as a worker is.
#[test]
fn thread_trial_marks_a_cross_or_review_session_unknown_for_a_resolve_it_cannot_read() -> Result<()>
{
    let rig = Rig::new()?;
    let pointers = json!({"pointers": ["echo:C0EXAMPLE01/reply"]});
    std::fs::write(
        rig.root.join("read-events-trial-B.x"),
        read_call("cross-1", "ctx_resolve", &pointers, None),
    )?;
    std::fs::write(
        rig.root.join("read-events-trial-B.x2"),
        read_call(
            "cross-2",
            "ctx_resolve",
            &pointers,
            Some((
                "answer too long: 300000 bytes",
                json!({"exitCode": 0, "bytes": 300_000, "tooLong": true}),
                true,
            )),
        ),
    )?;
    // A review session the runner started and whose result file it never wrote.
    std::fs::write(
        rig.root.join("read-events-trial-B.v1"),
        read_call("review-1", "ctx_resolve", &pointers, None),
    )?;
    std::fs::write(rig.root.join("no-result-v1"), "")?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown/B"),
        Some(&json!([
            "trial-B.r1v1",
            "trial-B.r1w1",
            "trial-B.r1x",
            "trial-B.r1x2"
        ]))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    for (session, why) in [
        ("trial-B.r1x", "has a resolve that ended unfinished"),
        ("trial-B.r1x2", "has a resolve that ended too-long"),
        ("trial-B.r1v1", "has a resolve that ended unfinished"),
    ] {
        assert!(
            stderr.contains(&format!(
                "thread-trial: reads: {session} {why}; what it read is UNKNOWN"
            )),
            "{stderr}"
        );
    }
    Ok(())
}

/// A cross chunk resolves the pointer of each note it judges, so a chunk with no resolve row
/// read nothing of what it wrote: UNKNOWN. A cite gate judges the notes a chunk left uncited
/// and may correctly resolve nothing, so no resolve row of its own is not UNKNOWN.
#[test]
fn thread_trial_requires_a_resolve_row_of_a_cross_chunk_and_not_of_a_cite_gate() -> Result<()> {
    let rig = Rig::new()?;
    for suffix in ["x", "g"] {
        std::fs::write(
            rig.root.join(format!("read-events-trial-B.{suffix}")),
            bash_call(
                &format!("show-{suffix}"),
                "ctx record show decisions/example.md",
                "# Fixture",
            ),
        )?;
    }
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown/B"),
        Some(&json!(["trial-B.r1w1", "trial-B.r1x"]))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "thread-trial: reads: trial-B.r1x has no resolve row; what it read is UNKNOWN"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("trial-B.r1g"), "{stderr}");
    Ok(())
}

/// A failure of the reads program itself would end a session's rows part way. Its status is
/// read, so the session's reads are UNKNOWN and the trial goes on with its other sessions. The
/// program can fail before it writes a row, which the stream's own status already caught, and
/// after it wrote every row, which only its status catches.
#[test]
fn thread_trial_marks_a_session_unknown_when_the_reads_program_fails() -> Result<()> {
    let jq = Command::new("sh").args(["-c", "command -v jq"]).output()?;
    let jq = String::from_utf8(jq.stdout)?;
    let jq = jq.trim();
    for (when, planted) in [
        (
            "before it writes a row",
            "echo 'jq: error: planted failure' >&2; exit 5".to_owned(),
        ),
        ("after it wrote every row", format!("{jq} \"$@\"; exit 5")),
    ] {
        let rig = Rig::new()?;
        write_executable(
            &rig.root.join("bin/jq"),
            &format!(
                "#!/bin/sh\ncase \"$*\" in *'include \"reads\"; reads($session'*)\n\
                 case \"$*\" in *trial-B.r1w1*) {planted};; esac;;\n\
                 esac\nexec {jq} \"$@\"\n",
            ),
        )?;
        std::fs::write(
            rig.root.join("read-events-trial-B"),
            bash_call(
                "read-1",
                "ctx resolve echo:C0EXAMPLE01/reply",
                "echo:C0EXAMPLE01/reply Settled source",
            ),
        )?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{when}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/reads_unknown/B"),
            Some(&json!(["trial-B.r1w1"])),
            "{when}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(
                "thread-trial: reads: trial-B.r1w1 has events the reads program could not read; \
                 what it read is UNKNOWN"
            ),
            "{when}: {stderr}"
        );
        let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
        let row = table_row(&reads, &["B", "decisions/example.md"])?;
        assert_eq!(row.get(3), Some(&"-"), "{when}: {reads}");
    }
    Ok(())
}

/// A session whose capture was lost read nothing this trial can see, which is never the same as
/// reading nothing: a session with no events file, and one whose events file is empty, are
/// UNKNOWN whatever their kind, a cite gate included.
#[test]
fn thread_trial_marks_a_session_with_no_events_unknown() -> Result<()> {
    let rig = Rig::new()?;
    // trial-B.r2w1 gets a result file and no events file at all.
    std::fs::write(rig.root.join("eventless-worker"), "")?;
    // trial-B.r1g, a cite gate, gets an events file with nothing in it.
    std::fs::write(rig.root.join("read-events-trial-B.g"), "")?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown/B"),
        Some(&json!(["trial-B.r1g", "trial-B.r1w1", "trial-B.r2w1"]))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    for session in ["trial-B.r1g", "trial-B.r2w1"] {
        assert!(
            stderr.contains(&format!(
                "thread-trial: reads: {session} has no events; what it read is UNKNOWN"
            )),
            "{stderr}"
        );
    }
    Ok(())
}

/// An answer whose shape this program cannot read says nothing about what the session read, so
/// its row credits no pointer and its session is UNKNOWN. Each run's one worker holds one shape.
#[test]
fn thread_trial_marks_a_session_unknown_for_a_malformed_answer() -> Result<()> {
    let rig = Rig::new()?;
    let call = json!({"type":"tool_execution_start","toolCallId":"read-1","toolName":"bash",
                      "args":{"command":"ctx resolve echo:C0EXAMPLE01/reply"}});
    for (run, result, is_error) in [
        (
            "A",
            json!({"content":["Settled source"],"details":{}}),
            json!(false),
        ),
        ("B", json!("Settled source"), json!(false)),
        (
            "C",
            json!({"content":[{"type":"text","text":"Settled source"}],"details":"none"}),
            json!(false),
        ),
    ] {
        let end = json!({"type":"tool_execution_end","toolCallId":"read-1","toolName":"bash",
                         "result":result,"isError":is_error});
        std::fs::write(
            rig.root.join(format!("read-events-trial-{run}")),
            format!("{call}\n{end}\n"),
        )?;
    }
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown"),
        Some(&json!({"A":["trial-A.r1w1"],"B":["trial-B.r1w1"],"C":["trial-C.r1w1"]}))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    for run in ["A", "B", "C"] {
        assert!(
            stderr.contains(&format!(
                "thread-trial: reads: trial-{run}.r1w1 has a resolve that ended malformed; \
                 what it read is UNKNOWN"
            )),
            "{stderr}"
        );
    }
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let row = table_row(&reads, &["B", "decisions/example.md"])?;
    assert_eq!(row.get(3), Some(&"-"), "{reads}");
    Ok(())
}

/// A read of any command whose answer this program cannot read leaves what the session saw
/// unknown, not only a resolve: a session whose resolves were whole and whose record show was
/// malformed is UNKNOWN too.
#[test]
fn thread_trial_marks_a_session_unknown_for_a_malformed_record_show() -> Result<()> {
    let rig = Rig::new()?;
    let show = json!({"type":"tool_execution_start","toolCallId":"show-1","toolName":"bash",
                      "args":{"command":"ctx record show decisions/example.md"}});
    let end = json!({"type":"tool_execution_end","toolCallId":"show-1","toolName":"bash",
                     "result":"# Fixture record","isError":false});
    std::fs::write(
        rig.root.join("read-events-trial-B"),
        format!(
            "{}{show}\n{end}\n",
            bash_call(
                "read-1",
                "ctx resolve echo:C0EXAMPLE01/reply",
                "echo:C0EXAMPLE01/reply Settled source",
            )
        ),
    )?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let row = table_row(&reads, &["B", "decisions/example.md"])?;
    assert_eq!(row.get(3), Some(&"trial-B.r1w1"), "{reads}");
    assert_eq!(row.get(5), Some(&"-"), "{reads}");
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown/B"),
        Some(&json!(["trial-B.r1w1"]))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "thread-trial: reads: trial-B.r1w1 has a read that ended malformed; \
             what it read is UNKNOWN"
        ),
        "{stderr}"
    );
    Ok(())
}

/// ctx exits 1 when any pointer of a resolve names no message, and the read tool returns its
/// whole answer with `isError`, so the session read what that answer returned. The answer is
/// the real ctx's for the settling pointer and a pointer that names no message: the session
/// read the first, the second is not read, and the session is not UNKNOWN.
#[test]
fn thread_trial_counts_what_a_resolve_that_exits_1_returned() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
            rig.root.join("settling.txt"),
            "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/example.md\techo:C0EXAMPLE01/999\ndecisions/other.md\techo:C0EXAMPLE01/reply\n",
        )?;
    let pointers = ["echo:C0EXAMPLE01/reply", "echo:C0EXAMPLE01/999"];
    let answer = real_answer(&rig, &["--json", "resolve", pointers[0], pointers[1]])?;
    assert_eq!(
        answer.status.code(),
        Some(1),
        "{}{}",
        String::from_utf8_lossy(&answer.stdout),
        String::from_utf8_lossy(&answer.stderr)
    );
    std::fs::write(
        rig.root.join("read-events-trial-B"),
        tool_answer(
            "read-1",
            "ctx_resolve",
            &json!({"pointers": pointers}),
            &answer,
        ),
    )?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let read = table_row(&reads, &["B", "decisions/example.md", pointers[0]])?;
    assert_eq!(read.get(3), Some(&"trial-B.r1w1"), "{reads}");
    let missing = table_row(&reads, &["B", "decisions/example.md", pointers[1]])?;
    assert_eq!(missing.get(3), Some(&"-"), "{reads}");
    let table = std::fs::read_to_string(rig.root.join("out/reads.tsv"))?;
    let row = table_row(&table, &["B", "trial-B.r1w1"])?;
    assert_eq!(
        row.get(4..9),
        Some(
            &[
                "resolve",
                "--pointers,echo:C0EXAMPLE01/reply,--pointers,echo:C0EXAMPLE01/999",
                "partial",
                "echo:C0EXAMPLE01/reply",
                "echo:C0EXAMPLE01/999 (not found)"
            ][..]
        ),
        "{table}"
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown"),
        Some(&json!({"A":["trial-A.r1w1"],"B":[],"C":["trial-C.r1w1"]}))
    );
    Ok(())
}

/// Three resolves this program cannot read, each with the result it ends with: in round 0 one
/// the read tool refused as too long, one refused before it ran and one that never ended; in
/// round 1 one whose answer omp cut out of the middle, a JSON answer that is no JSON, and the
/// real text answer of a resolve that exited 1.
fn unreadable_resolves(rig: &Rig, round: u8) -> Result<[(&'static str, String); 3]> {
    let pointers = json!({"pointers": ["echo:C0EXAMPLE01/reply"]});
    if round == 0 {
        return Ok([
            (
                "too-long",
                read_call(
                    "read-1",
                    "ctx_resolve",
                    &pointers,
                    Some((
                        "answer too long: 300000 bytes",
                        json!({"exitCode": 0, "bytes": 300_000, "tooLong": true}),
                        true,
                    )),
                ),
            ),
            (
                "error",
                read_call(
                    "read-1",
                    "bash",
                    &json!({"command": "ctx resolve echo:C0EXAMPLE01/reply"}),
                    Some(("Tool \"bash\" requires approval", json!({}), true)),
                ),
            ),
            (
                "unfinished",
                read_call("read-1", "ctx_resolve", &pointers, None),
            ),
        ]);
    }
    let text = real_answer(
        rig,
        &["resolve", "echo:C0EXAMPLE01/reply", "echo:C0EXAMPLE01/999"],
    )?;
    ensure!(
        text.status.code() == Some(1),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let middle = json!({"meta": {"truncation": {"direction": "middle", "truncatedBy": "bytes",
            "totalLines": 80, "totalBytes": 4096, "outputLines": 41, "outputBytes": 2048,
            "headRange": {"start": 1, "end": 20}, "tailRange": {"start": 61, "end": 80},
            "elidedLines": 40, "elidedBytes": 2048, "artifactId": "0"}}});
    Ok([
        (
            "cut",
            read_call(
                "read-1",
                "bash",
                &json!({"command": "ctx resolve echo:C0EXAMPLE01/reply echo:C0EXAMPLE01/old"}),
                Some((
                    "echo:C0EXAMPLE01/reply\nSettled source\n[…40 ln elided…]\nOld source",
                    middle,
                    false,
                )),
            ),
        ),
        (
            "unparsed",
            read_call(
                "read-1",
                "bash",
                &json!({"command": "ctx --json resolve echo:C0EXAMPLE01/reply"}),
                Some((
                    "echo:C0EXAMPLE01/reply not json",
                    json!({"exitCode": 0}),
                    false,
                )),
            ),
        ),
        (
            "exit-1",
            bash_answer(
                "read-1",
                "ctx resolve echo:C0EXAMPLE01/reply echo:C0EXAMPLE01/999",
                &text,
            ),
        ),
    ])
}

/// A session whose resolve this program cannot read is UNKNOWN, never clean, though it has a
/// resolve row (`unreadable_resolves`). Each run's one worker holds one of them.
#[test]
fn thread_trial_marks_a_session_unknown_for_a_resolve_it_cannot_read() -> Result<()> {
    for round in 0..2 {
        let rig = Rig::new()?;
        let cases = unreadable_resolves(&rig, round)?;
        for (run, (_, events)) in ["A", "B", "C"].iter().zip(&cases) {
            std::fs::write(rig.root.join(format!("read-events-trial-{run}")), events)?;
        }
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/reads_unknown"),
            Some(&json!({"A":["trial-A.r1w1"],"B":["trial-B.r1w1"],"C":["trial-C.r1w1"]})),
            "round {round}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        for (run, (result, _)) in ["A", "B", "C"].iter().zip(&cases) {
            assert!(
                    stderr.contains(&format!(
                        "thread-trial: reads: trial-{run}.r1w1 has a resolve that ended {result}; what it read is UNKNOWN"
                    )),
                    "{stderr}"
                );
        }
    }
    Ok(())
}

/// A text answer of a thread's resolve reads the thread and no pointer, and the row's `thread`
/// is the thread's key, as `ctx thread --json` names it and `settling.tsv` holds it, not the
/// pointer the session asked with. A thread whose key `ctx thread` does not give leaves its
/// session UNKNOWN.
#[test]
fn thread_trial_names_who_read_a_thread_as_text() -> Result<()> {
    let rig = Rig::new()?;
    let text = real_answer(&rig, &["resolve", "--thread", "echo:C0EXAMPLE01/reply"])?;
    ensure!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    std::fs::write(
        rig.root.join("read-events-trial-B"),
        bash_answer(
            "read-1",
            "ctx resolve --thread echo:C0EXAMPLE01/reply",
            &text,
        ),
    )?;
    // The rig's ctx refuses a thread of a pointer that names `refused`. Its answer names the
    // pointer, as ctx's own text answer does, so the row holds the thread the map cannot read.
    std::fs::write(
        rig.root.join("read-events-trial-C"),
        bash_call(
            "read-1",
            "ctx resolve --thread echo:C0EXAMPLE01/refused",
            "echo:C0EXAMPLE01/refused Old source",
        ),
    )?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let settling = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?;
    let key = table_row(
        &settling,
        &["decisions/example.md", "echo:C0EXAMPLE01/reply"],
    )?;
    assert_eq!(key.get(4), Some(&"echo:C0EXAMPLE01"), "{settling}");
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let row = table_row(&reads, &["B", "decisions/example.md"])?;
    assert_eq!(row.get(3), Some(&"-"), "{reads}");
    assert_eq!(row.get(4), Some(&"trial-B.r1w1"), "{reads}");
    let table = std::fs::read_to_string(rig.root.join("out/reads.tsv"))?;
    let row = table_row(&table, &["B", "trial-B.r1w1"])?;
    assert_eq!(row.get(9), Some(&"echo:C0EXAMPLE01"), "{table}");
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown"),
        Some(&json!({"A":["trial-A.r1w1"],"B":[],"C":["trial-C.r1w1"]}))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
            stderr.contains("thread-trial: reads: trial-C.r1w1 has a thread read whose key ctx thread did not give; what it read is UNKNOWN"),
            "{stderr}"
        );
    Ok(())
}

/// Adds one message to a trial window or to the resolver's separate fixture.
fn append_thread_message(path: &Path, pointer: &str, ts: &str, text: &str) -> Result<()> {
    use std::io::Write as _;
    let record = json!({"source":"echo","record":{"pointer":pointer,
            "stream":"C0EXAMPLE01","thread":"echo:C0EXAMPLE01","ts":ts,"text":text}});
    writeln!(
        std::fs::OpenOptions::new().append(true).open(path)?,
        "{record}"
    )?;
    Ok(())
}

fn assert_thread_read_report(rig: &Rig) -> Result<()> {
    let settling = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?;
    let eligible = table_row(&settling, &["decisions/example.md", "echo:C0EXAMPLE01/old"])?;
    let absent = table_row(&settling, &["decisions/example.md", "echo:C0EXAMPLE01/999"])?;
    assert_eq!(eligible.get(5), Some(&"y"), "{settling}");
    assert_eq!(absent.get(2), Some(&"n"), "{settling}");
    assert_eq!(absent.get(5), Some(&"n"), "{settling}");
    let ghost = table_row(
        &settling,
        &["decisions/example.md", "echo:C0EXAMPLE01/ghost"],
    )?;
    assert_eq!(ghost.get(2), Some(&"y"), "{settling}");
    assert_eq!(ghost.get(5), Some(&"n"), "{settling}");
    let live = table_row(
        &settling,
        &["decisions/example.md", "echo:C0EXAMPLE01/live"],
    )?;
    assert_eq!(live.get(2), Some(&"n"), "{settling}");
    assert_eq!(live.get(5), Some(&"y"), "{settling}");
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let expected = [
        ("A", "echo:C0EXAMPLE01/old", "trial-A.r1w1"),
        ("A", "echo:C0EXAMPLE01/999", "-"),
        ("A", "echo:C0EXAMPLE01/ghost", "-"),
        ("A", "echo:C0EXAMPLE01/live", "-"),
        ("B", "echo:C0EXAMPLE01/old", "-"),
        ("C", "echo:C0EXAMPLE01/999", "-"),
    ];
    let mut actual = Vec::new();
    for (run, pointer, _) in expected {
        let row = table_row(&reads, &[run, "decisions/example.md", pointer])?;
        actual.push(row.get(4).copied().unwrap_or(""));
    }
    assert_eq!(actual, expected.map(|(_, _, reader)| reader), "{reads}");
    let other = table_row(&reads, &["A", "decisions/other.md", "echo:C0EXAMPLE01/old"])?;
    assert_eq!(other.get(4), Some(&"trial-A.r1w1"), "{reads}");
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown"),
        Some(&json!({"A":[], "B":["trial-B.r1w1"], "C":[]}))
    );
    Ok(())
}

/// A whole text thread read counts; a limited text read and an empty JSON thread do not.
#[test]
fn thread_trial_only_counts_whole_text_thread_reads() -> Result<()> {
    let rig = Rig::new()?;
    // The share contains `ghost`, but the resolver does not return it. Conversely, `live`
    // is returned by the resolver later, when the settling map runs, but is absent from the
    // share and from the whole-thread answer captured below.
    append_thread_message(
        &rig.root
            .join("data/windows/20261127T020000Z-0000/records.jsonl"),
        "echo:C0EXAMPLE01/ghost",
        "2026-11-27T00:00:00.3Z",
        "Dropped",
    )?;
    std::fs::write(
        rig.root.join("settling.txt"),
        "decisions/example.md\techo:C0EXAMPLE01/old\n\
             decisions/example.md\techo:C0EXAMPLE01/999\n\
             decisions/example.md\techo:C0EXAMPLE01/ghost\n\
             decisions/example.md\techo:C0EXAMPLE01/live\n\
             decisions/other.md\techo:C0EXAMPLE01/old\n",
    )?;
    let whole = real_answer(&rig, &["resolve", "--thread", "echo:C0EXAMPLE01/old"])?;
    let newest = real_answer(
        &rig,
        &[
            "resolve",
            "--thread",
            "--newest",
            "1",
            "echo:C0EXAMPLE01/old",
        ],
    )?;
    let missing = real_answer(
        &rig,
        &["--json", "resolve", "--thread", "echo:C0EXAMPLE01/999"],
    )?;
    for output in [&whole, &newest, &missing] {
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let newest_text = String::from_utf8_lossy(&newest.stdout);
    assert!(
        newest_text.contains("older messages of this thread are not shown"),
        "{newest_text}"
    );
    let answer: Value = serde_json::from_slice(&missing.stdout)?;
    assert_eq!(answer.pointer("/data/results/0/records"), Some(&json!([])));
    append_thread_message(
        &rig.root
            .join("resolve-data/windows/20261127T020000Z-0000/records.jsonl"),
        "echo:C0EXAMPLE01/live",
        "2026-11-27T00:00:00.4Z",
        "Live",
    )?;
    std::fs::write(
        rig.root.join("read-events-trial-A"),
        bash_answer(
            "read-1",
            "ctx resolve --thread echo:C0EXAMPLE01/old",
            &whole,
        ),
    )?;
    std::fs::write(
        rig.root.join("read-events-trial-B"),
        bash_answer(
            "read-1",
            "ctx resolve --thread --newest 1 echo:C0EXAMPLE01/old",
            &newest,
        ),
    )?;
    std::fs::write(
        rig.root.join("read-events-trial-C"),
        tool_answer(
            "read-1",
            "ctx_resolve",
            &json!({"pointers":["echo:C0EXAMPLE01/999"], "thread":true}),
            &missing,
        ),
    )?;
    let out = rig.command_with_control(false, false, false)?.output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_thread_read_report(&rig)
}
