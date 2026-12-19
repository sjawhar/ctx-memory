//! What `run-cycle.sh` writes to the job log while a session runs: one short line of JSON for each
//! tool call and each model turn, as each ends, and never a record's text, a quote or anything a
//! message said. omp's whole event stream goes to the capture beside the transcript directory,
//! which sealing moves into it (`filesystem.rs`), and never to the log: Cloud Logging stops
//! reading a line as JSON at about 100 KB and drops entries from a burst of thousands.
//!
//! The lines are made by the script's own `summarize_events`, run here over events in the shape
//! the pinned omp writes them; `live_session.rs` runs it over that omp's own output.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{anyhow, ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{
    remove_scratch, runner_lib_setting, scratch, script_function, write_executable,
};

/// The longest a job-log line may be: far under the about 100 KB at which Cloud Logging stops
/// reading a line as JSON and stores it as text, its fields gone.
const LINE_LIMIT: usize = 20 * 1024;

/// The session the runner names in every line, as `CTX_SESSION` names it.
const SESSION: &str = "ctx-agent-test-1";

/// The data directory the runner names to the summary, as `CTX_DATA_DIR` names it.
const DATA_DIR: &str = "/data";

/// The job-log lines `summarize_events` writes for omp's stdout `events`, each checked to be JSON
/// and under [`LINE_LIMIT`].
pub(crate) fn summarized(events: &str) -> Result<Vec<Value>> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "{}\n{}\n{}\nsummarize_events",
            runner_lib_setting(),
            script_function("error_class_def")?,
            script_function("summarize_events")?
        ))
        .env("CTX_SESSION", SESSION)
        .env("CTX_DATA_DIR", DATA_DIR)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running run-cycle.sh's summarize_events")?;
    let mut stdin = child
        .stdin
        .take()
        .context("summarize_events has no standard input")?;
    let input = events.to_owned();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child.wait_with_output()?;
    writer
        .join()
        .map_err(|_| anyhow!("the thread writing the events panicked"))??;
    ensure!(
        output.status.success(),
        "summarize_events failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    parse_log(&String::from_utf8(output.stdout)?)
}

/// Each line of `log` as JSON, every one under [`LINE_LIMIT`].
fn parse_log(log: &str) -> Result<Vec<Value>> {
    log.lines()
        .map(|line| {
            ensure!(
                line.len() < LINE_LIMIT,
                "a job-log line is {} bytes: {}",
                line.len(),
                line.chars().take(300).collect::<String>()
            );
            serde_json::from_str(line)
                .with_context(|| format!("a job-log line is not JSON: {line}"))
        })
        .collect()
}

/// The value at JSON `pointer` in `value`, null when there is none.
pub(crate) fn field_at<'value>(value: &'value Value, pointer: &str) -> &'value Value {
    value.pointer(pointer).unwrap_or(&Value::Null)
}

/// The job-log lines of type `kind`, each without its `duration_ms`, which must be a whole number
/// of milliseconds, or null for a call whose start the stream did not show.
pub(crate) fn lines_of(log: &[Value], kind: &str) -> Result<Vec<Value>> {
    log.iter()
        .filter(|line| field_at(line, "/type") == kind)
        .map(|line| {
            let mut line = line.clone();
            if kind == "tool_call" {
                let duration = line
                    .as_object_mut()
                    .and_then(|fields| fields.remove("duration_ms"))
                    .with_context(|| format!("a tool call's line has no duration_ms: {line}"))?;
                ensure!(
                    duration.is_u64() || duration.is_null(),
                    "duration_ms is not a whole number of milliseconds: {duration}"
                );
            }
            Ok(line)
        })
        .collect()
}

/// Whether `line` is one the refusal alert counts: an entry whose `type` is `message_end` and
/// whose `message.stopDetails.type` is `refusal`.
pub(crate) fn is_refusal(line: &Value) -> bool {
    field_at(line, "/type") == "message_end"
        && field_at(line, "/message/stopDetails/type") == "refusal"
}

/// A tool call's line as the job log should hold it, without its duration: `fields` after the
/// line's type, severity and session.
pub(crate) fn tool_line(severity: &str, fields: &Value) -> Value {
    merged(
        json!({"type": "tool_call", "severity": severity, "session": SESSION}),
        fields,
    )
}

/// The object `base` with the fields of `fields` added after its own.
fn merged(mut base: Value, fields: &Value) -> Value {
    if let (Some(base), Some(fields)) = (base.as_object_mut(), fields.as_object()) {
        base.extend(fields.clone());
    }
    base
}

/// omp's stdout holding `events`, one per line.
fn stdout_of(events: &[Value]) -> String {
    let mut stdout = String::new();
    for event in events {
        stdout.push_str(&event.to_string());
        stdout.push('\n');
    }
    stdout
}

fn start(id: &str, tool: &str, args: &Value) -> Value {
    json!({"type": "tool_execution_start", "toolCallId": id, "toolName": tool, "args": args})
}

fn end(id: &str, tool: &str, text: &str, details: &Value, error: bool) -> Value {
    json!({
        "type": "tool_execution_end", "toolCallId": id, "toolName": tool,
        "result": {"content": [{"type": "text", "text": text}], "details": details},
        "isError": error
    })
}

fn message_end(message: &Value) -> Value {
    json!({"type": "message_end", "message": message})
}

/// A model refusal, as the pinned omp writes one, with the fields a provider may add: an error
/// status, prose in the error and the explanation, and a fallback credit token
/// (`anthropic-wire.ts` `StopDetails` at the pinned release).
fn refusal() -> Value {
    json!({
        "role": "assistant", "content": [], "stopReason": "error",
        "errorMessage": "The model refused this request: SECRET",
        "errorStatus": 400,
        "stopDetails": {
            "category": "reasoning_extraction", "explanation": "blocked: SECRET }",
            "type": "refusal", "fallback_credit_token": "SECRET-credit"
        }
    })
}

/// One tool call of a session and the line it must leave: its tool and arguments, the text and
/// details it ended with, whether omp reported it as an error, and the expected line's severity
/// and fields.
struct Case {
    tool: &'static str,
    args: Value,
    text: &'static str,
    details: Value,
    error: bool,
    severity: &'static str,
    line: Value,
}

fn case(
    tool: &'static str,
    args: Value,
    text: &'static str,
    details: Value,
    error: bool,
    severity: &'static str,
    line: Value,
) -> Case {
    Case {
        tool,
        args,
        text,
        details,
        error,
        severity,
        line,
    }
}

/// Shell calls: the ctx subcommands the session runs, and how each ended. Every text a record, a
/// source, a search or a message holds is marked `SECRET`. Only `ctx record show` and
/// `ctx cite verify` take record paths, so a search's query never reads as one, even in a record
/// path's shape, and an argument that is not one record path is withheld.
fn shell_cases() -> Vec<Case> {
    let bash = |fields: Value| merged(json!({"tool": "bash"}), &fields);
    vec![
        case(
            "bash",
            json!({"command": "ctx record show decisions/a.md"}),
            "---\ntype: decision\n---\nSECRET body\n",
            json!({}),
            false,
            "INFO",
            bash(json!({"command": "record show", "paths": ["decisions/a.md"], "result": "ok"})),
        ),
        case(
            "bash",
            json!({"command": "ctx search \"what SECRET said in SECRET.md\" --json"}),
            "SECRET hits\n\nCommand exited with code 1",
            json!({"exitCode": 1}),
            true,
            "WARNING",
            bash(json!({"command": "search", "result": "exit-1"})),
        ),
        case(
            "bash",
            json!({"command": "ctx record show \"decisions/SECRET a.md\""}),
            "no such record",
            json!({"exitCode": 1}),
            true,
            "WARNING",
            bash(json!({"command": "record show", "paths": ["(withheld)"], "result": "exit-1"})),
        ),
        case(
            "bash",
            json!({"command": "ctx record show what SECRET.md"}),
            "error: unexpected argument",
            json!({"exitCode": 2}),
            true,
            "WARNING",
            bash(json!({"command": "record show", "paths": ["(withheld)"], "result": "exit-2"})),
        ),
        case(
            "bash",
            json!({"command": "ctx cite verify --live decisions/a.md 'decisions/b.md'"}),
            "SECRET quote checked",
            json!({}),
            false,
            "INFO",
            bash(
                json!({"command": "cite verify", "paths": ["decisions/a.md", "decisions/b.md"], "result": "ok"}),
            ),
        ),
        case(
            "bash",
            json!({"command": "curl https://SECRET.example/?q=SECRET"}),
            "Tool \"bash\" requires approval but no interactive UI available.",
            json!({}),
            true,
            "WARNING",
            bash(json!({"result": "denied"})),
        ),
        case(
            "bash",
            json!({"command": "ctx resolve --thread slack:C0EXAMPLE01/1700000000.000001"}),
            "SECRET thread\n\n[Command timed out after 300 seconds]",
            json!({"timedOut": true}),
            true,
            "WARNING",
            bash(json!({"command": "resolve", "result": "timeout"})),
        ),
    ]
}

