//! Built-in Gmail source.
//!
//! The cursor is the mailbox history ID: a fetch asks `users.history.list` for what changed
//! since the last run, and a first fetch reads the mailbox's current history ID, lists the
//! backfill window, and stores that ID. A history walk fetches at most `MAX_HISTORY_MESSAGES`
//! messages a run, and a listing reads at most `MAX_SLICE_DAYS` a run, carrying the history ID
//! it read first and the time it began in the cursor until a slice reaches the window end, so a
//! long gap takes several runs. A carried ID Gmail no longer holds starts the listing again.
//!
//! Mail that arrived after the window end waits for the next window. Mail dated later than any
//! clock has reached ([`crate::source::latest_believable`]) is stored at the window end with a warning,
//! so a wrong date cannot hold the cursor.
//!
//! Mail from a mailing list the deployment excludes by its `List-Id` ([`lists`]), mail whose
//! text names a key of the content net ([`super::content_net`]), and mail from, to, cc or
//! reply-to an address of the net, is never stored, on any path that makes a record of a
//! message: a history walk, a listing, and a resolve. Each drop is logged to standard error by
//! its pointer ([`super::content_net::withheld`]).

mod addresses;
mod fetch;
mod lists;
mod relay;
mod render;

use anyhow::{bail, Context as _, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::config::SourceConfig;

use super::content_net::{ContentNet, NetLists};
use super::{Message, Op, Request, Source};
use fetch::{
    emit_fetch_hello, emit_resolve_hello, fetch_with_api, resolve_with_api, GoogleGmailApi,
    Withheld,
};
use lists::ExcludedLists;
pub(super) use lists::EXCLUDE_LIST_IDS_ENV;

pub(crate) use relay::relay;
pub use relay::Relay;
pub use render::record_from_message;

/// The single mailbox an address header names, or none when it names several or cannot be read.
pub(crate) fn single_mailbox(header: &str) -> Option<String> {
    let mut addresses = addresses::mailboxes(header).addresses.into_iter();
    let address = addresses.next()?;
    addresses.next().is_none().then_some(address)
}

/// The first value of a Gmail header ([`headers`]).
pub(crate) fn header<'a>(raw: &'a Value, name: &str) -> Option<&'a str> {
    headers(raw, name).next()
}

/// Every value of a Gmail header, in order, with its field name compared without regard to ASCII
/// case.
pub(crate) fn headers<'a: 'n, 'n>(
    raw: &'a Value,
    name: &'n str,
) -> impl Iterator<Item = &'a str> + 'n {
    raw.pointer("/payload/headers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(move |header| {
            let key = header.get("name")?.as_str()?;
            key.eq_ignore_ascii_case(name)
                .then(|| header.get("value").and_then(Value::as_str))
                .flatten()
        })
}

/// The operations this source's hello declares, for a fetch and a resolve alike.
pub(super) const OPS: &[Op] = &[Op::Fetch, Op::Resolve];

/// The mailbox is one stream; Gmail has no per-label cursors.
const STREAM: &str = "me";
const DEFAULT_QUERY: &str = "-category:promotions -category:social";

/// Built-in source for Gmail messages.
pub struct GmailSource;

