use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use crate::thread_fixtures::{stage_round, Harness};

#[test]
fn last_cross_session_cannot_acknowledge_an_earlier_chunks_note() -> Result<()> {
    let h = Harness::new("thread-cross-earlier-ack")?;
    stage_round(&h)?;
    let notes = json!([
        {"thread":"A","record":"decisions/a.md","pointer":"echo:C0EXAMPLE01/1","change":"update"},
        {"thread":"A","record":"decisions/b.md","pointer":"echo:C0EXAMPLE01/1","change":"update"},
        {"thread":"A","record":"decisions/c.md","pointer":"echo:C0EXAMPLE01/1","change":"update"},
        {"thread":"B","record":"decisions/d.md","pointer":"echo:C0EXAMPLE01/2","change":"update"}
    ]);
    let result = json!({
        "applied":[
            {"thread":"A","record":"decisions/a.md","pointer":"echo:C0EXAMPLE01/1"},
            {"thread":"B","record":"decisions/d.md","pointer":"echo:C0EXAMPLE01/2"}
        ],
        "declined":[]
    });
    h.put(
        "answers",
        &json!([
            {"notes":notes},
            {"text":"cross-thread-result {\"applied\":[],\"declined\":[]}\ncross-thread step complete"},
            {"written":["decisions/a.md","decisions/d.md"],"text":format!("cross-thread-result {result}\ncross-thread step complete")}
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    let last = h.get("data/agent-sessions/trial-test.r1x2.round.json")?;
    assert_eq!(
        last.pointer("/earlier/0/record"),
        Some(&json!("decisions/a.md")),
        "{last}"
    );
    assert_eq!(
        last.pointer("/earlier/0/ack"),
        Some(&json!("none")),
        "{last}"
    );
    assert_eq!(
        last.pointer("/notes/0/record"),
        Some(&json!("decisions/d.md")),
        "{last}"
    );

    let report = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    let entries = report.as_array().context("round note report")?;
    let ack = |record: &str| -> Option<&Value> {
        entries
            .iter()
            .find(|note| note.get("record") == Some(&json!(record)))
            .and_then(|note| note.get("ack"))
    };
    assert_eq!(
        ack("decisions/a.md"),
        Some(&json!("none")),
        "{report}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        ack("decisions/d.md"),
        Some(&json!("applied")),
        "{report}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
