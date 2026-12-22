//! The lease object: acquisition, takeover, renewal, checks and release against Cloud Storage's
//! generations and preconditions.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{anyhow, Context as _, Result};
use chrono::{DateTime, Duration, Utc};
use ctx_memory::lease::{self, Clock, Lease, Renewal};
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

/// Takes `object`'s lease as `holder`, with no background renewal: these tests drive every
/// renewal themselves, and a background one, due after 30 s of real time, would land in the
/// middle of a test that a starved machine has slowed past 30 s.
fn by_hand(object: &str, holder: &str, clock: Clock) -> Result<Lease> {
    Lease::acquire_with_renewal(BUCKET, object, holder, clock, Renewal::ByHand)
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

    let lease = by_hand("fetch", "fetch@one", clock)?;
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

    let lease = by_hand("server", "server@one", clock)?;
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

    let lease = by_hand("server", "server@one", clock)?;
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
///
/// The renewal must not have recorded its generation before `then` ended, or the test checks
/// nothing. With its answer held, a renewal that returned by then can only have failed: on a
/// loaded machine the client's 20 s timeout can end it, which leaves its generation unrecorded,
/// as a late answer does. So such a failure is shown and allowed, and the renewal's own result
/// fails the test only by a panic.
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
            then()
        })();
        // Read before the gate opens: whether the renewal had returned when `then` ended.
        let returned_early = renewal.is_finished();
        gate.open();
        let renewed = renewal
            .join()
            .map_err(|_| anyhow!("the renewal panicked"))?;
        let answered = answered?;
        anyhow::ensure!(
            !(returned_early && renewed.is_ok()),
            "the renewal recorded its generation before the check ended, so this test checks \
             nothing"
        );
        if let Err(error) = renewed {
            eprintln!("the held renewal ended without its answer: {error:#}");
        }
        Ok(answered)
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
    let lease = by_hand("server", "server@one", frozen(at("2026-10-27T12:00:00Z")?))?;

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
    let lease = by_hand("server", "server@one", frozen(start))?;

    let checked = during_a_late_renewal(&cloud, &lease, || {
        // Another copy, whose clock is past the takeover window, takes the lease while the
        // renewal's answer is held.
        let other = by_hand(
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
    let lease = by_hand("server", "server@one", frozen(start))?;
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
/// they take as long as Cloud Storage takes. A check that took this copy's own write for a
/// holder that crossed the line while it read passed a copy whose lease another copy could
/// take over at that same moment, and a push followed beside that copy's.
#[test]
fn a_check_that_takes_its_own_write_judges_the_age_after_reading_it() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let late = start + Duration::seconds(160);
    let storage = Arc::clone(&cloud.storage);
    let base = Arc::new(Mutex::new(start));
    let jump_at = Arc::new(AtomicUsize::new(usize::MAX));
    let (reading, seen) = (Arc::clone(&base), Arc::clone(&jump_at));
    // Once Cloud Storage has answered the read `jump_at` names, the clock reads `late`: time
    // passes while it answers.
    let clock = Clock::from_fn(move || {
        if reads(&storage).unwrap_or_default() >= seen.load(Ordering::SeqCst) {
            late
        } else {
            *reading.lock().unwrap_or_else(PoisonError::into_inner)
        }
    });
    let lease = by_hand("server", "server@one", clock)?;
    // A renewal at 30 s whose write lands and whose answer is lost.
    *base.lock().unwrap_or_else(PoisonError::into_inner) = start + Duration::seconds(30);
    cloud.storage.drop_write_answers(1)?;
    anyhow::ensure!(
        lease.renew().is_err(),
        "the renewal's answer was not lost, so this test checks nothing"
    );
    // 89 s after the acquisition, the last renewal this copy recorded: both judgments around
    // the check's own read pass. The check's read is one read; the clock jumps once Cloud
    // Storage has answered the first of the two that take this copy's own write.
    *base.lock().unwrap_or_else(PoisonError::into_inner) = start + Duration::seconds(89);
    jump_at.store(reads(&cloud.storage)? + 2, Ordering::SeqCst);

    let checked = lease.check();
    // At that same moment another copy finds the lost write 130 s old and takes the lease.
    let other = by_hand("server", "server@two", frozen(late))
        .context("another copy could not take the lease over, so this test checks nothing")?;
    drop(other);

    let refused = message(&checked.err().context(
        "a check passed 160 s after this copy's last recorded renewal, while another copy took \
         the lease over",
    )?);
    assert!(
        refused.contains("renew"),
        "the holder does not say why it stopped: {refused}"
    );
    Ok(())
}

/// This copy's next renewal can land while a check reads: the object moves on again, in this
/// copy's name, between the check's read of the generation and the read that takes its own
/// write. Every write since the one this copy recorded is its own, so the check takes the
/// newest and keeps the lease rather than calling it taken over.
#[test]
fn a_check_keeps_the_lease_when_its_own_renewal_lands_while_it_reads() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let storage = Arc::clone(&cloud.storage);
    let base = Arc::new(Mutex::new(start));
    let land_at = Arc::new(AtomicUsize::new(usize::MAX));
    let landed = Arc::new(AtomicBool::new(false));
    let (reading, seen, landing) = (Arc::clone(&base), Arc::clone(&land_at), Arc::clone(&landed));
    // The first time the clock is read once Cloud Storage has answered the read `land_at`
    // names, this copy's renewal lands: the object moves on a generation, in this copy's name.
    let clock = Clock::from_fn(move || {
        let now = *reading.lock().unwrap_or_else(PoisonError::into_inner);
        let answered = reads(&storage).unwrap_or_default();
        if seen
            .compare_exchange(answered, usize::MAX, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let planted = storage.object("server").and_then(|object| {
                let (generation, _) = object.ok_or_else(|| anyhow!("the lease object is gone"))?;
                storage.plant(
                    "server",
                    generation + 1,
                    &json!({
                        "version": 1,
                        "holder": "server@one",
                        "renewed_at": now.to_rfc3339(),
                    }),
                )
            });
            landing.store(planted.is_ok(), Ordering::SeqCst);
        }
        now
    });
    let lease = by_hand("server", "server@one", clock)?;
    *base.lock().unwrap_or_else(PoisonError::into_inner) = start + Duration::seconds(30);
    cloud.storage.drop_write_answers(1)?;
    anyhow::ensure!(
        lease.renew().is_err(),
        "the renewal's answer was not lost, so this test checks nothing"
    );
    *base.lock().unwrap_or_else(PoisonError::into_inner) = start + Duration::seconds(60);
    // The renewal lands as the check judges the age after its read of the generation.
    land_at.store(reads(&cloud.storage)? + 1, Ordering::SeqCst);

    let checked = lease.check();

    anyhow::ensure!(
        landed.load(Ordering::SeqCst),
        "the renewal never landed during the check, so this test checks nothing"
    );
    checked.context("a check called the lease taken over though every write since was this copy's")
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
    let other = by_hand(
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
    let lease = by_hand("server", "server@one", frozen(start))?;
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

/// A lease taken with [`Lease::acquire_with`], as every production caller takes one, renews
/// itself in the background every 30 s. Its first renewal lands no sooner than 25 s after the
/// acquisition returns (the renewal thread starts its wait just before that), over the
/// acquisition's generation, and well inside the 120 s takeover window.
#[test]
fn a_lease_taken_with_acquire_with_renews_itself_every_30_seconds() -> Result<()> {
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
    let acquired = std::time::Instant::now();
    let (taken, _) = cloud.held_by("server")?;
    let before = cloud.storage.writes()?.len();

    while cloud.storage.writes()?.len() == before {
        anyhow::ensure!(
            acquired.elapsed() < std::time::Duration::from_secs(120),
            "the lease did not renew itself within 120 s"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    let renewed = acquired.elapsed();
    anyhow::ensure!(
        renewed >= std::time::Duration::from_secs(25),
        "the lease renewed itself {renewed:?} after it was taken, sooner than every 30 s"
    );
    let writes = cloud.storage.writes()?;
    assert_eq!(
        last_precondition(writes.get(before..).unwrap_or_default())?,
        taken.to_string(),
        "the background write was not a renewal over the acquisition's generation"
    );
    lease.check()?;
    Ok(())
}

/// A release after a renewal whose answer was lost met the object a generation on, in this
/// copy's own name: its removal at the generation it recorded was refused, so the object
/// stayed and the next copy waited out the takeover window. The release now finds its own
/// write and removes the object at that write's generation.
#[test]
fn a_release_after_a_lost_renewal_answer_frees_the_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let (lease, lost) = lease_with_a_lost_renewal(&cloud, at("2026-10-27T12:00:00Z")?)?;

    lease.release()?;

    let left = cloud.storage.object("server")?;
    anyhow::ensure!(
        left.is_none(),
        "the release left this copy's own write in place: {left:?}"
    );
    assert_eq!(
        last_precondition(&cloud.storage.deletes()?)?,
        lost.to_string(),
        "the release did not remove the object at its own write's generation"
    );
    Ok(())
}

/// The control for [`a_release_after_a_lost_renewal_answer_frees_the_lease`]: when another copy
/// has taken the lease over since the lost answer, the release leaves that copy's object alone.
#[test]
fn a_release_after_a_takeover_leaves_the_other_copys_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let (lease, _) = lease_with_a_lost_renewal(&cloud, start)?;
    let other = by_hand(
        "server",
        "server@two",
        frozen(start + Duration::seconds(121)),
    )?;

    lease.release()?;

    let (_, held) = cloud
        .held_by("server")
        .context("the release removed another copy's lease")?;
    other.check()?;
    assert_eq!(held.get("holder"), Some(&json!("server@two")));
    Ok(())
}

/// An acquisition whose write landed but whose answer was lost failed, and left the object in
/// this copy's own name, renewed moments before, so the next run waited out the takeover window
/// as if another copy held it. The acquisition now reads the object again when its write gets
/// no answer, and takes the write it finds in its own exact name; another name is still
/// refused.
#[test]
fn an_acquisition_whose_answer_was_lost_takes_its_own_write() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    cloud.storage.drop_write_answers(1)?;

    let lease = by_hand("server", "server@one", frozen(start))
        .context("an acquisition whose answer was lost failed though its write landed")?;

    let (landed, held) = cloud.held_by("server")?;
    assert_eq!(held.get("holder"), Some(&json!("server@one")));
    let other = by_hand("server", "server@two", frozen(start));
    let refused = message(
        &other
            .err()
            .context("another copy took a lease this copy took moments ago")?,
    );
    assert!(refused.contains("server@one"), "{refused}");
    lease.check()?;
    let before = cloud.storage.writes()?.len();
    lease.renew()?;
    let writes = cloud.storage.writes()?;
    assert_eq!(
        last_precondition(writes.get(before..).unwrap_or_default())?,
        landed.to_string(),
        "the acquisition did not hold the generation its unanswered write got"
    );
    Ok(())
}

/// A server whose check fails gives its handle up without freeing the object (`forsake`), and
/// its next write takes the lease again in the same name. That acquisition found the object
/// in its own name, renewed less than 120 s before, and refused it as another copy's, so
/// writes stopped until the takeover window passed. It now takes the object back at once,
/// over its generation, while another name is still refused.
#[test]
fn an_acquisition_takes_back_a_lease_its_name_gave_up_without_freeing() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let first = by_hand("server", "server@one", frozen(start))?;
    let (forsaken, _) = cloud.held_by("server")?;
    first.forsake();
    let later = start + Duration::seconds(60);

    let other = by_hand("server", "server@two", frozen(later));
    let before = cloud.storage.writes()?.len();
    let lease = by_hand("server", "server@one", frozen(later))
        .context("a name could not take back a lease it gave up without freeing")?;

    let refused = message(
        &other
            .err()
            .context("another copy took a lease renewed 60 s before")?,
    );
    assert!(refused.contains("server@one"), "{refused}");
    lease.check()?;
    let writes = cloud.storage.writes()?;
    assert_eq!(
        last_precondition(writes.get(before..).unwrap_or_default())?,
        forsaken.to_string(),
        "the acquisition did not write over the given-up lease's generation"
    );
    Ok(())
}

/// Two live leases in one name would each take the other's writes as their own, so a second
/// lease of one object in the name a live lease of this process holds is refused, and the
/// first keeps renewing. Once the first is released, the name may take the lease again.
#[test]
fn a_second_lease_in_one_name_is_refused_while_the_first_lives() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let first = by_hand("server", "server@one", frozen(start))?;
    // Past the takeover window by the second's clock, so only the name can refuse it.
    let later = start + Duration::seconds(121);

    let second = by_hand("server", "server@one", frozen(later));

    let refused = message(
        &second
            .err()
            .context("a second lease in one name was taken while the first lived")?,
    );
    assert!(refused.contains("already holds"), "{refused}");
    first.renew()?;
    first.check()?;
    first.release()?;
    let again = by_hand("server", "server@one", frozen(later))
        .context("a name whose lease was released could not take it again")?;
    again.check()?;
    Ok(())
}

