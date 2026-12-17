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
use super::{eval_at, repo, support, text};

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
    assert_eq!(
        String::from_utf8(output.stdout)?.lines().collect::<Vec<_>>(),
        [
            "eval: judge calibration c3: want asserts, got denies".to_owned(),
            "eval: judge calibration c4: want absent, got asserts".to_owned(),
            "eval: judge claude-opus-5-5: agreement 0.750 on 8 labelled assertions and denials"
                .to_owned(),
            format!("eval: judge agreement 95% interval 0.349–0.968, prompt {prompt}, calibration $0.008000"),
        ]
    );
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
    for (items, want) in [
        (
            vec![
                ("c1".to_owned(), "maybe", yes.clone()),
                ("c2".to_owned(), "denies", no.clone()),
            ],
            "line 1 is not {id, case, claim, text, label}",
        ),
        (
            lopsided("asserts", "denies", &yes),
            "lets a judge that always asserts agree with 10 of its 11 items, at or above the min_agreement 0.9 the judge pins",
        ),
        (
            lopsided("absent", "asserts", &no),
            "lets a judge that never asserts agree with 10 of its 11 items, at or above the min_agreement 0.9 the judge pins",
        ),
    ] {
        let items: Vec<(&str, &str, &str)> = items
            .iter()
            .map(|(id, label, text)| (id.as_str(), *label, text.as_str()))
            .collect();
        let refused = calibrate(&root, &model, &calibration_set(&root, &items)?, &[])?;
        assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
        assert!(text(&refused).contains(want), "{want}: {}", text(&refused));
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
    for line in [
        "eval: judge claude-opus-5-5: agreement 0.375 on 24 labelled assertions and denials\n",
        "eval: judge agreement 95% interval 0.188–0.594, prompt ",
        "eval: judge calibration failed: agreement 9 of 24 is below the min_agreement 0.9 judge.json pins",
    ] {
        assert!(printed.contains(line), "{line}: {printed}");
    }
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
    assert!(
        printed.contains("eval: incomplete: the judge agreed less with the calibration set than judge.json's min_agreement; spent $0.024000 in all; 0 of 1 runs scored, so no summary"),
        "{printed}"
    );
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
    assert!(
        text(&output).ends_with(", calibration $0.027000\n"),
        "{}",
        text(&output)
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
    assert!(
        text(&output)
            .contains("eval: judge calibration incomplete: the calls of 1 items carried no cost"),
        "{}",
        text(&output)
    );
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
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert!(
        text(&output).contains("has sha256 ")
            && text(&output).contains(&format!("not the {sha} that {path} pins")),
        "{}",
        text(&output)
    );
    let mut args = vec![
        "--max-cost",
        "5",
        "--judge-calibration",
        set.to_str().context("a UTF-8 path")?,
    ];
    args.extend(&judge);
    let run = rig.run("out", "1", &args, &[("CTX_MODEL_BASE_URL", &model.url)])?;
    assert_eq!(run.status.code(), Some(2), "{}", text(&run));
    assert!(
        text(&run).contains(&format!("not the {sha} that {path} pins")),
        "{}",
        text(&run)
    );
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
    fs::copy(repo().join("scripts/eval"), copy.join("scripts/eval"))?;
    for file in [
        "judge.sh",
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
    assert_eq!(changed.status.code(), Some(2), "{}", text(&changed));
    assert!(
        text(&changed).contains(&format!(
            "have sha256 {}, not the pinned {pinned}",
            sha256_file(&copied)?
        )),
        "{}",
        text(&changed)
    );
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
    let refused = |args: &[&str], want: &str| -> Result<()> {
        let output = calibrate(&root, &model, &set, args)?;
        assert_eq!(output.status.code(), Some(2), "{want}: {}", text(&output));
        assert!(text(&output).contains(want), "{want}: {}", text(&output));
        Ok(())
    };
    let alternate = judge_args(&judge_settings(&root, &json!({}))?)?;
    let [_, path, _, judge_sha, _, prompt_sha] = alternate.as_slice() else {
        anyhow::bail!("the pinned judge's arguments: {alternate:?}");
    };
    refused(
        &["--judge", path],
        "an alternate --judge needs --judge-sha256 and --prompt-sha256",
    )?;
    refused(
        &["--judge-sha256", judge_sha, "--prompt-sha256", prompt_sha],
        "--judge-sha256 and --prompt-sha256 pin an alternate --judge",
    )?;
    refused(
        &[
            "--judge",
            path,
            "--judge-sha256",
            &pinned,
            "--prompt-sha256",
            prompt_sha,
        ],
        &format!("the judge settings {path} have sha256 {judge_sha}, not the pinned {pinned}"),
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
    refused(
        &[
            "--judge",
            path,
            "--judge-sha256",
            judge_sha,
            "--prompt-sha256",
            prompt_sha,
        ],
        &format!(
            "the judge prompt {} has sha256 {generous_sha}, not the pinned {prompt_sha}",
            prompt.display()
        ),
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
    for (last_verdict, want) in [
        (
            "JUDGE:absent",
            "eval: judge agreement 95% interval 0.964–1.000, prompt ",
        ),
        (
            "JUDGE:asserts",
            "eval: judge agreement 95% interval 0.947–1.000, prompt ",
        ),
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
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(want),
            "{}",
            text(&output)
        );
        assert!(output.stderr.is_empty(), "{}", text(&output));
    }
    Ok(())
}
