//! A message too long for one answer, read through the real `ctx_resolve` tool in parts, given its
//! disposition, and passed by the runner; and the edges of the parts: an answer at the limit and
//! one byte over it, characters of three and four bytes at a cut, the longest pointer the tool
//! takes and one longer, and how many answers it keeps. The rig and its helpers come from the
//! parent module.

use sha2::{Digest as _, Sha256};

use super::*;
use crate::outcome::{listed_pointer, verdict, Around, FIRST_PENDING, MARKER_BEFORE};

/// How many minutes a part says the session has left, and a session that stops reading parts for
/// lack of them: their own suite.
mod time_left;

/// The most a read tool returns, in bytes (`READ_LIMIT_BYTES` in `runner/ctx-record.ts`).
const LIMIT: usize = 262_144;

/// The windows the session is handed, each listing the one message it reads in parts, and a third
/// that lists it too, which the session's result line does not name.
const WINDOWS: [&str; 3] = [
    FIRST_PENDING,
    "20261101T020000Z-0002",
    "20261101T030000Z-0003",
];

/// The second pointer of the resolve of two pointers.
const OTHER: &str = "echo:C0EXAMPLE01/other";

/// A piece of the long message: a quote, a backslash, a newline and characters of three and four
/// bytes, so each byte of it can take two or more in a part, where ctx's JSON answer is escaped
/// again as the part's text. A cut by bytes of the answer would make parts over the limit.
const PIECE: &str = "Ada wrote \"ship it\" in C:\\notes\\plan ’ 🙂\n";

/// ctx's JSON answer to a resolve of `pointer` alone holding `text`, one compact line.
fn resolve_line(pointer: &str, text: &str) -> String {
    json!({"version": 1, "command": "resolve", "data": {"results": [{
        "input": pointer, "pointer": pointer, "text": text,
        "records": [{"pointer": pointer, "ts": "2026-12-16T23:00:00.000000000Z"}],
        "error": null
    }]}})
    .to_string()
}

/// ctx's answer to a resolve of `pointer` alone, as the CLI prints it, one line and its newline,
/// whose message text is [`PIECE`] after `marker`, repeated until the answer, written as a JSON
/// string, takes about `escaped` bytes.
fn long_resolve_answer(pointer: &str, marker: &str, escaped: usize) -> Result<String> {
    // Each piece takes this many bytes once it is escaped twice: in ctx's answer, and again in a
    // part's text.
    let per_piece = serde_json::to_string(&serde_json::to_string(PIECE)?)?.len() - 6;
    let text = format!("{marker}\n{}", PIECE.repeat(escaped / per_piece));
    Ok(format!("{}\n", resolve_line(pointer, &text)))
}

/// ctx's answer to a resolve of `pointer` alone, exactly `bytes` long with its newline, whose text
/// is `marker` and then `fill`, which JSON writes as it is, as many times as fit, padded with `a`.
fn sized_resolve_answer(pointer: &str, marker: &str, fill: char, bytes: usize) -> Result<String> {
    let room = bytes
        .checked_sub(resolve_line(pointer, "").len() + 1)
        .with_context(|| format!("{bytes} bytes cannot hold a resolve answer"))?;
    let mut text = String::from(marker);
    while text.len() + fill.len_utf8() <= room {
        text.push(fill);
    }
    while text.len() < room {
        text.push('a');
    }
    let answer = format!("{}\n", resolve_line(pointer, &text));
    ensure!(
        answer.len() == bytes,
        "the answer is {} bytes, not {bytes}",
        answer.len()
    );
    Ok(answer)
}

/// The bytes `answer`, less its final newline, takes as a JSON string, its quotes left out.
fn escaped_len(answer: &str) -> Result<usize> {
    Ok(serde_json::to_string(answer.trim_end_matches('\n'))?.len() - 2)
}

/// The sha256 of `answer` less its final newline: the text a read tool returns of it.
fn sha256_hex(answer: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(answer.trim_end_matches('\n').as_bytes())
    )
}

/// A `ctx --json pending` answer listing each of `windows` with one new message, `pointer`.
fn pending_listing(windows: &[&str], pointer: &str) -> String {
    let windows: Vec<Value> = windows
        .iter()
        .map(|window| {
            json!({"window": window, "dir": format!("windows/{window}"),
                "window_end": "2026-11-01T01:00:00Z", "status": "ok", "new_messages": 1,
                "listed_messages": 1, "listed_pointers": [pointer]})
        })
        .collect();
    json!({"version": 1, "command": "pending", "data": {
        "marker": {"version": 1, "window": MARKER_BEFORE}, "windows": windows, "later_windows": 0
    }})
    .to_string()
}

/// What the stand-in `ctx` answers, by the name of its file: `first`, `later` and `short` for the
/// resolve of the long message alone, the first time, the second time and every time after, as
/// ctx answers for a document edited between reads that at last shrinks under the limit; `many`
/// for the resolve of it and [`OTHER`], and `thread` for its thread.
struct Answers {
    first: String,
    later: String,
    short: String,
    many: String,
    thread: String,
}

