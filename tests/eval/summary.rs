//! `scripts/eval summarize`: the cost, rate, units and cases lines of one out directory or of
//! shards of one eval, the plans and run files it refuses, and how it joins cases into units.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::scoring::replay_run;
use super::{cost_holds, eval, line_holds, refusal_holds, some_line_names, support, text};

/// The `cases` of a plan.json for `ids`: each case names no unit.
fn planned_cases(ids: &[&str]) -> Value {
    ids.iter()
        .map(|id| json!({"id": id, "unit": null}))
        .collect()
}

/// A run.json as evals/run-case.sh writes it for a replay, recording `keys` as its thread keys.
fn run_json(keys: &[&str]) -> Value {
    let mut run = replay_run(0, keys, &[]);
    if let Value::Object(fields) = &mut run {
        fields.insert("thread_keys".to_owned(), json!(keys));
    }
    run
}

/// The run directories of out directory `dir` for cases `ids`, runs 1 to `k`, each holding a
/// run.json whose one thread key is the case's own, so `summarize` counts each case as a unit of
/// its own unless their labels join them.
fn run_dirs(dir: &Path, ids: &[&str], k: u32) -> Result<()> {
    for id in ids {
        let key = format!("echo:THREAD/{id}");
        for n in 1..=k {
            let run_dir = dir.join("runs").join(id).join(n.to_string());
            fs::create_dir_all(&run_dir)?;
            fs::write(run_dir.join("run.json"), run_json(&[&key]).to_string())?;
        }
    }
    Ok(())
}

/// An out directory's plan.json as `scripts/eval run` writes it.
fn plan_json(ids: &[&str], k: u32, engine: &str) -> String {
    json!({"ids": ids, "k": k, "engine": engine, "image": "installed", "model": "",
           "cases": planned_cases(ids)})
    .to_string()
}

/// An out directory of `cases`, each `(id, unit, thread keys)`, with one passing run of each: a
/// plan, a runs.tsv and each run's directory, whose run.json records the case's thread keys, as
/// `run` writes them for `summarize` to read.
fn out_of_cases(
    root: &Path,
    name: &str,
    cases: &[(&str, Option<&str>, &[&str])],
) -> Result<PathBuf> {
    let dir = root.join(name);
    fs::create_dir_all(&dir)?;
    let planned: Vec<Value> = cases
        .iter()
        .map(|(id, unit, _)| json!({"id": id, "unit": unit}))
        .collect();
    let ids: Vec<&str> = cases.iter().map(|(id, _, _)| *id).collect();
    fs::write(
        dir.join("plan.json"),
        json!({"ids": ids, "k": 1, "engine": "replay", "image": "installed", "model": "",
               "cases": planned, "judge": null})
        .to_string(),
    )?;
    let mut runs = String::new();
    for (id, _, keys) in cases {
        writeln!(runs, "{id}\t1\tpass\t0.5\t3\t0\t1\t10\t0")?;
        let run_dir = dir.join("runs").join(id).join("1");
        fs::create_dir_all(&run_dir)?;
        fs::write(run_dir.join("run.json"), run_json(keys).to_string())?;
    }
    fs::write(dir.join("runs.tsv"), runs)?;
    Ok(dir)
}

/// `summarize` over out directories `dirs`, refused as [`refusal_holds`] checks: exit 2, no line
/// on standard output, and on standard error one line that starts with `prefix`, names `names`
/// and prints `figures`.
fn refused_summary(
    root: &Path,
    dirs: &[PathBuf],
    prefix: &str,
    names: &[&str],
    figures: &[&str],
) -> Result<()> {
    let output = eval(root, root).arg("summarize").args(dirs).output()?;
    refusal_holds(&output, 2, prefix, names, figures)
}

