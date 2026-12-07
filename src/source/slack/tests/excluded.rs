//! Slack messages the deployment never stores because they name a key, a term or an address
//! of the content net.

use super::fixtures::*;

/// A direct message that names an excluded key is stored nowhere, and the drop is logged by
/// its reason, key and pointer alone. Control: with no key configured, it is stored.
#[test]
fn a_direct_message_that_names_an_excluded_key_is_withheld_and_logged() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for excluded in [true, false] {
        let root = scratch("slack-excluded-key")?;
        let api = api_saying("see SYNTH-12", &sent);
        let lists = if excluded {
            json!({"exclude_keys": ["SYNTH"]})
        } else {
            json!({})
        };
        let request = fetch_request_excluding(&root, end, &lists)?;

        crate::source::content_net::tests::take_logged();
        let messages = fetch_net(&request, &api)?;
        let logged = crate::source::content_net::tests::take_logged();

        let direct = format!("slack:D0DIRECT01/{sent}");
        if excluded {
            assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
            assert!(
                logged.contains(&format!(
                    r#"{{"event":"withheld","reason":"private-content-net","key":"SYNTH","pointer":"{direct}"}}"#
                )),
                "{logged:?}"
            );
            for line in &logged {
                assert!(!line.contains("SYNTH-12"), "{line}");
            }
            assert!(warnings(&messages).is_empty(), "{:?}", warnings(&messages));
        } else {
            assert!(
                pointers(&messages).contains(&direct),
                "{:?}",
                pointers(&messages)
            );
            assert!(logged.is_empty(), "{logged:?}");
        }
    }
    Ok(())
}

/// A group direct message that names an excluded term is withheld, and the log names neither
/// the term nor the text.
#[test]
fn a_group_direct_message_that_names_an_excluded_term_is_withheld() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for excluded in [true, false] {
        let root = scratch("slack-excluded-term")?;
        let api = api_saying("the Falcon review is tomorrow", &sent);
        let lists = if excluded {
            json!({"exclude_terms": ["Falcon"]})
        } else {
            json!({})
        };
        let request = fetch_request_excluding(&root, end, &lists)?;
        crate::source::content_net::tests::take_logged();
        let messages = fetch_net(&request, &api)?;
        let logged = crate::source::content_net::tests::take_logged();
        if excluded {
            assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
            assert!(logged.contains(&format!(
                r#"{{"event":"withheld","reason":"private-term","pointer":"slack:G0GROUPDM1/{sent}"}}"#
            )), "{logged:?}");
            assert!(
                logged.iter().all(|line| !line.contains("Falcon")),
                "{logged:?}"
            );
        } else {
            assert_eq!(records(&messages).len(), 4);
            assert!(pointers(&messages).contains(&format!("slack:G0GROUPDM1/{sent}")));
            assert!(logged.is_empty(), "{logged:?}");
        }
        std::fs::remove_dir_all(root)?;
    }
    Ok(())
}

/// Slack writes an address in a message as `<mailto:…|…>`, which the net reads as the address
/// it names.
#[test]
fn an_excluded_address_in_slack_mailto_form_is_withheld() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for excluded in [true, false] {
        let root = scratch("slack-excluded-address")?;
        let api = api_saying(
            "write to <mailto:partner@outside.example|partner@outside.example>",
            &sent,
        );
        let lists = if excluded {
            json!({"exclude_emails": ["partner@outside.example"]})
        } else {
            json!({})
        };
        let request = fetch_request_excluding(&root, end, &lists)?;
        crate::source::content_net::tests::take_logged();
        let messages = fetch_net(&request, &api)?;
        let logged = crate::source::content_net::tests::take_logged();
        if excluded {
            assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
            assert!(logged.contains(&format!(
                r#"{{"event":"withheld","reason":"private-address","pointer":"slack:G0PRIVATE1/{sent}"}}"#
            )), "{logged:?}");
            assert!(
                logged.iter().all(|line| !line.contains("partner")),
                "{logged:?}"
            );
        } else {
            assert_eq!(records(&messages).len(), 4);
            assert!(pointers(&messages).contains(&format!("slack:G0PRIVATE1/{sent}")));
            assert!(logged.is_empty(), "{logged:?}");
        }
        std::fs::remove_dir_all(root)?;
    }
    Ok(())
}

