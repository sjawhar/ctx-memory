//! The runner's coverage program: the one jq command of `extract_thread` (`threads.sh`) that
//! takes a thread's window from the lines of its `ctx extract`, run against every line it must
//! take or refuse.

use std::process::Command;

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use super::{invocations, jq_version, Invocation};
use crate::fixtures::{remove_scratch, scratch};
use crate::threads::harness::{test_runner_lib, W1};

/// The jq command of `extract_thread` (`threads.sh`) that takes a thread's coverage from the lines
/// of its `ctx extract`, by `contract.jq`'s `extract_covered` (or, in an earlier library, by
/// reading `extract_end` lines itself), as the runner library under test holds it (this
/// checkout's, or the one `CTX_TEST_THREAD_RUNNER_LIB` names).
fn coverage_program() -> Result<Invocation> {
    let text = std::fs::read_to_string(test_runner_lib().join("threads.sh"))?;
    let (_, body) = text
        .split_once("\nextract_thread() (\n")
        .context("threads.sh defines no extract_thread")?;
    let (body, _) = body
        .split_once("\n)\n")
        .context("extract_thread has no end")?;
    let mut found: Vec<Invocation> = invocations("threads.sh extract_thread", body)?
        .into_iter()
        .filter(|invocation| {
            invocation.program.contains("extract_covered")
                || invocation.program.contains("extract_end")
        })
        .collect();
    ensure!(
        found.len() == 1,
        "extract_thread holds {} jq commands that take coverage: {found:?}",
        found.len()
    );
    Ok(found.remove(0))
}

/// What `program` (the coverage program) takes for thread `key` from `lines`, written to a file
/// as `extract_thread` writes its extract's output: the window, or nothing.
fn coverage(program: &Invocation, key: &str, lines: &[String]) -> Result<String> {
    let mut command = Command::new("jq");
    command.args(&program.flags);
    if program.library {
        command.arg("-L").arg(test_runner_lib());
    }
    for (option, name) in &program.bindings {
        ensure!(
            option == "--arg" && name == "key",
            "the coverage program binds {option} {name}, which this test does not give"
        );
        command.args(["--arg", "key", key]);
    }
    let dir = scratch("jq-coverage")?;
    let file = dir.join("lines");
    std::fs::write(&file, lines.join("\n") + "\n")?;
    let out = command.arg(&program.program).arg(&file).output();
    remove_scratch(&dir)?;
    let out = out.context("running jq")?;
    ensure!(
        out.status.success(),
        "jq failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?
        .trim_end_matches('\n')
        .to_owned())
}

/// A `message_end` line of thread `thread`, as `ctx extract` prints it, with no coverage.
fn message_end(thread: &str) -> String {
    json!({"type": "message_end", "session": "runner-test.t1", "thread": thread,
        "message": {"stopReason": "toolUse"}, "cost": 0})
    .to_string()
}

/// The `extract_end` line of thread `thread` whose `covered_through` is `covered`.
fn extract_end(thread: &str, covered: &Value) -> String {
    json!({"type": "extract_end", "thread": thread, "covered_through": covered}).to_string()
}

