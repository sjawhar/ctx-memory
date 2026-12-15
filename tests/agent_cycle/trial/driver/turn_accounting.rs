//! How the trial counts each run's model turns: rate limits and the run-wide input of the 60
//! seconds before each 429, each kind's input tokens a minute with uncached input apart from
//! cache reads, and the turns of a session whose events cannot be read, which are UNKNOWN.

use super::{review_rig, succeeded, RATE_LIMITED_REVIEW_EVENTS};
use anyhow::{Context as _, Result};
use serde_json::{json, Value};
#[test]
fn thread_trial_reports_rate_limits_and_input_per_minute() -> Result<()> {
    let rig = review_rig(Some(1))?;
    std::fs::write(rig.root.join("review-events"), RATE_LIMITED_REVIEW_EVENTS)?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(
        summary.pointer("/runs/B/rate_limited/review"),
        Some(&json!(1))
    );
    // A kind whose turns were read and none limited counts 0, and the turns read are counted.
    assert_eq!(
        summary.pointer("/runs/B/rate_limited/worker"),
        Some(&json!(0))
    );
    assert_eq!(
        summary.pointer("/runs/B/model_turns/review"),
        Some(&json!(3))
    );
    assert_eq!(
        summary.pointer("/runs/B/input_per_minute/review/uncached_per_minute"),
        Some(&json!({"median": 1250, "max": 1250}))
    );
    assert_eq!(
        summary.pointer("/runs/B/input_per_minute/review/cache_read_per_minute"),
        Some(&json!({"median": 9000, "max": 9000}))
    );
    assert_eq!(
        summary.pointer("/runs/B/rate_limit_answers"),
        Some(
            &json!([{"session": "trial-B.r1v1", "kind": "review", "time": "1970-01-01T00:02:05Z",
                "errorStatus": 429, "errorMessage": "rate limit",
                "uncached_per_minute": 1000, "total_per_minute": 10000}])
        )
    );
    Ok(())
}

/// A 429's minute is the minute before it: a turn after the 429 in the same clock minute is
/// not in it, and one in the clock minute before is.
#[test]
fn thread_trial_sums_the_minute_before_each_429() -> Result<()> {
    let rig = review_rig(Some(1))?;
    std::fs::write(
            rig.root.join("review-events"),
            concat!(
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":100000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":2000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":3000}}}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":125000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":179000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":5000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":0}}}\n"
            ),
        )?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(
        summary.pointer("/runs/B/rate_limit_answers/0/uncached_per_minute"),
        Some(&json!(2000))
    );
    assert_eq!(
        summary.pointer("/runs/B/rate_limit_answers/0/total_per_minute"),
        Some(&json!(5000))
    );
    Ok(())
}

/// A 429's minute sums are run-wide: every session's turns in the 60 seconds up to it count,
/// not only its own session's.
#[test]
fn thread_trial_sums_every_sessions_turns_in_a_429s_minute() -> Result<()> {
    let rig = review_rig(Some(1))?;
    std::fs::write(
            rig.root.join("worker-events-trial-B"),
            concat!(
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":100000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":1000}}}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":125000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
            ),
        )?;
    std::fs::write(
            rig.root.join("review-events"),
            concat!(
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":120000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":9000}}}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":130000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
            ),
        )?;
    succeeded(&rig.run(false, false)?)?;
    let sums: Vec<_> = rig
        .json("summary.json")?
        .pointer("/runs/B/rate_limit_answers")
        .and_then(Value::as_array)
        .context("no 429 answers")?
        .iter()
        .map(|a| {
            json!([
                a.get("kind"),
                a.get("uncached_per_minute"),
                a.get("total_per_minute")
            ])
        })
        .collect();
    assert_eq!(
        sums,
        [
            json!(["review", 2000, 12000]),
            json!(["worker", 2000, 12000])
        ]
    );
    Ok(())
}

