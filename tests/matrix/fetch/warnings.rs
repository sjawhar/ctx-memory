//! What a Matrix fetch says of its own state and of a `/sync` it could not make: in its own
//! words to the window, and whole to the job log.

use anyhow::{Context as _, Result};
use serde_json::json;

use super::stored_state;
use crate::fixtures::{
    homeserver, ms, pointer, remove, scratch, texts, warnings, warnings_with_detail, Fetch, ALICE,
    FAMILY,
};
use crate::support::fake_matrix::FakeMatrix;

#[test]
fn an_unreadable_state_file_costs_a_full_look_and_no_record() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let server: FakeMatrix = homeserver()?;
    let news = server.text(FAMILY, ALICE, ms(-60)?, "Family news")?;
    let dir = scratch("bad-state")?;
    std::fs::write(dir.join("state.json"), "not json")?;

    let messages = Fetch::new(&server, &dir)
        .with("sync", json!("incremental"))
        .run()?;
    let state = stored_state(&dir)?;
    remove(&dir)?;

    assert_eq!(
        texts(&messages),
        [(pointer(FAMILY, &news), "Family news".to_owned())]
    );
    // The decoder's words, which can quote the file's rooms, only the job log carries.
    let said = warnings_with_detail(&messages);
    let (message, detail) = said
        .iter()
        .find(|(message, _)| message.contains("state.json"))
        .with_context(|| format!("no warning names state.json: {said:?}"))?;
    assert!(!message.contains("line 1"), "{message}");
    assert!(
        detail
            .as_deref()
            .is_some_and(|detail| detail.contains("line 1")),
        "{detail:?}"
    );
    assert!(state.get("since").is_some());
    Ok(())
}

/// A `/sync` the homeserver fails, since the stored token and then in full, is a warning in the
/// source's own words each time: what the homeserver answered, which can name a room, only the
/// warning's detail, for the job log, carries. Control: the first run's `/sync`, answered, warns
/// of none.
#[test]
fn a_failed_sync_is_explained_in_the_job_log_alone() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let server: FakeMatrix = homeserver()?;
    server.text(FAMILY, ALICE, ms(-60)?, "Family news")?;
    let dir = scratch("failed-sync")?;
    let first = Fetch::new(&server, &dir)
        .with("sync", json!("incremental"))
        .run()?;
    server.refuse("/sync", 500, "M_EXAMPLE_REFUSAL")?;
    let second = Fetch::new(&server, &dir)
        .with("sync", json!("incremental"))
        .run()?;
    remove(&dir)?;

    assert!(
        !warnings(&first)
            .iter()
            .any(|warning| warning.contains("/sync")),
        "{:?}",
        warnings(&first)
    );
    let said = warnings_with_detail(&second);
    for failed in [
        "the /sync since the stored token failed",
        "the full /sync failed",
    ] {
        let (message, detail) = said
            .iter()
            .find(|(message, _)| message.starts_with(failed))
            .with_context(|| format!("no warning says {failed:?}: {said:?}"))?;
        assert!(!message.contains("M_EXAMPLE_REFUSAL"), "{message}");
        assert!(
            detail
                .as_deref()
                .is_some_and(|detail| detail.contains("M_EXAMPLE_REFUSAL")),
            "{detail:?}"
        );
    }
    Ok(())
}
