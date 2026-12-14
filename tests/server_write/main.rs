//! The server is the only writer of records: it checks every write, commits it under the
//! caller's name and pushes it.

#[path = "../support/mod.rs"]
mod support;

mod batch;
mod clone_and_follow;
mod equivalent;
mod fixtures;
mod guard;
mod lease_and_shutdown;
mod logging;
mod remote_failure;
mod requests;
mod review_writers;
mod validation;
