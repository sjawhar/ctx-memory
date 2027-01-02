//! A markdown-backed context graph for agents.

pub mod api;
pub mod atomic;
pub mod backfill;
pub mod cli;
pub mod config;
pub mod context;
pub mod context_source;
pub mod credentials;
pub mod cursor;
pub mod db;
pub mod delta;
pub mod eligibility;
pub mod embed;
pub mod exclude;
pub mod extract;
pub mod extract_toml;
pub mod fetch;
pub mod fetch_index;
pub mod git;
pub mod index;
pub mod lag;
pub mod lease;
pub mod ledger;
pub mod marker;
mod member_login;
mod model_identity;
mod model_proxy;
pub mod open;
pub mod output;
pub mod plugin;
pub mod pointer;
pub mod proc;
pub mod protocol;
mod read_ahead;
pub mod record;
pub mod records_schema;
pub mod redact;
pub mod remote;
pub mod render;
pub mod replay;
pub mod resolve;
pub mod rewind;
pub mod schema;
pub mod search;
pub mod server;
pub mod session_id;
pub mod settle;
pub mod slack_login;
pub mod source;
pub mod store;
pub mod sweep;
pub mod thread;
pub mod tree;
pub mod unit;
pub mod windows;

#[cfg(test)]
#[path = "../tests/support/progress.rs"]
mod progress;

#[cfg(test)]
#[path = "../tests/support/test_environment.rs"]
mod test_environment;