/// The units line of `summarize` over out directories `dirs`.
fn units_line(root: &Path, dirs: &[PathBuf]) -> Result<String> {
    let mut command = eval(root, root);
    command.arg("summarize");
    for dir in dirs {
        command.arg(dir);
    }
    let output = command.output()?;
    anyhow::ensure!(output.status.success(), "{}", text(&output));
    String::from_utf8(output.stdout)?
        .lines()
        .find(|line| line.contains(" units, k="))
        .map(str::to_owned)
        .context("a units line")
}

#[test]
fn the_summary_is_pass_k_with_its_clopper_pearson_interval_last() -> Result<()> {
    let root = support::scratch("eval-summary")?;
    let out = root.join("out");
    fs::create_dir_all(&out)?;
    let plan = |ids: &[&str], k: u32| plan_json(ids, k, "replay");
    fs::write(out.join("plan.json"), plan(&["a", "b", "c"], 2))?;
    run_dirs(&out, &["a", "b", "c"], 2)?;
    // case, run, outcome, cost, turns, turns with no cost, threads, wall seconds, exit
    fs::write(
        out.join("runs.tsv"),
        "a\t1\tpass\t0.5\t3\t0\t1\t10\t0\na\t2\tpass\t0.5\t3\t0\t1\t10\t0\n\
         b\t1\tpass\t0.25\t2\t0\t1\t10\t0\nb\t2\tfail\t0.25\t2\t0\t1\t10\t0\n\
         c\t1\tfail\t1\t4\t0\t2\t10\t1\nc\t2\tfail\tunknown\t0\t0\t2\t10\t1\n",
    )?;
    // case, run, try, cost, turns, turns with no cost: an attempt that spent before it failed, and
    // one that failed before any turn.
    fs::write(
        out.join("retries.tsv"),
        "c\t2\t1\t0.75\t2\t0\nb\t1\t1\t0.000000\t0\t0\n",
    )?;
    let output = eval(&root, &root).arg("summarize").arg(&out).output()?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let printed = String::from_utf8(output.stdout)?;
    let lines: Vec<&str> = printed.lines().collect();
    let [cost, rate, units, cases] = lines.as_slice() else {
        anyhow::bail!("four summary lines: {printed}");
    };
    let costs = [
        "2.500000", "6", "0.416667", "14", "0", "1", "0.000000", "0", "0.000000", "0.000000", "0",
        "0.750000", "2", "1", "3.250000",
    ];
    cost_holds(cost, &costs)?;
    // A sign is part of its figure: the same line with its cost negative does not hold.
    let negative = cost.replacen("$2.500000", "$-2.500000", 1);
    anyhow::ensure!(
        negative != *cost,
        "the cost line holds no $2.500000: {cost}"
    );
    anyhow::ensure!(
        cost_holds(&negative, &costs).is_err(),
        "a negative cost holds as the positive one: {negative}"
    );
    line_holds(
        rate,
        "eval: per-run pass rate ",
        &[],
        &["0.500", "95", "0.118", "0.882", "3", "6"],
    )?;
    // The units and C-eval lines whole, last: their figures are the point, and the README gives
    // their text.
    assert_eq!(
        [*units, *cases],
        [
            "eval: 3 units, k=2: pass^k 0.333 (95% interval 0.008–0.906)",
            "eval: 3 cases, k=2: pass^k 0.333 (95% interval 0.008–0.906), per-run pass rate 0.500",
        ]
    );
    // An out directory that lacks runs its plan asked for has no summary, even when what it holds
    // is even: two cases' first runs of a k=3 plan.
    fs::write(out.join("plan.json"), plan(&["a", "b"], 3))?;
    fs::write(
        out.join("runs.tsv"),
        "a\t1\tpass\t0.5\t3\t0\t1\t10\t0\nb\t1\tpass\t0.5\t3\t0\t1\t10\t0\n",
    )?;
    let incomplete = eval(&root, &root).arg("summarize").arg(&out).output()?;
    let out_name = out.display().to_string();
    // The directory, its plan's 2 cases and k=3, and each run it lacks.
    refusal_holds(
        &incomplete,
        2,
        "eval: ",
        &[&out_name, "plan.json", "a run 2, a run 3, b run 2, b run 3"],
        &["2", "3"],
    )?;
    // So does a case its plan names that holds no run, and an out directory with no plan.
    fs::write(out.join("plan.json"), plan(&["a", "b", "c"], 1))?;
    let missing = eval(&root, &root).arg("summarize").arg(&out).output()?;
    assert_ne!(missing.status.code(), Some(0), "{}", text(&missing));
    fs::remove_file(out.join("plan.json"))?;
    let unplanned = eval(&root, &root).arg("summarize").arg(&out).output()?;
    refusal_holds(
        &unplanned,
        2,
        "eval: ",
        &[&out_name, "plan.json", "runs.tsv"],
        &[],
    )?;
    Ok(())
}

