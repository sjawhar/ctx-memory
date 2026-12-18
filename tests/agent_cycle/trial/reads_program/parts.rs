//! An answer `ctx_resolve` returns in parts (`runner/ctx-record.ts`): how the reads program joins
//! the parts of one answer, which pointers it takes, and the one place it keeps a sha256.

use super::*;

/// The events of `ctx_resolve` calls `calls`, each a part of one long answer
/// ([`crate::fixtures::resolve_parts`]), read in the order `order` gives by index, ids
/// `part-<index>`.
fn part_events(calls: &[crate::fixtures::PartCall], order: &[usize]) -> Vec<Value> {
    order
        .iter()
        .filter_map(|&index| calls.get(index).map(|call| (index, call)))
        .flat_map(|(index, call)| {
            let id = format!("part-{index}");
            [
                json!({"type": "tool_execution_start", "toolCallId": id,
                       "toolName": "ctx_resolve", "args": call.args}),
                json!({"type": "tool_execution_end", "toolCallId": id, "toolName": "ctx_resolve",
                       "result": {"content": [{"type": "text", "text": call.text}],
                                  "details": call.details},
                       "isError": false}),
            ]
        })
        .collect()
}

/// ctx takes a pointer of up to 2,048 bytes (`MAX_POINTER_BYTES` in `src/source/mod.rs`), and so
/// does the resolve tool, so the program credits a message whose pointer is that long, and keeps
/// it in the row's arguments. Its control, in the same test: a pointer one character longer, which
/// no source may name, is neither credited nor kept.
#[test]
fn the_reads_program_credits_a_pointer_as_long_as_ctx_takes() -> Result<()> {
    let resolve = |pointer: &str| -> Vec<Value> {
        let answer = json!({"version": 1, "command": "resolve", "data": {"results": [{
            "input": pointer, "pointer": pointer, "text": "a long-named message",
            "records": [{"pointer": pointer, "ts": "2026-12-16T23:00:00.000000000Z"}],
            "error": null
        }]}})
        .to_string();
        vec![
            json!({"type": "tool_execution_start", "toolCallId": "long", "toolName": "ctx_resolve",
                   "args": {"pointers": [pointer]}}),
            json!({"type": "tool_execution_end", "toolCallId": "long", "toolName": "ctx_resolve",
                   "result": {"content": [{"type": "text", "text": answer}],
                              "details": {"exitCode": 0, "bytes": answer.len() + 1}},
                   "isError": false}),
        ]
    };
    let longest = format!("echo:{}", "x".repeat(2043));
    let row = one_row(reads(&resolve(&longest))?)?;
    assert_eq!(row.get("pointers"), Some(&json!([longest])));
    assert_eq!(row.get("args"), Some(&json!(["--pointers", longest])));
    let longer = format!("{longest}x");
    let row = one_row(reads(&resolve(&longer))?)?;
    assert_eq!(row.get("pointers"), Some(&json!([])));
    assert_eq!(row.get("args"), Some(&json!(["--pointers", "(withheld)"])));
    Ok(())
}

