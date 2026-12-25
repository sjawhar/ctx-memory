//! Built-in Gmail source, which reads the mailbox through Gmail's MCP server.
//!
//! Gmail's MCP tools give no history and no change feed, so a fetch finds new mail by searching
//! for the threads with mail after the time its cursor names, less an hour ([`super::OVERLAP`]),
//! since Google's search can name a message some minutes after its date. The cursor names that
//! time and the messages the last listing saw in its overlap, `<rfc3339>;<id>,<id>,…`
//! ([`super::SeenCursor`]), so a message is read once. Every cursor an earlier build wrote, a
//! history ID with the time beside it, a sliced listing's, or a bare time, gives its time and no
//! seen message, so the first fetch lists that hour again and loses no mail between; a bare
//! history ID, which names no time, stops the stream until a rewind gives it one. A listing reads
//! at most `MAX_SLICE_DAYS` a run and names the slice's end, so a long gap takes several runs.
//!
//! Mail that arrived after the window end waits for the next window. Mail dated later than any
//! clock has reached ([`crate::source::latest_believable`]) is stored at the window end with a warning,
//! so a wrong date cannot hold the cursor.
//!
//! Mail from a mailing list the deployment excludes ([`lists`]) is left out of a fetch's search
//! by its List-ID, since no MCP tool gives a message's `List-Id`, and one more search for the
//! lists' mail names the threads whose list mail is dated in the fetch's span, whose candidates
//! the fetch withholds too (`Withheld::list_threads` in `fetch.rs`). A resolve cannot tell a
//! message's list, so it answers a list's mail. Mail whose text names a key of the content net
//! ([`super::content_net`]), and mail from, to or cc an address of the net, is never stored, on
//! any path that makes a record of a message: a listing and a resolve. Each drop is logged to
//! standard error by its pointer ([`super::content_net::withheld`]).

mod addresses;
mod fetch;
mod lists;
mod relay;
mod render;

use anyhow::{bail, Context as _, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::api::google::Usage;
use crate::config::SourceConfig;

use super::content_net::{ContentNet, NetLists};
use super::{Message, Op, Request, Source};
use fetch::{
    emit_fetch_hello, emit_resolve_hello, fetch_with_api, resolve_with_api, McpGmailApi, Withheld,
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
/// case, in either shape of message the store holds.
///
/// A message of Gmail's REST API, which the store's earlier windows hold, carries its headers in
/// `payload.headers`. A message of Gmail's MCP tools carries six of them as fields: `From` is its
/// `sender`, the address alone; `To`, `Cc` and `Bcc` are its `toRecipients`, `ccRecipients` and
/// `bccRecipients`, one value for each address; `Subject` is its `subject` and `Date` its `date`.
/// Google's tools give no other header, such as `List-Id`, `Reply-To` or GitHub's `X-GitHub-*`,
/// so such a message has none of them.
pub(crate) fn headers<'a: 'n, 'n>(
    raw: &'a Value,
    name: &'n str,
) -> impl Iterator<Item = &'a str> + 'n {
    let fields = if is_rest_message(raw) {
        None
    } else {
        mcp_field(name).and_then(|field| raw.get(field))
    };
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
        .chain(
            fields
                .into_iter()
                .flat_map(|field| match field {
                    Value::Array(values) => values.as_slice(),
                    value => std::slice::from_ref(value),
                })
                .filter_map(Value::as_str),
        )
}

/// Whether `raw` is a message of Gmail's REST API, which the store's earlier windows hold, rather
/// than one of Gmail's MCP tools: it carries a `payload`.
fn is_rest_message(raw: &Value) -> bool {
    raw.get("payload").is_some()
}

/// The field of a message of Gmail's MCP tools that holds header `name`, compared without regard
/// to ASCII case ([`headers`]).
fn mcp_field(name: &str) -> Option<&'static str> {
    [
        ("From", "sender"),
        ("To", "toRecipients"),
        ("Cc", "ccRecipients"),
        ("Bcc", "bccRecipients"),
        ("Subject", "subject"),
        ("Date", "date"),
    ]
    .into_iter()
    .find(|(header, _)| header.eq_ignore_ascii_case(name))
    .map(|(_, field)| field)
}

/// The headers whose value is a list of mailboxes, which Gmail's MCP tools give as addresses.
const ADDRESS_HEADERS: [&str; 4] = ["From", "To", "Cc", "Bcc"];

/// The display name a message of Gmail's MCP tools gives `address` in its `addressDisplayNames`,
/// trimmed, when it gives one that is not empty.
fn display_name<'a>(message: &'a Value, address: &str) -> Option<&'a str> {
    message
        .get("addressDisplayNames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|named| {
            named
                .get("emailAddress")
                .and_then(Value::as_str)
                .is_some_and(|named| named.eq_ignore_ascii_case(address))
        })
        .and_then(|named| named.get("displayName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// `address`, an address of a message of Gmail's MCP tools, written as a header names its
/// mailbox: `Name <address>` when the message's `addressDisplayNames` gives the address a name
/// ([`display_name`]), quoted when it holds a character RFC 5322 allows in a display name only
/// inside quotes, and the address alone otherwise.
fn mailbox(message: &Value, address: &str) -> String {
    let Some(name) = display_name(message, address) else {
        return address.to_owned();
    };
    let quoted = name.len() > 1 && name.starts_with('"') && name.ends_with('"');
    if quoted || !name.contains(|c: char| "()<>[]:;@\\,.\"".contains(c)) {
        return format!("{name} <{address}>");
    }
    format!(
        "\"{}\" <{address}>",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

/// The operations this source's hello declares, for a fetch and a resolve alike.
pub(super) const OPS: &[Op] = &[Op::Fetch, Op::Resolve];

/// The mailbox is one stream; Gmail has no per-label cursors.
const STREAM: &str = "me";
const DEFAULT_QUERY: &str = "-category:promotions -category:social";

/// Built-in source for Gmail messages.
pub struct GmailSource;

impl GmailSource {
    /// Creates a Gmail source that calls Gmail's MCP server.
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
                let api = McpGmailApi::load(Usage::for_fetch(request))?;
                fetch_with_api(request, &config, &withheld, &api, sink)
            }
            Request::Resolve(request) => {
                let config = parse_config(&request.config)?;
                let withheld = withheld(&config)?;
                emit_resolve_hello(request, sink)?;
                let api = McpGmailApi::load(Usage::for_resolve(request))?;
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
    /// List-IDs whose mail a fetch never stores ([`lists`]).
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
    /// Addresses of the content net: mail from, to or cc one is never stored.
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
/// the time to list from (`read_cursor` in `fetch.rs`).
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

/// The mail this source never stores, by its text and its addresses, and the mail a fetch never
/// stores, by its list: the configuration's `exclude_list_ids` and the content net's lists, and
/// what [`EXCLUDE_LIST_IDS_ENV`] and the net's variables add, read in the environment of the
/// process that runs the source, the fetch or the server, and never a caller's. A fetch's search
/// leaves the lists out, and a fetch withholds the candidates of a thread whose list mail is dated
/// in its span (`Withheld::list_threads` in `fetch.rs`); a resolve cannot tell a message's list
/// and answers it. Refused while `--content-net` did not turn the settings on.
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
