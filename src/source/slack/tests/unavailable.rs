use super::super::super::{Session, SourceOutcome};
use super::fixtures::*;

const HEALTHY: &str = "C0HEALTHY1";
const MISSING: &str = "D0MISSING1";
const SLACKBOT_DM: &str = "D0SLACKBOT1";

fn conversation_api(end: DateTime<Utc>, user: &str) -> FakeSlackApi {
    FakeSlackApi {
        conversations: vec![
            json!({"id": HEALTHY, "is_member": true, "is_private": false}),
            json!({"id": MISSING, "is_im": true, "user": user}),
        ],
        channels: BTreeMap::from([
            (HEALTHY.to_owned(), json!({"name": "general"})),
            (MISSING.to_owned(), json!({"is_im": true, "user": user})),
        ]),
        histories: BTreeMap::from([(
            HEALTHY.to_owned(),
            vec![json!({"ts": slack_ts(end - Duration::hours(1)), "text": "public plan"})],
        )]),
        ..Default::default()
    }
}

fn discovery_request(root: &Path, end: DateTime<Utc>, configured: bool) -> FetchRequest {
    let mut request = fetch_request(root, end, Vec::new(), Vec::new());
    request.config = json!({
        "workspace": "example-org", "direct_messages": true,
        "channels": if configured { vec![MISSING] } else { Vec::new() },
    });
    request
}

fn discovered_fetch(request: FetchRequest, api: &FakeSlackApi) -> Result<SourceOutcome> {
    let config = parse_config(&request.config)?;
    let (streams, warnings) = discover_streams(api, &config, &mut |_| false)?;
    assert!(warnings.is_empty(), "{warnings:?}");
    let schemes = crate::pointer::Schemes::new(["slack".to_owned()]);
    let request = Request::Fetch(request);
    let mut session = Session::new(&request, &schemes);
    session.accept(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: "slack".to_owned(),
        ops: vec![Op::Fetch, Op::Resolve],
        verbatim: true,
        streams: streams.clone(),
        unlisted: false,
    })?;
    let Request::Fetch(fetch) = &request else {
        bail!("expected fetch");
    };
    let run = fetch_with_api(
        fetch,
        &config,
        &streams,
        &BTreeSet::new(),
        api,
        &mut |message| session.accept(message).map(|_| ()),
    );
    Ok(session.finish(run.map(|_| ())))
}

#[test]
fn slackbot_direct_messages_are_not_discovered_or_fetched() -> Result<()> {
    let root = scratch("slackbot-discovery")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let mut api = conversation_api(end, "USLACKBOT");
    api.conversations = vec![
        json!({"id": HEALTHY, "is_member": true, "is_private": false}),
        json!({"id": SLACKBOT_DM, "is_im": true, "user": "USLACKBOT"}),
    ];
    api.channel_errors
        .insert(SLACKBOT_DM.to_owned(), "channel_not_found".to_owned());
    api.history_errors
        .insert(SLACKBOT_DM.to_owned(), "channel_not_found".to_owned());
    let outcome = discovered_fetch(discovery_request(&root, end, false), &api)?;
    std::fs::remove_dir_all(root)?;
    assert!(!outcome.has_errors(), "{outcome:?}");
    assert_eq!(
        outcome
            .streams
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [HEALTHY]
    );
    assert_eq!(outcome.records.len(), 1);
    assert_eq!(
        outcome.records.first().context("healthy record")?.text,
        "public plan"
    );
    assert!(outcome.warnings.is_empty(), "{outcome:?}");
    assert!(!api
        .channel_calls
        .borrow()
        .iter()
        .any(|channel| channel == SLACKBOT_DM));
    assert!(!api
        .history_calls
        .borrow()
        .iter()
        .any(|(channel, _, _)| channel == SLACKBOT_DM));
    Ok(())
}