/// Out directories of one eval split across machines ran one image and one model, and hold
/// plan.json and runs.tsv lines as `scripts/eval run` writes them. A second directory whose plan
/// names another image or model, or k as text, or whose runs.tsv holds a cost that is neither
/// dollars nor `unknown`, is refused; one that agrees is summarised with the first.
#[test]
fn split_out_directories_agree_on_image_and_model_and_hold_readable_lines() -> Result<()> {
    let root = support::scratch("eval-summary-split")?;
    let plan = |ids: &[&str], image: &str, model: &str, k: Value| {
        json!({"ids": ids, "k": k, "engine": "replay", "image": image, "model": model,
               "cases": planned_cases(ids)})
        .to_string()
    };
    let runs = |id: &str, cost: &str| {
        format!("{id}\t1\tpass\t{cost}\t3\t0\t1\t10\t0\n{id}\t2\tpass\t0.5\t3\t0\t1\t10\t0\n")
    };
    let first = root.join("first");
    let other = root.join("other");
    fs::create_dir_all(&first)?;
    fs::create_dir_all(&other)?;
    fs::write(
        first.join("plan.json"),
        plan(&["a"], "installed", "", json!(2)),
    )?;
    fs::write(first.join("runs.tsv"), runs("a", "0.5"))?;
    fs::write(other.join("runs.tsv"), runs("d", "0.5"))?;
    run_dirs(&first, &["a"], 2)?;
    run_dirs(&other, &["d"], 2)?;
    let summarize = || {
        eval(&root, &root)
            .arg("summarize")
            .arg(&first)
            .arg(&other)
            .output()
    };
    // What the directories disagree on, and each one's value.
    for (bad, names) in [
        (
            plan(&["d"], "ctx:other", "", json!(2)),
            ["images", "ctx:other", "installed"],
        ),
        (
            plan(&["d"], "installed", "x/y", json!(2)),
            ["models", "(named by the image)", "x/y"],
        ),
    ] {
        fs::write(other.join("plan.json"), &bad)?;
        refusal_holds(&summarize()?, 2, "eval: ", &names, &[]).context(bad)?;
    }
    fs::write(
        other.join("plan.json"),
        plan(&["d"], "installed", "", json!("2")),
    )?;
    let text_k = summarize()?;
    assert_ne!(text_k.status.code(), Some(0), "{}", text(&text_k));
    some_line_names(&text(&text_k), &[&format!("{}/plan.json", other.display())])?;
    fs::write(
        other.join("plan.json"),
        plan(&["d"], "installed", "", json!(2)),
    )?;
    let joined = summarize()?;
    assert_eq!(joined.status.code(), Some(0), "{}", text(&joined));
    assert!(
        text(&joined).contains("eval: 2 cases, k=2: pass^k 1.000"),
        "{}",
        text(&joined)
    );
    fs::write(other.join("runs.tsv"), runs("d", "$0.5"))?;
    let unreadable = summarize()?;
    assert_ne!(unreadable.status.code(), Some(0), "{}", text(&unreadable));
    some_line_names(&text(&unreadable), &["runs.tsv", "d\t1\tpass\t$0.5"])?;
    Ok(())
}

