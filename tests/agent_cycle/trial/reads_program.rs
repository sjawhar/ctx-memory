//! What `runner/lib/reads.jq`, the trial's reader of what a session read, reads from a session's
//! events: which call is a ctx read, how it ended, which pointers and record paths it read, and
//! what its row withholds. Its own suite, with a rig over a fixture tree
//! (`tests/fixtures/reads-tree`) and the helpers below.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, repo, scratch};

/// A scratch directory with a copy of the fixture tree and its data directory, and `ctx` over
/// them.
struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new() -> Result<Self> {
        Ok(Self {
            root: scratch("reads-program")?,
        })
    }

    /// Copies `tests/fixtures/reads-tree`'s `tree` and `data` into the rig.
    fn copy_fixture(&self) -> Result<()> {
        for part in ["tree", "data"] {
            let out = Command::new("cp")
                .arg("-R")
                .arg(repo().join("tests/fixtures/reads-tree").join(part))
                .arg(self.root.join(part))
                .output()?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    }

    fn ctx(&self, args: &[&str]) -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(self.root.join("tree"))
            .args(args)
            .env("CTX_DATA_DIR", self.root.join("data"))
            .env("CTX_STATE_DIR", self.root.join("state"))
            .env_remove("CTX_SERVER")
            .env_remove("CTX_SERVER_AUDIENCE")
            .env_remove("CTX_IMPERSONATE_SA")
            .env_remove("CTX_MEMORY_REMOTE")
            .output()?)
    }

    /// `ctx` with the echo source fixture on `PATH`, answering no resolve (`ECHO_RESOLVE=empty`):
    /// a pointer resolves only from the fixture's stored windows.
    fn ctx_with_echo_source(&self, args: &[&str]) -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(self.root.join("tree"))
            .args(args)
            .env("CTX_DATA_DIR", self.root.join("data"))
            .env("CTX_STATE_DIR", self.root.join("state"))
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
            .env_remove("CTX_MEMORY_REMOTE")
            .output()?)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = remove_scratch(&self.root);
    }
}