fn failed_conversation(method: &str, error: &str, configured: bool) -> Result<SourceOutcome> {
    let root = scratch("unavailable-conversation")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let mut api = conversation_api(end, "U0EXAMPLE9");
    let errors = if method == "info" {
        &mut api.channel_errors
    } else {
        &mut api.history_errors
    };
    errors.insert(MISSING.to_owned(), error.to_owned());
    let outcome = discovered_fetch(discovery_request(&root, end, configured), &api)?;
    std::fs::remove_dir_all(root)?;
    assert_eq!(outcome.records.len(), 1);
    assert_eq!(
        outcome.records.first().context("healthy record")?.stream,
        HEALTHY
    );
    assert_eq!(
        outcome
            .streams
            .get(HEALTHY)
            .context("healthy stream")?
            .status,
        StreamStatus::Ok
    );
    Ok(outcome)
}

fn assert_discovered_conversation_is_skipped(method: &str) -> Result<()> {
    let outcome = failed_conversation(method, "channel_not_found", false)?;
    assert!(!outcome.has_errors(), "{method}: {outcome:?}");
    let missing = outcome
        .streams
        .get(MISSING)
        .context("discovered missing stream")?;
    assert_eq!(missing.status, StreamStatus::Ok);
    assert_eq!(missing.cursor.as_deref(), Some("2026-10-25T18:00:00Z"));
    assert!(missing.error.is_none());
    let [warning] = outcome.warnings.as_slice() else {
        bail!("expected one warning: {outcome:?}");
    };
    assert_eq!(warning.stream.as_deref(), Some(MISSING));
    assert_eq!(
        warning.message,
        format!("{MISSING}: channel_not_found; skipping discovered conversation")
    );
    Ok(())
}

#[test]
fn unavailable_discovered_info_is_skipped_with_one_warning() -> Result<()> {
    assert_discovered_conversation_is_skipped("info")
}

#[test]
fn unavailable_discovered_history_is_skipped_with_one_warning() -> Result<()> {
    assert_discovered_conversation_is_skipped("history")
}

#[test]
fn unavailable_configured_conversations_remain_errors() -> Result<()> {
    for method in ["info", "history"] {
        let outcome = failed_conversation(method, "channel_not_found", true)?;
        assert!(outcome.has_errors(), "{method}: {outcome:?}");
        let missing = outcome
            .streams
            .get(MISSING)
            .context("configured missing stream")?;
        assert_eq!(missing.status, StreamStatus::Error);
        assert!(missing.cursor.is_none());
        let context = if method == "info" {
            format!("reading Slack channel {MISSING}")
        } else {
            format!("reading Slack history for {MISSING}")
        };
        assert_eq!(
            missing.error.as_deref(),
            Some(
                format!("{context}: slack conversations.{method}: \"channel_not_found\"").as_str()
            )
        );
        assert!(outcome.warnings.is_empty(), "{outcome:?}");
    }
    Ok(())
}

#[test]
fn other_discovered_conversation_errors_are_not_skipped() -> Result<()> {
    for method in ["info", "history"] {
        for cause in ["ratelimited", "channel_not_found_in_proxy_response"] {
            let outcome = failed_conversation(method, cause, false)?;
            assert!(outcome.has_errors(), "{method}: {cause}: {outcome:?}");
            assert_eq!(
                outcome
                    .streams
                    .get(MISSING)
                    .context("failed stream")?
                    .status,
                StreamStatus::Error
            );
            assert!(outcome.warnings.is_empty(), "{outcome:?}");
        }
    }
    Ok(())
}

