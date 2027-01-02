//! Built-in Slack source.
//!
//! A fetch reads the public channels the signed-in user is in, the private channels `channels`
//! lists or, with `private_channels = "member"`, every private channel they are in, and, with
//! `direct_messages`, their direct and group direct messages. A resolve answers only for a
//! conversation that same discovery names.
//!
//! A message whose record names a key, a term or a repository of the content net
//! ([`super::content_net`]), or whose text names an excluded address, is never stored, on a
//! fetch and on a resolve alike, and the drop is logged to standard error by its pointer.

mod auth;
mod content;
mod fetch;
mod records;
mod serve;

use anyhow::{bail, Context as _, Result};
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;

use crate::api::slack::SlackClient;

use super::content_net::{ContentNet, NetLists};
use super::{Message, Op, Request, Source};
use auth::{fetch_authenticator, load_credential};
use fetch::{emit_resolve_hello, resolve_with_api, run_fetch};

pub use records::record_from_message;
pub use serve::{slack_schemes, Mentions, Spelled, SpelledMessage};

/// The operations this source's hello declares, for a fetch and a resolve alike.
pub(super) const OPS: &[Op] = &[Op::Fetch, Op::Resolve];

const DEFAULT_THREAD_POLL_DAYS: u32 = 30;

/// Built-in source for Slack conversations.
pub struct SlackSource {
    api: Option<String>,
}

impl SlackSource {
    /// Creates a Slack source using Slack's production API endpoint.
    #[must_use]
    pub const fn new() -> Self {
        Self { api: None }
    }

    /// Creates a Slack source using an alternate API endpoint.
    #[must_use]
    pub fn with_api(api: impl Into<String>) -> Self {
        Self {
            api: Some(api.into()),
        }
    }
}

impl Default for SlackSource {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for SlackSource {
    fn run(&self, request: &Request, sink: &mut dyn FnMut(Message) -> Result<()>) -> Result<()> {
        match request {
            Request::Fetch(request) => {
                let mut config = parse_config(&request.config)?;
                config.net = ContentNet::configured(&config.exclusions.net_lists())?;
                let credential = load_credential()?;
                let auth = fetch_authenticator(credential, Utc::now());
                run_fetch(request, &config, self.api.as_deref(), &auth, sink)
            }
            Request::Resolve(request) => {
                let mut config = parse_config(&request.config)?;
                config.net = ContentNet::configured(&config.exclusions.net_lists())?;
                emit_resolve_hello(request, sink)?;
                // A live resolve never rotates the token: only the fetch job renews the Slack
                // credential (contract C6), so another holder is not raced here.
                let credential = load_credential()?;
                let token = credential.access();
                if let Some(api) = &self.api {
                    let client = SlackClient::with_api(token, api).for_live_resolve();
                    resolve_with_api(request, &config, &client, sink)
                } else {
                    let client = SlackClient::new(token).for_live_resolve();
                    resolve_with_api(request, &config, &client, sink)
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum PrivateChannels {
    #[default]
    Listed,
    Member,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SlackConfig {
    workspace: String,
    #[serde(default)]
    channels: Vec<String>,
    #[serde(default)]
    direct_messages: bool,
    #[serde(default)]
    private_channels: PrivateChannels,
    #[serde(flatten)]
    exclusions: Exclusions,
    #[serde(skip)]
    net: ContentNet,
    #[serde(default = "default_thread_poll_days")]
    thread_poll_days: u32,
}

#[derive(Deserialize)]
struct Exclusions {
    #[serde(default, rename = "exclude_keys")]
    keys: Vec<String>,
    #[serde(default, rename = "exclude_terms")]
    terms: Vec<String>,
    #[serde(default, rename = "exclude_repositories")]
    repositories: Vec<String>,
    #[serde(default, rename = "exclude_emails")]
    addresses: Vec<String>,
}

impl Exclusions {
    fn net_lists(&self) -> NetLists<'_> {
        NetLists {
            keys: &self.keys,
            terms: &self.terms,
            repositories: &self.repositories,
            addresses: &self.addresses,
        }
    }
}

const fn default_thread_poll_days() -> u32 {
    DEFAULT_THREAD_POLL_DAYS
}

fn parse_config(value: &Value) -> Result<SlackConfig> {
    let config = SlackConfig::deserialize(value).context("parsing Slack source configuration")?;
    if config.workspace.is_empty() {
        bail!("Slack source workspace must not be empty");
    }
    Ok(config)
}

pub(super) fn validate_config(value: &Value) -> Result<()> {
    ContentNet::validate_settings(&parse_config(value)?.exclusions.net_lists())
}

/// Checks that `stream` is a Slack conversation id a source with this configuration can read
/// (`is_conversation_id` in `fetch.rs`): which conversations it reads it learns as it fetches.
/// Each channel's cursor is an RFC 3339 time, which it reads from (`read_stream`).
pub(super) fn check_rewind_stream(config: &Value, stream: &str) -> Result<()> {
    let config = parse_config(config)?;
    if fetch::is_conversation_id(stream, config.direct_messages) {
        return Ok(());
    }
    let kinds = if config.direct_messages {
        "C, G or D"
    } else {
        "C or G, or D with direct_messages = true"
    };
    bail!(
        "{stream} is not a Slack conversation id this source reads: {kinds}, then at least eight capital letters and digits"
    )
}

/// Whether a Slack source's settings read direct and group direct messages, parsed as a fetch
/// parses them, so `ctx slack login` asks for the direct-message scopes exactly when the fetch
/// would read with them.
///
/// # Errors
///
/// Returns an error when the settings are not a Slack source's, as a fetch would.
pub fn reads_direct_messages(settings: &Value) -> Result<bool> {
    Ok(parse_config(settings)?.direct_messages)
}

#[cfg(test)]
mod tests;
