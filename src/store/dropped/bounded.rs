//! How a staging replay holds a noted message whole without holding a second parsed window or
//! two of its versions at once.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use rusqlite::Connection;

use super::{complete, forget, gone, insert_row, noted, Body, Completion, Key, Missing, Note, Row};
use crate::store::version;
use crate::windows::{Window, WindowId};

/// During a staging replay, moves one message's notes into the record table without holding a
/// second parsed window, and without holding two of its versions at once. A replay meets the
/// versions by first fetch, then window, then source, and within one source of one window in
/// the order a scan of that window meets them; so the versions are read one window and source at
/// a time, and each is inserted as the scan meets it.
///
/// As [`super::read_back`], the message comes in whole or not at all: when a version is not in the
/// window that held it, or that window cannot be read, what was inserted of it is undone, every
/// note stays, and why is returned, naming the window.
pub(in crate::store) fn read_back_bounded(
    conn: &Connection,
    windows: &Path,
    pointer: &str,
) -> Result<Option<String>> {
    let notes = noted(conn, &BTreeSet::from([pointer.to_owned()]))?;
    let mut groups = BTreeMap::<(&str, &WindowId, &str), BTreeMap<&Key, &Note>>::new();
    for (key, note) in &notes {
        groups
            .entry((note.fetched_at.as_str(), &note.window, note.source.as_str()))
            .or_default()
            .insert(key, note);
    }
    conn.execute_batch("SAVEPOINT read_back_bounded")
        .with_context(|| format!("starting to hold {pointer} whole"))?;
    let kept = (|| -> Result<Option<String>> {
        for ((_, window, source), wanted) in groups {
            if let Some(missing) = stream_back(conn, windows, window, source, pointer, wanted)? {
                return Ok(Some(missing.why().to_owned()));
            }
        }
        forget(conn, pointer)?;
        Ok(None)
    })();
    let end = if matches!(kept, Ok(None)) {
        "RELEASE read_back_bounded"
    } else {
        "ROLLBACK TO read_back_bounded; RELEASE read_back_bounded"
    };
    conn.execute_batch(end)
        .with_context(|| format!("ending the hold of {pointer}"))?;
    kept
}

/// Inserts on `conn` each version of `wanted`, which `source` delivered in `window`, as a scan of
/// that window meets it, and says which is missing when one is not there or the window cannot be
/// read. A failure to insert is an error.
fn stream_back(
    conn: &Connection,
    windows: &Path,
    window: &WindowId,
    source: &str,
    pointer: &str,
    mut wanted: BTreeMap<&Key, &Note>,
) -> Result<Option<Missing>> {
    let dir = windows.join(window.as_str());
    match complete(windows, &dir)? {
        Completion::Complete => {}
        Completion::Incomplete => {
            return Ok(wanted.into_iter().next().map(|(key, note)| gone(key, note)))
        }
        Completion::Unreadable(why) => return Ok(Some(Missing::Unreadable(why))),
    }
    let window = Window {
        id: window.clone(),
        dir,
    };
    let mut failed = None;
    let scanned = window.visit_selected(&BTreeSet::from([pointer]), |place, sourced| {
        if sourced.source != source {
            return Ok(());
        }
        let key = (sourced.record.pointer.clone(), version(&sourced.record)?);
        let Some(note) = wanted.remove(&key) else {
            return Ok(());
        };
        let row = Row::of(&key, note, Body::new(place, sourced.source, sourced.record));
        if let Err(error) = insert_row(conn, &row) {
            failed = Some(error);
            bail!("stopped reading {pointer} back after a failed insert");
        }
        Ok(())
    });
    if let Some(error) = failed {
        return Err(error);
    }
    Ok(match scanned {
        Err(error) => Some(Missing::Unreadable(format!("{error:#}"))),
        Ok(()) => wanted.into_iter().next().map(|(key, note)| gone(key, note)),
    })
}
