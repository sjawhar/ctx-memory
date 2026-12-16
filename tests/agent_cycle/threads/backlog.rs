//! Backlog age and counts reported after a pending read: the line on standard error, whose four
//! forms deployment alerts read word for word, and `backlog_age`, the age the runner's batching
//! gate reads.

use anyhow::Result;
use serde_json::{json, Value};

use crate::thread_fixtures::Harness;

/// What `report_backlog` makes of `pending` at `clock`, the `date +%s` the harness answers: the
/// line it writes to standard error and the value it leaves in `backlog_age`. `backlog_age` holds
/// `stale` before the call, as an earlier read leaves a value, so a reading the function does not
/// set shows as `stale`.
fn report(pending: &Value, clock: &Value) -> Result<(String, String)> {
    let h = Harness::new("backlog")?;
    h.put("clock", clock)?;
    h.put("backlog", pending)?;
    let out = h.run(
        "backlog_age=stale\n\
         report_backlog \"$(cat \"$TEST_ROOT/backlog\")\" >\"$TEST_ROOT/report-stdout\"\n\
         printf '%s' \"$backlog_age\"",
    )?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read(h.root.join("report-stdout"))?, [] as [u8; 0]);
    Ok((
        String::from_utf8(out.stderr)?,
        String::from_utf8(out.stdout)?,
    ))
}

fn window(id: &str, end: Option<&str>, pointers: &[&str]) -> Value {
    let mut w = serde_json::Map::new();
    w.insert("window".into(), json!(id));
    w.insert("listed_pointers".into(), json!(pointers));
    if let Some(end) = end {
        w.insert("window_end".into(), json!(end));
    }
    Value::Object(w)
}

#[test]
fn the_backlog_line_names_the_oldest_window_with_a_listed_message() -> Result<()> {
    let pending = json!({"data":{"windows":[
        window("20261212T000000Z-0000", Some("2026-12-12T00:00:00Z"), &[]),
        window("20261212T001500Z-0000", Some("2026-12-12T00:15:00Z"), &["a", "b"]),
        window("20261212T003000Z-0001", Some("2026-12-12T00:30:00Z"), &["c"])
    ],"later_windows":4}});
    assert_eq!(report(&pending, &json!(1_797_041_880))?, (
        "run-cycle: backlog: oldest waiting message in window 20261212T001500Z-0000; 3 listed message(s) in 3 window(s), 4 later window(s); 7380 s old\n".to_owned(),
        "7380".to_owned()
    ));
    Ok(())
}

#[test]
fn the_backlog_line_says_nothing_waits_when_no_window_lists_a_message() -> Result<()> {
    for windows in [
        vec![],
        vec![window("w1", None, &[]), window("w2", None, &[])],
    ] {
        assert_eq!(
            report(
                &json!({"data":{"windows":windows,"later_windows":0}}),
                &json!(1_797_041_880)
            )?,
            (
                "run-cycle: backlog: no message waits; 0 s old\n".to_owned(),
                "0".to_owned()
            )
        );
    }
    Ok(())
}

#[test]
fn the_backlog_line_says_unknown_when_only_empty_windows_are_read_and_later_ones_wait() -> Result<()>
{
    let pending = json!({"data":{"windows":[window("w1", None, &[]), window("w2", None, &[])],"later_windows":5}});
    assert_eq!(report(&pending, &json!(1_797_041_880))?, (
        "run-cycle: backlog: unknown: 2 listed window(s) hold no new message and 5 later window(s) were not read\n".to_owned(),
        String::new()
    ));
    Ok(())
}

#[test]
fn a_window_end_with_fractions_of_a_second_is_read() -> Result<()> {
    let pending =
        json!({"data":{"windows":[window("w1", Some("2026-12-12T00:15:00.123456Z"), &["a"])]}});
    assert_eq!(report(&pending, &json!(1_797_034_560))?, (
        "run-cycle: backlog: oldest waiting message in window w1; 1 listed message(s) in 1 window(s), 0 later window(s); 60 s old\n".to_owned(),
        "60".to_owned()
    ));
    Ok(())
}

#[test]
fn a_window_end_after_the_clock_reads_zero() -> Result<()> {
    let pending = json!({"data":{"windows":[window("w1", Some("2026-12-12T00:15:00Z"), &["a"])]}});
    assert_eq!(report(&pending, &json!(1_797_034_000))?, (
        "run-cycle: backlog: oldest waiting message in window w1; 1 listed message(s) in 1 window(s), 0 later window(s); 0 s old\n".to_owned(),
        "0".to_owned()
    ));
    Ok(())
}

#[test]
fn an_answer_without_window_end_is_unknown_and_the_function_succeeds() -> Result<()> {
    let pending = json!({"data":{"windows":[window("w1", None, &["a"])]}});
    assert_eq!(
        report(&pending, &json!(1_797_041_880))?,
        (
            "run-cycle: backlog: unknown: the pending answer gives no readable window_end\n"
                .to_owned(),
            String::new()
        )
    );
    Ok(())
}

/// A clock that does not answer a whole number of seconds, and an answer that is not JSON, are
/// each the unknown form, with no age, whatever an earlier read left in `backlog_age`.
#[test]
fn an_unreadable_clock_or_answer_is_unknown_with_no_age() -> Result<()> {
    let pending = json!({"data":{"windows":[window("w1", Some("2026-12-12T00:15:00Z"), &["a"])]}});
    let unknown = (
        "run-cycle: backlog: unknown: the pending answer gives no readable window_end\n".to_owned(),
        String::new(),
    );
    assert_eq!(report(&pending, &json!("not a clock"))?, unknown);
    assert_eq!(
        report(&json!("not an answer"), &json!(1_797_041_880))?,
        unknown
    );
    Ok(())
}
