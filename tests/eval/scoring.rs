//! `scripts/eval score`: what the scorer reads from a case's expect.txt and a run's end state,
//! the verdict and reasons it prints, and the run.json and end.jsonl shapes it refuses.

use std::fmt::Write as _;
use std::fs;
use std::process::Output;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::judge::CLAIM;
use super::{eval, some_line_names, support, text, verdict_holds};

/// A replay's run.json as evals/run-case.sh writes it: the runner exited `exit` after it finished
/// its one thread, the case requested `requested`, and the server refused a write for a link to
/// each record of `gaps`.
pub(super) fn replay_run(exit: i32, requested: &[&str], gaps: &[&str]) -> Value {
    json!({"engine": "replay", "exit": exit, "started": 0, "ended": 0, "left": null, "threads": 1,
           "requested": requested, "gaps": gaps, "assigned": 1, "undone": []})
}

/// One scored run: a case whose expect.txt is `expect` and a run directory holding `end` and a
/// replay's run.json whose runner exited `exit` after it finished its one thread; answers
/// `scripts/eval score`'s output.
fn score(label: &str, expect: &str, end: &[Value], exit: i32) -> Result<Output> {
    let run = replay_run(exit, &["echo:C1/100"], &[]);
    score_files(label, expect, end, &run, None)
}

/// One scored run of a case whose expect.txt is `expect`, whose end.jsonl holds `end` and whose
/// judge.jsonl holds `judged`; answers `scripts/eval score`'s output.
fn score_judged(label: &str, expect: &str, end: &[Value], judged: &[Value]) -> Result<Output> {
    let run = replay_run(0, &["echo:C0EXAMPLE01/100"], &[]);
    score_files(label, expect, end, &run, Some(judged))
}

/// `scripts/eval score` of a case whose expect.txt is `expect` and a run directory whose
/// end.jsonl holds `end`, whose run.json is `run` and, when `judged` is given, whose judge.jsonl
/// holds `judged`.
fn score_files(
    label: &str,
    expect: &str,
    end: &[Value],
    run: &Value,
    judged: Option<&[Value]>,
) -> Result<Output> {
    let root = support::scratch(label)?;
    let case = root.join("case");
    let run_dir = root.join("run");
    fs::create_dir_all(&case)?;
    fs::create_dir_all(&run_dir)?;
    fs::write(case.join("expect.txt"), expect)?;
    fs::write(run_dir.join("end.jsonl"), json_lines(end))?;
    if let Some(judged) = judged {
        fs::write(run_dir.join("judge.jsonl"), json_lines(judged))?;
    }
    fs::write(run_dir.join("run.json"), run.to_string())?;
    Ok(eval(&root, &root)
        .args(["score", "--case"])
        .arg(&case)
        .arg("--run")
        .arg(&run_dir)
        .output()?)
}

/// `values` as JSON lines, one a line.
fn json_lines(values: &[Value]) -> String {
    values.iter().fold(String::new(), |mut lines, value| {
        let _ = writeln!(lines, "{value}");
        lines
    })
}

/// An end.jsonl line of a record the case's tree held, as evals/run-case.sh writes one.
fn record(path: &str, changed: bool, frontmatter: &Value, cites: &[&str]) -> Value {
    json!({"path": path, "exists": true, "changed": changed, "added": false,
           "frontmatter": frontmatter, "cites": cites, "text": ""})
}

/// A new record of a run, as evals/run-case.sh writes one, with `status` and `text`.
pub(super) fn new_record(path: &str, status: &str, text: &str) -> Value {
    json!({"path": path, "exists": true, "changed": true, "added": true,
           "frontmatter": {"status": status}, "cites": [], "text": text})
}

/// The judge's verdict on `path` and [`CLAIM`].
fn verdict(path: &str, verdict: &str) -> Value {
    json!({"path": path, "claim": CLAIM, "verdict": verdict, "reason": "Said so.", "cost": 0.001,
           "calls": 1, "cached": false})
}