struct SlackEnvironment(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl SlackEnvironment {
    fn isolated() -> Self {
        let saved = [
            "CTX_SECRET_SLACK",
            "CTX_CREDENTIAL_SLACK",
            "CTX_CREDENTIAL_SLACK_FILE",
            "CTX_EXCLUDE_KEYS",
            "CTX_EXCLUDE_TERMS",
            "CTX_EXCLUDE_REPOSITORIES",
            "CTX_EXCLUDE_EMAILS",
        ]
        .into_iter()
        .map(|name| {
            let previous = std::env::var_os(name);
            std::env::remove_var(name);
            (name, previous)
        })
        .collect();
        std::env::set_var(
            "CTX_CREDENTIAL_SLACK",
            r#"{"kind":"app","access":"test-only","refresh":"test-only","expires":"2099-01-01T00:00:00Z","client_id":"123.456","token_url":"https://unused.example/token","team_id":"T0EXAMPLE1","user_id":"U0EXAMPLE9"}"#,
        );
        Self(saved)
    }
}

impl Drop for SlackEnvironment {
    fn drop(&mut self) {
        for (name, previous) in &self.0 {
            if let Some(value) = previous {
                std::env::set_var(name, value);
            } else {
                std::env::remove_var(name);
            }
        }
    }
}

fn missing_conversation_http(end: DateTime<Utc>, method: &str) -> Result<RecordingApi> {
    let mut replies = vec![
        json!({"ok": true, "channels": [
            {"id": HEALTHY, "is_member": true, "is_private": false},
            {"id": "C0MISSING1", "is_member": true, "is_private": false},
        ]}),
        json!({"ok": true, "channel": {"id": HEALTHY, "name": "general"}}),
        json!({"ok": true, "messages": [{
            "ts": slack_ts(end - Duration::hours(1)), "text": "public plan"
        }]}),
    ];
    if method == "history" {
        replies.push(json!({"ok": true, "channel": {"id": "C0MISSING1", "name": "unavailable"}}));
    }
    replies.push(json!({"ok": false, "error": "channel_not_found"}));
    fake_http_api(replies.into_iter().map(|reply| reply.to_string()).collect())
}

fn persist_backfill_outcome(
    root: &Path,
    end: DateTime<Utc>,
    outcome: &SourceOutcome,
) -> Result<crate::backfill::Backfills> {
    use crate::windows::{Manifest, SourceManifest, Status, StreamManifest};
    let mut backfill = crate::backfill::Backfills::default();
    backfill.begin("slack", end, 24);
    let path = root.join("backfill.json");
    crate::backfill::write(&path, &backfill)?;
    let streams = outcome
        .streams
        .iter()
        .map(|(id, result)| {
            (
                id.clone(),
                StreamManifest {
                    status: if result.status == StreamStatus::Ok {
                        Status::Ok
                    } else {
                        Status::Error
                    },
                    error: result.error.clone(),
                    cursor_used: None,
                    cursor_next: result.cursor.clone(),
                    records: outcome
                        .records
                        .iter()
                        .filter(|record| &record.stream == id)
                        .count(),
                    label: None,
                    owner: None,
                },
            )
        })
        .collect();
    let status = if outcome.has_errors() {
        Status::Error
    } else {
        Status::Ok
    };
    let manifest = Manifest {
        version: 1,
        window: "20261025T180000Z-0001".to_owned(),
        generated_at: end,
        window_end: end,
        sources: BTreeMap::from([(
            "slack".to_owned(),
            SourceManifest {
                kind: "slack".to_owned(),
                status,
                error: outcome.error.clone(),
                streams,
            },
        )]),
        warnings: outcome
            .warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect(),
        exit_status: status,
        replay_of: None,
        replay_cohort: None,
    };
    // The fetch gave none of the source's streams a cursor: each read its backfill.
    backfill.finish(&manifest, &crate::cursor::Cursors::default());
    crate::backfill::write(&path, &backfill)?;
    crate::backfill::load(&path)
}

#[test]
fn source_run_skips_missing_discovered_conversations_and_releases_backfill() -> Result<()> {
    if !crate::test_environment::isolate()? {
        return Ok(());
    }
    let _saved = SlackEnvironment::isolated();
    let end = at("2026-10-25T18:00:00Z")?;
    for method in ["info", "history"] {
        for configured in [false, true] {
            let root = scratch("missing-conversation-source-run")?;
            let (api, calls, server) = missing_conversation_http(end, method)?;
            let mut fetch = discovery_request(&root, end, false);
            if configured {
                fetch
                    .config
                    .as_object_mut()
                    .context("configuration object")?
                    .insert("channels".to_owned(), json!(["C0MISSING1"]));
            }
            let request = Request::Fetch(fetch);
            let schemes = crate::pointer::Schemes::new(["slack".to_owned()]);
            let mut session = Session::new(&request, &schemes);
            let run = SlackSource::with_api(api)
                .run(&request, &mut |message| session.accept(message).map(|_| ()));
            let outcome = session.finish(run);
            server
                .join()
                .map_err(|_| anyhow!("HTTP fixture panicked"))??;
            let calls = calls
                .lock()
                .map_err(|error| anyhow!("request log: {error}"))?;
            assert_eq!(calls.len(), if method == "info" { 4 } else { 5 });
            assert_eq!(outcome.streams.len(), 2, "{outcome:?}");
            assert_eq!(outcome.has_errors(), configured, "{outcome:?}");
            assert_eq!(outcome.records.len(), 1);
            assert_eq!(
                outcome.records.first().context("healthy record")?.text,
                "public plan"
            );
            assert_eq!(
                outcome.warnings.len(),
                usize::from(!configured),
                "{outcome:?}"
            );
            if !configured {
                let warning = outcome.warnings.first().context("skipped stream warning")?;
                assert_eq!(warning.stream.as_deref(), Some("C0MISSING1"));
                assert_eq!(
                    warning.message,
                    "C0MISSING1: channel_not_found; skipping discovered conversation"
                );
            }
            let mut backfill = persist_backfill_outcome(&root, end, &outcome)?;
            assert_eq!(backfill.sources.contains_key("slack"), configured);
            let next = backfill.begin("slack", end + Duration::days(3), 24);
            assert_eq!(next.hours, if configured { 96 } else { 24 });
            std::fs::remove_dir_all(root)?;
        }
    }
    Ok(())
}

#[test]
fn fetch_continues_after_slack_thread_not_found() -> Result<()> {
    let stderr = fetch_with_reply_failure("thread_not_found", true)?;
    if let Some(stderr) = stderr {
        let parent = slack_ts(at("2026-10-25T17:00:00Z")?);
        let events = stderr
            .lines()
            .filter(|line| line.contains("slack-thread-gone"))
            .map(|line| {
                serde_json::from_str::<Value>(line)
                    .with_context(|| format!("parsing event: {line}"))
            })
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            events,
            [
                json!({"event": "slack-thread-gone", "source": "work-chat", "channel": HEALTHY, "ts": parent})
            ],
            "{stderr}"
        );
    }
    Ok(())
}