/// Shell calls that are more than one simple `ctx` command: a second command after an operator or
/// a newline, a heredoc, a comment, a word built of quoted pieces, a newline inside the command's
/// own words. Their record paths are withheld whole, and no word in them is read as one, so nothing
/// past the first command reaches the log.
fn compound_shell_cases() -> Vec<Case> {
    let withheld = |result: &str| json!({"tool": "bash", "command": "cite verify", "paths": ["(withheld)"], "result": result});
    let denied = "Tool \"bash\" requires approval but no interactive UI available.";
    vec![
        case(
            "bash",
            json!({"command": "ctx cite verify decisions/a.md && ctx search SECRET.md"}),
            denied,
            json!({}),
            true,
            "WARNING",
            withheld("denied"),
        ),
        case(
            "bash",
            json!({"command": "ctx cite verify <<EOF\nSECRET_BODY.md\nEOF"}),
            denied,
            json!({}),
            true,
            "WARNING",
            withheld("denied"),
        ),
        case(
            "bash",
            json!({"command": "ctx cite verify decisions/a.md # SECRET_QUOTE.md"}),
            denied,
            json!({}),
            true,
            "WARNING",
            withheld("denied"),
        ),
        case(
            "bash",
            json!({"command": "ctx cite verify decisions/a.md\nctx search SECRET.md"}),
            denied,
            json!({}),
            true,
            "WARNING",
            withheld("denied"),
        ),
        case(
            "bash",
            json!({"command": "ctx cite verify decisions/\"a.md\""}),
            "checked",
            json!({}),
            false,
            "INFO",
            withheld("ok"),
        ),
        case(
            "bash",
            json!({"command": "ctx\ncite verify SECRET.md"}),
            denied,
            json!({}),
            true,
            "WARNING",
            json!({"tool": "bash", "result": "denied"}),
        ),
        case(
            "bash",
            json!({"command": "ctx cite\nverify SECRET.md"}),
            denied,
            json!({}),
            true,
            "WARNING",
            json!({"tool": "bash", "command": "cite", "result": "denied"}),
        ),
    ]
}

/// Reads: a read's path is logged only under the data directory or a skill, and only in plain
/// characters.
fn read_cases() -> Vec<Case> {
    vec![
        case(
            "read",
            json!({"path": "/data/windows/w1/slack.jsonl:1-200"}),
            "SECRET window text",
            json!({}),
            false,
            "INFO",
            json!({"tool": "read", "path": "/data/windows/w1/slack.jsonl:1-200", "result": "ok"}),
        ),
        case(
            "read",
            json!({"path": "/srv/SECRET-sentence-as-a-path"}),
            "no such file",
            json!({}),
            true,
            "WARNING",
            json!({"tool": "read", "path": "(withheld)", "result": "error"}),
        ),
        case(
            "grep",
            json!({"pattern": "SECRET", "path": "a SECRET path"}),
            "SECRET",
            json!({}),
            false,
            "INFO",
            json!({"tool": "grep", "path": "(withheld)", "result": "ok"}),
        ),
    ]
}

/// Writes: records put and removed through the record tools, and how the server answered. A
/// refused write's text is the CLI's own report of it (tests/server.rs pins its form), whose
/// findings can quote the record and its source: a finding's detail can even hold a line in a
/// finding's form, whose word is not one of the server's kinds and reads `other`.
fn write_cases() -> Vec<Case> {
    let put = |paths: &[&str]| {
        let records: Vec<Value> = paths
            .iter()
            .map(|path| json!({"path": path, "content": "SECRET record"}))
            .collect();
        json!({ "records": records })
    };
    let record_put = |fields: Value| {
        merged(
            json!({"tool": "ctx_record_put", "command": "record put"}),
            &fields,
        )
    };
    vec![
        case("ctx_record_put", put(&["decisions/left.md", "decisions/right.md"]),
            "refused 2 records; none was written\n  decisions/left.md: gap — the link decisions/gone has no file\n  decisions/left.md: gap — the link decisions/x has no file\n  decisions/right.md: quote — slack:C0/1.1 — not in the source: \"SECRET\"",
            json!({}), true,
            "WARNING", record_put(json!({"paths": ["decisions/left.md", "decisions/right.md"], "result": "refused", "refusals": ["gap", "gap", "quote"]}))),
        case("ctx_record_put", put(&["--help"]),
            "refused --help\n  not-a-record — no file can have this path: SECRET", json!({}), true,
            "WARNING", record_put(json!({"paths": ["(withheld)"], "result": "refused", "refusals": ["not-a-record"]}))),
        case("ctx_record_put", put(&["decisions/ok.md"]),
            "0123abc decisions/ok.md", json!({"exitCode": 0}), false,
            "INFO", record_put(json!({"paths": ["decisions/ok.md"], "result": "ok"}))),
        case("ctx_record_put", put(&["decisions/c.md"]),
            "the server answered 409 Conflict: SECRET", json!({}), true,
            "WARNING", record_put(json!({"paths": ["decisions/c.md"], "result": "error", "status": 409}))),
        case("ctx_record_put", put(&["decisions/sk-ant-api03-SECRETSECRETSECRET.md"]),
            "refused decisions/[redacted].md\n  credential — the path holds what has the shape of an Anthropic API key",
            json!({}), true,
            "WARNING", record_put(json!({"paths": ["(withheld)"], "result": "refused", "refusals": ["credential"]}))),
        case("ctx_record_put", put(&["decisions/a b.md", "decisions/d.md"]),
            "refused 2 records; none was written\n  decisions/a b.md: gap — the link decisions/gone has no file\n  decisions/d.md: quote — slack:C0/1.1 — not in the source: \"first line\n  leaked — SECRET in a finding's form\"",
            json!({}), true,
            "WARNING", record_put(json!({"paths": ["(withheld)", "decisions/d.md"], "result": "refused", "refusals": ["gap", "quote", "other"]}))),
        case("ctx_record_put", put(&["decisions/release — notes.md"]),
            "refused 1 records; none was written\n  decisions/release — notes.md: gap — the link decisions/gone has no file",
            json!({}), true,
            "WARNING", record_put(json!({"paths": ["(withheld)"], "result": "refused", "refusals": ["gap"]}))),
        case("ctx_record_rm", json!({"path": "decisions/old.md"}),
            "ok", json!({"exitCode": 0}), false,
            "INFO", json!({"tool": "ctx_record_rm", "command": "record rm", "paths": ["decisions/old.md"], "result": "ok"})),
        // A removal with the page put that unlinks it names both paths, and never the page's text.
        case("ctx_record_rm",
            json!({"path": "decisions/old.md", "expect_sha256": "0".repeat(64),
                "records": [{"path": "projects/p.md", "content": "SECRET page", "expect_sha256": "1".repeat(64)}]}),
            "ok", json!({"exitCode": 0}), false,
            "INFO", json!({"tool": "ctx_record_rm", "command": "record rm", "paths": ["decisions/old.md", "projects/p.md"], "result": "ok"})),
        case("ctx_record_rm",
            json!({"path": "decisions/old.md", "expect_sha256": "0".repeat(64),
                "deletes": [{"path": "decisions/other.md", "expect_sha256": "2".repeat(64)}],
                "records": [{"path": "projects/p.md", "content": "SECRET page", "expect_sha256": "1".repeat(64)}]}),
            "ok", json!({"exitCode": 0}), false,
            "INFO", json!({"tool": "ctx_record_rm", "command": "record rm", "paths": ["decisions/old.md", "decisions/other.md", "projects/p.md"], "result": "ok"})),
    ]
}