/// An out directory holds exactly the runs its plan asks for, each once. One that holds as many
/// runs as its plan asks for, but a run twice, a run of a case its plan does not name, or a run
/// numbered above k, is refused before any line is printed, and the refusal names the difference.
#[test]
fn a_summary_refuses_other_runs_than_the_plans_even_as_many() -> Result<()> {
    let root = support::scratch("eval-summary-identity")?;
    let out = root.join("out");
    fs::create_dir_all(&out)?;
    // A plan of cases a and b, its k, the runs the directory holds (case and run), and the
    // difference the refusal names: the runs it lacks, those its plan does not ask for, and
    // those it holds twice.
    for (k, runs, difference) in [
        (
            2,
            &["a\t1", "a\t1", "b\t1", "b\t2"][..],
            &["lacks", "a run 2", "a run 1", "twice"][..],
        ),
        (
            1,
            &["a\t1", "c\t1"][..],
            &["lacks", "b run 1", "ask for", "c run 1"][..],
        ),
        (
            2,
            &["a\t1", "a\t2", "b\t1", "b\t3"][..],
            &["lacks", "b run 2", "ask for", "b run 3"][..],
        ),
    ] {
        fs::write(out.join("plan.json"), plan_json(&["a", "b"], k, "replay"))?;
        let lines = runs.iter().fold(String::new(), |mut lines, run| {
            let _ = writeln!(lines, "{run}\tpass\t0.5\t3\t0\t1\t10\t0");
            lines
        });
        fs::write(out.join("runs.tsv"), lines)?;
        let output = eval(&root, &root).arg("summarize").arg(&out).output()?;
        // The directory, its plan's 2 cases and k, then the difference.
        let mut names = vec!["plan.json"];
        names.extend(difference);
        refusal_holds(
            &output,
            2,
            &format!("eval: {} ", out.display()),
            &names,
            &["2", &k.to_string()],
        )
        .with_context(|| format!("{difference:?}"))?;
    }
    Ok(())
}

