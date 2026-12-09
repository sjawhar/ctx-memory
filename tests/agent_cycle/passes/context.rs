//! What a pass that reads context hands each chunk: one context read per record, in a file within
//! its bound; and that bound itself, `bound_context`, which a pass's and a thread worker's
//! context files share.

use std::process::Command;

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{maintenance_passes, script_function};
use crate::job_log::field_at as at;
use crate::pass_fixtures::{ensure_succeeded, separate_records, PassRig, EXECUTION};

/// A pass that reads context, revisit, reads each record's context from the context source
/// before its chunk starts, in one `ctx --json context --record <path> --seconds 20` per record,
/// and names the chunk's context file in the prompt; waiting-on reads none and names none.
#[test]
fn only_a_pass_that_uses_context_reads_each_records_context() -> Result<()> {
    let rig = PassRig::new("pass-context", "revisit", &separate_records(3))?;
    let verdict = rig.run("revisit", Some(2))?;
    ensure_succeeded(
        &verdict,
        "the revisit pass's chunks ended with their reports",
    )?;
    let calls: Vec<String> = rig
        .text("context-calls")
        .lines()
        .map(str::to_owned)
        .collect();
    ensure!(
        calls
            == (1..=3)
                .map(|n| format!("context --record questions/q{n}.md --seconds 20"))
                .collect::<Vec<_>>(),
        "the revisit pass did not read each record's context once: {calls:?}"
    );
    let context = rig.session_file(&format!("{EXECUTION}.c1.context.json"))?;
    ensure!(
        at(&context, "/records")
            .as_array()
            .is_some_and(|records| records.len() == 2)
            && context.pointer("/records/0/path") == Some(&json!("questions/q1.md"))
            && context.pointer("/records/0/items/0/ref") == Some(&json!("EX-1")),
        "chunk 1's context file does not hold its two records' context: {context}"
    );
    for (session, prompt) in rig.prompts()? {
        let chunk = session.trim_end_matches('r');
        ensure!(
            prompt.contains(&format!("{chunk}.records.json"))
                && prompt.contains(&format!("{chunk}.context.json"))
                && prompt.contains("skill://ctx-memory-ingest/maintenance/revisit.md"),
            "{session}'s prompt does not name its records and context files: {prompt}"
        );
    }

    let rig = PassRig::new("pass-no-context", "waiting-on", &separate_records(3))?;
    let verdict = rig.run("waiting-on", Some(2))?;
    ensure_succeeded(
        &verdict,
        "the waiting-on pass's chunks ended with their reports",
    )?;
    ensure!(
        rig.text("context-calls").is_empty(),
        "the waiting-on pass read context: {}",
        rig.text("context-calls")
    );
    for (session, prompt) in rig.prompts()? {
        ensure!(
            prompt.contains(&format!("{session}.records.json")) && !prompt.contains("context.json"),
            "{session}'s prompt names a context file, or no records file: {prompt}"
        );
    }
    Ok(())
}

/// The most bytes a chunk's context file holds (`PASS_CONTEXT_BYTES` in `runner/lib/passes.sh`).
const PASS_CONTEXT_BYTES: usize = 196_608;

/// A chunk's context is held under its bound of 196,608 bytes. One that comes to a byte less is
/// written as it is, and no line says anything of it. One of exactly the bound loses the items of
/// its largest entries first, one entry at a time, until it fits: the other entries keep theirs
/// and stay usable, and the job log says which stage it took in one line naming the chunk.
#[test]
fn a_chunks_context_past_its_bound_keeps_the_entries_that_fit_and_says_so() -> Result<()> {
    let small = json!({"ref": "EX-2", "title": "Example item", "status": "done", "links": []});
    let large = |title: &str| json!({"ref": "EX-1", "title": title, "status": "open", "links": []});
    let context_of = |title: &str| {
        json!({"records": [
            {"path": "questions/q1.md", "subjects": ["EX-1"], "items": [large(title)]},
            {"path": "questions/q2.md", "subjects": ["EX-2"], "items": [small]},
        ]})
    };
    let bare = context_of("").to_string().len();
    for bytes in [PASS_CONTEXT_BYTES - 1, PASS_CONTEXT_BYTES] {
        let title = "x".repeat(bytes - bare);
        let written = context_of(&title);
        ensure!(
            written.to_string().len() == bytes,
            "the context is {} bytes, not {bytes}, so this test checks nothing",
            written.to_string().len()
        );
        let rig = PassRig::new("pass-context-bound", "revisit", &separate_records(2))?;
        rig.context_answers(&json!({
            "questions/q1.md": {"subjects": ["EX-1"], "items": [large(&title)]},
            "questions/q2.md": {"subjects": ["EX-2"], "items": [small]},
        }))?;
        let verdict = rig.run("revisit", Some(2))?;
        ensure_succeeded(&verdict, "the revisit chunk ended with its report")?;
        let context = rig.session_file(&format!("{EXECUTION}.c1.context.json"))?;
        let said = verdict.lines_saying("context over its bound");
        if bytes < PASS_CONTEXT_BYTES {
            ensure!(
                context == written && said.is_empty(),
                "a context of {bytes} bytes, within the bound, was changed or said to be over it: \
                 {said:?} {}",
                at(&context, "/records/0/unavailable")
            );
            continue;
        }
        ensure!(
            context
                == json!({"records": [
                    {"path": "questions/q1.md", "subjects": ["EX-1"], "items": [], "unavailable": "context items exceeded the file limit"},
                    {"path": "questions/q2.md", "subjects": ["EX-2"], "items": [small]},
                ]}),
            "the bound did not leave out only the largest entry's items of a context of {bytes} \
             bytes: {}",
            at(&context, "/records/1")
        );
        ensure!(
            said == ["run-cycle: revisit: chunk 1 context over its bound: items left out of 1 of 2 entries"],
            "the bound is not said in one line naming the chunk: {}{}",
            verdict.stdout,
            verdict.stderr
        );
    }
    Ok(())
}

