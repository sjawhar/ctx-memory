//! Slack payload interpretation and content-net checks.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde_json::Value;

use crate::api::slack::html_unescape;
use crate::record::Record;
use crate::source::content_net::{decode_percents, ContentNet, Hit};

use super::records::{mentions, Mention};

const INLINE_OBJECT_REPLACEMENT: char = '\u{fffc}';

/// Why the content net withholds `record`, including its raw and rendered Slack payload.
pub(super) fn net_hit(
    net: &ContentNet,
    record: &Record,
    names: &BTreeMap<String, String>,
) -> Option<Hit> {
    if net.is_empty() {
        return None;
    }
    net.hit_in_record(record)
        .or_else(|| text_hit(net, &record.text))
        .or_else(|| visible_hit(net, &record.raw, names))
        .or_else(|| payload_hit(net, &record.raw, names))
}

fn names_prose_address(net: &ContentNet, text: &str) -> bool {
    match decode_percents(text) {
        Cow::Borrowed(text) => names_address_spans(net, text),
        Cow::Owned(decoded) => names_address_spans(net, &decoded) || names_address_spans(net, text),
    }
}

fn names_address_spans(net: &ContentNet, text: &str) -> bool {
    text.match_indices('@').any(|(at, _)| {
        let (before, after) = text.split_at(at);
        let start = before
            .char_indices()
            .rev()
            .find(|(_, c)| {
                !c.is_alphanumeric()
                    && !matches!(
                        c,
                        '.' | '_'
                            | '+'
                            | '-'
                            | '\''
                            | '‘'
                            | '’'
                            | '%'
                            | '!'
                            | '$'
                            | '&'
                            | '*'
                            | '^'
                            | '~'
                            | '/'
                            | '?'
                            | '='
                            | '#'
                    )
            })
            .map_or(0, |(index, c)| index + c.len_utf8());
        let end = after
            .strip_prefix('@')
            .unwrap_or(after)
            .find(|c: char| !c.is_alphanumeric() && !matches!(c, '.' | '-'))
            .map_or(text.len(), |index| at + 1 + index);
        text.get(start..end).is_some_and(|address| {
            let address = address.trim_end_matches('.');
            let names = |address: &str| {
                let address = address.trim_start_matches(['‘', '’']);
                net.is_excluded_address(address)
                    || net.is_excluded_address(address.trim_matches('\''))
            };
            names(address) || {
                let query = address
                    .find('?')
                    .map(|start| start..address.find('#').unwrap_or(address.len()));
                address
                    .match_indices(['/', '?', '=', '&', '#', '+'])
                    .any(|(index, separator)| {
                        (separator != "+"
                            || query.as_ref().is_some_and(|range| range.contains(&index)))
                            && address.get(index + separator.len()..).is_some_and(names)
                    })
            }
        })
    })
}

pub(super) fn text_hit(net: &ContentNet, text: &str) -> Option<Hit> {
    net.hit_in(text)
        .or_else(|| (net.has_addresses() && names_prose_address(net, text)).then_some(Hit::Address))
}

fn decoded_text_hit(
    net: &ContentNet,
    text: &str,
    mrkdwn: bool,
    names: &BTreeMap<String, String>,
) -> Option<Hit> {
    let decoded = text.contains('&').then(|| html_unescape(text));
    let raw_hit = text_hit(net, decoded.as_deref().unwrap_or(text));
    if raw_hit.is_some() || !mrkdwn || !text.contains(['*', '_', '~', '`', '<', '>']) {
        return raw_hit;
    }
    // Parse Slack's control sequences before decoding literal angle brackets into text.
    let mut visible = String::with_capacity(text.len());
    append_mrkdwn(text, names, &mut visible);
    text_hit(net, &visible)
}

