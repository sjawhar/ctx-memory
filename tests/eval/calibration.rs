//! `scripts/eval calibrate` and the judge's pins: the judge lines, the calibration sets it
//! refuses, what its calls cost, and the sha256 pins of judge.json and its prompt.

use std::fs;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::judge::{
    agreeing_set, asserting, calibrate, calibration_set, denying, judge_args, judge_settings,
    pinned_prompt, sha256_file, strs, ModelStandIn, CALIBRATION_CLAIM, CLAIM,
};
use super::rig::{judge_rig, RECORD};
use super::{
    eval_at, figures_after, line_holds, numbers, printed_line_holds, refusal_holds, repo, support,
    text,
};

/// `calibrate` prints a line for each item whose verdict disagrees with its label, asserts against
/// the rest, then the two judge lines, and writes each item's verdict to --out.
#[test]
fn the_calibration_names_each_binary_disagreement_and_prints_the_judge_lines() -> Result<()> {
    let root = support::scratch("eval-judge-calibrate")?;
    fs::create_dir_all(root.join("home"))?;
    let model = ModelStandIn::start()?;
    let (yes, no) = (asserting(CALIBRATION_CLAIM), denying(CALIBRATION_CLAIM));
    let set = calibration_set(
        &root,
        &[
            ("c1", "asserts", &yes),
            ("c2", "denies", &no),
            ("c3", "asserts", &no),
            ("c4", "absent", &yes),
            ("c5", "absent", &no),
            ("c6", "denies", "Another record."),
            ("c7", "asserts", &yes),
            ("c8", "asserts", &yes),
        ],
    )?;
    // Half the items are labelled asserts: either constant judge agrees with 0.5 of them.
    let judge = judge_args(&judge_settings(&root, &json!({"min_agreement": 0.6}))?)?;
    let results = root.join("results.jsonl");
    let mut args = strs(&judge);
    args.extend(["--out", results.to_str().context("a UTF-8 path")?]);
    let output = calibrate(&root, &model, &set, &args)?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let prompt = pinned_prompt()?;
    // c5's label is absent and its verdict denies: neither asserts, so they agree.
    let printed = String::from_utf8(output.stdout)?;
    let lines: Vec<&str> = printed.lines().collect();
    let [c3, c4, agreement, interval] = lines.as_slice() else {
        anyhow::bail!("two disagreements and the judge lines: {printed}");
    };
    // Each disagreement by its item, its label and its verdict.
    line_holds(
        c3,
        "eval: judge calibration c3: ",
        &["asserts", "denies"],
        &[],
    )?;
    line_holds(
        c4,
        "eval: judge calibration c4: ",
        &["absent", "asserts"],
        &[],
    )?;
    // The agreement, 0.750 on 8 items, then its interval, the pinned prompt and the calibration's
    // cost.
    line_holds(
        agreement,
        "eval: judge claude-opus-5-5: agreement ",
        &[],
        &["0.750", "8"],
    )?;
    line_holds(
        interval,
        "eval: judge agreement 95% interval ",
        &[prompt.as_str()],
        &["0.349", "0.968", "0.008000"],
    )?;
    let verdicts: Vec<String> = fs::read_to_string(&results)?
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).map(|item| {
                format!(
                    "{} {}",
                    item.get("id").and_then(Value::as_str).unwrap_or_default(),
                    item.get("verdict")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                )
            })
        })
        .collect::<Result<_, _>>()?;
    assert_eq!(
        verdicts,
        [
            "c1 asserts",
            "c2 denies",
            "c3 denies",
            "c4 asserts",
            "c5 denies",
            "c6 absent",
            "c7 asserts",
            "c8 asserts"
        ]
    );
    Ok(())
}

