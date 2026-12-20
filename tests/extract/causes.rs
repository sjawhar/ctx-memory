//! A thread the server fails is held, and its held line names why by a fixed cause and the
//! status of the server's last answer: never the server's own words, which may quote a record.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::support::fake_http::{self, Response};
use super::{covered, extract_lines, World};

/// Words the stand-in server puts in each of its error answers, which no held line may carry.
const SERVER_WORDS: &str = "the record says the launch moves to the secret date";

/// The thread each cause comes from, and the held line's cause.
const THREADS: [(&str, &str); 7] = [
    ("slack:C0EXAMPLE01/1792000001.000100", "refused (400)"),
    ("slack:C0EXAMPLE01/1792000002.000100", "malformed (200)"),
    ("slack:C0EXAMPLE01/1792000003.000100", "refused (exit 2)"),
    ("slack:C0EXAMPLE01/1792000004.000100", "timeout"),
    ("slack:C0EXAMPLE01/1792000005.000100", "unavailable (503)"),
    ("slack:C0EXAMPLE01/1792000006.000100", "refused (413)"),
    ("slack:C0EXAMPLE01/1792000007.000100", "malformed (200)"),
];

/// A stand-in server of protocol 6: every answer names its protocol, `ctx rules` answers with
/// `rules`, the rules answer's `data`, and each thread's unit read is answered as its cause
/// needs: `400` with an error, `200` with HTML, a command that exits `2` printing an error, an
/// answer held three times past the client's timeout ([`STALL`]), `503` from a gateway, `413` in
/// text, as axum refuses a body over its limit, and JSON that is no command's answer.
fn stand_in(rules: Value) -> Result<String> {
    let address = fake_http::serve("the stand-in ctx server", move |request, body| {
        let protocol = |response: Response| response.header("X-Ctx-Protocol", "6");
        if request.path != "/v1/command" {
            return Ok(protocol(Response::json(200, r#"{"protocol":6}"#)));
        }
        let asked: Value = serde_json::from_slice(body)?;
        let argv: Vec<&str> = asked
            .get("argv")
            .and_then(Value::as_array)
            .context("a command carries its argv")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let answered = |stdout: &Value, exit_code: i32| {
            json!({"stdout": format!("{stdout}\n"), "stderr": "", "exit_code": exit_code})
                .to_string()
        };
        if argv.contains(&"rules") {
            let rules = json!({"ok": true, "data": rules});
            return Ok(protocol(Response::json(200, answered(&rules, 0))));
        }
        let key = argv
            .iter()
            .skip_while(|word| **word != "--unit")
            .nth(1)
            .copied()
            .unwrap_or_default();
        let error = json!({"error": SERVER_WORDS}).to_string();
        Ok(protocol(
            match THREADS.iter().position(|(thread, _)| *thread == key) {
                Some(0) => Response::json(400, error),
                Some(1) => Response {
                    status: 200,
                    headers: vec![("Content-Type".to_owned(), "text/html".to_owned())],
                    body: format!("<html>{SERVER_WORDS}</html>").into_bytes(),
                },
                Some(2) => Response::json(
                    200,
                    answered(&json!({"ok": false, "error": {"message": SERVER_WORDS}}), 2),
                ),
                Some(3) => {
                    std::thread::sleep(STALL);
                    Response::json(200, answered(&json!({"ok": true, "data": null}), 0))
                }
                Some(5) => Response {
                    status: 413,
                    headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
                    body: format!("length limit exceeded: {SERVER_WORDS}").into_bytes(),
                },
                Some(6) => Response::json(200, r#"{"nope": 1}"#),
                _ => Response::json(503, error),
            },
        ))
    })?;
    Ok(format!("http://{address}"))
}

/// The client's request timeout in this test. Every other answer comes at once, so it is wide
/// enough that a loaded machine still answers within it: at a load average near 1,900 a 500 ms
/// timeout lost a `503` to `timeout`. The held answer ([`STALL`]) stays three times past it, so
/// `timeout` and `unavailable (503)` stay apart.
const REQUEST_TIMEOUT_MS: u64 = 3000;
/// How long the stand-in holds the answer that must time out.
const STALL: std::time::Duration = std::time::Duration::from_millis(3 * REQUEST_TIMEOUT_MS);

/// Each thread whose unit the server fails is held with its cause: a refusal by status or by
/// the command's exit, a success that is not JSON, no answer within the client's timeout, a
/// gateway's answer past the resend budget, an error answered in text, which is read by its
/// status, not as malformed, and a command answer of another shape, which is malformed. The run
/// goes on to every key, each held thread ends with an `extract_end` line whose
/// `covered_through` is null, and no held line carries the server's words. Controls: a build that
/// names no cause prints the bare "the server built no unit for it"; one that reads every
/// answer that is not JSON as malformed prints `malformed (413)`; one that decodes a command's
/// answer with no cause prints `unknown`.
#[test]
fn a_held_line_names_the_cause_the_server_failed_the_thread_with() -> Result<()> {
    let world = World::new("extract-causes")?;
    let origin = stand_in(json!({"text": "# Rules\n", "schemas": [], "extract": null}))?;
    let keys: Vec<&str> = THREADS.iter().map(|(key, _)| *key).collect();
    let mut arguments = vec!["--session", "test-run"];
    arguments.extend_from_slice(&keys);
    let timeout = REQUEST_TIMEOUT_MS.to_string();
    let output = world.extract_at(
        &origin,
        &arguments,
        &[
            ("CTX_TEST_REQUEST_TIMEOUT_MS", timeout.as_str()),
            ("CTX_TEST_RETRY_PAUSE_MS", "100"),
            ("CTX_TEST_RETRY_BUDGET_MS", "3000"),
        ],
    )?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    for (key, cause) in THREADS {
        let held = extract_lines(&output, key)
            .into_iter()
            .find(|line| line.starts_with(&format!("ctx extract: {key} held: ")))
            .with_context(|| format!("{key} has no held line: {output:?}"))?;
        assert_eq!(
            held,
            format!("ctx extract: {key} held: the server built no unit for it: {cause}"),
            "{output:?}"
        );
        assert_eq!(covered(&output, key)?, Value::Null, "{output:?}");
    }
    assert!(!output.stdout.contains(SERVER_WORDS), "{output:?}");
    Ok(())
}

/// Settings that hold every thread of the run are read once, from the rules answer: an
/// `extract.toml` that does not parse, and one that is not the settings' shape, each hold every
/// key with its reason, and its `extract_end` line with `covered_through` null, before any unit
/// is read. Control: a build that reads a unit first holds them with "the server built no unit
/// for it" instead.
#[test]
fn settings_that_hold_the_run_hold_every_thread_before_any_unit_is_read() -> Result<()> {
    let world = World::new("extract-run-settings")?;
    let keys = [THREADS[0].0, THREADS[1].0];
    for (extract, extract_error, held) in [
        (
            Value::Null,
            json!("parsing extract.toml"),
            "extract.toml does not parse",
        ),
        (
            json!({"tiers": {"nobody": []}}),
            Value::Null,
            "extract.toml is not the thread ingest's settings",
        ),
    ] {
        let origin = stand_in(json!({
            "text": "# Rules\n", "schemas": [], "extract": extract, "extract_error": extract_error
        }))?;
        let output =
            world.extract_at(&origin, &["--session", "test-run", keys[0], keys[1]], &[])?;
        assert_eq!(output.exit_code, 1, "{output:?}");
        for key in keys {
            assert!(
                extract_lines(&output, key)
                    .contains(&format!("ctx extract: {key} held: {held}").as_str()),
                "{output:?}"
            );
            assert_eq!(covered(&output, key)?, Value::Null, "{output:?}");
        }
    }
    Ok(())
}
