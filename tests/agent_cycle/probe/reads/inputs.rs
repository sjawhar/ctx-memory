//! A review session reads the records it reviews and the sources they cite from files the runner
//! wrote for it, `<session>.inputs/records/<n>.json` and `cited/<m>.json` (runner/lib/review.sh's
//! `review_inputs`), with omp's `read` tool. The events here are a real review session's, from a
//! replay probe, with the runner's data directory written `@CTX_DATA_DIR@`.

use super::*;

const DATA_DIR: &str = "/scratch/runner-data";

/// The real read events of review session `trial-B.r1v1`, its data directory at `DATA_DIR`:
/// index.json, records/0.json (cut at a column), records/1.json and cited/2.json whole, then a
/// selection of records/0.json.
fn review_reads() -> Result<Vec<Value>> {
    std::fs::read_to_string(repo().join("tests/fixtures/review-input-reads.jsonl"))?
        .replace("@CTX_DATA_DIR@", DATA_DIR)
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

/// That session's inputs as the trial passes them: their directory and the runner's index.
fn review_inputs() -> Result<Value> {
    let index = std::fs::read_to_string(
        repo().join("tests/fixtures/review-inputs/trial-B.r1v1.inputs/index.json"),
    )?;
    Ok(json!({
        "dir": format!("{DATA_DIR}/agent-sessions/trial-B.r1v1.inputs"),
        "index": serde_json::from_str::<Value>(&index)?,
    }))
}

/// The rows `reads.jq` gives `events` as session `session`'s, with `inputs`.
fn input_reads(session: &str, events: &[Value], inputs: &Value) -> Result<Vec<Value>> {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new("jq")
        .args(["-nRc", "-L"])
        .arg(repo().join("runner/lib"))
        .args(["--arg", "session", session, "--argjson", "inputs"])
        .arg(inputs.to_string())
        .arg("include \"reads\"; reads($session; {}; $inputs)")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        let input = child.stdin.as_mut().context("jq stdin")?;
        for event in events {
            writeln!(input, "{event}")?;
        }
    }
    let output = child.wait_with_output()?;
    ok(&output)?;
    String::from_utf8(output.stdout)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

/// Each row's input file, command, result, arguments and pointers, in order.
fn summary(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            json!([
                row.get("input"),
                row.get("command"),
                row.get("result"),
                row.get("args"),
                row.get("pointers")
            ])
        })
        .collect()
}

/// A whole read of the session's own cited answer reads that answer's records with no error, a
/// whole read of its own record answer shows that record, and a read omp cut, or a selection of
/// a file, reads nothing; a read of any other input file gives no row.
#[test]
fn the_reads_program_reads_a_review_sessions_own_input_files() -> Result<()> {
    let rows = input_reads("trial-B.r1v1", &review_reads()?, &review_inputs()?)?;
    assert_eq!(
        summary(&rows),
        [
            json!([
                "records/0.json",
                "record show",
                "cut",
                [
                    "--input",
                    "records/0.json",
                    "commitments/bundles-built-by-2026-11-04.md"
                ],
                []
            ]),
            json!([
                "records/1.json",
                "record show",
                "ok",
                ["--input", "records/1.json", "decisions/use-one-region.md"],
                []
            ]),
            json!([
                "cited/2.json",
                "resolve",
                "ok",
                ["--input", "cited/2.json"],
                ["echo:C0EXAMPLE01/700"]
            ]),
            json!([
                "records/0.json",
                "record show",
                "selected",
                [
                    "--input",
                    "records/0.json",
                    "commitments/bundles-built-by-2026-11-04.md"
                ],
                []
            ]),
        ],
        "{rows:?}"
    );
    Ok(())
}

/// What the program cannot tie to this session's own inputs credits nothing and reads as a read
/// it cannot see: another session's input files (`foreign`), a file the runner's index does not
/// name (`unmapped`), and a read with arguments beyond its path (`selected`).
#[test]
fn the_reads_program_credits_no_input_read_it_cannot_tie_to_the_session() -> Result<()> {
    let cited: Vec<Value> = review_reads()?
        .into_iter()
        .filter(|event| event.get("toolCallId") == Some(&json!("toolu_01QKsejR1WZEv3D71fNc5ZxW")))
        .collect();
    assert_eq!(cited.len(), 2);
    let inputs = review_inputs()?;
    let foreign = one_row(input_reads("trial-B.r1v2", &cited, &inputs)?)?;
    let unindexed = one_row(input_reads(
        "trial-B.r1v1",
        &cited,
        &json!({"dir": inputs.get("dir"), "index": null}),
    )?)?;
    let mut paged = cited.clone();
    set(
        paged.get_mut(0).context("no start event")?,
        "/args/limit",
        json!(1),
    )?;
    let paged = one_row(input_reads("trial-B.r1v1", &paged, &inputs)?)?;
    for (row, result) in [
        (foreign, "foreign"),
        (unindexed, "unmapped"),
        (paged, "selected"),
    ] {
        assert_eq!(row.get("result"), Some(&json!(result)), "{row}");
        assert_eq!(row.get("pointers"), Some(&json!([])), "{row}");
    }
    Ok(())
}