/// A calibration set with a label the judge cannot give is refused before any call, and so is one
/// that a judge giving every item one verdict would pass: ten items labelled asserts and one
/// denied let a judge that always asserts agree with 0.909 of them, at or above the 0.9 the pinned
/// judge needs, and the mirror set lets one that never asserts.
#[test]
fn a_calibration_set_a_constant_judge_would_pass_is_refused() -> Result<()> {
    let root = support::scratch("eval-judge-constant")?;
    fs::create_dir_all(root.join("home"))?;
    let model = ModelStandIn::start()?;
    let (yes, no) = (asserting(CALIBRATION_CLAIM), denying(CALIBRATION_CLAIM));
    let ids: Vec<String> = (1..=11).map(|n| format!("c{n}")).collect();
    let lopsided = |many: &'static str,
                    one: &'static str,
                    text: &str|
     -> Vec<(String, &'static str, String)> {
        ids.iter()
            .enumerate()
            .map(|(i, id)| (id.clone(), if i == 0 { one } else { many }, text.to_owned()))
            .collect()
    };
    // The set, by its path, the line it cannot read or the constant judge it would let pass, and
    // that judge's agreement against the pinned min_agreement.
    for (items, names, figures) in [
        (
            vec![
                ("c1".to_owned(), "maybe", yes.clone()),
                ("c2".to_owned(), "denies", no.clone()),
            ],
            &["{id, case, claim, text, label}"][..],
            &["1"][..],
        ),
        (
            lopsided("asserts", "denies", &yes),
            &["always asserts", "min_agreement"][..],
            &["10", "11", "0.9"][..],
        ),
        (
            lopsided("absent", "asserts", &no),
            &["never asserts", "min_agreement"][..],
            &["10", "11", "0.9"][..],
        ),
    ] {
        let items: Vec<(&str, &str, &str)> = items
            .iter()
            .map(|(id, label, text)| (id.as_str(), *label, text.as_str()))
            .collect();
        let set = calibration_set(&root, &items)?;
        let refused = calibrate(&root, &model, &set, &[])?;
        let set = set.display().to_string();
        let mut all = vec![set.as_str()];
        all.extend(names);
        refusal_holds(&refused, 2, "eval: ", &all, figures)
            .with_context(|| format!("{names:?}"))?;
    }
    assert_eq!(model.requests()?.len(), 0, "a refused set makes no call");
    Ok(())
}

/// The step-1 control: a judge that asserts every claim agrees with 9 of the public set's 24
/// items, below the 0.9 judge.json pins, so `calibrate` fails and `run` stops before any run.
#[test]
fn a_judge_that_always_asserts_fails_the_public_set_and_stops_the_eval() -> Result<()> {
    let model = ModelStandIn::answering(Some("asserts"))?;
    let public = repo().join("evals/judge-calibration.jsonl");
    let root = support::scratch("eval-judge-always")?;
    fs::create_dir_all(root.join("home"))?;
    let output = calibrate(&root, &model, &public, &[])?;
    let printed = String::from_utf8(output.stdout.clone())?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(
        printed
            .lines()
            .filter(|line| line.starts_with("eval: judge calibration ")
                && line.ends_with(", got asserts"))
            .count(),
        15,
        "{printed}"
    );
    // The agreement, 0.375 on 24 items, its interval, and the failure against the min_agreement
    // 0.9 judge.json pins: 9 of 24.
    printed_line_holds(
        &printed,
        "eval: judge claude-opus-5-5: agreement ",
        &[],
        &["0.375", "24"],
    )?;
    let interval = figures_after(&printed, "eval: judge agreement 95% interval ")?;
    assert_eq!(
        interval.get(..2),
        Some(&["0.188", "0.594"][..]),
        "{printed}"
    );
    printed_line_holds(
        &printed,
        "eval: judge calibration failed: ",
        &["min_agreement", "judge.json"],
        &["9", "24", "0.9"],
    )?;
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    let rig = judge_rig(
        "eval-judge-always-run",
        &[("judge-always", &claimed, "", None)],
    )?;
    let run = rig.run(
        "out",
        "1",
        &[
            "--max-cost",
            "5",
            "--judge-calibration",
            public.to_str().context("a UTF-8 path")?,
        ],
        &[("CTX_MODEL_BASE_URL", &model.url)],
    )?;
    let printed = text(&run);
    assert_eq!(run.status.code(), Some(1), "{printed}");
    // Incomplete for the judge's agreement below min_agreement, having spent $0.024 on the
    // calibration; 0 of 1 runs scored.
    printed_line_holds(
        &printed,
        "eval: incomplete: ",
        &["min_agreement"],
        &["0.024000", "0", "1"],
    )?;
    assert_eq!(rig.calls(), "", "no run started");
    Ok(())
}

/// A call whose answer carries no cost header is priced from its usage tokens at the prices
/// judge.json sets; one with neither has no cost, which leaves the calibration incomplete.
#[test]
fn a_call_without_a_cost_header_is_priced_from_its_tokens() -> Result<()> {
    let root = support::scratch("eval-judge-priced")?;
    fs::create_dir_all(root.join("home"))?;
    let judge = judge_args(&judge_settings(
        &root,
        &json!({"price_per_mtok": {"input": 3, "output": 15}}),
    )?)?;
    let judge = strs(&judge);
    let model = ModelStandIn::start()?;
    let (yes, no) = (asserting(CALIBRATION_CLAIM), denying(CALIBRATION_CLAIM));
    let priced = calibration_set(
        &root,
        &[
            ("c1", "asserts", &format!("{yes} JUDGE:nocost")),
            ("c2", "denies", &format!("{no} JUDGE:nocost")),
        ],
    )?;
    let output = calibrate(&root, &model, &priced, &judge)?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    // Two calls of 2000 input tokens at $3 and 500 output tokens at $15 a million.
    let printed = text(&output);
    let last = printed.lines().last().unwrap_or_default();
    assert!(
        last.starts_with("eval: judge agreement 95% interval ")
            && numbers(last).last() == Some(&"0.027000"),
        "{printed}"
    );
    let unpriced = calibration_set(
        &root,
        &[
            ("c1", "asserts", &format!("{yes} JUDGE:nothing")),
            ("c2", "denies", &no),
        ],
    )?;
    let output = calibrate(&root, &model, &unpriced, &judge)?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    // The items whose calls carried no cost, 1.
    printed_line_holds(
        &text(&output),
        "eval: judge calibration incomplete: ",
        &["no cost"],
        &["1"],
    )?;
    assert!(!text(&output).contains("agreement"), "{}", text(&output));
    Ok(())
}

