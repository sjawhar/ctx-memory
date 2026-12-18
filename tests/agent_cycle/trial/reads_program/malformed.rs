//! Every shape of end event `runner/lib/reads.jq` does not read as an answer, and what its row
//! says instead. The rig and the helpers come from the parent module.

use super::*;

/// An answer's text, as an end's whole result holds it.
fn text_result(answer: &str) -> Value {
    json!({"content":[{"type":"text","text":answer}],"details":{"exitCode":0}})
}

/// A malformed end's `result` and `isError`, from the whole result of the call it answers;
/// `None` leaves that field out of the event.
type MalformedShape = (&'static str, fn(&Value) -> (Option<Value>, Option<Value>));

/// Every shape of end this program does not read as an answer.
fn malformed_shapes() -> Vec<MalformedShape> {
    vec![
        ("a result that is a string", |_| {
            (Some(json!("answer")), Some(json!(false)))
        }),
        ("a result that is null", |_| {
            (Some(Value::Null), Some(json!(false)))
        }),
        ("no result at all", |_| (None, Some(json!(false)))),
        ("an empty result object", |_| {
            (Some(json!({})), Some(json!(false)))
        }),
        ("a content item that is a string", |_| {
            (
                Some(json!({"content":["answer"],"details":{}})),
                Some(json!(false)),
            )
        }),
        ("content that is empty", |_| {
            (Some(json!({"content":[],"details":{}})), Some(json!(false)))
        }),
        ("content with no text item", |_| {
            (
                Some(json!({"content":[{"type":"image","data":"…"}],"details":{}})),
                Some(json!(false)),
            )
        }),
        ("a text item that is empty", |_| {
            (
                Some(json!({"content":[{"type":"text","text":""}],"details":{}})),
                Some(json!(false)),
            )
        }),
        ("a details field that is a string", |_| {
            (
                Some(json!({"content":[{"type":"text","text":"answer"}],"details":"tooLong"})),
                Some(json!(false)),
            )
        }),
        ("a details meta that is a string", |_| {
            (
                Some(json!({"content":[{"type":"text","text":"answer"}],
                            "details":{"meta":"truncated"}})),
                Some(json!(false)),
            )
        }),
        ("a tooLong that is no boolean", |_| {
            (
                Some(json!({"content":[{"type":"text","text":"answer"}],
                            "details":{"tooLong":"true"}})),
                Some(json!(false)),
            )
        }),
        ("an exitCode that is no number", |_| {
            (
                Some(json!({"content":[{"type":"text","text":"answer"}],
                            "details":{"exitCode":"0"}})),
                Some(json!(false)),
            )
        }),
        // The read tool and omp both set isError from the command's exit (runner/ctx-record.ts),
        // so an answer whose two disagree is no answer either of them wrote. A refusal of an
        // answer over the read limit is the one exception: it is an error at exit 0, and it says
        // so with tooLong, which `the_reads_program_reads_a_ctx_resolve_tool_call` covers.
        ("an isError that is false at a failed exit", |_| {
            (
                Some(json!({"content":[{"type":"text","text":"answer"}],
                            "details":{"exitCode":1}})),
                Some(json!(false)),
            )
        }),
        ("an isError that is true at exit 0", |_| {
            (
                Some(json!({"content":[{"type":"text","text":"answer"}],
                            "details":{"exitCode":0}})),
                Some(json!(true)),
            )
        }),
        ("an isError that is a string", |good| {
            (Some(good.clone()), Some(json!("true")))
        }),
        ("no isError at all", |good| (Some(good.clone()), None)),
    ]
}

/// Every end this program reads as an answer is well formed: its `result` is an object, its
/// `content` an array of objects holding a text item that is not empty, its `isError` a boolean,
/// and its `details` and `details.meta` objects or absent. Any other end is `malformed`: it
/// credits no pointer, no thread and no path, whatever the command it answers, so the trial
/// counts its session UNKNOWN. A start event with no tool name gives no row at all, and neither
/// shape may stop the program: the rows around it survive.
#[test]
fn the_reads_program_reads_no_answer_from_a_malformed_end() -> Result<()> {
    let good = text_result("echo:C0EXAMPLE01/102 Fixture answer");
    // The commands a malformed end can answer: a text resolve, a text thread read, a record show
    // and a read tool, whose whole answer is ctx's JSON.
    let json_answer = json!({"version":1,"command":"resolve","data":{"results":[
        {"input":"echo:C0EXAMPLE01/102","pointer":"echo:C0EXAMPLE01/102","error":null,
         "records":[{"pointer":"echo:C0EXAMPLE01/102"}]}]}})
    .to_string();
    for (shape, build) in malformed_shapes() {
        for (call, tool, args, whole_result) in [
            (
                "a text resolve",
                "bash",
                json!({"command":"ctx resolve echo:C0EXAMPLE01/102"}),
                good.clone(),
            ),
            (
                "a text thread read",
                "bash",
                json!({"command":"ctx resolve --thread echo:C0EXAMPLE01/102"}),
                good.clone(),
            ),
            (
                "a record show",
                "bash",
                json!({"command":"ctx record show decisions/example.md"}),
                text_result("decisions/example.md: Fixture record"),
            ),
            (
                "a resolve tool call",
                "ctx_resolve",
                json!({"pointers":["echo:C0EXAMPLE01/102"]}),
                json!({"content":[{"type":"text","text":json_answer}],
                       "details":{"exitCode":0,"bytes":json_answer.len()}}),
            ),
        ] {
            let (result, is_error) = build(&whole_result);
            let mut end = json!({"type":"tool_execution_end","toolCallId":"odd","toolName":tool});
            let fields = end.as_object_mut().context("no end object")?;
            if let Some(result) = result {
                fields.insert("result".to_owned(), result);
            }
            if let Some(is_error) = is_error {
                fields.insert("isError".to_owned(), is_error);
            }
            let events = vec![
                json!({"type":"tool_execution_start","toolCallId":"odd","toolName":tool,
                       "args":args}),
                end,
            ];
            let row = one_row(reads(&events)?)?;
            let case = format!("{shape} on {call}");
            assert_eq!(
                row.get("result"),
                Some(&json!("malformed")),
                "{case}: {row}"
            );
            assert_eq!(row.get("pointers"), Some(&json!([])), "{case}: {row}");
            assert_eq!(row.get("thread"), Some(&json!(null)), "{case}: {row}");
            assert_eq!(row.get("paths"), Some(&json!([])), "{case}: {row}");
        }
    }
    // A malformed end, and a start event with no tool name, each leave the rows around them.
    let whole = json!({"type":"tool_execution_end","toolCallId":"first","toolName":"bash",
                       "result":good,"isError":false});
    for odd in [
        vec![
            json!({"type":"tool_execution_start","toolCallId":"odd","toolName":"bash",
                   "args":{"command":"ctx resolve echo:C0EXAMPLE01/104"}}),
            json!({"type":"tool_execution_end","toolCallId":"odd","toolName":"bash",
                   "result":"answer","isError":false}),
        ],
        vec![json!({"type":"tool_execution_start","toolCallId":"odd",
                    "args":{"command":"ctx resolve echo:C0EXAMPLE01/104"}})],
    ] {
        let mut events = vec![
            json!({"type":"tool_execution_start","toolCallId":"first","toolName":"bash",
                   "args":{"command":"ctx resolve echo:C0EXAMPLE01/102"}}),
            whole.clone(),
        ];
        events.extend(odd);
        events.push(
            json!({"type":"tool_execution_start","toolCallId":"last","toolName":"bash",
                   "args":{"command":"ctx resolve echo:C0EXAMPLE01/102"}}),
        );
        let mut last = whole.clone();
        set(&mut last, "/toolCallId", json!("last"))?;
        events.push(last);
        let rows = reads(&events)?;
        let read: Vec<Option<&Value>> = rows
            .iter()
            .filter(|row| row.get("result") == Some(&json!("ok")))
            .map(|row| row.get("call"))
            .collect();
        assert_eq!(
            read,
            [Some(&json!("first")), Some(&json!("last"))],
            "{rows:?}"
        );
    }
    Ok(())
}
