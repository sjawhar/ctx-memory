//! Thread-unit answers after a citation is added to an already-built compact index.

use ctx_memory::config::{DataDir, StateDir};
use ctx_memory::store::{Keep, Store};
use rusqlite::{Connection, OpenFlags};

use super::*;

const AGENT: &str = "github:example-org/gears#3/comment/302";
const GEARS: &str = "github:example-org/gears#3";
const EARLY: &str = "20261102T100000Z-0000";
const LATER: &str = "20261102T110000Z-0000";

/// Each fixture contains the same person and agent messages; the latter was delivered twice.
/// A later citation exercises the unit's stored-message and authorship reads after its index
/// already decided not to store the agent's body.
fn fixture() -> Result<Fixture> {
    let fixture = Fixture::new()?;
    let agent = with(
        github(
            AGENT,
            "comment",
            "2026-11-01T10:00:00Z",
            "build-agent",
            "Automated triage identifies the broken startup path.",
        ),
        &json!({ "stream": "github:example-org/gears" }),
    );
    fixture.window(
        EARLY,
        &[
            (
                "github",
                github(
                    ISSUE,
                    "issue",
                    "2026-11-01T09:00:00Z",
                    "ada",
                    "The widget crashes on start.",
                ),
            ),
            (
                "github",
                with(
                    github(
                        "github:example-org/gears#3",
                        "issue",
                        "2026-11-01T08:00:00Z",
                        "ada",
                        "The gears stall on start.",
                    ),
                    &json!({ "stream": "github:example-org/gears" }),
                ),
            ),
            ("github", agent.clone()),
        ],
    )?;
    fixture.window(LATER, &[("github", agent)])?;
    Ok(fixture)
}

fn cite_after_build(fixture: &Fixture) -> Result<()> {
    fixture.record(
        "questions/fix.md",
        &format!(
            "---\ntype: question\nstatus: open\nquestion: Does the fix hold?\nsource: {ISSUE}\n---\nThe report is {AGENT}.\n"
        ),
    )
}

/// A compact index must answer `thread --unit` exactly as an index retaining all bodies, even
/// when a tree record starts citing an older dropped agent message after the index was built.
/// The database check is the control: the compact index must actually note that message first.
#[test]
fn a_new_citation_of_a_noted_message_has_the_same_unit_as_a_whole_index() -> Result<()> {
    let compact = fixture()?;
    let whole = fixture()?;
    let initial = compact.ctx(&["thread", ISSUE])?;
    assert!(
        initial.status.success(),
        "{}",
        String::from_utf8_lossy(&initial.stderr)
    );

    let path = compact.state().join("unit-test/store.sqlite3");
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let noted: i64 = db.query_row(
        "SELECT COUNT(*) FROM dropped WHERE pointer = ?1",
        [AGENT],
        |row| row.get(0),
    )?;
    assert_eq!(noted, 1, "control: the agent message must be noted");
    drop(db);

    let data = DataDir::new(whole.data());
    let state = StateDir::new(whole.state().join("unit-test"));
    drop(Store::rebuild(&data, &state, &Keep::everything())?);
    cite_after_build(&compact)?;
    cite_after_build(&whole)?;

    let (actual, _) = compact.unit(ISSUE, &[])?;
    let (expected, _) = whole.unit(ISSUE, &[])?;
    assert_eq!(actual, expected, "a compact index changed the thread unit");
    let cited = array(&actual, "cited")?;
    assert!(
        cited
            .iter()
            .any(|entry| entry.get("pointer") == Some(&json!(AGENT))),
        "control: the new citation must be included in the unit: {actual}"
    );
    Ok(())
}

/// The newest window of a thread can hold only a message the eligibility rule drops, which the
/// compact index notes without its body: the agent's comment, delivered again in [`LATER`]. With
/// a ledger entry after every window, that window bounds what the unit covers, and the unit is
/// the one an index retaining all bodies answers. The database check is the control: the compact
/// index must actually note that message.
#[test]
fn a_thread_whose_newest_window_holds_only_a_dropped_message_has_the_same_unit() -> Result<()> {
    let compact = fixture()?;
    let whole = fixture()?;
    let data = DataDir::new(whole.data());
    let state = StateDir::new(whole.state().join("unit-test"));
    drop(Store::rebuild(&data, &state, &Keep::everything())?);
    for fixture in [&compact, &whole] {
        fixture.ledger(GEARS, "20261102T230000Z-0000")?;
    }

    let (actual, _) = compact.unit(GEARS, &[])?;
    let (expected, _) = whole.unit(GEARS, &[])?;
    let path = compact.state().join("unit-test/store.sqlite3");
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let noted: i64 = db.query_row(
        "SELECT COUNT(*) FROM dropped WHERE pointer = ?1",
        [AGENT],
        |row| row.get(0),
    )?;
    assert_eq!(noted, 1, "control: the agent message must be noted");
    drop(db);

    assert_eq!(actual, expected, "a compact index changed the thread unit");
    assert_eq!(
        actual.get("covered_through"),
        Some(&json!(LATER)),
        "the dropped message's window must bound the unit: {actual}"
    );
    assert_eq!(
        pointers(&actual)?,
        vec![GEARS.to_owned()],
        "control: the unit holds only the person's issue"
    );
    Ok(())
}
