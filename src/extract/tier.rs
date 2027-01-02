//! A new quote's tier, from its message alone (the record rules' tiers): the model never
//! chooses it.
//!
//! - 3: text an agent or a bot wrote, generated meeting notes and transcripts, and a Calendar
//!   event's text, which is the calendar's rendering and no person's words;
//! - 2: a colleague's own message, by a fact `extract.toml`'s `[tiers]` holds: an address at
//!   one of its domains, a GitHub user id (or, where a record keeps none, a login), or a Slack
//!   user id; never a display name;
//! - 1: anyone else's own message, a colleague's own Drive document among them: the Drive
//!   source keeps no author id, so there is nothing to compare.

use crate::eligibility::AuthorKind;
use crate::extract_toml::Config;
use crate::thread::notes_title;

/// What a quote's tier is read from: the facts the unit gives of its message.
#[derive(Clone, Copy, Debug)]
pub struct Facts<'a> {
    /// The kind of the source that delivered it (`slack`, `github`, `gmail`, `drive`,
    /// `calendar`).
    pub kind: Option<&'a str>,
    pub stream: &'a str,
    pub author: Option<&'a str>,
    pub author_id: Option<&'a str>,
    pub gmail_relay: Option<&'a crate::source::gmail::Relay>,
    /// Who wrote it, as the eligibility rule tells.
    pub author_kind: AuthorKind,
    pub title: Option<&'a str>,
}

impl<'a> Facts<'a> {
    /// The facts of a message of the unit.
    #[must_use]
    pub fn of_message(message: &'a crate::unit::Message) -> Self {
        Self {
            kind: message.kind.as_deref(),
            stream: &message.stream,
            author: message.author.as_deref(),
            author_id: message.author_id.as_deref(),
            gmail_relay: message.gmail_relay.as_ref(),
            author_kind: message.author_kind,
            title: message.title.as_deref(),
        }
    }

    /// The facts of a cited excerpt of the unit.
    #[must_use]
    pub fn of_cited(cited: &'a crate::unit::Cited) -> Self {
        Self {
            kind: cited.kind.as_deref(),
            stream: &cited.stream,
            author: cited.author.as_deref(),
            author_id: cited.author_id.as_deref(),
            gmail_relay: cited.gmail_relay.as_ref(),
            author_kind: cited.author_kind,
            title: cited.title.as_deref(),
        }
    }
}

/// Whether the message is generated meeting notes or a transcript: a Drive message whose title
/// is Gemini's notes title, or any message of a stream `[meetings] transcript_streams` names.
#[must_use]
pub fn generated(facts: &Facts<'_>, config: &Config) -> bool {
    config
        .meetings
        .transcript_streams
        .iter()
        .any(|stream| stream == facts.stream)
        || (facts.kind == Some("drive")
            && facts
                .title
                .is_some_and(|title| matches!(notes_title(title), Ok(Some(_)))))
}

/// The tier of a quote of the message `facts` describes.
#[must_use]
pub fn tier(facts: &Facts<'_>, config: &Config) -> u8 {
    if matches!(facts.author_kind, AuthorKind::Agent | AuthorKind::Bot)
        || facts.kind == Some("calendar")
        || generated(facts, config)
    {
        return 3;
    }
    if colleague(facts, config) {
        2
    } else {
        1
    }
}

fn colleague(facts: &Facts<'_>, config: &Config) -> bool {
    let tiers = &config.tiers;
    match facts.kind {
        Some("github") => match facts.author_id {
            Some(id) => tiers.github_user_ids.iter().any(|known| known == id),
            None => facts
                .author
                .is_some_and(|login| tiers.github_logins.iter().any(|known| known == login)),
        },
        Some("slack") => facts
            .author_id
            .is_some_and(|id| tiers.slack_user_ids.iter().any(|known| known == id)),
        Some("gmail") => {
            let matches_domain = |address: &str| {
                address.rsplit_once('@').is_some_and(|(_, domain)| {
                    tiers
                        .email_domains
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(domain))
                })
            };
            // Invariant: a message's tier is never higher than the one its `From` alone gives.
            // Every header beyond `From` (X-Original-From, Reply-To, List-Post), and the
            // `'<Name>' via <Group>` name a group relay read through Gmail's MCP tools gives its
            // sender, is written by the sender, so a relay's original sender can only take tier 2
            // away: `From` must be a colleague's, and so must the original of a relay, which a
            // group relay of MCP mail never names.
            facts
                .author
                .and_then(crate::source::gmail::single_mailbox)
                .as_deref()
                .is_some_and(matches_domain)
                && facts
                    .gmail_relay
                    .is_none_or(|relay| relay.original.as_deref().is_some_and(matches_domain))
        }
        _ => false,
    }
}