/// A live resolve answers no message the net withholds, whatever pointer the caller asks for.
/// Control: with no key configured, the same pointer answers the message.
#[test]
fn a_resolve_answers_no_slack_message_the_net_withholds() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let api = api_saying("see SYNTH-12", &sent);
    let pointer = format!("slack:D0DIRECT01/{sent}");
    let base = json!({
        "workspace": "acme",
        "direct_messages": true,
        "private_channels": "member",
    });
    let mut excluding = base.clone();
    if let Some(fields) = excluding.as_object_mut() {
        fields.insert("exclude_keys".to_owned(), json!(["SYNTH"]));
    }

    crate::source::content_net::tests::take_logged();
    let withheld = resolve_net(&excluding, &pointer, &api)?;
    let logged = crate::source::content_net::tests::take_logged();
    assert!(pointers(&withheld).is_empty(), "{:?}", pointers(&withheld));
    assert!(
        logged.contains(&format!(
            r#"{{"event":"withheld","reason":"private-content-net","key":"SYNTH","pointer":"{pointer}"}}"#
        )),
        "{logged:?}"
    );

    let answered = resolve_net(&base, &pointer, &api)?;
    assert_eq!(pointers(&answered), [pointer]);
    Ok(())
}

#[test]
fn entirely_withheld_conversations_still_finish_their_window() -> Result<()> {
    let root = scratch("withheld-cursors")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let api = api_saying("see SYNTH-12", &slack_ts(end - Duration::hours(1)));
    let request = fetch_request_excluding(&root, end, &json!({"exclude_keys": ["SYNTH"]}))?;
    let messages = fetch_net(&request, &api)?;
    std::fs::remove_dir_all(root)?;
    assert!(records(&messages).is_empty(), "{messages:?}");
    for stream in ["C0PUBLIC01", "G0PRIVATE1", "D0DIRECT01", "G0GROUPDM1"] {
        assert_successful_window(&messages, stream)?;
    }
    Ok(())
}

#[test]
fn mentions_in_ids_and_urls_do_not_make_name_lookup_requests() -> Result<()> {
    let root = scratch("metadata-mentions")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let mut api = api_saying("Hello <@U0GRACE001>", &sent);
    let blocks = (0..50)
        .map(|index| {
            json!({
                "type": "image",
                "block_id": format!("<@U9{index:08}>"),
                "image_url": format!("https://example.org/<@U8{index:08}>"),
                "alt_text": "A diagram"
            })
        })
        .collect::<Vec<_>>();
    for messages in api.histories.values_mut() {
        messages
            .first_mut()
            .context("one message per conversation")?
            .as_object_mut()
            .context("a message is an object")?
            .insert("blocks".to_owned(), json!(blocks));
    }
    let request = fetch_request_excluding(&root, end, &json!({}))?;
    let fetched = fetch_net(&request, &api)?;
    let resolved = resolve_net(&request.config, &format!("slack:D0DIRECT01/{sent}"), &api)?;
    std::fs::remove_dir_all(root)?;
    assert_eq!(records(&fetched).len(), 4);
    assert_eq!(records(&resolved).len(), 1);
    let calls = api.user_calls.borrow();
    assert!(calls.iter().any(|id| id == "U0GRACE001"), "{calls:?}");
    assert!(
        calls
            .iter()
            .all(|id| !id.starts_with("U9") && !id.starts_with("U8")),
        "{calls:?}"
    );
    Ok(())
}

#[test]
fn application_metadata_does_not_discover_mentions() -> Result<()> {
    let root = scratch("application-metadata-mentions")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let mut api = api_saying("Hello <@U0GRACE001>", &sent);
    api.users.insert(
        "U0GRACE001".to_owned(),
        Some(json!({"profile": {"display_name": "Grace Hopper"}})),
    );
    let metadata = json!({
        "event_type": "reference",
        "event_payload": {
            "text": "<@U9METADATA>",
            "value": "<@U8METADATA>",
            "nested": {"type": "user", "user_id": "U7METADATA"}
        }
    });
    for messages in api.histories.values_mut() {
        messages
            .first_mut()
            .context("one message")?
            .as_object_mut()
            .context("a message object")?
            .insert("metadata".to_owned(), metadata.clone());
    }
    let request = fetch_request_excluding(&root, end, &json!({}))?;
    let fetched = fetch_net(&request, &api)?;
    let resolved = resolve_net(&request.config, &format!("slack:D0DIRECT01/{sent}"), &api)?;
    std::fs::remove_dir_all(root)?;
    assert_eq!(records(&fetched).len(), 4);
    assert_eq!(records(&resolved).len(), 1);
    for record in records(&fetched).into_iter().chain(records(&resolved)) {
        assert_eq!(record.text, "Hello @Grace Hopper");
        assert_eq!(record.raw.get("metadata"), Some(&metadata));
    }
    let calls = api.user_calls.borrow();
    assert!(calls.iter().any(|id| id == "U0GRACE001"), "{calls:?}");
    assert!(
        calls
            .iter()
            .all(|id| id == "U0ADA00001" || id == "U0GRACE001"),
        "{calls:?}"
    );
    Ok(())
}

