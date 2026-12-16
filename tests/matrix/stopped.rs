//! Which rooms end `stopped`: those a run left short of the window end, so the fetch's lag
//! keeps counting from the last window each read to its end.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::json;

use crate::fixtures::{
    cursors, homeserver, ms, records, remove, scratch, stopped, Fetch, ALICE, BOB, BOOKS, FAMILY,
};

/// A rate limit that holds stops the room it met short of the window end, and every room the
/// run did not reach after it: each ends `stopped`. Control: the same rooms read without a
/// limit end read to their end.
#[test]
fn a_rate_limit_that_holds_ends_every_room_it_left_unfinished_stopped() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let server = homeserver()?;
    server.room(BOOKS, Some("Book club"))?;
    server.text(FAMILY, ALICE, ms(-60)?, "Family news")?;
    server.text(BOOKS, BOB, ms(-60)?, "Book news")?;
    let dir = scratch("rate-limit-rooms")?;

    let read = Fetch::new(&server, &dir).with("sync", json!("off")).run()?;
    server.text(FAMILY, BOB, ms(-30)?, "More news")?;
    server.text(BOOKS, ALICE, ms(-30)?, "More book news")?;
    server.throttle("/messages", 100, 20)?;
    let held = Fetch::new(&server, &dir)
        .with("sync", json!("off"))
        .cursors(&cursors(&read))
        .run()?;
    server.throttle("/messages", 0, 20)?;
    remove(&dir)?;

    assert_eq!(
        stopped(&read),
        BTreeMap::from([(BOOKS.to_owned(), false), (FAMILY.to_owned(), false)])
    );
    assert!(records(&held).is_empty());
    assert_eq!(
        stopped(&held),
        BTreeMap::from([(BOOKS.to_owned(), true), (FAMILY.to_owned(), true)])
    );
    Ok(())
}
