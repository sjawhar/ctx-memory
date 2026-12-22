//! A write in this copy's exact name that it has not recorded, its answer late or lost: the
//! check, the renewal, the release and the acquisition each take it as this copy's own, and
//! each still refuses an object in another copy's name.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{anyhow, Context as _, Result};
use chrono::{DateTime, Duration, Utc};
use ctx_memory::lease::{Clock, Lease};
use serde_json::json;

use crate::fixtures::{applied, at, by_hand, frozen, last_precondition, message, reads, Cloud};

/// Runs `then` while `lease`'s renewal is under way: the renewal's write has landed and moved
/// the object's generation, and the fake storage holds its answer until `then` has returned.
/// Answers what `then` answered, once the renewal has returned too. The gate opens when it is
/// dropped, so a setup that fails early leaves no renewal waiting.
///
/// The renewal must not have recorded its generation before `then` ended, or the test checks
/// nothing. With its answer held, a renewal that returned by then can only have failed. The one
/// failure allowed is the HTTP client's own request timeout ending the renewal while the gate
/// still held its answer, which a loaded machine can reach: it leaves the generation
/// unrecorded, as a late answer does, and is shown. Any other error of the renewal, and any
/// error once the gate has opened, fails the test.
fn during_a_late_renewal<T>(
    cloud: &Cloud,
    lease: &Lease,
    then: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let (before, _) = cloud.held_by("server")?;
    let gate = cloud.storage.gate_next_write_answer()?;
    std::thread::scope(|scope| -> Result<T> {
        let renewal = scope.spawn(|| lease.renew());
        let answered = applied(cloud, Some(before)).and_then(|()| then());
        // Read before the gate opens: whether the renewal had returned when `then` ended.
        let returned_early = renewal.is_finished();
        gate.open();
        let renewed = renewal
            .join()
            .map_err(|_| anyhow!("the renewal panicked"))?;
        let answered = answered?;
        match renewed {
            Ok(()) => anyhow::ensure!(
                !returned_early,
                "the renewal recorded its generation before the check ended, so this test \
                 checks nothing"
            ),
            Err(error) if returned_early && timed_out(&error) => {
                eprintln!("the held renewal timed out without its answer: {error:#}");
            }
            Err(error) => {
                return Err(error.context(
                    "the held renewal failed, and not by the client's timeout while its answer \
                     was held",
                ))
            }
        }
        Ok(answered)
    })
}

/// Whether `error` is the HTTP client's own request timeout.
fn timed_out(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
    })
}

/// The control for [`during_a_late_renewal`]'s one allowed failure: a held renewal that fails
/// otherwise, here by a connection closed with no answer once the gate opens, fails the test
/// rather than being shown and allowed.
#[test]
fn a_held_renewal_that_fails_otherwise_than_by_timing_out_fails_the_test() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let lease = by_hand("server", "server@one", frozen(at("2026-10-27T12:00:00Z")?))?;
    cloud.storage.drop_write_answers(1)?;

    let helped = during_a_late_renewal(&cloud, &lease, || Ok(()));

    let refused = message(
        &helped
            .err()
            .context("the helper allowed a renewal that failed otherwise than by timing out")?,
    );
    assert!(refused.contains("not by the client's timeout"), "{refused}");
    Ok(())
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

/// An acquisition whose write gets no answer reads the object twice more before it takes its
/// own write, and those requests take as long as Cloud Storage takes, while the renewal time it
/// wrote was read before them. Judged once they end, an acquisition 125 s after that time is
/// refused, as a check would refuse it: answered Ok, its caller could write while another copy
/// takes the lease over at that same moment.
#[test]
fn an_unanswered_acquisition_judges_the_age_after_its_reads() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let start = at("2026-10-27T12:00:00Z")?;
    let late = start + Duration::seconds(125);
    let storage = Arc::clone(&cloud.storage);
    // Once the acquisition's write has reached Cloud Storage, the clock reads `late`: time
    // passes while it answers.
    let clock = Clock::from_fn(move || {
        let written = storage
            .requests()
            .unwrap_or_default()
            .iter()
            .any(|request| request.method == "POST");
        if written {
            late
        } else {
            start
        }
    });
    cloud.storage.drop_write_answers(1)?;

    let taken = by_hand("server", "server@one", clock);

    // At that same moment another copy finds the object 125 s old and takes it over.
    let other = by_hand("server", "server@two", frozen(late))
        .context("another copy could not take the lease over, so this test checks nothing")?;
    drop(other);
    let refused = message(&taken.err().context(
        "an unanswered acquisition answered Ok 125 s after the renewal time it wrote, while \
         another copy took the lease over",
    )?);
    assert!(refused.contains("too late to write under"), "{refused}");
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