/// Every tool call the session makes is one line when it ends, naming its tool, the ctx
/// subcommand and the record paths it names, and how it ended: ok, refused with the kinds of the
/// findings that refused it (each kind as often as the server's answer gives it, as the server's
/// own log counts them), a failed command's exit code, a timeout, a call the approval rules
/// denied, a write the server failed with its status, and a call still open when the stream ends.
/// Every model turn is one line with its stop reason and token use. Nothing a record, a quote, a
/// search or a window holds reaches the log. A record path in no record path's shape, a path that
/// holds a credential, and a read's path outside the data directory or in more than plain
/// characters are withheld. Lines that are not JSON, and events the log does not report, are
/// passed over.
#[test]
fn the_job_log_has_one_line_per_tool_call_and_per_turn_and_no_record_text() -> Result<()> {
    let cases: Vec<Case> = shell_cases()
        .into_iter()
        .chain(compound_shell_cases())
        .chain(read_cases())
        .chain(write_cases())
        .collect();
    let mut events = vec![
        json!({"type": "session", "version": 3, "id": "test-session"}),
        json!({"type": "agent_start"}),
        message_end(
            &json!({"role": "user", "content": [{"type": "text", "text": "SECRET prompt"}]}),
        ),
    ];
    for (index, case) in cases.iter().enumerate() {
        let id = format!("t{index}");
        events.push(start(&id, case.tool, &case.args));
        events.push(end(&id, case.tool, case.text, &case.details, case.error));
    }
    let advance = json!({"command": "ctx marker advance 2026-10-31T10"});
    events.push(message_end(&json!({
        "role": "assistant", "stopReason": "toolUse",
        "content": [
            {"type": "thinking", "thinking": "SECRET reasoning"},
            {"type": "text", "text": "SECRET answer"},
            {"type": "toolCall", "id": "open", "name": "bash", "arguments": advance},
        ],
        "usage": {"input": 10, "output": 20, "cacheRead": 5, "cacheWrite": 0, "totalTokens": 35, "cost": {"total": 0.3}}
    })));
    events.push(start("open", "bash", &advance));
    let mut stdout = stdout_of(&events);
    stdout.push_str("not an event at all: SECRET\n");

    let log = summarized(&stdout)?;
    let text = serde_json::to_string(&log)?;
    ensure!(
        !text.contains("SECRET") && !text.contains("leaked"),
        "the job log holds text from a record, a source or a message: {text}"
    );
    let mut expected: Vec<Value> = cases
        .iter()
        .map(|case| tool_line(case.severity, &case.line))
        .collect();
    expected.push(tool_line(
        "WARNING",
        &json!({"tool": "bash", "command": "marker advance", "result": "unfinished"}),
    ));
    let calls = lines_of(&log, "tool_call")?;
    ensure!(
        calls == expected,
        "the job log's tool calls are not one line each, as expected:\n{}\nexpected:\n{}",
        serde_json::to_string_pretty(&calls)?,
        serde_json::to_string_pretty(&expected)?
    );
    let turns = lines_of(&log, "message_end")?;
    let turn = json!({
        "type": "message_end", "severity": "INFO", "session": SESSION,
        "message": {"role": "assistant", "stopReason": "toolUse"},
        "tool_calls": 1,
        "usage": {"input": 10, "output": 20, "cacheRead": 5, "cacheWrite": 0},
        "cost": 0.3
    });
    ensure!(
        turns == vec![turn],
        "the model's turn is not one line with its stop reason and token use: {turns:?}"
    );
    ensure!(
        log.len() == calls.len() + turns.len(),
        "the job log holds lines of other kinds: {text}"
    );
    Ok(())
}

/// A ctx tool whose request the client gave up on says `operation timed out`, reqwest's words,
/// and its line reads `timeout`, whether the tool is a read that returned ctx's error envelope
/// with its exit code or a record tool that failed with ctx's text. The delete's text is what a
/// `ctx --json record rm` printed against a server that never answered, with the client's
/// timeout set to 1 s. A `record show` that exited 2 for a record that is not there still reads
/// `exit-2`: the two were one result before.
#[test]
fn a_ctx_tool_whose_request_timed_out_is_logged_timeout() -> Result<()> {
    let timed_out = "{\"version\":1,\"command\":\"record show\",\"error\":{\"message\":\"asking \
                     http://127.0.0.1:9/v1/command: error sending request for url \
                     (http://127.0.0.1:9/v1/command): operation timed out\"}}";
    let put_timed_out = "Error: {\"version\":1,\"command\":\"record put\",\"error\":{\"message\":\
                         \"asking http://127.0.0.1:9/v1/records/put: error sending request for \
                         url (http://127.0.0.1:9/v1/records/put): operation timed out\"}}";
    let delete_timed_out =
        "Error: {\"version\":1,\"command\":\"record rm\",\"error\":{\"message\":\
                            \"asking http://127.0.0.1:39711/v1/records/delete: the server did not \
                            answer within 1 s, so this write may still be applied: read with \
                            `ctx record show decisions/x.md` before sending it again (error \
                            sending request for url (http://127.0.0.1:39711/v1/records/delete): \
                            operation timed out)\"}}";
    let missing = "{\"version\":1,\"command\":\"record show\",\"error\":{\"message\":\"no record \
                   at decisions/x.md\"}}";
    let show = json!({"path": "decisions/x.md"});
    let put = json!({"records": [{"path": "decisions/x.md", "content": "SECRET record"}]});
    let delete = json!({"path": "decisions/x.md"});
    let events = [
        start("show", "ctx_record_show", &show),
        end(
            "show",
            "ctx_record_show",
            timed_out,
            &json!({"exitCode": 2}),
            true,
        ),
        start("put", "ctx_record_put", &put),
        end("put", "ctx_record_put", put_timed_out, &json!({}), true),
        start("delete", "ctx_record_rm", &delete),
        end(
            "delete",
            "ctx_record_rm",
            delete_timed_out,
            &json!({}),
            true,
        ),
        start("missing", "ctx_record_show", &show),
        end(
            "missing",
            "ctx_record_show",
            missing,
            &json!({"exitCode": 2}),
            true,
        ),
    ];
    let calls = lines_of(&summarized(&stdout_of(&events))?, "tool_call")?;
    let paths = json!(["decisions/x.md"]);
    let expected = vec![
        tool_line(
            "WARNING",
            &json!({"tool": "ctx_record_show", "command": "record show", "paths": paths, "result": "timeout"}),
        ),
        tool_line(
            "WARNING",
            &json!({"tool": "ctx_record_put", "command": "record put", "paths": paths, "result": "timeout"}),
        ),
        tool_line(
            "WARNING",
            &json!({"tool": "ctx_record_rm", "command": "record rm", "paths": paths, "result": "timeout"}),
        ),
        tool_line(
            "WARNING",
            &json!({"tool": "ctx_record_show", "command": "record show", "paths": paths, "result": "exit-2"}),
        ),
    ];
    ensure!(
        calls == expected,
        "the timed-out calls are not logged timeout:\n{}\nexpected:\n{}",
        serde_json::to_string_pretty(&calls)?,
        serde_json::to_string_pretty(&expected)?
    );
    Ok(())
}