/// The runner names each input file by one absolute path. A read of the session's inputs spelled
/// any other way, and any read that climbs out of the session's directory with `..`, is a read
/// this program cannot tie to a file: `unmapped`, crediting nothing, so the session is UNKNOWN.
/// The plain path stays a whole read of the file.
#[test]
fn the_reads_program_credits_no_input_read_spelled_another_way() -> Result<()> {
    let cited: Vec<Value> = review_reads()?
        .into_iter()
        .filter(|event| event.get("toolCallId") == Some(&json!("toolu_01QKsejR1WZEv3D71fNc5ZxW")))
        .collect();
    let inputs = review_inputs()?;
    let dir = format!("{DATA_DIR}/agent-sessions/trial-B.r1v1.inputs");
    let read_as = |path: &str| -> Result<Vec<Value>> {
        let mut events = cited.clone();
        set(
            events.get_mut(0).context("no start event")?,
            "/args/path",
            json!(path),
        )?;
        input_reads("trial-B.r1v1", &events, &inputs)
    };
    let plain = one_row(read_as(&format!("{dir}/cited/2.json"))?)?;
    assert_eq!(plain.get("result"), Some(&json!("ok")), "{plain}");
    assert_eq!(
        plain.get("pointers"),
        Some(&json!(["echo:C0EXAMPLE01/700"])),
        "{plain}"
    );
    let mut wrong = Vec::new();
    for path in [
        "trial-B.r1v1.inputs/cited/2.json".to_owned(),
        "../trial-B.r1v1.inputs/cited/2.json".to_owned(),
        format!("{DATA_DIR}/agent-sessions//trial-B.r1v1.inputs/cited/2.json"),
        format!("{DATA_DIR}/agent-sessions/trial-B.r1v1/../trial-B.r1v1.inputs/cited/2.json"),
        format!("{DATA_DIR}/agent-sessions/./trial-B.r1v1.inputs/cited/2.json"),
        format!("{dir}/./cited/2.json"),
        format!("/x/..{dir}/cited/2.json"),
        "../served-B/schemas/decision.yaml".to_owned(),
        // A plain path of the session's own name under a data directory the trial did not run.
        "/elsewhere/agent-sessions/trial-B.r1v1.inputs/cited/2.json".to_owned(),
    ] {
        let rows = read_as(&path)?;
        match rows.as_slice() {
            [row]
                if row.get("result") == Some(&json!("unmapped"))
                    && row.get("pointers") == Some(&json!([])) => {}
            _ => wrong.push(format!("{path}: {rows:?}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// A grep or find that climbs out of the session's directory with `..` reaches every session's
/// inputs, which sit beside that directory: `searched`. A grep of the session's own directory, and
/// a grep whose pattern is `..`, reach no input and give no row.
#[test]
fn the_reads_program_marks_a_search_that_climbs_out() -> Result<()> {
    let inputs = review_inputs()?;
    let call = |id: &str, tool: &str, args: Value| {
        vec![
            json!({"type":"tool_execution_start","toolCallId":id,"toolName":tool,"args":args}),
            json!({"type":"tool_execution_end","toolCallId":id,"toolName":tool,
                   "result":{"content":[{"type":"text","text":"cited/2.json:1:echo:C0EXAMPLE01/700"}],
                             "details":{}},"isError":false}),
        ]
    };
    let mut events = Vec::new();
    events.extend(call(
        "up",
        "grep",
        json!({"pattern":"C0EXAMPLE","path":".."}),
    ));
    events.extend(call(
        "up-find",
        "find",
        json!({"pattern":"../*/cited/*.json"}),
    ));
    events.extend(call(
        "here",
        "grep",
        json!({"pattern":"C0EXAMPLE","path":"."}),
    ));
    events.extend(call(
        "dots",
        "grep",
        json!({"pattern":"..","path":"/scratch/served-B"}),
    ));
    let rows = input_reads("trial-B.r1v1", &events, &inputs)?;
    let found: Vec<(Option<&Value>, Option<&Value>)> = rows
        .iter()
        .map(|row| (row.get("call"), row.get("result")))
        .collect();
    assert_eq!(
        found,
        [
            (Some(&json!("up")), Some(&json!("searched"))),
            (Some(&json!("up-find")), Some(&json!("searched"))),
        ],
        "{rows:?}"
    );
    Ok(())
}

/// A grep whose path holds a wildcard (`*`, `?` or `[`) can reach every session's inputs without
/// naming `.inputs` or climbing with `..`, as `/srv/*/runner-data/agent-sessions` does: `searched`.
/// A wildcard in the pattern searched for, over a plain path, reaches no input and gives no row,
/// and so does a glob, which lists names and reads no file.
#[test]
fn the_reads_program_marks_a_grep_of_a_wildcard_path() -> Result<()> {
    let inputs = review_inputs()?;
    let call = |id: &str, tool: &str, args: Value| {
        vec![
            json!({"type":"tool_execution_start","toolCallId":id,"toolName":tool,"args":args}),
            json!({"type":"tool_execution_end","toolCallId":id,"toolName":tool,
                   "result":{"content":[{"type":"text","text":"cited/2.json:1:echo:C0EXAMPLE01/700"}],
                             "details":{}},"isError":false}),
        ]
    };
    let mut events = Vec::new();
    for (id, path) in [
        ("star", "/srv/*/runner-data/agent-sessions"),
        ("question", "/scratch/runner-dat?/agent-sessions"),
        ("bracket", "/scratch/[r]unner-data"),
    ] {
        events.extend(call(id, "grep", json!({"pattern":"C0EXAMPLE","path":path})));
    }
    events.extend(call(
        "pattern",
        "grep",
        json!({"pattern":"C0EXAMPLE.*[0-9]?","path":"/scratch/served-B"}),
    ));
    events.extend(call(
        "glob",
        "glob",
        json!({"path":"/scratch/**/schemas/*.yaml"}),
    ));
    let rows = input_reads("trial-B.r1v1", &events, &inputs)?;
    let found: Vec<(Option<&Value>, Option<&Value>)> = rows
        .iter()
        .map(|row| (row.get("call"), row.get("result")))
        .collect();
    assert_eq!(
        found,
        [
            (Some(&json!("star")), Some(&json!("searched"))),
            (Some(&json!("question")), Some(&json!("searched"))),
            (Some(&json!("bracket")), Some(&json!("searched"))),
        ],
        "{rows:?}"
    );
    Ok(())
}

/// A search of the inputs reads a part of them this program cannot see: a grep or find inside the
/// input directory, and a grep of a directory above it, read as `searched`. A glob of a directory
/// above them lists names only, and a grep elsewhere reaches no input; neither gives a row.
#[test]
fn the_reads_program_marks_a_search_of_the_inputs() -> Result<()> {
    let inputs = review_inputs()?;
    let dir = format!("{DATA_DIR}/agent-sessions/trial-B.r1v1.inputs");
    let call = |id: &str, tool: &str, args: Value| {
        vec![
            json!({"type":"tool_execution_start","toolCallId":id,"toolName":tool,"args":args}),
            json!({"type":"tool_execution_end","toolCallId":id,"toolName":tool,
                   "result":{"content":[{"type":"text","text":"cited/2.json:1:echo:C0EXAMPLE01/700"}],
                             "details":{}},"isError":false}),
        ]
    };
    let mut events = Vec::new();
    events.extend(call(
        "inside",
        "grep",
        json!({"pattern":"C0EXAMPLE","path":dir}),
    ));
    events.extend(call(
        "found",
        "find",
        json!({"pattern":format!("{dir}/cited/*.json")}),
    ));
    events.extend(call(
        "above",
        "grep",
        json!({"pattern":"C0EXAMPLE","path":DATA_DIR}),
    ));
    events.extend(call("listed", "glob", json!({"path":DATA_DIR})));
    events.extend(call(
        "elsewhere",
        "grep",
        json!({"pattern":"superseded_by","path":"/scratch/served-B"}),
    ));
    let rows = input_reads("trial-B.r1v1", &events, &inputs)?;
    let found: Vec<(Option<&Value>, Option<&Value>)> = rows
        .iter()
        .map(|row| (row.get("call"), row.get("result")))
        .collect();
    assert_eq!(
        found,
        [
            (Some(&json!("inside")), Some(&json!("searched"))),
            (Some(&json!("found")), Some(&json!("searched"))),
            (Some(&json!("above")), Some(&json!("searched"))),
        ],
        "{rows:?}"
    );
    Ok(())
}
