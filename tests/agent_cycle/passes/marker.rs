//! The marker after each round of a pass: a move of the pass's own, or one it cannot attribute,
//! fails the pass; another run's move is logged and the pass goes on.

use anyhow::{ensure, Result};
use serde_json::json;

use crate::pass_fixtures::{
    ensure_failed_saying, ensure_succeeded, moved_marker, names, recorded_page, separate_records,
    PassRig,
};

/// A chunk session that moved the marker fails the pass, and no chunk starts after its round:
/// a pass that moved the marker skipped messages no cycle comes back to.
#[test]
fn a_pass_whose_chunk_moved_the_marker_starts_no_further_chunk() -> Result<()> {
    let rig = PassRig::new("pass-moved-marker", "waiting-on", &separate_records(3))?;
    rig.marker_after(
        "c2",
        &moved_marker(Some("agent@example.com (pass-test.c2)")),
    )?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_failed_saying(&verdict, "moved the marker", "chunk 2 moved the marker")?;
    ensure!(
        verdict.starts == names(&["c1", "c2"]),
        "a chunk started after a round whose chunk moved the marker: {:?}",
        verdict.starts
    );
    Ok(())
}

/// Another run moves the marker while a pass runs: the ingest runs beside a pass, under its own
/// lease, and its runner moves the marker past what its sessions wrote. Such a move, stamped
/// with a session that is not this pass's, is logged and becomes what the next round is checked
/// against, and the pass goes on. The control: the same move stamped with a chunk session of
/// this pass, a fresh session of one, or the pass's own run name fails the pass.
#[test]
fn a_move_by_another_run_between_rounds_is_logged_and_the_pass_goes_on() -> Result<()> {
    let rig = PassRig::new("pass-other-run", "waiting-on", &separate_records(3))?;
    let by = "agent@example.com (ingest-run-7)";
    rig.marker_after("c1", &moved_marker(Some(by)))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "only another run moved the marker")?;
    ensure!(
        verdict.starts == names(&["c1", "c2", "c3"]),
        "the pass stopped after another run moved the marker: {:?}",
        verdict.starts
    );
    let logged =
        format!("run-cycle: waiting-on: the marker moved by another run ({by}); continuing");
    ensure!(
        verdict.lines_saying("moved by another run") == vec![logged.as_str()],
        "the other run's move is not logged once, as {logged:?}: {}{}",
        verdict.stdout,
        verdict.stderr
    );

    let rig = PassRig::new("pass-other-run-page", "waiting-on", &separate_records(3))?;
    rig.marker_after("c2", &recorded_page("agent@example.com (ingest-run-8)"))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "only another run recorded a page")?;
    ensure!(
        verdict.starts == names(&["c1", "c2", "c3"]),
        "the pass stopped after another run recorded a page: {:?}",
        verdict.starts
    );

    for own in [
        "agent@example.com (pass-test.c1)",
        "agent@example.com (pass-test.c2r)",
        "agent@example.com (pass-test)",
        "agent@example.com (pass-test.a1.c1)",
        "agent@example.com (pass-test.c1a)",
        "agent@example.com (pass-test.c2b)",
    ] {
        let rig = PassRig::new("pass-own-move", "waiting-on", &separate_records(3))?;
        rig.marker_after("c1", &moved_marker(Some(own)))?;
        let verdict = rig.run("waiting-on", Some(1))?;
        ensure_failed_saying(
            &verdict,
            "moved the marker",
            &format!("a move stamped {own}"),
        )?;
        ensure!(
            verdict.starts == names(&["c1", "c2"])
                && verdict.lines_saying("another run").is_empty(),
            "a move stamped {own} let the pass go on: {:?} {}",
            verdict.starts,
            verdict.stderr
        );
    }
    Ok(())
}

/// A move whose stamp names no session, or no stamp at all, cannot be told apart from one of
/// the pass's own, so it fails the pass as one would, and no chunk starts after its round.
#[test]
fn a_move_with_no_readable_stamp_fails_the_pass() -> Result<()> {
    let no_marker = json!({"version": 1, "command": "marker show", "data": {"marker": null}});
    for (what, answer) in [
        ("a move with no stamp", moved_marker(None)),
        (
            "a move stamped with no session",
            moved_marker(Some("agent@example.com")),
        ),
        ("a marker taken away", no_marker),
        ("a page stamped with no session", recorded_page("somebody")),
    ] {
        let rig = PassRig::new("pass-unstamped-move", "waiting-on", &separate_records(3))?;
        rig.marker_after("c1", &answer)?;
        let verdict = rig.run("waiting-on", Some(1))?;
        ensure_failed_saying(&verdict, "names no session", what)?;
        ensure!(
            verdict.starts == names(&["c1", "c2"]),
            "{what} let the pass go on: {:?}",
            verdict.starts
        );
    }
    Ok(())
}
