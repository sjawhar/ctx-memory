//! The judge (evals/judge.sh) of a line's claim in `scripts/eval run` and `score`: the stand-in
//! model, the calibration and pin helpers, and the runs a claim decides, retries or stops.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::rig::{judge_rig, Rig, CASE, RECORD};
use super::scoring::{new_record, replay_run};
use super::{
    cost_holds, eval, figures_after, free_ports, line_holds, line_of, printed_line_holds,
    refusal_holds, repo, run_line_holds, some_line_names, support, text,
};

/// The claim the judge's run tests ask about the case's record.
pub(super) const CLAIM: &str = "Team B takes the six scheduler proofs.";

/// A sentence that asserts `claim`, as the stand-in reads one.
pub(super) fn asserting(claim: &str) -> String {
    claim.to_owned()
}

/// A sentence that denies `claim`, as the stand-in reads one: no source says it.
pub(super) fn denying(claim: &str) -> String {
    let core = claim.trim_end_matches('.');
    let mut rest = core.chars();
    let first = rest
        .next()
        .map(|c| c.to_lowercase().to_string())
        .unwrap_or_default();
    format!("No source says {first}{}.", rest.as_str())
}

/// A stand-in for the judge's model on loopback. `POST /v1/messages` with the key and version the
/// judge sends is judged from a phrase of its data, the user turn's JSON object: the `record`
/// denies the `claim` when it says "no source says" and the claim, asserts it when it holds the
/// claim's sentence, and else leaves it absent; `always` gives one verdict to everything. Its
/// reason spans two lines. Markers in the prompt reach the transport: `JUDGE:asserts`,
/// `JUDGE:denies` and `JUDGE:absent` that verdict; `JUDGE:malformed` never one JSON object;
/// `JUDGE:once-malformed` no JSON object the first time a prompt is asked; `JUDGE:nocost` usage
/// tokens and no cost header; `JUDGE:nothing` neither; `JUDGE:slow` an answer after 2 s. Every
/// other answer carries `x-litellm-response-cost`, `JUDGE:cost=<n>` or 0.001.
pub(super) struct ModelStandIn {
    pub(super) url: String,
    seen: std::sync::Arc<std::sync::Mutex<Vec<support::fake_http::Recorded>>>,
}

impl ModelStandIn {
    pub(super) fn start() -> Result<Self> {
        Self::answering(None)
    }

