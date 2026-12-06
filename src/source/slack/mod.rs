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
mod fetch;
mod records;
mod serve;

use anyhow::{bail, Context as _, Result};
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;

use crate::api::slack::SlackClient;

use super::content_net::{ContentNet, NetLists};
use super::{Message, Request, Source};
use auth::{fetch_authenticator, load_credential};
use fetch::{emit_resolve_hello, resolve_with_api, run_fetch};

pub use records::record_from_message;
pub use serve::{slack_schemes, Mentions, Spelled, SpelledMessage};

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
                config.net = ContentNet::configured(&config.net_lists())?;
                let credential = load_credential()?;
                let auth = fetch_authenticator(credential, Utc::now());
                run_fetch(request, &config, self.api.as_deref(), &auth, sink)
            }
            Request::Resolve(request) => {
                let mut config = parse_config(&request.config)?;
                config.net = ContentNet::configured(&config.net_lists())?;
                emit_resolve_hello(request, sink)?;
                // A live resolve never rotates the token: only the fetch job renews the Slack
                // credential (contract C6), so another holder is not raced here.
                let credential = load_credential()?;
                let token = credential.access();
                if let Some(api) = &self.api {
                    let client = SlackClient::with_api(token, api);
                    resolve_with_api(request, &config, &client, sink)
                } else {
                    let client = SlackClient::new(token);
                    resolve_with_api(request, &config, &client, sink)
                }
            }
        }
    }
}

/// Which private channels a fetch reads: the ones `channels` lists, or every one the
/// signed-in user is in.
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
    /// Private channels to fetch. Public channels the signed-in user is in are discovered from
    /// the API; a private channel is fetched only when it is listed here or
    /// `private_channels` is `member`. A direct or group message is fetched only when
    /// `direct_messages` is set.
    #[serde(default)]
    channels: Vec<String>,
    /// Fetch the direct messages and group direct messages the signed-in user is in.
    #[serde(default)]
    direct_messages: bool,
    #[serde(default)]
    private_channels: PrivateChannels,
    /// Keys of the content net: a message whose text names one is never stored.
    #[serde(default)]
    exclude_keys: Vec<String>,
    /// Terms of the content net: a message whose text names one whole is never stored.
    #[serde(default)]
    exclude_terms: Vec<String>,
    /// Repositories of the content net, `owner/name`: a message whose text names one is never
    /// stored.
    #[serde(default)]
    exclude_repositories: Vec<String>,
    /// Addresses of the content net: a message whose text names one is never stored. A Slack
    /// message carries no address of its own, so the text is where one shows.
    #[serde(default)]
    exclude_emails: Vec<String>,
    /// The net these lists and their variables make, built by the process that runs the
    /// fetch or the resolve, after the configuration is read.
    #[serde(skip)]
    net: ContentNet,
    #[serde(default = "default_thread_poll_days")]
    thread_poll_days: u32,
}

impl SlackConfig {
    fn net_lists(&self) -> NetLists<'_> {
        NetLists {
            keys: &self.exclude_keys,
            terms: &self.exclude_terms,
            repositories: &self.exclude_repositories,
            addresses: &self.exclude_emails,
        }
    }
}

const fn default_thread_poll_days() -> u32 {
    DEFAULT_THREAD_POLL_DAYS
}

fn parse_config(value: &Value) -> Result<SlackConfig> {
    let config: SlackConfig =
        serde_json::from_value(value.clone()).context("parsing Slack source configuration")?;
    if config.workspace.is_empty() {
        bail!("Slack source workspace must not be empty");
    }
    Ok(config)
}

#[cfg(test)]
mod tests;
