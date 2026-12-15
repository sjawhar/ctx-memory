//! What the trial reports of run B's review phase: review costs, the drain of waiting reviews,
//! each reviewer's verdicts, each round's capacity and notes, the reviewers' columns of
//! `c3.tsv`, each put's `kept`, and whether a run, and the projected cost, is complete. The rig
//! and its review fixtures are the driver's.

use super::{
    put_reviews, review_rig, rule_github, succeeded, table, three_batches_of_a, Rig, COMMIT,
};
use anyhow::{ensure, Context as _, Result};
use serde_json::json;

/// The `c3.tsv` value of column `name` for `record`.
fn c3_value(rig: &Rig, record: &str, name: &str) -> Result<String> {
    let rows = table(rig, "c3.tsv")?;
    let header = rows.first().context("no header")?;
    let column = header
        .iter()
        .position(|h| h == name)
        .with_context(|| format!("c3.tsv has no column {name}"))?;
    rows.iter()
        .find(|r| r.first().map(String::as_str) == Some(record))
        .and_then(|r| r.get(column))
        .cloned()
        .with_context(|| format!("c3.tsv has no {name} for {record}"))
}

#[test]
fn thread_trial_counts_review_sessions_apart() -> Result<()> {
    let rig = review_rig(Some(1))?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(summary.pointer("/runs/B/worker_cost"), Some(&json!(1)));
    assert_eq!(summary.pointer("/runs/B/review_cost"), Some(&json!(1.25)));
    assert_eq!(summary.pointer("/runs/B/review_sessions"), Some(&json!(1)));
    assert_eq!(summary.pointer("/runs/B/threads"), Some(&json!(2)));
    assert_eq!(
        summary.pointer("/review_cost_per_thread"),
        Some(&json!(0.625))
    );
    assert_eq!(
        summary.pointer("/review_isolation_failed"),
        Some(&json!([]))
    );
    Ok(())
}

/// The projected daily cost counts the review phase as the ingest runs it: run B's review cost
/// per thread (1.25 over its 2 threads) is added to run A's worker cost per thread (0.5), with
/// no cross-thread cost, for each of the 3 threads a day.
#[test]
fn thread_trial_projects_daily_cost_with_run_bs_review_cost() -> Result<()> {
    let rig = review_rig(Some(1))?;
    succeeded(&rig.run(false, false)?)?;
    let projection = rig.json("projection.json")?;
    assert_eq!(
        projection.get("review_cost_per_thread"),
        Some(&json!(0.625))
    );
    assert_eq!(projection.get("cost_per_day"), Some(&json!(3.375)));
    Ok(())
}

#[test]
fn thread_trial_drains_waiting_reviews_after_a_runs_last_batch() -> Result<()> {
    let rig = review_rig(Some(2))?;
    let out = rig.run(false, false)?;
    succeeded(&out)?;
    assert_eq!(
        std::fs::read_to_string(rig.root.join("review-calls"))?,
        "trial-B.a1\ntrial-B.a2\n"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("thread-trial: run B: review drain 1: 1 review(s) waiting before, 1 after"),
        "{stdout}"
    );
    assert!(
        stdout.contains("thread-trial: run B: review drain 2: 1 review(s) waiting before, 0 after"),
        "{stdout}"
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/runs/B/reviews_waiting"),
        Some(&json!(0))
    );
    // Control: reviews that never drain take three calls, and the run ends with them waiting.
    let rig = review_rig(None)?;
    let out = rig.run(false, false)?;
    succeeded(&out)?;
    assert_eq!(
        std::fs::read_to_string(rig.root.join("review-calls"))?,
        "trial-B.a1\ntrial-B.a2\ntrial-B.a3\n"
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/runs/B/reviews_waiting"),
        Some(&json!(1))
    );
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("thread-trial: run B ended with 1 review(s) waiting: decisions/other.md"));
    Ok(())
}

