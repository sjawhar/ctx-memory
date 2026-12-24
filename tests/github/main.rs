//! The GitHub source acts as the deployment's GitHub App: it mints a read-only installation
//! token for every installation it is told to read, and touches no other installation. These
//! checks drive the real client against a fake GitHub so the request GitHub would receive is
//! asserted, not assumed.

#[path = "../support/echo_env.rs"]
mod echo_env;
#[path = "../support/mod.rs"]
mod support;

mod backoff;
mod bus;
mod client_contract;
mod cursors_and_commits;
mod excluded;
mod fetch_eligibility;
mod fixtures;
mod lag;
mod no_loss;
mod pagination;
mod public_repositories;
mod repository_comments;
mod retirement;
mod stand;
mod transport;