impl Answers {
    fn of(pointer: &str) -> Result<Self> {
        Ok(Self {
            first: long_resolve_answer(pointer, "FIXTURE-first", LIMIT * 5 / 2)?,
            later: long_resolve_answer(pointer, "FIXTURE-later", LIMIT * 3 / 2)?,
            short: long_resolve_answer(pointer, "FIXTURE-short", 10_000)?,
            many: long_resolve_answer(pointer, "FIXTURE-many", LIMIT * 3 / 2)?,
            thread: long_resolve_answer(pointer, "FIXTURE-thread", LIMIT * 3 / 2)?,
        })
    }

    /// The stand-in's fixture files, each answer under its name.
    fn files(&self) -> Vec<(String, String)> {
        [
            ("first", &self.first),
            ("later", &self.later),
            ("short", &self.short),
            ("many", &self.many),
            ("thread", &self.thread),
        ]
        .into_iter()
        .map(|(name, answer)| (name.to_owned(), answer.clone()))
        .collect()
    }
}

/// A stand-in `ctx` that keeps each call's arguments, one directory per call under `calls`, as
/// [`answering_cli`] does, and answers as [`Answers`] says from its files in `fixtures`, counting
/// its reads of `pointer` alone in `root`.
fn changing_cli(calls: &Path, root: &Path, fixtures: &Path, pointer: &str) -> String {
    format!(
        r#"#!/bin/sh
call='{dir}'/$(ls '{dir}' | wc -l)
mkdir "$call"
i=0
for arg in "$@"; do
    printf '%s' "$arg" > "$call/$i"
    i=$((i + 1))
done
case "$*" in
'--json resolve -- {pointer}')
    read=$(cat '{root}/reads' 2>/dev/null || echo 0)
    echo $((read + 1)) > '{root}/reads'
    case "$read" in
    0) exec cat '{fixtures}/first' ;;
    1) exec cat '{fixtures}/later' ;;
    *) exec cat '{fixtures}/short' ;;
    esac ;;
'--json resolve -- {pointer} {OTHER}') exec cat '{fixtures}/many' ;;
'--json resolve --thread -- {pointer}') exec cat '{fixtures}/thread' ;;
*) echo "no answer for: $*" >&2; exit 9 ;;
esac
"#,
        dir = calls.display(),
        root = root.display(),
        fixtures = fixtures.display(),
    )
}

/// How a scripted session went: how it ended, the arguments of each `ctx` call, and each tool
/// result it sent back.
struct ScriptedRun {
    end: SessionEnd,
    calls: Vec<Vec<String>>,
    results: Vec<(String, bool, String)>,
}

/// Runs `steps` as a scripted model in a session under the runner's flags and `policy.yml`, with a
/// stand-in `ctx` first on `PATH` whose script `cli` makes from the calls directory, the scratch
/// root and the fixtures directory, after `fixtures` are written there by name.
fn run_scripted(
    label: &str,
    steps: Vec<Value>,
    fixtures: &[(String, String)],
    cli: impl FnOnce(&Path, &Path, &Path) -> String,
) -> Result<ScriptedRun> {
    run_scripted_with(label, steps, fixtures, &[], cli)
}

/// [`run_scripted`], with the session's environment holding `env` too.
fn run_scripted_with(
    label: &str,
    steps: Vec<Value>,
    fixtures: &[(String, String)],
    env: &[(&str, &str)],
    cli: impl FnOnce(&Path, &Path, &Path) -> String,
) -> Result<ScriptedRun> {
    let omp = pinned_omp()?;
    // The parts take more than the example model's 200,000-token window, so omp compacts the
    // session, which drops tool results from what it sends: the model is answered in the order of
    // its requests, not by how many tool results each carries.
    let model = FakeModel::start_in_order(steps)?;
    let root = scratch(label)?;
    let run = (|| {
        let calls = root.join("ctx-calls");
        let bin = root.join("bin");
        let files = root.join("fixtures");
        for dir in [&calls, &bin, &files] {
            std::fs::create_dir_all(dir)?;
        }
        for (name, answer) in fixtures {
            std::fs::write(files.join(name), answer)?;
        }
        write_executable(&bin.join("ctx"), &cli(&calls, &root, &files))?;
        let path = std::env::var("PATH").unwrap_or_default();
        let path = format!("{}:{path}", bin.display());
        let mut environment = vec![("PATH", path.as_str())];
        environment.extend_from_slice(env);
        let end = run_session(
            &omp,
            &root,
            &model,
            "Run the scripted probe.",
            &environment,
            &[],
        )?;
        let calls = calls_received(&calls)
            .into_iter()
            .map(|(arguments, _)| arguments)
            .collect();
        Ok::<_, anyhow::Error>((end, calls))
    })();
    remove_scratch(&root)?;
    let (end, calls) = run?;
    Ok(ScriptedRun {
        end,
        calls,
        results: model.tool_result_texts()?,
    })
}