/// Only ctx's own error, the envelope's `error.message`, can say a request timed out: a resolve
/// that exited 1 and quotes a source whose text says "operation timed out" is logged `exit-1`,
/// not `timeout`, since that text is the source's, not ctx's.
#[test]
fn a_quoted_operation_timed_out_is_not_a_timeout() -> Result<()> {
    let quoted = json!({"version": 1, "command": "resolve", "data": {"records": [{
        "pointer": "echo:C0EXAMPLE01/record",
        "text": "the deploy failed: operation timed out after 30 s",
    }], "unresolved": ["echo:C0EXAMPLE01/missing"]}})
    .to_string();
    let resolve = json!({"pointers": ["echo:C0EXAMPLE01/record"]});
    let events = [
        start("resolve", "ctx_resolve", &resolve),
        end(
            "resolve",
            "ctx_resolve",
            &quoted,
            &json!({"exitCode": 1}),
            true,
        ),
    ];
    let calls = lines_of(&summarized(&stdout_of(&events))?, "tool_call")?;
    let expected = vec![tool_line(
        "WARNING",
        &json!({"tool": "ctx_resolve", "command": "resolve",
            "pointers": ["echo:C0EXAMPLE01/record"], "result": "exit-1"}),
    )];
    ensure!(
        calls == expected,
        "a quoted timeout is logged as one:\n{}\nexpected:\n{}",
        serde_json::to_string_pretty(&calls)?,
        serde_json::to_string_pretty(&expected)?
    );
    Ok(())
}

/// One record tool call that failed: its arguments, the text omp gives back, and the severity
/// and fields of the line the job log should hold for it.
type FailedWrite = (Value, String, &'static str, Value);

/// The record tool runs `ctx --json record put`, so a write the server did not make comes back to
/// the session as the CLI's JSON envelope (src/remote.rs, `report_write` and `report_unwritten`;
/// tests/remote.rs pins the stale one): a write the record guard found stale as
/// `{"error": {"message": "stale_record: …"}}`, and one the server's checks refused as
/// `{"data": {"findings": […]}}`. The text report's forms, which a call without `--json` gets,
/// stand beside them, and an envelope's other errors.
#[expect(
    clippy::too_many_lines,
    reason = "one table lists every form of failed write the job log reads"
)]
fn failed_writes() -> Vec<FailedWrite> {
    let put = |paths: &[&str]| {
        let records: Vec<Value> = paths
            .iter()
            .map(
                |path| json!({"path": path, "content": "SECRET record", "expect_sha256": "absent"}),
            )
            .collect();
        json!({ "records": records })
    };
    let record_put = |fields: Value| {
        merged(
            json!({"tool": "ctx_record_put", "command": "record put"}),
            &fields,
        )
    };
    let error = |message: &str| {
        json!({"version": 1, "command": "record put", "error": {"message": message}}).to_string()
    };
    let stale_one = error(
        "stale_record: decisions/ok.md changed since the writer read it; read it again with ctx \
         record show and write it again",
    );
    let stale_two = error(
        "stale_record: decisions/left.md, decisions/right.md changed since the writer read them; \
         read them again with ctx record show and write them again",
    );
    let refused_one = json!({"version": 1, "command": "record put", "data": {
        "path": "decisions/q.md",
        "findings": [
            {"kind": "quote", "detail": "slack:C0/1.1 — not in the source: \"SECRET\""},
            {"kind": "made-up", "detail": "stale_record: SECRET"}
        ]
    }})
    .to_string();
    let refused_two = json!({"version": 1, "command": "record put", "data": {
        "paths": ["decisions/left.md", "decisions/right.md"],
        "findings": [
            {"path": "decisions/left.md", "kind": "gap", "detail": "the link decisions/gone has no file"},
            {"path": "decisions/right.md", "kind": "schema", "detail": "SECRET"}
        ]
    }})
    .to_string();
    let refused_orphan = json!({"data": {"findings": [{
        "kind": "orphan",
        "path": "decisions/q.md",
        "detail": "no page links to decisions/q.md once this write is in"
    }]}})
    .to_string();
    let refused_empty = json!({"data": {"findings": [{
        "kind": "empty-body",
        "path": "decisions/q.md",
        "detail": "the body is only \"PLACEHOLDER\": a put replaces the whole record"
    }]}})
    .to_string();
    let stale = |paths: &[&str]| record_put(json!({"paths": paths, "result": "stale"}));
    vec![
        (put(&["decisions/ok.md"]), stale_one.clone(), "INFO", stale(&["decisions/ok.md"])),
        (
            put(&["decisions/left.md", "decisions/right.md"]),
            stale_two,
            "INFO",
            stale(&["decisions/left.md", "decisions/right.md"]),
        ),
        (
            put(&["decisions/ok.md"]),
            format!("Error: {stale_one}"),
            "INFO",
            stale(&["decisions/ok.md"]),
        ),
        (
            put(&["decisions/ok.md"]),
            "stale_record: decisions/ok.md changed since the writer read it; read it again with \
             ctx record show and write it again"
                .to_owned(),
            "INFO",
            stale(&["decisions/ok.md"]),
        ),
        (
            put(&["decisions/q.md"]),
            refused_one,
            "WARNING",
            record_put(
                json!({"paths": ["decisions/q.md"], "result": "refused", "refusals": ["quote", "other"]}),
            ),
        ),
        (
            put(&["decisions/left.md", "decisions/right.md"]),
            format!("Error: {refused_two}"),
            "WARNING",
            record_put(json!({
                "paths": ["decisions/left.md", "decisions/right.md"],
                "result": "refused", "refusals": ["gap", "schema"]
            })),
        ),
        (
            put(&["decisions/q.md"]),
            "refused decisions/q.md\n  quote — not in the source: \"SECRET\nstale_record: decisions/q.md changed\"".to_owned(),
            "WARNING",
            record_put(json!({"paths": ["decisions/q.md"], "result": "refused", "refusals": ["quote"]})),
        ),
        (
            put(&["decisions/q.md"]),
            refused_orphan,
            "WARNING",
            record_put(json!({"paths": ["decisions/q.md"], "result": "refused", "refusals": ["orphan"]})),
        ),
        (
            put(&["decisions/q.md"]),
            "refused decisions/q.md\n  orphan — no page links to decisions/q.md once this write is in"
                .to_owned(),
            "WARNING",
            record_put(json!({"paths": ["decisions/q.md"], "result": "refused", "refusals": ["orphan"]})),
        ),
        (
            put(&["decisions/q.md"]),
            refused_empty,
            "WARNING",
            record_put(json!({"paths": ["decisions/q.md"], "result": "refused", "refusals": ["empty-body"]})),
        ),
        (
            put(&["decisions/q.md"]),
            "refused decisions/q.md\n  empty-body — the body is only \"PLACEHOLDER\": a put replaces the whole record"
                .to_owned(),
            "WARNING",
            record_put(json!({"paths": ["decisions/q.md"], "result": "refused", "refusals": ["empty-body"]})),
        ),
        (
            put(&["decisions/ok.md"]),
            error("server too old for expect_sha256: SECRET"),
            "WARNING",
            record_put(json!({"paths": ["decisions/ok.md"], "result": "error"})),
        ),
    ]
}

/// A stale write changed nothing and is no failure: the session reads the record again and
/// writes it again, so its line is its own result, `stale`, at `INFO`, whatever omp puts before
/// the text. A refused write keeps `refused` and the kinds of its findings, in the envelope as in
/// the text report. Only the answer's own error decides: a finding that quotes `stale_record:`
/// is a finding, and another error is `error`. Neither the error's prose nor a finding's detail
/// reaches the log.
#[test]
fn a_write_the_guard_found_stale_is_its_own_result_and_no_failure() -> Result<()> {
    let cases = failed_writes();
    let mut events = Vec::new();
    for (index, (args, text, _, _)) in cases.iter().enumerate() {
        let id = format!("s{index}");
        events.push(start(&id, "ctx_record_put", args));
        events.push(end(&id, "ctx_record_put", text, &json!({}), true));
    }
    let log = summarized(&stdout_of(&events))?;
    let text = serde_json::to_string(&log)?;
    ensure!(
        !text.contains("SECRET") && !text.contains("changed since"),
        "the job log holds a record's, a finding's or an error's text: {text}"
    );
    let expected: Vec<Value> = cases
        .iter()
        .map(|(_, _, severity, line)| tool_line(severity, line))
        .collect();
    let calls = lines_of(&log, "tool_call")?;
    ensure!(
        calls == expected,
        "the guarded writes' lines are not as expected:\n{}\nexpected:\n{}",
        serde_json::to_string_pretty(&calls)?,
        serde_json::to_string_pretty(&expected)?
    );
    Ok(())
}

