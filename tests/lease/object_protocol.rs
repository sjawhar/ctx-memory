//! The lease object: acquisition, takeover, renewal, checks and release against Cloud Storage's
//! generations and preconditions.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{anyhow, Context as _, Result};
use chrono::{DateTime, Duration, Utc};
use ctx_memory::lease::{self, Clock, Lease};
use serde_json::{json, Value};

use crate::fixtures::{frozen, reads, Cloud, BUCKET};
use crate::support::fake_gcs::Recorded;

fn at(text: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(text)
        .with_context(|| format!("parsing {text}"))?
        .with_timezone(&Utc))
}

/// A clock a test moves forward, so a holder can see time pass without the test waiting.
fn movable(start: DateTime<Utc>) -> (Clock, Arc<Mutex<DateTime<Utc>>>) {
    let now = Arc::new(Mutex::new(start));
    let reading = Arc::clone(&now);
    let clock = Clock::from_fn(move || *reading.lock().unwrap_or_else(PoisonError::into_inner));
    (clock, now)
}

fn message(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

/// The `ifGenerationMatch` of the last write the fake storage received.
fn last_precondition(writes: &[Recorded]) -> Result<String> {
    writes
        .last()
        .and_then(|write| write.parameter("ifGenerationMatch"))
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("no write carried a precondition"))
}

#[test]
fn second_holder_cannot_acquire_live_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;

    let first = Lease::acquire(BUCKET, "fetch", "fetch@one")?;
    let second = Lease::acquire(BUCKET, "fetch", "fetch@two");

    let refused = message(
        &second
            .err()
            .context("a second holder acquired a live lease")?,
    );
    let (_, held) = cloud.held_by("fetch")?;
    first.check()?;
    assert!(
        refused.contains("fetch@one"),
        "the refusal does not name the holder: {refused}"
    );
    assert_eq!(held.get("holder"), Some(&json!("fetch@one")));
    assert_eq!(
        cloud.storage.writes()?.len(),
        1,
        "the refused holder wrote the lease object"
    );
    Ok(())
}

#[test]
fn takeover_after_two_minutes() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;

    let first = Lease::acquire_with(BUCKET, "fetch", "fetch@one", frozen(start))?;
    let (generation, _) = cloud.held_by("fetch")?;
    let early = Lease::acquire_with(
        BUCKET,
        "fetch",
        "fetch@two",
        frozen(start + Duration::seconds(119)),
    );
    let late = Lease::acquire_with(
        BUCKET,
        "fetch",
        "fetch@two",
        frozen(start + Duration::seconds(121)),
    )?;

    let refused = message(
        &early
            .err()
            .context("a lease was taken over at 119 seconds")?,
    );
    let (_, held) = cloud.held_by("fetch")?;
    drop(first);
    drop(late);
    assert!(
        refused.contains("fetch@one"),
        "the refusal does not name the holder: {refused}"
    );
    assert_eq!(held.get("holder"), Some(&json!("fetch@two")));
    assert_eq!(
        last_precondition(&cloud.storage.writes()?)?,
        generation.to_string(),
        "the takeover did not replace the generation it saw"
    );
    Ok(())
}

#[test]
fn old_holder_check_fails_after_takeover() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;

    let old = Lease::acquire_with(BUCKET, "fetch", "fetch@one", frozen(start))?;
    old.check()?;
    let new = Lease::acquire_with(
        BUCKET,
        "fetch",
        "fetch@two",
        frozen(start + Duration::seconds(121)),
    )?;
    let checked = old.check();

    let refused = message(
        &checked
            .err()
            .context("the old holder still holds the lease")?,
    );
    let (_, held) = cloud.held_by("fetch")?;
    new.check()?;
    assert!(
        refused.contains("taken over"),
        "the old holder's check does not say it lost the lease: {refused}"
    );
    assert_eq!(held.get("holder"), Some(&json!("fetch@two")));
    Ok(())
}

#[test]
fn a_renewal_moves_the_generation_and_keeps_the_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let (clock, now) = movable(start);

    let lease = Lease::acquire_with(BUCKET, "fetch", "fetch@one", clock)?;
    let (first, _) = cloud.held_by("fetch")?;
    *now.lock().unwrap_or_else(PoisonError::into_inner) = start + Duration::seconds(95);
    lease.renew()?;
    // Without the renewal this check refuses: 95 seconds is past the point where a holder
    // stops writing.
    lease.check()?;

    let (second, held) = cloud.held_by("fetch")?;
    assert!(
        second > first,
        "the renewal left the object at generation {second}"
    );
    assert_eq!(held.get("renewed_at"), Some(&json!("2026-10-27T12:01:35Z")));
    assert_eq!(
        held.get("holder").and_then(Value::as_str),
        Some(lease.holder())
    );
    Ok(())
}

