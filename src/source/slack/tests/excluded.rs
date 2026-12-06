//! Slack messages the deployment never stores because they name a key, a term or an address
//! of the content net.

use super::fixtures::*;

/// A Slack whose direct message, group direct message and private channel each carry `text`,
/// sent at `sent`.
fn api_saying(text: &str, sent: &str) -> FakeSlackApi {
    let said = |channel: &str| {
        (
            channel.to_owned(),
            vec![json!({"ts": sent, "user": "U0ADA00001", "text": text})],
        )
    };
    FakeSlackApi {
        conversations: vec![
            json!({"id": "C0PUBLIC01", "is_private": false, "is_member": true}),
            json!({"id": "G0PRIVATE1", "is_private": true, "is_member": true}),
            json!({"id": "D0DIRECT01", "is_im": true, "user": "U0ADA00001"}),
            json!({"id": "G0GROUPDM1", "is_private": true, "is_mpim": true, "is_member": true}),
        ],
        channels: BTreeMap::from([
            (
                "C0PUBLIC01".to_owned(),
                json!({"id": "C0PUBLIC01", "name": "general"}),
            ),
            (
                "G0PRIVATE1".to_owned(),
                json!({"id": "G0PRIVATE1", "name": "plans", "is_private": true}),
            ),
            (
                "D0DIRECT01".to_owned(),
                json!({"id": "D0DIRECT01", "is_im": true, "user": "U0ADA00001"}),
            ),
            (
                "G0GROUPDM1".to_owned(),
                json!({"id": "G0GROUPDM1", "name": "mpdm-ada--grace", "is_private": true, "is_mpim": true}),
            ),
        ]),
        histories: BTreeMap::from([
            said("C0PUBLIC01"),
            said("G0PRIVATE1"),
            said("D0DIRECT01"),
            said("G0GROUPDM1"),
        ]),
        users: BTreeMap::from([(
            "U0ADA00001".to_owned(),
            Some(json!({"profile": {"display_name": "Ada Lovelace"}})),
        )]),
        ..Default::default()
    }
}

/// A fetch of every conversation the person is in, with the net's lists `excluding` names.
fn fetch_request_excluding(
    root: &Path,
    end: DateTime<Utc>,
    excluding: &Value,
) -> Result<FetchRequest> {
    let mut request = fetch_request(root, end, Vec::new(), Vec::new());
    let config = request
        .config
        .as_object_mut()
        .context("the fetch request's configuration is an object")?;
    config.insert("direct_messages".to_owned(), json!(true));
    config.insert("private_channels".to_owned(), json!("member"));
    for (name, value) in excluding
        .as_object()
        .context("the exclusion lists are an object")?
    {
        config.insert(name.clone(), value.clone());
    }
    Ok(request)
}

/// Fetches every conversation the configuration reads, with the content net its lists make and
/// nothing from the environment, as the fetch process builds it.
fn fetch_net(request: &FetchRequest, api: &FakeSlackApi) -> Result<Vec<Message>> {
    let mut config = parse_config(&request.config)?;
    config.net = ContentNet::build(&config.net_lists(), &|_| Ok(None))?;
    let (streams, _warnings) = discover_streams(api, &config, false)?;
    let mut messages = Vec::new();
    fetch_with_api(request, &config, &streams, api, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(messages)
}

fn resolve_net(config: &Value, pointer: &str, api: &FakeSlackApi) -> Result<Vec<Message>> {
    let request = ResolveRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "slack".to_owned(),
            kind: "slack".to_owned(),
            scheme: "slack".to_owned(),
        },
        config: config.clone(),
        pointers: vec![pointer.to_owned()],
        state_dir: std::env::temp_dir(),
    };
    let mut config = parse_config(&request.config)?;
    config.net = ContentNet::build(&config.net_lists(), &|_| Ok(None))?;
    let mut messages = Vec::new();
    resolve_with_api(&request, &config, api, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(messages)
}

fn pointers(messages: &[Message]) -> Vec<String> {
    let mut stored = records(messages)
        .iter()
        .map(|record| record.pointer.clone())
        .collect::<Vec<_>>();
    stored.sort();
    stored
}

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