/// A session of the run with a result whose events cannot be read, with no directory or with
/// its capture left beside an unsealed directory, makes its kind's turn counts UNKNOWN (null)
/// and the 429 list incomplete, never a lower count.
#[test]
fn thread_trial_marks_the_turns_of_an_unread_session_unknown() -> Result<()> {
    for unread in ["missing", "beside"] {
        let rig = review_rig(Some(1))?;
        std::fs::write(rig.root.join("review-events"), RATE_LIMITED_REVIEW_EVENTS)?;
        std::fs::write(rig.root.join("review-unread"), unread)?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        let summary = rig.json("summary.json")?;
        let run = summary.pointer("/runs/B").context("no run B")?;
        assert_eq!(
            run.get("turns_unread"),
            Some(&json!(["trial-B.r1v1"])),
            "{unread}"
        );
        for field in ["model_turns", "rate_limited", "input_per_minute"] {
            assert_eq!(
                run.pointer(&format!("/{field}/review")),
                Some(&Value::Null),
                "{unread} {field}: {run}"
            );
        }
        assert_eq!(
            run.get("rate_limit_answers_complete"),
            Some(&json!(false)),
            "{unread}"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(
                "thread-trial: run B: trial-B.r1v1 has no readable events; its turns are UNKNOWN"
            ),
            "{unread}"
        );
        // The sessions that were read keep their counts.
        assert_eq!(
            run.pointer("/rate_limited/worker"),
            Some(&json!(0)),
            "{unread}"
        );
    }
    // A 429's run-wide minute sums: null while an unread session's interval overlaps the 60
    // seconds up to it, or when an unread session has no interval; exact otherwise.
    let worker_429 = concat!(
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":100000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":1000}}}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":125000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
        );
    let review_429 = concat!(
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":120000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":9000}}}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":130000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
        );
    for (interval, expected) in [
        (r#"{"started":100,"ended":220}"#, json!([null, null])),
        (r#"{"started":1000,"ended":1100}"#, json!([1000, 2000])),
        (r#"{"started":null,"ended":null}"#, json!([null, null])),
        (r#"{"started":125,"ended":200}"#, json!([null, null])),
        (r#"{"started":10,"ended":65}"#, json!([null, null])),
        (r#"{"started":126,"ended":200}"#, json!([1000, 2000])),
        (r#"{"started":10,"ended":64}"#, json!([1000, 2000])),
    ] {
        let rig = review_rig(Some(1))?;
        std::fs::write(rig.root.join("worker-events-trial-B"), worker_429)?;
        std::fs::write(rig.root.join("review-events"), review_429)?;
        std::fs::write(rig.root.join("review-unread"), "missing")?;
        std::fs::write(rig.root.join("review-interval"), interval)?;
        let out = rig.run(false, false)?;
        if interval.contains("null") {
            // thread-report.sh refuses a result with no interval, so the trial fails its cost
            // report and still writes the summary.
            assert!(String::from_utf8_lossy(&out.stderr)
                .contains("thread-trial: run B has an incomplete cost report"));
        } else {
            succeeded(&out)?;
        }
        let summary = rig.json("summary.json")?;
        let answers = summary
            .pointer("/runs/B/rate_limit_answers")
            .and_then(Value::as_array)
            .context("no 429 answers")?;
        let worker = answers
            .iter()
            .find(|a| a.get("kind") == Some(&json!("worker")))
            .context("no worker 429")?;
        assert_eq!(
            json!([
                worker.get("uncached_per_minute"),
                worker.get("total_per_minute")
            ]),
            expected,
            "{interval}: {worker}"
        );
    }
    // Control: every session read, nothing unknown.
    let rig = review_rig(Some(1))?;
    std::fs::write(rig.root.join("review-events"), RATE_LIMITED_REVIEW_EVENTS)?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(summary.pointer("/runs/B/turns_unread"), Some(&json!([])));
    assert_eq!(
        summary.pointer("/runs/B/rate_limit_answers_complete"),
        Some(&json!(true))
    );
    Ok(())
}