fn ok(out: &Output) -> Result<()> {
    ensure!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn reads(events: &[Value]) -> Result<Vec<Value>> {
    reads_with_hashes(events, &json!({}))
}

fn reads_with_hashes(events: &[Value], hashes: &Value) -> Result<Vec<Value>> {
    reads_in(&repo().join("runner/lib"), events, hashes)
}

/// The rows `reads.jq` in library directory `lib` gives for `events`.
fn reads_in(lib: &Path, events: &[Value], hashes: &Value) -> Result<Vec<Value>> {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new("jq")
        .args(["-nRc", "-L"])
        .arg(lib)
        .args([
            "--arg",
            "session",
            "trial-B.r1w1",
            "--argjson",
            "query_hashes",
        ])
        .arg(hashes.to_string())
        .arg("include \"reads\"; reads($session; $query_hashes)")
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

/// The plan's control (a): `reads.jq` with the pointers of a resolve taken from every
/// pointer-shaped token of its answer text, in place of the records its JSON answer returned.
fn token_reading_reads(events: &[Value]) -> Result<Vec<Value>> {
    let program = std::fs::read_to_string(repo().join("runner/lib/reads.jq"))?;
    let rule = "($results | returned_pointers)";
    ensure!(
        program.matches(rule).count() == 1,
        "reads.jq no longer reads a resolve's pointers as {rule}"
    );
    let lib = scratch("reads-token-control")?;
    std::fs::copy(
        repo().join("runner/lib/contract.jq"),
        lib.join("contract.jq"),
    )?;
    std::fs::write(
        lib.join("reads.jq"),
        program.replace(
            rule,
            r#"([$answer | scan("[a-z][a-z0-9+.-]*:[^[:space:]\"]{1,2000}")] | unique)"#,
        ),
    )?;
    let rows = reads_in(&lib, events, &json!({}));
    remove_scratch(&lib)?;
    rows
}

/// Whether `row`'s pointers hold `pointer`.
fn reads_pointer(row: &Value, pointer: &str) -> bool {
    row.get("pointers")
        .and_then(Value::as_array)
        .is_some_and(|pointers| pointers.contains(&json!(pointer)))
}

/// Sets the value at JSON `pointer` in `value`, adding its last key to the object above it.
fn set(value: &mut Value, pointer: &str, new: Value) -> Result<()> {
    let (parent, key) = pointer
        .rsplit_once('/')
        .context("a pointer without a key")?;
    value
        .pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .with_context(|| format!("{parent} is no object"))?
        .insert(key.to_owned(), new);
    Ok(())
}

/// The one row `rows` holds.
fn one_row(rows: Vec<Value>) -> Result<Value> {
    let mut rows = rows.into_iter();
    let row = rows.next().context("no row")?;
    ensure!(rows.next().is_none(), "more than one row");
    Ok(row)
}

/// The fixture's bash call of `command`, answered with `output` as omp records it.
fn resolve_events(command: &str, output: &Output) -> Result<Vec<Value>> {
    let fixture = std::fs::read_to_string(repo().join("tests/fixtures/omp-bash-events.jsonl"))?;
    let mut events: Vec<Value> = fixture
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    set(
        events.get_mut(0).context("no start event")?,
        "/args/command",
        json!(command),
    )?;
    let end = events.get_mut(1).context("no end event")?;
    set(
        end,
        "/result/content/0/text",
        json!(String::from_utf8_lossy(&output.stdout).as_ref()),
    )?;
    set(end, "/isError", json!(!output.status.success()))?;
    set(end, "/result/details/exitCode", json!(output.status.code()))?;
    Ok(events)
}

/// ctx exits 1 when any pointer of a resolve names no message, and still answers every pointer:
/// the session sees that whole answer (a bash call's, or a read tool's with `isError`), so the
/// records of each result with no error are read, the result is `partial`, and a pointer whose
/// result failed is listed under its error, never as read.
#[test]
fn the_reads_program_tells_a_read_pointer_from_a_missing_one() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let present = rig.ctx_with_echo_source(&["--json", "resolve", "echo:C0EXAMPLE01/101"])?;
    let missing = rig.ctx_with_echo_source(&["--json", "resolve", "echo:C0EXAMPLE01/999"])?;
    let both = rig.ctx_with_echo_source(&[
        "--json",
        "resolve",
        "echo:C0EXAMPLE01/101",
        "echo:C0EXAMPLE01/999",
    ])?;
    ok(&present)?;
    for output in [&missing, &both] {
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    let answer: Value = serde_json::from_slice(&missing.stdout)?;
    assert_eq!(
        answer.pointer("/data/results/0/input"),
        Some(&json!("echo:C0EXAMPLE01/999"))
    );
    assert_eq!(
        answer.pointer("/data/results/0/error"),
        Some(&json!("not found"))
    );
    let answer: Value = serde_json::from_slice(&both.stdout)?;
    assert_eq!(
        answer.pointer("/data/results/0/records/0/pointer"),
        Some(&json!("echo:C0EXAMPLE01/101"))
    );
    assert_eq!(
        answer.pointer("/data/results/1/error"),
        Some(&json!("not found"))
    );
    let not_found = json!([{"pointer": "echo:C0EXAMPLE01/999", "error": "not found"}]);
    let first = resolve_events("ctx --json resolve echo:C0EXAMPLE01/101", &present)?;
    let second = resolve_events("ctx --json resolve echo:C0EXAMPLE01/999", &missing)?;
    let row = one_row(reads(&first)?)?;
    assert_eq!(row.get("result"), Some(&json!("ok")));
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/101"])));
    assert_eq!(row.get("failed"), Some(&json!([])));
    let row = one_row(reads(&second)?)?;
    assert_eq!(row.get("result"), Some(&json!("partial")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    assert_eq!(row.get("failed"), Some(&not_found));
    for events in [
        resolve_events(
            "ctx --json resolve echo:C0EXAMPLE01/101 echo:C0EXAMPLE01/999",
            &both,
        )?,
        resolve_tool_events(
            &json!({"pointers": ["echo:C0EXAMPLE01/101", "echo:C0EXAMPLE01/999"]}),
            &both,
        )?,
    ] {
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("result"), Some(&json!("partial")), "{row}");
        assert_eq!(
            row.get("pointers"),
            Some(&json!(["echo:C0EXAMPLE01/101"])),
            "{row}"
        );
        assert_eq!(row.get("failed"), Some(&not_found), "{row}");
    }
    // Control (a): reads.jq taking every pointer-shaped token of the answer claims /999 read.
    let naive = one_row(token_reading_reads(&second)?)?;
    assert!(reads_pointer(&naive, "echo:C0EXAMPLE01/999"), "{naive}");
    // Control (b): with the end paired to no start, the answer is read as no answer.
    let mut unpaired = first.clone();
    set(
        unpaired.get_mut(1).context("no end event")?,
        "/toolCallId",
        json!("different-call"),
    )?;
    let row = one_row(reads(&unpaired)?)?;
    assert_eq!(row.get("result"), Some(&json!("unfinished")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    // An answer to a call that asked for JSON that is no JSON is `unparsed`: what the session read
    // from it is not known, so no pointer is read.
    let mut garbled = first;
    set(
        garbled.get_mut(1).context("no end event")?,
        "/result/content/0/text",
        json!("echo:C0EXAMPLE01/101 not json"),
    )?;
    let row = one_row(reads(&garbled)?)?;
    assert_eq!(row.get("result"), Some(&json!("unparsed")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    Ok(())
}

/// A thread's resolve echoes the pointer it was asked in `input` and returns the thread's newest
/// messages in `records`: `--newest 1` of /100's thread returns /101 alone. Only the records are
/// read, so a program that read every pointer-shaped string of the answer, `input` among them,
/// fails here.
#[test]
fn the_reads_program_reads_the_records_a_resolve_returned_and_not_its_input() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let thread = rig.ctx_with_echo_source(&[
        "--json",
        "resolve",
        "--thread",
        "--newest",
        "1",
        "echo:C0EXAMPLE01/100",
    ])?;
    ok(&thread)?;
    let answer: Value = serde_json::from_slice(&thread.stdout)?;
    assert_eq!(
        answer.pointer("/data/results/0/input"),
        Some(&json!("echo:C0EXAMPLE01/100"))
    );
    let records: Vec<&Value> = answer
        .pointer("/data/results/0/records")
        .and_then(Value::as_array)
        .context("no records")?
        .iter()
        .filter_map(|record| record.get("pointer"))
        .collect();
    assert_eq!(records, [&json!("echo:C0EXAMPLE01/101")]);
    let events = resolve_events(
        "ctx --json resolve --thread --newest 1 echo:C0EXAMPLE01/100",
        &thread,
    )?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("result"), Some(&json!("ok")));
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/101"])));
    // Control (a): reads.jq taking every pointer-shaped token of the answer text claims /100 read
    // too, which the expectation above refuses.
    let naive = one_row(token_reading_reads(&events)?)?;
    assert!(reads_pointer(&naive, "echo:C0EXAMPLE01/100"), "{naive}");
    assert_ne!(naive.get("pointers"), row.get("pointers"), "{naive}");
    Ok(())
}

/// A `ctx_resolve` tool call's start and end events around `output`, as the read tool reports
/// ctx's JSON answer: its text less the final newline, and details `{exitCode, bytes}`.
fn resolve_tool_events(args: &Value, output: &Output) -> Result<Vec<Value>> {
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let code = output.status.code().context("ctx ended by a signal")?;
    Ok(vec![
        json!({"type": "tool_execution_start", "toolCallId": "example-tool-call",
               "toolName": "ctx_resolve", "args": args}),
        json!({"type": "tool_execution_end", "toolCallId": "example-tool-call",
               "toolName": "ctx_resolve",
               "result": {"content": [{"type": "text", "text": text}],
                          "details": {"exitCode": code, "bytes": text.len()}},
               "isError": code != 0}),
    ])
}

#[test]
fn the_reads_program_reads_a_ctx_resolve_tool_call() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let present = rig.ctx_with_echo_source(&["--json", "resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&present)?;
    let row = one_row(reads(&resolve_tool_events(
        &json!({"pointers": ["echo:C0EXAMPLE01/101"]}),
        &present,
    )?)?)?;
    assert_eq!(row.get("command"), Some(&json!("resolve")));
    assert_eq!(
        row.get("args"),
        Some(&json!(["--pointers", "echo:C0EXAMPLE01/101"]))
    );
    assert_eq!(row.get("result"), Some(&json!("ok")));
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/101"])));
    let thread = rig.ctx_with_echo_source(&[
        "--json",
        "resolve",
        "--thread",
        "--newest",
        "200",
        "echo:C0EXAMPLE01/100",
    ])?;
    ok(&thread)?;
    let row = one_row(reads(&resolve_tool_events(
        &json!({"pointers": ["echo:C0EXAMPLE01/100"], "thread": true, "newest": 200}),
        &thread,
    )?)?)?;
    assert_eq!(row.get("command"), Some(&json!("resolve --thread")));
    assert_eq!(row.get("thread"), Some(&json!(null)));
    assert_eq!(
        row.get("pointers"),
        Some(&json!(["echo:C0EXAMPLE01/100", "echo:C0EXAMPLE01/101"]))
    );
    let mut refused = resolve_tool_events(
        &json!({"pointers": ["echo:C0EXAMPLE01/100"], "thread": true}),
        &thread,
    )?;
    let end = refused.get_mut(1).context("no end event")?;
    set(end, "/isError", json!(true))?;
    set(
        end,
        "/result/details",
        json!({"exitCode": 0, "bytes": 300_000, "tooLong": true}),
    )?;
    set(
        end,
        "/result/content/0/text",
        json!("answer too long: 300000 bytes"),
    )?;
    let row = one_row(reads(&refused)?)?;
    assert_eq!(row.get("result"), Some(&json!("too-long")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    Ok(())
}

#[test]
fn the_reads_program_reads_a_text_answer_of_pointers_from_its_arguments() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let pointer = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&pointer)?;
    let row = one_row(reads(&resolve_events(
        "ctx resolve echo:C0EXAMPLE01/101",
        &pointer,
    )?)?)?;
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/101"])));
    let thread = rig.ctx(&["resolve", "--thread", "echo:C0EXAMPLE01/100"])?;
    ok(&thread)?;
    let row = one_row(reads(&resolve_events(
        "ctx resolve --thread echo:C0EXAMPLE01/100",
        &thread,
    )?)?)?;
    assert_eq!(row.get("pointers"), Some(&json!([])));
    assert_eq!(row.get("thread"), Some(&json!("echo:C0EXAMPLE01/100")));
    // A text answer of a resolve that exits 1 holds the read and the failed pointers alike, and
    // the program does not read text: it reads no pointer, and the trial counts the session
    // UNKNOWN.
    let failed =
        rig.ctx_with_echo_source(&["resolve", "echo:C0EXAMPLE01/101", "echo:C0EXAMPLE01/999"])?;
    assert_eq!(
        failed.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&failed.stdout)
    );
    let row = one_row(reads(&resolve_events(
        "ctx resolve echo:C0EXAMPLE01/101 echo:C0EXAMPLE01/999",
        &failed,
    )?)?)?;
    assert_eq!(row.get("result"), Some(&json!("exit-1")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    Ok(())
}

/// ctx prints each pointer its text answer holds, so a text resolve reads only the pointer
/// arguments its own answer names. An answer that names all of them is `ok`. One that leaves any
/// unnamed is no answer to what was asked: it is `unnamed`, so the trial counts its session
/// UNKNOWN, and it still credits the pointers it names.
#[test]
fn a_text_resolve_reads_only_the_pointers_its_answer_names() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let other = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&other)?;
    let answer = String::from_utf8_lossy(&other.stdout).into_owned();
    assert!(answer.contains("echo:C0EXAMPLE01/101"), "{answer}");
    assert!(!answer.contains("echo:C0EXAMPLE01/102"), "{answer}");
    // The call asked for /102 and /101, and the answer names /101 alone.
    let row = one_row(reads(&resolve_events(
        "ctx resolve echo:C0EXAMPLE01/102 echo:C0EXAMPLE01/101",
        &other,
    )?)?)?;
    assert_eq!(row.get("result"), Some(&json!("unnamed")), "{row}");
    assert_eq!(
        row.get("pointers"),
        Some(&json!(["echo:C0EXAMPLE01/101"])),
        "{row}"
    );
    // The shell reads `1\02` as `102`, and the answer names /102; the word as typed is unnamed.
    let mut events = resolve_events(
        "ctx resolve echo:C0EXAMPLE01/101 echo:C0EXAMPLE01/1\\02",
        &other,
    )?;
    set(
        events.get_mut(1).context("no end event")?,
        "/result/content/0/text",
        json!("echo:C0EXAMPLE01/101\nFirst\n\necho:C0EXAMPLE01/102\nSecond"),
    )?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("result"), Some(&json!("unnamed")), "{row}");
    assert_eq!(
        row.get("pointers"),
        Some(&json!(["echo:C0EXAMPLE01/101"])),
        "{row}"
    );
    // An answer that names every pointer asked is a whole read of them.
    set(
        events.get_mut(0).context("no start event")?,
        "/args/command",
        json!("ctx resolve echo:C0EXAMPLE01/101 echo:C0EXAMPLE01/102"),
    )?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("result"), Some(&json!("ok")), "{row}");
    assert_eq!(
        row.get("pointers"),
        Some(&json!(["echo:C0EXAMPLE01/101", "echo:C0EXAMPLE01/102"])),
        "{row}"
    );
    // An answer that names no pointer the call asked for, or that is no ctx answer at all.
    for (command, output_text) in [
        ("ctx resolve echo:C0EXAMPLE01/102", None),
        ("ctx resolve echo:C0EXAMPLE01/102", Some("x")),
    ] {
        let mut events = resolve_events(command, &other)?;
        if let Some(text) = output_text {
            set(
                events.get_mut(1).context("no end event")?,
                "/result/content/0/text",
                json!(text),
            )?;
        }
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("result"), Some(&json!("unnamed")), "{row}");
        assert_eq!(row.get("pointers"), Some(&json!([])), "{row}");
    }
    Ok(())
}

/// ctx's text answer prints each message's pointer (src/record.rs), so a text thread read names
/// its thread only when its answer holds the pointer it asked for. An answer about another
/// thread is `unnamed`: it names no thread, and the trial counts its session UNKNOWN.
#[test]
fn a_text_thread_read_names_its_thread_only_when_the_answer_holds_it() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let thread = rig.ctx(&["resolve", "--thread", "echo:C0EXAMPLE01/100"])?;
    ok(&thread)?;
    let answer = String::from_utf8_lossy(&thread.stdout).into_owned();
    assert!(answer.contains("echo:C0EXAMPLE01/100"), "{answer}");
    assert!(!answer.contains("echo:C0EXAMPLE02/1"), "{answer}");
    let row = one_row(reads(&resolve_events(
        "ctx resolve --thread echo:C0EXAMPLE01/100",
        &thread,
    )?)?)?;
    assert_eq!(row.get("result"), Some(&json!("ok")), "{row}");
    assert_eq!(
        row.get("thread"),
        Some(&json!("echo:C0EXAMPLE01/100")),
        "{row}"
    );
    // The same answer under a call that asked for another thread names no thread at all.
    let row = one_row(reads(&resolve_events(
        "ctx resolve --thread echo:C0EXAMPLE02/1",
        &thread,
    )?)?)?;
    assert_eq!(row.get("result"), Some(&json!("unnamed")), "{row}");
    assert_eq!(row.get("thread"), Some(&json!(null)), "{row}");
    assert_eq!(row.get("pointers"), Some(&json!([])), "{row}");
    Ok(())
}

/// A thread read with a limit does not establish that the session saw every message. An empty
/// JSON thread is not a text-thread read, and ctx's text `not found` answer is not a whole read.
#[test]
fn the_reads_program_distinguishes_whole_thread_reads() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let newest = rig.ctx_with_echo_source(&[
        "resolve",
        "--thread",
        "--newest",
        "1",
        "echo:C0EXAMPLE01/100",
    ])?;
    ok(&newest)?;
    let text = String::from_utf8_lossy(&newest.stdout);
    assert!(
        text.contains("older messages of this thread are not shown"),
        "{text}"
    );
    assert!(text.contains("echo:C0EXAMPLE01/101"), "{text}");
    let newest_row = one_row(reads(&resolve_events(
        "ctx resolve --thread --newest 1 echo:C0EXAMPLE01/100",
        &newest,
    )?)?)?;
    let newest_equals =
        rig.ctx_with_echo_source(&["resolve", "--thread", "--newest=1", "echo:C0EXAMPLE01/100"])?;
    ok(&newest_equals)?;
    let equals_row = one_row(reads(&resolve_events(
        "ctx resolve --thread --newest=1 echo:C0EXAMPLE01/100",
        &newest_equals,
    )?)?)?;

    let missing =
        rig.ctx_with_echo_source(&["--json", "resolve", "--thread", "echo:C0EXAMPLE01/999"])?;
    ok(&missing)?;
    let answer: Value = serde_json::from_slice(&missing.stdout)?;
    assert_eq!(answer.pointer("/data/results/0/records"), Some(&json!([])));
    let missing_row = one_row(reads(&resolve_tool_events(
        &json!({"pointers":["echo:C0EXAMPLE01/999"], "thread":true}),
        &missing,
    )?)?)?;
    let missing_text =
        rig.ctx_with_echo_source(&["resolve", "--thread", "echo:C0EXAMPLE01/999"])?;
    ok(&missing_text)?;
    assert!(String::from_utf8_lossy(&missing_text.stdout)
        .lines()
        .any(|line| line == "  not found"));
    let missing_text_row = one_row(reads(&resolve_events(
        "ctx resolve --thread echo:C0EXAMPLE01/999",
        &missing_text,
    )?)?)?;
    let whole = rig.ctx_with_echo_source(&["resolve", "--thread", "echo:C0EXAMPLE01/100"])?;
    ok(&whole)?;
    let whole_row = one_row(reads(&resolve_events(
        "ctx resolve --thread echo:C0EXAMPLE01/100",
        &whole,
    )?)?)?;
    let rows = [
        newest_row,
        equals_row,
        missing_row,
        missing_text_row,
        whole_row,
    ];
    let actual: Vec<_> = rows
        .iter()
        .map(|row| (row.get("result"), row.get("thread")))
        .collect();
    assert_eq!(
        actual,
        [
            (Some(&json!("newest")), Some(&json!(null))),
            (Some(&json!("newest")), Some(&json!(null))),
            (Some(&json!("ok")), Some(&json!(null))),
            (Some(&json!("not-found")), Some(&json!(null))),
            (Some(&json!("ok")), Some(&json!("echo:C0EXAMPLE01/100"))),
        ]
    );
    Ok(())
}