struct SavedEnvironment([(&'static str, Option<std::ffi::OsString>); 7]);

impl Drop for SavedEnvironment {
    fn drop(&mut self) {
        for (name, previous) in &self.0 {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn source_net_api(sent: &str, allowed_sent: &str) -> Result<String> {
    let sent = sent.to_owned();
    let allowed_sent = allowed_sent.to_owned();
    let address = http::serve("Slack source fixture", move |request, _| {
        source_net_response(request, &sent, &allowed_sent)
    })?;
    Ok(format!("http://{address}"))
}

fn source_net_response(
    request: &http::Recorded,
    sent: &str,
    allowed_sent: &str,
) -> Result<http::Response> {
    let url = reqwest::Url::parse(&format!("http://example.org{}", request.target))?;
    let parameters = url.query_pairs().into_owned().collect::<BTreeMap<_, _>>();
    let parameter = |name: &str| parameters.get(name).map(String::as_str);
    let channel_matches = parameter("channel") == Some("G0GROUPDM1");
    let messages = || {
        vec![
            json!({"ts": sent, "user": "U0ADA00001", "text": "the Falcon review is tomorrow"}),
            json!({"ts": allowed_sent, "user": "U0ADA00001", "text": "the public plan is ready"}),
        ]
    };
    let bounds = parameter("oldest")
        .and_then(|value| value.parse::<f64>().ok())
        .zip(parameter("latest").and_then(|value| value.parse::<f64>().ok()));
    let body = match (request.method.as_str(), url.path()) {
        ("GET", "/conversations.list")
            if parameter("types") == Some("public_channel,private_channel,mpim,im") =>
        {
            json!({"ok": true, "channels": [{
                "id": "G0GROUPDM1", "is_mpim": true, "is_private": true, "is_member": true
            }]})
        }
        ("GET", "/conversations.info") if channel_matches => json!({"ok": true, "channel": {
            "id": "G0GROUPDM1", "name": "mpdm-example-person", "is_mpim": true, "is_private": true
        }}),
        ("GET", "/conversations.history")
            if channel_matches && bounds.is_some() && parameter("inclusive") == Some("true") =>
        {
            let found = messages()
                .into_iter()
                .filter(|message| {
                    message
                        .get("ts")
                        .and_then(Value::as_str)
                        .and_then(|timestamp| timestamp.parse::<f64>().ok())
                        .zip(bounds)
                        .is_some_and(|(timestamp, (start, end))| {
                            timestamp >= start && timestamp <= end
                        })
                })
                .collect::<Vec<_>>();
            json!({"ok": true, "messages": found})
        }
        ("GET", "/conversations.replies") if channel_matches && parameter("ts") == Some(sent) => {
            json!({"ok": true, "messages": messages()})
        }
        ("GET", "/users.info") if parameter("user") == Some("U0ADA00001") => json!({
            "ok": true, "user": {"profile": {"display_name": "example-person"}}
        }),
        _ => json!({"ok": false, "error": "unexpected_request"}),
    };
    Ok(http::Response::json(200, body.to_string()))
}

fn source_run_applies_the_net(resolve: bool) -> Result<()> {
    crate::source::enable_content_net();
    let _environment = ENVIRONMENT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _saved = SavedEnvironment(
        [
            "CTX_SECRET_SLACK",
            "CTX_CREDENTIAL_SLACK",
            "CTX_CREDENTIAL_SLACK_FILE",
            "CTX_EXCLUDE_KEYS",
            "CTX_EXCLUDE_TERMS",
            "CTX_EXCLUDE_REPOSITORIES",
            "CTX_EXCLUDE_EMAILS",
        ]
        .map(|name| {
            let previous = std::env::var_os(name);
            std::env::remove_var(name);
            (name, previous)
        }),
    );
    std::env::set_var(
        "CTX_CREDENTIAL_SLACK",
        r#"{"kind":"app","access":"xoxe.xoxp-test-only","refresh":"xoxe-test-only","expires":"2099-01-01T00:00:00Z","client_id":"123.456","token_url":"https://unused.example/token","team_id":"T0EXAMPLE1","user_id":"U0EXAMPLE9"}"#,
    );
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let allowed_sent = slack_ts(end - Duration::minutes(30));
    for environment_only in [false, true] {
        let root = scratch("slack-source-run-net")?;
        let fetch = fetch_request_excluding(
            &root,
            end,
            &if environment_only {
                json!({})
            } else {
                json!({"exclude_terms": ["Falcon"]})
            },
        )?;
        if environment_only {
            std::env::set_var("CTX_EXCLUDE_TERMS", "Falcon");
        }
        let api = source_net_api(&sent, &allowed_sent)?;
        let request = if resolve {
            Request::Resolve(ResolveRequest {
                protocol: PROTOCOL_VERSION,
                source: fetch.source,
                config: fetch.config,
                pointers: vec![format!("slack:G0GROUPDM1/{sent}")],
                state_dir: fetch.state_dir,
            })
        } else {
            Request::Fetch(fetch)
        };
        crate::source::content_net::tests::take_logged();
        let mut messages = Vec::new();
        let run = SlackSource::with_api(&api).run(&request, &mut |message| {
            messages.push(message);
            Ok(())
        });
        let logged = crate::source::content_net::tests::take_logged();
        std::env::remove_var("CTX_EXCLUDE_TERMS");
        std::fs::remove_dir_all(root)?;
        run?;
        assert_eq!(
            pointers(&messages),
            [format!("slack:G0GROUPDM1/{allowed_sent}")]
        );
        assert_eq!(
            records(&messages)
                .first()
                .context("the allowed message is delivered")?
                .text,
            "the public plan is ready"
        );
        assert!(warnings(&messages).is_empty(), "{messages:?}");
        if !resolve {
            assert_successful_window(&messages, "G0GROUPDM1")?;
        }
        assert_eq!(
            logged,
            [format!(
                r#"{{"event":"withheld","reason":"private-term","pointer":"slack:G0GROUPDM1/{sent}"}}"#
            )]
        );
    }
    Ok(())
}

#[test]
fn source_run_fetch_applies_config_and_environment_exclusions() -> Result<()> {
    source_run_applies_the_net(false)
}

#[test]
fn source_run_resolve_applies_config_and_environment_exclusions() -> Result<()> {
    source_run_applies_the_net(true)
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
    let pointer = format!("slack:D0DIRECT01/{sent}");
    let resolved = resolve_net(&request.config, &pointer, &api)?;
    let logged = crate::source::content_net::tests::take_logged();
    std::fs::remove_dir_all(root)?;
    if withheld {
        assert!(pointers(&fetched).is_empty(), "{payload}: {fetched:?}");
        assert!(pointers(&resolved).is_empty(), "{payload}: {resolved:?}");
        assert_eq!(logged.len(), 5, "{payload}: {logged:?}");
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
            assert_eq!(serde_json::from_str::<Value>(line)?, expected, "{payload}");
        }
    } else {
        assert_eq!(records(&fetched).len(), 4, "{payload}: {fetched:?}");
        assert_eq!(pointers(&resolved), [pointer], "{payload}");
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

fn assert_successful_window(messages: &[Message], stream: &str) -> Result<()> {
    let ends = messages
        .iter()
        .filter(|message| {
            matches!(
                message, Message::StreamEnd { stream: ended, .. } if ended == stream
            )
        })
        .collect::<Vec<_>>();
    let [Message::StreamEnd {
        status,
        cursor,
        error,
        ..
    }] = ends.as_slice()
    else {
        bail!("expected one stream end for {stream}: {messages:?}");
    };
    assert_eq!(*status, StreamStatus::Ok, "{messages:?}");
    assert_eq!(cursor.as_deref(), Some("2026-10-25T18:00:00Z"));
    assert!(error.is_none(), "{messages:?}");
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
fn source_http_fixture_routes_by_method_and_parameters() -> Result<()> {
    let sent = "1792947600.000000";
    let later = "1792949400.000000";
    let api = source_net_api(sent, later)?;
    let client = reqwest::blocking::Client::new();
    let mut responses = Vec::new();
    for route in [
        "users.info?user=U0ADA00001",
        "conversations.history?channel=G0GROUPDM1&oldest=0&latest=9999999999&inclusive=true",
        "conversations.info?channel=G0GROUPDM1",
        "conversations.list?types=public_channel,private_channel,mpim,im&exclude_archived=true&limit=1000",
    ] {
        responses.push(client.get(format!("{api}/{route}")).send()?.json::<Value>()?);
    }
    let [user, history, info, listing] = responses.as_slice() else {
        bail!("each request must have a response");
    };
    assert_eq!(
        user.pointer("/user/profile/display_name"),
        Some(&json!("example-person"))
    );
    assert_eq!(history.pointer("/messages/0/ts"), Some(&json!(sent)));
    assert_eq!(info.pointer("/channel/id"), Some(&json!("G0GROUPDM1")));
    assert_eq!(
        listing.pointer("/channels/0/id"),
        Some(&json!("G0GROUPDM1"))
    );
    for route in [
        "users.info?user=U0OTHER001",
        "conversations.info?channel=G0OTHER001",
        "conversations.replies?channel=G0GROUPDM1&ts=1",
        "conversations.list?types=public_channel",
    ] {
        let refused = client
            .get(format!("{api}/{route}"))
            .send()?
            .json::<Value>()?;
        assert_eq!(refused.get("ok"), Some(&json!(false)), "{route}: {refused}");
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
            config.net = ContentNet::build(&config.net_lists(), &|_| Ok(None))?;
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
