//! Exclusions across Slack payload fields and formatting.

use super::fixtures::*;

#[test]
fn an_excluded_address_in_slack_attachment_text_is_withheld() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for (field, value) in [
        (
            "attachments",
            json!([{
                "fallback": "Contact details",
                "fields": [{
                    "title": "Contact", "value": "<mailto:partner@outside.example|Partner>", "short": false
                }]
            }]),
        ),
        (
            "blocks",
            json!([{
                "type": "section",
                "text": {"type": "mrkdwn", "text": "<mailto:partner@outside.example|Partner>"}
            }]),
        ),
    ] {
        for excluded in [true, false] {
            let root = scratch("slack-excluded-attachment-address")?;
            let mut api = api_saying("details attached", &sent);
            for messages in api.histories.values_mut() {
                let message = messages
                    .first_mut()
                    .context("the conversation has one message")?
                    .as_object_mut()
                    .context("the Slack message is an object")?;
                message.insert(field.to_owned(), value.clone());
            }
            let lists = if excluded {
                json!({"exclude_emails": ["partner@outside.example"]})
            } else {
                json!({})
            };
            let request = fetch_request_excluding(&root, end, &lists)?;
            crate::source::content_net::tests::take_logged();
            let fetched = fetch_net(&request, &api)?;
            let pointer = format!("slack:D0DIRECT01/{sent}");
            let resolved = resolve_net(&request.config, &pointer, &api)?;
            let logged = crate::source::content_net::tests::take_logged();
            if excluded {
                assert!(pointers(&fetched).is_empty(), "{:?}", pointers(&fetched));
                assert!(pointers(&resolved).is_empty(), "{:?}", pointers(&resolved));
                assert!(
                    logged.iter().any(|line| {
                        line.contains(r#""reason":"private-address""#) && line.contains(&pointer)
                    }),
                    "{logged:?}"
                );
                assert!(
                    logged.iter().all(|line| !line.contains("partner")),
                    "{logged:?}"
                );
            } else {
                assert_eq!(records(&fetched).len(), 4);
                assert_eq!(pointers(&resolved), [pointer]);
                assert!(logged.is_empty(), "{logged:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn escaped_addresses_in_attachments_and_blocks_are_checked_as_slack_displays_them() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for (escaped, matches) in [
        ("partner&amp;sales@outside.example", true),
        ("partner&amp;amp;sales@outside.example", false),
        ("other&amp;sales@outside.example", false),
        ("partner&amp;sales@outside.example.com", false),
    ] {
        for (field, value) in [
            (
                "attachments",
                json!([{"text": format!("Contact <mailto:{escaped}|Partner>")}]),
            ),
            (
                "blocks",
                json!([{
                    "type": "section",
                    "text": {"type": "mrkdwn", "text": format!("Contact <mailto:{escaped}|Partner>")}
                }]),
            ),
        ] {
            for excluded in [true, false] {
                let root = scratch("slack-escaped-address")?;
                let mut api = api_saying("details attached", &sent);
                for messages in api.histories.values_mut() {
                    let message = messages
                        .first_mut()
                        .context("the conversation has one message")?
                        .as_object_mut()
                        .context("the Slack message is an object")?;
                    message.insert(field.to_owned(), value.clone());
                }
                let lists = if excluded {
                    json!({"exclude_emails": ["partner&sales@outside.example"]})
                } else {
                    json!({})
                };
                let request = fetch_request_excluding(&root, end, &lists)?;
                crate::source::content_net::tests::take_logged();
                let fetched = fetch_net(&request, &api)?;
                let pointer = format!("slack:D0DIRECT01/{sent}");
                let resolved = resolve_net(&request.config, &pointer, &api)?;
                let logged = crate::source::content_net::tests::take_logged();
                std::fs::remove_dir_all(root)?;
                if excluded && matches {
                    assert!(pointers(&fetched).is_empty(), "{field}: {fetched:?}");
                    assert!(pointers(&resolved).is_empty(), "{field}: {resolved:?}");
                    assert!(
                        logged.iter().all(|line| {
                            line.contains(r#""reason":"private-address""#)
                                && !line.contains("partner")
                        }),
                        "{logged:?}"
                    );
                    assert_eq!(logged.len(), 5, "{logged:?}");
                } else {
                    assert_eq!(records(&fetched).len(), 4, "{field}: {escaped}");
                    assert_eq!(pointers(&resolved), [pointer], "{field}: {escaped}");
                    assert!(logged.is_empty(), "{logged:?}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn an_excluded_address_in_slack_code_is_withheld() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for (text, withheld) in [
        ("Contact `partner@outside.example`.", true),
        ("Contact ```partner@outside.example```.", true),
        ("Contact `otherpartner@outside.example`.", false),
        ("Contact `partner@outside.example.com`.", false),
    ] {
        let root = scratch("slack-excluded-code-address")?;
        let api = api_saying(text, &sent);
        let request = fetch_request_excluding(
            &root,
            end,
            &json!({"exclude_emails": ["partner@outside.example"]}),
        )?;
        crate::source::content_net::tests::take_logged();
        let fetched = fetch_net(&request, &api)?;
        let pointer = format!("slack:D0DIRECT01/{sent}");
        let resolved = resolve_net(&request.config, &pointer, &api)?;
        let logged = crate::source::content_net::tests::take_logged();
        if withheld {
            assert!(
                pointers(&fetched).is_empty(),
                "{text}: {:?}",
                pointers(&fetched)
            );
            assert!(
                pointers(&resolved).is_empty(),
                "{text}: {:?}",
                pointers(&resolved)
            );
            assert!(!logged.is_empty(), "{text}");
        } else {
            assert_eq!(records(&fetched).len(), 4, "{text}");
            assert_eq!(pointers(&resolved), [pointer], "{text}");
            assert!(logged.is_empty(), "{text}: {logged:?}");
        }
    }
    Ok(())
}

fn assert_payload_filter(payload: &Value, exclusions: &Value, withheld: bool) -> Result<()> {
    let root = scratch("visible-message")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let mut api = api_saying("formatted message", &sent);
    api.users.insert(
        "U0GRACE001".to_owned(),
        Some(json!({"profile": {"display_name": "Grace Hopper"}})),
    );
    for messages in api.histories.values_mut() {
        messages
            .first_mut()
            .context("one message per conversation")?
            .as_object_mut()
            .context("a message is an object")?
            .extend(
                payload
                    .as_object()
                    .context("a payload is an object")?
                    .clone(),
            );
    }
    let request = fetch_request_excluding(&root, end, exclusions)?;
    crate::source::content_net::tests::take_logged();
    let fetched = fetch_net(&request, &api)?;
    let channels = ["C0PUBLIC01", "D0DIRECT01", "G0GROUPDM1", "G0PRIVATE1"];
    let mut resolved = Vec::new();
    for channel in channels {
        resolved.extend(resolve_net(
            &request.config,
            &format!("slack:{channel}/{sent}"),
            &api,
        )?);
    }
    let logged = crate::source::content_net::tests::take_logged();
    std::fs::remove_dir_all(root)?;
    if withheld {
        assert!(pointers(&fetched).is_empty(), "{payload}: {fetched:?}");
        assert!(pointers(&resolved).is_empty(), "{payload}: {resolved:?}");
        assert_eq!(logged.len(), 8, "{payload}: {logged:?}");
        let key = exclusions
            .pointer("/exclude_keys/0")
            .and_then(Value::as_str);
        let reason = if key.is_some() {
            "private-content-net"
        } else if exclusions.get("exclude_emails").is_some() {
            "private-address"
        } else {
            "private-term"
        };
        for (line, channel) in logged.iter().zip(channels.into_iter().cycle()) {
            let mut expected = json!({
                "event": "withheld", "reason": reason,
                "pointer": format!("slack:{channel}/{sent}"),
            });
            if let Some(key) = key {
                expected
                    .as_object_mut()
                    .context("a log object")?
                    .insert("key".to_owned(), json!(key));
            }
            assert_eq!(serde_json::from_str::<Value>(line)?, expected, "{payload}");
        }
    } else {
        assert_eq!(records(&fetched).len(), 4, "{payload}: {fetched:?}");
        assert_eq!(
            pointers(&resolved),
            channels.map(|channel| format!("slack:{channel}/{sent}")),
            "{payload}"
        );
        assert!(logged.is_empty(), "{payload}: {logged:?}");
    }
    Ok(())
}

#[test]
fn prose_punctuation_does_not_hide_an_excluded_address() -> Result<()> {
    for (text, withheld) in [
        ("Contact `partner@outside.example.`", true),
        ("Contact partner@outside.example.", true),
        ("Contact (partner@outside.example.).", true),
        ("Contact partner@outside.example!", true),
        ("Contact partner@outside.example?", true),
        ("Contact `otherpartner@outside.example.`", false),
        ("Contact `partner@outside.example.com.`", false),
        ("Contact `partner+sales@outside.example.`", false),
    ] {
        for payload in [
            json!({"text": text}),
            json!({"attachments": [{"text": text}]}),
            json!({"blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": text}}]}),
        ] {
            assert_payload_filter(
                &payload,
                &json!({"exclude_emails": ["partner@outside.example"]}),
                withheld,
            )?;
        }
    }
    Ok(())
}

#[test]
fn excluded_addresses_in_links_and_possessives_are_withheld() -> Result<()> {
    for (text, withheld) in [
        (
            "<mailto:partner@outside.example|partner@outside.example>",
            true,
        ),
        ("<mailto:partner@outside.example>", true),
        (
            "<mailto:partner@outside.example?subject=Hi|email them>",
            true,
        ),
        (
            "<https://docs.example/view?authuser=partner@outside.example>",
            true,
        ),
        (
            "<https://calendar.example/u/partner@outside.example/r>",
            true,
        ),
        (
            "<https://book.example/?email=partner%40outside.example>",
            true,
        ),
        ("ask partner@outside.example's team", true),
        ("ask partner@outside.example’s team", true),
        ("nothing to see here", false),
    ] {
        assert_payload_filter(&json!({"text": text}), &json!({}), false)?;
        assert_payload_filter(
            &json!({"text": text}),
            &json!({"exclude_emails": ["partner@outside.example"]}),
            withheld,
        )?;
    }
    Ok(())
}

#[test]
fn excluded_addresses_next_to_punctuation_are_withheld() -> Result<()> {
    for (text, withheld) in [
        ("Grace Hopper—partner@outside.example", true),
        ("owner,partner@outside.example", true),
        ("\"partner@outside.example\"", true),
        ("`partner@outside.example`", true),
        ("(partner@outside.example)", true),
        ("other'partner@outside.example", false),
    ] {
        assert_payload_filter(&json!({"text": text}), &json!({}), false)?;
        assert_payload_filter(
            &json!({"text": text}),
            &json!({"exclude_emails": ["partner@outside.example"]}),
            withheld,
        )?;
    }
    Ok(())
}

#[test]
fn address_local_parts_keep_their_punctuation() -> Result<()> {
    for address in [
        "partner=sales@outside.example",
        "partner/sales@outside.example",
        "partner#sales@outside.example",
        "partner?sales@outside.example",
        "partner&sales@outside.example",
    ] {
        let payload = json!({"text": format!("Contact `{address}`")});
        assert_payload_filter(&payload, &json!({}), false)?;
        assert_payload_filter(&payload, &json!({"exclude_emails": [address]}), true)?;
    }
    Ok(())
}

fn rich_text_payload(runs: &[&str]) -> Value {
    json!({"blocks": [{"type": "rich_text", "elements": [{
        "type": "rich_text_section",
        "elements": runs.iter().map(|text| json!({
            "type": "text", "text": text, "style": {"bold": true}
        })).collect::<Vec<_>>()
    }]}]})
}

#[test]
fn formatting_and_rich_text_runs_cannot_split_an_excluded_key() -> Result<()> {
    for (payload, names_key) in [
        (json!({"text": "see *SYNTH*-12"}), true),
        (json!({"text": "see _SYNTH_-12"}), true),
        (
            json!({"blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "*SYNTH*-12"}}]}),
            true,
        ),
        (rich_text_payload(&["SYNTH", "-12"]), true),
        (json!({"text": "see `*SYNTH*-12`"}), false),
        (rich_text_payload(&["*SYNTH*-12"]), true),
        (
            json!({"blocks": [{"type": "section", "text": {"type": "plain_text", "text": "*SYNTH*-12"}}]}),
            true,
        ),
        (json!({"text": "see *SYNTHETIC*-12"}), false),
        (rich_text_payload(&["SYNTHETIC", "-12"]), false),
    ] {
        assert_payload_filter(&payload, &json!({"exclude_keys": ["SYNTH"]}), names_key)?;
        assert_payload_filter(&payload, &json!({}), false)?;
    }
    Ok(())
}

#[test]
fn formatting_and_rich_text_runs_cannot_split_an_excluded_multiword_term() -> Result<()> {
    for (payload, names_term) in [
        (json!({"text": "the *Falcon* _Launch_ review"}), true),
        (rich_text_payload(&["Falcon ", "Launch"]), true),
        (rich_text_payload(&["Falcon", " ", "Launch"]), true),
        (rich_text_payload(&["Falcon", "Launch"]), true),
        (rich_text_payload(&["Falcon ", "Launcher"]), false),
    ] {
        assert_payload_filter(
            &payload,
            &json!({"exclude_terms": ["Falcon Launch"]}),
            names_term,
        )?;
        assert_payload_filter(&payload, &json!({}), false)?;
    }
    Ok(())
}

#[test]
fn rich_text_link_targets_remain_subject_to_address_exclusions() -> Result<()> {
    let payload = json!({"blocks": [{"type": "rich_text", "elements": [{
        "type": "rich_text_section", "elements": [{
            "type": "link", "url": "mailto:partner@outside.example", "text": "Partner"
        }]
    }]}]});
    assert_payload_filter(
        &payload,
        &json!({"exclude_emails": ["partner@outside.example"]}),
        true,
    )?;
    assert_payload_filter(&payload, &json!({}), false)
}

#[test]
fn whole_payload_terms_are_checked_across_inline_objects() -> Result<()> {
    let payload = json!({"blocks": [{"type": "rich_text", "elements": [{
        "type": "rich_text_section", "elements": [
            {"type": "text", "text": "Falcon "},
            {"type": "emoji", "name": "rocket"},
            {"type": "text", "text": " Launch"}
        ]
    }]}]});
    assert_payload_filter(&payload, &json!({"exclude_terms": ["Falcon Launch"]}), true)?;
    assert_payload_filter(&payload, &json!({}), false)
}

#[test]
fn typographic_punctuation_does_not_hide_an_excluded_address() -> Result<()> {
    for (text, withheld) in [
        ("Contact “partner@outside.example”.", true),
        ("Contact ‘partner@outside.example’.", true),
        ("Contact partner@outside.example…", true),
        ("Contact “otherpartner@outside.example”.", false),
        ("Contact “partner@outside.example.com”.", false),
        ("Contact other’partner@outside.example", false),
    ] {
        for payload in [
            json!({"text": text}),
            json!({"attachments": [{"text": text}]}),
            rich_text_payload(&[text]),
        ] {
            assert_payload_filter(
                &payload,
                &json!({"exclude_emails": ["partner@outside.example"]}),
                withheld,
            )?;
        }
    }
    Ok(())
}

#[test]
fn literal_metadata_is_not_reinterpreted_as_mrkdwn() -> Result<()> {
    for payload in [
        json!({"attachments": [{"image_url": "https://example.org/SY_NT_H-12.png"}]}),
        json!({"blocks": [{"type": "image", "image_url": "https://example.org/SY_NT_H-12.png", "alt_text": "A diagram"}]}),
        json!({"blocks": [{"type": "section", "block_id": "SY_NT_H-12", "text": {"type": "plain_text", "text": "A diagram"}}]}),
    ] {
        assert_payload_filter(&payload, &json!({"exclude_keys": ["SYNTH"]}), false)?;
    }
    // A real key in a raw URL is still excluded even when its label is harmless.
    assert_payload_filter(
        &json!({"attachments": [{"image_url": "https://example.org/SYNTH-12.png"}]}),
        &json!({"exclude_keys": ["SYNTH"]}),
        true,
    )
}

#[test]
fn link_labels_and_quotes_preserve_visible_phrase_boundaries() -> Result<()> {
    for (text, withheld) in [
        ("Falcon <https://example.org|Launch>", true),
        ("> Falcon\n> Launch", true),
        ("> Falcon\n> Launcher", false),
        ("Falcon <https://example.org|Launcher>", false),
        ("Falcon <@U0ADA00001> Launch", false),
        ("Falcon <#C0PUBLIC01|general> Launch", false),
        ("Falcon :rocket: Launch", false),
        ("```Falcon\n> Launch```", false),
    ] {
        assert_payload_filter(
            &json!({"text": text}),
            &json!({"exclude_terms": ["Falcon Launch"]}),
            withheld,
        )?;
    }
    Ok(())
}

#[test]
fn rich_text_mentions_are_checked_by_the_names_slack_shows() -> Result<()> {
    for (element, term, withheld) in [
        (
            json!({"type": "user", "user_id": "U0GRACE001"}),
            "Grace Hopper",
            true,
        ),
        (
            json!({"type": "channel", "channel_id": "C0PUBLIC01"}),
            "general",
            true,
        ),
        (
            json!({"type": "user", "user_id": "U0GRACE001"}),
            "Katherine Johnson",
            false,
        ),
    ] {
        let payload = json!({"blocks": [{"type": "rich_text", "elements": [{
            "type": "rich_text_list", "style": "bullet", "indent": 1,
            "elements": [{"type": "rich_text_section", "elements": [element]}]
        }]}]});
        assert_payload_filter(&payload, &json!({"exclude_terms": [term]}), withheld)?;
        assert_payload_filter(&payload, &json!({}), false)?;
    }
    Ok(())
}

#[test]
fn escaped_link_syntax_stays_literal_when_checking_addresses() -> Result<()> {
    for (text, withheld) in [
        ("part&lt;https://example.org|ner&gt;@outside.example", false),
        ("part<https://example.org|ner>@outside.example", true),
        (
            "part&lt;https://example.org|ner&gt;@outside.example.com",
            false,
        ),
    ] {
        for payload in [
            json!({"text": text}),
            json!({"attachments": [{"text": text}]}),
            json!({"blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": text}}]}),
        ] {
            assert_payload_filter(
                &payload,
                &json!({"exclude_emails": ["partner@outside.example"]}),
                withheld,
            )?;
        }
    }
    Ok(())
}

#[test]
fn mrkdwn_mentions_in_blocks_and_attachments_use_their_visible_names() -> Result<()> {
    for (text, term, withheld) in [
        ("*Falcon* <@U0GRACE001>", "Falcon @Grace Hopper", true),
        ("*Falcon* <#C0PUBLIC01>", "Falcon #general", true),
        ("*Falcon* <@U0GRACE001>", "Falcon @Katherine Johnson", false),
    ] {
        for payload in [
            json!({"text": text}),
            json!({"attachments": [{"text": text}]}),
            json!({"blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": text}}]}),
        ] {
            assert_payload_filter(&payload, &json!({"exclude_terms": [term]}), withheld)?;
        }
    }
    Ok(())
}

fn split_payloads(first: &str, second: &str) -> [Value; 4] {
    [
        json!({"blocks": [{"type": "rich_text", "elements": [
            {"type": "rich_text_section", "elements": [{"type": "text", "text": first}]},
            {"type": "rich_text_section", "elements": [{"type": "text", "text": second}]}
        ]}]}),
        json!({"blocks": [
            {"type": "section", "text": {"type": "plain_text", "text": first}},
            {"type": "section", "text": {"type": "plain_text", "text": second}}
        ]}),
        json!({"attachments": [{"text": first}, {"text": second}]}),
        json!({"extra": [first, second]}),
    ]
}

#[test]
fn whole_payload_concatenation_catches_split_keys_terms_and_addresses() -> Result<()> {
    for (first, second, exclusions) in [
        ("SYN", "TH-12", json!({"exclude_keys": ["SYNTH"]})),
        (
            "Falcon",
            "Launch",
            json!({"exclude_terms": ["Falcon Launch"]}),
        ),
        ("Fal", "con", json!({"exclude_terms": ["Falcon"]})),
        (
            "partner@",
            "outside.example",
            json!({"exclude_emails": ["partner@outside.example"]}),
        ),
    ] {
        for payload in split_payloads(first, second) {
            assert_payload_filter(&payload, &exclusions, true)?;
            assert_payload_filter(&payload, &json!({}), false)?;
            assert_payload_filter(&payload, &json!({"exclude_terms": ["Unrelated"]}), false)?;
        }
    }
    Ok(())
}

#[test]
fn separate_attachments_cannot_split_an_excluded_key_or_term() -> Result<()> {
    for (first, second, exclusions) in [
        ("SYN", "TH-12", json!({"exclude_keys": ["SYNTH"]})),
        (
            "Falcon",
            "Launch",
            json!({"exclude_terms": ["Falcon Launch"]}),
        ),
    ] {
        let payload = json!({"attachments": [{"text": first}, {"text": second}]});
        assert_payload_filter(&payload, &exclusions, true)?;
        assert_payload_filter(&payload, &json!({}), false)?;
        assert_payload_filter(&payload, &json!({"exclude_terms": ["Unrelated"]}), false)?;
    }
    Ok(())
}

#[test]
fn plain_text_markers_do_not_opt_out_of_key_exclusions() -> Result<()> {
    for payload in [
        json!({"text": "*SYNTH*-12", "mrkdwn": false}),
        json!({"attachments": [{"text": "*SYNTH*-12"}]}),
        json!({"blocks": [{"type": "section", "text": {"type": "plain_text", "text": "*SYNTH*-12"}}]}),
    ] {
        assert_payload_filter(&payload, &json!({"exclude_keys": ["SYNTH"]}), true)?;
        assert_payload_filter(&payload, &json!({}), false)?;
    }
    Ok(())
}

#[test]
fn allowed_formatted_messages_keep_their_text_and_raw_payload() -> Result<()> {
    let root = scratch("unchanged-formatting")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for text in ["see *SYNTH*-12", "literal `*SYNTH*-12` and `inline code`"] {
        let mut api = api_saying(text, &sent);
        for messages in api.histories.values_mut() {
            messages
                .first_mut()
                .context("one message")?
                .as_object_mut()
                .context("a message object")?
                .insert(
                    "attachments".to_owned(),
                    json!([{"text": text, "color": "#123456"}]),
                );
        }
        for exclusions in [json!({}), json!({"exclude_terms": ["Unrelated"]})] {
            let request = fetch_request_excluding(&root, end, &exclusions)?;
            let fetched = fetch_net(&request, &api)?;
            let pointer = format!("slack:D0DIRECT01/{sent}");
            let resolved = resolve_net(&request.config, &pointer, &api)?;
            assert_eq!(records(&fetched).len(), 4);
            assert_eq!(records(&resolved).len(), 1);
            for record in records(&fetched).into_iter().chain(records(&resolved)) {
                let original = api
                    .histories
                    .get(&record.stream)
                    .and_then(|messages| messages.first())
                    .context("the original message")?;
                assert_eq!(record.text, text);
                assert_eq!(&record.raw, original);
            }
        }
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn formatting_only_matches_log_only_the_reason_key_and_pointer() -> Result<()> {
    let root = scratch("formatting-logs")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for (text, exclusions, reason, key) in [
        (
            "see *SYNTH*-12",
            json!({"exclude_keys": ["SYNTH"]}),
            "private-content-net",
            Some("SYNTH"),
        ),
        (
            "the *Falcon* _Launch_ review",
            json!({"exclude_terms": ["Falcon Launch"]}),
            "private-term",
            None,
        ),
    ] {
        let api = api_saying(text, &sent);
        let request = fetch_request_excluding(&root, end, &exclusions)?;
        crate::source::content_net::tests::take_logged();
        let fetched = fetch_net(&request, &api)?;
        let resolved = resolve_net(&request.config, &format!("slack:D0DIRECT01/{sent}"), &api)?;
        assert!(records(&fetched).is_empty());
        assert!(records(&resolved).is_empty());
        let logged = crate::source::content_net::tests::take_logged();
        assert_eq!(logged.len(), 5);
        for (line, channel) in logged.iter().zip([
            "C0PUBLIC01",
            "D0DIRECT01",
            "G0GROUPDM1",
            "G0PRIVATE1",
            "D0DIRECT01",
        ]) {
            let mut expected = json!({
                "event": "withheld", "reason": reason,
                "pointer": format!("slack:{channel}/{sent}"),
            });
            if let Some(key) = key {
                expected
                    .as_object_mut()
                    .context("a log object")?
                    .insert("key".to_owned(), json!(key));
            }
            assert_eq!(serde_json::from_str::<Value>(line)?, expected);
        }
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn attachment_field_values_cannot_hide_formatted_excluded_content() -> Result<()> {
    for (value, exclusions) in [
        ("*SYNTH*-12", json!({"exclude_keys": ["SYNTH"]})),
        (
            "*Falcon* _Launch_",
            json!({"exclude_terms": ["Falcon Launch"]}),
        ),
        (
            "*partner*@outside.example",
            json!({"exclude_emails": ["partner@outside.example"]}),
        ),
    ] {
        let payload = json!({"attachments": [{
            "mrkdwn_in": ["fields"],
            "fields": [{"title": "Status", "value": value, "short": false}]
        }]});
        assert_payload_filter(&payload, &exclusions, true)?;
        assert_payload_filter(&payload, &json!({}), false)?;
        assert_payload_filter(&payload, &json!({"exclude_terms": ["Unrelated"]}), false)?;
    }
    Ok(())
}

#[test]
fn literal_metadata_values_are_not_attachment_field_mrkdwn() -> Result<()> {
    assert_payload_filter(
        &json!({"metadata": {
            "event_type": "reference",
            "event_payload": {"value": "SY_NT_H-12"}
        }}),
        &json!({"exclude_keys": ["SYNTH"]}),
        false,
    )
}

/// Deciding a separator-heavy address span takes time in proportion to its length. The test
/// measures this thread's CPU time, which a loaded machine does not stretch as it stretches wall
/// time, and compares two sizes ten times apart: a linear decision takes about ten times as
/// long on the longer span, a quadratic one about a hundred times, and the bound is 25 times.
/// Each size takes the least of five decisions, so one interruption cannot decide the test.
#[test]
fn a_separator_heavy_address_span_is_decided_in_linear_time() -> Result<()> {
    let net =
        ContentNet::default().with_addresses(&["partner@outside.example".to_owned()], None)?;
    let short = format!("{}aa@x", "a/".repeat(1_998));
    let long = format!("{}aa@x", "a/".repeat(19_998));
    assert_eq!((short.len(), long.len()), (4_000, 40_000));
    let hit = super::super::content::text_hit;
    assert!(hit(&net, "PARTNER@outside.example").is_some());
    assert!(hit(&ContentNet::default(), &long).is_none());
    let least = |text: &str| -> std::time::Duration {
        (0..5)
            .map(|_| {
                let started = thread_cpu_time();
                assert!(hit(&net, text).is_none());
                thread_cpu_time().saturating_sub(started)
            })
            .min()
            .unwrap_or_default()
    };
    let (short_time, long_time) = (least(&short), least(&long));
    assert!(
        !short_time.is_zero(),
        "the 4,000-character span took no CPU time this thread could measure"
    );
    let ratio = long_time.as_secs_f64() / short_time.as_secs_f64();
    assert!(
        ratio < 25.0,
        "the 40,000-character span took {long_time:?} of CPU time, {ratio:.1} times the 4,000-character span's {short_time:?}"
    );
    Ok(())
}

/// This thread's CPU time so far.
fn thread_cpu_time() -> std::time::Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // `now` is a valid timespec for the call to fill.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut now) };
    assert_eq!(status, 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID) failed");
    std::time::Duration::new(
        u64::try_from(now.tv_sec).unwrap_or_default(),
        u32::try_from(now.tv_nsec).unwrap_or_default(),
    )
}

#[test]
fn query_space_plus_separates_addresses_but_plain_plus_stays_local() -> Result<()> {
    let plain = json!({"text": "Contact a+tag@outside.example"});
    assert_payload_filter(&plain, &json!({}), false)?;
    assert_payload_filter(
        &plain,
        &json!({"exclude_emails": ["a+tag@outside.example"]}),
        true,
    )?;
    assert_payload_filter(
        &plain,
        &json!({"exclude_emails": ["tag@outside.example"]}),
        false,
    )?;
    for text in [
        "?q=mail+partner@outside.example",
        "<https://search.example/?q=mail+partner@outside.example|search>",
        "<https://search.example/?q=mail+partner%40outside.example|search>",
    ] {
        let payload = json!({"text": text});
        assert_payload_filter(&payload, &json!({}), false)?;
        assert_payload_filter(
            &payload,
            &json!({"exclude_emails": ["partner@outside.example"]}),
            true,
        )?;
    }
    for text in [
        "Can you check? mail+partner@outside.example",
        "<https://search.example/#mail+partner@outside.example|search>",
    ] {
        assert_payload_filter(
            &json!({"text": text}),
            &json!({"exclude_emails": ["partner@outside.example"]}),
            false,
        )?;
    }
    Ok(())
}

#[test]
fn percent_encoded_boundaries_do_not_hide_addresses() -> Result<()> {
    let excluded = json!({"exclude_emails": ["partner@outside.example"]});
    for text in [
        "A message holding %41 and no address",
        "?q=mail%2520partner@outside.example",
    ] {
        assert_payload_filter(&json!({"text": text}), &json!({}), false)?;
        assert_payload_filter(&json!({"text": text}), &excluded, false)?;
    }
    let literal = json!({"text": "Contact p%41rtner@outside.example"});
    assert_payload_filter(&literal, &json!({}), false)?;
    assert_payload_filter(
        &literal,
        &json!({"exclude_emails": ["p%41rtner@outside.example"]}),
        true,
    )?;
    for text in [
        "?q=mail%20partner@outside.example",
        "?u=mailto%3Apartner@outside.example",
        "?next=%2Fu%2Fpartner@outside.example",
        "?u=mailto%3apartner@outside.example",
    ] {
        let payload = json!({"text": text});
        assert_payload_filter(&payload, &json!({}), false)?;
        assert_payload_filter(&payload, &excluded, true)?;
    }
    Ok(())
}
