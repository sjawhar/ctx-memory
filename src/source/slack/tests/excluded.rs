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
    let root = scratch("slack-excluded-term")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let api = api_saying("the Falcon review is tomorrow", &sent);
    let request = fetch_request_excluding(&root, end, &json!({"exclude_terms": ["Falcon"]}))?;

    crate::source::content_net::tests::take_logged();
    let messages = fetch_net(&request, &api)?;
    let logged = crate::source::content_net::tests::take_logged();

    assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
    assert!(
        logged.contains(&format!(
            r#"{{"event":"withheld","reason":"private-term","pointer":"slack:G0GROUPDM1/{sent}"}}"#
        )),
        "{logged:?}"
    );
    for line in &logged {
        assert!(!line.contains("Falcon"), "{line}");
    }
    Ok(())
}

/// Slack writes an address in a message as `<mailto:…|…>`, which the net reads as the address
/// it names.
#[test]
fn an_excluded_address_in_slack_mailto_form_is_withheld() -> Result<()> {
    let root = scratch("slack-excluded-address")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let api = api_saying(
        "write to <mailto:partner@outside.example|partner@outside.example>",
        &sent,
    );
    let request = fetch_request_excluding(
        &root,
        end,
        &json!({"exclude_emails": ["partner@outside.example"]}),
    )?;

    crate::source::content_net::tests::take_logged();
    let messages = fetch_net(&request, &api)?;
    let logged = crate::source::content_net::tests::take_logged();

    assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
    assert!(
        logged.contains(&format!(
            r#"{{"event":"withheld","reason":"private-address","pointer":"slack:G0PRIVATE1/{sent}"}}"#
        )),
        "{logged:?}"
    );
    for line in &logged {
        assert!(!line.contains("partner"), "{line}");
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