#[test]
fn thread_trial_prints_each_reviewers_verdicts() -> Result<()> {
    let rig = review_rig(Some(1))?;
    let out = rig.run(false, false)?;
    succeeded(&out)?;
    assert_eq!(
            table(&rig, "review-verdicts.tsv")?,
            [
                "run\tsession\tworker\trecord\tworker_verdict\tverdict\treason\tevidence\tcited_after",
                "B\ttrial-B.r1v1\ttrial-B.r1w1\tdecisions/example.md\tclosed:settled\tconfirmed\tcurrent\techo:C0EXAMPLE01/reply\t-",
                "B\ttrial-B.r1v1\ttrial-B.r1w1\tdecisions/other.md\tunchanged:current\tchanged\tsettled\techo:C0EXAMPLE01/reply\tn",
                "B\ttrial-B.r1v1\ttrial-B.r1w1\tdecisions/other.md\tunchanged:current\tnone\t-\t-\t-",
            ]
            .map(|line| line.split('\t').map(str::to_owned).collect::<Vec<_>>())
        );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("thread-trial: begin review-verdicts.tsv")
    );
    // A changed verdict whose evidence the record at B's head cites.
    let rig = review_rig(Some(1))?;
    std::fs::write(rig.root.join("cited-evidence"), "")?;
    succeeded(&rig.run(false, false)?)?;
    let rows = table(&rig, "review-verdicts.tsv")?;
    let other = rows
        .iter()
        .find(|row| row.get(3).map(String::as_str) == Some("decisions/other.md"))
        .context("no other.md row")?;
    assert_eq!(
        other.get(7..).map(<[String]>::to_vec),
        Some(vec!["echo:C0EXAMPLE09/x".to_owned(), "y".to_owned()])
    );
    Ok(())
}

#[test]
fn thread_trial_prints_each_rounds_review_capacity() -> Result<()> {
    let rig = review_rig(Some(1))?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
            table(&rig, "review-capacity.tsv")?,
            [
                "run\tcall\tround\tdemand_records\tdemand_sessions\twaves\tsessions_run\twave_minutes\twaiting_after\trate_limited\tisolation",
                "B\t0\t1\t2\t1\t1\t1\t15\t1\t0\tpassed",
            ]
            .map(|line| line.split('\t').map(str::to_owned).collect::<Vec<_>>())
        );
    Ok(())
}

/// A round whose review phase found its isolation check failing is named in the summary; the
/// control, a round that passed it, is `thread_trial_counts_review_sessions_apart`'s `[]`.
#[test]
fn thread_trial_names_each_round_whose_review_isolation_failed() -> Result<()> {
    let rig = review_rig(Some(1))?;
    std::fs::write(rig.root.join("isolation-failed"), "")?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
        rig.json("summary.json")?
            .pointer("/review_isolation_failed"),
        Some(&json!(["trial-B.r1.review-round.json"]))
    );
    Ok(())
}

#[test]
fn thread_trial_prints_each_notes_acknowledgement() -> Result<()> {
    let rig = review_rig(Some(1))?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
            table(&rig, "notes.tsv")?,
            [
                "run\tround_file\tthread\trecord\tpointer\tfor\tchange\tack\treason\tsession",
                "B\ttrial-B.r1.notes.json\techo:C0EXAMPLE01\tdecisions/example.md\techo:C0EXAMPLE01/reply\t-\tsettle\tapplied\t-\ttrial-B.r1x",
                "B\ttrial-B.r1.notes.json\techo:C0EXAMPLE01\tdecisions/other.md\techo:C0EXAMPLE01/reply\techo:C0EXAMPLE01/old\tupdate\tdeclined\tcontext-only\ttrial-B.r1x",
            ]
            .map(|line| line.split('\t').map(str::to_owned).collect::<Vec<_>>())
        );
    Ok(())
}

#[test]
fn thread_trial_adds_the_reviewers_verdicts_and_waiting_reviews_to_c3() -> Result<()> {
    let rig = review_rig(None)?;
    succeeded(&rig.run(false, false)?)?;
    let rows = table(&rig, "c3.tsv")?;
    let header = rows.first().context("no header")?;
    let column = |name: &str| header.iter().position(|h| h == name);
    let review = column("review_B").context("no review_B")?;
    assert_eq!(column("review_verdicts_B"), Some(review + 1));
    assert_eq!(column("review_waiting_B"), Some(review + 2));
    assert_eq!(column("unjudged_B"), Some(review + 3));
    assert_eq!(column("settling_note_left_B"), Some(review + 4));
    let row = |record: &str| {
        rows.iter()
            .find(|r| r.first().map(String::as_str) == Some(record))
    };
    let example = row("decisions/example.md").context("no example row")?;
    assert_eq!(
        example.get(review + 1).map(String::as_str),
        Some("confirmed:current")
    );
    assert_eq!(example.get(review + 2).map(String::as_str), Some("n"));
    let other = row("decisions/other.md").context("no other row")?;
    assert_eq!(
        other.get(review + 1).map(String::as_str),
        Some("changed:settled;none:-")
    );
    assert_eq!(other.get(review + 2).map(String::as_str), Some("y"));
    assert_eq!(
        other
            .get(column("treatment").context("no treatment")?)
            .map(String::as_str),
        Some("candidate")
    );
    Ok(())
}

