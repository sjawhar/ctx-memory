//! How many minutes the session has left, and how many a session of its kind needs after its last
//! read, which each part of a long answer says (`minutes_left`, `stop_at_minutes`), from what the
//! runner gives the session (`CTX_SESSION_ENDS_AT`, `CTX_SESSION_STOP_AT_MINUTES`, `start_session`
//! in `runner/lib/sessions.sh`); and the refusal of a part asked for when fewer minutes are left
//! than the session needs, so it ends with its result line and the dispositions it gave the
//! window's other messages land. A session stopped at its time limit ends without its result line,
//! and the runner then records none of its dispositions.

use super::*;
use crate::outcome::pending_answer;

/// The clock, in seconds since the epoch.
fn epoch_seconds() -> Result<f64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs_f64())
}

/// The end time `minutes` from now, as `start_session` writes one: a whole second since the epoch.
fn ends_in(minutes: u64) -> Result<u64> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    Ok(now.as_secs() + minutes * 60)
}

/// What a session was given and when it ran: its end time, its stop threshold, and the clock read
/// before it started and after it ended.
struct Clock {
    ends_at: u64,
    stop: f64,
    before: f64,
    after: f64,
}

impl Clock {
    /// `left`, minutes the tool said were left, checked against the end time and the clock read
    /// before and after the session: the tool reads the clock between the two and floors the
    /// minutes to tenths, so they are at most the end less `before`, and at least the end less
    /// `after`, less a tenth.
    fn check(&self, left: f64) -> Result<f64> {
        let end = f64::from(u32::try_from(self.ends_at)?);
        let (most, least) = ((end - self.before) / 60.0, (end - self.after) / 60.0 - 0.1);
        ensure!(
            least <= left && left <= most,
            "the tool said {left} minutes left, not between {least:.2} and {most:.2}, the minutes \
             from the session's end back to the clock read after and before it"
        );
        Ok(left)
    }

    /// The minutes left that part `part` says, checked as [`Clock::check`] does, after checking
    /// that it says the stop threshold the session was given.
    fn part(&self, part: &Value) -> Result<f64> {
        ensure!(
            part.get("stop_at_minutes").and_then(Value::as_f64) == Some(self.stop),
            "the part says a stop threshold of {:?}, not the {} minutes the session was given",
            part.get("stop_at_minutes"),
            self.stop
        );
        let left = part
            .get("minutes_left")
            .and_then(Value::as_f64)
            .with_context(|| {
                format!(
                    "the part names no minutes left: {:?}",
                    part.get("minutes_left")
                )
            })?;
        self.check(left)
    }

    /// The minutes left that the tool's refusal of step `step` names, checked as
    /// [`Clock::check`] does, after checking that the step was refused for lack of time, with the
    /// session's threshold and none of the message.
    fn refused(&self, results: &[(String, bool, String)], step: usize) -> Result<f64> {
        self.check(refused_left(results, step, self.stop)?)
    }
}

/// The minutes left that the tool's refusal of step `step` names, after checking that the step was
/// refused for lack of time, under the threshold `threshold`, with none of the message.
fn refused_left(results: &[(String, bool, String)], step: usize, threshold: f64) -> Result<f64> {
    let (error, text) = step_result(results, step)?;
    let advice = format!(
        " minutes left, under this session's {threshold}: stop reading this message's parts, give \
         it no disposition unless you have read every part of one answer (one sha256) and written \
         all its records, name it in your report, and end with your result line."
    );
    let left = text
        .strip_suffix(&advice)
        .and_then(|left| left.parse().ok());
    let (true, Some(left), false) = (error, left, text.contains("FIXTURE")) else {
        bail!("step {step} was not refused for lack of time: {error}, {text:?}");
    };
    ensure!(
        left < threshold,
        "step {step} was refused with {left} minutes left, not under the session's {threshold}"
    );
    Ok(left)
}