/// Runs a session whose model reads the message `pointer` names in parts, asks for parts the tool
/// refuses, reads it again as it shrinks, resolves two pointers and a thread over the limit, and
/// ends with the window-result line that gives the message a disposition in the first two of
/// [`WINDOWS`].
fn run_long_message(pointer: &str, answers: &Answers) -> Result<ScriptedRun> {
    let (first, later) = (sha256_hex(&answers.first), sha256_hex(&answers.later));
    let result = json!({"windows": [
        {"window": WINDOWS[0], "dispositions": [{"reason": "not-a-record", "pointers": [pointer]}]},
        {"window": WINDOWS[1], "dispositions": [{"reason": "not-a-record", "pointers": [pointer]}]}
    ]});
    let resolve = |input: Value| json!({"tool": "ctx_resolve", "input": input});
    let steps = vec![
        resolve(json!({"pointers": [pointer]})),
        resolve(json!({"pointers": [pointer], "part": 3, "sha256": first})),
        resolve(json!({"pointers": [pointer], "part": 2, "sha256": first})),
        resolve(json!({"pointers": [pointer]})),
        resolve(json!({"pointers": [pointer], "part": 2, "sha256": first})),
        resolve(json!({"pointers": [pointer], "part": 2, "sha256": later})),
        resolve(json!({"pointers": [pointer], "part": 3, "sha256": later})),
        resolve(json!({"pointers": [pointer]})),
        resolve(json!({"pointers": [pointer], "part": 2, "sha256": later})),
        resolve(json!({"pointers": [pointer, OTHER]})),
        resolve(json!({"pointers": [pointer], "thread": true})),
        json!({"text": format!("Read the message in parts once.\n\nwindow-result {result}")}),
    ];
    run_scripted(
        "live-long-message",
        steps,
        &answers.files(),
        |calls, root, files| changing_cli(calls, root, files, pointer),
    )
}

/// The answers are of the sizes the session's script assumes: the first takes 3 parts and the
/// later one 2, whatever a part's own fields take. Control: a part cut by bytes of ctx's answer,
/// leaving 512 bytes for a part's other fields, is over the limit once its text is escaped, so the
/// check of each part's size can fail.
fn the_answers_take_the_parts_the_script_reads(pointer: &str, answers: &Answers) -> Result<()> {
    for (name, answer, low, high) in [
        ("first", &answers.first, 21, 29),
        ("later", &answers.later, 11, 19),
    ] {
        let tenths = escaped_len(answer)? * 10 / LIMIT;
        ensure!(
            tenths >= low && tenths < high,
            "the {name} answer takes {tenths} tenths of the limit once escaped, not {low} to \
             {high}, so its count of parts depends on the part's own fields"
        );
    }
    let first = &answers.first;
    let mut cut = LIMIT - 512;
    while !first.is_char_boundary(cut) {
        cut -= 1;
    }
    let by_bytes = json!({"pointer": pointer, "sha256": sha256_hex(first), "part": 1, "parts": 3,
        "text": first.get(..cut).context("cutting the first answer")?});
    ensure!(
        by_bytes.to_string().len() > LIMIT,
        "control: a part cut by bytes of the answer fits the limit, so the size check cannot fail"
    );
    Ok(())
}

/// One part as the session read it: its JSON, parsed, checked to be within the limit and to hold
/// only a part's fields, the minutes the session has left among them. A character cut in two would
/// leave a lone surrogate, which no JSON parser here reads.
fn part_of(results: &[(String, bool, String)], step: usize) -> Result<Value> {
    let (error, text) = step_result(results, step)?;
    ensure!(
        !error && text.len() <= LIMIT,
        "step {step} returned no part within the {LIMIT}-byte limit: error {error}, {} bytes, \
         starting {:?}",
        text.len(),
        text.chars().take(300).collect::<String>()
    );
    let part: Value = serde_json::from_str(&text)
        .with_context(|| format!("step {step} returned a part that is no JSON"))?;
    let keys: BTreeSet<&str> = part
        .as_object()
        .map(|fields| fields.keys().map(String::as_str).collect())
        .unwrap_or_default();
    ensure!(
        keys == BTreeSet::from([
            "pointer",
            "sha256",
            "part",
            "parts",
            "minutes_left",
            "stop_at_minutes",
            "text"
        ]),
        "step {step} returned a part with other fields: {keys:?}"
    );
    Ok(part)
}

/// The text of each part, joined in the order given.
fn joined(parts: &[&Value]) -> String {
    parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect()
}