/// The refusal alert counts job-log entries whose `type` is `message_end` and whose
/// `message.stopDetails.type` is `refusal`, the shape of omp's own event. A refusal is exactly one
/// such line, written when the model's message ends, however many other events repeat that
/// message (`message_start`, `turn_end`, `agent_end`), and a window that quotes a refusal in a
/// tool's output adds none. The line keeps the refusal's type and category and the error's
/// status, and none of the provider's prose or tokens.
#[test]
fn a_model_refusal_is_one_line_in_the_shape_the_refusal_alert_counts() -> Result<()> {
    let quoted =
        r#"{"type":"message_end","message":{"role":"assistant","stopDetails":{"type":"refusal"}}}"#;
    let events = [
        json!({"type": "session", "version": 3, "id": "test-session"}),
        start("t1", "bash", &json!({"command": "ctx pending --json"})),
        end("t1", "bash", quoted, &json!({}), false),
        message_end(&json!({
            "role": "toolResult", "toolCallId": "t1", "toolName": "bash",
            "content": [{"type": "text", "text": quoted}]
        })),
        json!({"type": "message_start", "message": refusal()}),
        message_end(&refusal()),
        json!({"type": "turn_end", "message": refusal(), "toolResults": []}),
        json!({"type": "agent_end", "messages": [refusal()]}),
    ];
    let log = summarized(&stdout_of(&events))?;
    let text = serde_json::to_string(&log)?;
    ensure!(
        !text.contains("SECRET"),
        "the job log holds the refusal's prose or token: {text}"
    );
    let refusals: Vec<&Value> = log.iter().filter(|line| is_refusal(line)).collect();
    let expected = json!({
        "type": "message_end", "severity": "WARNING", "session": SESSION,
        "message": {
            "role": "assistant", "stopReason": "error", "errorStatus": 400,
            "stopDetails": {"category": "reasoning_extraction", "type": "refusal"}
        },
        "tool_calls": 0
    });
    ensure!(
        refusals == vec![&expected],
        "a refusal is not one line the refusal alert counts: {log:?}"
    );
    Ok(())
}

/// A model turn that ended in an error other than a refusal, with `status` as omp's
/// `errorStatus` when there is one and `text` as its error's prose.
fn model_error(status: Option<u16>, text: &str) -> Value {
    let mut turn = json!({
        "role": "assistant", "content": [], "stopReason": "error", "errorId": 0,
        "errorMessage": text
    });
    if let (Some(status), Some(fields)) = (status, turn.as_object_mut()) {
        fields.insert("errorStatus".to_owned(), json!(status));
    }
    turn
}

/// A model error's line says why the model stopped in one word of a fixed list, `errorClass`: the
/// HTTP status omp recorded decides first, then the words of the error's prose, and anything else
/// is `other`. The prose itself never reaches the line, so a provider's or gateway's message, which
/// can quote the request, cannot write its own text, a forged class or a forged line into the log.
/// A refusal's line has no class: it says why with its stop details.
#[test]
fn a_model_errors_line_names_its_class_and_none_of_its_prose() -> Result<()> {
    let samples: [(Option<u16>, &str, &str); 14] = [
        (Some(529), "529 SECRET", "overloaded"),
        (
            None,
            "Anthropic stream error (overloaded_error): Overloaded SECRET",
            "overloaded",
        ),
        (Some(429), "429 SECRET", "rate_limited"),
        (None, "rate_limit_error: SECRET slow down", "rate_limited"),
        (Some(504), "504 SECRET", "timeout"),
        (None, "Request timed out SECRET", "timeout"),
        (
            None,
            "ECONNRESET: The socket connection was closed unexpectedly. SECRET",
            "connection",
        ),
        (
            None,
            "Anthropic stream envelope error: stream ended before message_stop SECRET",
            "connection",
        ),
        (Some(503), "503 SECRET", "server_error"),
        (
            None,
            "Anthropic stream error (api_error): Internal server error SECRET",
            "server_error",
        ),
        (Some(400), "400 SECRET overloaded", "other"),
        (
            None,
            "Anthropic stream error (weird_error): SECRET",
            "other",
        ),
        (None, "", "other"),
        (
            None,
            "SECRET\"},\"errorClass\":\"forged\"}\n{\"type\":\"message_end\",\"severity\":\"INFO\"",
            "other",
        ),
    ];
    let mut events = vec![json!({"type": "session", "version": 3, "id": "test-session"})];
    events.extend(
        samples
            .iter()
            .map(|(status, text, _)| message_end(&model_error(*status, text))),
    );
    events.push(message_end(&refusal()));
    let log = summarized(&stdout_of(&events))?;
    let text = serde_json::to_string(&log)?;
    ensure!(
        !text.contains("SECRET") && !text.contains("forged"),
        "the job log holds a model error's prose: {text}"
    );
    let turns = lines_of(&log, "message_end")?;
    ensure!(
        turns.len() == samples.len() + 1,
        "a crafted error message changed how many lines the log holds: {text}"
    );
    for ((status, sample, class), turn) in samples.iter().zip(&turns) {
        let mut message = json!({"role": "assistant", "stopReason": "error", "errorId": 0});
        if let (Some(status), Some(fields)) = (status, message.as_object_mut()) {
            fields.insert("errorStatus".to_owned(), json!(status));
        }
        if let Some(fields) = message.as_object_mut() {
            fields.insert("errorClass".to_owned(), json!(class));
        }
        let expected = json!({
            "type": "message_end", "severity": "WARNING", "session": SESSION,
            "message": message, "tool_calls": 0
        });
        ensure!(
            *turn == expected,
            "the line of a model error ({status:?}, {sample:?}) is not\n{expected}\nbut\n{turn}"
        );
    }
    ensure!(
        turns
            .last()
            .is_some_and(|turn| is_refusal(turn) && field_at(turn, "/message/errorClass").is_null()),
        "a refusal's line holds an error class: {text}"
    );
    Ok(())
}

/// No line nears Cloud Logging's limit, however large the events: a batch of a thousand records
/// with long paths, refused with hundreds of findings, lists the first 50 paths and kinds and
/// counts the rest; an error's prose, a refusal's explanation and every other stop-details field
/// but its type and category are dropped, a megabyte-long key among them, and a category longer
/// than a name is withheld; a megabyte of tool output and a session's whole conversation in
/// `agent_end` reach no line.
#[test]
fn every_job_log_line_stays_far_under_the_log_entry_limit() -> Result<()> {
    let long_path = |n: usize| format!("decisions/{}-{n:04}.md", "a".repeat(230));
    let records: Vec<Value> = (0..1000)
        .map(|n| json!({"path": long_path(n), "content": "x".repeat(2000)}))
        .collect();
    let mut findings = String::new();
    for n in 0..600 {
        findings.push_str("\n  ");
        findings.push_str(&long_path(n));
        findings.push_str(": schema — /title is not a string ");
        findings.push_str(&"y".repeat(500));
    }
    let huge = "z".repeat(1 << 20);
    let mut stop_details = json!({"category": huge, "explanation": huge, "type": "refusal"});
    if let Some(fields) = stop_details.as_object_mut() {
        fields.insert(huge.clone(), json!(huge));
    }
    let events = [
        start("t1", "ctx_record_put", &json!({"records": records})),
        end(
            "t1",
            "ctx_record_put",
            &format!("refused 1000 records; none was written{findings}"),
            &json!({}),
            true,
        ),
        start("t2", "bash", &json!({"command": "ctx open --json"})),
        end("t2", "bash", &huge, &json!({}), false),
        message_end(&json!({
            "role": "assistant", "content": [], "stopReason": "error",
            "errorMessage": huge,
            "stopDetails": stop_details
        })),
        json!({"type": "agent_end", "messages": [{"role": "user", "content": [{"type": "text", "text": huge}]}]}),
    ];
    let log = summarized(&stdout_of(&events))?;
    let calls = lines_of(&log, "tool_call")?;
    let batch = calls
        .first()
        .context("the batch has no line in the job log")?;
    ensure!(
        field_at(batch, "/paths").as_array().map(Vec::len) == Some(50)
            && field_at(batch, "/paths_omitted") == 950
            && field_at(batch, "/refusals").as_array().map(Vec::len) == Some(50)
            && field_at(batch, "/refusals_omitted") == 550,
        "the batch's line does not list 50 paths and kinds and count the rest: {batch}"
    );
    let turns = lines_of(&log, "message_end")?;
    ensure!(
        log.len() == 3
            && turns
                .first()
                .map(|turn| field_at(turn, "/message/stopDetails"))
                == Some(&json!({"category": "(withheld)", "type": "refusal"})),
        "the job log does not hold one line for each call and the turn, its stop details cut to \
         their type and a category of a name's shape: {log:?}"
    );
    Ok(())
}