/// A write the server refused for a link to a record the case holds no file for is named first in
/// a failing run's reasons, so a reader sees the fixture's limit beside what did not hold; the
/// outcome is the expectations', as any other run's.
#[test]
fn a_refused_write_is_named_in_the_runs_reasons() -> Result<()> {
    let end = [record(
        "questions/q.md",
        true,
        &json!({"status": "open"}),
        &[],
    )];
    let run = replay_run(0, &["echo:C1/100"], &["questions/q.md"]);
    let output = score_files(
        "eval-gap-reason",
        "questions/q.md\tstatus\tanswered\n",
        &end,
        &run,
        None,
    )?;
    // The refusal first, with its count and record, then the expectation that failed, counted
    // behind `(and 1 more)`; 0 of 1 expectations met.
    verdict_holds(
        &text(&output),
        "fail",
        &["questions/q.md", "(and 1 more)"],
        &["1", "0", "1"],
    )?;
    Ok(())
}

#[test]
fn the_scorer_passes_a_matching_end_state_and_fails_one_field_off() -> Result<()> {
    let expect = "questions/q.md\tstatus\tanswered\nquestions/q.md\tcites\techo:C1/101\n";
    let matching = score(
        "eval-score-match",
        expect,
        &[record(
            "questions/q.md",
            true,
            &json!({"status": "answered"}),
            &["echo:C1/100", "echo:C1/101"],
        )],
        0,
    )?;
    assert_eq!(
        String::from_utf8(matching.stdout)?,
        "pass\t2 of 2 expectations met\n"
    );
    let off = score(
        "eval-score-off",
        expect,
        &[record(
            "questions/q.md",
            true,
            &json!({"status": "open"}),
            &["echo:C1/100", "echo:C1/101"],
        )],
        0,
    )?;
    verdict_holds(
        &String::from_utf8(off.stdout)?,
        "fail",
        &["questions/q.md", "status", "answered", "open"],
        &["1", "2"],
    )?;
    Ok(())
}

/// A fail reason holds the end state's own value, which the model wrote and which can quote an
/// outside message: the scorer prints it on one line, so a line break in it cannot split the
/// eval's line, and a summary line inside it cannot pass for one of the eval's own.
#[test]
fn a_value_with_a_line_break_cannot_fake_a_summary_line() -> Result<()> {
    let faked =
        "eval: 9 cases, k=3: pass^k 1.000 (95% interval 0.664–1.000), per-run pass rate 1.000";
    let output = score(
        "eval-score-line-break",
        "questions/q.md\tstatus\tanswered\n",
        &[record(
            "questions/q.md",
            true,
            &json!({"status": format!("open\n{faked}")}),
            &[],
        )],
        0,
    )?;
    let printed = String::from_utf8(output.stdout)?;
    // The whole line: this test proves a line break in a value cannot split it, so its exact text
    // is the point.
    assert_eq!(
        printed,
        format!("fail\tquestions/q.md status: want answered, got open {faked}; 0 of 1 expectations met\n")
    );
    assert_eq!(printed.lines().count(), 1, "{printed}");
    // A reader finds the cases line by its prefix, and the record's own text must not add one.
    assert_eq!(
        printed
            .lines()
            .filter(|line| line.starts_with("eval: 9 cases, "))
            .count(),
        0,
        "{printed}"
    );
    Ok(())
}