#[test]
fn a_withheld_slack_message_leaves_no_name_warning() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for excluded in [true, false] {
        let root = scratch("withheld-mention-warning")?;
        let mut api = api_saying("see SYNTH-12 <@U0OUTSIDE>", &sent);
        api.user_errors
            .insert("U0OUTSIDE".to_owned(), "ratelimited".to_owned());
        let lists = if excluded {
            json!({"exclude_keys": ["SYNTH"]})
        } else {
            json!({})
        };
        let request = fetch_request_excluding(&root, end, &lists)?;
        let messages = fetch_net(&request, &api)?;
        std::fs::remove_dir_all(root)?;
        if excluded {
            assert!(records(&messages).is_empty(), "{messages:?}");
            assert!(
                warnings(&messages).is_empty(),
                "a withheld message left a warning: {:?}",
                warnings(&messages)
            );
        } else {
            assert_eq!(records(&messages).len(), 4, "{messages:?}");
            assert!(
                warnings(&messages)
                    .iter()
                    .any(|warning| warning.contains("U0OUTSIDE")),
                "control: {:?}",
                warnings(&messages)
            );
        }
    }
    Ok(())
}

#[test]
fn a_withheld_resolved_slack_message_leaves_no_name_warning() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    for excluded in [true, false] {
        let mut api = api_saying("see SYNTH-12 <@U0OUTSIDE>", &sent);
        api.user_errors
            .insert("U0OUTSIDE".to_owned(), "ratelimited".to_owned());
        let mut config = json!({
            "workspace": "example-org", "direct_messages": true, "private_channels": "member"
        });
        if excluded {
            config
                .as_object_mut()
                .context("configuration object")?
                .insert("exclude_keys".to_owned(), json!(["SYNTH"]));
        }
        let messages = resolve_net(&config, &format!("slack:D0DIRECT01/{sent}"), &api)?;
        if excluded {
            assert!(records(&messages).is_empty(), "{messages:?}");
            assert!(warnings(&messages).is_empty(), "{messages:?}");
        } else {
            assert_eq!(records(&messages).len(), 1, "control: {messages:?}");
            assert!(warnings(&messages)
                .iter()
                .any(|warning| warning.contains("U0OUTSIDE")));
        }
    }
    Ok(())
}

#[test]
fn mention_warnings_name_only_ids_in_delivered_records() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let hidden_ts = slack_ts(end - Duration::hours(1));
    let visible_ts = slack_ts(end - Duration::minutes(30));
    for resolve in [false, true] {
        let root = scratch("mixed-mention-warnings")?;
        let mut api = api_saying("SYNTH-12 <@U0HIDDEN>", &hidden_ts);
        for messages in api.histories.values_mut() {
            messages.push(json!({
                "ts": visible_ts, "text": "public plan <@U0VISIBLE>", "user": "U0ADA00001"
            }));
        }
        for id in ["U0HIDDEN", "U0VISIBLE"] {
            api.user_errors
                .insert(id.to_owned(), "ratelimited".to_owned());
        }
        let fetch = fetch_request_excluding(&root, end, &json!({"exclude_keys": ["SYNTH"]}))?;
        let messages = if resolve {
            let mut config = parse_config(&fetch.config)?;
            config.net = ContentNet::build(&config.exclusions.net_lists(), &|_| Ok(None))?;
            let request = ResolveRequest {
                protocol: PROTOCOL_VERSION,
                source: SourceRef {
                    id: "slack".to_owned(),
                    kind: "slack".to_owned(),
                    scheme: "slack".to_owned(),
                },
                state_dir: root.clone(),
                config: fetch.config.clone(),
                pointers: vec![
                    format!("slack:D0DIRECT01/{hidden_ts}"),
                    format!("slack:D0DIRECT01/{visible_ts}"),
                ],
            };
            let mut messages = Vec::new();
            resolve_with_api(&request, &config, &api, &mut |message| {
                messages.push(message);
                Ok(())
            })?;
            messages
        } else {
            fetch_net(&fetch, &api)?
        };
        std::fs::remove_dir_all(root)?;
        assert_eq!(records(&messages).len(), if resolve { 1 } else { 4 });
        let names = warnings(&messages);
        let [warning] = names.as_slice() else {
            bail!("expected one warning: {messages:?}");
        };
        assert!(warning.contains("U0VISIBLE"), "{warning}");
        assert!(!warning.contains("U0HIDDEN"), "{warning}");
    }
    Ok(())
}