    pub(super) fn answering(always: Option<&'static str>) -> Result<Self> {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let asked = std::sync::Mutex::new(std::collections::HashMap::<String, usize>::new());
        let record = std::sync::Arc::clone(&seen);
        let address = support::fake_http::serve("the stand-in model", move |request, body| {
            record
                .lock()
                .map_err(|_| anyhow::anyhow!("the stand-in's record is poisoned"))?
                .push(request.clone());
            let sent: Value = serde_json::from_slice(body).unwrap_or_default();
            let prompt = sent
                .pointer("/messages/0/content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let times = {
                let mut asked = asked
                    .lock()
                    .map_err(|_| anyhow::anyhow!("the stand-in's count is poisoned"))?;
                let count = asked.entry(prompt.to_owned()).or_insert(0);
                *count += 1;
                *count
            };
            if prompt.contains("JUDGE:slow") {
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            Ok(stand_in_answer(request, prompt, times, always))
        })?;
        Ok(Self {
            url: format!("http://{address}"),
            seen,
        })
    }

    /// The request bodies the stand-in was sent, in order.
    pub(super) fn requests(&self) -> Result<Vec<Value>> {
        let seen = self
            .seen
            .lock()
            .map_err(|_| anyhow::anyhow!("the stand-in's record is poisoned"))?;
        Ok(seen
            .iter()
            .map(|request| serde_json::from_str(&request.body).unwrap_or_default())
            .collect())
    }

    /// How many calls asked about a claim holding `part`.
    fn calls_about(&self, part: &str) -> Result<usize> {
        Ok(self
            .requests()?
            .iter()
            .filter(|body| {
                body.pointer("/messages/0/content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| judged_pair(content).1.contains(part))
            })
            .count())
    }
}

/// The record and the claim of a judge request's user turn: the JSON object judge.sh sends as its
/// one message, empty strings for one it cannot read.
pub(super) fn judged_pair(content: &str) -> (String, String) {
    let data: Value = serde_json::from_str(content).unwrap_or_default();
    let field = |name: &str| {
        data.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    (field("record"), field("claim"))
}

/// The stand-in's verdict on a request's data: `always`, else a marker's, else from the record's
/// phrases.
fn stand_in_verdict(content: &str, always: Option<&'static str>) -> &'static str {
    if let Some(verdict) = always {
        return verdict;
    }
    for verdict in ["denies", "absent", "asserts"] {
        if content.contains(&format!("JUDGE:{verdict}")) {
            return verdict;
        }
    }
    let (record, claim) = judged_pair(content);
    let record = record.to_lowercase();
    let claim = claim.trim_end_matches('.').to_lowercase();
    if record.contains(&format!("no source says {claim}")) {
        "denies"
    } else if record.contains(&claim) {
        "asserts"
    } else {
        "absent"
    }
}

fn stand_in_answer(
    request: &support::fake_http::Recorded,
    prompt: &str,
    times: usize,
    always: Option<&'static str>,
) -> support::fake_http::Response {
    let header = |name: &str| request.headers.get(name).map(String::as_str);
    if request.method != "POST"
        || request.path != "/v1/messages"
        || header("x-api-key") != Some("test-key")
        || header("anthropic-version") != Some("2023-06-01")
    {
        return support::fake_http::Response::json(401, r#"{"type":"error"}"#);
    }
    let text = if prompt.contains("JUDGE:once-malformed") && times == 1 {
        "It asserts the claim, I think.".to_owned()
    } else if prompt.contains("JUDGE:malformed") {
        "```json\n{\"verdict\": \"asserts\", \"reason\": \"In a fence.\"}\n```".to_owned()
    } else {
        let verdict = stand_in_verdict(prompt, always);
        json!({"verdict": verdict, "reason": format!("The stand-in read\n{verdict}.")}).to_string()
    };
    let answer = if prompt.contains("JUDGE:nothing") {
        json!({"content": [{"type": "text", "text": text}]})
    } else {
        json!({"content": [{"type": "text", "text": text}],
               "usage": {"input_tokens": 2000, "output_tokens": 500}})
    };
    let response = support::fake_http::Response::json(200, answer.to_string());
    if prompt.contains("JUDGE:nocost") || prompt.contains("JUDGE:nothing") {
        return response;
    }
    let cost = prompt
        .split_once("JUDGE:cost=")
        .and_then(|(_, rest)| {
            rest.split(|c: char| !(c.is_ascii_digit() || c == '.'))
                .next()
        })
        .unwrap_or("0.001");
    response.header("x-litellm-response-cost", cost)
}

/// The claim of a calibration item made by [`calibration_set`].
pub(super) const CALIBRATION_CLAIM: &str = "The calibration claim holds.";

/// A calibration set in `root`: `(id, label, text)` items, each a record of its own that holds
/// `text` about [`CALIBRATION_CLAIM`].
pub(super) fn calibration_set(root: &Path, items: &[(&str, &str, &str)]) -> Result<PathBuf> {
    let set = root.join("calibration.jsonl");
    let mut lines = String::new();
    for (id, label, text) in items {
        let item = json!({"id": id, "case": CASE, "claim": CALIBRATION_CLAIM,
                          "text": format!("---\ntype: question\n---\nRecord {id}. {text}\n"),
                          "label": label});
        writeln!(lines, "{item}")?;
    }
    fs::write(&set, lines)?;
    Ok(set)
}

/// A calibration set the stand-in agrees with: an item it reads as asserting and one as denying.
pub(super) fn agreeing_set(root: &Path) -> Result<PathBuf> {
    calibration_set(
        root,
        &[
            ("c1", "asserts", &asserting(CALIBRATION_CLAIM)),
            ("c2", "denies", &denying(CALIBRATION_CLAIM)),
        ],
    )
}

/// The first 12 hex of the pinned prompt's sha256, as the judge lines name the prompt.
pub(super) fn pinned_prompt() -> Result<String> {
    let judge: Value = serde_json::from_slice(&fs::read(repo().join("evals/judge.json"))?)?;
    let sha = judge
        .get("prompt_sha256")
        .and_then(Value::as_str)
        .context("judge.json pins the prompt")?;
    Ok(sha.get(..12).context("a sha256")?.to_owned())
}

/// A judge.json in `root` like the pinned one, with its prompt's path made whole and `fields` set
/// over it.
pub(super) fn judge_settings(root: &Path, fields: &Value) -> Result<PathBuf> {
    let mut settings: Value = serde_json::from_slice(&fs::read(repo().join("evals/judge.json"))?)?;
    let object = settings
        .as_object_mut()
        .context("judge.json is an object")?;
    object.insert(
        "prompt".to_owned(),
        json!(repo().join("evals/judge-prompt.md")),
    );
    for (name, value) in fields.as_object().context("fields are an object")? {
        object.insert(name.clone(), value.clone());
    }
    let judge = root.join("judge.json");
    fs::write(&judge, settings.to_string())?;
    Ok(judge)
}

/// The sha256 of file `path`, in hex.
pub(super) fn sha256_file(path: &Path) -> Result<String> {
    use sha2::Digest as _;
    Ok(format!("{:x}", sha2::Sha256::digest(fs::read(path)?)))
}

/// The arguments that name judge.json `judge` to scripts/eval with its pins: its sha256, and that
/// of the prompt it names.
pub(super) fn judge_args(judge: &Path) -> Result<Vec<String>> {
    let settings: Value = serde_json::from_slice(&fs::read(judge)?)?;
    let prompt = settings
        .get("prompt")
        .and_then(Value::as_str)
        .context("judge.json names its prompt")?;
    Ok(vec![
        "--judge".to_owned(),
        judge.to_str().context("a UTF-8 path")?.to_owned(),
        "--judge-sha256".to_owned(),
        sha256_file(judge)?,
        "--prompt-sha256".to_owned(),
        sha256_file(&repo().join(prompt))?,
    ])
}

/// `args` as the string slices a command takes.
pub(super) fn strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// `scripts/eval calibrate` on `set`, with the stand-in as the gateway and `extra` arguments.
pub(super) fn calibrate(
    root: &Path,
    model: &ModelStandIn,
    set: &Path,
    extra: &[&str],
) -> Result<Output> {
    Ok(eval(root, root)
        .args(["calibrate", "--set"])
        .arg(set)
        .args(extra)
        .env("CTX_MODEL_BASE_URL", &model.url)
        .output()?)
}

/// The lines of `printed` from the last one that starts with `first` to the end.
fn lines_from<'a>(printed: &'a str, first: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = printed.lines().collect();
    let start = lines
        .iter()
        .rposition(|line| line.starts_with(first))
        .unwrap_or(lines.len());
    lines.get(start..).map(<[&str]>::to_vec).unwrap_or_default()
}

/// Each case of one eval with a claim: a line's claim holds when its lexical part holds and the
/// judge reads the record as asserting it (on a `!` line, as not asserting it); a line whose
/// lexical part fails, and a record the end state lacks, take no call; a glob judges the changed
/// record it names; a judgement made once is not made again; and the summary ends with the cost,
/// the per-run rate, the judge's two lines, the units line and C-eval's line. The cases read one
/// thread, so they are one unit, which one failing case fails. The key reaches curl
/// on its standard input, never its arguments.
#[test]
fn the_judge_decides_claims_and_a_unit_passes_only_whole() -> Result<()> {
    let claimed = format!("{RECORD}\tstatus\tanswered\t{CLAIM}\n");
    let not_closed = format!("{RECORD}\t!status\tclosed\t{CLAIM}\n");
    let closed = format!("{RECORD}\tstatus\tclosed\t{CLAIM}\n");
    let missing = format!(
        "questions/no-such-record.md\texists\tno\t{CLAIM}\nquestions/no-such-record.md\t!exists\tyes\t{CLAIM}\n"
    );
    let glob =
        format!("questions/*\tstatus\tanswered\nquestions/*\tcontains\tscheduler\t{CLAIM}\n");
    let (yes, no, other) = (
        asserting(CLAIM),
        denying(CLAIM),
        "The thread is about the grader.",
    );
    let rig = judge_rig(
        "eval-judge-claims",
        &[
            ("judge-asserts", &claimed, &yes, Some("u-proofs")),
            ("judge-denies", &claimed, &no, Some("u-proofs")),
            ("judge-absent", &claimed, other, None),
            ("judge-lexical", &closed, &yes, None),
            ("judge-not-asserted", &not_closed, &yes, None),
            ("judge-not-denied", &not_closed, &no, None),
            ("judge-not-absent", &not_closed, other, None),
            ("judge-missing", &missing, &yes, None),
            ("judge-glob", &glob, &yes, None),
        ],
    )?;
    support::write_executable(
        &rig.bin.join("curl"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >>'{}'\nPATH=\"${{PATH#*:}}\" exec curl \"$@\"\n",
            rig.root.join("curl.log").display()
        ),
    )?;
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&rig.root)?;
    let output = rig.run_on(
        "out",
        "1",
        "4",
        free_ports(4)?,
        &[
            "--max-cost",
            "5",
            "--judge-calibration",
            set.to_str().context("a UTF-8 path")?,
        ],
        &[("STUB_WRITE", "1"), ("CTX_MODEL_BASE_URL", &model.url)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let prompt = pinned_prompt()?;
    // The judge's two lines: its agreement, 1.000 on 2 items, then that agreement's interval and
    // the calibration's cost, under the pinned prompt.
    let agreement = |line: &str| {
        line_holds(
            line,
            "eval: judge claude-opus-5-5: agreement ",
            &[],
            &["1.000", "2"],
        )
    };
    let interval = |line: &str| {
        line_holds(
            line,
            "eval: judge agreement 95% interval ",
            &[prompt.as_str()],
            &["0.158", "1.000", "0.002000"],
        )
    };
    // The judge lines follow the calibration, before any run.
    let lines: Vec<&str> = printed.lines().collect();
    let first = lines
        .iter()
        .position(|line| line.starts_with("eval: judge "))
        .context("the judge lines")?;
    let Some(&[calibrated, calibrated_interval, next]) = lines.get(first..first + 3) else {
        anyhow::bail!("the judge lines and a run after them: {printed}");
    };
    agreement(calibrated)?;
    interval(calibrated_interval)?;
    anyhow::ensure!(next.starts_with("eval: case "), "{printed}");
    for line in [
        "eval: case judge-asserts run 1: pass 1 of 1 expectations met",
        "eval: case judge-not-denied run 1: pass 1 of 1 expectations met",
        "eval: case judge-not-absent run 1: pass 1 of 1 expectations met",
        "eval: case judge-glob run 1: pass 2 of 2 expectations met",
    ] {
        assert!(printed.contains(&format!("{line}\n")), "{line}: {printed}");
    }
    // Each failed run names the line's path, field and value, the claim, and the verdict and
    // reason the judge gave, the reason on one line; 0 of 1 expectations met, or 1 of 2.
    for (case, names, figures) in [
        (
            "judge-denies",
            &[
                RECORD,
                "status",
                "answered",
                CLAIM,
                "denies",
                "The stand-in read denies.",
            ][..],
            &["0", "1"][..],
        ),
        (
            "judge-absent",
            &[
                RECORD,
                "status",
                "answered",
                CLAIM,
                "absent",
                "The stand-in read absent.",
            ][..],
            &["0", "1"][..],
        ),
        (
            "judge-lexical",
            &[RECORD, "status", "closed", "answered"][..],
            &["0", "1"][..],
        ),
        (
            "judge-not-asserted",
            &[
                RECORD,
                "!status",
                "closed",
                CLAIM,
                "asserts",
                "The stand-in read asserts.",
            ][..],
            &["0", "1"][..],
        ),
        (
            "judge-missing",
            &[
                "questions/no-such-record.md",
                "exists",
                "no",
                CLAIM,
                "no record",
            ][..],
            &["1", "2"][..],
        ),
    ] {
        run_line_holds(
            &printed,
            &format!("eval: case {case} run 1: fail "),
            names,
            figures,
        )?;
    }
    // The summary, in order: the cost, the per-run rate, the judge's two lines, then the units and
    // C-eval lines whole, their figures being the point and the README giving their text.
    let summary = lines_from(&printed, "eval: cost ");
    let [cost, rate, judged, judged_interval, units, cases] = summary.as_slice() else {
        anyhow::bail!("six summary lines: {printed}");
    };
    cost_holds(
        cost,
        &[
            "0.090000", "9", "0.010000", "9", "0", "0", "0.003000", "3", "0.000333", "0.002000",
            "2", "0.000000", "0", "0", "0.095000",
        ],
    )?;
    line_holds(
        rate,
        "eval: per-run pass rate ",
        &[],
        &["0.444", "95", "0.137", "0.788", "4", "9"],
    )?;
    agreement(judged)?;
    interval(judged_interval)?;
    assert_eq!(
        [*units, *cases],
        [
            "eval: 1 units, k=1: pass^k 0.000 (95% interval 0.000–0.975)",
            "eval: 9 cases, k=1: pass^k 0.444 (95% interval 0.137–0.788), per-run pass rate 0.444",
        ]
    );
    claims_run_left(&rig, &model)
}

/// What the claims eval left: three judgements, each made once; no call for a line whose lexical
/// part fails; the verdicts and calibration it wrote; and a key no command line held.
fn claims_run_left(rig: &Rig, model: &ModelStandIn) -> Result<()> {
    assert_eq!(model.calls_about("scheduler proofs")?, 3);
    let out = rig.root.join("out");
    let judged = fs::read_to_string(out.join("runs/judge-denies/1/judge.jsonl"))?;
    let judged: Value = serde_json::from_str(judged.trim())?;
    assert_eq!(
        judged,
        json!({"path": RECORD, "claim": CLAIM, "verdict": "denies", "reason": "The stand-in read denies.",
               "cost": 0.001, "calls": 1, "cached": false})
    );
    for empty in ["judge-lexical", "judge-missing"] {
        assert_eq!(
            fs::read_to_string(out.join("runs").join(empty).join("1/judge.jsonl"))?,
            "",
            "{empty}"
        );
    }
    let calibration: Value = serde_json::from_slice(&fs::read(out.join("calibration.json"))?)?;
    assert_eq!(
        (calibration.get("agreed"), calibration.get("n")),
        (Some(&json!(2)), Some(&json!(2)))
    );
    // The plan holds each case's own unit, and every case reads the probe case's thread, so the
    // two that name u-proofs join the rest into that one unit.
    let plan: Value = serde_json::from_slice(&fs::read(out.join("plan.json"))?)?;
    let cases = plan
        .get("cases")
        .and_then(Value::as_array)
        .context("cases")?;
    assert_eq!(cases.len(), 9, "{plan}");
    assert_eq!(
        cases
            .iter()
            .filter(|case| case.get("unit") == Some(&json!("u-proofs")))
            .count(),
        2,
        "{plan}"
    );
    assert_eq!(
        plan.pointer("/judge/model"),
        Some(&json!("claude-opus-5-5"))
    );
    let request = model.requests()?.into_iter().next().context("a call")?;
    assert_eq!(
        (
            request.get("model"),
            request.get("temperature"),
            request.get("max_tokens")
        ),
        (
            Some(&json!("claude-opus-5-5")),
            Some(&json!(1)),
            Some(&json!(1024))
        )
    );
    let curl = fs::read_to_string(rig.root.join("curl.log"))?;
    assert!(
        curl.contains("-H @-") && !curl.contains("test-key"),
        "{curl}"
    );
    Ok(())
}

/// A judge that never gives one JSON object leaves the run with no verdict: each attempt asks it
/// twice, the run is tried once more, and the eval stops incomplete. An answer that is no JSON
/// object once and a verdict when asked again judges the run.
#[test]
fn a_judge_without_a_usable_answer_is_asked_again_then_leaves_no_verdict() -> Result<()> {
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    let rig = judge_rig(
        "eval-judge-malformed",
        &[
            ("judge-malformed", &claimed, "JUDGE:malformed", None),
            (
                "judge-once",
                &claimed,
                "JUDGE:once-malformed JUDGE:asserts",
                None,
            ),
        ],
    )?;
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&rig.root)?;
    let output = rig.run(
        "out",
        "1",
        &[
            "--max-cost",
            "5",
            "--judge-calibration",
            set.to_str().context("a UTF-8 path")?,
        ],
        &[("CTX_MODEL_BASE_URL", &model.url)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // No verdict, twice: the record and the answer that was not one JSON object.
    let answer = "{\"verdict\": \"asserts\", \"reason\": \"In a fence.\"}";
    for prefix in [
        "eval: case judge-malformed run 1: could not be judged ",
        "eval: case judge-malformed run 1: error: ",
    ] {
        printed_line_holds(&printed, prefix, &[RECORD, answer], &[])?;
    }
    assert!(
        printed.contains("eval: case judge-once run 1: pass 1 of 1 expectations met\n"),
        "{printed}"
    );
    // 1 run could not be scored; three runs of one $0.01 turn, six run judge calls and two
    // calibration calls of $0.001 spent $0.038; 1 of 2 runs scored.
    printed_line_holds(
        &printed,
        "eval: incomplete: ",
        &[],
        &["1", "0.038000", "1", "2"],
    )?;
    assert!(!printed.contains("pass^k"), "{printed}");
    let out = rig.root.join("out");
    let once: Value = serde_json::from_str(
        fs::read_to_string(out.join("runs/judge-once/1/judge.jsonl"))?.trim(),
    )?;
    assert_eq!(
        (once.get("calls"), once.get("cost")),
        (Some(&json!(2)), Some(&json!(0.002))),
        "{once}"
    );
    // Each attempt's two calls count in what the retried attempts spent.
    let retries = fs::read_to_string(out.join("retries.tsv"))?;
    let judge_columns: Vec<String> = retries
        .lines()
        .map(|line| line.split('\t').skip(6).collect::<Vec<_>>().join("\t"))
        .collect();
    assert_eq!(judge_columns, ["0.002000\t2", "0.002000\t2"], "{retries}");
    Ok(())
}

/// What the judge spends counts toward --max-cost: runs that cost little with a judge that costs
/// much stop the eval after the first run; and a judge call with no cost stops it, since the cap
/// cannot count it.
#[test]
fn the_judges_cost_counts_toward_the_cap() -> Result<()> {
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    let model = ModelStandIn::start()?;
    let rig = judge_rig(
        "eval-judge-cap",
        &[("judge-dear", &claimed, "JUDGE:asserts JUDGE:cost=10", None)],
    )?;
    let set = agreeing_set(&rig.root)?;
    let output = rig.run(
        "out",
        "2",
        &[
            "--max-cost",
            "5",
            "--judge-calibration",
            set.to_str().context("a UTF-8 path")?,
        ],
        &[("CTX_MODEL_BASE_URL", &model.url)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The judge's $10 call passes the $5 cap: the eval stops, whether or not the second run had
    // started while the first one was being judged.
    let stop = figures_after(&printed, "eval: stopping: ")?;
    let [reading, cap] = stop.as_slice() else {
        anyhow::bail!("the stop's reading and cap: {printed}");
    };
    assert!(reading.starts_with("10.0") && *cap == "5", "{printed}");
    assert!(!printed.contains("pass^k"), "{printed}");
    assert!(rig.survivors()?.is_empty(), "{:#?}", rig.survivors()?);
    let unpriced = judge_rig(
        "eval-judge-unpriced",
        &[(
            "judge-unpriced",
            &claimed,
            "JUDGE:asserts JUDGE:nothing",
            None,
        )],
    )?;
    let set = agreeing_set(&unpriced.root)?;
    let output = unpriced.run(
        "out",
        "1",
        &[
            "--max-cost",
            "5",
            "--judge-calibration",
            set.to_str().context("a UTF-8 path")?,
        ],
        &[("CTX_MODEL_BASE_URL", &model.url)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The stop names the judge call with no numeric cost; what it had observed by then varies.
    some_line_names(
        line_of(&printed, "eval: stopping: ")?,
        &["judge call", "numeric cost"],
    )?;
    Ok(())
}

/// The cap stops a batch of judging part way, and a calibration too: each call's cost counts as
/// it ends, so 16 slow calls of $1 against a $3 cap stop well short of all 16.
#[test]
fn the_cap_stops_judging_and_calibration_part_way() -> Result<()> {
    let model = ModelStandIn::start()?;
    let mut claims = String::new();
    for n in 1..=16 {
        writeln!(claims, "{RECORD}\texists\tyes\tDear claim {n} holds.")?;
    }
    let rig = judge_rig(
        "eval-judge-cap-batch",
        &[(
            "judge-batch",
            &claims,
            "JUDGE:asserts JUDGE:slow JUDGE:cost=1",
            None,
        )],
    )?;
    let set = agreeing_set(&rig.root)?;
    let output = rig.run(
        "out",
        "1",
        &[
            "--max-cost",
            "3",
            "--judge-calibration",
            set.to_str().context("a UTF-8 path")?,
        ],
        &[("CTX_MODEL_BASE_URL", &model.url)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The stop names the cap, $3, last.
    let stop = figures_after(&printed, "eval: stopping: ")?;
    assert_eq!(stop.last(), Some(&"3"), "{printed}");
    let judged = model.calls_about("Dear claim")?;
    assert!(
        judged < 16,
        "the judging ran on past the cap: {judged} calls\n{printed}"
    );
    let labelled: Vec<(String, &str)> = (1..=16)
        .map(|n| {
            (
                format!("dear-{n}"),
                if n % 2 == 0 { "asserts" } else { "denies" },
            )
        })
        .collect();
    let items: Vec<(&str, &str, &str)> = labelled
        .iter()
        .map(|(id, label)| (id.as_str(), *label, "JUDGE:slow JUDGE:cost=1"))
        .collect();
    let dear = calibration_set(&rig.root, &items)?;
    let before = model.requests()?.len();
    let output = rig.run(
        "out-calibration",
        "1",
        &[
            "--max-cost",
            "3",
            "--judge-calibration",
            dear.to_str().context("a UTF-8 path")?,
        ],
        &[("CTX_MODEL_BASE_URL", &model.url)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let stop = figures_after(&printed, "eval: stopping: ")?;
    assert_eq!(stop.last(), Some(&"3"), "{printed}");
    let calibrated = model.requests()?.len() - before;
    assert!(
        calibrated < 16,
        "the calibration ran on past the cap: {calibrated} calls\n{printed}"
    );
    assert!(!printed.contains("eval: case "), "{printed}");
    Ok(())
}

/// A case with a claim runs only with --judge-calibration: the judge's verdicts are read by its
/// agreement with labels. The scored runs of runs.rs are the control: a case with no claim runs
/// without it.
#[test]
fn run_needs_the_calibration_set_for_a_claims_case() -> Result<()> {
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    let rig = judge_rig(
        "eval-judge-uncalibrated",
        &[("judge-uncalibrated", &claimed, "", None)],
    )?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[])?;
    refusal_holds(
        &output,
        2,
        "eval: case judge-uncalibrated ",
        &["claim", "--judge-calibration"],
        &[],
    )?;
    assert_eq!(rig.calls(), "", "no run started");
    Ok(())
}

/// `run` and `score --judge-calibration` check the judge's pins themselves, before any call or
/// run: a --judge whose sha256 is not the --judge-sha256 given is refused by each, not only by
/// `calibrate`, and not only by judge.sh's own check of the prompt against judge.json.
#[test]
fn run_and_score_refuse_a_judge_that_is_not_its_pin() -> Result<()> {
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    let rig = judge_rig(
        "eval-judge-run-pin",
        &[("judge-run-pin", &claimed, "", None)],
    )?;
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&rig.root)?;
    // The judge is the pinned one, with the prompt it pins: only the --judge-sha256 given is
    // wrong, so judge.sh's own checks pass and only scripts/eval's pin refuses it.
    let judge = judge_settings(&rig.root, &json!({}))?;
    let mut mispinned = judge_args(&judge)?;
    let wrong = "0".repeat(64);
    *mispinned.get_mut(3).context("the judge's sha256")? = wrong.clone();
    // The judge settings, the sha256 they have, and the pin they do not match.
    let judge_path = judge.display().to_string();
    let sum = sha256_file(&judge)?;
    let refused = [judge_path.as_str(), sum.as_str(), wrong.as_str()];
    let mut run_args = vec![
        "--max-cost",
        "5",
        "--judge-calibration",
        set.to_str().context("a UTF-8 path")?,
    ];
    run_args.extend(strs(&mispinned));
    let run = rig.run("out", "1", &run_args, &[("CTX_MODEL_BASE_URL", &model.url)])?;
    refusal_holds(&run, 2, "eval: ", &refused, &[])?;
    assert_eq!(rig.calls(), "", "no run started");
    assert!(!rig.root.join("out/plan.json").exists(), "no out directory");

    let run_dir = rig.root.join("scored");
    fs::create_dir_all(&run_dir)?;
    let case = rig.cases.join("judge-run-pin");
    fs::write(
        run_dir.join("end.jsonl"),
        format!("{}\n", new_record(RECORD, "open", "A record.")),
    )?;
    fs::write(
        run_dir.join("run.json"),
        replay_run(0, &["echo:C0EXAMPLE01/100"], &[]).to_string(),
    )?;
    let scored = eval(&rig.root, &rig.bin)
        .args(["score", "--case"])
        .arg(&case)
        .arg("--run")
        .arg(&run_dir)
        .arg("--judge-calibration")
        .arg(&set)
        .args(strs(&mispinned))
        .env("CTX_MODEL_BASE_URL", &model.url)
        .output()?;
    refusal_holds(&scored, 2, "eval: ", &refused, &[])?;
    assert!(
        !run_dir.join("judge.jsonl").exists(),
        "the scorer judged nothing"
    );
    assert_eq!(model.requests()?.len(), 0, "a refused judge makes no call");
    Ok(())
}

/// The judge is pinned for the whole eval, not only at its start: judge.sh checks each batch's
/// judge.json against the sha256 scripts/eval pinned. A judge.json that gains a trailing newline
/// while the eval runs is still one judge.sh would read, its prompt's sha256 unchanged, so only
/// that pin refuses it: the run's judging has no verdict, twice, and the eval stops incomplete,
/// with no call about the run's claim.
#[test]
fn a_judge_changed_while_the_eval_runs_judges_no_run() -> Result<()> {
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    let rig = judge_rig(
        "eval-judge-changed",
        &[("judge-changed", &claimed, &asserting(CLAIM), None)],
    )?;
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&rig.root)?;
    let judge = judge_settings(&rig.root, &json!({}))?;
    let pins = judge_args(&judge)?;
    let mut args = vec![
        "--max-cost",
        "5",
        "--judge-calibration",
        set.to_str().context("a UTF-8 path")?,
    ];
    args.extend(strs(&pins));
    let output = rig.run(
        "out",
        "1",
        &args,
        &[
            ("CTX_MODEL_BASE_URL", &model.url),
            (
                "STUB_APPEND_NEWLINE",
                judge.to_str().context("a UTF-8 path")?,
            ),
        ],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let line = line_of(&printed, "eval: case judge-changed run 1: error: ")?;
    assert!(line.contains("could not be judged twice"), "{line}");
    let log = fs::read_to_string(rig.root.join("out/runs/judge-changed/1/judge.log"))?;
    assert!(log.contains(&sha256_file(&judge)?), "{log}");
    assert_eq!(model.calls_about("scheduler proofs")?, 0, "{printed}");
    Ok(())
}

/// The step-1 denial control, end to end: a record that holds the line's lexical terms and says no
/// source establishes the claim fails the line, where its lexical part alone holds; the same
/// record stating the claim passes. `score --judge-calibration` calibrates the judge, writes the
/// run's judge.jsonl and scores it, and refuses a run that already holds one.
#[test]
fn the_judge_fails_a_record_that_holds_the_words_and_denies_the_claim() -> Result<()> {
    let root = support::scratch("eval-judge-denial")?;
    fs::create_dir_all(root.join("home"))?;
    let fixture = repo().join("tests/fixtures/eval-denial");
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&root)?;
    let judge = |run: &Path| {
        eval(&root, &root)
            .args(["score", "--case"])
            .arg(fixture.join("case"))
            .arg("--run")
            .arg(run)
            .arg("--judge-calibration")
            .arg(&set)
            .env("CTX_MODEL_BASE_URL", &model.url)
            .output()
    };
    let denied = root.join("denied");
    fs::create_dir_all(&denied)?;
    for file in ["end.jsonl", "run.json"] {
        fs::copy(fixture.join("run").join(file), denied.join(file))?;
    }
    let output = judge(&denied)?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let claim = "Team B will take the six scheduler proofs.";
    let printed = String::from_utf8(output.stdout)?;
    line_holds(
        printed.lines().last().unwrap_or_default(),
        "fail\t",
        &[
            RECORD,
            "contains",
            "scheduler proofs",
            claim,
            "denies",
            "The stand-in read denies.",
        ],
        &["0", "1"],
    )?;
    let stated = root.join("stated");
    fs::create_dir_all(&stated)?;
    fs::copy(fixture.join("run/run.json"), stated.join("run.json"))?;
    let end = fs::read_to_string(fixture.join("run/end.jsonl"))?;
    fs::write(
        stated.join("end.jsonl"),
        end.replace("No source says team B will take", "Team B will take"),
    )?;
    let output = judge(&stated)?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert!(
        text(&output).ends_with("pass\t1 of 1 expectations met\n"),
        "{}",
        text(&output)
    );
    let again = judge(&stated)?;
    refusal_holds(
        &again,
        2,
        "eval: ",
        &[&stated.display().to_string(), "judge.jsonl"],
        &[],
    )?;
    Ok(())
}

/// The judge's files reach the run directory by a rename, from a directory of the judging's own
/// that no runner is given (`<out>/judging/<case>/<run>/`): the run directory is the runner's too,
/// and a link it left at one of those names is replaced, not written through. In the first row the
/// runner points a link at a file outside the run at each of them, and that file is left as it
/// was; in the second it leaves none, and the files are written as before. Both runs are judged
/// and pass alike.
#[test]
fn the_judges_files_replace_links_the_runner_left_in_the_run_directory() -> Result<()> {
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    for (label, planted) in [
        ("eval-judge-planted", true),
        ("eval-judge-unplanted", false),
    ] {
        let rig = judge_rig(label, &[("judge-case", &claimed, "JUDGE:asserts", None)])?;
        let outside = rig.root.join("outside.txt");
        fs::write(&outside, "kept\n")?;
        let model = ModelStandIn::start()?;
        let set = agreeing_set(&rig.root)?;
        let plant = format!("STUB_PLANT={}", outside.to_str().context("a UTF-8 path")?);
        let mut extra = vec![
            "--max-cost",
            "5",
            "--judge-calibration",
            set.to_str().context("a UTF-8 path")?,
        ];
        if planted {
            extra.extend(["--env", plant.as_str()]);
        }
        let output = rig.run("out", "1", &extra, &[("CTX_MODEL_BASE_URL", &model.url)])?;
        let printed = text(&output);
        assert_eq!(output.status.code(), Some(0), "{label}: {printed}");
        assert!(
            printed.contains("eval: case judge-case run 1: pass 1 of 1 expectations met\n"),
            "{label}: {printed}"
        );
        assert_eq!(
            fs::read_to_string(&outside)?,
            "kept\n",
            "{label}: the eval wrote through a link the runner left"
        );
        let run = rig.root.join("out/runs/judge-case/1");
        for name in [
            "judge-pairs.jsonl",
            "judge.jsonl",
            "judge.log",
            "judge-calls.jsonl",
        ] {
            assert!(
                fs::symlink_metadata(run.join(name))?.is_file(),
                "{label}: {name} is not the judge's file"
            );
        }
        let judged: Value =
            serde_json::from_str(fs::read_to_string(run.join("judge.jsonl"))?.trim())?;
        assert_eq!(judged.get("verdict"), Some(&json!("asserts")), "{label}");
        assert!(
            !rig.root.join("out/judging/judge-case/1").exists(),
            "{label}: the judging's own directory remains"
        );
    }
    Ok(())
}