#[test]
fn each_field_kind_holds_or_says_what_the_end_state_holds() -> Result<()> {
    let end = [
        record(
            "questions/q.md",
            false,
            &json!({"status": "open", "waiting_on": ["Ada", "Bo"], "owner": "unassigned"}),
            &["echo:C1/100"],
        ),
        json!({"path": "commitments/gone.md", "exists": false, "changed": true, "added": false,
               "frontmatter": {}, "cites": [], "text": ""}),
    ];
    // Each line, the scorer's outcome and the path, field, wanted value and value held it names;
    // a pass met 1 of 1 expectations and a fail 0 of 1.
    let cases: [(&str, &str, &[&str]); 11] = [
        ("questions/q.md\tchanged\tno\n", "pass", &[]),
        (
            "questions/q.md\tchanged\tyes\n",
            "fail",
            &["questions/q.md", "changed", "yes", "no"],
        ),
        ("commitments/gone.md\texists\tno\n", "pass", &[]),
        ("questions/q.md\twaiting_on\tBo\n", "pass", &[]),
        (
            "questions/q.md\twaiting_on\tCy\n",
            "fail",
            &["questions/q.md", "waiting_on", "Cy", "Ada, Bo"],
        ),
        ("questions/q.md\tstatus\tanswered|open\n", "pass", &[]),
        ("questions/q.md\towner_note\t(none)\n", "pass", &[]),
        (
            "questions/q.md\towner\t(none)\n",
            "fail",
            &["questions/q.md", "owner", "(none)", "unassigned"],
        ),
        (
            "questions/q.md\t!status\topen\n",
            "fail",
            &["questions/q.md", "!status", "open", "open"],
        ),
        ("questions/q.md\t!cites\techo:C1/101\n", "pass", &[]),
        (
            "questions/q.md\tcites\techo:C1/101\n",
            "fail",
            &["questions/q.md", "cites", "echo:C1/101", "echo:C1/100"],
        ),
    ];
    for (n, (expect, outcome, names)) in cases.iter().enumerate() {
        let output = score(&format!("eval-score-field-{n}"), expect, &end, 0)?;
        let met = if *outcome == "pass" { "1" } else { "0" };
        verdict_holds(
            &String::from_utf8(output.stdout)?,
            outcome,
            names,
            &[met, "1"],
        )
        .with_context(|| format!("{expect:?}"))?;
    }
    Ok(())
}

#[test]
fn a_glob_names_one_changed_record_for_all_its_lines() -> Result<()> {
    let expect = "commitments/*\tcites\techo:A/1\ncommitments/*\towner\tAda\n";
    let split = [
        record(
            "commitments/a.md",
            true,
            &json!({"owner": "Bo"}),
            &["echo:A/1"],
        ),
        record("commitments/b.md", true, &json!({"owner": "Ada"}), &[]),
        record(
            "commitments/c.md",
            false,
            &json!({"owner": "Ada"}),
            &["echo:A/1"],
        ),
    ];
    let output = score("eval-score-glob-split", expect, &split, 0)?;
    verdict_holds(
        &String::from_utf8(output.stdout)?,
        "fail",
        &[
            "commitments/*",
            "cites",
            "echo:A/1",
            "owner",
            "Ada",
            "commitments/a.md",
            "commitments/b.md",
        ],
        &["0", "2"],
    )
    .context("two records that each hold one line, and an unchanged one that holds both, are not one changed record")?;
    let whole = [record(
        "commitments/b.md",
        true,
        &json!({"owner": "Ada"}),
        &["echo:A/1"],
    )];
    let output = score("eval-score-glob-whole", expect, &whole, 0)?;
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "pass\t2 of 2 expectations met\n"
    );
    let negated = score(
        "eval-score-glob-negated",
        "**\t!cites\techo:A/1\n",
        &whole,
        0,
    )?;
    verdict_holds(
        &String::from_utf8(negated.stdout)?,
        "fail",
        &["**", "!cites", "echo:A/1", "commitments/b.md"],
        &["0", "1"],
    )?;
    // `*` stays within one segment: a record under commitments/ is not a top-level path.
    let segment = score(
        "eval-score-glob-segment",
        "*\t!cites\techo:A/1\n",
        &whole,
        0,
    )?;
    assert_eq!(
        String::from_utf8(segment.stdout)?,
        "pass\t1 of 1 expectations met\n"
    );
    Ok(())
}

/// A group that asks for a new record says `added yes`: a record the case's tree held, which the
/// run only changed, does not meet it, and a record the run created does.
#[test]
fn added_tells_a_new_record_from_a_changed_one() -> Result<()> {
    let expect = "questions/*\tadded\tyes\nquestions/*\tcites\techo:G/4\n";
    let entry = |path: &str, added: bool| {
        json!({"path": path, "exists": true, "changed": true, "added": added,
               "frontmatter": {"status": "open"}, "cites": ["echo:G/4"], "text": ""})
    };
    let changed = entry("questions/old.md", false);
    let output = score(
        "eval-score-added-changed",
        expect,
        std::slice::from_ref(&changed),
        0,
    )?;
    verdict_holds(
        &String::from_utf8(output.stdout)?,
        "fail",
        &[
            "questions/*",
            "added",
            "yes",
            "cites",
            "echo:G/4",
            "questions/old.md",
        ],
        &["0", "2"],
    )?;
    let created = entry("questions/new.md", true);
    let output = score("eval-score-added-new", expect, &[changed, created], 0)?;
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "pass\t2 of 2 expectations met\n"
    );
    Ok(())
}

