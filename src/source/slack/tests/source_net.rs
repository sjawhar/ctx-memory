//! Content-net configuration through the public Slack source boundary.

use super::fixtures::*;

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
        // A fetch also logs its Slack calls in the same log; a resolve does not.
        let (calls, dropped): (Vec<_>, Vec<_>) = logged
            .into_iter()
            .partition(|line| line.starts_with("ctx fetch: source slack: calls "));
        assert_eq!(calls.len(), usize::from(!resolve), "{calls:?}");
        assert_eq!(
            dropped,
            [format!(
                r#"{{"event":"withheld","reason":"private-term","pointer":"slack:G0GROUPDM1/{sent}"}}"#
            )]
        );
    }
    Ok(())
}

#[test]
fn source_run_fetch_applies_config_and_environment_exclusions() -> Result<()> {
    if !crate::test_environment::isolate()? {
        return Ok(());
    }
    source_run_applies_the_net(false)
}

#[test]
fn source_run_resolve_applies_config_and_environment_exclusions() -> Result<()> {
    if !crate::test_environment::isolate()? {
        return Ok(());
    }
    source_run_applies_the_net(true)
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