#[test]
fn thread_trial_prints_each_puts_kept() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("kept"), "")?;
    succeeded(&rig.run(false, false)?)?;
    let rows = table(&rig, "changes.tsv")?;
    assert_eq!(
        rows.first().and_then(|h| h.last()).map(String::as_str),
        Some("kept")
    );
    assert!(rows
        .iter()
        .any(|r| r.join("\t")
            == "C\ttrial-C.r1w1\tworker\t1\tdecisions/example.md\tfalse\tequivalent"));
    assert!(rows
        .iter()
        .any(|r| r.join("\t") == "A\ttrial-A.r1w1\tworker\t1\tdecisions/other.md\ttrue\t-"));
    Ok(())
}

/// One batch writes no worker result while the others do all their threads: the results
/// name only the threads they did, so the run is complete only against the trial's threads.
#[test]
fn thread_trial_marks_a_run_missing_a_batch_result_incomplete() -> Result<()> {
    let rig = Rig::new()?;
    three_batches_of_a(&rig)?;
    std::fs::write(rig.root.join("no-result-trial-A.a1"), "")?;
    let out = rig.run(false, false)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(
        summary.pointer("/runs/A/done"),
        Some(&json!(5)),
        "{summary}"
    );
    assert_eq!(summary.pointer("/runs/A/complete"), Some(&json!(false)));
    assert_eq!(
        rig.json("projection.json")?.pointer("/cost_complete"),
        Some(&json!(false))
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains(
            "thread-trial: run A incomplete: 5 of 9 threads done; its per-thread cost is not a measurement"
        ));
    Ok(())
}

#[test]
fn thread_trial_marks_an_incomplete_run() -> Result<()> {
    for undone in [true, false] {
        let rig = Rig::new()?;
        std::fs::write(
                rig.root.join("threads.txt"),
                "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\necho:C0EXAMPLE03/reply\necho:C0EXAMPLE04/reply\n",
            )?;
        if undone {
            std::fs::write(rig.root.join("undone-trial-A"), "echo:C0EXAMPLE04")?;
        }
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        let line = "thread-trial: run A incomplete: 3 of 4 threads done; its per-thread cost is not a measurement";
        assert_eq!(
            String::from_utf8_lossy(&out.stderr).contains(line),
            undone,
            "{undone}"
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/A/complete"),
            Some(&json!(!undone))
        );
        assert_eq!(
            rig.json("projection.json")?.pointer("/cost_complete"),
            Some(&json!(!undone))
        );
    }
    // A run with no session result did none of the trial's threads.
    let rig = Rig::new()?;
    std::fs::write(
            rig.root.join("threads.txt"),
            "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\necho:C0EXAMPLE03/reply\necho:C0EXAMPLE04/reply\n",
        )?;
    std::fs::write(rig.root.join("no-results"), "")?;
    let out = rig.run(false, false)?;
    assert!(String::from_utf8_lossy(&out.stderr).contains(
            "thread-trial: run A incomplete: 0 of 4 threads done; its per-thread cost is not a measurement"
        ));
    Ok(())
}