/// Waits until the `server` object's generation is no longer `before`: a gated write or removal
/// has been applied while its answer is held.
fn applied(cloud: &Cloud, before: Option<i64>) -> Result<()> {
    let waited = std::time::Instant::now();
    while cloud.storage.generation("server")? == before {
        anyhow::ensure!(
            waited.elapsed() < std::time::Duration::from_secs(30),
            "the gated request never reached the storage"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

/// A name is reserved from before an acquisition's first request. Before, two acquisitions in
/// one name could both find no lease of this process in it: the first wrote and waited for its
/// answer, the second found that write in its own name and took it, and both then held the
/// lease, each taking the other's writes as its own.
#[test]
fn a_second_acquisition_in_one_name_is_refused_while_the_first_waits_for_its_answer() -> Result<()>
{
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let gate = cloud.storage.gate_next_write_answer()?;

    let (first, second, waiting) = std::thread::scope(|scope| -> Result<_> {
        let first = scope.spawn(|| by_hand("server", "server@one", frozen(start)));
        let second = applied(&cloud, None).map(|()| by_hand("server", "server@one", frozen(start)));
        let waiting = !first.is_finished();
        gate.open();
        let first = first
            .join()
            .map_err(|_| anyhow!("the first acquisition panicked"))?;
        Ok((first, second?, waiting))
    })?;

    let first = first.context("the first acquisition failed")?;
    anyhow::ensure!(
        waiting,
        "the first acquisition returned before the second was made, so this test checks nothing"
    );
    let refused = message(&second.err().context(
        "a second acquisition in one name was taken while the first waited for its answer",
    )?);
    assert!(refused.contains("already holds"), "{refused}");
    first.check()?;
    Ok(())
}

/// A name stays reserved until its lease's release has finished. Before, the release gave the
/// name back first: a lease taken in it meanwhile could find the object in its own name and
/// take it, and the release could then remove that lease's object as its own write.
#[test]
fn a_name_stays_reserved_until_its_release_has_finished() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let first = by_hand("server", "server@one", frozen(start))?;
    let before = cloud.storage.generation("server")?;
    let gate = cloud.storage.gate_next_write_answer()?;

    let (released, second, waiting) = std::thread::scope(|scope| -> Result<_> {
        let release = scope.spawn(|| first.release());
        let second =
            applied(&cloud, before).map(|()| by_hand("server", "server@one", frozen(start)));
        let waiting = !release.is_finished();
        gate.open();
        let released = release
            .join()
            .map_err(|_| anyhow!("the release panicked"))?;
        Ok((released, second?, waiting))
    })?;

    released?;
    anyhow::ensure!(
        waiting,
        "the release returned before the second acquisition was made, so this test checks nothing"
    );
    let refused = message(
        &second
            .err()
            .context("a lease was taken in a name whose release had not finished")?,
    );
    assert!(refused.contains("already holds"), "{refused}");
    let again = by_hand("server", "server@one", frozen(start))
        .context("a name whose release had finished could not take the lease again")?;
    again.check()?;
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