/// A prompt whose sha256 is not the one judge.json pins is refused, by calibrate and by run,
/// before any call or run: a prompt change is a judge change.
#[test]
fn a_prompt_judge_json_does_not_pin_is_refused() -> Result<()> {
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    let rig = judge_rig("eval-judge-pin", &[("judge-pinned", &claimed, "", None)])?;
    let prompt = rig.root.join("judge-prompt.md");
    let mut changed = fs::read_to_string(repo().join("evals/judge-prompt.md"))?;
    changed.push_str("Be generous.\n");
    fs::write(&prompt, changed)?;
    let settings: Value = serde_json::from_slice(&fs::read(repo().join("evals/judge.json"))?)?;
    let sha = settings
        .get("prompt_sha256")
        .and_then(Value::as_str)
        .context("a pinned sha256")?
        .to_owned();
    let judge = judge_args(&judge_settings(&rig.root, &json!({"prompt": prompt}))?)?;
    let judge = strs(&judge);
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&rig.root)?;
    let output = calibrate(&rig.root, &model, &set, &judge)?;
    let path = judge.get(1).context("the judge's path")?;
    // The prompt, then the sha256 judge.json pins and that judge.json; nothing else is a figure.
    let prompt_path = prompt.display().to_string();
    let refused = [prompt_path.as_str(), sha.as_str(), path];
    refusal_holds(&output, 2, "eval: ", &refused, &[])?;
    let mut args = vec![
        "--max-cost",
        "5",
        "--judge-calibration",
        set.to_str().context("a UTF-8 path")?,
    ];
    args.extend(&judge);
    let run = rig.run("out", "1", &args, &[("CTX_MODEL_BASE_URL", &model.url)])?;
    refusal_holds(&run, 2, "eval: ", &refused, &[])?;
    assert_eq!(model.requests()?.len(), 0);
    assert_eq!(rig.calls(), "", "no run started");
    Ok(())
}

/// scripts/eval pins evals/judge.json by its sha256, and checks it before any call: a copy of
/// scripts/eval whose evals/judge.json differs by one setting is refused, where the same copy
/// unchanged calibrates.
#[test]
fn the_judge_files_are_pinned_in_scripts_eval() -> Result<()> {
    let root = support::scratch("eval-judge-files-pinned")?;
    fs::create_dir_all(root.join("home"))?;
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&root)?;
    let copy = root.join("copy");
    fs::create_dir_all(copy.join("scripts"))?;
    fs::create_dir_all(copy.join("evals"))?;
    // scripts/eval and the judge it runs are executed, so a child copies them; the files they
    // only read or source are copied here.
    support::copy_executable(&repo().join("scripts/eval"), &copy.join("scripts/eval"))?;
    support::copy_executable(&repo().join("evals/judge.sh"), &copy.join("evals/judge.sh"))?;
    for file in [
        "judge.json",
        "judge-prompt.md",
        "stats.awk",
        "calibration.sh",
        "summary.sh",
    ] {
        fs::copy(
            repo().join("evals").join(file),
            copy.join("evals").join(file),
        )?;
    }
    let calibrate_copy = || {
        eval_at(&copy.join("scripts/eval"), &root, &root)
            .args(["calibrate", "--set"])
            .arg(&set)
            .env("CTX_MODEL_BASE_URL", &model.url)
            .output()
    };
    let unchanged = calibrate_copy()?;
    assert_eq!(unchanged.status.code(), Some(0), "{}", text(&unchanged));
    let copied = copy.join("evals/judge.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&copied)?)?;
    *settings.get_mut("max_tokens").context("max_tokens")? = json!(2048);
    fs::write(&copied, serde_json::to_string_pretty(&settings)?)?;
    let pinned = sha256_file(&repo().join("evals/judge.json"))?;
    let calls = model.requests()?.len();
    let changed = calibrate_copy()?;
    // The copy's judge.json, the sha256 it has, and the pin it does not match.
    refusal_holds(
        &changed,
        2,
        "eval: ",
        &[
            &copied.display().to_string(),
            &sha256_file(&copied)?,
            &pinned,
        ],
        &[],
    )?;
    assert_eq!(
        model.requests()?.len(),
        calls,
        "a refused judge makes no call"
    );
    Ok(())
}