/// Shards of one eval summarise as the eval run whole does, the costs of each shard's retried
/// attempts among them. Shards that asked for different k, ran different engines or share a case
/// are refused before any line is printed.
#[test]
fn shards_summarise_as_the_whole_eval_and_refuse_other_plans() -> Result<()> {
    let root = support::scratch("eval-summary-shards")?;
    let shard = |name: &str, ids: &[&str], k: u32, engine: &str, runs: &str, retries: &str| {
        let dir = root.join(name);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("plan.json"), plan_json(ids, k, engine))?;
        run_dirs(&dir, ids, k)?;
        fs::write(dir.join("runs.tsv"), runs)?;
        fs::write(dir.join("retries.tsv"), retries)?;
        anyhow::Ok(dir)
    };
    let summarize = |dirs: &[&Path]| eval(&root, &root).arg("summarize").args(dirs).output();
    // case, run, outcome, cost, turns, turns with no cost, threads, wall seconds, exit
    let a = "a\t1\tpass\t0.5\t3\t0\t1\t10\t0\na\t2\tpass\t0.5\t3\t0\t1\t10\t0\n";
    let b = "b\t1\tpass\t0.25\t2\t0\t1\t10\t0\nb\t2\tfail\t0.25\t2\t0\t1\t10\t0\n";
    let c = "c\t1\tfail\t1\t4\t0\t2\t10\t1\nc\t2\tfail\tunknown\t0\t0\t2\t10\t1\n";
    // case, run, try, cost, turns, turns with no cost
    let (b_retry, c_retry) = ("b\t1\t1\t0.75\t2\t0\n", "c\t2\t1\t0.125\t1\t0\n");
    let whole = shard(
        "whole",
        &["a", "b", "c"],
        2,
        "replay",
        &format!("{a}{b}{c}"),
        &format!("{b_retry}{c_retry}"),
    )?;
    let first = shard(
        "first",
        &["a", "b"],
        2,
        "replay",
        &format!("{a}{b}"),
        b_retry,
    )?;
    let second = shard("second", &["c"], 2, "replay", c, c_retry)?;
    let unsplit = summarize(&[&whole])?;
    assert_eq!(unsplit.status.code(), Some(0), "{}", text(&unsplit));
    let unsplit = String::from_utf8(unsplit.stdout)?;
    let lines: Vec<&str> = unsplit.lines().collect();
    let [cost, rate, units, cases] = lines.as_slice() else {
        anyhow::bail!("four summary lines: {unsplit}");
    };
    cost_holds(
        cost,
        &[
            "2.500000", "6", "0.416667", "14", "0", "1", "0.000000", "0", "0.000000", "0.000000",
            "0", "0.875000", "2", "0", "3.375000",
        ],
    )?;
    line_holds(
        rate,
        "eval: per-run pass rate ",
        &[],
        &["0.500", "95", "0.118", "0.882", "3", "6"],
    )?;
    // The units and C-eval lines whole, last: their figures are the point, and the README gives
    // their text.
    assert_eq!(
        [*units, *cases],
        [
            "eval: 3 units, k=2: pass^k 0.333 (95% interval 0.008–0.906)",
            "eval: 3 cases, k=2: pass^k 0.333 (95% interval 0.008–0.906), per-run pass rate 0.500",
        ]
    );
    let split = summarize(&[&first, &second])?;
    assert_eq!(split.status.code(), Some(0), "{}", text(&split));
    assert_eq!(String::from_utf8(split.stdout)?, unsplit);
    // What the shards disagree on, and each one's value.
    let refused = |ids: &[&str],
                   k: u32,
                   engine: &str,
                   runs: &str,
                   names: &[&str],
                   figures: &[&str]|
     -> Result<()> {
        let other = shard("other", ids, k, engine, runs, "")?;
        let output = summarize(&[&first, &other])?;
        refusal_holds(&output, 2, "eval: ", names, figures).with_context(|| format!("{names:?}"))
    };
    refused(
        &["c"],
        3,
        "replay",
        &format!("{c}c\t3\tfail\t1\t4\t0\t2\t10\t1\n"),
        &["k"],
        &["2", "3"],
    )?;
    refused(
        &["c"],
        2,
        "windows",
        c,
        &["engines", "replay", "windows"],
        &[],
    )?;
    refused(
        &["b", "c"],
        2,
        "replay",
        &format!("{b}{c}"),
        &["case", "b"],
        &[],
    )?;
    Ok(())
}

/// The summary of [`the_units_line_spans_split_out_directories`]'s two shards, in order: the cost
/// line, its calibrations summed across the 2 shards; the per-run rate; the lowest agreement of
/// the shards' and the calibration of that shard; then the units and C-eval lines whole, their
/// figures being the point and the README giving their text.
fn spanned_summary_holds(printed: &str) -> Result<()> {
    let lines: Vec<&str> = printed.lines().collect();
    let [cost, rate, agreement, interval, units, cases] = lines.as_slice() else {
        anyhow::bail!("six summary lines: {printed}");
    };
    cost_holds(
        cost,
        &[
            "2.000000", "4", "0.500000", "12", "0", "0", "0.500000", "4", "0.125000", "0.200000",
            "24", "2", "0.150000", "1", "0", "2.850000",
        ],
    )?;
    line_holds(
        rate,
        "eval: per-run pass rate ",
        &[],
        &["0.750", "95", "0.194", "0.994", "3", "4"],
    )?;
    line_holds(
        agreement,
        "eval: judge claude-opus-5-5: agreement ",
        &[],
        &["0.750", "12"],
    )?;
    line_holds(
        interval,
        "eval: judge agreement 95% interval ",
        &["8fb826b2847f", "shard of lowest agreement"],
        &["0.428", "0.945", "0.100000"],
    )?;
    assert_eq!(
        [*units, *cases],
        [
            "eval: 3 units, k=1: pass^k 0.667 (95% interval 0.094–0.992)",
            "eval: 4 cases, k=1: pass^k 0.750 (95% interval 0.194–0.994), per-run pass rate 0.750",
        ]
    );
    Ok(())
}

