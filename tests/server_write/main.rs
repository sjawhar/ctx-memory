//! The server is the only writer of records: it checks every write, commits it under the
//! caller's name and pushes it.

#[path = "../support/mod.rs"]
mod shared_support;

mod support {
    pub use crate::shared_support::*;
}

mod batch;
mod clone_and_follow;
mod equivalent;
mod fixtures;
#[cfg(target_os = "linux")]
mod group_cleanup;
mod guard;
mod lease_and_shutdown;
mod ledger;
mod logging;
mod orphans;
mod remote_failure;
mod requests;
mod review_writers;
mod stopped_pull;
mod stopped_push;
mod validation;
mod whole_tree;