/// The runner drops a review after its attempts: two sessions that each left the record without a
/// verdict, as sessions stopped at their time limit leave one, or two chunks whose inputs could not
/// be built, which run no session at all. Either way a review map of run B names the record, B's
/// thread state lists it no more, and no B verdict for it is other than `none`, so `c3.tsv` reads
/// it `abandoned`, not `n`. A record no map names, or a map names and a review judged, reads `n`.
#[test]
fn thread_trial_marks_a_review_the_runner_abandoned() -> Result<()> {
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(rig.root.join("review-abandoned"), "")?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
        c3_value(&rig, "decisions/other.md", "review_verdicts_B")?,
        "none:-;none:-"
    );
    assert_eq!(
        c3_value(&rig, "decisions/other.md", "review_waiting_B")?,
        "abandoned"
    );
    assert_eq!(
        c3_value(&rig, "decisions/example.md", "review_waiting_B")?,
        "n"
    );
    // No session: the inputs of both chunks could not be built, so there is no verdict row.
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(rig.root.join("review-inputs-failed"), "")?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
        c3_value(&rig, "decisions/other.md", "review_verdicts_B")?,
        "-"
    );
    assert_eq!(
        c3_value(&rig, "decisions/other.md", "review_waiting_B")?,
        "abandoned"
    );
    assert_eq!(
        c3_value(&rig, "decisions/example.md", "review_waiting_B")?,
        "n"
    );
    let rig = review_rig(Some(1))?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
        c3_value(&rig, "decisions/other.md", "review_verdicts_B")?,
        "changed:settled;none:-"
    );
    assert_eq!(
        c3_value(&rig, "decisions/other.md", "review_waiting_B")?,
        "n"
    );
    // The review's map names example.md too, and the review confirmed it.
    assert_eq!(
        c3_value(&rig, "decisions/example.md", "review_waiting_B")?,
        "n"
    );
    Ok(())
}

/// The projected daily cost takes run A's worker cost and run B's cross-thread and review costs,
/// so it is complete only when both runs did all their threads and B ended with no review waiting
/// and none dropped.
#[test]
fn thread_trial_marks_the_cost_incomplete_when_run_b_is() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("undone-trial-B"), "echo:C0EXAMPLE02")?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(summary.pointer("/runs/A/complete"), Some(&json!(true)));
    assert_eq!(summary.pointer("/runs/B/complete"), Some(&json!(false)));
    assert_eq!(
        rig.json("projection.json")?.get("cost_complete"),
        Some(&json!(false))
    );
    // Both runs complete, and a review still waiting when B ends.
    let rig = review_rig(None)?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(summary.pointer("/runs/B/complete"), Some(&json!(true)));
    assert_eq!(summary.pointer("/runs/B/reviews_waiting"), Some(&json!(1)));
    assert_eq!(
        rig.json("projection.json")?.get("cost_complete"),
        Some(&json!(false))
    );
    // Both runs complete and no review waiting, but B dropped a review it never ran.
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(rig.root.join("review-inputs-failed"), "")?;
    succeeded(&rig.run(false, false)?)?;
    let summary = rig.json("summary.json")?;
    assert_eq!(summary.pointer("/runs/A/complete"), Some(&json!(true)));
    assert_eq!(summary.pointer("/runs/B/complete"), Some(&json!(true)));
    assert_eq!(summary.pointer("/runs/B/reviews_waiting"), Some(&json!(0)));
    assert_eq!(
        rig.json("projection.json")?.get("cost_complete"),
        Some(&json!(false))
    );
    Ok(())
}

/// B's thread state when it ends, with `notes` and `failed` as the runner keeps them.
fn b_thread_state(notes: &serde_json::Value, failed: &serde_json::Value) -> String {
    json!({"version": 1, "handled": {}, "failed": failed, "notes": notes}).to_string()
}

/// A note naming the rigs' settling pointer, `echo:C0EXAMPLE01/reply`, with acknowledgement `ack`.
fn settling_note(ack: &serde_json::Value) -> serde_json::Value {
    json!({"thread": "echo:C0EXAMPLE01", "record": "decisions/example.md",
        "pointer": "echo:C0EXAMPLE01/reply", "change": "settle", "ack": ack})
}

