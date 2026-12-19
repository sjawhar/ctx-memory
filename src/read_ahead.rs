//! Reads items on a few threads ahead of the one thread that uses them, in their order.
//!
//! A read over a network file system waits on the server far longer than it works, so readers
//! that run at the same time hide each other's waits, while what uses the reads, such as one
//! SQLite connection, stays on one thread and sees them in order.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, sync_channel, SyncSender};
use std::sync::{Mutex, PoisonError};

use anyhow::{anyhow, Result};

/// Calls `read` on each of `items` on up to `readers` threads, and `consume` with each item
/// and what its read returned, on the calling thread, in the order of `items`.
///
/// At most `ahead` items are in flight, from when a reader may start the item until `consume`
/// returns for it, so the item being consumed counts as one of them, and at most `readers`
/// reads are under way.
///
/// # Errors
///
/// Returns the error of the first item, in the order of `items`, whose read failed or panicked,
/// or the first error `consume` returned. Nothing after that item is consumed, and no item is
/// given to a reader after it; those already given, at most `ahead` - 1, are read and dropped.
pub(crate) fn in_order<'a, I, T>(
    items: &'a [I],
    readers: usize,
    ahead: usize,
    read: impl Fn(&I) -> Result<T> + Sync,
    consume: impl FnMut(&'a I, T) -> Result<()>,
) -> Result<()>
where
    I: Sync,
    T: Send,
{
    in_order_within(items, readers, ahead, u64::MAX, |_| 0, read, consume)
}