/// The parts the steps `steps` returned, in that order, are parts 1 to their count of `answer`,
/// each naming `pointer` and its sha256, and they join into `answer` byte for byte.
fn the_parts_are_the_answer(
    results: &[(String, bool, String)],
    steps: &[usize],
    pointer: &str,
    answer: &str,
) -> Result<Vec<Value>> {
    let sha256 = sha256_hex(answer);
    let parts = steps
        .iter()
        .map(|&step| part_of(results, step))
        .collect::<Result<Vec<_>>>()?;
    for (index, part) in parts.iter().enumerate() {
        ensure!(
            part.get("pointer") == Some(&json!(pointer))
                && part.get("sha256") == Some(&json!(sha256))
                && part.get("part") == Some(&json!(index + 1))
                && part.get("parts") == Some(&json!(steps.len())),
            "part {} of {pointer}'s answer does not name its pointer, sha256, index and count: {}",
            index + 1,
            json!({"pointer": part.get("pointer"), "sha256": part.get("sha256"),
                "part": part.get("part"), "parts": part.get("parts")})
        );
    }
    let whole = joined(&parts.iter().collect::<Vec<_>>());
    let expected = answer.trim_end_matches('\n');
    ensure!(
        whole == expected && sha256_hex(&whole) == sha256,
        "{pointer}'s parts do not join into ctx's answer byte for byte: {} of {} bytes",
        whole.len(),
        expected.len()
    );
    Ok(parts)
}

/// The first answer came in three parts, asked for out of order, and the newer answer in two,
/// each joining into ctx's answer byte for byte. Control: parts of the two answers joined together
/// make neither, so the join can see two versions mixed.
fn the_parts_join_into_each_answer(
    run: &ScriptedRun,
    pointer: &str,
    answers: &Answers,
) -> Result<()> {
    let first = the_parts_are_the_answer(&run.results, &[0, 2, 1], pointer, &answers.first)?;
    let later = the_parts_are_the_answer(&run.results, &[3, 5], pointer, &answers.later)?;
    let (Some(first_one), Some(first_two), Some(later_one), Some(later_two)) =
        (first.first(), first.get(1), later.first(), later.get(1))
    else {
        bail!("the answers have fewer parts than they were read in");
    };
    ensure!(
        joined(&[first_one, later_two]) != answers.first.trim_end_matches('\n')
            && joined(&[later_one, first_two]) != answers.later.trim_end_matches('\n'),
        "control: parts of the two answers join into one of them, so the join cannot see two \
         versions mixed"
    );
    Ok(())
}

/// The controls: an answer over the limit to two pointers or to a thread is still refused, with
/// its advice and none of the message, as before the parts. They are checked first, so a tool that
/// refuses one pointer again still shows them passing.
fn the_tool_still_refuses_two_pointers_and_a_thread(run: &ScriptedRun) -> Result<()> {
    for (step, advice) in [
        (9, "Resolve fewer pointers in one call"),
        (10, "Ask again with fewer pointers, or a smaller newest"),
    ] {
        let (error, text) = step_result(&run.results, step)?;
        ensure!(
            error
                && text.starts_with("answer too long: ")
                && text.contains(advice)
                && !text.contains("FIXTURE"),
            "control: step {step}'s answer over the limit was not refused with its advice: {:?}",
            text.chars().take(300).collect::<String>()
        );
    }
    Ok(())
}

/// The tool refuses a part of an answer it no longer keeps once the pointer is read again: after
/// a newer long answer (the newer answer's part 2, asked for next, is its control) and after a
/// short one, which comes back whole. It refuses a part the answer does not have, with none of the
/// message.
fn the_tool_refuses_parts_it_does_not_keep(run: &ScriptedRun, answers: &Answers) -> Result<()> {
    let (first_sha, later_sha) = (sha256_hex(&answers.first), sha256_hex(&answers.later));
    let shown = |text: &str| text.chars().take(300).collect::<String>();
    for (step, sha256) in [(4, &first_sha), (8, &later_sha)] {
        let (error, text) = step_result(&run.results, step)?;
        ensure!(
            error && text.contains(sha256) && text.contains("part 1") && !text.contains("FIXTURE"),
            "step {step}: a part of an answer the tool no longer keeps was not refused: {:?}",
            shown(&text)
        );
    }
    let (error, text) = step_result(&run.results, 7)?;
    ensure!(
        !error && text == answers.short.trim_end_matches('\n'),
        "the message read again under the limit did not come back whole: {:?}",
        shown(&text)
    );
    let (error, text) = step_result(&run.results, 6)?;
    ensure!(
        error && text.contains("2 parts") && !text.contains("FIXTURE"),
        "a part the answer does not have was not refused: {:?}",
        shown(&text)
    );
    Ok(())
}

/// ctx ran once for each answer the session asked for, and never for a part the tool kept.
fn ctx_ran_once_for_each_answer(run: &ScriptedRun, pointer: &str) -> Result<()> {
    let argv = |words: &[&str]| {
        words
            .iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>()
    };
    let alone = argv(&["--json", "resolve", "--", pointer]);
    ensure!(
        run.calls
            == [
                alone.clone(),
                alone.clone(),
                alone,
                argv(&["--json", "resolve", "--", pointer, OTHER]),
                argv(&["--json", "resolve", "--thread", "--", pointer]),
            ],
        "ctx did not run once for each answer and never for a kept part: {:?}",
        run.calls
    );
    Ok(())
}