/// A note for the record of one of its settling pointers still unacknowledged when run B ends
/// leaves the record unjudged in B, whether no session was ever given it or the cross chunk given
/// it was cut off. A note for another record does not, though both records of the rig settle on
/// that pointer. `settling_note_left_B` counts the cross and gate sessions that finished normally
/// and still left such a note, from the sessions the runner listed for its thread's failures: a
/// chunk cut off by its time limit, or a worker, is not one.
#[test]
fn thread_trial_marks_a_record_whose_settling_note_still_waits_unjudged() -> Result<()> {
    // Never offered: the note for example.md waits, and no session was handed it. other.md's
    // worker finished, and no note for other.md waits.
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(
        rig.root.join("thread-state-B"),
        b_thread_state(&json!([settling_note(&json!(null))]), &json!({})),
    )?;
    succeeded(&rig.run(false, false)?)?;
    for (record, unjudged) in [("decisions/example.md", "y"), ("decisions/other.md", "n")] {
        assert_eq!(c3_value(&rig, record, "unjudged_B")?, unjudged, "{record}");
        assert_eq!(
            c3_value(&rig, record, "settling_note_left_B")?,
            "-",
            "{record}"
        );
    }
    // Handed to a cross chunk, then to a finished worker of its thread, and still waiting: a
    // chunk its time limit stopped (status 1) is capacity, so `-`; a chunk that finished
    // (status 0) and left the note is 1; the finished worker is never counted.
    for (chunk_status, left) in [("1", "-"), ("0", "1")] {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        std::fs::write(
            rig.root.join("thread-state-B"),
            b_thread_state(
                &json!([settling_note(&json!(null))]),
                &failed_in_thread_1(&["trial-B.r1x", "trial-B.r1w1"]),
            ),
        )?;
        std::fs::write(
            rig.root.join("notes-B"),
            json!([handed(&settling_note(&json!("none")), "trial-B.r1x")?]).to_string(),
        )?;
        std::fs::write(rig.root.join("cross-status-B"), chunk_status)?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            c3_value(&rig, "decisions/example.md", "unjudged_B")?,
            "y",
            "chunk status {chunk_status}"
        );
        assert_eq!(
            c3_value(&rig, "decisions/example.md", "settling_note_left_B")?,
            left,
            "chunk status {chunk_status}"
        );
    }
    Ok(())
}

/// A cite gate that did not finish (its time limit, a refusal or a model error) judged none of
/// its notes: the runner leaves each unacknowledged and counts no failure for it
/// (`runner/lib/cross.sh`). The record whose settling note it held is unjudged in B, and the gate
/// did not leave the note as a finished session would. A gate that did not start leaves its notes
/// as never offered, the first case above.
#[test]
fn thread_trial_marks_a_record_whose_cite_gate_did_not_finish_unjudged() -> Result<()> {
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(
        rig.root.join("thread-state-B"),
        b_thread_state(&json!([settling_note(&json!(null))]), &json!({})),
    )?;
    std::fs::write(
        rig.root.join("notes-B"),
        json!([handed(&settling_note(&json!("none")), "trial-B.r1g")?]).to_string(),
    )?;
    std::fs::write(rig.root.join("gate-status-B"), "1")?;
    succeeded(&rig.run(false, false)?)?;
    let notes = table(&rig, "notes.tsv")?;
    ensure!(
        notes
            .iter()
            .any(|row| row.get(7).map(String::as_str) == Some("none")
                && row.get(9).map(String::as_str) == Some("trial-B.r1g")),
        "no unacknowledged note handed to the gate: {notes:?}"
    );
    assert_eq!(c3_value(&rig, "decisions/example.md", "unjudged_B")?, "y");
    assert_eq!(
        c3_value(&rig, "decisions/example.md", "settling_note_left_B")?,
        "-"
    );
    Ok(())
}