/// `bound_context` over context `context` of entries keyed by `path`, bound `limit`, for a pass:
/// what it answers, and the lines it writes on standard error.
fn bounded(context: &Value, limit: usize) -> Result<(Value, Vec<String>)> {
    let output = Command::new("sh")
        .args(["-eu", "-c"])
        .arg(format!(
            "{}\nbound_context \"$1\" records path \"$2\" pass 'test: chunk 1'",
            script_function("bound_context")?
        ))
        .arg("sh")
        .arg(context.to_string())
        .arg(limit.to_string())
        .output()
        .context("running bound_context")?;
    ensure!(
        output.status.success(),
        "bound_context failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout)?;
    ensure!(
        text.trim_end().len() < limit,
        "bound_context answered {} bytes, past its bound of {limit}",
        text.trim_end().len()
    );
    Ok((
        serde_json::from_str(&text)?,
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .map(str::to_owned)
            .collect(),
    ))
}

/// The line `bound_context` writes when it takes stage `stage` for `test: chunk 1`.
fn stage_line(stage: &str) -> String {
    format!("run-cycle: test: chunk 1 context over its bound: {stage}")
}

/// A context within its bound is answered as it is, with no line.
#[test]
fn the_bound_keeps_a_context_that_fits() -> Result<()> {
    let context =
        json!({"records": [{"path": "a.md", "subjects": ["EX-1"], "items": [{"ref": "EX-1"}]}]});
    let (answer, lines) = bounded(&context, 600)?;
    ensure!(answer == context && lines.is_empty(), "{answer} {lines:?}");
    Ok(())
}

/// Stage 1: the entry with the most item bytes loses its items first, and the next one only when
/// the context still does not fit; an entry that keeps its items is unchanged.
#[test]
fn the_bound_leaves_out_the_largest_items_first_and_keeps_the_rest() -> Result<()> {
    let item = |text: &str| json!({"ref": "EX", "title": text});
    let context = json!({"records": [
        {"path": "a.md", "subjects": ["EX-1"], "items": [item("small")]},
        {"path": "b.md", "subjects": ["EX-2"], "items": [item(&"x".repeat(400))]},
        {"path": "c.md", "subjects": ["EX-3"], "items": [item(&"y".repeat(100))]},
    ]});
    let (answer, lines) = bounded(&context, 600)?;
    ensure!(
        answer
            == json!({"records": [
                {"path": "a.md", "subjects": ["EX-1"], "items": [item("small")]},
                {"path": "b.md", "subjects": ["EX-2"], "items": [], "unavailable": "context items exceeded the file limit"},
                {"path": "c.md", "subjects": ["EX-3"], "items": [item(&"y".repeat(100))]},
            ]}),
        "{answer}"
    );
    ensure!(
        lines == [stage_line("items left out of 1 of 3 entries")],
        "{lines:?}"
    );
    Ok(())
}

/// Stage 2: when every entry has lost its items and the context still does not fit, every entry
/// loses its subjects too.
#[test]
fn the_bound_leaves_out_every_subject_when_no_item_is_left() -> Result<()> {
    let subjects: Vec<String> = (0..20).map(|n| format!("EX-{n:02}")).collect();
    let context = json!({"records": [
        {"path": "a.md", "subjects": subjects, "items": [{"ref": "EX-1"}]},
        {"path": "b.md", "subjects": subjects, "items": [{"ref": "EX-2"}]},
    ]});
    let (answer, lines) = bounded(&context, 400)?;
    let stripped = |path: &str| json!({"path": path, "subjects": [], "items": [], "unavailable": "context exceeded the file limit"});
    ensure!(
        answer == json!({"records": [stripped("a.md"), stripped("b.md")]}),
        "{answer}"
    );
    ensure!(
        lines
            == [
                stage_line("items left out of 2 of 2 entries"),
                stage_line("subjects left out"),
            ],
        "{lines:?}"
    );
    Ok(())
}

/// Stage 3: when the entries pass the bound with no item and no subject, each is only its
/// identity and why it has no context.
#[test]
fn the_bound_keeps_only_each_identity_when_no_subject_is_left() -> Result<()> {
    let path = |n: usize| format!("{n}-{}.md", "p".repeat(64));
    let subjects: Vec<String> = (0..20).map(|n| format!("EX-{n:02}")).collect();
    let context = json!({"records": (0..4).map(|n| json!({"path": path(n), "subjects": subjects, "items": [{"ref": "EX-1"}]})).collect::<Vec<_>>()});
    let stripped = json!({"records": (0..4).map(|n| json!({"path": path(n), "subjects": [], "items": [], "unavailable": "context exceeded the file limit"})).collect::<Vec<_>>()});
    let short = json!({"records": (0..4).map(|n| json!({"path": path(n), "unavailable": "its context is larger than the pass allows"})).collect::<Vec<_>>()});
    ensure!(
        stripped.to_string().len() >= 600 && short.to_string().len() < 600,
        "the entries do not pass the bound with no subject ({} bytes) and fit as identities ({} \
         bytes), so this test checks nothing",
        stripped.to_string().len(),
        short.to_string().len()
    );
    let (answer, lines) = bounded(&context, 600)?;
    ensure!(answer == short, "{answer}");
    ensure!(
        lines
            == [
                stage_line("items left out of 4 of 4 entries"),
                stage_line("subjects left out"),
                stage_line("each entry only its path"),
            ],
        "{lines:?}"
    );
    Ok(())
}

/// Stage 4: when even the identities pass the bound, the whole context is unavailable, in one
/// short answer.
#[test]
fn the_bound_makes_the_whole_context_unavailable_when_identities_do_not_fit() -> Result<()> {
    let path = |n: usize| format!("{n}-{}.md", "p".repeat(120));
    let context = json!({"records": (0..4).map(|n| json!({"path": path(n), "subjects": [], "items": []})).collect::<Vec<_>>()});
    let short = json!({"records": (0..4).map(|n| json!({"path": path(n), "unavailable": "its context is larger than the pass allows"})).collect::<Vec<_>>()});
    ensure!(
        short.to_string().len() >= 600,
        "the identities fit the bound ({} bytes), so this test checks nothing",
        short.to_string().len()
    );
    let (answer, lines) = bounded(&context, 600)?;
    ensure!(
        answer
            == json!({"records": [], "unavailable": "the context is larger than the pass allows"}),
        "{answer}"
    );
    ensure!(
        lines
            == [
                stage_line("subjects left out"),
                stage_line("each entry only its path"),
                stage_line("the whole context unavailable"),
            ],
        "{lines:?}"
    );
    Ok(())
}

/// The daily pass, revisit, is one the runner knows, and it reads context: each of its chunks
/// gets a context file, named in its prompt beside the records file.
#[test]
fn the_revisit_pass_is_known_and_reads_context() -> Result<()> {
    ensure!(
        maintenance_passes()?.contains(&"revisit".to_owned()),
        "run-cycle.sh does not run the revisit pass: {:?}",
        maintenance_passes()?
    );
    let rig = PassRig::new("pass-revisit", "revisit", &separate_records(2))?;
    let verdict = rig.run("revisit", None)?;
    ensure_succeeded(&verdict, "the revisit pass's chunk ended with its report")?;
    let prompts = rig.prompts()?;
    ensure!(
        prompts.len() == 1,
        "two records of separate threads under the default chunk size are not one chunk: {prompts:?}"
    );
    for (session, prompt) in prompts {
        let context = rig.session_file(&format!("{session}.context.json"))?;
        ensure!(
            at(&context, "/records").as_array().map(Vec::len) == Some(2)
                && prompt.contains(&format!("{session}.context.json")),
            "{session} has no context file of its records, or its prompt does not name it: \
             {context} {prompt}"
        );
    }
    Ok(())
}