/// The job log names each part the session read with its index, its count and its answer's
/// sha256, so two versions read in parts can be told apart; each refused part as an error, and
/// each refused answer as too-long with its size, and none of what the message said.
fn the_job_log_names_each_part(run: &ScriptedRun, pointer: &str, answers: &Answers) -> Result<()> {
    let log = summarized(&run.end.stdout)?;
    ensure!(
        !serde_json::to_string(&log)?.contains("FIXTURE"),
        "the job log holds the message's text"
    );
    let reads: Vec<Value> = lines_of(&log, "tool_call")?
        .into_iter()
        .filter(|line| field_at(line, "/tool") == "ctx_resolve")
        .collect();
    let line = |severity: &str, pointers: &[&str], outcome: Value| {
        let mut fields = json!({"tool": "ctx_resolve", "command": "resolve", "pointers": pointers});
        if let (Some(fields), Some(outcome)) = (fields.as_object_mut(), outcome.as_object()) {
            fields.extend(outcome.clone());
        }
        tool_line(severity, &fields)
    };
    let (first, later) = (sha256_hex(&answers.first), sha256_hex(&answers.later));
    let part = |part: usize, parts: usize, sha256: &str| json!({"result": "ok", "part": part, "parts": parts, "sha256": sha256});
    let too_long = |answer: &str| json!({"result": "too-long", "bytes": answer.len()});
    let error = || json!({"result": "error"});
    let only = [pointer];
    assert_eq!(
        reads,
        [
            line("INFO", &only, part(1, 3, &first)),
            line("INFO", &only, part(3, 3, &first)),
            line("INFO", &only, part(2, 3, &first)),
            line("INFO", &only, part(1, 2, &later)),
            line("WARNING", &only, error()),
            line("INFO", &only, part(2, 2, &later)),
            line("WARNING", &only, error()),
            line("INFO", &only, json!({"result": "ok"})),
            line("WARNING", &only, error()),
            line("WARNING", &[pointer, OTHER], too_long(&answers.many)),
            line("WARNING", &only, too_long(&answers.thread)),
        ]
    );
    Ok(())
}

