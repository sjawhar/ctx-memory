//! The judge's output in a run's directory (`scripts/eval run`): the files the judging writes, and
//! how they reach a directory the runner shares.

use std::fs;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::judge::{agreeing_set, ModelStandIn, CLAIM};
use super::rig::{judge_rig, RECORD};
use super::text;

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
