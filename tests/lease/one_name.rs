//! One lease per holder name in a process: a name is reserved from before an acquisition's
//! first request until the lease's object is freed, and a second lease in it is refused
//! meanwhile.

use anyhow::{anyhow, Context as _, Result};
use chrono::{DateTime, Duration, Utc};
use ctx_memory::lease::Clock;

use crate::fixtures::{applied, at, by_hand, frozen, message, Cloud};

/// A name reserved for an acquisition is given back however the acquisition ends. Before, the
/// reservation was removed only when the acquisition returned an error: a clock that panicked
/// part way left the name reserved for the life of the process, and the server, which survives
/// a panicking request, would have refused every later write.
#[test]
fn a_name_is_given_back_when_its_acquisition_panics() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _cloud = Cloud::start()?;
    // An unwind as a panic makes one, without the panic hook's message.
    let panicking = Clock::from_fn(|| -> DateTime<Utc> {
        std::panic::resume_unwind(Box::new("the test's clock panics"))
    });

    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        by_hand("server", "server@one", panicking)
    }));

    anyhow::ensure!(
        unwound.is_err(),
        "the acquisition did not panic, so this test checks nothing"
    );
    let again = by_hand("server", "server@one", frozen(at("2026-10-27T12:00:00Z")?))
        .context("a name stayed reserved after its acquisition panicked")?;
    again.check()?;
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
