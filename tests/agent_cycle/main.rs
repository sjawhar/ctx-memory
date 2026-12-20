//! The scheduled cycle reads text that outside parties wrote, so what its session is
//! allowed to do is part of this repository's contract, not a deployment detail.

mod filesystem;
mod fixtures;
mod job_log;
mod jq_programs;
mod lease;
mod ledger;
mod live_session;
mod outcome;
mod pass_fixtures;
mod passes;
mod policy;
#[path = "../support/progress.rs"]
mod progress;
mod repeats;
mod review_capture;
mod settle;
/// The server tests' helpers: a real `ctx serve` child and the fixtures it serves, so a live
/// session can read through the real client against a real server.
#[path = "../support/mod.rs"]
mod support;
mod termination;
mod thread_fixtures;
mod thread_notes;
mod threads;
mod trial;
mod trial_stores;