/// Out directories of one eval split across machines are summarised as one: a unit whose cases
/// sit in two of them passes only when every run of both passed; the judge lines are the lowest
/// agreement's among the directories' calibrations; the cost line gives the cost a run and the
/// total, and sums the calibrations across the shards, where the interval line gives the one
/// shard's. A plan that names a judge without its calibration, a calibration of another prompt
/// than its plan names, one whose `min_agreement` is not the plan's, and one below its minimum are
/// refused, with no summary.
#[test]
fn the_units_line_spans_split_out_directories() -> Result<()> {
    let root = support::scratch("eval-judge-units")?;
    let first = root.join("first");
    let other = root.join("other");
    fs::create_dir_all(&first)?;
    fs::create_dir_all(&other)?;
    let judge = json!({"model": "claude-opus-5-5", "prompt_sha256": "8fb826b2847f0000", "min_agreement": 0.5});
    // Each case of a shard holds its own unit and threads; the summary joins them.
    let plan = |cases: &Value| {
        json!({"ids": cases.as_array().map(|cases| cases.iter().map(|case| case["id"].clone()).collect::<Vec<_>>()),
               "k": 1, "engine": "replay", "image": "installed", "model": "", "cases": cases,
               "judge": judge})
        .to_string()
    };
    let calibration = |agreed: u32, prompt: &str, min: f64| {
        json!({"model": "claude-opus-5-5", "prompt_sha256": prompt, "agreed": agreed, "n": 12,
               "cost": 0.1, "calls": 12, "min_agreement": min})
        .to_string()
    };
    fs::write(
        first.join("plan.json"),
        plan(&json!([{"id": "a", "unit": "u1"}, {"id": "b", "unit": null}])),
    )?;
    run_dirs(&first, &["a", "b"], 1)?;
    fs::write(
        first.join("runs.tsv"),
        "a\t1\tpass\t0.5\t3\t0\t1\t10\t0\t0.25\t2\nb\t1\tpass\t0.5\t3\t0\t1\t10\t0\t0.25\t2\n",
    )?;
    fs::write(first.join("retries.tsv"), "a\t1\t1\t0.1\t1\t0\t0.05\t1\n")?;
    fs::write(
        first.join("calibration.json"),
        calibration(12, "8fb826b2847f0000", 0.5),
    )?;
    fs::write(
        other.join("plan.json"),
        plan(&json!([{"id": "c", "unit": "u1"}, {"id": "d", "unit": null}])),
    )?;
    run_dirs(&other, &["c", "d"], 1)?;
    fs::write(
        other.join("runs.tsv"),
        "c\t1\tfail\t0.5\t3\t0\t1\t10\t0\nd\t1\tpass\t0.5\t3\t0\t1\t10\t0\n",
    )?;
    let summarize = || {
        eval(&root, &root)
            .arg("summarize")
            .arg(&first)
            .arg(&other)
            .output()
    };
    // Each refusal is one plain line that names the directory: no jq error, and no claim that the
    // calibrations it read could not be read.
    let prefix = format!("eval: {}", other.display());
    refusal_holds(
        &summarize()?,
        2,
        &prefix,
        &["judge", "calibration.json"],
        &[],
    )?;
    fs::write(
        other.join("calibration.json"),
        calibration(9, "8fb826b2847f0000", 0.5),
    )?;
    let output = summarize()?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    spanned_summary_holds(&String::from_utf8(output.stdout)?)?;
    // Each calibration the plan's judge refuses, by what it names and its figures.
    for (written, names, figures) in [
        (
            calibration(9, "0123456789ab0000", 0.5),
            &[
                "/calibration.json",
                "claude-opus-5-5",
                "0123456789ab",
                "plan.json",
            ][..],
            &[][..],
        ),
        (
            calibration(9, "8fb826b2847f0000", 0.25),
            &["/calibration.json", "min_agreement", "plan.json"][..],
            &["0.25", "0.5"][..],
        ),
        (
            calibration(5, "8fb826b2847f0000", 0.5),
            &["/calibration.json", "min_agreement"][..],
            &["5", "12", "0.417", "0.5"][..],
        ),
    ] {
        fs::write(other.join("calibration.json"), &written)?;
        refusal_holds(&summarize()?, 2, &prefix, names, figures).context(written)?;
    }
    Ok(())
}

