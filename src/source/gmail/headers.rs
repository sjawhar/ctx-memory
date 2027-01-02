//! A message's headers, read from its raw MIME text: the one answer of Gmail's MCP tools that
//! gives more than `From`, `To`, `Cc`, `Bcc`, `Subject` and `Date`.

use base64::Engine as _;

/// The headers that name who takes part in a message, beside those of [`ADDRESS_PREFIXES`]: its
/// sender and recipients, where its replies and its bounces go, and the mailbox it was
/// delivered to.
const ADDRESS_HEADERS: [&str; 8] = [
    "From",
    "Sender",
    "Reply-To",
    "To",
    "Cc",
    "Bcc",
    "Delivered-To",
    "Return-Path",
];

/// What the names of the headers begin with that carry who sent a message again (`Resent-From`),
/// and whom a list or a relay took it from or for (`X-Original-From`).
const ADDRESS_PREFIXES: [&str; 2] = ["Resent-", "X-Original-"];

/// Whether header `name` names who takes part in a message, in any case.
pub(super) fn names_people(name: &str) -> bool {
    ADDRESS_HEADERS
        .iter()
        .any(|header| header.eq_ignore_ascii_case(name))
        || ADDRESS_PREFIXES.iter().any(|prefix| {
            name.get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        })
}

/// The headers of `raw`, a message's MIME text, each its name and its value with its folded
/// lines joined; `None` when `raw` does not read as a message, so that what could not be checked
/// is never taken for what names no one. Google does not say whether its MCP tool gives the text
/// as it is or base64url-encoded, as its REST API does, so both are read.
pub(super) fn read(raw: &str) -> Option<Vec<(String, String)>> {
    fields(raw).or_else(|| {
        let encoded = raw
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '=')
            .map(|c| match c {
                '+' => '-',
                '/' => '_',
                c => c,
            })
            .collect::<String>();
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .ok()?;
        fields(&String::from_utf8_lossy(&bytes))
    })
}

/// The header fields of `text` up to its first empty line (RFC 5322 §2.2): `None` when a line
/// among them is neither a field nor the rest of one, none of them is `From`, which every
/// message has, or the text ends inside one, as cut-off text does.
fn fields(text: &str) -> Option<Vec<(String, String)>> {
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut ended = false;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            ended = true;
            break;
        }
        if line.starts_with([' ', '\t']) {
            fields.last_mut()?.1.push_str(line);
            continue;
        }
        let (name, value) = line.split_once(':')?;
        // An obsolete field may leave space before its colon (§4.5.8).
        let name = name.trim_end_matches([' ', '\t']);
        if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_graphic()) {
            return None;
        }
        fields.push((name.to_owned(), value.to_owned()));
    }
    let whole = ended
        && fields
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("From"));
    whole.then_some(fields)
}

/// The identifier a `List-Id` header value carries: what its last `<…>` holds, after the
/// optional description (`example-org/busy <busy.example-org.github.com>`), or the whole value
/// when it has no angle brackets, lowercased, with every whitespace character taken out. RFC
/// 2919 §3 has a reader ignore whitespace inside the brackets, which a folded header puts there.
pub(super) fn list_id(value: &str) -> String {
    value
        .rsplit_once('<')
        .map_or(value, |(_, bracketed)| {
            bracketed.split_once('>').map_or(bracketed, |(id, _)| id)
        })
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::{list_id, names_people, read};

    /// A message's headers are read from its text and from either base64 alphabet, folded lines
    /// joined, and no line of its body is taken for one.
    #[test]
    fn a_message_reads_the_same_as_text_and_encoded() {
        let text = "Received: by mx\r\n for <in@example.org>\r\nFrom: Ada <ada@example.org>\r\nReply-To:\r\n out@partner.example\r\nSubject: \u{fb}\u{ff}\u{fe}?\r\n\r\nSender: body@partner.example\r\n";
        let headers = read(text).unwrap_or_default();
        assert_eq!(
            headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.trim()))
                .collect::<Vec<_>>(),
            [
                ("Received", "by mx for <in@example.org>"),
                ("From", "Ada <ada@example.org>"),
                ("Reply-To", "out@partner.example"),
                ("Subject", "\u{fb}\u{ff}\u{fe}?"),
            ]
        );
        for encoded in [
            base64::engine::general_purpose::URL_SAFE.encode(text),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text),
            base64::engine::general_purpose::STANDARD.encode(text),
        ] {
            assert_eq!(read(&encoded).as_ref(), Some(&headers), "{encoded}");
        }
        assert_eq!(read(&text.replace("\r\n", "\n")).as_ref(), Some(&headers));
    }

    /// What does not read as a message has no headers to check, which is not the same as headers
    /// that name no one.
    #[test]
    fn what_is_no_message_gives_no_headers() {
        for raw in [
            "",
            "From: ada@example.org\r\nReply-To: ou",
            "UkFX",
            "not a message",
            "Subject: no sender\r\n\r\ntext",
            "From: ada@example.org\r\na line that is no field\r\nReply-To: out@partner.example\r\n\r\n",
            " folded: first\r\nFrom: ada@example.org\r\n\r\n",
        ] {
            assert_eq!(read(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn the_headers_that_name_people_are_told_from_the_rest() {
        for name in [
            "from",
            "SENDER",
            "Reply-To",
            "To",
            "Cc",
            "Bcc",
            "Delivered-To",
            "Return-Path",
            "Resent-From",
            "resent-to",
            "Resent-Sender",
            "X-Original-To",
            "X-Original-Sender",
            "x-original-from",
        ] {
            assert!(names_people(name), "{name}");
        }
        for name in [
            "Subject",
            "Received",
            "Message-ID",
            "References",
            "List-Id",
            "X-Origin",
            "é",
        ] {
            assert!(!names_people(name), "{name}");
        }
    }

    #[test]
    fn a_list_id_is_what_the_brackets_hold() {
        for (value, id) in [
            (
                "example-org/busy <busy.example-org.github.com>",
                "busy.example-org.github.com",
            ),
            (
                " <Busy.\r\n\tExample-Org.github.com>",
                "busy.example-org.github.com",
            ),
            (
                " busy.example-org.github.com ",
                "busy.example-org.github.com",
            ),
        ] {
            assert_eq!(list_id(value), id, "{value:?}");
        }
    }
}
