//! How many minutes the session has left, which each part of a long answer says (`minutes_left`),
//! from the end time the runner gives the session (`CTX_SESSION_ENDS_AT`, `start_session` in
//! `runner/lib/sessions.sh`); and a session that stops reading parts when too few are left, so the
//! dispositions it gave the window's other messages still land. A session stopped at its time limit
//! ends without its result line, and the runner then records none of its dispositions.

use super::*;
use crate::outcome::pending_answer;

/// The minutes under which the skill says to stop reading parts, as
/// `skills/ctx-memory-ingest/references/long-reads.md` states it: "… `minutes_left` is under
/// <N> …".
fn threshold_minutes() -> Result<f64> {
    let skill =
        std::fs::read_to_string(repo().join("skills/ctx-memory-ingest/references/long-reads.md"))?;
    let words: Vec<&str> = skill.split_whitespace().collect();
    words
        .windows(4)
        .find(|window| matches!(window, ["`minutes_left`", "is", "under", _]))
        .and_then(|window| window.get(3))
        .and_then(|number| number.trim_end_matches([',', '.', ':']).parse().ok())
        .context("long-reads.md states no minutes under which to stop reading parts")
}

/// The second (since the epoch) that is `minutes` from now, as `start_session` writes an end time.
fn ends_in(minutes: u64) -> Result<String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    Ok((now.as_secs() + minutes * 60).to_string())
}

/// The minutes left that part `part` says.
fn minutes_left(part: &Value) -> Result<f64> {
    part.get("minutes_left")
        .and_then(Value::as_f64)
        .with_context(|| {
            format!(
                "the part names no minutes left: {:?}",
                part.get("minutes_left")
            )
        })
}

/// Each part says how many minutes the session has left, read when the part is returned: the end
/// time the runner gave the session, less the clock. The session reads part 1, the model holds its
/// next answer back 7 seconds (`delay_ms`), and part 2 says fewer minutes, in tenths, than part 1.
/// Its control: a tool that worked out the minutes once, when it cut the answer, would give both
/// parts the same figure, which fails here. The real clock stands in for a fake one: no fake clock
/// reaches omp's process, and 7 seconds is more than a tenth of a minute, so the figure always
/// falls. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn each_part_says_how_many_minutes_the_session_has_left() -> Result<()> {
    let pointer = listed_pointer(WINDOWS[0], 1);
    let answer = long_resolve_answer(&pointer, "FIXTURE-clock", LIMIT * 3 / 2)?;
    let steps = vec![
        json!({"tool": "ctx_resolve", "input": {"pointers": [&pointer]}}),
        json!({"tool": "ctx_resolve", "delay_ms": 7000, "input": {"pointers": [&pointer],
            "part": 2, "sha256": sha256_hex(&answer)}}),
        json!({"text": "Read the message."}),
    ];
    let arguments = format!("--json resolve -- {pointer}");
    let ends_at = ends_in(30)?;
    let run = run_scripted_with(
        "live-minutes-left",
        steps,
        &[("answer".to_owned(), answer.clone())],
        &[("CTX_SESSION_ENDS_AT", &ends_at)],
        |calls, _, files| {
            answering_cli(
                calls,
                &[(arguments, files.join("answer"))],
                "echo \"no answer for: $*\" >&2; exit 9",
            )
        },
    )?;
    let parts = the_parts_are_the_answer(&run.results, &[0, 1], &pointer, &answer)?;
    let (Some(first), Some(second)) = (parts.first(), parts.get(1)) else {
        bail!("the answer came in fewer than 2 parts");
    };
    let (first, second) = (minutes_left(first)?, minutes_left(second)?);
    // omp takes a while to start, longer on a loaded machine, so part 1 comes some way into the 30
    // minutes.
    ensure!(
        (25.0..=30.0).contains(&first),
        "part 1 says {first} minutes left of a session ending 30 minutes after it started"
    );
    ensure!(
        second < first,
        "part 2, returned 7 seconds after part 1, says {second} minutes left, not fewer than part \
         1's {first}"
    );
    Ok(())
}

/// The window the next two sessions are handed: a short message, then a long one.
const TWO: &str = FIRST_PENDING;

/// A scripted session in window [`TWO`] whose end time is `minutes` away: it reads the short
/// message whole, then the long one's part 1, then `more` (part 2, or nothing), and ends with
/// `result`, its window-result line.
fn run_against_the_clock(
    label: &str,
    minutes: u64,
    more: Option<Value>,
    result: &Value,
) -> Result<(ScriptedRun, String, String)> {
    let (short, long) = (listed_pointer(TWO, 1), listed_pointer(TWO, 2));
    let short_answer = long_resolve_answer(&short, "FIXTURE-short", 2000)?;
    let long_answer = long_resolve_answer(&long, "FIXTURE-long", LIMIT * 3 / 2)?;
    let mut steps = vec![
        json!({"tool": "ctx_resolve", "input": {"pointers": [&short]}}),
        json!({"tool": "ctx_resolve", "input": {"pointers": [&long]}}),
    ];
    steps.extend(more);
    steps.push(json!({"text": format!("Handled the window.\n\nwindow-result {result}")}));
    let table = [
        (format!("--json resolve -- {short}"), "short"),
        (format!("--json resolve -- {long}"), "long"),
    ];
    let ends_at = ends_in(minutes)?;
    let run = run_scripted_with(
        label,
        steps,
        &[
            ("short".to_owned(), short_answer),
            ("long".to_owned(), long_answer.clone()),
        ],
        &[("CTX_SESSION_ENDS_AT", &ends_at)],
        |calls, _, files| {
            let table: Vec<(String, std::path::PathBuf)> = table
                .into_iter()
                .map(|(arguments, file)| (arguments, files.join(file)))
                .collect();
            answering_cli(calls, &table, "echo \"no answer for: $*\" >&2; exit 9")
        },
    )?;
    Ok((run, short, long_answer))
}

