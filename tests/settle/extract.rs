//! `extract.toml`, the tree's transcript list: a broken one never fails `ctx rules` for its other
//! readers, and `ctx sweep` refuses it, so a tree's checks catch it before the pass meets it.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{ran, settle_with_meetings, EXTRACT, SETTLE};

/// The fixture tree, with `settle` appended to its `ctx.toml` and `extract`, when given, as its
/// `extract.toml`.
fn tree_with(
    label: &str,
    settle: &str,
    extract: Option<&str>,
) -> Result<super::support::FixtureTree> {
    let tree = super::support::fixture_tree(label)?;
    let config = std::fs::read_to_string(tree.join("ctx.toml"))?;
    std::fs::write(tree.join("ctx.toml"), format!("{config}\n{settle}"))?;
    if let Some(extract) = extract {
        std::fs::write(tree.join("extract.toml"), extract)?;
    }
    Ok(tree)
}

/// What `ctx --json rules` answers on the tree, as JSON, and its exit code.
fn rules(tree: &std::path::Path) -> Result<(i32, Value)> {
    let run = super::support::ctx_local(tree, &["--json", "rules"])?;
    let answer = serde_json::from_str(&run.stdout).with_context(|| ran(&run))?;
    Ok((run.exit_code, answer))
}

const BROKEN: &str = "[meetings\ntranscript_streams = [\"transcripts-example\"]\n";

/// A broken `extract.toml` never fails `ctx rules`: with the meeting rule the answer gives
/// `settle: null` and a `settle_error` that names the file, as does a meeting rule with no
/// transcript list; without the meeting rule the file is not read at all.
#[test]
fn a_broken_extract_toml_is_the_rules_answers_settle_error() -> Result<()> {
    let with_rule = tree_with("settle-rules-broken", &settle_with_meetings(), Some(BROKEN))?;
    let (exit, answer) = rules(&with_rule)?;
    assert_eq!(exit, 0, "{answer}");
    assert_eq!(
        answer.pointer("/data/settle"),
        Some(&Value::Null),
        "{answer}"
    );
    let error = answer
        .pointer("/data/settle_error")
        .and_then(Value::as_str)
        .context("no settle_error")?;
    assert!(error.contains("extract.toml"), "{error}");
    assert!(answer.pointer("/data/text").is_some(), "{answer}");

    let unlisted = tree_with("settle-rules-unlisted", &settle_with_meetings(), None)?;
    let (exit, answer) = rules(&unlisted)?;
    assert_eq!(exit, 0, "{answer}");
    assert_eq!(
        answer.pointer("/data/settle"),
        Some(&Value::Null),
        "{answer}"
    );
    let error = answer
        .pointer("/data/settle_error")
        .and_then(Value::as_str)
        .context("no settle_error")?;
    assert!(
        error.contains("extract.toml") && error.contains("transcript_streams"),
        "{error}"
    );

    let without_rule = tree_with("settle-rules-no-meeting", SETTLE, Some(BROKEN))?;
    let (exit, answer) = rules(&without_rule)?;
    assert_eq!(exit, 0, "{answer}");
    assert_eq!(
        answer.pointer("/data/settle/table/people"),
        Some(&json!(["Ada Lovelace"])),
        "{answer}"
    );
    assert_eq!(answer.pointer("/data/settle_error"), None, "{answer}");

    let listed = tree_with(
        "settle-rules-listed",
        &settle_with_meetings(),
        Some(EXTRACT),
    )?;
    let (exit, answer) = rules(&listed)?;
    assert_eq!(exit, 0, "{answer}");
    assert_eq!(
        answer.pointer("/data/settle/transcript_streams"),
        Some(&json!(["transcripts-example"])),
        "{answer}"
    );
    Ok(())
}

/// `ctx sweep` refuses an `extract.toml` that does not parse, or whose transcript list is not a
/// list of strings, naming the file; a good one, or none, passes.
#[test]
fn ctx_sweep_refuses_a_broken_extract_toml() -> Result<()> {
    for (label, extract, passes) in [
        ("settle-sweep-none", None, true),
        ("settle-sweep-good", Some(EXTRACT), true),
        ("settle-sweep-broken", Some(BROKEN), false),
        (
            "settle-sweep-not-a-list",
            Some("[meetings]\ntranscript_streams = \"meet\"\n"),
            false,
        ),
    ] {
        let tree = super::support::FixtureTree::new(super::support::scratch(label)?);
        std::fs::create_dir_all(&tree)?;
        std::fs::write(
            tree.join("ctx.toml"),
            "version = 1\nid = \"sweep-extract\"\n",
        )?;
        std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        if let Some(extract) = extract {
            std::fs::write(tree.join("extract.toml"), extract)?;
        }
        let run = super::support::ctx_local(&tree, &["sweep"])?;
        if passes {
            assert_eq!(run.exit_code, 0, "{label}: {}", ran(&run));
        } else {
            assert_ne!(run.exit_code, 0, "{label}: {}", ran(&run));
            assert!(
                run.stderr.contains("extract.toml") || run.stdout.contains("extract.toml"),
                "{label}: {}",
                ran(&run)
            );
        }
    }
    Ok(())
}
