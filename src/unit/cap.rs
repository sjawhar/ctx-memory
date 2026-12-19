//! The cap of a thread's unit, and the window the unit covers once it is cut.

use anyhow::Result;
use chrono::{DateTime, Utc};

use super::{estimated_tokens, Message, Options, Unit};

/// The longest a window id is written, which the unit reserves room for before it knows which
/// window it covers.
const WINDOW_ROOM: usize = 32;

/// What bounds the window a unit covers.
#[derive(Clone, Copy)]
pub(super) struct Bounds<'a> {
    /// The window after which a message is new: the thread's own ledger entry's
    /// `covered_through`, or, with no entry, the marker.
    pub(super) boundary: Option<&'a str>,
    /// The thread's own ledger entry's `covered_through`, below which the unit never covers:
    /// what this thread's extractions read stays read. The marker is never a floor.
    pub(super) floor: Option<&'a str>,
    /// The newest window of the thread's stored messages, past which the unit never covers,
    /// since the server refuses a stamp that does.
    pub(super) newest_stored: Option<&'a str>,
}

/// Whether `window` is after `boundary`: every window is after none.
pub(super) fn after(window: &str, boundary: Option<&str>) -> bool {
    boundary.is_none_or(|boundary| window > boundary)
}

/// `unit` with the `messages` its cap keeps, what it left out counted, and the window it covers
/// within `bounds`.
pub(super) fn fit(
    mut unit: Unit,
    messages: Vec<Message>,
    options: Options,
    bounds: Bounds<'_>,
) -> Result<Unit> {
    // The fields set after the cut are counted at their widest, and the commas between the
    // messages beside them, so what the cap bounds stays under it.
    unit.covered_through = Some("0".repeat(WINDOW_ROOM));
    unit.omitted = usize::MAX;
    unit.omitted_from = Some(DateTime::<Utc>::MAX_UTC);
    unit.omitted_to = Some(DateTime::<Utc>::MAX_UTC);
    let fixed = estimated_tokens(serde_json::to_vec(&unit)?.len() + messages.len());
    let kept = within_cap(&messages, fixed, options)?;
    let mut omitted = Vec::new();
    for (message, keep) in messages.into_iter().zip(kept) {
        if keep {
            unit.messages.push(message);
        } else {
            omitted.push(message);
        }
    }
    unit.omitted = omitted.len();
    unit.omitted_from = omitted.iter().map(|message| message.ts).min();
    unit.omitted_to = omitted.iter().map(|message| message.ts).max();
    unit.covered_through = covered_through(&unit.messages, &omitted, bounds).map(str::to_owned);
    Ok(unit)
}

/// The window a unit that `kept` some messages and left out the `omitted` ones covers.
///
/// A message left out holds coverage back only when its window is after the boundary: one at or
/// before it was covered by the thread's entry, or is before the marker, which a thread with no
/// entry does not count as new. The unit covers the newest window it kept before the first such
/// window, or, when it kept none earlier, the boundary itself, so it never covers a message no
/// model saw. The result is then raised to the thread's own entry and lowered to the thread's
/// newest stored window.
///
/// With no entry and no marker there is no boundary. The unit still covers the newest window it
/// kept before the first message it left out, and is `None` only when it kept no earlier window,
/// as when every message is in one window. Outside a replay no message after the boundary is
/// left out, since every new message is kept, so only a replay on a store with no marker gets
/// there; production always has a marker.
fn covered_through<'a>(
    kept: &'a [Message],
    omitted: &'a [Message],
    bounds: Bounds<'a>,
) -> Option<&'a str> {
    let first_unseen = omitted
        .iter()
        .filter_map(|message| message.window.as_deref())
        .filter(|window| after(window, bounds.boundary))
        .min();
    let kept_windows = kept.iter().filter_map(|message| message.window.as_deref());
    let reach = match first_unseen {
        None => kept_windows.max(),
        Some(unseen) => kept_windows
            .filter(|window| *window < unseen)
            .max()
            .or(bounds.boundary),
    };
    reach
        .max(bounds.floor)
        .map(|window| match bounds.newest_stored {
            Some(newest) if window > newest => newest,
            _ => window,
        })
}

/// Which messages the unit keeps under its cap, `fixed` the estimated tokens of everything but
/// the messages. Over the cap it keeps the first and the newest message, every new message
/// outside a replay, every cited one, then the newest others while they fit.
fn within_cap(messages: &[Message], fixed: usize, options: Options) -> Result<Vec<bool>> {
    let sizes = messages
        .iter()
        .map(|message| Ok(estimated_tokens(serde_json::to_vec(message)?.len())))
        .collect::<Result<Vec<usize>>>()?;
    if fixed + sizes.iter().sum::<usize>() <= options.max_tokens {
        return Ok(vec![true; messages.len()]);
    }
    let last = messages.len().saturating_sub(1);
    let mut kept: Vec<bool> = messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            index == 0 || index == last || message.cited || (message.new && !options.replay)
        })
        .collect();
    let mut used = fixed
        + sizes
            .iter()
            .zip(&kept)
            .filter(|(_, keep)| **keep)
            .map(|(size, _)| size)
            .sum::<usize>();
    for (keep, size) in kept.iter_mut().zip(&sizes).rev() {
        if *keep {
            continue;
        }
        if used + size > options.max_tokens {
            break;
        }
        *keep = true;
        used += size;
    }
    Ok(kept)
}