#[test]
fn a_runner_that_failed_fails_the_run_and_a_bad_line_has_no_verdict() -> Result<()> {
    let end = [record(
        "questions/q.md",
        false,
        &json!({"status": "open"}),
        &[],
    )];
    let output = score("eval-score-exit", "questions/q.md\tchanged\tno\n", &end, 1)?;
    verdict_holds(
        &String::from_utf8(output.stdout)?,
        "fail",
        &["runner"],
        &["1", "1", "1"],
    )?;
    let bad = score("eval-score-bad", "questions/q.md\tstatus\n", &end, 0)?;
    assert_ne!(bad.status.code(), Some(0), "{}", text(&bad));
    assert!(
        text(&bad).contains("expect.txt line 1 is not <path>"),
        "{}",
        text(&bad)
    );
    // The scorer reads expect.txt by evals/expect.jq: a blank line and a comment are no line, and
    // an error names the line's number in the file. A `!` that names no field, a yes-or-no field
    // with another value (a `!` line would hold by it whatever the end state holds) and an empty
    // alternative are lines it cannot read.
    let skipped = score(
        "eval-score-skipped",
        "# a note\n  \nquestions/q.md\tchanged\tno\n",
        &end,
        0,
    )?;
    assert_eq!(
        String::from_utf8(skipped.stdout)?,
        "pass\t1 of 1 expectations met\n"
    );
    for (n, (expect, want)) in [
        (
            "# a note\nquestions/q.md\tstatus\n",
            "expect.txt line 2 is not <path>",
        ),
        (
            "questions/q.md\t!\topen\n",
            "expect.txt line 1 names no field after its !",
        ),
        (
            "questions/q.md\t!changed\tYes\n",
            "expect.txt line 1: changed is yes or no",
        ),
    ]
    .iter()
    .enumerate()
    {
        let output = score(&format!("eval-score-unreadable-{n}"), expect, &end, 0)?;
        assert_ne!(
            output.status.code(),
            Some(0),
            "{expect:?}: {}",
            text(&output)
        );
        assert!(
            text(&output).contains(want),
            "{expect:?}: {}",
            text(&output)
        );
    }
    Ok(())
}

/// An expected path is one as ctx's diff names a record: relative to the tree's root, with no
/// empty, `.` or `..` part and no trailing `/`. A `changed` or `added` line looks its path up in
/// the diff by its exact text, so `./questions/q.md\tchanged\tno` would hold whatever the run did to
/// `questions/q.md`; each such path is a line the scorer cannot read. So is a line holding a
/// carriage return, as a file saved with CRLF line ends gives: `open\r` would equal no value.
#[test]
fn an_expected_path_ctx_would_not_name_or_a_carriage_return_is_refused() -> Result<()> {
    let end = [record(
        "questions/q.md",
        true,
        &json!({"status": "open"}),
        &[],
    )];
    for (n, (expect, want)) in [
        ("./questions/q.md\tchanged\tno\n", "./questions/q.md"),
        ("questions//q.md\tchanged\tno\n", "questions//q.md"),
        ("/questions/q.md\tchanged\tno\n", "/questions/q.md"),
        ("questions/q.md/\tchanged\tno\n", "questions/q.md/"),
        (
            "questions/../questions/q.md\tadded\tno\n",
            "questions/../questions/q.md",
        ),
        ("questions/q.md\t!status\topen\r\n", "carriage return"),
    ]
    .iter()
    .enumerate()
    {
        let output = score(&format!("eval-score-path-{n}"), expect, &end, 0)?;
        let printed = text(&output);
        assert_ne!(output.status.code(), Some(0), "{expect:?}: {printed}");
        assert!(output.stdout.is_empty(), "{expect:?}: {printed}");
        assert!(
            printed.contains("expect.txt line 1") && printed.contains(want),
            "{expect:?}: {printed}"
        );
    }
    Ok(())
}