#[test]
fn a_holder_that_cannot_renew_stops_before_the_takeover_window() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let (clock, now) = movable(start);

    let lease = Lease::acquire_with(BUCKET, "server", "server@one", clock)?;
    lease.check()?;
    *now.lock().unwrap_or_else(PoisonError::into_inner) = start + Duration::seconds(95);
    let stale = lease.check();

    let refused = message(
        &stale
            .err()
            .context("a holder kept writing past its renewal")?,
    );
    assert!(
        refused.contains("renew"),
        "the holder does not say why it stopped: {refused}"
    );
    Ok(())
}

/// The age a check judges is the age when the check ends. Reading the generation takes as
/// long as Cloud Storage takes to answer, and an age sampled before that read let a holder
/// that crossed the line while it waited pass the check, with a push still to follow.
#[test]
fn a_check_judges_the_age_after_it_reads_the_object() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let storage = Arc::clone(&cloud.storage);
    let taken = Arc::new(AtomicUsize::new(usize::MAX));
    let seen = Arc::clone(&taken);
    // Ninety-five seconds pass while Cloud Storage answers the first read after the lease is
    // taken.
    let clock = Clock::from_fn(move || {
        let answered = reads(&storage).unwrap_or_default();
        if answered > seen.load(Ordering::SeqCst) {
            start + Duration::seconds(95)
        } else {
            start
        }
    });

    let lease = Lease::acquire_with(BUCKET, "server", "server@one", clock)?;
    taken.store(reads(&cloud.storage)?, Ordering::SeqCst);
    let checked = lease.check();

    let refused = message(
        &checked
            .err()
            .context("a check passed for a holder that crossed the line while it read")?,
    );
    assert!(
        refused.contains("renew"),
        "the holder does not say why it stopped: {refused}"
    );
    Ok(())
}

/// Runs `then` while `lease`'s renewal is under way: the renewal's write has landed and moved
/// the object's generation, and the fake storage holds its answer until `then` has returned.
/// Answers what `then` answered, once the renewal has returned too. The gate opens when it is
/// dropped, so a setup that fails early leaves no renewal waiting.
fn during_a_late_renewal<T>(
    cloud: &Cloud,
    lease: &Lease,
    then: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let (before, _) = cloud.held_by("server")?;
    let gate = cloud.storage.gate_next_write_answer()?;
    std::thread::scope(|scope| -> Result<T> {
        let renewal = scope.spawn(|| lease.renew());
        let answered = (|| -> Result<T> {
            let waited = std::time::Instant::now();
            while cloud.storage.generation("server")? == Some(before) {
                anyhow::ensure!(
                    waited.elapsed() < std::time::Duration::from_secs(30),
                    "the renewal never reached the storage"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            anyhow::ensure!(
                !renewal.is_finished(),
                "the renewal returned while its answer was held, so this test checks nothing"
            );
            then()
        })();
        gate.open();
        renewal
            .join()
            .map_err(|_| anyhow!("the renewal panicked"))??;
        answered
    })
}

/// A renewal's write moves the object's generation before the holder hears the new one. A
/// check that read the object in that gap saw a generation newer than the one this copy had
/// recorded and called the lease taken over, so the server gave a live lease up and refused
/// writes until it could take it again. A check now reads the object's holder: a newer
/// generation in this copy's exact name is this copy's own write, and the check takes it.
#[test]
fn a_check_during_a_renewal_whose_answer_is_late_keeps_the_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let lease = Lease::acquire_with(
        BUCKET,
        "server",
        "server@one",
        frozen(at("2026-10-27T12:00:00Z")?),
    )?;

    let checked = during_a_late_renewal(&cloud, &lease, || Ok(lease.check()))?;

    checked.context("a check during this copy's own renewal called the lease taken over")?;
    Ok(())
}

/// The control for [`a_check_during_a_renewal_whose_answer_is_late_keeps_the_lease`]: another
/// copy that takes the lease over while this copy's renewal waits for its answer writes the
/// object in its own name, and this copy's check still says the lease was taken over.
#[test]
fn a_takeover_during_a_renewal_whose_answer_is_late_still_fails_the_check() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let lease = Lease::acquire_with(BUCKET, "server", "server@one", frozen(start))?;

    let checked = during_a_late_renewal(&cloud, &lease, || {
        // Another copy, whose clock is past the takeover window, takes the lease while the
        // renewal's answer is held.
        let other = Lease::acquire_with(
            BUCKET,
            "server",
            "server@two",
            frozen(start + Duration::seconds(121)),
        )?;
        let checked = lease.check();
        drop(other);
        Ok(checked)
    })?;

    let refused = message(
        &checked
            .err()
            .context("a check passed after another copy took the lease over")?,
    );
    assert!(
        refused.contains("taken over"),
        "the check does not say the lease was taken over: {refused}"
    );
    Ok(())
}