#[test]
fn fetch_keeps_other_slack_reply_errors() -> Result<()> {
    for error in ["channel_not_found", "not_in_channel", "invalid_auth"] {
        if let Some(stderr) = fetch_with_reply_failure(error, false)? {
            assert!(stderr.contains(error), "{stderr}");
            assert!(!stderr.contains("slack-thread-gone"), "{stderr}");
        }
    }
    Ok(())
}

fn fetch_with_reply_failure(error: &str, should_advance: bool) -> Result<Option<String>> {
    if !crate::test_environment::isolated()? {
        let thread = std::thread::current();
        let name = thread.name().context("test thread has no name")?;
        return crate::test_environment::run_child_with_stderr(
            name,
            &[("CTX_TEST_SLACK_REPLY_ERROR", error)],
            &["CTX_SERVER", "CTX_LEASE_BUCKET", "CTX_EXCLUDE"],
        )
        .map(Some);
    }
    if std::env::var("CTX_TEST_SLACK_REPLY_ERROR")?.as_str() != error {
        return Ok(None);
    }

    let _saved = SlackEnvironment::isolated();
    let root = scratch("slack-reply-failure-cli")?;
    std::fs::write(
        root.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"work-chat\"\nkind = \"slack\"\nworkspace = \"example\"\n",
    )?;
    std::env::set_var("CTX_STATE_DIR", root.join("state"));
    std::env::set_var("CTX_DATA_DIR", root.join("data"));
    let first = "2026-10-25T18:00:00Z";
    let second = "2026-10-25T19:00:00Z";
    let parent = slack_ts(at("2026-10-25T17:00:00Z")?);
    let reply = slack_ts(at("2026-10-25T17:30:00Z")?);
    let next_parent = slack_ts(at("2026-10-25T18:10:00Z")?);
    let next_reply = slack_ts(at("2026-10-25T18:20:00Z")?);
    let api = reply_failure_api(error, &parent, &reply, &next_parent, &next_reply)?;
    std::env::set_var("CTX_TEST_SLACK_API", api.url(""));

    let path = root.to_str().context("test tree path")?;
    let fetch = |end| run_cli(path, &["fetch", "--window-end", end]);
    let stream = format!("/data/sources/work-chat/streams/{HEALTHY}");
    let (code, initial) = fetch(first)?;
    assert_eq!(code, 0, "{initial}");
    assert_eq!(
        initial.pointer(&format!("{stream}/records")),
        Some(&json!(2))
    );
    let (code, after) = fetch(second)?;
    let requested_parents = api
        .requests()?
        .into_iter()
        .filter(|call| call.path == "/conversations.replies")
        .map(|call| reqwest::Url::parse(&format!("http://example.org{}", call.target)))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let asked: Vec<_> = requested_parents
        .iter()
        .filter_map(|url| url.query_pairs().find(|(key, _)| key == "ts"))
        .map(|(_, value)| value)
        .collect();
    assert!(
        asked.iter().take(2).eq([parent.as_str(), parent.as_str()]),
        "{asked:?}"
    );
    assert_eq!(code, u8::from(!should_advance), "{after}");
    let stream = after
        .pointer(&stream)
        .context("Slack stream in fetch report")?;
    assert_eq!(stream["cursor_used"], first);
    if should_advance {
        assert_eq!(stream["status"], "ok");
        assert_eq!(stream["cursor_next"], second);
        assert_eq!(stream["records"], 2);
        assert_eq!(
            after.pointer("/data/cursors/advanced"),
            Some(&json!([{"source": "work-chat", "stream": HEALTHY, "cursor": second}]))
        );
        let store = crate::store::Store::load(
            &crate::config::DataDir::new(root.join("data")),
            &crate::config::StateDir::new(root.join("state")),
            &crate::store::Keep::everything(),
        )?;
        for (timestamp, text) in [(&parent, "original parent"), (&reply, "original reply")] {
            let pointer = format!("slack:{HEALTHY}/{timestamp}");
            let (_, stored) = store
                .get_sourced(&pointer)?
                .with_context(|| format!("{pointer} is missing"))?;
            assert_eq!(stored.text, text);
        }
        assert_eq!(
            asked,
            [parent.as_str(), parent.as_str(), next_parent.as_str()]
        );
    } else {
        assert_eq!(stream["status"], "error");
        assert!(stream["cursor_next"].is_null());
        assert_eq!(asked.len(), 2);
    }
    Ok(None)
}