impl GmailSource {
    /// Creates a Gmail source that calls the Gmail API.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for GmailSource {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for GmailSource {
    fn run(&self, request: &Request, sink: &mut dyn FnMut(Message) -> Result<()>) -> Result<()> {
        match request {
            Request::Fetch(request) => {
                let config = parse_config(&request.config)?;
                let withheld = withheld(&config)?;
                emit_fetch_hello(request, sink)?;
                let api = GoogleGmailApi::load()?;
                fetch_with_api(request, &config, &withheld, &api, sink)
            }
            Request::Resolve(request) => {
                let config = parse_config(&request.config)?;
                let withheld = withheld(&config)?;
                emit_resolve_hello(request, sink)?;
                let api = GoogleGmailApi::load()?;
                resolve_with_api(request, &withheld, &api, sink)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GmailConfig {
    #[serde(default = "default_query")]
    query: String,
    /// List-IDs whose mail is never stored ([`lists`]).
    #[serde(default)]
    exclude_list_ids: Vec<String>,
    /// Keys of the content net: mail whose text names one is never stored.
    #[serde(default)]
    exclude_keys: Vec<String>,
    /// Terms of the content net: mail whose text names one whole is never stored.
    #[serde(default)]
    exclude_terms: Vec<String>,
    /// Repositories of the content net, `owner/name`: mail whose text names one is never stored.
    #[serde(default)]
    exclude_repositories: Vec<String>,
    /// Addresses of the content net: mail from, to, cc or reply-to one is never stored.
    #[serde(default)]
    exclude_emails: Vec<String>,
    /// Which of GitHub's notification mail is stored. The fetch reads it through the
    /// eligibility rule ([`crate::eligibility`]), not this source ([`notification_rule`]).
    #[serde(default, rename = "github_notification_rule")]
    _github_notification_rule: NotificationRule,
}

/// The one setting of a Gmail source the eligibility rule reads. The other settings are the
/// source's own: one the source does not know fails its fetch, and not every read of the
/// windows the rule judges.
#[derive(Deserialize)]
struct NotificationSettings {
    #[serde(default)]
    github_notification_rule: NotificationRule,
}

/// Which of GitHub's notification mail a Gmail source stores: all of it, or only what names or
/// needs the person of the tree's GitHub source.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationRule {
    #[default]
    All,
    EligibleOnly,
}

impl GmailConfig {
    fn net_lists(&self) -> NetLists<'_> {
        NetLists {
            keys: &self.exclude_keys,
            terms: &self.exclude_terms,
            repositories: &self.exclude_repositories,
            addresses: &self.exclude_emails,
        }
    }
}

fn default_query() -> String {
    DEFAULT_QUERY.to_owned()
}

fn parse_config(value: &Value) -> Result<GmailConfig> {
    GmailConfig::deserialize(value).context("parsing Gmail source configuration")
}

pub(super) fn validate_config(value: &Value) -> Result<()> {
    let config = parse_config(value)?;
    excluded_lists(&config, None)?;
    ContentNet::validate_settings(&config.net_lists())
}

/// Checks that `stream` is the mailbox's one stream, whose cursor reads a bare RFC 3339 time as
/// the time to list from (`collect` in `fetch.rs`, `TokenCursor::Time`).
pub(super) fn check_rewind_stream(stream: &str) -> Result<()> {
    if stream == STREAM {
        return Ok(());
    }
    bail!("a gmail source reads one stream, {STREAM}, not {stream}")
}

/// The notification rule a Gmail source's configuration names, read as the source reads it
/// ([`NotificationRule`]), the source's other settings left to the source.
///
/// # Errors
///
/// Returns an error when `github_notification_rule` names no rule.
pub fn notification_rule(source: &SourceConfig) -> Result<NotificationRule> {
    let settings: NotificationSettings = serde_json::from_value(super::config_json(source)?)
        .context("reading github_notification_rule")?;
    Ok(settings.github_notification_rule)
}

fn excluded_lists(config: &GmailConfig, environment: Option<&str>) -> Result<ExcludedLists> {
    ExcludedLists::from_parts(&config.exclude_list_ids, environment)
        .context("reading Gmail exclude_list_ids")
}

/// The mail this source never stores, by its list, its text and its addresses: the
/// configuration's `exclude_list_ids` and the content net's lists, and what
/// [`EXCLUDE_LIST_IDS_ENV`] and the net's variables add, read in the environment of the process
/// that runs the source, the fetch or the server, and never a caller's. Refused while
/// `--content-net` did not turn the settings on.
fn withheld(config: &GmailConfig) -> Result<Withheld> {
    let environment = super::environment(EXCLUDE_LIST_IDS_ENV)?;
    let lists = excluded_lists(config, environment.as_deref())?;
    if !lists.is_empty() {
        super::content_net::require("exclude_list_ids or CTX_GMAIL_EXCLUDE_LIST_IDS")?;
    }
    let net = ContentNet::configured(&config.net_lists())?;
    Ok(Withheld { lists, net })
}

#[cfg(test)]
mod tests;
