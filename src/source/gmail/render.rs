//! Gmail message-to-record rendering.

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, TimeZone as _, Utc};
use serde_json::Value;

use crate::api::slack::html_unescape;
use crate::record::Record;

use super::STREAM;

/// Converts one message, as Gmail's MCP tools `get_message` and `get_thread` give it, into a
/// normalized source record.
///
/// # Errors
///
/// Returns an error when the message is missing a required identifier or timestamp.
pub fn record_from_message(message: &Value) -> Result<Record> {
    record_from_message_with_scheme(message, "gmail")
}

pub(super) fn record_from_message_with_scheme(message: &Value, scheme: &str) -> Result<Record> {
    let id = required_string(message, "id", "Gmail message")?;
    let thread_id = required_string(message, "threadId", "Gmail message")?;
    Ok(Record {
        pointer: format!("{scheme}:{id}"),
        stream: STREAM.to_owned(),
        ts: message_timestamp(message)?,
        label: Some("gmail".to_owned()),
        author: header_line(message, "From"),
        author_id: None,
        thread: Some(format!("{scheme}:thread/{thread_id}")),
        title: super::header(message, "Subject").map(str::to_owned),
        url: None,
        text: render_gmail(message),
        aliases: vec![id.to_owned(), thread_id.to_owned()],
        context: false,
        raw: message.clone(),
    })
}

pub(super) fn required_string<'a>(message: &'a Value, field: &str, label: &str) -> Result<&'a str> {
    message
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("{label} is missing {field}"))
}

/// When Gmail received the message: its `internalDate`, in milliseconds since the epoch.
pub(super) fn message_timestamp(message: &Value) -> Result<DateTime<Utc>> {
    let millis = message_millis(message)?;
    Utc.timestamp_millis_opt(millis)
        .single()
        .ok_or_else(|| anyhow!("Gmail message internalDate {millis:?} is invalid"))
}

fn message_millis(message: &Value) -> Result<i64> {
    let value = message
        .get("internalDate")
        .ok_or_else(|| anyhow!("Gmail message is missing internalDate"))?;
    match value {
        Value::String(value) => value
            .parse::<i64>()
            .with_context(|| format!("parsing Gmail internalDate {value:?}")),
        Value::Number(value) => value
            .as_i64()
            .ok_or_else(|| anyhow!("Gmail message internalDate is not an integer")),
        _ => bail!("Gmail message internalDate is not an integer"),
    }
}

/// The value the record gives header `name`: the header itself in a message the store kept from
/// Gmail's REST API, and in a message of Gmail's MCP tools its field ([`super::headers`]), the
/// addresses of an address header each written as a mailbox ([`super::mailbox`]) and joined by
/// commas, as the header lists them.
pub(super) fn header_line(message: &Value, name: &str) -> Option<String> {
    let addresses = super::ADDRESS_HEADERS
        .iter()
        .any(|header| header.eq_ignore_ascii_case(name));
    if message.get("payload").is_some() || !addresses {
        return super::header(message, name).map(str::to_owned);
    }
    let line = super::headers(message, name)
        .map(|address| super::mailbox(message, address))
        .collect::<Vec<_>>()
        .join(", ");
    (!line.is_empty()).then_some(line)
}

/// The message's text: its `plaintextBody`, or, when it has none, its `htmlBody` with its tags
/// taken out and its entities decoded.
fn body(message: &Value) -> String {
    message
        .get("plaintextBody")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map_or_else(
            || {
                message
                    .get("htmlBody")
                    .and_then(Value::as_str)
                    .map_or_else(String::new, strip_tags)
            },
            str::to_owned,
        )
}

/// Whether Gmail gave the message's text: a `plaintextBody` with more than white space.
pub(super) fn has_text(message: &Value) -> bool {
    message
        .get("plaintextBody")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

fn strip_tags(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut in_tag = false;
    for character in html.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text.push(character),
            _ => {}
        }
    }
    html_unescape(&text)
}

/// The record's text: the message's id and thread, its `From`, `To`, `Cc`, `Subject` and `Date`
/// ([`header_line`]), a blank line, and its text ([`body`]).
pub(super) fn render_gmail(message: &Value) -> String {
    let mut lines = vec![
        format!(
            "Message-Id: {}",
            message
                .get("id")
                .and_then(Value::as_str)
                .map_or("?", |id| id)
        ),
        format!(
            "Thread-Id: {}",
            message
                .get("threadId")
                .and_then(Value::as_str)
                .map_or("?", |thread_id| thread_id)
        ),
    ];
    for name in ["From", "To", "Cc", "Subject", "Date"] {
        if let Some(value) = header_line(message, name) {
            lines.push(format!("{name}: {value}"));
        }
    }
    lines.push(String::new());
    lines.push(body(message));
    lines.join("\n")
}