/// Takes the `server` lease as `server@one` at `start`, then renews it once with the answer
/// to that renewal's write dropped: the object moves on in this copy's name while this copy
/// still records the generation before. Answers the lease and the generation the object holds.
fn lease_with_a_lost_renewal(cloud: &Cloud, start: DateTime<Utc>) -> Result<(Lease, i64)> {
    let lease = Lease::acquire_with(BUCKET, "server", "server@one", frozen(start))?;
    let (before, _) = cloud.held_by("server")?;
    cloud.storage.drop_write_answers(1)?;
    let renewed = lease.renew();
    let (after, held) = cloud.held_by("server")?;
    anyhow::ensure!(
        renewed.is_err() && after > before,
        "the renewal's answer was not lost after its write landed, so this test checks nothing: \
         {renewed:?}, generation {before} then {after}"
    );
    anyhow::ensure!(
        held.get("holder") == Some(&json!("server@one")),
        "the lost renewal did not write in this copy's name: {held}"
    );
    Ok((lease, after))
}

/// A renewal whose write lands but whose answer is lost — a reset connection, or the client's
/// timeout on a starved machine — leaves the object one generation on, in this copy's own name,
/// while this copy records the generation before. Every check then called the lease taken
/// over, and the server gave it up. A check now reads the object: in this copy's exact name and
/// newer than what it holds, it is this copy's own write, and the check takes its generation.
#[test]
fn a_check_after_a_renewal_whose_answer_was_lost_keeps_the_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let (lease, lost) = lease_with_a_lost_renewal(&cloud, at("2026-10-27T12:00:00Z")?)?;

    lease
        .check()
        .context("a check after this copy's own lost renewal called the lease taken over")?;
    let before = cloud.storage.writes()?.len();
    lease.renew()?;

    // One write, over the lost write's generation: a check that passed without recording it
    // would leave the renewal to write over the old one, be refused, and only then recover.
    let writes = cloud.storage.writes()?;
    let renewal = writes.get(before..).unwrap_or_default();
    assert_eq!(
        renewal.len(),
        1,
        "the renewal after the check wrote {} times",
        renewal.len()
    );
    assert_eq!(
        last_precondition(renewal)?,
        lost.to_string(),
        "the next renewal did not write over the generation the check took"
    );
    Ok(())
}

/// The age a check judges after it reads the object's holder is the age when those reads end:
/// they take as long as Cloud Storage takes, and a check that took this copy's own write after
/// a holder crossed the line while it read would let a push follow.
#[test]
fn a_check_that_takes_its_own_write_judges_the_age_after_reading_it() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let storage = Arc::clone(&cloud.storage);
    let first = Arc::new(AtomicUsize::new(usize::MAX));
    let seen = Arc::clone(&first);
    // Ninety-five seconds pass once Cloud Storage has answered the check's own read of the
    // generation, while the check reads the object's holder.
    let clock = Clock::from_fn(move || {
        let answered = reads(&storage).unwrap_or_default();
        if answered > seen.load(Ordering::SeqCst) {
            start + Duration::seconds(95)
        } else {
            start
        }
    });
    let lease = Lease::acquire_with(BUCKET, "server", "server@one", clock)?;
    cloud.storage.drop_write_answers(1)?;
    anyhow::ensure!(
        lease.renew().is_err(),
        "the renewal's answer was not lost, so this test checks nothing"
    );
    first.store(reads(&cloud.storage)? + 1, Ordering::SeqCst);

    let checked = lease.check();

    let refused =
        message(&checked.err().context(
            "a check took its own write for a holder that crossed the line while it read",
        )?);
    assert!(
        refused.contains("renew"),
        "the holder does not say why it stopped: {refused}"
    );
    Ok(())
}

/// The same lost answer, met by the next renewal rather than a check: its write is refused,
/// since the object is no longer at the generation this copy recorded, and the renewal marked
/// the lease lost, so `ctx lease run` killed its program. A refused renewal now reads the
/// object, finds this copy's own write, and writes again once over that generation.
#[test]
fn a_renewal_after_one_whose_answer_was_lost_keeps_the_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let (lease, lost) = lease_with_a_lost_renewal(&cloud, at("2026-10-27T12:00:00Z")?)?;

    lease
        .renew()
        .context("a renewal after this copy's own lost renewal called the lease lost")?;
    lease.check()?;

    let writes = cloud.storage.writes()?;
    assert_eq!(
        last_precondition(&writes)?,
        lost.to_string(),
        "the renewal did not write again over its own lost write's generation"
    );
    Ok(())
}