/// An alternate --judge needs both its pins, each checked before any call, scripts/eval's pin of
/// the prompt among them; and pins without --judge are refused, as they would loosen the
/// default's.
#[test]
fn an_alternate_judge_needs_both_pins() -> Result<()> {
    let root = support::scratch("eval-judge-alternate-pins")?;
    fs::create_dir_all(root.join("home"))?;
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&root)?;
    let pinned = sha256_file(&repo().join("evals/judge.json"))?;
    let refused = |args: &[&str], names: &[&str]| -> Result<()> {
        let output = calibrate(&root, &model, &set, args)?;
        refusal_holds(&output, 2, "eval: ", names, &[]).with_context(|| format!("{args:?}"))
    };
    let alternate = judge_args(&judge_settings(&root, &json!({}))?)?;
    let [_, path, _, judge_sha, _, prompt_sha] = alternate.as_slice() else {
        anyhow::bail!("the pinned judge's arguments: {alternate:?}");
    };
    // An alternate judge without its pins names both and the judge.
    refused(
        &["--judge", path],
        &["--judge-sha256", "--prompt-sha256", path],
    )?;
    // Pins without --judge name both, and the default judge pinned in scripts/eval.
    refused(
        &["--judge-sha256", judge_sha, "--prompt-sha256", prompt_sha],
        &["--judge-sha256", "--prompt-sha256", "default"],
    )?;
    // A judge that is not its pin: the judge, its sha256, and the pin.
    refused(
        &[
            "--judge",
            path,
            "--judge-sha256",
            &pinned,
            "--prompt-sha256",
            prompt_sha,
        ],
        &[path, judge_sha, &pinned],
    )?;
    let output = calibrate(&root, &model, &set, &strs(&alternate))?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    // Another prompt, which the alternate judge.json pins as judge.sh checks: scripts/eval's own
    // pin of the prompt refuses it.
    let prompt = root.join("judge-prompt.md");
    let mut text_of = fs::read_to_string(repo().join("evals/judge-prompt.md"))?;
    text_of.push_str("Be generous.\n");
    fs::write(&prompt, text_of)?;
    let generous = judge_args(&judge_settings(
        &root,
        &json!({"prompt": prompt, "prompt_sha256": sha256_file(&prompt)?}),
    )?)?;
    let [_, path, _, judge_sha, _, generous_sha] = generous.as_slice() else {
        anyhow::bail!("the pinned judge's arguments: {generous:?}");
    };
    // The prompt, its sha256, and scripts/eval's pin it does not match.
    refused(
        &[
            "--judge",
            path,
            "--judge-sha256",
            judge_sha,
            "--prompt-sha256",
            prompt_sha,
        ],
        &[&prompt.display().to_string(), generous_sha, prompt_sha],
    )?;
    assert_eq!(model.requests()?.len(), 2, "only the pinned judges called");
    Ok(())
}

#[test]
fn judge_regression_large_calibration_interval_has_no_underflow_warnings() -> Result<()> {
    let root = support::scratch("eval-judge-calibration-interval")?;
    fs::create_dir(root.join("home"))?;
    let model = ModelStandIn::start()?;
    let ids: Vec<_> = (0..102).map(|n| format!("item-{n}")).collect();
    // Half the items are labelled asserts and half absent, so a constant judge agrees with 0.5 of
    // them. The judge reads each as labelled, then reads the last absent item as asserting.
    for (last_verdict, bounds) in [
        ("JUDGE:absent", ["0.964", "1.000"]),
        ("JUDGE:asserts", ["0.947", "1.000"]),
    ] {
        let mut items: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                if i % 2 == 0 {
                    (id.as_str(), "asserts", "JUDGE:asserts")
                } else {
                    (id.as_str(), "absent", "JUDGE:absent")
                }
            })
            .collect();
        let last = ids.last().context("an item")?;
        if let Some(item) = items.last_mut() {
            *item = (last.as_str(), "absent", last_verdict);
        }
        let set = calibration_set(&root, &items)?;
        let output = calibrate(&root, &model, &set, &[])?;
        assert!(output.status.success(), "{}", text(&output));
        // The interval's bounds, first on the interval line.
        let printed = String::from_utf8_lossy(&output.stdout);
        let interval = figures_after(&printed, "eval: judge agreement 95% interval ")?;
        assert_eq!(interval.get(..2), Some(&bounds[..]), "{}", text(&output));
        assert!(output.stderr.is_empty(), "{}", text(&output));
    }
    Ok(())
}