/// An answer over the read limit to one pointer comes back in parts (`runner/ctx-record.ts`).
/// The program reads the message only once every part of one answer is read, in any order: the
/// call that completes the answer reads what its parts join into, as a whole answer's row does,
/// and each other part's row is `part` and reads nothing. A part's row keeps its index and the
/// answer's sha256, which hold no free text. Its controls: a session that read every part but one
/// reads nothing, and parts named by two sha256s do not join, though their texts would.
#[test]
fn the_reads_program_reads_a_message_once_every_part_is_read() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let pointer = "echo:C0EXAMPLE01/101";
    let present = rig.ctx_with_echo_source(&["--json", "resolve", pointer])?;
    ok(&present)?;
    let answer = String::from_utf8(present.stdout)?;
    let calls = crate::fixtures::resolve_parts(pointer, answer.trim_end_matches('\n'), 3);
    ensure!(calls.len() == 3, "the answer was not cut into 3 parts");
    let outcome = |rows: &[Value]| -> Vec<(Value, Value)> {
        rows.iter()
            .map(|row| {
                let field = |name: &str| row.get(name).cloned().unwrap_or(Value::Null);
                (field("result"), field("pointers"))
            })
            .collect()
    };
    let rows = reads(&part_events(&calls, &[0, 2, 1]))?;
    assert_eq!(
        outcome(&rows),
        [
            (json!("part"), json!([])),
            (json!("part"), json!([])),
            (json!("ok"), json!([pointer])),
        ]
    );
    let sha256 = calls
        .first()
        .and_then(|call| call.details.get("sha256"))
        .and_then(Value::as_str)
        .context("the first part names no sha256")?;
    // A row lists a call's arguments in the order of its arguments object, sorted here by
    // serde_json.
    assert_eq!(
        rows.get(2).and_then(|row| row.get("args")),
        Some(&json!([
            "--part",
            "2",
            "--pointers",
            pointer,
            "--sha256",
            sha256
        ]))
    );

    let missing = reads(&part_events(&calls, &[0, 2]))?;
    assert_eq!(
        outcome(&missing),
        [(json!("part"), json!([])), (json!("part"), json!([]))],
        "control: a session that read every part but one read the message"
    );
    let mut mixed = calls.clone();
    let other = "b".repeat(64);
    for call in mixed.iter_mut().skip(1) {
        let mut part: Value = serde_json::from_str(&call.text)?;
        set(&mut part, "/sha256", json!(other))?;
        call.text = part.to_string();
        set(&mut call.details, "/sha256", json!(other))?;
    }
    assert_eq!(
        outcome(&reads(&part_events(&mixed, &[0, 1, 2]))?),
        [
            (json!("part"), json!([])),
            (json!("part"), json!([])),
            (json!("part"), json!([])),
        ],
        "control: parts of two answers joined into one"
    );
    Ok(())
}

/// A row keeps 64 hex digits only right after `--sha256`, and only when the call returned a part
/// of the answer that sha256 names: anywhere else they may be a secret a message held, so they are
/// withheld: a dossier's entity, 64 digits that would otherwise pass as a number, 64 letters after
/// `--owner` that would otherwise pass as a person's name, and the session's own value after
/// `--sha256` on a part call the tool refused, which the session may have copied from a message.
/// Its controls: a short number and a person's name are kept here, and the sha256 of a part the
/// tool returned is kept in `the_reads_program_reads_a_message_once_every_part_is_read`.
#[test]
fn a_row_keeps_64_hex_digits_only_as_a_parts_sha256() -> Result<()> {
    let hex = "0f".repeat(32);
    let call = |id: &str, tool: &str, args: Value, text: &str, error: bool| {
        [
            json!({"type": "tool_execution_start", "toolCallId": id, "toolName": tool,
                   "args": args}),
            json!({"type": "tool_execution_end", "toolCallId": id, "toolName": tool,
                   "result": {"content": [{"type": "text", "text": text}],
                              "details": if error { json!({}) } else { json!({"exitCode": 0, "bytes": 2}) }},
                   "isError": error}),
        ]
    };
    let mut events = Vec::new();
    for (id, entity) in [("hex", hex.clone()), ("digits", "0".repeat(64))] {
        events.extend(call(
            id,
            "ctx_dossier",
            json!({"entity": entity}),
            "{}",
            false,
        ));
    }
    events.extend(call(
        "letters",
        "ctx_open",
        json!({"owner": ["a".repeat(64), "Ada Example"]}),
        "{}",
        false,
    ));
    events.extend(call(
        "number",
        "ctx_search",
        json!({"query": "x", "limit": 100}),
        "{}",
        false,
    ));
    events.extend(call(
        "part",
        "ctx_resolve",
        json!({"pointers": ["echo:C0EXAMPLE01/1"], "part": 2, "sha256": hex}),
        "no answer with that sha256 is kept",
        true,
    ));
    let args: Vec<Value> = reads(&events)?
        .iter()
        .map(|row| row.get("args").cloned().unwrap_or(Value::Null))
        .collect();
    assert_eq!(
        args,
        [
            json!(["--entity", "(withheld)"]),
            json!(["--entity", "(withheld)"]),
            json!(["--owner", "(withheld)", "--owner", "Ada Example"]),
            json!(["--limit", "100", "--query", "q:(withheld) words:1"]),
            json!([
                "--part",
                "2",
                "--pointers",
                "echo:C0EXAMPLE01/1",
                "--sha256",
                "(withheld)"
            ]),
        ]
    );
    Ok(())
}