/// [`in_order`] with a second limit: the items in flight add up to at most `ahead_bytes` by the
/// sizes `size` gives, whichever limit comes first. With nothing in flight the next item is let
/// in whatever its size, so the bytes in flight are at most `ahead_bytes` or the largest item's
/// size, whichever is larger. `size` is called once for each item, on the calling thread.
///
/// The calling thread decides which item a reader may start, so a panic anywhere, in `size`,
/// in `consume` or in starting a reader, drops the job queue and every reader returns.
///
/// # Errors
///
/// As [`in_order`].
pub(crate) fn in_order_within<'a, I, T>(
    items: &'a [I],
    readers: usize,
    ahead: usize,
    ahead_bytes: u64,
    size: impl Fn(&I) -> u64,
    read: impl Fn(&I) -> Result<T> + Sync,
    mut consume: impl FnMut(&'a I, T) -> Result<()>,
) -> Result<()>
where
    I: Sync,
    T: Send,
{
    let ahead = ahead.max(1);
    let (jobs, queue) = channel::<(&'a I, SyncSender<Result<T>>)>();
    let queue = Mutex::new(queue);
    std::thread::scope(|scope| {
        // Owned by this closure, so it is dropped however the closure ends, a panic included,
        // and the readers' `recv` then fails and they return.
        let jobs = jobs;
        for _ in 0..readers.max(1).min(items.len()) {
            scope.spawn(|| loop {
                let job = queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
                let Ok((item, done)) = job else {
                    return;
                };
                let outcome =
                    catch_unwind(AssertUnwindSafe(|| read(item))).unwrap_or_else(|panic| {
                        let message = panic
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| panic.downcast_ref::<&str>().copied())
                            .unwrap_or("no message");
                        Err(anyhow!("a read panicked: {message}"))
                    });
                // The consumer may have stopped and dropped the other end.
                let _ = done.send(outcome);
            });
        }
        let mut next = items.iter().map(|item| (item, size(item))).peekable();
        let mut pending = VecDeque::new();
        let mut bytes = 0u64;
        loop {
            while let Some(&(item, cost)) = next.peek() {
                if !pending.is_empty()
                    && (pending.len() >= ahead || bytes.saturating_add(cost) > ahead_bytes)
                {
                    break;
                }
                next.next();
                let (done, outcome) = sync_channel(1);
                jobs.send((item, done))
                    .map_err(|_| anyhow!("the readers stopped"))?;
                pending.push_back((item, cost, outcome));
                bytes = bytes.saturating_add(cost);
            }
            let Some((item, cost, outcome)) = pending.pop_front() else {
                return Ok(());
            };
            let read = outcome
                .recv()
                .map_err(|_| anyhow!("a reader stopped before it read an item"))?;
            consume(item, read?)?;
            bytes = bytes.saturating_sub(cost);
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{bail, Context as _, Result};

    use super::{in_order, in_order_within};

    /// What tests read of a run of `in_order_within`: the most bytes and the most items that
    /// were read or being read, and not yet consumed, at one time, as the test saw them, and the
    /// items consumed, in order.
    #[derive(Debug, Default)]
    struct Flight {
        most_bytes: u64,
        most_items: usize,
        consumed: Vec<usize>,
    }

    /// Runs `in_order_within` over items `0..sizes.len()`, item `i` of size `sizes[i]`, with four
    /// readers, eight items ahead and `limit` bytes ahead. Each read takes 5 ms and each consume
    /// 2 ms, so the readers run as far ahead as they may.
    fn fly(sizes: &[u64], limit: u64) -> Result<Flight> {
        let items = (0..sizes.len()).collect::<Vec<_>>();
        let size = |item: &usize| sizes.get(*item).copied().unwrap_or_default();
        let in_flight = std::sync::Mutex::new((0u64, 0usize));
        let mut flight = Flight::default();
        let most = std::sync::Mutex::new((0u64, 0usize));
        in_order_within(
            &items,
            4,
            8,
            limit,
            size,
            |item| {
                {
                    let mut now = in_flight.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
                    now.0 += size(item);
                    now.1 += 1;
                    let mut peak = most.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
                    *peak = (peak.0.max(now.0), peak.1.max(now.1));
                }
                std::thread::sleep(Duration::from_millis(5));
                Ok(())
            },
            |item, ()| {
                std::thread::sleep(Duration::from_millis(2));
                let mut now = in_flight.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
                now.0 -= size(item);
                now.1 -= 1;
                flight.consumed.push(*item);
                Ok(())
            },
        )?;
        let peak = most.into_inner().map_err(|_| anyhow::anyhow!("poisoned"))?;
        (flight.most_bytes, flight.most_items) = peak;
        Ok(flight)
    }

    /// Items each larger than the byte limit are read one at a time, and every one is read and
    /// consumed, in order: one item is always allowed, however large.
    #[test]
    fn items_larger_than_the_byte_limit_are_read_one_at_a_time() -> Result<()> {
        let flight = within_a_minute(|| fly(&[100; 12], 50))??;
        assert_eq!(flight.consumed, (0..12).collect::<Vec<_>>());
        assert_eq!(
            flight.most_items, 1,
            "items over the byte limit were read together"
        );
        assert_eq!(flight.most_bytes, 100);
        Ok(())
    }

    /// An item larger than the byte limit, among small ones, is read with nothing else ahead
    /// of the consumer: the most bytes in flight is its size alone.
    #[test]
    fn an_item_larger_than_the_byte_limit_is_read_alone() -> Result<()> {
        let mut sizes = vec![10; 30];
        if let Some(large) = sizes.get_mut(12) {
            *large = 500;
        }
        let flight = within_a_minute(move || fly(&sizes, 100))??;
        assert_eq!(flight.consumed, (0..30).collect::<Vec<_>>());
        assert_eq!(
            flight.most_bytes, 500,
            "the large item was read beside others"
        );
        Ok(())
    }

    /// Items within the byte limit are read ahead several at a time, and the bytes read ahead
    /// never pass the limit, with the item limit (eight) further off.
    #[test]
    fn the_bytes_read_ahead_stay_within_the_byte_limit() -> Result<()> {
        let sizes = (0..60u64)
            .map(|item| (item % 5 + 1) * 10)
            .collect::<Vec<_>>();
        let flight = within_a_minute(move || fly(&sizes, 100))??;
        assert_eq!(flight.consumed, (0..60).collect::<Vec<_>>());
        assert!(
            flight.most_bytes <= 100,
            "{} bytes were read ahead, past 100",
            flight.most_bytes
        );
        assert!(
            flight.most_items >= 2,
            "the readers did not read ahead ({})",
            flight.most_items
        );
        Ok(())
    }

    /// Runs `test` on a thread of its own and gives what it returns, or an error when it has not
    /// returned within a minute: a reader left waiting would otherwise hang the test run.
    fn within_a_minute<R: Send + 'static>(test: impl FnOnce() -> R + Send + 'static) -> Result<R> {
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sent.send(test());
        });
        received
            .recv_timeout(Duration::from_secs(60))
            .context("in_order did not return within a minute")
    }

    #[test]
    fn every_item_is_consumed_in_order_when_reads_finish_out_of_order() -> Result<()> {
        let items = (0..40u64).collect::<Vec<_>>();
        let mut consumed = Vec::new();
        in_order(
            &items,
            4,
            8,
            |item| {
                std::thread::sleep(Duration::from_millis((40 - item) % 7));
                Ok(item * 10)
            },
            |item, read| {
                consumed.push((*item, read));
                Ok(())
            },
        )?;
        assert_eq!(
            consumed,
            items
                .iter()
                .map(|item| (*item, item * 10))
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn no_more_than_ahead_results_wait_to_be_consumed() -> Result<()> {
        let items = (0..60usize).collect::<Vec<_>>();
        let read_done = AtomicUsize::new(0);
        let mut consumed = 0;
        let mut most_waiting = 0;
        in_order(
            &items,
            4,
            6,
            |_| {
                read_done.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |_, ()| {
                // A slow consumer, so the readers run as far ahead as they may.
                std::thread::sleep(Duration::from_millis(2));
                most_waiting = most_waiting.max(read_done.load(Ordering::SeqCst) - consumed);
                consumed += 1;
                Ok(())
            },
        )?;
        assert_eq!(consumed, 60);
        assert!(
            most_waiting <= 6,
            "{most_waiting} results waited, more than 6"
        );
        assert!(
            most_waiting >= 2,
            "the readers did not read ahead ({most_waiting})"
        );
        Ok(())
    }

    #[test]
    fn no_more_reads_are_under_way_than_there_are_readers() -> Result<()> {
        let items = (0..24usize).collect::<Vec<_>>();
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        in_order(
            &items,
            3,
            12,
            |_| {
                let current = now.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(current, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(10));
                now.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            },
            |_, ()| Ok(()),
        )?;
        let most = most.load(Ordering::SeqCst);
        assert!(
            most <= 3,
            "{most} reads were under way, more than 3 readers"
        );
        assert!(most >= 2, "the reads ran one at a time");
        Ok(())
    }

    /// The error is the first failing item's in item order, even when a later item fails first
    /// in time; nothing after it is consumed; and no read begins at or past the place the
    /// consumer stopped plus `ahead` (10 + 4).
    #[test]
    fn the_first_failing_read_is_the_error_and_nothing_after_it_is_consumed() -> Result<()> {
        let (outcome, consumed, begun) = within_a_minute(|| {
            let items = (0..30usize).collect::<Vec<_>>();
            let begun = AtomicUsize::new(0);
            let mut consumed = Vec::new();
            let outcome = in_order(
                &items,
                4,
                4,
                |item| {
                    begun.fetch_add(1, Ordering::SeqCst);
                    match item {
                        10 => {
                            std::thread::sleep(Duration::from_millis(40));
                            bail!("item 10 cannot be read")
                        }
                        12 => bail!("item 12 cannot be read"),
                        _ => Ok(()),
                    }
                },
                |item, ()| {
                    std::thread::sleep(Duration::from_millis(2));
                    consumed.push(*item);
                    Ok(())
                },
            );
            (
                outcome.map_err(|error| error.to_string()),
                consumed,
                begun.load(Ordering::SeqCst),
            )
        })?;
        assert_eq!(outcome, Err("item 10 cannot be read".to_owned()));
        assert_eq!(consumed, (0..10).collect::<Vec<_>>());
        assert!(
            begun <= 14,
            "{begun} reads began, more than the 14 before the stop"
        );
        Ok(())
    }

    /// A consumer that fails stops the readers: no read begins at or past the failing item's
    /// place plus `ahead` (5 + 8).
    #[test]
    fn a_failing_consumer_stops_the_readers() -> Result<()> {
        let (outcome, begun) = within_a_minute(|| {
            let items = (0..100usize).collect::<Vec<_>>();
            let begun = AtomicUsize::new(0);
            let outcome = in_order(
                &items,
                4,
                8,
                |_| {
                    begun.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                |item, ()| {
                    if *item == 5 {
                        bail!("item {item} cannot be stored");
                    }
                    Ok(())
                },
            );
            (
                outcome.map_err(|error| error.to_string()),
                begun.load(Ordering::SeqCst),
            )
        })?;
        assert_eq!(outcome, Err("item 5 cannot be stored".to_owned()));
        assert!(
            begun <= 13,
            "{begun} reads began, more than the 13 before the stop"
        );
        Ok(())
    }

    #[test]
    fn a_read_that_panics_is_an_error_not_a_hang() -> Result<()> {
        let message = within_a_minute(|| {
            let items = (0..10usize).collect::<Vec<_>>();
            in_order(
                &items,
                2,
                2,
                |item| {
                    assert!(*item != 3, "the read of item {item} panicked");
                    Ok(())
                },
                |_, ()| Ok(()),
            )
            .map_err(|error| format!("{error:#}"))
        })?;
        assert!(
            matches!(&message, Err(text) if text.contains("the read of item 3 panicked")),
            "{message:?}"
        );
        Ok(())
    }

    /// A consumer that panics stops the readers, which wait for room past it, and the panic
    /// reaches the caller instead of the call waiting for ever.
    #[test]
    fn a_consumer_that_panics_stops_the_readers() -> Result<()> {
        let begun = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&begun);
        let panicked = within_a_minute(move || {
            std::panic::catch_unwind(move || {
                let items = (0..100usize).collect::<Vec<_>>();
                in_order(
                    &items,
                    4,
                    4,
                    |_| {
                        counted.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    |item, ()| {
                        assert!(*item != 2, "the store of item {item} panicked");
                        Ok(())
                    },
                )
            })
            .is_err()
        })?;
        let begun = begun.load(Ordering::SeqCst);
        assert!(panicked, "the consumer's panic did not reach the caller");
        assert!(
            begun <= 6,
            "{begun} reads began, more than the 6 before the stop"
        );
        Ok(())
    }

    /// A `size` that panics on an item reaches the caller as a panic instead of the call
    /// waiting for ever on a read nobody will make.
    #[test]
    fn a_size_that_panics_is_not_a_hang() -> Result<()> {
        let panicked = within_a_minute(|| {
            std::panic::catch_unwind(|| {
                let items = (0..20usize).collect::<Vec<_>>();
                in_order_within(
                    &items,
                    4,
                    8,
                    1000,
                    |item| {
                        assert!(*item != 3, "the size of item {item} panicked");
                        1
                    },
                    |_| Ok(()),
                    |_, ()| Ok(()),
                )
            })
            .is_err()
        })?;
        assert!(panicked, "the size's panic did not reach the caller");
        Ok(())
    }

    #[test]
    fn no_items_read_nothing() -> Result<()> {
        let read = AtomicUsize::new(0);
        let mut consumed = 0;
        in_order(
            &Vec::<usize>::new(),
            4,
            8,
            |_| {
                read.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |_, ()| {
                consumed += 1;
                Ok(())
            },
        )?;
        assert_eq!((read.load(Ordering::SeqCst), consumed), (0, 0));
        Ok(())
    }
}