/// jq reads a raw line in pieces of 4095 bytes and turns a character split across two pieces into
/// replacement characters (jq 1.7.1 and 1.8.1 alike). A refused write whose finding's dash falls
/// on such a split still counts that finding's kind: each of these refusals puts the dash a byte
/// further along its line, across the split.
#[test]
fn a_refusal_kind_survives_a_dash_jq_splits_while_reading() -> Result<()> {
    let events: Vec<Value> = (3930..4060)
        .map(|pad| {
            end(
                &format!("t{pad}"),
                "ctx_record_put",
                &format!(
                    "refused decisions/a.md{}\n  gap — the link decisions/gone has no file",
                    "x".repeat(pad)
                ),
                &json!({}),
                true,
            )
        })
        .collect();
    let log = summarized(&stdout_of(&events))?;
    let lost: Vec<&Value> = log
        .iter()
        .filter(|line| field_at(line, "/refusals") != &json!(["gap"]))
        .collect();
    ensure!(
        log.len() == events.len() && lost.is_empty(),
        "a refusal lost its kind where jq split its dash: {lost:?}"
    );
    Ok(())
}

/// The runner's job log follows the session: a tool call's line is written while the session
/// still runs, not when it ends, and only the summary reaches the log, a model refusal's line
/// among it. The capture beside the transcript directory, which sealing moves into it, holds every
/// event omp wrote, byte for byte, a 300 KB one among them. The runner answers with the session's
/// own exit status. The stand-in omp holds the session open until the job log shows its first
/// call, and fails if it never does.
#[test]
fn the_runner_logs_each_tool_call_while_the_session_runs() -> Result<()> {
    let root = scratch("job-log-stream")?;
    let streamed = run_session_with_stand_ins(&root);
    remove_scratch(&root)?;
    let streamed = streamed?;
    ensure!(
        streamed.status == Some(5),
        "the runner did not answer with the session's own status (it answered {:?}): {}",
        streamed.status,
        streamed.stderr
    );
    let log = parse_log(&streamed.log)?;
    let calls = lines_of(&log, "tool_call")?;
    let rules = tool_line(
        "INFO",
        &json!({"tool": "bash", "command": "rules", "result": "ok"}),
    );
    ensure!(
        calls == vec![rules],
        "the job log does not hold the session's one tool call: {log:?}"
    );
    ensure!(
        log.iter().filter(|line| is_refusal(line)).count() == 1 && log.len() == 2,
        "the job log does not hold just the call and the model's refusal: {log:?}"
    );
    ensure!(
        streamed.capture == streamed.written,
        "the capture does not hold every event omp wrote, byte for byte"
    );
    Ok(())
}

/// What the script's own `run_session` did with stand-ins for `setpriv` and omp.
struct Streamed {
    /// The runner's exit status: `run_session`'s.
    status: Option<i32>,
    stderr: String,
    /// What it wrote to its standard output, the job log.
    log: String,
    /// The capture it left beside the transcript directory.
    capture: String,
    /// What the stand-in omp wrote to its standard output.
    written: String,
}

fn run_session_with_stand_ins(root: &Path) -> Result<Streamed> {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(root.join("data/agent-sessions"))?;
    let before = stdout_of(&[
        json!({"type": "session", "version": 3, "id": "test-session"}),
        start("t1", "bash", &json!({"command": "ctx rules"})),
        end("t1", "bash", "Tree rules", &json!({}), false),
        message_end(&json!({
            "role": "toolResult", "toolCallId": "t1", "toolName": "bash",
            "content": [{"type": "text", "text": "w".repeat(300 * 1024)}]
        })),
    ]);
    let after = stdout_of(&[
        message_end(&refusal()),
        json!({"type": "agent_end", "messages": [refusal()]}),
    ]);
    std::fs::write(root.join("before.jsonl"), &before)?;
    std::fs::write(root.join("after.jsonl"), &after)?;
    let log = root.join("job.log");
    write_executable(
        &bin.join("setpriv"),
        "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n",
    )?;
    write_executable(
        &bin.join("omp"),
        &format!(
            "#!/bin/sh\ncat '{before}'\ni=0\nuntil grep -q '\"tool\":\"bash\"' '{log}' 2>/dev/null; do\n\ti=$((i + 1))\n\tif [ \"$i\" -gt 600 ]; then echo 'the job log showed no tool call while the session ran' >&2; exit 3; fi\n\tsleep 0.1\ndone\ncat '{after}'\nexit 5\n",
            before = root.join("before.jsonl").display(),
            after = root.join("after.jsonl").display(),
            log = log.display(),
        ),
    )?;
    let dependencies = [
        "start_session",
        "wait_session_process",
        "wait_sessions",
        "seal_session",
        "terminate_sessions",
        "seal_opened_sessions",
    ]
    .iter()
    .map(|name| script_function(name))
    .collect::<Result<Vec<_>>>()?
    .join("\n");
    let script = format!(
        "set -eu\n{lib}\n{classes}\n{summarize}\n{dependencies}\n{run}\nchown() {{ :; }}\nAGENT_USER=ctx-agent\nagent_group=0\nrunner_root=/opt/ctx-memory\nCTX_MODEL=anthropic/example-model\nSESSION_MINUTES=50\nprompt='Run the probe.'\nsession_dir=\"$1/data/agent-sessions/{SESSION}\"\nstatus=0\nrun_session \"$session_dir\" \"$SESSION_MINUTES\" \"$prompt\" >\"$1/job.log\" || status=$?\nexit \"$status\"\n",
        lib = runner_lib_setting(),
        classes = script_function("error_class_def")?,
        summarize = script_function("summarize_events")?,
        run = script_function("run_session")?,
    );
    let path = std::env::var("PATH").unwrap_or_default();
    let output = Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg("run-session")
        .arg(root)
        .env("PATH", format!("{}:{path}", bin.display()))
        .env("CTX_SESSION", SESSION)
        .stdin(Stdio::null())
        .output()
        .context("running run-cycle.sh's run_session")?;
    Ok(Streamed {
        status: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        log: std::fs::read_to_string(&log).unwrap_or_default(),
        capture: std::fs::read_to_string(
            root.join(format!("data/agent-sessions/{SESSION}.events.json")),
        )
        .or_else(|_| {
            std::fs::read_to_string(
                root.join(format!("data/agent-sessions/{SESSION}/events.jsonl")),
            )
        })
        .unwrap_or_default(),
        written: before + &after,
    })
}

/// The second a stand-in `date +%s` answers in [`a_session_is_told_when_its_time_limit_ends`].
const STARTED: u64 = 1_797_480_000;