/// One run and the same runs summarised as shards give one units line: the join runs over the
/// cases of every out directory at once, so a thread two shards share joins their cases, and a
/// unit one shard's case names joins a case of another that names it too.
#[test]
fn one_run_and_its_shards_give_the_same_units_line() -> Result<()> {
    let root = support::scratch("eval-units-shards")?;
    // a and c read one thread and name different units; b names a's unit and g names c's, so all
    // four are of one unit, beside the one d and e read together.
    let cases: [(&str, Option<&str>, &[&str]); 6] = [
        ("a", Some("u1"), &["T/1"]),
        ("c", Some("u2"), &["T/1"]),
        ("b", Some("u1"), &["T/2"]),
        ("g", Some("u2"), &["T/3"]),
        ("d", None, &["T/4"]),
        ("e", None, &["T/4"]),
    ];
    let whole = out_of_cases(&root, "whole", &cases)?;
    let first = out_of_cases(&root, "first", &cases[..2])?;
    let other = out_of_cases(&root, "other", &cases[2..])?;
    let one_run = units_line(&root, &[whole])?;
    // The units line whole: its figures are the point, and the README gives its text.
    assert_eq!(
        one_run,
        "eval: 2 units, k=1: pass^k 1.000 (95% interval 0.158–1.000)"
    );
    assert_eq!(units_line(&root, &[first, other])?, one_run);
    Ok(())
}

/// The thread keys are read from every shard's run directories, not the first's alone: shard 1
/// holds the case that lists the probe's `/100` and shard 2 the case that lists its reply `/101`,
/// and each run recorded the one key both pointers name, so the two are one unit.
#[test]
fn every_shard_gives_its_runs_thread_keys() -> Result<()> {
    let root = support::scratch("eval-units-shard-keys")?;
    let key = "echo:C0EXAMPLE01/100";
    let first = out_of_cases(&root, "first", &[("thread-root", None, &[key])])?;
    let other = out_of_cases(&root, "other", &[("thread-reply", None, &[key])])?;
    // The units line whole: its figures are the point, and the README gives its text.
    assert_eq!(
        units_line(&root, &[first, other])?,
        "eval: 1 units, k=1: pass^k 1.000 (95% interval 0.025–1.000)"
    );
    Ok(())
}

/// A planned run whose directory holds no run.json stops the summary, with no line printed and
/// the case and the run named: its case's thread keys, and so the units, are unknown. A shard
/// copied without its `runs/` is that case.
#[test]
fn summarize_refuses_a_planned_run_without_its_run_json() -> Result<()> {
    let root = support::scratch("eval-units-no-run-json")?;
    let first = out_of_cases(&root, "first", &[("a", None, &["T/1"])])?;
    let other = out_of_cases(&root, "other", &[("b", None, &["T/1"])])?;
    fs::remove_dir_all(other.join("runs"))?;
    refused_summary(
        &root,
        &[first, other.clone()],
        "eval: case b run 1: ",
        &[&format!("{}/runs/b/1", other.display()), "run.json"],
        &[],
    )
}

/// A run.json without `thread_keys` as evals/run-case.sh writes them, a non-empty list of strings,
/// stops the summary too, naming the case and the run: none at all (as a run.json written before
/// the field existed), an empty list, and a list of other than strings.
#[test]
fn summarize_refuses_a_run_json_without_thread_keys() -> Result<()> {
    let root = support::scratch("eval-units-no-thread-keys")?;
    let first = out_of_cases(&root, "first", &[("a", None, &["T/1"])])?;
    let other = out_of_cases(&root, "other", &[("b", None, &["T/1"])])?;
    let file = other.join("runs/b/1/run.json");
    let mut run = run_json(&["T/1"]);
    for keys in [None, Some(json!([])), Some(json!([1]))] {
        let fields = run.as_object_mut().context("run.json is an object")?;
        match keys {
            Some(keys) => fields.insert("thread_keys".to_owned(), keys),
            None => fields.remove("thread_keys"),
        };
        fs::write(&file, run.to_string())?;
        refused_summary(
            &root,
            &[first.clone(), other.clone()],
            "eval: case b run 1: ",
            &[&file.display().to_string(), "thread_keys"],
            &[],
        )?;
    }
    Ok(())
}