/// The rows `runner/lib/reads.jq`, the trial's reads program, gives for omp's events `stdout`.
fn trial_rows(stdout: &str) -> Result<Vec<Value>> {
    let mut child = Command::new("jq")
        .args(["-nRc", "-L"])
        .arg(repo().join("runner/lib"))
        .args([
            "--arg",
            "session",
            "trial-B.r1w1",
            "include \"reads\"; reads($session; {})",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .as_mut()
        .context("jq's standard input")?
        .write_all(stdout.as_bytes())?;
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "reads.jq failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

/// The trial's reads program credits the message on the call that completes each answer read in
/// parts, and on the whole answer, and on no other call.
fn the_trial_reads_the_message_once_each_answer_is_complete(
    run: &ScriptedRun,
    pointer: &str,
) -> Result<()> {
    let rows: Vec<(Value, Value)> = trial_rows(&run.end.stdout)?
        .iter()
        .map(|row| {
            (
                field_at(row, "/result").clone(),
                field_at(row, "/pointers").clone(),
            )
        })
        .collect();
    let (none, read) = (json!([]), json!([pointer]));
    let row = |result: &str, pointers: &Value| (json!(result), pointers.clone());
    assert_eq!(
        rows,
        [
            row("part", &none),
            row("part", &none),
            row("ok", &read),
            row("part", &none),
            row("error", &none),
            row("ok", &read),
            row("error", &none),
            row("ok", &read),
            row("error", &none),
            row("too-long", &none),
            row("too-long", &none),
        ]
    );
    Ok(())
}

/// The runner passes both windows that list the message on this session's own events, whose
/// result line gives it a disposition in each. Control: with a third window that lists it too,
/// which the events give no disposition, the runner passes the first two and that one waits. The
/// runner reads only the result line, so this half would pass with the read tool's old refusal
/// too: the part checks are what fail without the parts.
fn the_runner_passes_each_window_that_lists_it(run: &ScriptedRun, pointer: &str) -> Result<()> {
    let after = |windows: &[&str]| {
        verdict(
            &[Attempt {
                status: 0,
                events: &run.end.stdout,
            }],
            &Around {
                pending: &[&pending_listing(windows, pointer)],
                ..Around::default()
            },
        )
    };
    let [one, two, three] = WINDOWS;
    let passed = after(&[one, two])?;
    ensure!(
        passed.status.success() && passed.moves == [format!("marker advance {two} (ledger 2)")],
        "the runner did not pass both windows of the message the session read in parts once: \
         {:?} {}",
        passed.moves,
        passed.stderr
    );
    let waiting = after(&WINDOWS)?;
    ensure!(
        waiting.moves == [format!("marker advance {two} (ledger 2)")]
            && waiting.stderr.contains(&format!(
                "run-cycle: window {three}: 1 of its 1 listed messages have no disposition"
            )),
        "control: a window whose message the session gave no disposition was passed: {:?} {}",
        waiting.moves,
        waiting.stderr
    );
    Ok(())
}

/// A session reads one message whose answer is over the read limit through the real
/// `ctx_resolve`, in parts: each part is JSON within the limit and names the sha256 of the whole
/// answer, and the parts, asked for in any order, join into ctx's answer byte for byte. The tool
/// keeps that answer for the session, so a later part comes from the same version, though ctx
/// answers a newer one from its second read on: the stand-in's change between reads is the
/// control that a tool which asked ctx again for each part would mix two versions, which the join
/// would show. Once the session reads the pointer again, a part of the older answer is refused,
/// both after a newer long answer (the newer answer's part, asked for next, is its control) and
/// after a short one that comes back whole; so is a part the answer does not have. An answer over
/// the limit to two pointers, or to a thread, is still refused. The session then gives the message
/// a disposition in both windows that list it, and the runner, reading this session's own events,
/// moves the marker past both; a third window listing it, which the events give no disposition,
/// waits (its control). The job log names each part with its answer's sha256, and the trial's
/// reads program credits the message on the call that completes each answer. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_reads_a_long_message_in_parts_and_passes_its_window() -> Result<()> {
    let pointer = listed_pointer(WINDOWS[0], 1);
    let answers = Answers::of(&pointer)?;
    the_answers_take_the_parts_the_script_reads(&pointer, &answers)?;
    let run = run_long_message(&pointer, &answers)?;
    the_tool_still_refuses_two_pointers_and_a_thread(&run)?;
    the_parts_join_into_each_answer(&run, &pointer, &answers)?;
    the_tool_refuses_parts_it_does_not_keep(&run, &answers)?;
    ctx_ran_once_for_each_answer(&run, &pointer)?;
    the_job_log_names_each_part(&run, &pointer, &answers)?;
    the_trial_reads_the_message_once_each_answer_is_complete(&run, &pointer)?;
    the_runner_passes_each_window_that_lists_it(&run, &pointer)
}

/// One read in parts serves the message in every window that lists it: the session reads it once,
/// in two parts, and ctx runs once; its result line gives the message a disposition in both
/// windows that list it, and the runner, reading this session's events, moves the marker past
/// both. Control: with a third window that lists it too, which the events give no disposition,
/// that window waits. With the read tool's old refusal the part checks fail; the runner's half
/// reads only the scripted result line. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_reads_a_message_once_for_every_window_that_lists_it() -> Result<()> {
    let pointer = listed_pointer(WINDOWS[0], 1);
    let answer = long_resolve_answer(&pointer, "FIXTURE-once", LIMIT * 3 / 2)?;
    let result = json!({"windows": [
        {"window": WINDOWS[0], "dispositions": [{"reason": "not-a-record", "pointers": [&pointer]}]},
        {"window": WINDOWS[1], "dispositions": [{"reason": "not-a-record", "pointers": [&pointer]}]}
    ]});
    let steps = vec![
        json!({"tool": "ctx_resolve", "input": {"pointers": [&pointer]}}),
        json!({"tool": "ctx_resolve", "input": {"pointers": [&pointer], "part": 2,
            "sha256": sha256_hex(&answer)}}),
        json!({"text": format!("Read the message once.\n\nwindow-result {result}")}),
    ];
    let arguments = format!("--json resolve -- {pointer}");
    let run = run_scripted(
        "live-read-once",
        steps,
        &[("answer".to_owned(), answer.clone())],
        |calls, _, files| {
            answering_cli(
                calls,
                &[(arguments, files.join("answer"))],
                "echo \"no answer for: $*\" >&2; exit 9",
            )
        },
    )?;
    the_parts_are_the_answer(&run.results, &[0, 1], &pointer, &answer)?;
    ensure!(
        run.calls.len() == 1,
        "ctx ran {} times for one read in parts",
        run.calls.len()
    );
    the_runner_passes_each_window_that_lists_it(&run, &pointer)
}

/// A fresh read drops the kept answer even when ctx cannot start. The stand-in replaces its
/// interpreter with a missing file after the first answer, so the next read throws in Bun.spawn
/// rather than returning a CLI error. A part read before that failure is the control.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_failed_fresh_read_drops_the_kept_parts() -> Result<()> {
    let pointer = "echo:C0EXAMPLE01/failed-fresh-read";
    let answer = long_resolve_answer(pointer, "FIXTURE-before-failure", LIMIT * 3 / 2)?;
    let sha256 = sha256_hex(&answer);
    let resolve = |input: Value| json!({"tool": "ctx_resolve", "input": input});
    let part = json!({"pointers": [pointer], "part": 2, "sha256": sha256});
    let steps = vec![
        resolve(json!({"pointers": [pointer]})),
        resolve(part.clone()),
        resolve(json!({"pointers": [pointer]})),
        resolve(part),
        json!({"text": "done"}),
    ];
    let run = run_scripted(
        "live-failed-fresh-read",
        steps,
        &[("answer".to_owned(), answer.clone())],
        |calls, _, files| {
            answering_cli(
                calls,
                &[],
                &format!(
                    "printf '%s\\n' '#!{}' > \"$0\"; exec cat '{}'",
                    files.join("missing-interpreter").display(),
                    files.join("answer").display()
                ),
            )
        },
    )?;
    the_parts_are_the_answer(&run.results, &[0, 1], pointer, &answer)?;
    let (error, text) = step_result(&run.results, 2)?;
    ensure!(
        error && !text.contains("FIXTURE") && run.calls.len() == 1,
        "control: the fresh read did not fail before ctx started: {text}"
    );
    let (error, text) = step_result(&run.results, 3)?;
    ensure!(
        error && text.contains(&sha256) && text.contains("part 1") && !text.contains("FIXTURE"),
        "a failed fresh read left the old answer's parts readable: {}",
        text.chars().take(300).collect::<String>()
    );
    Ok(())
}