/// Each part says how many minutes the session has left, read when the part is returned: the end
/// time the runner gave the session, less the clock, and the stop threshold it gave it. The session
/// reads part 1, the model holds its next answer back 7 seconds (`delay_ms`), and part 2 says fewer
/// minutes, in tenths, than part 1; each lies between the minutes left at the session's start and at
/// its end. Its control: a tool that read the clock once, when it loaded or cut the answer, gives
/// both parts the same figure, which fails here (shown with the clock frozen at load). The real
/// clock stands in for a fake one: no fake clock reaches omp's process, and 7 seconds is more than a
/// tenth of a minute, so the figure always falls. No model is called.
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
    let before = epoch_seconds()?;
    let run = run_scripted_with(
        "live-minutes-left",
        steps,
        &[("answer".to_owned(), answer.clone())],
        &[
            ("CTX_SESSION_ENDS_AT", &ends_at.to_string()),
            ("CTX_SESSION_STOP_AT_MINUTES", "25"),
        ],
        |calls, _, files| {
            answering_cli(
                calls,
                &[(arguments, files.join("answer"))],
                "echo \"no answer for: $*\" >&2; exit 9",
            )
        },
    )?;
    let clock = Clock {
        ends_at,
        stop: 25.0,
        before,
        after: epoch_seconds()?,
    };
    let parts = the_parts_are_the_answer(&run.results, &[0, 1], &pointer, &answer)?;
    let (Some(first), Some(second)) = (parts.first(), parts.get(1)) else {
        bail!("the answer came in fewer than 2 parts");
    };
    let (first, second) = (clock.part(first)?, clock.part(second)?);
    ensure!(
        second < first,
        "part 2, returned 7 seconds after part 1, says {second} minutes left, not fewer than part \
         1's {first}"
    );
    Ok(())
}

/// The window the next sessions are handed: a short message, then a long one.
const TWO: &str = FIRST_PENDING;

/// How a session of window [`TWO`] went, and its clock.
struct AgainstTheClock {
    run: ScriptedRun,
    long_answer: String,
    clock: Clock,
}

/// A scripted session in window [`TWO`] whose end time is `minutes` away and whose stop threshold
/// is `stop`: it reads the short message whole, then the long one's part 1, then each step of
/// `more`, and ends with `result`, its window-result line.
fn run_against_the_clock(
    label: &str,
    (minutes, stop): (u64, f64),
    more: Vec<Value>,
    result: &Value,
) -> Result<AgainstTheClock> {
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
    let before = epoch_seconds()?;
    let run = run_scripted_with(
        label,
        steps,
        &[
            ("short".to_owned(), short_answer),
            ("long".to_owned(), long_answer.clone()),
        ],
        &[
            ("CTX_SESSION_ENDS_AT", &ends_at.to_string()),
            ("CTX_SESSION_STOP_AT_MINUTES", &stop.to_string()),
        ],
        |calls, _, files| {
            let table: Vec<(String, std::path::PathBuf)> = table
                .into_iter()
                .map(|(arguments, file)| (arguments, files.join(file)))
                .collect();
            answering_cli(calls, &table, "echo \"no answer for: $*\" >&2; exit 9")
        },
    )?;
    Ok(AgainstTheClock {
        run,
        long_answer,
        clock: Clock {
            ends_at,
            stop,
            before,
            after: epoch_seconds()?,
        },
    })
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

/// The session ended with its result line, giving the short message its disposition and the long
/// one none: omp exited 0, the runner wrote the short message's ledger line, and the window waits
/// for the long one alone.
fn the_other_disposition_lands(run: &ScriptedRun) -> Result<()> {
    let short = listed_pointer(TWO, 1);
    ensure!(run.end.status.success(), "omp exited {}", run.end.status);
    let ended = after(run)?;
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

/// The window-result line that gives the short message of [`TWO`] its disposition and the long one
/// none.
fn short_only() -> Value {
    json!({"windows": [{"window": TWO, "dispositions": [
        {"reason": "nothing-new", "pointers": [listed_pointer(TWO, 1)]}
    ]}]})
}

/// A session given 3 minutes, and a stop threshold of 25, asks for the long message after the
/// short one: its answer is over the limit, and the tool refuses part 1, naming the minutes left,
/// under 25, and saying to stop reading the message's parts, give it no disposition, name it and
/// end with the result line. The session does: its result line gives the short message its
/// disposition, and that lands. Its control is the test after next, where the same session has time
/// to read every part.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn part_1_is_refused_when_too_little_time_is_left_and_the_other_dispositions_land() -> Result<()> {
    let session = run_against_the_clock("live-short-of-time", (3, 25.0), vec![], &short_only())?;
    session.clock.refused(&session.run.results, 1)?;
    the_other_disposition_lands(&session.run)
}

/// The second a test clock starts at in [`a_later_part_and_a_part_read_again_are_refused_once_too_little_time_is_left`].
const CLOCK_START: u64 = 1_797_480_000;

/// The flow the skill sets, on a test clock (`CTX_SESSION_CLOCK_FILE`, which the runner never
/// sets): the session reads the short message, then part 1 of the long one at minute 0 of its 10
/// (a threshold of 8), which says 10 minutes are left; then it works another message, whose `ctx`
/// moves the clock 3 minutes on, as long work on other messages does; then part 2, asked for next,
/// is refused with 7 minutes left, and so is part 1, read again. The session ends with its result
/// line, which gives the short message its disposition, and that lands. Nothing here depends on
/// how long omp takes to start. Its control is the next test, where every part is served.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_later_part_and_a_part_read_again_are_refused_once_too_little_time_is_left() -> Result<()> {
    let (short, long) = (listed_pointer(TWO, 1), listed_pointer(TWO, 2));
    let other = "echo:C0EXAMPLE01/other-work";
    let short_answer = long_resolve_answer(&short, "FIXTURE-short", 2000)?;
    let long_answer = long_resolve_answer(&long, "FIXTURE-long", LIMIT * 3 / 2)?;
    let other_answer = long_resolve_answer(other, "FIXTURE-other", 2000)?;
    let sha256 = sha256_hex(&long_answer);
    let resolve = |input: Value| json!({"tool": "ctx_resolve", "input": input});
    let steps = vec![
        resolve(json!({"pointers": [&short]})),
        resolve(json!({"pointers": [&long]})),
        resolve(json!({"pointers": [other]})),
        resolve(json!({"pointers": [&long], "part": 2, "sha256": &sha256})),
        resolve(json!({"pointers": [&long], "part": 1, "sha256": &sha256})),
        json!({"text": format!("Handled the window.\n\nwindow-result {}", short_only())}),
    ];
    let clock_dir = scratch("live-test-clock")?;
    let clock = clock_dir.join("clock");
    let run = (|| {
        std::fs::write(&clock, CLOCK_START.to_string())?;
        let table = [
            (format!("--json resolve -- {short}"), "short"),
            (format!("--json resolve -- {long}"), "long"),
        ];
        let moves_the_clock = format!(
            "echo {} > '{}'; exec cat",
            CLOCK_START + 180,
            clock.display()
        );
        run_scripted_with(
            "live-test-clock-run",
            steps,
            &[
                ("short".to_owned(), short_answer),
                ("long".to_owned(), long_answer.clone()),
                ("other".to_owned(), other_answer),
            ],
            &[
                ("CTX_SESSION_ENDS_AT", &(CLOCK_START + 600).to_string()),
                ("CTX_SESSION_STOP_AT_MINUTES", "8"),
                ("CTX_SESSION_CLOCK_FILE", &clock.display().to_string()),
            ],
            |calls, _, files| {
                let table: Vec<(String, std::path::PathBuf)> = table
                    .into_iter()
                    .map(|(arguments, file)| (arguments, files.join(file)))
                    .collect();
                // Any other resolve is the other message's: it answers after moving the clock on.
                answering_cli(
                    calls,
                    &table,
                    &format!("{moves_the_clock} '{}'", files.join("other").display()),
                )
            },
        )
    })();
    remove_scratch(&clock_dir)?;
    let run = run?;
    let part = part_of(&run.results, 1)?;
    ensure!(
        part.get("sha256") == Some(&json!(sha256))
            && part.get("minutes_left").and_then(Value::as_f64) == Some(10.0)
            && part.get("stop_at_minutes").and_then(Value::as_f64) == Some(8.0),
        "part 1 was not served at 10 minutes left with a threshold of 8: {:?} {:?}",
        part.get("minutes_left"),
        part.get("stop_at_minutes")
    );
    let (error, _) = step_result(&run.results, 2)?;
    ensure!(!error, "the other message's read failed");
    for step in [3, 4] {
        let left = refused_left(&run.results, step, 8.0)?;
        ensure!(
            (left - 7.0).abs() < f64::EPSILON,
            "step {step} was refused with {left} minutes left, not the 7 the test clock leaves"
        );
    }
    the_other_disposition_lands(&run)
}