/// The scorer reads run.json and end.jsonl as evals/run-case.sh writes them. One that is not has
/// no verdict, rather than one read with a default: a run.json without its engine would skip the
/// threads check, a replay's without the threads it requested would count none undone, and an
/// end.jsonl line without its frontmatter would meet every `!` field line.
#[test]
fn a_run_json_or_end_line_not_as_run_case_writes_it_has_no_verdict() -> Result<()> {
    let expect = "questions/q.md\t!status\tanswered\n";
    let good = record("questions/q.md", false, &json!({"status": "open"}), &[]);
    let run = replay_run(0, &["echo:C1/100"], &[]);
    let control = score_files(
        "eval-shape-control",
        expect,
        std::slice::from_ref(&good),
        &run,
        None,
    )?;
    assert_eq!(
        String::from_utf8(control.stdout)?,
        "pass\t1 of 1 expectations met\n"
    );
    let mut no_engine = run.clone();
    no_engine
        .as_object_mut()
        .context("run.json is an object")?
        .remove("engine");
    let mut assigned_text = run.clone();
    assigned_text
        .as_object_mut()
        .context("run.json is an object")?
        .insert("assigned".to_owned(), json!("1"));
    let mut no_requested = run.clone();
    no_requested
        .as_object_mut()
        .context("run.json is an object")?
        .remove("requested");
    let mut none_requested = run.clone();
    none_requested
        .as_object_mut()
        .context("run.json is an object")?
        .insert("requested".to_owned(), json!([]));
    let mut gaps_text = run.clone();
    gaps_text
        .as_object_mut()
        .context("run.json is an object")?
        .insert("gaps".to_owned(), json!("questions/held.md"));
    let mut no_frontmatter = good.clone();
    no_frontmatter
        .as_object_mut()
        .context("an end.jsonl line is an object")?
        .remove("frontmatter");
    let run_message = ["run.json is not as evals/run-case.sh writes it"];
    let frontmatter_message = ["end.jsonl", "questions/q.md"];
    for (label, end, run, names) in [
        (
            "eval-shape-engine",
            &good,
            &no_engine,
            run_message.as_slice(),
        ),
        (
            "eval-shape-assigned",
            &good,
            &assigned_text,
            run_message.as_slice(),
        ),
        (
            "eval-shape-requested",
            &good,
            &no_requested,
            run_message.as_slice(),
        ),
        ("eval-shape-gaps", &good, &gaps_text, run_message.as_slice()),
        (
            "eval-shape-none-requested",
            &good,
            &none_requested,
            run_message.as_slice(),
        ),
        (
            "eval-shape-frontmatter",
            &no_frontmatter,
            &run,
            frontmatter_message.as_slice(),
        ),
    ] {
        let output = score_files(label, expect, std::slice::from_ref(end), run, None)?;
        assert_ne!(output.status.code(), Some(0), "{label}: {}", text(&output));
        some_line_names(&text(&output), names).context(label)?;
    }
    Ok(())
}

/// A run whose write the fixture refused and whose expectations all hold passes: a refusal can
/// only cost a run that would otherwise pass, so a run that recovered is read as it scored. Its
/// own line names the refusal all the same, so a reader of that line sees the fixture's limit
/// without reading the summary's count.
#[test]
fn a_run_that_recovered_from_a_refusal_passes_and_names_it() -> Result<()> {
    let end = [record(
        "questions/q.md",
        true,
        &json!({"status": "open"}),
        &[],
    )];
    let run = replay_run(0, &["echo:C1/100"], &["questions/q.md"]);
    let output = score_files(
        "eval-gap-recovered",
        "questions/q.md\tstatus\topen\n",
        &end,
        &run,
        None,
    )?;
    // It passes and names the refused write: 1 write, its record, and 1 of 1 expectations met.
    verdict_holds(
        &text(&output),
        "pass",
        &["questions/q.md"],
        &["1", "1", "1"],
    )?;
    // A run with no refusal prints the plain pass line.
    let plain = replay_run(0, &["echo:C1/100"], &[]);
    let output = score_files(
        "eval-gap-none",
        "questions/q.md\tstatus\topen\n",
        &end,
        &plain,
        None,
    )?;
    assert_eq!(text(&output), "pass\t1 of 1 expectations met\n");
    Ok(())
}