/// The pointers of the edge session, each answered by the stand-in from the file its name gives.
const AT_LIMIT: &str = "echo:C0EXAMPLE01/at-limit";
const ONE_OVER: &str = "echo:C0EXAMPLE01/one-over";
const FOUR_BYTES: &str = "echo:C0EXAMPLE01/four-bytes";
const THREE_BYTES: &str = "echo:C0EXAMPLE01/three-bytes";
const FIFTH: &str = "echo:C0EXAMPLE01/fifth";

/// The longest pointer the tool takes, 2,048 characters: ctx's own limit on a pointer.
fn longest_pointer() -> String {
    format!("echo:{}", "x".repeat(2043))
}

/// The edge session's answers, by the name of the stand-in's file for each.
fn edge_answers() -> Result<Vec<(String, String)>> {
    let longest = longest_pointer();
    Ok(vec![
        (
            "at-limit".to_owned(),
            sized_resolve_answer(AT_LIMIT, "FIXTURE-at ", 'a', LIMIT)?,
        ),
        (
            "one-over".to_owned(),
            sized_resolve_answer(ONE_OVER, "FIXTURE-over ", 'a', LIMIT + 1)?,
        ),
        (
            "four-bytes".to_owned(),
            sized_resolve_answer(FOUR_BYTES, "FIXTURE-four ", '🙂', LIMIT * 3 / 2)?,
        ),
        (
            "three-bytes".to_owned(),
            sized_resolve_answer(THREE_BYTES, "FIXTURE-three ", '’', LIMIT * 3 / 2)?,
        ),
        (
            "longest".to_owned(),
            long_resolve_answer(&longest, "FIXTURE-longest", LIMIT * 3 / 2)?,
        ),
        (
            "fifth".to_owned(),
            long_resolve_answer(FIFTH, "FIXTURE-fifth", LIMIT * 3 / 2)?,
        ),
        (
            "fallback".to_owned(),
            long_resolve_answer(
                "echo:C0EXAMPLE01/fallback",
                "FIXTURE-fallback",
                LIMIT * 3 / 2,
            )?,
        ),
    ])
}

/// The answer the edge session's stand-in holds in file `name`.
fn edge_answer<'a>(answers: &'a [(String, String)], name: &str) -> Result<&'a str> {
    answers
        .iter()
        .find(|(file, _)| file == name)
        .map(|(_, answer)| answer.as_str())
        .with_context(|| format!("the edge session holds no {name} answer"))
}

/// Runs the edge session's script: each edge read, the part reads that complete it, a pointer
/// one character longer than the tool takes, a fifth answer read in parts and then a part of the
/// oldest and of the next oldest, and last a pointer of 43,800 control characters. Its stand-in
/// gives any resolve it does not know a long answer, so a pointer the tool should refuse reaches
/// the parts if the tool lets it through.
fn run_edges(answers: &[(String, String)], longest: &str) -> Result<ScriptedRun> {
    let too_long_pointer = format!("{longest}x");
    let control_pointer = "\u{1}".repeat(43_800);
    let sha = |name: &str| edge_answer(answers, name).map(sha256_hex);
    let resolve = |input: Value| json!({"tool": "ctx_resolve", "input": input});
    let part2 = |pointer: &str, sha256: String| {
        resolve(json!({"pointers": [pointer], "part": 2, "sha256": sha256}))
    };
    // The pointer of 43,800 characters comes last: a tool call that long fills the session's
    // context, omp may compact it, and the steps after it would then not be the ones the checks
    // read.
    let steps = vec![
        resolve(json!({"pointers": [AT_LIMIT]})),
        resolve(json!({"pointers": [ONE_OVER]})),
        part2(ONE_OVER, sha("one-over")?),
        resolve(json!({"pointers": [FOUR_BYTES]})),
        part2(FOUR_BYTES, sha("four-bytes")?),
        resolve(json!({"pointers": [THREE_BYTES]})),
        part2(THREE_BYTES, sha("three-bytes")?),
        resolve(json!({"pointers": [longest]})),
        part2(longest, sha("longest")?),
        resolve(json!({"pointers": [too_long_pointer]})),
        resolve(json!({"pointers": [FIFTH]})),
        part2(ONE_OVER, sha("one-over")?),
        part2(FOUR_BYTES, sha("four-bytes")?),
        resolve(json!({"pointers": [control_pointer]})),
        json!({"text": "done"}),
    ];
    let table: Vec<(String, &str)> = [
        (AT_LIMIT, "at-limit"),
        (ONE_OVER, "one-over"),
        (FOUR_BYTES, "four-bytes"),
        (THREE_BYTES, "three-bytes"),
        (longest, "longest"),
        (FIFTH, "fifth"),
    ]
    .into_iter()
    .map(|(pointer, file)| (format!("--json resolve -- {pointer}"), file))
    .collect();
    run_scripted("live-part-edges", steps, answers, |calls, _, files| {
        let table: Vec<(String, std::path::PathBuf)> = table
            .into_iter()
            .map(|(arguments, file)| (arguments, files.join(file)))
            .collect();
        answering_cli(
            calls,
            &table,
            &format!("exec cat '{}'", files.join("fallback").display()),
        )
    })
}