fn visible_hit(net: &ContentNet, value: &Value, names: &BTreeMap<String, String>) -> Option<Hit> {
    match value {
        Value::String(text) => decoded_text_hit(net, text, false, names),
        Value::Array(items) => items.iter().find_map(|item| visible_hit(net, item, names)),
        Value::Object(fields) => match fields.get("type").and_then(Value::as_str) {
            Some("plain_text" | "text" | "link") => fields
                .values()
                .find_map(|value| visible_hit(net, value, names)),
            Some("rich_text_section" | "rich_text_quote" | "rich_text_preformatted") => {
                let mut visible = String::new();
                if let Some(elements) = fields.get("elements").and_then(Value::as_array) {
                    for element in elements {
                        append_rich_element(element, names, &mut visible);
                    }
                }
                text_hit(net, &visible).or_else(|| {
                    fields
                        .values()
                        .find_map(|value| visible_hit(net, value, names))
                })
            }
            _ => fields.iter().find_map(|(name, value)| match value {
                Value::String(text) => decoded_text_hit(
                    net,
                    text,
                    matches!(name.as_str(), "text" | "pretext" | "fallback"),
                    names,
                ),
                _ => visible_hit(net, value, names),
            }),
        },
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PayloadTextContext {
    Literal,
    Text,
    Attachment,
    AttachmentFields,
}

impl PayloadTextContext {
    fn child(self, name: &str) -> Self {
        match name {
            "text" | "pretext" | "fallback" | "title" | "alt_text" | "footer" => Self::Text,
            "attachments" => Self::Attachment,
            "fields" if self == Self::Attachment => Self::AttachmentFields,
            "value" if self == Self::AttachmentFields => Self::Text,
            _ => Self::Literal,
        }
    }
}

fn payload_hit(net: &ContentNet, value: &Value, names: &BTreeMap<String, String>) -> Option<Hit> {
    let mut strings = Vec::new();
    let mut text = Vec::new();
    payload_hit_in(
        net,
        value,
        names,
        PayloadTextContext::Literal,
        &mut strings,
        &mut text,
    )
}

fn payload_hit_in<'a>(
    net: &ContentNet,
    value: &'a Value,
    names: &BTreeMap<String, String>,
    field: PayloadTextContext,
    strings: &mut Vec<&'a str>,
    text: &mut Vec<&'a str>,
) -> Option<Hit> {
    let strings_start = strings.len();
    let text_start = text.len();
    match value {
        Value::String(string) => {
            strings.push(string);
            if field == PayloadTextContext::Text {
                text.push(string);
            }
            return None;
        }
        Value::Array(items) => {
            for item in items {
                if let Some(hit) = payload_hit_in(net, item, names, field, strings, text) {
                    return Some(hit);
                }
            }
        }
        Value::Object(fields) => {
            for (name, value) in fields {
                if let Some(hit) =
                    payload_hit_in(net, value, names, field.child(name), strings, text)
                {
                    return Some(hit);
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => return None,
    }
    for (parts, mrkdwn) in [
        (strings.split_at(strings_start).1, false),
        (text.split_at(text_start).1, true),
    ] {
        if parts.is_empty() {
            continue;
        }
        if let [part] = parts {
            if let Some(hit) = decoded_text_hit(net, part, mrkdwn, names) {
                return Some(hit);
            }
            continue;
        }
        for separator in ["\n", ""] {
            if let Some(hit) = decoded_text_hit(net, &parts.join(separator), mrkdwn, names) {
                return Some(hit);
            }
        }
    }
    None
}

fn rich_mention(value: &Value) -> Option<Mention<'_>> {
    match value.get("type").and_then(Value::as_str) {
        Some("user") => Some(Mention::User {
            id: value.get("user_id")?.as_str()?,
            label: None,
        }),
        Some("channel") => Some(Mention::Channel {
            id: value.get("channel_id")?.as_str()?,
            label: None,
        }),
        _ => None,
    }
}

fn append_rich_element(element: &Value, names: &BTreeMap<String, String>, visible: &mut String) {
    if let Some(text) = element
        .get("text")
        .or_else(|| element.get("url"))
        .and_then(Value::as_str)
    {
        append_decoded(text, visible);
        return;
    }
    let resolved = match rich_mention(element) {
        Some(Mention::User { id, .. }) => names.get(id).map(|name| ('@', name)),
        Some(Mention::Channel { id, .. }) => names.get(id).map(|name| ('#', name)),
        _ => None,
    };
    if let Some((sigil, name)) = resolved {
        visible.push(sigil);
        visible.push_str(name);
    } else {
        visible.push(INLINE_OBJECT_REPLACEMENT);
    }
}

pub(super) fn visit_mentions<'a>(value: &'a Value, visit: &mut impl FnMut(Mention<'a>)) {
    visit_mentions_in(value, PayloadTextContext::Literal, visit);
}

fn visit_mentions_in<'a>(
    value: &'a Value,
    field: PayloadTextContext,
    visit: &mut impl FnMut(Mention<'a>),
) {
    match value {
        Value::String(text) if field == PayloadTextContext::Text => mentions(text).for_each(visit),
        Value::Array(items) => {
            for item in items {
                visit_mentions_in(item, field, visit);
            }
        }
        Value::Object(fields) => {
            if let Some(mention) = rich_mention(value) {
                visit(mention);
            }
            for (name, value) in fields
                .iter()
                .filter(|(name, _)| name.as_str() != "metadata")
            {
                visit_mentions_in(value, field.child(name), visit);
            }
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn append_decoded(text: &str, visible: &mut String) {
    if text.contains('&') {
        visible.push_str(&html_unescape(text));
    } else {
        visible.push_str(text);
    }
}

fn append_mrkdwn(mut text: &str, names: &BTreeMap<String, String>, visible: &mut String) {
    while let Some(index) = text.find(['*', '_', '~', '`', '<', '>']) {
        let (before, suffix) = text.split_at(index);
        append_decoded(before, visible);
        let Some(marker) = suffix.chars().next() else {
            break;
        };
        if marker == '>' {
            if !visible.is_empty() && !visible.ends_with('\n') {
                visible.push(marker);
            }
            text = suffix.strip_prefix(marker).unwrap_or(suffix);
            continue;
        }
        let delimiter = match marker {
            '`' if suffix.starts_with("```") => "```",
            '`' => "`",
            '*' => "*",
            '_' => "_",
            '~' => "~",
            '<' => "<",
            _ => break,
        };
        let after_open = suffix.strip_prefix(delimiter).unwrap_or(suffix);
        let close = if marker == '<' { ">" } else { delimiter };
        if let Some((inside, after_close)) = after_open.split_once(close) {
            match marker {
                '`' => append_decoded(inside, visible),
                '<' => {
                    if let Some(mention) = Mention::parse(inside) {
                        mention.render(names, visible);
                    } else {
                        append_decoded(
                            inside.split_once('|').map_or(inside, |(_, label)| label),
                            visible,
                        );
                    }
                }
                _ => append_mrkdwn(inside, names, visible),
            }
            text = after_close;
        } else {
            visible.push_str(delimiter);
            text = after_open;
        }
    }
    append_decoded(text, visible);
}