fn reply_failure_api(
    error: &str,
    parent: &str,
    reply: &str,
    next_parent: &str,
    next_reply: &str,
) -> Result<http::FakeHttp> {
    let original = json!({"ts": parent, "latest_reply": reply, "text": "original parent"});
    let other = json!({"ts": next_parent, "latest_reply": next_reply, "text": "another parent"});
    let api = http::FakeHttp::start()?;
    api.json(
        "/conversations.list",
        200,
        &json!({"ok": true, "channels": [{"id": HEALTHY, "is_member": true}]}).to_string(),
    )?;
    api.json(
        "/conversations.info",
        200,
        &json!({"ok": true, "channel": {"id": HEALTHY, "name": "general"}}).to_string(),
    )?;
    for message in [&original, &other] {
        api.then_json(
            "/conversations.history",
            200,
            &json!({"ok": true, "messages": [message]}).to_string(),
        )?;
    }
    for body in [
        json!({"ok": true, "messages": [original, {"ts": reply, "thread_ts": parent, "text": "original reply"}]}),
        json!({"ok": false, "error": error}),
        json!({"ok": true, "messages": [other, {"ts": next_reply, "thread_ts": next_parent, "text": "another reply"}]}),
    ] {
        api.then_json("/conversations.replies", 200, &body.to_string())?;
    }
    Ok(api)
}

fn run_cli(root: &str, arguments: &[&str]) -> Result<(u8, Value)> {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = crate::cli::run_reported(
        ["ctx", "--json", "--memory", root]
            .into_iter()
            .chain(arguments.iter().copied()),
        &mut crate::output::Sink::new(&mut out, &mut err),
        crate::cli::run,
    );
    assert_ne!(code, 2, "{}", String::from_utf8_lossy(&err));
    Ok((code, serde_json::from_slice(&out)?))
}