/// A case that reads the threads of two groups joins them: a reads T/1, b reads T/2, and c reads
/// both, so the three are one unit.
#[test]
fn a_case_of_two_threads_joins_their_groups() -> Result<()> {
    let root = support::scratch("eval-units-link")?;
    let dir = out_of_cases(
        &root,
        "out",
        &[
            ("a", None, &["T/1"]),
            ("b", None, &["T/2"]),
            ("c", None, &["T/1", "T/2"]),
        ],
    )?;
    // The units line whole: its figures are the point, and the README gives its text.
    assert_eq!(
        units_line(&root, &[dir])?,
        "eval: 1 units, k=1: pass^k 1.000 (95% interval 0.025–1.000)"
    );
    Ok(())
}

/// A unit is known by its cases, not by a name made of its labels: a, labelled `u1 + u2` and
/// failing, reads a thread of its own, while b (`u1`) and c (`u2`) share another and pass. A name
/// joined from b's and c's labels would read `u1 + u2` too, and fold the two units into one.
#[test]
fn a_unit_labelled_like_another_group_stays_apart() -> Result<()> {
    let root = support::scratch("eval-units-label-collision")?;
    let dir = out_of_cases(
        &root,
        "out",
        &[
            ("a", Some("u1 + u2"), &["T/1"]),
            ("b", Some("u1"), &["T/2"]),
            ("c", Some("u2"), &["T/2"]),
        ],
    )?;
    let runs =
        fs::read_to_string(dir.join("runs.tsv"))?.replacen("a\t1\tpass\t", "a\t1\tfail\t", 1);
    fs::write(dir.join("runs.tsv"), runs)?;
    let line = units_line(&root, &[dir])?;
    assert!(
        line.starts_with("eval: 2 units, k=1: pass^k 0.500 "),
        "{line}"
    );
    Ok(())
}

#[test]
fn judge_regression_units_keep_spaces_and_reject_tabs_before_summarizing() -> Result<()> {
    let root = support::scratch("eval-judge-unit-boundary")?;
    let out = root.join("out");
    fs::create_dir(&out)?;
    let mut plan = json!({"ids": ["a", "b", "c"], "k": 1, "engine": "replay",
        "image": "installed", "model": "", "judge": null,
        "cases": [{"id": "a", "unit": "one unit"},
                  {"id": "b", "unit": "one unit"},
                  {"id": "c", "unit": "one"}]});
    fs::write(out.join("plan.json"), plan.to_string())?;
    run_dirs(&out, &["a", "b", "c"], 1)?;
    fs::write(
        out.join("runs.tsv"),
        "a\t1\tpass\t0\t1\t0\t1\t1\t0\nb\t1\tfail\t0\t1\t0\t1\t1\t0\nc\t1\tpass\t0\t1\t0\t1\t1\t0\n",
    )?;
    let output = eval(&root, &root).arg("summarize").arg(&out).output()?;
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("eval: 2 units, k=1: pass^k 0.500 "),
        "{}",
        text(&output)
    );
    *plan.pointer_mut("/cases/0/unit").context("unit a")? = json!("one\tunit");
    fs::write(out.join("plan.json"), plan.to_string())?;
    let output = eval(&root, &root).arg("summarize").arg(&out).output()?;
    assert!(!output.status.success(), "{}", text(&output));
    assert!(!text(&output).contains("pass^k"), "{}", text(&output));
    Ok(())
}