/// A session reads the edges of the parts through the real `ctx_resolve`: an answer exactly at
/// the limit comes back as ctx's answer, unchanged and in no part (the control); one byte over it
/// comes back in 2 parts that join into it; an answer of four-byte characters, which JavaScript
/// holds as two halves each, and one of three-byte characters come back in parts that split no
/// character and join into each answer; the longest pointer the tool takes, 2,048 characters as
/// ctx's own limit, reads in parts each within the limit. A pointer of 2,049 characters is refused before ctx
/// runs, and so is one of 43,800 control characters, each of which JSON writes in 6 bytes, so
/// that a part's other fields alone would be over the limit: before the cap the tool cut its
/// answer into one part per character and ran out of memory (the 3 GB case). The tool keeps the
/// four newest answers read in parts: after a fifth, a part of the oldest is refused, and a part
/// of the next oldest is still returned (its control). No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_reads_the_edges_of_the_parts() -> Result<()> {
    let answers = edge_answers()?;
    let longest = longest_pointer();
    let sha = |name: &str| edge_answer(&answers, name).map(sha256_hex);
    let run = run_edges(&answers, &longest)?;
    let results = &run.results;

    let (error, text) = step_result(results, 0)?;
    ensure!(
        !error && text == edge_answer(&answers, "at-limit")?.trim_end_matches('\n'),
        "control: an answer exactly at the limit did not come back unchanged: {} bytes, \
         starting {:?}",
        text.len(),
        text.chars().take(200).collect::<String>()
    );
    for (pointer, name, steps) in [
        (ONE_OVER, "one-over", [1, 2]),
        (FOUR_BYTES, "four-bytes", [3, 4]),
        (THREE_BYTES, "three-bytes", [5, 6]),
        (longest.as_str(), "longest", [7, 8]),
    ] {
        the_parts_are_the_answer(results, &steps, pointer, edge_answer(&answers, name)?)
            .with_context(|| format!("the {name} answer"))?;
    }
    // Control for the minutes a part says: with no end time or stop threshold given, as here, the
    // part says neither.
    let part = part_of(results, 1)?;
    ensure!(
        part.get("minutes_left") == Some(&Value::Null)
            && part.get("stop_at_minutes") == Some(&Value::Null),
        "a part said minutes of a session given no time: {:?} {:?}",
        part.get("minutes_left"),
        part.get("stop_at_minutes")
    );
    for step in [13, 9] {
        let (error, text) = step_result(results, step)?;
        ensure!(
            error && !text.contains("FIXTURE"),
            "step {step}: a pointer longer than the tool takes was not refused: {:?}",
            text.chars().take(300).collect::<String>()
        );
    }
    let fifth = part_of(results, 10).context("the fifth answer read in parts")?;
    ensure!(
        fifth.get("pointer") == Some(&json!(FIFTH)) && fifth.get("part") == Some(&json!(1)),
        "the fifth answer did not come back as its part 1"
    );
    let (error, text) = step_result(results, 11)?;
    ensure!(
        error && text.contains(&sha("one-over")?),
        "a part of the oldest of five answers read in parts was not refused: {:?}",
        text.chars().take(300).collect::<String>()
    );
    let (_, again) = step_result(results, 12)?;
    let (_, before) = step_result(results, 4)?;
    ensure!(
        part_of(results, 12).is_ok() && again == before,
        "control: a part of the next oldest of five answers was not returned as before"
    );
    let resolved: Vec<String> = run
        .calls
        .iter()
        .map(|arguments| arguments.get(3).cloned().unwrap_or_default())
        .collect();
    ensure!(
        resolved == [AT_LIMIT, ONE_OVER, FOUR_BYTES, THREE_BYTES, &longest, FIFTH],
        "ctx did not run once for each pointer the tool takes and never for one it refuses: {:?}",
        resolved
            .iter()
            .map(|pointer| pointer.chars().take(40).collect::<String>())
            .collect::<Vec<_>>()
    );
    Ok(())
}