/// The runner tells each session when its time limit ends and how many minutes it needs after its
/// last read: `start_session` exports `CTX_SESSION_ENDS_AT`, the second (since the epoch) at which
/// `--max-time` stops the session, its start, as `date +%s` reads it, plus its limit, and
/// `CTX_SESSION_STOP_AT_MINUTES`, its fourth argument, or half the session's limit when that is
/// fewer, so the read tool can say both in each part. A stand-in `date` answers [`STARTED`] to
/// `+%s`, so the end time is exact: a 50-minute session given 25 is told [`STARTED`] plus 50
/// minutes and 25; a review cut to 12 minutes and given 7.5 is told [`STARTED`] plus 12 minutes and
/// 6, half its limit. Its control: no value, or any other, fails the check.
#[test]
fn a_session_is_told_when_its_time_limit_ends() -> Result<()> {
    for (minutes, stop, told) in [(50, "25", "25"), (12, "7.5", "6")] {
        let expected = format!("{} {told}", STARTED + minutes * 60);
        let said = told_for(minutes, stop)?;
        ensure!(
            said.trim() == expected,
            "a {minutes}-minute session given {stop} was not told its end and {told} \
             ({expected}): {said:?}"
        );
    }
    Ok(())
}

/// What a session started with `run_session` with time limit `minutes` and stop threshold `stop`
/// finds in its environment, as a stand-in omp writes it: `CTX_SESSION_ENDS_AT` and
/// `CTX_SESSION_STOP_AT_MINUTES`, separated by a space. `date +%s` answers [`STARTED`].
fn told_for(minutes: u64, stop: &str) -> Result<String> {
    let root = scratch("job-log-ends-at")?;
    let told = (|| -> Result<String> {
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin)?;
        std::fs::create_dir_all(root.join("data/agent-sessions"))?;
        write_executable(
            &bin.join("setpriv"),
            "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n",
        )?;
        // The stand-in directory is first on PATH; any other `date` call goes to the next one.
        write_executable(
            &bin.join("date"),
            &format!(
                "#!/bin/sh\nif [ \"$*\" = +%s ]; then echo {STARTED}; exit 0; fi\nPATH=\"${{PATH#*:}}\" exec date \"$@\"\n"
            ),
        )?;
        write_executable(
            &bin.join("omp"),
            &format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"${{CTX_SESSION_ENDS_AT-none}}\" \"${{CTX_SESSION_STOP_AT_MINUTES-none}}\" > '{told}'\nprintf '%s\\n' '{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[]}}}}'\n",
                told = root.join("told").display(),
            ),
        )?;
        let dependencies = [
            "start_session",
            "wait_session_process",
            "wait_sessions",
            "seal_session",
            "terminate_sessions",
            "seal_opened_sessions",
        ]
        .iter()
        .map(|name| script_function(name))
        .collect::<Result<Vec<_>>>()?
        .join("\n");
        let script = format!(
            "set -eu\n{lib}\n{classes}\n{summarize}\n{dependencies}\n{run}\nchown() {{ :; }}\nAGENT_USER=ctx-agent\nagent_group=0\nrunner_root=/opt/ctx-memory\nCTX_MODEL=anthropic/example-model\nrun_session \"$1/data/agent-sessions/{SESSION}\" {minutes} 'Run the probe.' {stop} >\"$1/job.log\"\n",
            lib = runner_lib_setting(),
            classes = script_function("error_class_def")?,
            summarize = script_function("summarize_events")?,
            run = script_function("run_session")?,
        );
        let path = std::env::var("PATH").unwrap_or_default();
        let output = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg("run-session")
            .arg(&root)
            .env("PATH", format!("{}:{path}", bin.display()))
            .env("CTX_SESSION", SESSION)
            .env_remove("CTX_SESSION_ENDS_AT")
            .env_remove("CTX_SESSION_STOP_AT_MINUTES")
            .stdin(Stdio::null())
            .output()
            .context("running run-cycle.sh's run_session")?;
        ensure!(
            output.status.success(),
            "run_session failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(std::fs::read_to_string(root.join("told"))?)
    })();
    remove_scratch(&root)?;
    told
}

/// The record tool fails a call with standard output and standard error joined by a newline, and
/// `ctx` writes a line on standard error each time the server defers a write (src/remote.rs,
/// `answer_write`: `ctx: <route>: the server answered 503 …; sending it again in <n> s`). A stale
/// or refused write sent again after such a pause keeps its own result: the CLI's one-line JSON
/// answer comes first, and the deferral line after it decides nothing.
#[test]
fn a_guarded_write_sent_again_after_a_deferral_keeps_its_result() -> Result<()> {
    let deferral = "ctx: /v1/records/put: the server answered 503 Service Unavailable: this copy \
                    does not hold the write lease yet; sending it again in 30 s";
    let stale = json!({"version": 1, "command": "record put", "error": {"message":
        "stale_record: decisions/ok.md changed since the writer read it; read it again with ctx \
         record show and write it again"}})
    .to_string();
    let refused = json!({"version": 1, "command": "record put", "data": {"path": "decisions/q.md",
        "findings": [{"kind": "quote", "detail": "SECRET"}]}})
    .to_string();
    let args = |path: &str| json!({"records": [{"path": path, "content": "SECRET record", "expect_sha256": "absent"}]});
    let events = vec![
        start("s0", "ctx_record_put", &args("decisions/ok.md")),
        end(
            "s0",
            "ctx_record_put",
            &format!("{stale}\n{deferral}"),
            &json!({}),
            true,
        ),
        start("s1", "ctx_record_put", &args("decisions/q.md")),
        end(
            "s1",
            "ctx_record_put",
            &format!("Error: {refused}\n{deferral}"),
            &json!({}),
            true,
        ),
    ];
    let log = summarized(&stdout_of(&events))?;
    let calls = lines_of(&log, "tool_call")?;
    let expected = vec![
        tool_line(
            "INFO",
            &json!({"tool": "ctx_record_put", "command": "record put",
                "paths": ["decisions/ok.md"], "result": "stale"}),
        ),
        tool_line(
            "WARNING",
            &json!({"tool": "ctx_record_put", "command": "record put",
                "paths": ["decisions/q.md"], "result": "refused", "refusals": ["quote"]}),
        ),
    ];
    ensure!(
        calls == expected,
        "a write sent again after a deferral lost its result:\n{}",
        serde_json::to_string_pretty(&calls)?
    );
    Ok(())
}

/// omp marks a tool result it cut with a notice line of its own, and the job log marks that call's
/// line `truncated: true`, with nothing of the result. The fixture holds five start/end pairs from
/// the pinned omp, their text replaced: from a probe's captures, a worker's `ctx record show --json`
/// cut at 768 bytes with an artifact to read, a review's bare 768-byte notice, a `read` cut at 768
/// characters and a whole result; and, from a live session under the shipped policy, a `read` of
/// one 700,000-byte line, which omp cuts at 150 KB with a partial-line notice. The same pairs
/// without their notice lines mark no line.
#[test]
fn the_job_log_marks_each_cut_tool_result() -> Result<()> {
    let path = crate::fixtures::repo().join("tests/fixtures/truncated-tool-results.jsonl");
    let fixture = std::fs::read_to_string(&path)?;
    let marks = |events: &str| -> Result<Vec<Option<Value>>> {
        let log = summarized(events)?;
        let text = serde_json::to_string(&log)?;
        ensure!(
            !text.contains("FIXTURE-TEXT"),
            "a line holds the result: {text}"
        );
        Ok(lines_of(&log, "tool_call")?
            .iter()
            .map(|line| line.get("truncated").cloned())
            .collect())
    };
    let mut without = String::new();
    for line in fixture.lines() {
        let mut event: Value = serde_json::from_str(line)?;
        if let Some(texts) = event
            .pointer_mut("/result/content")
            .and_then(Value::as_array_mut)
        {
            for text in texts.iter_mut().filter_map(|c| c.get_mut("text")) {
                let kept: Vec<&str> = text
                    .as_str()
                    .unwrap_or_default()
                    .lines()
                    .filter(|line| !(line.starts_with('[') && line.ends_with(']')))
                    .collect();
                *text = json!(kept.join("\n"));
            }
        }
        without.push_str(&event.to_string());
        without.push('\n');
    }
    let cut = Some(json!(true));
    assert_eq!(
        (marks(&fixture)?, marks(&without)?),
        (
            vec![cut.clone(), cut.clone(), cut.clone(), None, cut],
            vec![None, None, None, None, None]
        )
    );
    Ok(())
}