/// `contains` names the item a record is about: a new record in the right place, citing the
/// right message, that is about something else does not meet it.
#[test]
fn contains_tells_one_item_from_another_in_the_same_place() -> Result<()> {
    let expect = "questions/*\tadded\tyes\nquestions/*\tcites\techo:G/4\nquestions/*\tcontains\tcall with|meeting with\n";
    let entry = |path: &str, text: &str| {
        json!({"path": path, "exists": true, "changed": true, "added": true,
               "frontmatter": {"status": "open"}, "cites": ["echo:G/4"], "text": text})
    };
    let other = entry("questions/quote.md", "Approve the enterprise quote?");
    let output = score(
        "eval-score-contains-other",
        expect,
        std::slice::from_ref(&other),
        0,
    )?;
    verdict_holds(
        &String::from_utf8(output.stdout)?,
        "fail",
        &[
            "questions/*",
            "added",
            "yes",
            "cites",
            "echo:G/4",
            "contains",
            "call with|meeting with",
            "questions/quote.md",
        ],
        &["0", "3"],
    )?;
    let right = entry(
        "questions/call.md",
        "Can Ada take a Call With the vendor on Friday?",
    );
    let output = score("eval-score-contains-right", expect, &[other, right], 0)?;
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "pass\t3 of 3 expectations met\n"
    );
    let negated = score(
        "eval-score-contains-negated",
        "questions/call.md\t!contains\tno plan arrived\n",
        &[entry("questions/call.md", "No plan arrived yet.")],
        0,
    )?;
    verdict_holds(
        &String::from_utf8(negated.stdout)?,
        "fail",
        &["questions/call.md", "!contains", "no plan arrived"],
        &["0", "1"],
    )?;
    Ok(())
}

#[test]
fn an_empty_expectation_alternative_cannot_pass_a_contains_check() -> Result<()> {
    let end = [json!({
        "path": "questions/q.md", "exists": true, "changed": true, "added": false,
        "frontmatter": {}, "cites": [], "text": "Something unrelated"
    })];
    let output = score(
        "eval-empty-alternative",
        "questions/*\tcontains\tthe required subject|\n",
        &end,
        0,
    )?;
    assert_ne!(output.status.code(), Some(0), "{}", text(&output));
    assert!(
        text(&output).contains("empty alternative"),
        "{}",
        text(&output)
    );
    Ok(())
}

/// The scorer has no verdict for an expect.txt that names no expectation, which every run would
/// pass, or for an expected path that end.jsonl does not name, which a default entry would let
/// `exists no` and a `!` line meet: each is an error, and prints no verdict.
#[test]
fn the_scorer_has_no_verdict_without_expectations_or_an_expected_path() -> Result<()> {
    let end = [record(
        "questions/q.md",
        false,
        &json!({"status": "open"}),
        &[],
    )];
    for (label, expect, want) in [
        ("eval-score-empty", "", "expect.txt names no expectation"),
        (
            "eval-score-comments",
            "# only a note\n\n",
            "expect.txt names no expectation",
        ),
        (
            "eval-score-unnamed",
            "questions/gone.md\texists\tno\nquestions/gone.md\t!status\tanswered\n",
            "the end state does not name questions/gone.md",
        ),
    ] {
        let output = score(label, expect, &end, 0)?;
        let printed = text(&output);
        assert_ne!(output.status.code(), Some(0), "{label}: {printed}");
        assert!(output.stdout.is_empty(), "{label}: a verdict: {printed}");
        assert!(printed.contains(want), "{label}: {printed}");
    }
    Ok(())
}

