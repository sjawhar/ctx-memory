//! The original author of mail distributed by a mailing list.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::content_net::decode_percents;
use super::addresses::mailboxes;

/// A list-distributed message and the one original mailbox its headers identify, if any.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Relay {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<String>,
}

/// Reads the headers Gmail kept, including those of messages stored before this rule.
///
/// A message of Gmail's MCP tools has no `List-Post`, `X-Original-From` or `Reply-To`, so the
/// mail a Google Group relays for another sender would read as the group's own, written by its
/// `From`, the group's address. Google Groups writes the sender it relays into the display name
/// of that address, `'<Name>' via <Group>`, which the message's `addressDisplayNames` gives: such
/// a message is a relay whose original sender is unknown ([`group_relay`]).
pub(crate) fn relay(raw: &Value) -> Option<Relay> {
    if raw.get("payload").is_none() && group_relay(raw) {
        return Some(Relay { original: None });
    }
    // RFC 2369 allows one List-Post field. When a message repeats it, every posting address
    // counts as the list's, so none of them can pass for the author, and its Reply-To is not
    // read: a malformed field can make a message a relay, never name a colleague as its author.
    let posts: Vec<String> = super::headers(raw, "List-Post")
        .flat_map(post_addresses)
        .collect();
    let rewritten = super::header(raw, "X-Original-From").is_some();
    let from_is_list = !posts.is_empty()
        && super::header(raw, "From")
            .and_then(super::single_mailbox)
            .is_some_and(|address| posts.contains(&address));
    if !rewritten && !from_is_list {
        return None;
    }
    let field = if rewritten {
        Some("X-Original-From")
    } else {
        one(raw, "List-Post").map(|_| "Reply-To")
    };
    let original = field
        .and_then(|field| one(raw, field))
        .and_then(super::single_mailbox)
        .filter(|address| !posts.iter().any(|post| list_address(post, address)));
    Some(Relay { original })
}

/// Whether `raw`, a message of Gmail's MCP tools, names its sender with the display name Google
/// Groups gives the group's address when it relays another sender's mail: the sender's name or
/// address in single quotes, then ` via ` and the group's name (`'Ada Lovelace' via Synth`).
fn group_relay(raw: &Value) -> bool {
    super::header(raw, "From")
        .and_then(|sender| super::display_name(raw, sender))
        .map(|name| name.trim_matches('"').trim())
        .and_then(|name| name.strip_prefix('\''))
        .and_then(|name| name.rsplit_once("' via "))
        .is_some_and(|(sender, group)| !sender.is_empty() && !group.trim().is_empty())
}

/// Whether `address` is the list's posting address `post` or one of its `+` command addresses,
/// such as a list's `+owners` and `+managers` addresses.
fn list_address(post: &str, address: &str) -> bool {
    address == post
        || post
            .rsplit_once('@')
            .zip(address.rsplit_once('@'))
            .is_some_and(|((list, domain), (local, at))| {
                at == domain
                    && local
                        .strip_prefix(list)
                        .is_some_and(|rest| rest.starts_with('+'))
            })
}

/// The value of a header the message has once: a repeated field names no one author, as a field
/// of two mailboxes does not.
fn one<'a>(raw: &'a Value, name: &str) -> Option<&'a str> {
    let mut values = super::headers(raw, name);
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

/// The mailboxes in the list's `mailto:` posting URLs (RFC 2369).
fn post_addresses(value: &str) -> Vec<String> {
    let mut addresses = Vec::new();
    let mut rest = value;
    while let Some(url) = skip_comments(rest).and_then(|text| text.strip_prefix('<')) {
        let Some((url, after)) = url.split_once('>') else {
            break;
        };
        add_post_url(url, &mut addresses);
        let Some(next) = skip_comments(after).and_then(|text| text.strip_prefix(',')) else {
            break;
        };
        rest = next;
    }
    addresses
}

/// Skips whitespace and nested RFC 5322 comments between list URLs.
fn skip_comments(mut text: &str) -> Option<&str> {
    loop {
        let trimmed = text.trim_start();
        let Some(comment) = trimmed.strip_prefix('(') else {
            return Some(trimmed);
        };
        let mut depth = 1_usize;
        let mut escaped = false;
        let mut after = None;
        for (index, c) in comment.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match c {
                '\\' => escaped = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        after = comment.get(index + 1..);
                        break;
                    }
                }
                _ => {}
            }
        }
        text = after?;
    }
}

fn add_post_url(url: &str, addresses: &mut Vec<String>) {
    let url = if url.chars().any(char::is_whitespace) {
        Cow::Owned(
            url.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>(),
        )
    } else {
        Cow::Borrowed(url)
    };
    let Some((scheme, target)) = url.split_once(':') else {
        return;
    };
    if !scheme.eq_ignore_ascii_case("mailto") {
        return;
    }
    let (recipients, query) = target.split_once('?').unwrap_or((target, ""));
    addresses.extend(mailboxes(&decode_percents(recipients)).addresses);
    for field in query.split('&') {
        let Some((name, value)) = field.split_once('=') else {
            continue;
        };
        if decode_percents(name).eq_ignore_ascii_case("to") {
            addresses.extend(mailboxes(&decode_percents(value)).addresses);
        }
    }
}
