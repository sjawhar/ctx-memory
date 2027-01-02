//! `ctx db migrate` and `ctx db status` against the test Postgres that `scripts/test-pg` starts,
//! and the grants of each group role, each tried as a user that holds that role alone.
//!
//! Every test makes a database of its own on the server `CTX_TEST_DATABASE_URL` names. Without
//! that variable a test prints `skipped: CTX_TEST_DATABASE_URL is unset` and passes, but under
//! `CI` it fails, so no Postgres test passes in CI by skipping.

#[path = "../support/mod.rs"]
mod support;

mod harness;
mod migrations;
mod no_account;
mod permissions;
mod status;
mod tls_and_tokens;