/// The control for the two tests above: another copy that takes the lease over after this
/// copy's lost renewal writes the object in its own name, and this copy's check and renewal
/// both still say the lease was taken over.
#[test]
fn a_takeover_after_a_lost_renewal_answer_still_fails_the_check_and_the_renewal() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let (lease, _) = lease_with_a_lost_renewal(&cloud, start)?;
    let other = Lease::acquire_with(
        BUCKET,
        "server",
        "server@two",
        frozen(start + Duration::seconds(121)),
    )?;

    let checked = lease.check();
    let renewed = lease.renew();
    drop(other);

    let refused = message(
        &checked
            .err()
            .context("a check passed after another copy took the lease over")?,
    );
    assert!(refused.contains("taken over"), "{refused}");
    let refused = message(
        &renewed
            .err()
            .context("a renewal passed after another copy took the lease over")?,
    );
    assert!(refused.contains("taken over"), "{refused}");
    Ok(())
}

/// An object in this copy's name at a generation older than the one this copy holds is no
/// write of this copy's to take, since generations only grow: the check still fails.
#[test]
fn an_older_object_in_this_copys_name_is_not_taken() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let lease = Lease::acquire_with(BUCKET, "server", "server@one", frozen(start))?;
    let (first, held) = cloud.held_by("server")?;
    lease.renew()?;
    cloud.storage.plant("server", first, &held)?;

    let checked = lease.check();

    let refused = message(
        &checked
            .err()
            .context("a check took an older object in this copy's name")?,
    );
    assert!(refused.contains("taken over"), "{refused}");
    Ok(())
}

/// A refused renewal that finds this copy's own write writes again once, over that write's
/// generation, and no more: when that write is refused too, the lease is lost.
#[test]
fn a_renewal_writes_again_once_after_finding_its_own_write() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let (lease, _) = lease_with_a_lost_renewal(&cloud, at("2026-10-27T12:00:00Z")?)?;
    let before = cloud.storage.writes()?.len();
    cloud
        .storage
        .refuse("POST", 412, "the object is at another generation")?;

    let renewed = lease.renew();

    let writes = cloud.storage.writes()?.len() - before;
    let refused = message(
        &renewed
            .err()
            .context("a renewal whose every write was refused passed")?,
    );
    assert_eq!(
        writes, 2,
        "the renewal wrote {writes} times, not twice: {refused}"
    );
    assert!(refused.contains("taken over"), "{refused}");
    Ok(())
}

#[test]
fn a_released_lease_is_free_at_once() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;

    let first = Lease::acquire(BUCKET, "fetch", "fetch@one")?;
    first.release()?;
    let second = Lease::acquire(BUCKET, "fetch", "fetch@two")?;

    let (_, held) = cloud.held_by("fetch")?;
    second.check()?;
    assert_eq!(held.get("holder"), Some(&json!("fetch@two")));
    assert_eq!(
        cloud.storage.deletes()?.len(),
        1,
        "the release did not delete the lease object"
    );
    Ok(())
}

/// What the fetch's Slack source asks before it rotates a credential: whether this process
/// holds the fetch lease now. It does from the moment the lease is taken until it is released
/// or dropped, and holding one role's lease is not holding another's.
#[test]
fn this_process_holds_a_lease_only_while_it_has_it() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _cloud = Cloud::start()?;

    assert!(!lease::holds("fetch"), "no lease is taken yet");
    let first = Lease::acquire(BUCKET, "fetch", "fetch@one")?;
    assert!(lease::holds("fetch"));
    assert!(
        !lease::holds("server"),
        "the fetch lease is not the server's"
    );
    first.release()?;
    assert!(!lease::holds("fetch"), "a released lease is not held");
    let second = Lease::acquire(BUCKET, "fetch", "fetch@two")?;
    assert!(lease::holds("fetch"));
    drop(second);
    assert!(!lease::holds("fetch"), "a dropped lease is not held");

    // A lease not renewed for as long as `check` refuses is not held either, though nothing
    // has marked it lost: another copy may take it over soon.
    let start = at("2026-10-27T12:00:00Z")?;
    let (clock, now) = movable(start);
    let stale = Lease::acquire_with(BUCKET, "fetch", "fetch@three", clock)?;
    assert!(lease::holds("fetch"));
    *now.lock().unwrap_or_else(PoisonError::into_inner) = start + Duration::seconds(95);
    assert!(
        !lease::holds("fetch"),
        "a lease 95 seconds unrenewed is held"
    );
    drop(stale);
    Ok(())
}
