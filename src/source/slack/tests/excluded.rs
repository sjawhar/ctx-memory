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

fn source_net_responses(sent: &str, allowed_sent: &str, resolve: bool) -> Vec<String> {
    let listing = json!({"ok": true, "channels": [{
        "id": "G0GROUPDM1", "is_mpim": true, "is_private": true, "is_member": true
    }]})
    .to_string();
    let info = json!({"ok": true, "channel": {
        "id": "G0GROUPDM1", "name": "mpdm-example-person", "is_mpim": true, "is_private": true
    }})
    .to_string();
    let history = json!({"ok": true, "messages": [
        {"ts": sent, "user": "U0ADA00001", "text": "the Falcon review is tomorrow"},
        {"ts": allowed_sent, "user": "U0ADA00001", "text": "the public plan is ready"},
    ]})
    .to_string();
    let user = json!({"ok": true, "user": {
        "profile": {"display_name": "example-person"}
    }})
    .to_string();
    if resolve {
        vec![listing, history, info, user]
    } else {
        vec![listing, info, history, user]
    }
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
        let responses = source_net_responses(&sent, &allowed_sent, resolve);
        let (api, calls, server) = fake_http_api(responses)?;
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
        let calls = calls
            .lock()
            .map_err(|error| anyhow!("locking calls: {error}"))?;
        assert_eq!(calls.len(), 4, "{calls:?}");
        server
            .join()
            .map_err(|_| anyhow!("Slack HTTP server panicked"))??;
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