/// A reviewer's `changed` verdict whose change it did not write itself becomes a cite-gate item
/// (`thread` `review:<session>`), which only the gate judges. When the gate never judged the
/// record's last such item (it did not start, did not finish, or the cross step stopped first),
/// that round's notes file lists it with ack `none`, and the record is unjudged in B though its
/// worker finished, unless a review of a later round of B judged the record again, as one does
/// when the runner queues the review again. Rounds are ordered by task attempt, then round. When
/// the gate judged the item, the record reads `n`.
#[test]
fn thread_trial_marks_a_record_whose_review_gate_item_was_never_judged_unjudged() -> Result<()> {
    let item = |review: &str, ack: &str, session: &str| {
        json!([{"thread": format!("review:{review}"), "record": "decisions/other.md",
            "pointer": "echo:C0EXAMPLE01/reply", "change": "settle", "ack": ack,
            "session": session}])
    };
    let changed = json!([{"record": "decisions/other.md", "verdict": "changed",
        "reason": "settled", "evidence": ["echo:C0EXAMPLE01/reply"]}]);
    let confirmed = json!([{"record": "decisions/other.md", "verdict": "confirmed",
        "reason": "current", "evidence": ["echo:C0EXAMPLE01/reply"]}]);
    // Each case: its round notes files, its review sessions beside the rig's trial-B.r1v1 (which
    // changed other.md), other.md's B verdicts, and other.md's unjudged_B.
    let cases = [
        // The gate did not start, and no later round reviewed the record.
        (
            "not judged",
            vec![("trial-B.r1", item("trial-B.r1v1", "none", "trial-B.r1v1"))],
            vec![],
            "changed:settled;none:-",
            "y",
        ),
        // The gate judged the item.
        (
            "judged",
            vec![("trial-B.r1", item("trial-B.r1v1", "applied", "trial-B.r1g"))],
            vec![],
            "changed:settled;none:-",
            "n",
        ),
        // Round 1's item ended `none`; round 2 reviewed the record again, and its gate applied
        // the change.
        (
            "judged in round 2",
            vec![
                ("trial-B.r1", item("trial-B.r1v1", "none", "trial-B.r1v1")),
                ("trial-B.r2", item("trial-B.r2v1", "applied", "trial-B.r2g")),
            ],
            vec![("trial-B.r2v1", changed.clone())],
            "changed:settled;none:-;changed:settled",
            "n",
        ),
        // Round 1's item ended `none`; round 2 reviewed the record again and confirmed it.
        (
            "confirmed in round 2",
            vec![("trial-B.r1", item("trial-B.r1v1", "none", "trial-B.r1v1"))],
            vec![("trial-B.r2v1", confirmed.clone())],
            "changed:settled;none:-;confirmed:current",
            "n",
        ),
        // The last item ended `none` in task attempt 1's round 2; attempt 2's round 1 reviewed
        // the record again and confirmed it: a later round, though its round number is lower.
        (
            "confirmed in a later attempt",
            vec![(
                "trial-B.a1.r2",
                item("trial-B.a1.r2v1", "none", "trial-B.a1.r2v1"),
            )],
            vec![
                ("trial-B.a1.r2v1", changed.clone()),
                ("trial-B.a2.r1v1", confirmed.clone()),
            ],
            "changed:settled;confirmed:current;changed:settled;none:-",
            "n",
        ),
        // The last item ended `none` in task attempt 2's round 1; the only later-numbered review,
        // attempt 1's round 3, came before it, so the gate's item stays unjudged.
        (
            "reviewed in an earlier attempt",
            vec![(
                "trial-B.a2.r1",
                item("trial-B.a2.r1v1", "none", "trial-B.a2.r1v1"),
            )],
            vec![("trial-B.a1.r3v1", confirmed.clone())],
            "confirmed:current;changed:settled;none:-",
            "y",
        ),
    ];
    for (case, notes_files, reviews, verdicts, unjudged) in cases {
        let rig = review_gate_rig(&notes_files, &reviews, case == "judged")?;
        assert_eq!(
            c3_value(&rig, "decisions/other.md", "review_verdicts_B")?,
            verdicts,
            "{case}"
        );
        assert_eq!(
            c3_value(&rig, "decisions/other.md", "unjudged_B")?,
            unjudged,
            "{case}"
        );
        assert_eq!(
            c3_value(&rig, "decisions/example.md", "unjudged_B")?,
            "n",
            "{case}"
        );
    }
    Ok(())
}

/// A rig with the review session trial-B.r1v1, an empty final thread state, the round notes files
/// `notes_files` and the review sessions `reviews` of B, run to the end; `gate_finished` adds round
/// 1's cite gate, finished.
fn review_gate_rig(
    notes_files: &[(&str, serde_json::Value)],
    reviews: &[(&str, serde_json::Value)],
    gate_finished: bool,
) -> Result<Rig> {
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(rig.root.join("review-session"), "")?;
    std::fs::write(
        rig.root.join("thread-state-B"),
        b_thread_state(&json!([]), &json!({})),
    )?;
    for (round, notes) in notes_files {
        std::fs::write(
            rig.root.join(format!("notes-at-{round}")),
            notes.to_string(),
        )?;
    }
    for (session, review) in reviews {
        std::fs::write(
            rig.root.join(format!("review-at-{session}")),
            review.to_string(),
        )?;
    }
    if gate_finished {
        std::fs::write(rig.root.join("gate-status-B"), "0")?;
    }
    succeeded(&rig.run(false, false)?)?;
    Ok(rig)
}

