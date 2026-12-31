//! Thread runner tests for retained ledger, replay, release, session behavior, and the runner's
//! contract with `ctx extract`. `harness` is the thread runner's test harness, which every test
//! that runs its functions shares.

mod backlog;
pub(crate) mod harness;
mod lifecycle;
mod replay;
mod report;
mod rounds;
mod thread_extract;