/// One text resolve can ask for multiple threads; recording just one would hide the others.
#[test]
fn the_reads_program_marks_a_text_read_of_multiple_threads_unknown() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    for first in ["echo:C0EXAMPLE02/200", "echo:C0EXAMPLE02/1"] {
        let output =
            rig.ctx_with_echo_source(&["resolve", "--thread", first, "echo:C0EXAMPLE01/100"])?;
        ok(&output)?;
        if first.ends_with("/200") {
            assert!(!String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line == "  not found"));
        }
        let command = format!("ctx resolve --thread {first} echo:C0EXAMPLE01/100");
        let row = one_row(reads(&resolve_events(&command, &output)?)?)?;
        assert_eq!(row.get("result"), Some(&json!("threads")), "{row}");
        assert_eq!(row.get("thread"), Some(&json!(null)), "{row}");
        assert_eq!(row.get("pointers"), Some(&json!([])), "{row}");
    }
    Ok(())
}

/// A source error may contain credentials; it is never copied into a trial's public report.
#[test]
fn the_reads_program_withholds_source_errors() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx_with_echo_source(&["--json", "resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let mut events = resolve_events("ctx --json resolve echo:C0EXAMPLE01/101", &output)?;
    let answer = json!({"data":{"results":[{"input":"echo:C0EXAMPLE01/101",
        "pointer":"echo:C0EXAMPLE01/101","records":[],
        "error":"slack: token xoxb-SECRET refused"}]}});
    let end = events.get_mut(1).context("no end event")?;
    set(end, "/result/content/0/text", json!(answer.to_string()))?;
    set(end, "/isError", json!(true))?;
    set(end, "/result/details/exitCode", json!(1))?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(
        row.get("failed"),
        Some(&json!([
            {"pointer":"echo:C0EXAMPLE01/101", "error":"(withheld)"}
        ]))
    );
    assert_eq!(row.get("pointers"), Some(&json!([])));
    Ok(())
}

/// A notice can report an incomplete answer without truncation metadata. A page continuation
/// alone is not a cut: it says where to continue, not that omp removed output.
#[test]
fn the_reads_program_distinguishes_cut_notices_from_page_continuations() -> Result<()> {
    let mut mismatches = Vec::new();
    for (notice, expected) in [
        ("[Some lines truncated to 768 bytes]", "cut"),
        ("[Showing lines 1-2; 10 lines elided]", "cut"),
        ("[Read artifact://0 for full output]", "cut"),
        ("[Showing line 1 (partial, 4KB of 10KB) of 1]", "cut"),
        (
            "[Read artifact://0 for a head/tail sample; 1MB from its middle was not saved]",
            "cut",
        ),
        (
            "[Full output was not saved completely (artifact write failed)]",
            "cut",
        ),
        ("[Line 42 is 100KB and exceeds the 50KB limit]", "cut"),
        ("[Showing lines 1-300 of 6000. Use :301 to continue]", "ok"),
    ] {
        let events = vec![
            json!({"type":"tool_execution_start", "toolCallId":"notice", "toolName":"bash",
                   "args":{"command":"ctx resolve echo:C0EXAMPLE01/101"}}),
            json!({"type":"tool_execution_end", "toolCallId":"notice", "toolName":"bash",
                   "result":{"content":[{"type":"text",
                                         "text":format!("echo:C0EXAMPLE01/101 answer\n{notice}")}],
                             "details":{}}, "isError":false}),
        ];
        let row = one_row(reads(&events)?)?;
        let input = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let log = crate::job_log::summarized(&input)?;
        let logged = log
            .iter()
            .find(|line| line.get("type") == Some(&json!("tool_call")))
            .context("job log has no tool call")?
            .get("truncated")
            == Some(&json!(true));
        if logged != (expected == "cut") || logged != (row.get("result") == Some(&json!("cut"))) {
            mismatches.push(format!(
                "{notice}: job-log truncated {logged}, reads row {row}"
            ));
        }
        if row.get("result") != Some(&json!(expected)) {
            mismatches.push(format!("{notice}: expected {expected}, got {row}"));
        }
        if expected == "cut" && row.get("pointers") != Some(&json!([])) {
            mismatches.push(format!("{notice}: cut answer counted pointers: {row}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    Ok(())
}

/// omp cuts a bash answer over its limit out of the middle: it keeps the head and the tail,
/// writes a `[…N ln elided…]` line and a notice, and records the cut in `details.meta.truncation`
/// (output-meta.ts at the pinned release). Such an answer is `cut` whether its meta or its notice
/// lines say so, and reads no pointer. The job log's own test of a cut (`summarize_events`) marks
/// the call `truncated` from the notice lines; each call it marks, this program marks `cut`.
#[test]
fn the_reads_program_marks_an_answer_omp_cut_in_the_middle() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let head = "echo:C0EXAMPLE01/101\nFixture head line";
    let elision = "[…40 ln elided…]";
    let tail = "Fixture tail line";
    let notice = "[Showing lines 1-20 and 61-80 of 80; 40 middle lines (2.0KB) elided. Read artifact://0 for full output]";
    let meta = json!({"truncation": {"direction": "middle", "truncatedBy": "bytes",
        "totalLines": 80, "totalBytes": 4096, "outputLines": 41, "outputBytes": 2048,
        "headRange": {"start": 1, "end": 20}, "tailRange": {"start": 61, "end": 80},
        "elidedLines": 40, "elidedBytes": 2048, "artifactId": "0"}});
    let mut cases = Vec::new();
    for (name, text, meta) in [
        (
            "as omp writes it",
            format!("{head}\n{elision}\n{tail}\n\n{notice}"),
            Some(&meta),
        ),
        ("its meta alone", format!("{head}\n{tail}"), Some(&meta)),
        (
            "its notice lines alone",
            format!("{head}\n{elision}\n{tail}\n\n{notice}"),
            None,
        ),
    ] {
        let mut events = resolve_events(
            "ctx resolve echo:C0EXAMPLE01/101 echo:C0EXAMPLE01/102",
            &output,
        )?;
        let end = events.get_mut(1).context("no end event")?;
        set(end, "/result/content/0/text", json!(text))?;
        if let Some(meta) = meta {
            set(end, "/result/details/meta", meta.clone())?;
        }
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("result"), Some(&json!("cut")), "{name}: {row}");
        assert_eq!(row.get("pointers"), Some(&json!([])), "{name}: {row}");
        cases.push((name.to_owned(), events));
    }
    // Each start/end pair the job log marks `truncated`, here and in the job log's own fixture of
    // cut results, reads `cut` here whenever this program gives it a row.
    let fixture =
        std::fs::read_to_string(repo().join("tests/fixtures/truncated-tool-results.jsonl"))?;
    let fixture: Vec<Value> = fixture
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    for (index, pair) in fixture.chunks(2).enumerate() {
        cases.push((format!("fixture pair {}", index + 1), pair.to_vec()));
    }
    let mut cut_reads = 0;
    for (name, events) in &cases {
        let mut text = String::new();
        for event in events {
            text.push_str(&event.to_string());
            text.push('\n');
        }
        let log = crate::job_log::summarized(&text)?;
        let line = log
            .iter()
            .find(|line| line.get("type") == Some(&json!("tool_call")))
            .with_context(|| format!("{name}: no tool line in {log:?}"))?;
        if line.get("truncated") != Some(&json!(true)) {
            continue;
        }
        if let Some(row) = reads(events)?.first() {
            assert_eq!(row.get("result"), Some(&json!("cut")), "{name}: {row}");
            cut_reads += 1;
        }
    }
    // The middle cut as omp writes it, its notice lines alone, the fixture's cut record show, and
    // the fixture's cut read of a review session's input file.
    assert_eq!(
        cut_reads, 4,
        "the job log marked a different number of cut reads than expected"
    );
    Ok(())
}

/// omp can cut a long bash answer, which then is no JSON. Such an end is `cut`, marked in
/// `details.meta.limits.columnTruncated` as omp marks it: the session may read the whole answer
/// through the artifact the notice names, so a `cut` resolve reads no pointer and no thread here,
/// and the trial counts its session as UNKNOWN.
#[test]
fn the_reads_program_marks_a_cut_answer() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx(&["--json", "resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let cut = "{\"version\":1,\"command\":\"resolve\",\"data\":{\"res…\n\n\n[Some lines truncated to 768 bytes. Use artifact://0:raw:1-1 to read line 1 whole]";
    for command in [
        "ctx resolve echo:C0EXAMPLE01/101 --json",
        "ctx resolve --thread echo:C0EXAMPLE01/100 --json",
    ] {
        let mut events = resolve_events(command, &output)?;
        let end = events.get_mut(1).context("no end event")?;
        set(end, "/result/content/0/text", json!(cut))?;
        set(
            end,
            "/result/details/meta",
            json!({"limits": {"columnTruncated": {"maxColumn": 768, "unit": "bytes", "artifactId": "0", "lines": {"first": 1, "last": 1}}}}),
        )?;
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("result"), Some(&json!("cut")), "{command}");
        assert_eq!(row.get("pointers"), Some(&json!([])), "{command}");
        assert_eq!(row.get("thread"), Some(&json!(null)), "{command}");
    }
    // A cut search answer still lists the record paths the session saw.
    let mut events = resolve_events("ctx search 'example words'", &output)?;
    let end = events.get_mut(1).context("no end event")?;
    set(
        end,
        "/result/content/0/text",
        json!("decisions/use-one-region.md  Use one region\n[Some lines truncated to 768 bytes]"),
    )?;
    set(
        end,
        "/result/details/meta",
        json!({"limits": {"columnTruncated": {"maxColumn": 768}}}),
    )?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("result"), Some(&json!("cut")));
    assert_eq!(
        row.get("paths"),
        Some(&json!(["decisions/use-one-region.md"]))
    );
    Ok(())
}

/// When two bash calls overlap, omp adds a notice after the answer; ctx's JSON answer is its first
/// line. The events are a real call of a replay session, its shell trace left out.
#[test]
fn the_reads_program_reads_a_json_answer_under_the_busy_shell_notice() -> Result<()> {
    let events: Vec<Value> =
        std::fs::read_to_string(repo().join("tests/fixtures/omp-busy-notice-events.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?;
    let answer = events
        .get(1)
        .and_then(|end| end.pointer("/result/content/0/text"))
        .and_then(Value::as_str)
        .context("no answer")?;
    assert!(
        answer.ends_with("Ran in a copy of the busy session shell; changes here won't persist.")
    );
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("result"), Some(&json!("ok")));
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/700"])));
    assert_eq!(row.get("thread"), Some(&json!(null)));
    // A text answer whose first line is a number is no JSON answer, and ends no stream. ctx
    // prints the pointer it answers, so the text below holds it as ctx's own answer does.
    let mut text = events;
    set(
        text.get_mut(0).context("no start event")?,
        "/args/command",
        json!("ctx resolve echo:C0EXAMPLE01/700"),
    )?;
    set(
        text.get_mut(1).context("no end event")?,
        "/result/content/0/text",
        json!("3\necho:C0EXAMPLE01/700 more text"),
    )?;
    let row = one_row(reads(&text)?)?;
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/700"])));
    Ok(())
}

#[test]
fn the_reads_program_ignores_a_compound_bash_command() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let events = resolve_events("ctx resolve echo:C0EXAMPLE01/101; printf other", &output)?;
    assert_eq!(reads(&events)?, Vec::<Value>::new());
    Ok(())
}

/// Every shape of end this program does not read as an answer: its own suite.
mod malformed;

/// A review session's reads of the input files the runner wrote for it: their own suite.
mod inputs;

/// An answer `ctx_resolve` returns in parts, and the pointers and sha256s a row keeps: their own
/// suite.
mod parts;

#[test]
fn the_reads_program_withholds_free_text() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let events = resolve_events("ctx search 'token-example secret-value'", &output)?;
    let row = one_row(reads_with_hashes(
        &events,
        &json!({"token-example secret-value": "e69d85f980c814e9bdca40ac9e388a162c0d194ae7c7f0c9a6478ed57d22e0bb"}),
    )?)?;
    assert_eq!(
        row.get("args"),
        Some(&json!(["q:sha256:e69d85f980c8 words:2"]))
    );
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("args"), Some(&json!(["q:(withheld) words:2"])));
    let events = resolve_events(
        "ctx open --owner 'Ada Lovelace' --waiting-on '$(id)'",
        &output,
    )?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(
        row.get("args"),
        Some(&json!([
            "--owner",
            "Ada Lovelace",
            "--waiting-on",
            "(withheld)"
        ]))
    );
    // A query that looks like a flag is a query: the tool's `query` value, or a word after `--`.
    let tool = vec![
        json!({"type": "tool_execution_start", "toolCallId": "q", "toolName": "ctx_search",
               "args": {"query": "-secretword"}}),
        json!({"type": "tool_execution_end", "toolCallId": "q", "toolName": "ctx_search",
               "result": {"content": [{"type": "text", "text": "{}"}], "details": {"exitCode": 0, "bytes": 2}},
               "isError": false}),
    ];
    let row = one_row(reads(&tool)?)?;
    assert_eq!(
        row.get("args"),
        Some(&json!(["--query", "q:(withheld) words:1"]))
    );
    let events = resolve_events("ctx search -- -secretword", &output)?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(
        row.get("args"),
        Some(&json!(["--", "q:(withheld) words:1"]))
    );
    // Only known flags are kept: a parameter's value or a word shaped like a flag is withheld.
    for (tool, args, expected) in [
        (
            "ctx_dossier",
            json!({"entity": "-secretword"}),
            json!(["--entity", "(withheld)"]),
        ),
        (
            "ctx_dossier",
            json!({"entity": "-secretword", "named": true}),
            json!(["--entity", "(withheld)", "--named"]),
        ),
        (
            "ctx_record_show",
            json!({"path": "-secretword"}),
            json!(["--path", "(withheld)"]),
        ),
    ] {
        let events = vec![
            json!({"type": "tool_execution_start", "toolCallId": "f", "toolName": tool, "args": args}),
            json!({"type": "tool_execution_end", "toolCallId": "f", "toolName": tool,
                   "result": {"content": [{"type": "text", "text": "{}"}], "details": {"exitCode": 0, "bytes": 2}},
                   "isError": false}),
        ];
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("args"), Some(&expected), "{tool}");
    }
    let events = resolve_events("ctx search -secretword", &output)?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("args"), Some(&json!(["(withheld)"])));
    Ok(())
}