/// `settling_note_left_B` counts a failure session only when a round's notes file shows it was
/// handed the settling note, and each thread of the record's waiting settling notes once.
#[test]
fn thread_trial_counts_a_session_that_held_the_settling_note_once_a_thread() -> Result<()> {
    // A finished chunk was handed another note of the settling thread, and left it; the settling
    // note waited, never handed to a session. The failure names that chunk, but it never held the
    // settling note: `-`.
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    let unrelated = json!({"thread": "echo:C0EXAMPLE01", "record": "decisions/example.md",
        "pointer": "echo:C0EXAMPLE01/other", "change": "update", "ack": null});
    std::fs::write(
        rig.root.join("thread-state-B"),
        b_thread_state(
            &json!([settling_note(&json!(null)), unrelated]),
            &failed_in_thread_1(&["trial-B.r1x"]),
        ),
    )?;
    std::fs::write(
        rig.root.join("notes-B"),
        json!([
            {"thread": "echo:C0EXAMPLE01", "record": "decisions/example.md",
                "pointer": "echo:C0EXAMPLE01/reply", "change": "settle", "ack": "none", "session": null},
            {"thread": "echo:C0EXAMPLE01", "record": "decisions/example.md",
                "pointer": "echo:C0EXAMPLE01/other", "change": "update", "ack": "none",
                "session": "trial-B.r1x"}
        ])
        .to_string(),
    )?;
    std::fs::write(rig.root.join("cross-status-B"), "0")?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(c3_value(&rig, "decisions/example.md", "unjudged_B")?, "y");
    assert_eq!(
        c3_value(&rig, "decisions/example.md", "settling_note_left_B")?,
        "-"
    );
    // Two settling notes of one thread, both handed to the finished chunk that left them: the
    // thread's failure entry counts once, 1, not once a note.
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    let first = with(
        &settling_note(&json!(null)),
        "for",
        json!("echo:C0EXAMPLE01/a"),
    )?;
    let second = with(
        &settling_note(&json!(null)),
        "for",
        json!("echo:C0EXAMPLE01/b"),
    )?;
    std::fs::write(
        rig.root.join("thread-state-B"),
        b_thread_state(
            &json!([first, second]),
            &failed_in_thread_1(&["trial-B.r1x"]),
        ),
    )?;
    std::fs::write(
        rig.root.join("notes-B"),
        json!([
            handed(&with(&first, "ack", json!("none"))?, "trial-B.r1x")?,
            handed(&with(&second, "ack", json!("none"))?, "trial-B.r1x")?
        ])
        .to_string(),
    )?;
    std::fs::write(rig.root.join("cross-status-B"), "0")?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
        c3_value(&rig, "decisions/example.md", "settling_note_left_B")?,
        "1"
    );
    Ok(())
}

/// The failures the runner counted for the rigs' settling thread, `echo:C0EXAMPLE01`: one entry
/// for each session in `sessions`, the session that last held a waiting note of the thread.
fn failed_in_thread_1(sessions: &[&str]) -> serde_json::Value {
    json!({"echo:C0EXAMPLE01": {"count": sessions.len(), "window": "20261127T020000Z-0000",
        "since": "2026-11-27T02:00:00Z", "sessions": sessions}})
}

/// Object `value` with `key` set to `field`.
fn with(
    value: &serde_json::Value,
    key: &str,
    field: serde_json::Value,
) -> Result<serde_json::Value> {
    let mut value = value.clone();
    value
        .as_object_mut()
        .context("not an object")?
        .insert(key.to_owned(), field);
    Ok(value)
}

/// Note `note` as a round's notes file lists it, handed last to `session`.
fn handed(note: &serde_json::Value, session: &str) -> Result<serde_json::Value> {
    with(note, "session", json!(session))
}

/// A record no worker session that finished worked in run B is unjudged in B, when no session
/// acknowledged one of its settling notes: its settling thread's only worker ended with a non-zero
/// status, as a time limit, a refusal or a model error ends one. A notes file that lists the
/// settling note with ack `none` shows it was not acknowledged.
#[test]
fn thread_trial_marks_a_record_no_finished_worker_worked_unjudged() -> Result<()> {
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(rig.root.join("worker-status-trial-B"), "1")?;
    succeeded(&rig.run(false, false)?)?;
    for record in ["decisions/example.md", "decisions/other.md"] {
        assert_eq!(c3_value(&rig, record, "unjudged_B")?, "y", "{record}");
    }
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(rig.root.join("worker-status-trial-B"), "1")?;
    std::fs::write(
        rig.root.join("thread-state-B"),
        b_thread_state(&json!([]), &json!({})),
    )?;
    std::fs::write(
        rig.root.join("notes-B"),
        json!([handed(&settling_note(&json!("none")), "trial-B.r1x")?]).to_string(),
    )?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(
        c3_value(&rig, "decisions/example.md", "unjudged_B")?,
        "y",
        "a settling note with ack none"
    );
    Ok(())
}