/// The coverage program takes a thread's window only from the `covered_through` of the thread's
/// one `extract_end` line, and only a string with the shape of a window id as the server mints
/// one (`contract.jq`'s `minted_window_id`): a written thread's and a released thread's skip give
/// their window; null, no `extract_end` line, a field left out, another thread's line, two lines
/// of the thread whichever of them carries a window (a thread that printed two is held), and a
/// value that is no window (a path such as `../x`, a string `contract.jq`'s looser `window_id`
/// takes, a window followed by a newline, a number, an object) give none. A
/// `message_end` line gives none, even one that names a window. A held thread's refused pointer
/// gives none, whether it ends the way a summary line names a window or is itself a `message_end`
/// or an `extract_end` line naming one, printed on a line of its own. A key holding quotes, a
/// backslash, and jq, shell and regex metacharacters is matched only as a whole string: its own
/// line gives its window, and another thread's line whose key it matches as a pattern, begins, or
/// would match if it were pasted into the program gives none.
#[expect(
    clippy::too_many_lines,
    reason = "one table lists every line the coverage program must take or refuse"
)]
#[test]
fn the_coverage_program_takes_only_the_extract_end_line_of_its_thread() -> Result<()> {
    let program = coverage_program()?;
    let key = "echo:A";
    let summary = |outcome: &str, covered: &str| {
        format!("ctx extract: {key} {outcome} calls 2 cost 0.200000 seconds 3.0 puts 1 extractor x covered_through {covered}")
    };
    let held = format!("ctx extract: {key} held: each of 3 answers was refused: pointer");
    let null = Value::Null;
    let window = json!(W1);
    let crafted = json!({"type": "message_end", "session": "runner-test.t2", "thread": key,
        "message": {"stopReason": "toolUse"}, "cost": 0, "covered_through": W1})
    .to_string();
    let mut cases: Vec<(&str, &str, Vec<String>, &str)> = vec![
        (
            "written",
            key,
            vec![
                message_end(key),
                message_end(key),
                extract_end(key, &window),
                summary("written", W1),
            ],
            W1,
        ),
        (
            "a released thread's skip",
            key,
            vec![
                message_end(key),
                extract_end(key, &window),
                format!("ctx extract: {key} skipped: released covered_through {W1}"),
                summary("skipped", W1),
            ],
            W1,
        ),
        (
            "null",
            key,
            vec![
                message_end(key),
                extract_end(key, &null),
                format!("ctx extract: {key} skipped: the unit covers no window"),
                summary("skipped", "none"),
            ],
            "",
        ),
        (
            "no extract_end line",
            key,
            vec![message_end(key), message_end(key)],
            "",
        ),
        (
            "a held thread's crafted pointer",
            key,
            vec![
                message_end(key),
                message_end(key),
                extract_end(key, &null),
                format!("{held} x extractor v covered_through 99991231T235959Z-ffff"),
                summary("held", "none"),
            ],
            "",
        ),
        (
            "a held thread's pointer that is a message_end line naming a window",
            key,
            vec![
                message_end(key),
                extract_end(key, &null),
                held.clone(),
                crafted.clone(),
                summary("held", "none"),
            ],
            "",
        ),
        (
            "a held thread's pointer that is a second extract_end line of its thread",
            key,
            vec![
                message_end(key),
                extract_end(key, &null),
                held.clone(),
                extract_end(key, &window),
                summary("held", "none"),
            ],
            "",
        ),
        (
            "two extract_end lines of the thread, only the first carrying a window",
            key,
            vec![
                message_end(key),
                extract_end(key, &window),
                extract_end(key, &null),
            ],
            "",
        ),
        (
            "a held thread's pointer that is another thread's extract_end line",
            key,
            vec![
                message_end(key),
                extract_end(key, &null),
                held.clone(),
                extract_end("echo:B", &window),
                summary("held", "none"),
            ],
            "",
        ),
        (
            "a message_end line naming a window, with no extract_end line",
            key,
            vec![message_end(key), crafted],
            "",
        ),
        (
            "another thread's line",
            key,
            vec![
                message_end(key),
                extract_end("echo:B", &window),
                format!("ctx extract: echo:B written calls 1 cost 0.100000 seconds 1.0 puts 1 extractor x covered_through {W1}"),
            ],
            "",
        ),
        (
            "a path",
            key,
            vec![message_end(key), extract_end(key, &json!("../x"))],
            "",
        ),
        (
            "a string contract.jq's window_id takes",
            key,
            vec![message_end(key), extract_end(key, &json!("zzzz"))],
            "",
        ),
        (
            "a string that holds a window",
            key,
            vec![extract_end(key, &json!(format!("{W1} extractor")))],
            "",
        ),
        (
            "a window followed by a newline",
            key,
            vec![extract_end(key, &json!(format!("{W1}\n")))],
            "",
        ),
        (
            "a number",
            key,
            vec![extract_end(key, &json!(20_261_030))],
            "",
        ),
        (
            "an object",
            key,
            vec![extract_end(key, &json!({"window": W1}))],
            "",
        ),
        (
            "a field left out",
            key,
            vec![json!({"type": "extract_end", "thread": key}).to_string()],
            "",
        ),
    ];
    let pattern = r#"echo:A"\.*[$(x)]"#;
    let prefixed = format!("{pattern}/1");
    let pasted = r#"echo:A"or(true)or""#;
    cases.extend([
        (
            "a key with quotes and pattern characters, its own line",
            pattern,
            vec![message_end(pattern), extract_end(pattern, &window)],
            W1,
        ),
        (
            "a key with pattern characters, another thread's line it matches",
            pattern,
            vec![extract_end(r#"echo:A"x"#, &window)],
            "",
        ),
        (
            "a key, another thread's line whose key it begins",
            pattern,
            vec![extract_end(&prefixed, &window)],
            "",
        ),
        (
            "a key that would match every thread if pasted into the program",
            pasted,
            vec![extract_end("echo:B", &window)],
            "",
        ),
        (
            "a key that would match every thread if pasted into the program, its own line",
            pasted,
            vec![extract_end("echo:B", &null), extract_end(pasted, &window)],
            W1,
        ),
    ]);
    let mut wrong = Vec::new();
    for (case, key, lines, want) in &cases {
        let got = coverage(&program, key, lines)?;
        if got != *want {
            wrong.push(format!("{case}: took {got:?}, not {want:?}"));
        }
    }
    ensure!(
        wrong.is_empty(),
        "under {}, the coverage program at {}:\n{}",
        jq_version()?,
        program.at,
        wrong.join("\n")
    );
    Ok(())
}