/// The control of the tests above: the same session, given 40 minutes and a threshold of 25, reads
/// every part of the long message, each saying more minutes left than its threshold, gives both
/// messages their dispositions, and the runner writes both ledger lines and passes the window.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_session_with_time_left_reads_every_part_and_passes_its_window() -> Result<()> {
    let (short, long) = (listed_pointer(TWO, 1), listed_pointer(TWO, 2));
    let answer = long_resolve_answer(&long, "FIXTURE-long", LIMIT * 3 / 2)?;
    let result = json!({"windows": [{"window": TWO, "dispositions": [
        {"reason": "nothing-new", "pointers": [&short]},
        {"reason": "not-a-record", "pointers": [&long]}
    ]}]});
    let more = vec![
        json!({"tool": "ctx_resolve", "input": {"pointers": [&long], "part": 2,
        "sha256": sha256_hex(&answer)}}),
    ];
    let session = run_against_the_clock("live-time-left", (40, 25.0), more, &result)?;
    let parts =
        the_parts_are_the_answer(&session.run.results, &[1, 2], &long, &session.long_answer)?;
    for part in &parts {
        let left = session.clock.part(part)?;
        ensure!(
            left >= 25.0,
            "a part says {left} minutes left, under its threshold of 25"
        );
    }
    let ended = after(&session.run)?;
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