/// A settling note for the record that a session of run B acknowledged, applied or declined, is a
/// judgment: the runner acknowledges a note only from a session that finished
/// (`runner/lib/cross.sh`). So the record reads `n` though its settling thread's worker was cut
/// off; the case above, with no acknowledgement, reads `y`. other.md settles on the same pointer,
/// but the acknowledged note is not for it, so it still reads `y`.
#[test]
fn thread_trial_reads_a_record_whose_settling_note_was_acknowledged_as_judged() -> Result<()> {
    for ack in ["applied", "declined"] {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        std::fs::write(rig.root.join("worker-status-trial-B"), "1")?;
        std::fs::write(
            rig.root.join("thread-state-B"),
            b_thread_state(&json!([]), &json!({})),
        )?;
        std::fs::write(
            rig.root.join("notes-B"),
            json!([handed(&settling_note(&json!(ack)), "trial-B.r1x")?]).to_string(),
        )?;
        std::fs::write(rig.root.join("cross-status-B"), "0")?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            c3_value(&rig, "decisions/example.md", "unjudged_B")?,
            "n",
            "{ack}"
        );
        assert_eq!(
            c3_value(&rig, "decisions/other.md", "unjudged_B")?,
            "y",
            "{ack}"
        );
    }
    Ok(())
}

/// A record a finished session judged reads `n`, even when the judgment was wrong: a worker's
/// `unchanged` from a finished session, or a settling note a finished session declined while
/// a note of another pointer still waits.
#[test]
fn thread_trial_reads_a_record_a_finished_session_judged_as_judged() -> Result<()> {
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    succeeded(&rig.run(false, false)?)?;
    assert_eq!(c3_value(&rig, "decisions/other.md", "unjudged_B")?, "n");
    let rig = Rig::new()?;
    put_reviews(&rig)?;
    std::fs::write(
        rig.root.join("thread-state-B"),
        b_thread_state(
            &json!([
                settling_note(&json!({"disposition": "none", "reason": "context-only"})),
                {"thread": "echo:C0EXAMPLE02", "record": "decisions/example.md",
                    "pointer": "echo:C0EXAMPLE02/reply", "change": "update", "ack": null}
            ]),
            &json!({"echo:C0EXAMPLE02": {"count": 1, "window": "20261127T030000Z-0000",
                "since": "2026-11-27T03:00:00Z", "sessions": ["trial-B.r1x"]}}),
        ),
    )?;
    succeeded(&rig.run(false, false)?)?;
    for record in ["decisions/example.md", "decisions/other.md"] {
        assert_eq!(c3_value(&rig, record, "unjudged_B")?, "n", "{record}");
        assert_eq!(
            c3_value(&rig, record, "settling_note_left_B")?,
            "-",
            "{record}"
        );
    }
    Ok(())
}

/// A record reached only by citation (`reach` `cited`: its settling pointer, a commit, is not
/// eligible, and its thread holds no stored message, so it is not replayed) is judged when a
/// finished worker was given one of the record's replayed threads.
#[test]
fn thread_trial_reads_a_cited_record_a_finished_worker_worked_as_judged() -> Result<()> {
    let rig = Rig::new()?;
    rule_github(&rig, true)?;
    std::fs::write(
        rig.root.join("settling.txt"),
        format!("decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\t{COMMIT}\n"),
    )?;
    std::fs::write(rig.root.join("empty-keys"), "github:example-org\n")?;
    succeeded(&rig.run(false, false)?)?;
    let settling = table(&rig, "settling.tsv")?;
    let row = settling
        .iter()
        .find(|r| r.first().map(String::as_str) == Some("decisions/other.md"))
        .context("no settling row for other.md")?;
    // The settling pointer's own thread was given to no worker.
    assert_eq!(row.get(6).map(String::as_str), Some("n"));
    assert_eq!(row.get(8).map(String::as_str), Some("cited"));
    assert_eq!(c3_value(&rig, "decisions/other.md", "unjudged_B")?, "n");
    Ok(())
}