/// omp writes other notices when it cuts a result, each in its own words (the templates are in the
/// pinned omp's `output-meta.ts`): a line over the per-line limit, a middle not saved to the
/// artifact, and an artifact that failed to save. Each marks the call's line `truncated`. Its
/// control, in the same test: a page notice, which tells the session how to read on and cuts
/// nothing, marks no line.
#[test]
fn the_job_log_marks_omps_other_cut_notices_and_not_a_page_notice() -> Result<()> {
    let notices = [
        "[Line 1 is 683.6KB, exceeds 150.0KB limit. Unable to display a valid UTF-8 snippet.]",
        "[Showing lines 1-300 of 6000. Read artifact://4 for a head/tail sample of the output; 2.1MB from its middle was not saved]",
        "[Showing lines 1-300 of 6000. Full output was not saved completely (artifact 4 failed)]",
        "[Showing lines 1-300 of 6000. Use :301 to continue]",
    ];
    let mut events = Vec::new();
    for (n, notice) in notices.iter().enumerate() {
        let id = format!("r{n}");
        events.push(start(&id, "read", &json!({"path": "/data/x"})));
        events.push(end(
            &id,
            "read",
            &format!("FIXTURE-TEXT\n{notice}"),
            &json!({}),
            false,
        ));
    }
    let marks: Vec<Option<Value>> = lines_of(&summarized(&stdout_of(&events))?, "tool_call")?
        .iter()
        .map(|line| line.get("truncated").cloned())
        .collect();
    let cut = Some(json!(true));
    assert_eq!(marks, [cut.clone(), cut.clone(), cut, None]);
    Ok(())
}

/// A read tool refuses an answer longer than it returns whole, with its size and no part of it.
/// The job log names the refusal `too-long` with that size, at WARNING, so a query can list each
/// record no session could read whole.
#[test]
fn a_refused_long_answer_is_too_long_with_its_size() -> Result<()> {
    let events = [
        start(
            "r0",
            "ctx_record_show",
            &json!({"path": "decisions/big.md"}),
        ),
        end(
            "r0",
            "ctx_record_show",
            "answer too long: 300000 bytes, over the 262144-byte limit of ctx_record_show; \
             nothing of it was returned. SECRET",
            &json!({"exitCode": 0, "bytes": 300_000, "tooLong": true}),
            true,
        ),
    ];
    let log = summarized(&stdout_of(&events))?;
    assert_eq!(
        lines_of(&log, "tool_call")?,
        [tool_line(
            "WARNING",
            &json!({"tool": "ctx_record_show", "command": "record show",
                "paths": ["decisions/big.md"], "result": "too-long", "bytes": 300_000}),
        )]
    );
    Ok(())
}

/// A refused `ctx_resolve` names the message no session could read, so the operator can release
/// its thread: the job log keeps the call's pointers, each in a pointer's shape, and withholds
/// anything else a session passed as one, so no text of a message reaches the log. At most 50
/// are listed, with the rest counted. Its control, in the same test: a call whose pointer is no
/// pointer keeps none of it.
#[test]
fn a_resolve_call_names_its_pointers_in_a_pointers_shape() -> Result<()> {
    let mut many = vec![json!("echo:C0EXAMPLE01/1"), json!("Ada wrote: SECRET text")];
    many.extend((0..60).map(|n| json!(format!("slack:C0EXAMPLE02/{n}"))));
    let events = [
        start(
            "r0",
            "ctx_resolve",
            &json!({"pointers": ["echo:C0EXAMPLE01/1"], "thread": true, "newest": 200}),
        ),
        end(
            "r0",
            "ctx_resolve",
            "answer too long: 300000 bytes, over the 262144-byte limit of ctx_resolve; \
             nothing of it was returned. SECRET",
            &json!({"exitCode": 0, "bytes": 300_000, "tooLong": true}),
            true,
        ),
        start("r1", "ctx_resolve", &json!({"pointers": many})),
        end(
            "r1",
            "ctx_resolve",
            "{}",
            &json!({"exitCode": 0, "bytes": 2}),
            false,
        ),
    ];
    let log = summarized(&stdout_of(&events))?;
    let lines = lines_of(&log, "tool_call")?;
    let mut kept = vec![json!("echo:C0EXAMPLE01/1"), json!("(withheld)")];
    kept.extend((0..48).map(|n| json!(format!("slack:C0EXAMPLE02/{n}"))));
    assert_eq!(
        lines,
        [
            tool_line(
                "WARNING",
                &json!({"tool": "ctx_resolve", "command": "resolve",
                    "pointers": ["echo:C0EXAMPLE01/1"], "result": "too-long", "bytes": 300_000}),
            ),
            tool_line(
                "INFO",
                &json!({"tool": "ctx_resolve", "command": "resolve",
                    "pointers": kept, "pointers_omitted": 12, "result": "ok"}),
            ),
        ]
    );
    ensure!(
        !serde_json::to_string(&log)?.contains("SECRET"),
        "control: a call's text reached the job log"
    );
    Ok(())
}

/// A `ctx_resolve` answer over the read limit to one pointer comes back in parts
/// (`runner/ctx-record.ts`), and the job log names which part each call returned, how many the
/// answer has and the answer's sha256, so a query can tell a message read in parts from one read
/// whole, and see whether every part of one version was read. Its control, in the same test: a
/// whole answer carries none of the fields, details whose part is no number add none, and a
/// sha256 that is not 64 hex digits is left out.
#[test]
fn a_part_of_a_long_answer_is_named_with_its_index_count_and_sha256() -> Result<()> {
    let pointer = "echo:C0EXAMPLE01/1";
    let sha256 = "a".repeat(64);
    let part = |id: &str, part: u64, asked: &Value, sha256: &str| {
        [
            start(id, "ctx_resolve", asked),
            end(
                id,
                "ctx_resolve",
                &json!({"pointer": pointer, "sha256": sha256, "part": part, "parts": 2,
                    "text": "SECRET"})
                .to_string(),
                &json!({"exitCode": 0, "bytes": 300_000, "part": part, "parts": 2,
                    "sha256": sha256}),
                false,
            ),
        ]
    };
    let mut events = Vec::new();
    events.extend(part("r0", 1, &json!({"pointers": [pointer]}), &sha256));
    events.extend(part(
        "r1",
        2,
        &json!({"pointers": [pointer], "part": 2, "sha256": sha256}),
        &sha256,
    ));
    events.extend(part(
        "r2",
        1,
        &json!({"pointers": [pointer]}),
        "SECRET-not-a-hash",
    ));
    for (id, details) in [
        ("r3", json!({"exitCode": 0, "bytes": 2})),
        (
            "r4",
            json!({"exitCode": 0, "bytes": 2, "part": "1", "parts": 2}),
        ),
    ] {
        events.push(start(id, "ctx_resolve", &json!({"pointers": [pointer]})));
        events.push(end(id, "ctx_resolve", "{}", &details, false));
    }
    let log = summarized(&stdout_of(&events))?;
    let line = |fields: Value| {
        tool_line(
            "INFO",
            &merged(
                json!({"tool": "ctx_resolve", "command": "resolve", "pointers": [pointer],
                    "result": "ok"}),
                &fields,
            ),
        )
    };
    assert_eq!(
        lines_of(&log, "tool_call")?,
        [
            line(json!({"part": 1, "parts": 2, "sha256": sha256})),
            line(json!({"part": 2, "parts": 2, "sha256": sha256})),
            line(json!({"part": 1, "parts": 2})),
            line(json!({})),
            line(json!({})),
        ]
    );
    ensure!(
        !serde_json::to_string(&log)?.contains("SECRET"),
        "a part's text or a sha256 that is no hash reached the job log"
    );
    Ok(())
}