/// How the runner ends after `run`, the session of window [`TWO`] and its two listed messages.
fn after(run: &ScriptedRun) -> Result<crate::outcome::Verdict> {
    verdict(
        &[Attempt {
            status: 0,
            events: &run.end.stdout,
        }],
        &Around {
            pending: &[&pending_answer(&[(TWO, 2)])],
            ..Around::default()
        },
    )
}

/// A session whose part 1 says fewer minutes are left than the skill's threshold stops reading
/// parts: it gives the long message no disposition, names it, and ends with its result line, which
/// gives the short message its disposition. omp exits 0, the runner writes the short message's
/// ledger line, and the window waits for the long one alone. Had the session read on until its time
/// limit stopped it, it would have ended without a result line, and the runner would have written
/// no line for the short message either. The model is scripted, so the stop is too; what this shows
/// is that part 1 tells the session it is under the threshold, and that its other dispositions land
/// when it stops. Its control is the next test, where the same session has time to read every part.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_session_short_of_time_stops_reading_parts_and_its_other_dispositions_land() -> Result<()> {
    let threshold = threshold_minutes()?;
    let short = listed_pointer(TWO, 1);
    let result = json!({"windows": [{"window": TWO, "dispositions": [
        {"reason": "nothing-new", "pointers": [&short]}
    ]}]});
    let (run, _, long_answer) = run_against_the_clock("live-short-of-time", 3, None, &result)?;
    let part = part_of(&run.results, 1)?;
    ensure!(
        part.get("sha256") == Some(&json!(sha256_hex(&long_answer))),
        "step 1 returned no part of the long message"
    );
    let left = minutes_left(&part)?;
    ensure!(
        left < threshold,
        "part 1 says {left} minutes left of a session ending 3 minutes after it started, not \
         fewer than the skill's {threshold}"
    );
    ensure!(run.end.status.success(), "omp exited {}", run.end.status);
    let ended = after(&run)?;
    let ledger = ended.ledger.get(TWO).cloned().unwrap_or_default();
    ensure!(
        ledger.contains(&short)
            && ledger.lines().count() == 1
            && ended.moves.is_empty()
            && ended.stderr.contains(&format!(
                "run-cycle: window {TWO}: 1 of its 2 listed messages have no disposition"
            )),
        "the short message's disposition did not land with the window waiting for the long one: \
         ledger {ledger:?}, moves {:?}, {}",
        ended.moves,
        ended.stderr
    );
    Ok(())
}

/// The control of the test above: the same session, with 40 minutes left, more than the skill's
/// threshold, reads every part of the long message, gives both messages their dispositions, and the
/// runner writes both ledger lines and passes the window.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_session_with_time_left_reads_every_part_and_passes_its_window() -> Result<()> {
    let threshold = threshold_minutes()?;
    let (short, long) = (listed_pointer(TWO, 1), listed_pointer(TWO, 2));
    let answer = long_resolve_answer(&long, "FIXTURE-long", LIMIT * 3 / 2)?;
    let result = json!({"windows": [{"window": TWO, "dispositions": [
        {"reason": "nothing-new", "pointers": [&short]},
        {"reason": "not-a-record", "pointers": [&long]}
    ]}]});
    let more = json!({"tool": "ctx_resolve", "input": {"pointers": [&long], "part": 2,
        "sha256": sha256_hex(&answer)}});
    let (run, _, long_answer) = run_against_the_clock("live-time-left", 40, Some(more), &result)?;
    let parts = the_parts_are_the_answer(&run.results, &[1, 2], &long, &long_answer)?;
    for part in &parts {
        let left = minutes_left(part)?;
        ensure!(
            left >= threshold,
            "a part says {left} minutes left of a session ending 40 minutes after it started, \
             fewer than the skill's {threshold}"
        );
    }
    let ended = after(&run)?;
    let ledger = ended.ledger.get(TWO).cloned().unwrap_or_default();
    ensure!(
        ended.status.success()
            && ended.moves == [format!("marker advance {TWO} (ledger 2)")]
            && ledger.contains(&short)
            && ledger.contains(&long),
        "the window whose long message the session read whole did not pass: ledger {ledger:?}, \
         moves {:?}, {}",
        ended.moves,
        ended.stderr
    );
    Ok(())
}