/// In a glob group, the claim must hold for the record that holds the group's other lines: one
/// record whose status is right and another the judge says asserts the claim are not one record;
/// and the scorer reads a verdict only for a record that holds the group's lexical lines. A `!`
/// glob line with a claim holds when no changed record that matches asserts it, and a verdict the
/// scorer needs but judge.jsonl lacks leaves the run with no verdict.
#[test]
fn a_glob_claim_must_hold_for_the_record_its_group_names() -> Result<()> {
    let expect = format!(
        "questions/*\tadded\tyes\nquestions/*\tstatus\tanswered\nquestions/*\tcontains\tproofs\t{CLAIM}\n"
    );
    let end = [
        new_record("questions/a.md", "answered", "A record of proofs."),
        new_record("questions/b.md", "open", "B record of proofs."),
    ];
    let split = score_judged(
        "eval-judge-glob-split",
        &expect,
        &end,
        &[
            verdict("questions/a.md", "absent"),
            verdict("questions/b.md", "asserts"),
        ],
    )?;
    verdict_holds(
        &String::from_utf8(split.stdout)?,
        "fail",
        &[
            "questions/*",
            "added",
            "yes",
            "status",
            "answered",
            "contains",
            "proofs",
            CLAIM,
            "questions/a.md",
            "questions/b.md",
        ],
        &["0", "3"],
    )?;
    // b fails the group's status line, so its verdict is never read: none is needed for it.
    let whole = score_judged(
        "eval-judge-glob-whole",
        &expect,
        &end,
        &[verdict("questions/a.md", "asserts")],
    )?;
    assert_eq!(text(&whole), "pass\t3 of 3 expectations met\n");
    let none = score_judged(
        "eval-judge-glob-none",
        &format!("questions/*\t!status\tclosed\t{CLAIM}\n"),
        &end,
        &[
            verdict("questions/a.md", "denies"),
            verdict("questions/b.md", "asserts"),
        ],
    )?;
    verdict_holds(
        &String::from_utf8(none.stdout)?,
        "fail",
        &["questions/*", "!status", "closed", CLAIM, "questions/b.md"],
        &["0", "1"],
    )?;
    let unjudged = score_judged(
        "eval-judge-glob-unjudged",
        &expect,
        &end,
        &[verdict("questions/b.md", "asserts")],
    )?;
    assert_ne!(unjudged.status.code(), Some(0), "{}", text(&unjudged));
    some_line_names(&text(&unjudged), &["judge.jsonl", "questions/a.md", CLAIM])?;
    Ok(())
}

/// A claim is the line's fourth column, one sentence taken whole: `|` in it lists no
/// alternatives, and a line whose lexical part fails needs no verdict. An empty claim, a fifth
/// column (as a claim with a tab makes) and the old `claims` field cannot be read.
#[test]
fn a_claim_is_the_fourth_column_taken_whole() -> Result<()> {
    let claim = "Ada or Bo | Cy owns it.";
    let end = [new_record("questions/a.md", "open", "A")];
    let judged = json!({"path": "questions/a.md", "claim": claim, "verdict": "asserts", "reason": "Said so.",
                        "cost": 0.001, "calls": 1, "cached": false});
    let whole = score_judged(
        "eval-judge-whole-claim",
        &format!("questions/a.md\tstatus\topen\t{claim}\n"),
        &end,
        &[judged],
    )?;
    assert_eq!(text(&whole), "pass\t1 of 1 expectations met\n");
    let lexical = score_judged(
        "eval-judge-lexical-claim",
        &format!("questions/a.md\tstatus\tanswered\t{claim}\n"),
        &end,
        &[],
    )?;
    verdict_holds(
        &text(&lexical),
        "fail",
        &["questions/a.md", "status", "answered", "open"],
        &["0", "1"],
    )?;
    for (n, (expect, want)) in [
        (
            "questions/a.md\tstatus\topen\t \n",
            "expect.txt line 1: the claim is empty",
        ),
        (
            "questions/a.md\t!status\topen\tAda\towns it.\n",
            "expect.txt line 1 has a fifth column (a claim holds no tab)",
        ),
        (
            "questions/a.md\tclaims\tAda owns it.\n",
            "expect.txt line 1: claims is no field",
        ),
    ]
    .iter()
    .enumerate()
    {
        let output = score_judged(
            &format!("eval-judge-unreadable-claim-{n}"),
            expect,
            &end,
            &[],
        )?;
        assert_ne!(
            output.status.code(),
            Some(0),
            "{expect:?}: {}",
            text(&output)
        );
        assert!(
            text(&output).contains(want),
            "{expect:?}: {}",
            text(&output)
        );
    }
    Ok(())
}
