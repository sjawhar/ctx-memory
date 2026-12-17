//! Slack discovery, thread-state, fetch and live-resolution tests.

use super::fixtures::*;
#[test]
fn reply_after_window_end_is_left_for_the_next_window() -> Result<()> {
    let root = scratch("reply-after-window")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let parent = slack_ts(end - Duration::days(2));
    let mut index = ThreadIndex::new();
    index.insert(
        "C0EXAMPLE01".to_owned(),
        BTreeMap::from([(parent.clone(), slack_ts(end - Duration::days(1)))]),
    );
    write_index(&root, &index)?;
    let future = slack_ts(end + Duration::minutes(1));
    let mut api = FakeSlackApi::default();
    api.replies_by_thread.insert(
        ("C0EXAMPLE01".to_owned(), parent),
        vec![json!({"ts": future, "text": "later", "user": "U0EXAMPLE9"})],
    );

    let request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert!(records(&messages).is_empty());
    Ok(())
}

#[test]
fn a_reply_to_any_tracked_thread_within_the_poll_horizon_is_fetched() -> Result<()> {
    let root = scratch("all-tracked-threads")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let mut parents = Vec::new();
    let mut tracked = BTreeMap::new();
    for offset in 0_i64..150 {
        let parent = slack_ts(end - Duration::days(2) - Duration::seconds(offset));
        tracked.insert(parent.clone(), slack_ts(end - Duration::days(1)));
        parents.push(parent);
    }
    let oldest = parents
        .last()
        .cloned()
        .context("test created tracked parents")?;
    let mut index = ThreadIndex::new();
    index.insert("C0EXAMPLE01".to_owned(), tracked);
    write_index(&root, &index)?;
    let reply = slack_ts(end - Duration::hours(1));
    let mut api = FakeSlackApi::default();
    api.replies_by_thread.insert(
        ("C0EXAMPLE01".to_owned(), oldest.clone()),
        vec![
            json!({"ts": oldest, "text": "parent", "user": "U0EXAMPLE9"}),
            json!({"ts": reply, "text": "new reply", "user": "U0EXAMPLE9"}),
        ],
    );

    let request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(api.reply_calls.borrow().len(), 150);
    assert!(api
        .reply_calls
        .borrow()
        .iter()
        .any(|(_, parent)| parent == &oldest));
    assert_eq!(records(&messages).len(), 2);
    assert!(records(&messages)
        .iter()
        .any(|record| record.pointer.ends_with(&reply)));
    Ok(())
}

#[test]
fn threads_past_the_horizon_are_counted_in_a_warning() -> Result<()> {
    let root = scratch("thread-horizon")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let parent = slack_ts(end - Duration::days(40));
    let mut index = ThreadIndex::new();
    index.insert(
        "C0EXAMPLE01".to_owned(),
        BTreeMap::from([(parent, slack_ts(end - Duration::days(40)))]),
    );
    write_index(&root, &index)?;

    let request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());
    let messages = fetch_messages(&request, &FakeSlackApi::default())?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        warnings(&messages),
        vec!["1 tracked thread(s) idle over 30 days not polled"]
    );
    Ok(())
}

/// A thread idle longer than `thread_poll_days`, at its default of 30 days, is not read, so the
/// index lets it go: a busy channel adds about 1,200 threads a day, and an index that kept every
/// one would grow without end and be read and written whole on every run. An idle thread of a
/// channel this run did not read goes too. A followed thread stays, one whose parent is older
/// than 30 days included: idle is counted from the last reply, not the parent.
#[test]
fn a_thread_idle_past_the_horizon_leaves_the_index() -> Result<()> {
    let root = scratch("thread-prune")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let idle = slack_ts(end - Duration::days(40));
    let followed = slack_ts(end - Duration::days(10));
    let long_lived = slack_ts(end - Duration::days(40) - Duration::hours(1));
    let mut index = ThreadIndex::new();
    index.insert(
        "C0EXAMPLE01".to_owned(),
        BTreeMap::from([
            (idle.clone(), slack_ts(end - Duration::days(31))),
            (followed.clone(), slack_ts(end - Duration::days(2))),
            (long_lived.clone(), slack_ts(end - Duration::days(2))),
        ]),
    );
    index.insert(
        "C0EXAMPLE02".to_owned(),
        BTreeMap::from([(idle, slack_ts(end - Duration::days(35)))]),
    );
    write_index(&root, &index)?;

    let request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());
    let messages = fetch_messages(&request, &FakeSlackApi::default())?;
    let kept = read_thread_index(&root.join("state"))?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        warnings(&messages),
        vec!["1 tracked thread(s) idle over 30 days not polled"]
    );
    assert_eq!(
        kept,
        ThreadIndex::from([(
            "C0EXAMPLE01".to_owned(),
            BTreeMap::from([
                (followed, slack_ts(end - Duration::days(2))),
                (long_lived, slack_ts(end - Duration::days(2))),
            ]),
        )])
    );
    Ok(())
}

/// Each indexed channel keeps a thread for 30 days after its last reply, counted from its own
/// cursor, as its thread horizon counts. A channel whose cursor is held behind keeps the threads
/// its next fetches still follow, whether this run reads it or not, while a thread idle that long
/// before a current channel's cursor, or before the window end for a channel with no cursor,
/// still leaves the index. One cutoff for every channel, from the window end or from the oldest
/// cursor, would drop the held threads or keep the idle ones.
#[test]
fn a_current_channel_does_not_prune_a_held_channels_thread() -> Result<()> {
    let root = scratch("held-channel-retention")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let current = "C0EXAMPLE01";
    let held = "C0EXAMPLE02";
    let omitted = "C0EXAMPLE03";
    let no_cursor = "C0EXAMPLE04";
    // The idle threads' last reply is 32 days before the window end: past 30 days from the
    // current cursor and from the window end. The held threads' last replies are past 30 days
    // from the window end too, but within 30 days of their channels' cursors, 6 and 10 days
    // back, and the held channel's fetch finds a reply its index did not know yet.
    let idle = slack_ts(end - Duration::days(40));
    let idle_reply = slack_ts(end - Duration::days(32));
    let held_thread = slack_ts(end - Duration::days(37));
    let held_known = slack_ts(end - Duration::days(35));
    let held_reply = slack_ts(end - Duration::days(34));
    let omitted_thread = slack_ts(end - Duration::days(39));
    let omitted_reply = slack_ts(end - Duration::days(38));
    let mut index = ThreadIndex::new();
    for (channel, parent, latest) in [
        (current, &idle, &idle_reply),
        (held, &held_thread, &held_known),
        (omitted, &omitted_thread, &omitted_reply),
        (no_cursor, &idle, &idle_reply),
    ] {
        update_thread_activity(&mut index, channel, parent, latest)?;
    }
    write_index(&root, &index)?;
    let mut api = FakeSlackApi::default();
    api.replies_by_thread.insert(
        (held.to_owned(), held_thread.clone()),
        thread(&held_thread, &[&held_known, &held_reply]),
    );
    let channels = vec![current.to_owned(), held.to_owned()];
    let mut request = fetch_request(&root, end, channels, Vec::new());
    for (channel, cursor) in [
        (current, end - Duration::minutes(15)),
        (held, end - Duration::days(6)),
        (omitted, end - Duration::days(10)),
    ] {
        request.cursors.insert(
            channel.to_owned(),
            cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
        );
    }
    let messages = fetch_messages(&request, &api)?;
    let kept = read_thread_index(&request.state_dir)?;
    std::fs::remove_dir_all(&root)?;

    for (channel, parent, latest) in [
        (held, &held_thread, &held_reply),
        (omitted, &omitted_thread, &omitted_reply),
    ] {
        assert_eq!(
            kept.get(channel).and_then(|threads| threads.get(parent)),
            Some(latest),
            "held channel lost its thread {channel}/{parent}"
        );
    }
    assert_eq!(
        kept,
        ThreadIndex::from([
            (
                held.to_owned(),
                BTreeMap::from([(held_thread.clone(), held_reply)]),
            ),
            (
                omitted.to_owned(),
                BTreeMap::from([(omitted_thread, omitted_reply)]),
            ),
        ]),
        "only the held channels' threads stay indexed"
    );
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![(held.to_owned(), held_thread)]
    );
    assert!(records(&messages).is_empty());
    assert_eq!(
        warnings(&messages),
        vec!["1 tracked thread(s) idle over 30 days not polled"]
    );
    for channel in [current, held] {
        assert_eq!(
            stream_cursor(&messages, channel),
            Some(end.to_rfc3339_opts(SecondsFormat::Secs, true))
        );
    }
    Ok(())
}

#[test]
fn discovers_public_channels_and_listed_private_only() -> Result<()> {
    let api = FakeSlackApi {
        conversations: vec![
            json!({"id": "C0PUBLICIN0", "is_private": false, "is_member": true}),
            json!({"id": "C0PUBLICOUT", "is_private": false, "is_member": false}),
            json!({"id": "G0PRIVLIST0", "is_private": true, "is_member": true}),
            json!({"id": "G0PRIVUNLST", "is_private": true, "is_member": true}),
            json!({"id": "G0GROUPDM01", "is_private": true, "is_mpim": true, "is_member": true}),
        ],
        ..Default::default()
    };
    let config = parse_config(&json!({
        "workspace": "acme",
        "channels": ["G0PRIVLIST0", "G0GROUPDM01", "D0DIRECT001"],
    }))?;

    let (streams, warnings) = discover_streams(&api, &config, &mut |_| false)?;

    assert_eq!(
        streams,
        vec!["C0PUBLICIN0".to_owned(), "G0PRIVLIST0".to_owned()]
    );
    assert!(!streams.iter().any(|stream| stream == "C0PUBLICOUT"));
    assert!(!streams.iter().any(|stream| stream == "G0PRIVUNLST"));
    // Slack lists a group message only for a call that asks for it, so one the configuration
    // names is not read while direct messages are off.
    assert!(warnings
        .iter()
        .any(|warning| warning.message.contains("G0GROUPDM01")
            && warning.message.contains("skipping")));
    assert!(warnings
        .iter()
        .any(|warning| warning.message.contains("D0DIRECT001")
            && warning.message.contains("direct_messages")));
    Ok(())
}

/// The conversations Slack lists for a person in one public channel, one private channel they
/// are in, one private channel they are not, one direct message and one group direct message.
fn conversations() -> Vec<Value> {
    vec![
        json!({"id": "C0PUBLIC01", "is_private": false, "is_member": true}),
        json!({"id": "G0PRIVATE1", "is_private": true, "is_member": true}),
        json!({"id": "G0PRIVOUT1", "is_private": true, "is_member": false}),
        json!({"id": "D0DIRECT01", "is_im": true, "user": "U0ADA00001"}),
        json!({"id": "G0GROUPDM1", "is_private": true, "is_mpim": true, "is_member": true}),
    ]
}

#[test]
fn discovers_direct_and_group_messages_only_when_configured() -> Result<()> {
    let api = FakeSlackApi {
        conversations: conversations(),
        ..Default::default()
    };

    let listed = parse_config(&json!({"workspace": "acme"}))?;
    let (streams, _warnings) = discover_streams(&api, &listed, &mut |_| false)?;
    assert_eq!(streams, vec!["C0PUBLIC01".to_owned()]);

    let direct = parse_config(&json!({"workspace": "acme", "direct_messages": true}))?;
    let (streams, _warnings) = discover_streams(&api, &direct, &mut |_| false)?;
    assert_eq!(
        streams,
        vec![
            "C0PUBLIC01".to_owned(),
            "D0DIRECT01".to_owned(),
            "G0GROUPDM1".to_owned()
        ]
    );

    assert_eq!(
        api.list_types.borrow().as_slice(),
        [
            "public_channel,private_channel".to_owned(),
            "public_channel,private_channel,mpim,im".to_owned()
        ]
    );
    Ok(())
}

#[test]
fn discovers_every_private_channel_the_user_is_in_with_private_channels_member() -> Result<()> {
    let api = FakeSlackApi {
        conversations: conversations(),
        ..Default::default()
    };
    let config = parse_config(&json!({"workspace": "acme", "private_channels": "member"}))?;

    let (streams, warnings) = discover_streams(&api, &config, &mut |_| false)?;

    assert_eq!(
        streams,
        vec!["C0PUBLIC01".to_owned(), "G0PRIVATE1".to_owned()]
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    Ok(())
}

#[test]
fn private_channels_takes_listed_or_member() -> Result<()> {
    assert_eq!(
        parse_config(&json!({"workspace": "acme"}))?.private_channels,
        PrivateChannels::Listed
    );
    assert_eq!(
        parse_config(&json!({"workspace": "acme", "private_channels": "member"}))?.private_channels,
        PrivateChannels::Member
    );
    let error = parse_config(&json!({"workspace": "acme", "private_channels": "everything"}))
        .err()
        .context("a private_channels that is neither must be refused")?;
    let error = format!("{error:#}");
    assert!(
        error.contains("listed") && error.contains("member"),
        "{error}"
    );
    Ok(())
}

#[test]
fn shared_exclusion_settings_still_reject_unknown_source_fields() -> Result<()> {
    assert!(parse_config(&json!({"workspace": "example-org", "exclude_key": ["SYNTH"]})).is_err());
    let config = parse_config(&json!({
        "workspace": "example-org", "exclude_keys": ["SYNTH"],
        "exclude_terms": ["Falcon"], "exclude_repositories": ["example-org/private"],
        "exclude_emails": ["partner@outside.example"]
    }))?;
    let lists = config.exclusions.net_lists();
    assert_eq!(lists.keys, ["SYNTH"]);
    assert_eq!(lists.terms, ["Falcon"]);
    assert_eq!(lists.repositories, ["example-org/private"]);
    assert_eq!(lists.addresses, ["partner@outside.example"]);
    Ok(())
}

/// A Slack with one direct message from Ada, whose conversation Slack answers for as an IM.
fn direct_message_api(sent: &str) -> FakeSlackApi {
    FakeSlackApi {
        conversations: conversations(),
        channels: BTreeMap::from([(
            "D0DIRECT01".to_owned(),
            json!({"id": "D0DIRECT01", "is_im": true, "user": "U0ADA00001"}),
        )]),
        histories: BTreeMap::from([(
            "D0DIRECT01".to_owned(),
            vec![json!({"ts": sent, "user": "U0ADA00001", "text": "the engine is ready"})],
        )]),
        users: BTreeMap::from([(
            "U0ADA00001".to_owned(),
            Some(json!({"profile": {"display_name": "Ada Lovelace"}})),
        )]),
        ..Default::default()
    }
}

/// Turns direct messages on in a fetch request's configuration.
fn with_direct_messages(request: &mut FetchRequest) -> Result<()> {
    request
        .config
        .as_object_mut()
        .context("the fetch request's configuration is an object")?
        .insert("direct_messages".to_owned(), json!(true));
    Ok(())
}

#[test]
fn a_direct_message_is_read_and_resolved_when_direct_messages_are_configured() -> Result<()> {
    let root = scratch("direct-message")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let api = direct_message_api(&sent);
    let mut request = fetch_request(&root, end, Vec::new(), Vec::new());
    with_direct_messages(&mut request)?;
    let config = parse_config(&request.config)?;

    let (streams, _warnings) = discover_streams(&api, &config, &mut |_| false)?;
    let mut messages = Vec::new();
    fetch_with_api(
        &request,
        &config,
        &streams,
        &BTreeSet::new(),
        &api,
        &mut |message| {
            messages.push(message);
            Ok(())
        },
    )?;

    let fetched = records(&messages);
    assert_eq!(
        fetched
            .iter()
            .map(|record| record.pointer.as_str())
            .collect::<Vec<_>>(),
        vec![format!("slack:D0DIRECT01/{sent}")]
    );

    let (result, resolved) = resolve_with_config(
        &api,
        json!({"workspace": "acme", "direct_messages": true}),
        &format!("slack:D0DIRECT01/{sent}"),
    )?;
    result?;
    let answered = records(&resolved);
    let [record] = answered.as_slice() else {
        anyhow::bail!("resolved {} records, want 1", answered.len());
    };
    assert_eq!(record.text, "the engine is ready");
    Ok(())
}

#[test]
fn a_direct_message_is_labelled_with_the_other_persons_name() -> Result<()> {
    let root = scratch("direct-message-label")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let api = direct_message_api(&sent);
    let mut request = fetch_request(&root, end, vec!["D0DIRECT01".to_owned()], Vec::new());
    with_direct_messages(&mut request)?;

    let messages = fetch_messages(&request, &api)?;

    let fetched = records(&messages);
    let [record] = fetched.as_slice() else {
        anyhow::bail!("fetched {} records, want 1", fetched.len());
    };
    assert_eq!(record.label.as_deref(), Some("@Ada Lovelace"));
    Ok(())
}

#[test]
fn a_sent_direct_message_keeps_its_author_and_the_other_persons_label() -> Result<()> {
    let root = scratch("sent-direct-message")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let sent = slack_ts(end - Duration::hours(1));
    let mut api = direct_message_api(&sent);
    api.histories.insert(
        "D0DIRECT01".to_owned(),
        vec![json!({"ts": sent, "user": "U0EXAMPLE9", "text": "the engine is ready"})],
    );
    api.users.insert(
        "U0EXAMPLE9".to_owned(),
        Some(json!({"profile": {"display_name": "example-person"}})),
    );
    let mut request = fetch_request(&root, end, vec!["D0DIRECT01".to_owned()], Vec::new());
    with_direct_messages(&mut request)?;
    let fetched = fetch_messages(&request, &api)?;
    let (result, resolved) = resolve_with_config(
        &api,
        json!({"workspace": "example-org", "direct_messages": true}),
        &format!("slack:D0DIRECT01/{sent}"),
    )?;
    result?;
    std::fs::remove_dir_all(root)?;
    for messages in [&fetched, &resolved] {
        let stored = records(messages);
        let [record] = stored.as_slice() else {
            bail!("expected the sent message: {messages:?}");
        };
        assert_eq!(record.label.as_deref(), Some("@Ada Lovelace"));
        assert_eq!(record.author.as_deref(), Some("example-person"));
        assert_eq!(record.author_id.as_deref(), Some("U0EXAMPLE9"));
    }
    Ok(())
}

#[test]
fn a_missing_scope_answer_names_the_scopes_and_the_login() -> Result<()> {
    let api = FakeSlackApi {
        list_error: Some("missing_scope".to_owned()),
        ..Default::default()
    };
    let config = parse_config(&json!({"workspace": "acme", "direct_messages": true}))?;

    let error = discover_streams(&api, &config, &mut |_| false)
        .err()
        .context("a refusal for lack of a scope must fail the fetch")?;

    let error = format!("{error:#}");
    for named in [
        "im:read and mpim:read",
        "groups:read",
        "ctx slack manifest",
        "ctx slack login",
        "missing_scope",
    ] {
        assert!(error.contains(named), "{named}: {error}");
    }
    assert_eq!(
        error,
        "Slack refused conversations.list for lack of a scope; direct_messages needs im:read and mpim:read, and private_channels = \"member\" needs groups:read: update the app to the manifest ctx slack manifest prints and run ctx slack login: slack conversations.list: \"missing_scope\""
    );
    Ok(())
}

#[test]
fn an_unrelated_slack_error_is_not_reported_as_a_missing_scope() -> Result<()> {
    let api = FakeSlackApi {
        list_error: Some("missing_scope_in_proxy_response".to_owned()),
        ..Default::default()
    };
    let config = parse_config(&json!({"workspace": "example-org", "direct_messages": true}))?;
    let error = discover_streams(&api, &config, &mut |_| false)
        .err()
        .context("a listing error must fail discovery")?;
    let error = format!("{error:#}");
    assert!(error.contains("missing_scope_in_proxy_response"), "{error}");
    assert!(!error.contains("ctx slack login"), "{error}");
    Ok(())
}
#[test]
fn fetched_parent_and_reply_update_the_thread_index() -> Result<()> {
    let root = scratch("thread-index")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let parent = slack_ts(end - Duration::hours(2));
    let latest_parent = slack_ts(end - Duration::hours(1));
    let latest_reply = slack_ts(end - Duration::minutes(30));
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        "C0EXAMPLE01".to_owned(),
        vec![json!({
            "ts": parent,
            "reply_count": 1,
            "latest_reply": latest_parent,
            "text": "parent",
        })],
    );
    api.replies_by_thread.insert(
        ("C0EXAMPLE01".to_owned(), parent.clone()),
        vec![json!({
            "ts": latest_reply,
            "thread_ts": parent,
            "text": "reply",
        })],
    );

    let request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());
    let _messages = fetch_messages(&request, &api)?;
    let index = read_thread_index(&root.join("state"))?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        index
            .get("C0EXAMPLE01")
            .and_then(|threads| threads.get(&parent))
            .map(String::as_str),
        Some(latest_reply.as_str())
    );
    Ok(())
}

#[test]
fn a_thread_index_write_keeps_what_another_fetch_added() -> Result<()> {
    // Every machine fetching a tree shares the index, and the fetch lock does not travel
    // with it: it locks the machine's own state directory (`crate::fetch::acquire_lock`).
    // Two fetches can therefore be in flight at once, and dropping the thread the other
    // one added would leave it unpolled and lose its replies.
    let root = scratch("thread-index-merge")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let mine = slack_ts(end - Duration::hours(3));
    let theirs = slack_ts(end - Duration::hours(2));
    let newer = slack_ts(end - Duration::minutes(10));
    let mut concurrent = ThreadIndex::new();
    update_thread_activity(&mut concurrent, "C0EXAMPLE01", &theirs, &theirs)?;
    update_thread_activity(&mut concurrent, "C0EXAMPLE01", &mine, &mine)?;
    let horizon = end - Duration::days(30);
    write_thread_index(&root, &concurrent, |_| horizon)?;

    let mut held = ThreadIndex::new();
    update_thread_activity(&mut held, "C0EXAMPLE01", &mine, &newer)?;
    write_thread_index(&root, &held, |_| horizon)?;
    let written = read_thread_index(&root)?;
    std::fs::remove_dir_all(&root)?;

    let threads = written
        .get("C0EXAMPLE01")
        .context("the channel keeps its tracked threads")?;
    assert_eq!(
        threads.get(&theirs).map(String::as_str),
        Some(theirs.as_str()),
        "the thread the concurrent fetch added survives"
    );
    assert_eq!(
        threads.get(&mine).map(String::as_str),
        Some(newer.as_str()),
        "the newer activity on a shared thread wins"
    );
    Ok(())
}

#[test]
fn resolve_uses_thread_replies_and_message_history() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let parent = slack_ts(end - Duration::hours(2));
    let reply = slack_ts(end - Duration::hours(1));
    let mut api = FakeSlackApi {
        conversations: vec![json!({"id": "C0EXAMPLE01", "is_private": false, "is_member": true})],
        ..Default::default()
    };
    api.replies_by_thread.insert(
        ("C0EXAMPLE01".to_owned(), parent.clone()),
        vec![json!({
            "ts": reply,
            "thread_ts": parent,
            "text": "reply",
        })],
    );
    api.histories.insert(
        "C0EXAMPLE01".to_owned(),
        vec![json!({"ts": parent, "text": "parent"})],
    );
    let request = ResolveRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "slack".to_owned(),
            kind: "slack".to_owned(),
            scheme: "slack".to_owned(),
        },
        config: json!({"workspace": "acme"}),
        pointers: vec![format!("slack:C0EXAMPLE01/{parent}")],
        state_dir: std::env::temp_dir(),
    };
    let config = parse_config(&request.config)?;
    let mut messages = Vec::new();
    emit_resolve_hello(&request, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    resolve_with_api(&request, &config, &api, &mut |message| {
        messages.push(message);
        Ok(())
    })?;

    assert_eq!(records(&messages).len(), 2);
    assert!(records(&messages)
        .iter()
        .any(|record| record.pointer.ends_with(&parent)));
    assert!(records(&messages)
        .iter()
        .any(|record| record.pointer.ends_with(&reply)));
    Ok(())
}

#[test]
fn configured_scheme_is_used_for_fetched_records() -> Result<()> {
    let root = scratch("configured-scheme")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let message = slack_ts(end - Duration::hours(1));
    let expected = format!("acme-slack:C0EXAMPLE01/{message}");
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        "C0EXAMPLE01".to_owned(),
        vec![json!({"ts": message, "text": "message"})],
    );
    let mut request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());
    request.source.scheme = "acme-slack".to_owned();

    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(records(&messages).len(), 1);
    assert_eq!(
        records(&messages)
            .first()
            .map(|record| record.pointer.as_str()),
        Some(expected.as_str())
    );
    Ok(())
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one credential setup drives both the fetch and the live resolve of one parent"
)]
fn fractional_parent_is_retained_for_fetch_and_live_resolution() -> Result<()> {
    if !crate::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("fractional-parent")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let parent = format!("{}.123456", (end - Duration::days(2)).timestamp());
    let reply = format!("{}.654321", (end - Duration::hours(1)).timestamp());
    let thread = format!(
        r#"{{"ok":true,"messages":[{{"ts":"{parent}","text":"parent"}},{{"ts":"{reply}","thread_ts":"{parent}","text":"reply"}}]}}"#
    );
    let mut index = ThreadIndex::new();
    index.insert(
        "C0EXAMPLE01".to_owned(),
        BTreeMap::from([(parent.clone(), slack_ts(end - Duration::days(1)))]),
    );
    write_index(&root, &index)?;
    let credential = r#"{"access":"test-token","refresh":"r","expires":"2099-01-01T00:00:00Z","client_id":"cid","token_url":"https://unused.example/token","resource":"https://mcp.slack.com"}"#;
    let previous_credential = std::env::var_os("CTX_CREDENTIAL_SLACK");
    let previous_secret = std::env::var_os("CTX_SECRET_SLACK");
    std::env::remove_var("CTX_SECRET_SLACK");
    std::env::set_var("CTX_CREDENTIAL_SLACK", credential);
    let request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());
    let (fetch_api, fetch_requests, fetch_server) = fake_http_api(vec![
        r#"{"ok":true,"channels":[{"id":"C0EXAMPLE01","is_private":false,"is_member":true}]}"#
            .to_owned(),
        r#"{"ok":true,"channel":{"name":"general"}}"#.to_owned(),
        r#"{"ok":true,"messages":[]}"#.to_owned(),
        thread.clone(),
    ])?;
    let source = SlackSource::with_api(fetch_api);
    let mut fetched = Vec::new();
    source.run(&Request::Fetch(request), &mut |message| {
        fetched.push(message);
        Ok(())
    })?;
    fetch_server
        .join()
        .map_err(|_| anyhow!("fetch fake API server panicked"))??;
    let fetch_request = fetch_requests
        .lock()
        .map_err(|error| anyhow!("locking fetch requests: {error}"))?
        .iter()
        .find(|request| request.contains("conversations.replies"))
        .cloned()
        .context("fetch called conversations.replies")?;
    assert!(fetch_request.contains(&format!("ts={parent}")));
    assert_eq!(records(&fetched).len(), 2);
    assert!(records(&fetched)
        .iter()
        .any(|record| record.pointer.ends_with(&parent) && record.context));

    let resolve_request = Request::Resolve(ResolveRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "slack".to_owned(),
            kind: "slack".to_owned(),
            scheme: "slack".to_owned(),
        },
        config: json!({"workspace": "acme"}),
        pointers: vec![format!("slack:C0EXAMPLE01/{parent}")],
        state_dir: root.join("state"),
    });
    let (resolve_api, resolve_requests, resolve_server) = fake_http_api(vec![
        r#"{"ok":true,"channels":[{"id":"C0EXAMPLE01","is_private":false,"is_member":true}]}"#
            .to_owned(),
        thread,
        r#"{"ok":true,"channel":{"name":"general"}}"#.to_owned(),
    ])?;
    let source = SlackSource::with_api(resolve_api);
    let mut resolved = Vec::new();
    let resolve_result = source.run(&resolve_request, &mut |message| {
        resolved.push(message);
        Ok(())
    });
    match previous_credential {
        Some(value) => std::env::set_var("CTX_CREDENTIAL_SLACK", value),
        None => std::env::remove_var("CTX_CREDENTIAL_SLACK"),
    }
    if let Some(value) = previous_secret {
        std::env::set_var("CTX_SECRET_SLACK", value);
    }
    resolve_result?;
    resolve_server
        .join()
        .map_err(|_| anyhow!("resolve fake API server panicked"))??;
    let resolve_request = resolve_requests
        .lock()
        .map_err(|error| anyhow!("locking resolve requests: {error}"))?
        .iter()
        .find(|request| request.contains("conversations.replies"))
        .cloned()
        .context("resolve called conversations.replies")?;
    std::fs::remove_dir_all(&root)?;

    assert!(resolve_request.contains(&format!("ts={parent}")));
    assert_eq!(records(&resolved).len(), 2);
    assert!(records(&resolved)
        .iter()
        .any(|record| record.pointer.ends_with(&parent)));
    assert!(records(&resolved)
        .iter()
        .any(|record| record.pointer.ends_with(&reply)));
    Ok(())
}

#[test]
fn a_thread_index_that_cannot_be_saved_ends_no_stream_ok() -> Result<()> {
    // A stream that ends Ok moves its cursor past this window, and the threads found in it
    // are polled again only through the index. Ending Ok before the index is saved would
    // lose every later reply to them when the save fails.
    let root = scratch("index-save-fails")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let parent = slack_ts(end - Duration::hours(2));
    let reply = slack_ts(end - Duration::hours(1));
    let channels = vec!["C0EXAMPLE01".to_owned(), "C0EXAMPLE02".to_owned()];
    let mut api = FakeSlackApi::default();
    for channel in &channels {
        api.histories.insert(
            channel.clone(),
            vec![json!({"ts": parent, "reply_count": 1, "latest_reply": reply, "text": "parent"})],
        );
        api.replies_by_thread.insert(
            (channel.clone(), parent.clone()),
            vec![
                json!({"ts": parent, "text": "parent"}),
                json!({"ts": reply, "thread_ts": parent, "text": "reply"}),
            ],
        );
    }
    api.corrupt_index = Some(root.join("state").join(THREAD_INDEX_FILE));
    let request = fetch_request(&root, end, channels.clone(), Vec::new());
    let config = parse_config(&request.config)?;
    let mut messages = Vec::new();
    let result = fetch_with_api(
        &request,
        &config,
        &channels,
        &BTreeSet::new(),
        &api,
        &mut |message| {
            messages.push(message);
            Ok(())
        },
    );
    std::fs::remove_dir_all(&root)?;

    let error = result
        .err()
        .context("a thread index that cannot be saved must fail the run")?;
    assert!(
        format!("{error:#}").contains(THREAD_INDEX_FILE),
        "{error:#}"
    );
    assert!(
        !messages.iter().any(|message| matches!(
            message,
            Message::StreamEnd {
                status: StreamStatus::Ok,
                ..
            }
        )),
        "no stream may end Ok before its threads are saved: {messages:?}"
    );
    Ok(())
}

#[test]
fn a_first_reply_to_a_message_read_without_replies_is_fetched_next_run() -> Result<()> {
    // A reply never appears in the channel's history, and a message nobody had answered
    // when it was read carries no `latest_reply` to track its thread by.
    let root = scratch("first-reply")?;
    let first_end = at("2026-10-25T11:00:00Z")?;
    let second_end = at("2026-10-25T12:00:00Z")?;
    let parent = slack_ts(at("2026-10-25T10:50:00Z")?);
    let reply = slack_ts(at("2026-10-25T11:20:00Z")?);
    let channel = "C0EXAMPLE01".to_owned();

    let mut unanswered = FakeSlackApi::default();
    unanswered.histories.insert(
        channel.clone(),
        vec![json!({"ts": parent, "text": "question", "user": "U0EXAMPLE9"})],
    );
    let first = fetch_messages(
        &fetch_request(&root, first_end, vec![channel.clone()], Vec::new()),
        &unanswered,
    )?;

    let mut answered = FakeSlackApi::default();
    answered.histories.insert(
        channel.clone(),
        vec![json!({
            "ts": parent,
            "thread_ts": parent,
            "reply_count": 1,
            "latest_reply": reply,
            "text": "question",
            "user": "U0EXAMPLE9",
        })],
    );
    answered.replies_by_thread.insert(
        (channel.clone(), parent.clone()),
        vec![
            json!({"ts": parent, "thread_ts": parent, "text": "question", "user": "U0EXAMPLE9"}),
            json!({"ts": reply, "thread_ts": parent, "text": "answer", "user": "U0EXAMPLE9"}),
        ],
    );
    let mut request = fetch_request(&root, second_end, vec![channel.clone()], Vec::new());
    request.cursors.insert(
        channel,
        first_end.to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let second = fetch_messages(&request, &answered)?;
    std::fs::remove_dir_all(&root)?;

    assert!(records(&first)
        .iter()
        .any(|record| record.pointer.ends_with(&parent)));
    let answer = records(&second)
        .into_iter()
        .find(|record| record.pointer.ends_with(&reply))
        .context("the first reply is fetched in the window it was posted in")?;
    assert!(!answer.context);
    Ok(())
}

#[test]
fn a_first_reply_is_looked_for_only_within_the_thread_poll_horizon() -> Result<()> {
    // The horizon bounds the read-back: a message older than `thread_poll_days` is neither
    // read again nor polled, so the fetch never polls every message forever.
    let root = scratch("first-reply-horizon")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let recent = slack_ts(end - Duration::days(1));
    let old = slack_ts(end - Duration::days(3));
    let recent_reply = slack_ts(end - Duration::minutes(30));
    let old_reply = slack_ts(end - Duration::minutes(20));
    let channel = "C0EXAMPLE01".to_owned();
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![
            json!({"ts": old, "reply_count": 1, "latest_reply": old_reply, "text": "old"}),
            json!({"ts": recent, "reply_count": 1, "latest_reply": recent_reply, "text": "recent"}),
        ],
    );
    for (parent, reply) in [(&old, &old_reply), (&recent, &recent_reply)] {
        api.replies_by_thread.insert(
            (channel.clone(), parent.clone()),
            vec![
                json!({"ts": parent, "text": "parent"}),
                json!({"ts": reply, "thread_ts": parent, "text": "reply"}),
            ],
        );
    }
    let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
    request.config = json!({"workspace": "acme", "channels": [channel], "thread_poll_days": 2});
    request.cursors.insert(
        channel.clone(),
        (end - Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert!(records(&messages)
        .iter()
        .any(|record| record.pointer.ends_with(&recent_reply)));
    assert!(!records(&messages)
        .iter()
        .any(|record| record.pointer.ends_with(&old_reply)));
    assert_eq!(*api.reply_calls.borrow(), vec![(channel, recent)]);
    Ok(())
}

/// A window end carries a fraction of a second. The cursor keeps it, to the microsecond that
/// Slack's timestamps hold, so the next run does not read again a message the window stored:
/// one posted in the last fraction of a second before the window end.
#[test]
fn a_message_just_before_a_fractional_window_end_is_read_once() -> Result<()> {
    let root = scratch("cursor-fraction")?;
    let first_end = at("2026-10-25T18:00:00.700Z")?;
    let posted = slack_ts(at("2026-10-25T18:00:00Z")?).replace(".000000", ".500000");
    let channel = "C0EXAMPLE01".to_owned();
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![json!({"ts": posted, "text": "late", "user": "U0EXAMPLE9"})],
    );
    let mut request = fetch_request(&root, first_end, vec![channel.clone()], Vec::new());
    request
        .cursors
        .insert(channel.clone(), "2026-10-25T17:45:00Z".to_owned());
    let first = fetch_messages(&request, &api)?;
    let cursor = stream_cursor(&first, &channel).context("the first run moved the cursor")?;
    let mut next = fetch_request(
        &root,
        first_end + Duration::minutes(15),
        vec![channel.clone()],
        Vec::new(),
    );
    next.cursors.insert(channel.clone(), cursor.clone());
    let second = fetch_messages(&next, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(pointers(&first), [format!("slack:{channel}/{posted}")]);
    assert_eq!(pointers(&second), Vec::<String>::new());
    assert_eq!(cursor, "2026-10-25T18:00:00.700Z");
    Ok(())
}

/// What a fetch of a channel with a message answered a day after it was posted, one answered
/// three days after, and, when `followed`, a thread the index follows whose parent is 20 days
/// old, read and stored: its history calls, the pointers it stored, and the threads it read.
type ReadBack = (Vec<HistoryCall>, Vec<String>, Vec<(String, String)>);

fn read_back_with(followed: bool) -> Result<ReadBack> {
    let root = scratch("first-reply-48h")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let channel = "C0EXAMPLE01".to_owned();
    let recent = slack_ts(end - Duration::days(1));
    let older = slack_ts(end - Duration::days(3));
    let tracked = slack_ts(end - Duration::days(20));
    let replies = [
        (&recent, slack_ts(end - Duration::minutes(20))),
        (&older, slack_ts(end - Duration::minutes(30))),
        (&tracked, slack_ts(end - Duration::minutes(10))),
    ];
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![
            json!({"ts": tracked, "reply_count": 2, "latest_reply": replies[2].1, "text": "tracked"}),
            json!({"ts": older, "reply_count": 1, "latest_reply": replies[1].1, "text": "older"}),
            json!({"ts": recent, "reply_count": 1, "latest_reply": replies[0].1, "text": "recent"}),
        ],
    );
    for (parent, reply) in &replies {
        api.replies_by_thread.insert(
            (channel.clone(), (*parent).clone()),
            vec![
                json!({"ts": parent, "text": "parent"}),
                json!({"ts": reply, "thread_ts": parent, "text": "reply"}),
            ],
        );
    }
    let mut index = ThreadIndex::new();
    if followed {
        index.insert(
            channel.clone(),
            BTreeMap::from([(tracked.clone(), slack_ts(end - Duration::days(1)))]),
        );
    }
    write_index(&root, &index)?;
    let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
    request.cursors.insert(
        channel,
        (end - Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;
    let stored = records(&messages)
        .iter()
        .map(|record| record.pointer.clone())
        .collect();
    let read = api.reply_calls.borrow().clone();
    Ok((api.history_calls.take(), stored, read))
}

#[test]
fn history_is_read_back_48_hours_for_first_replies() -> Result<()> {
    // The history is read back 48 hours before the cursor, an hour before the window end here,
    // so a message nobody had answered is shown again with its first reply.
    let end = at("2026-10-25T18:00:00Z")?;
    let (history, stored, read) = read_back_with(false)?;

    assert_eq!(
        history,
        vec![("C0EXAMPLE01".to_owned(), end - Duration::hours(49), end)]
    );
    assert_eq!(
        stored,
        vec![
            format!("slack:C0EXAMPLE01/{}", slack_ts(end - Duration::days(1))),
            format!(
                "slack:C0EXAMPLE01/{}",
                slack_ts(end - Duration::minutes(20))
            ),
        ]
    );
    // The cost: a message posted more than 48 hours before the cursor is not shown again, so
    // its first reply is not read, in a channel whose history is read no further back.
    assert_eq!(
        read,
        vec![("C0EXAMPLE01".to_owned(), slack_ts(end - Duration::days(1)))]
    );
    Ok(())
}

#[test]
fn history_is_read_back_to_a_followed_threads_parent() -> Result<()> {
    // A thread with replies is followed for `thread_poll_days` after its last reply, counted
    // from the cursor, and the history is read back to its parent to see whether it has a new
    // one. That read also shows the `latest_reply` of every message on the way, so a message
    // posted more than 48 hours before the cursor has its first reply read there too.
    let end = at("2026-10-25T18:00:00Z")?;
    let (history, stored, read) = read_back_with(true)?;

    assert_eq!(
        history,
        vec![
            ("C0EXAMPLE01".to_owned(), end - Duration::hours(49), end),
            (
                "C0EXAMPLE01".to_owned(),
                end - Duration::days(20),
                end - Duration::hours(49) - Duration::microseconds(1)
            ),
        ]
    );
    let reply = |minutes| {
        format!(
            "slack:C0EXAMPLE01/{}",
            slack_ts(end - Duration::minutes(minutes))
        )
    };
    for minutes in [10, 20, 30] {
        assert!(stored.contains(&reply(minutes)), "{stored:?}");
    }
    assert_eq!(read.len(), 3, "{read:?}");
    Ok(())
}

#[test]
fn a_long_gap_in_a_channel_is_read_one_slice_at_a_time() -> Result<()> {
    let root = scratch("slack-slice")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let start = end - Duration::days(20);
    let channel = "C0EXAMPLE01".to_owned();
    let early = slack_ts(start + Duration::days(1));
    let late = slack_ts(start + Duration::days(10));
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![
            json!({"ts": early, "text": "early", "user": "U0EXAMPLE9"}),
            json!({"ts": late, "text": "late", "user": "U0EXAMPLE9"}),
        ],
    );
    let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
    request.cursors.insert(
        channel.clone(),
        start.to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    let slice_end = start + Duration::days(7);
    let fetched: Vec<&str> = records(&messages)
        .iter()
        .map(|record| record.pointer.as_str())
        .collect();
    assert!(fetched.iter().any(|pointer| pointer.ends_with(&early)));
    assert!(!fetched.iter().any(|pointer| pointer.ends_with(&late)));
    assert_eq!(
        stream_cursor(&messages, &channel),
        Some(slice_end.to_rfc3339_opts(SecondsFormat::Secs, true))
    );
    // The slice ends before the window end, so the channel stopped short of it.
    assert_eq!(stream_stopped(&messages, &channel), Some(true));
    // So the fetch counts its lag on from the last window it read to its end.
    assert_eq!(
        crate::lag::testing::lag_after(&request, &messages, end - Duration::hours(6))?
            .map(|lag| lag.seconds),
        Some(21_600)
    );
    assert_eq!(
        *api.history_calls.borrow(),
        vec![(channel.clone(), start - Duration::hours(48), slice_end)]
    );
    Ok(())
}

/// Control for the slice above: a channel read through the window end is 0 s behind, however
/// long ago it last was.
#[test]
fn a_channel_read_through_the_window_end_is_not_behind() -> Result<()> {
    let root = scratch("slack-not-behind")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let channel = "C0EXAMPLE01".to_owned();
    let recent = slack_ts(end - Duration::hours(1));
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![json!({"ts": recent, "text": "recent", "user": "U0EXAMPLE9"})],
    );
    let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
    request.cursors.insert(
        channel.clone(),
        (end - Duration::hours(2)).to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert!(records(&messages)
        .iter()
        .any(|record| record.pointer.ends_with(&recent)));
    assert_eq!(stream_stopped(&messages, &channel), Some(false));
    assert_eq!(
        crate::lag::testing::lag_after(&request, &messages, end - Duration::hours(6))?
            .map(|lag| lag.seconds),
        Some(0)
    );
    Ok(())
}

#[test]
fn a_channel_pointer_names_only_a_conversation_a_fetch_can_read() {
    assert!(is_conversation_id("C0EXAMPLE01", false));
    assert!(is_conversation_id("G0PRIVATE01", false));
    assert!(!is_conversation_id("D0DIRECT001", false));
    assert!(is_conversation_id("D0DIRECT001", true));
}

/// A fake API that answers a thread in every conversation below, so only the scope check
/// can keep one from being read. The listing is what `conversations.list` returns for public
/// and private channels: a direct message is never in it.
fn scoped_api(timestamp: &str) -> FakeSlackApi {
    let mut api = FakeSlackApi {
        conversations: vec![
            json!({"id": "C0PUBLICIN0", "is_private": false, "is_member": true}),
            json!({"id": "C0PUBLICOUT", "is_private": false, "is_member": false}),
            json!({"id": "G0PRIVLIST0", "is_private": true, "is_member": true}),
            json!({"id": "G0PRIVUNLST", "is_private": true, "is_member": true}),
            json!({"id": "G0GROUPDM01", "is_private": true, "is_mpim": true, "is_member": true}),
        ],
        ..Default::default()
    };
    for channel in [
        "C0PUBLICIN0",
        "C0PUBLICOUT",
        "G0PRIVLIST0",
        "G0PRIVUNLST",
        "G0GROUPDM01",
        "D0DIRECT001",
    ] {
        api.replies_by_thread.insert(
            (channel.to_owned(), timestamp.to_owned()),
            vec![json!({"ts": timestamp, "text": "private words"})],
        );
    }
    api
}

fn resolve_one(
    api: &FakeSlackApi,
    listed: &[&str],
    pointer: &str,
) -> Result<(Result<()>, Vec<Message>)> {
    resolve_with_config(
        api,
        json!({"workspace": "acme", "channels": listed}),
        pointer,
    )
}

fn resolve_with_config(
    api: &impl SlackApi,
    config: Value,
    pointer: &str,
) -> Result<(Result<()>, Vec<Message>)> {
    let request = ResolveRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "slack".to_owned(),
            kind: "slack".to_owned(),
            scheme: "slack".to_owned(),
        },
        config,
        pointers: vec![pointer.to_owned()],
        state_dir: std::env::temp_dir(),
    };
    let config = parse_config(&request.config)?;
    let mut messages = Vec::new();
    let result = resolve_with_api(&request, &config, api, &mut |message| {
        messages.push(message);
        Ok(())
    });
    Ok((result, messages))
}

#[test]
fn resolve_reads_an_archived_channel_a_fetch_once_read() -> Result<()> {
    // An archived channel takes no new messages, so a fetch does not list it, but what the
    // fetch read there before is still in scope.
    let timestamp = "1792951800.000100";
    let mut api = scoped_api(timestamp);
    api.conversations.push(json!({
        "id": "C0ARCHIVED1",
        "is_private": false,
        "is_member": true,
        "is_archived": true,
    }));
    api.replies_by_thread.insert(
        ("C0ARCHIVED1".to_owned(), timestamp.to_owned()),
        vec![json!({"ts": timestamp, "text": "old words"})],
    );

    let (result, messages) = resolve_one(&api, &[], &format!("slack:C0ARCHIVED1/{timestamp}"))?;

    result?;
    assert_eq!(records(&messages).len(), 1);
    Ok(())
}

#[test]
fn a_direct_message_pointer_is_refused_before_any_slack_call() -> Result<()> {
    let api = scoped_api("1792951800.000100");

    let (result, _messages) = resolve_one(&api, &[], "slack:D0DIRECT001/1792951800.000100")?;

    let error = result.err().context("a direct message must be refused")?;
    assert!(format!("{error:#}").contains("direct or group message"));
    assert!(
        api.list_types.borrow().is_empty(),
        "the refusal called Slack"
    );
    Ok(())
}

#[test]
fn resolve_never_reads_a_direct_or_group_message() -> Result<()> {
    let timestamp = "1792951800.000100";
    let api = scoped_api(timestamp);
    for channel in ["D0DIRECT001", "G0GROUPDM01"] {
        // Listing a direct or group message does not bring it into scope either.
        let (result, messages) =
            resolve_one(&api, &[channel], &format!("slack:{channel}/{timestamp}"))?;
        let error = result
            .err()
            .with_context(|| format!("resolving {channel} must be refused"))?;
        assert!(
            format!("{error:#}").contains("direct or group message"),
            "{error:#}"
        );
        assert!(records(&messages).is_empty());
    }
    assert!(
        api.reply_calls.borrow().is_empty(),
        "a refused conversation was read: {:?}",
        api.reply_calls.borrow()
    );
    Ok(())
}

/// A Slack that lists every conversation whatever `types` a call asks for, so only the source's
/// own check of each listed conversation keeps a group message out while direct messages are
/// off.
struct EveryType(FakeSlackApi);

impl SlackApi for EveryType {
    fn history(
        &self,
        channel: &str,
        oldest: DateTime<Utc>,
        latest: DateTime<Utc>,
        page: &mut HistoryPage<'_>,
    ) -> Result<()> {
        self.0.history(channel, oldest, latest, page)
    }

    fn thread_messages(&self, channel: &str, thread_ts: &str) -> Result<Vec<Value>> {
        self.0.thread_messages(channel, thread_ts)
    }

    fn channel_info(&self, channel: &str) -> Result<Value> {
        self.0.channel_info(channel)
    }

    fn user_info(&self, user: &str) -> Result<Option<Value>> {
        self.0.user_info(user)
    }

    fn list_conversations(&self, _types: &str) -> Result<Vec<Value>> {
        Ok(self.0.conversations.clone())
    }
}

#[test]
fn a_configured_group_message_is_read_only_with_direct_messages_whatever_slack_lists() -> Result<()>
{
    let timestamp = "1792951800.000100";
    let api = EveryType(scoped_api(timestamp));
    let config = json!({"workspace": "acme", "channels": ["G0GROUPDM01"]});

    let (streams, warnings) = discover_streams(&api, &parse_config(&config)?, &mut |_| false)?;
    assert!(
        !streams.iter().any(|stream| stream == "G0GROUPDM01"),
        "{streams:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.message.contains("G0GROUPDM01")
                && warning.message.contains("direct_messages")),
        "{warnings:?}"
    );
    let (result, messages) =
        resolve_with_config(&api, config, &format!("slack:G0GROUPDM01/{timestamp}"))?;
    let error = result
        .err()
        .context("a group message must be refused while direct messages are off")?;
    assert!(
        format!("{error:#}").contains("direct or group message"),
        "{error:#}"
    );
    assert!(records(&messages).is_empty());
    assert!(
        api.0.reply_calls.borrow().is_empty(),
        "a refused conversation was read: {:?}",
        api.0.reply_calls.borrow()
    );

    // Control: with direct messages on, the same listing brings the group message in.
    let direct = json!({"workspace": "acme", "channels": ["G0GROUPDM01"], "direct_messages": true});
    let (streams, _warnings) = discover_streams(&api, &parse_config(&direct)?, &mut |_| false)?;
    assert!(
        streams.iter().any(|stream| stream == "G0GROUPDM01"),
        "{streams:?}"
    );
    Ok(())
}

#[test]
fn resolve_reads_only_the_channels_a_fetch_reads() -> Result<()> {
    let timestamp = "1792951800.000100";
    let api = scoped_api(timestamp);
    for channel in ["C0PUBLICOUT", "G0PRIVUNLST"] {
        let (result, messages) = resolve_one(
            &api,
            &["G0PRIVLIST0"],
            &format!("slack:{channel}/{timestamp}"),
        )?;
        let error = result
            .err()
            .with_context(|| format!("resolving {channel} must be refused"))?;
        assert!(format!("{error:#}").contains(channel), "{error:#}");
        assert!(records(&messages).is_empty());
    }
    assert!(
        api.reply_calls.borrow().is_empty(),
        "a refused conversation was read: {:?}",
        api.reply_calls.borrow()
    );
    for channel in ["C0PUBLICIN0", "G0PRIVLIST0"] {
        let (result, messages) = resolve_one(
            &api,
            &["G0PRIVLIST0"],
            &format!("slack:{channel}/{timestamp}"),
        )?;
        result?;
        assert_eq!(records(&messages).len(), 1, "{channel}");
    }
    Ok(())
}

#[test]
fn a_fetch_asks_slack_about_each_person_and_channel_once() -> Result<()> {
    let root = scratch("mention-names")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let text = "<@U0EXAMPLEA> and <@U0EXAMPLED|ada>, <@U0UNKNOWN>: see <#C0EXAMPLE02|> \
                and <#C0LAUNCH01|>, not <#G0SECRET01|>";
    let mut api = FakeSlackApi::default();
    for (channel, hours) in [("C0EXAMPLE01", 2), ("C0EXAMPLE02", 1)] {
        api.histories.insert(
            channel.to_owned(),
            vec![json!({
                "ts": slack_ts(end - Duration::hours(hours)),
                "user": "U0AUTHOR01",
                "text": text,
            })],
        );
    }
    api.channels = BTreeMap::from([
        (
            "C0EXAMPLE01".to_owned(),
            json!({"name": "general", "is_private": false}),
        ),
        (
            "C0EXAMPLE02".to_owned(),
            json!({"name": "planning", "is_private": true}),
        ),
        (
            "C0LAUNCH01".to_owned(),
            json!({"name": "launch", "is_private": false}),
        ),
        (
            "G0SECRET01".to_owned(),
            json!({"name": "secret", "is_private": true}),
        ),
    ]);
    api.users = BTreeMap::from([
        (
            "U0AUTHOR01".to_owned(),
            Some(json!({"profile": {"display_name": "Kim"}})),
        ),
        (
            "U0EXAMPLEA".to_owned(),
            Some(json!({"profile": {"real_name": "Grace Hopper"}})),
        ),
        (
            "U0EXAMPLED".to_owned(),
            Some(json!({"real_name": "Ada Lovelace"})),
        ),
        ("U0UNKNOWN".to_owned(), None),
    ]);
    let request = fetch_request(
        &root,
        end,
        vec!["C0EXAMPLE01".to_owned(), "C0EXAMPLE02".to_owned()],
        Vec::new(),
    );

    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    // A private channel this run reads is named; one it does not read keeps its id.
    let expected = "@Grace Hopper and @Ada Lovelace, @U0UNKNOWN: see #planning \
                    and #launch, not #G0SECRET01";
    let fetched = records(&messages);
    assert_eq!(
        fetched
            .iter()
            .map(|record| record.text.as_str())
            .collect::<Vec<_>>(),
        [expected, expected]
    );
    assert!(fetched
        .iter()
        .all(|record| record.author.as_deref() == Some("Kim")));
    let mut users = api.user_calls.borrow().clone();
    users.sort();
    assert_eq!(
        users,
        ["U0AUTHOR01", "U0EXAMPLEA", "U0EXAMPLED", "U0UNKNOWN"],
        "one users.info call per person per run"
    );
    let mut channels = api.channel_calls.borrow().clone();
    channels.sort();
    assert_eq!(
        channels,
        ["C0EXAMPLE01", "C0EXAMPLE02", "C0LAUNCH01", "G0SECRET01"],
        "one conversations.info call per channel per run"
    );
    Ok(())
}

#[test]
fn a_mention_whose_lookup_fails_keeps_its_id_and_is_warned() -> Result<()> {
    let root = scratch("mention-lookup-fails")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        "C0EXAMPLE01".to_owned(),
        vec![json!({
            "ts": slack_ts(end - Duration::hours(1)),
            "user": "U0AUTHOR01",
            "text": "<@U0FLAKY01> please review",
        })],
    );
    api.users
        .insert("U0AUTHOR01".to_owned(), Some(json!({"real_name": "Kim"})));
    api.user_errors
        .insert("U0FLAKY01".to_owned(), "ratelimited".to_owned());
    let request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());

    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        records(&messages)
            .iter()
            .map(|record| record.text.as_str())
            .collect::<Vec<_>>(),
        ["@U0FLAKY01 please review"]
    );
    assert!(
        stream_cursor(&messages, "C0EXAMPLE01").is_some(),
        "the channel's stream still ends Ok"
    );
    // The warning's own words name the id; what Slack answered only its detail, for the job
    // log, carries.
    let (warning, detail) = messages
        .iter()
        .find_map(|message| match message {
            Message::Warning {
                message, detail, ..
            } if message.contains("U0FLAKY01") => Some((message.clone(), detail.clone())),
            _ => None,
        })
        .with_context(|| format!("no warning names U0FLAKY01: {:?}", warnings(&messages)))?;
    assert!(!warning.contains("ratelimited"), "{warning}");
    assert!(
        detail
            .as_deref()
            .is_some_and(|detail| detail.contains("U0FLAKY01") && detail.contains("ratelimited")),
        "{detail:?}"
    );
    Ok(())
}

/// A message a pattern of the deployment names is dropped by the fetch, so nothing it says
/// reaches the window: not a person it mentions whose lookup failed, in the warning of the
/// mentions Slack could not name. Nor does a kept message's mention of a channel a pattern
/// names whole. Control: with no pattern, the warning names both ids.
#[test]
fn a_mention_an_exclusion_hides_is_not_warned_of() -> Result<()> {
    for patterned in [false, true] {
        let root = scratch(&format!("mention-excluded-{patterned}"))?;
        let end = at("2026-10-25T18:00:00Z")?;
        let dropped = slack_ts(end - Duration::hours(2));
        let mut api = FakeSlackApi::default();
        api.histories.insert(
            "C0EXAMPLE01".to_owned(),
            vec![
                json!({"ts": dropped, "user": "U0AUTHOR01", "text": "<@U0WITNESS1> saw it"}),
                json!({
                    "ts": slack_ts(end - Duration::hours(1)),
                    "user": "U0AUTHOR01",
                    "text": "moved to <#C0SECRET01>",
                }),
            ],
        );
        api.users
            .insert("U0AUTHOR01".to_owned(), Some(json!({"real_name": "Kim"})));
        api.user_errors
            .insert("U0WITNESS1".to_owned(), "ratelimited".to_owned());
        api.channel_errors
            .insert("C0SECRET01".to_owned(), "ratelimited".to_owned());
        let mut request = fetch_request(&root, end, vec!["C0EXAMPLE01".to_owned()], Vec::new());
        if patterned {
            request.exclude = vec![
                format!("slack:C0EXAMPLE01/{dropped}"),
                "slack:C0SECRET01/*".to_owned(),
            ];
        }

        let messages = fetch_messages(&request, &api)?;
        std::fs::remove_dir_all(&root)?;

        let said = warnings(&messages).join("\n");
        for id in ["U0WITNESS1", "C0SECRET01"] {
            assert_eq!(
                said.contains(id),
                !patterned,
                "patterned {patterned}, {id}: {said}"
            );
        }
    }
    Ok(())
}

/// A channel whose every pointer a pattern of the deployment names is neither planned nor read,
/// as a calendar or a room is: no hello names it and no stream ends for it, so the window names
/// it nowhere. Control: with no pattern, it is planned and read.
#[test]
fn a_channel_a_pattern_excludes_whole_is_neither_planned_nor_read() -> Result<()> {
    for patterned in [false, true] {
        let root = scratch(&format!("channel-excluded-{patterned}"))?;
        let end = at("2026-10-25T18:00:00Z")?;
        let mut api = FakeSlackApi {
            conversations: vec![
                json!({"id": "C0EXAMPLE01", "is_private": false, "is_member": true}),
                json!({"id": "C0SECRET01", "is_private": false, "is_member": true}),
            ],
            ..Default::default()
        };
        for channel in ["C0EXAMPLE01", "C0SECRET01"] {
            api.histories.insert(
                channel.to_owned(),
                vec![json!({
                    "ts": slack_ts(end - Duration::hours(1)),
                    "user": "U0AUTHOR01",
                    "text": "hello",
                })],
            );
        }
        api.users
            .insert("U0AUTHOR01".to_owned(), Some(json!({"real_name": "Kim"})));
        let mut request = fetch_request(&root, end, Vec::new(), Vec::new());
        if patterned {
            request.exclude = vec!["slack:C0SECRET01/*".to_owned()];
        }

        let messages = fetch_discovered(&request, &api)?;
        std::fs::remove_dir_all(&root)?;

        let naming = messages
            .iter()
            .filter(|message| format!("{message:?}").contains("C0SECRET01"))
            .count();
        assert_eq!(
            naming == 0,
            patterned,
            "patterned {patterned}: {messages:?}"
        );
        assert!(
            hello_streams(&messages).contains(&"C0EXAMPLE01".to_owned()),
            "patterned {patterned}: {messages:?}"
        );
        assert_eq!(
            api.history_calls
                .borrow()
                .iter()
                .any(|(channel, _, _)| channel == "C0SECRET01"),
            !patterned,
            "patterned {patterned}"
        );
    }
    Ok(())
}

#[test]
fn a_resolve_names_the_people_a_message_mentions() -> Result<()> {
    let timestamp = "1792951800.000100";
    let mut api = scoped_api(timestamp);
    api.replies_by_thread.insert(
        ("C0PUBLICIN0".to_owned(), timestamp.to_owned()),
        vec![json!({
            "ts": timestamp,
            "user": "U0AUTHOR01",
            "text": "<@U0EXAMPLEA> to decide",
        })],
    );
    api.users = BTreeMap::from([
        ("U0AUTHOR01".to_owned(), Some(json!({"real_name": "Kim"}))),
        (
            "U0EXAMPLEA".to_owned(),
            Some(json!({"real_name": "Grace Hopper"})),
        ),
    ]);

    let (result, messages) = resolve_one(&api, &[], &format!("slack:C0PUBLICIN0/{timestamp}"))?;
    result?;

    assert_eq!(
        records(&messages)
            .iter()
            .map(|record| record.text.as_str())
            .collect::<Vec<_>>(),
        ["@Grace Hopper to decide"]
    );
    Ok(())
}

fn stream_error(messages: &[Message], channel: &str) -> Option<String> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd {
            stream,
            status: StreamStatus::Error,
            error,
            ..
        } if stream == channel => error.clone(),
        _ => None,
    })
}

/// Slack is asked about each id once per run, whatever needs it. A lookup that failed for a
/// mention still fails a channel whose author or label needs that id, as a failed author or
/// channel lookup always has, and is not asked again.
#[test]
fn a_failed_lookup_is_kept_for_the_whole_run() -> Result<()> {
    let root = scratch("mention-failure-kept")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let mut api = FakeSlackApi::default();
    for (channel, author, text) in [
        (
            "C0EXAMPLE01",
            "U0AUTHOR01",
            "<@U0FLAKY01> and <#C0EXAMPLE02|> please",
        ),
        ("C0EXAMPLE02", "U0AUTHOR01", "not read"),
        ("C0EXAMPLE03", "U0FLAKY01", "my own words"),
    ] {
        api.histories.insert(
            channel.to_owned(),
            vec![json!({
                "ts": slack_ts(end - Duration::hours(1)),
                "user": author,
                "text": text,
            })],
        );
    }
    api.users
        .insert("U0AUTHOR01".to_owned(), Some(json!({"real_name": "Kim"})));
    api.user_errors
        .insert("U0FLAKY01".to_owned(), "ratelimited".to_owned());
    api.channel_errors
        .insert("C0EXAMPLE02".to_owned(), "channel_not_found".to_owned());
    let request = fetch_request(
        &root,
        end,
        vec![
            "C0EXAMPLE01".to_owned(),
            "C0EXAMPLE02".to_owned(),
            "C0EXAMPLE03".to_owned(),
        ],
        Vec::new(),
    );

    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        records(&messages)
            .iter()
            .map(|record| record.text.as_str())
            .collect::<Vec<_>>(),
        ["@U0FLAKY01 and #C0EXAMPLE02 please"]
    );
    assert!(stream_cursor(&messages, "C0EXAMPLE01").is_some());
    for (channel, cause) in [
        ("C0EXAMPLE02", "channel_not_found"),
        ("C0EXAMPLE03", "ratelimited"),
    ] {
        let error = stream_error(&messages, channel)
            .with_context(|| format!("{channel} must end in error"))?;
        assert!(error.contains(cause), "{channel}: {error}");
    }
    let count = |calls: &RefCell<Vec<String>>, id: &str| {
        calls.borrow().iter().filter(|call| *call == id).count()
    };
    assert_eq!(count(&api.user_calls, "U0FLAKY01"), 1);
    assert_eq!(count(&api.channel_calls, "C0EXAMPLE02"), 1);
    // The warning names the mention that kept its id. A channel Slack does not know is not a
    // failure to warn of: Slack answers so for a private channel the user is not in.
    let warned = warnings(&messages);
    assert!(
        warned.iter().any(|warning| warning.contains("U0FLAKY01")),
        "{warned:?}"
    );
    assert!(
        !warned.iter().any(|warning| warning.contains("C0EXAMPLE02")),
        "{warned:?}"
    );
    Ok(())
}

/// A user Slack answers for with no name is shown by the mention's label, as an unknown one
/// is; the author line still falls back to the id.
#[test]
fn a_user_slack_gives_no_name_is_shown_by_the_mention_label() -> Result<()> {
    let timestamp = "1792951800.000100";
    let mut api = scoped_api(timestamp);
    api.replies_by_thread.insert(
        ("C0PUBLICIN0".to_owned(), timestamp.to_owned()),
        vec![json!({
            "ts": timestamp,
            "user": "U0NAMELESS",
            "text": "<@U0NAMELESS|lin> decides",
        })],
    );
    api.users
        .insert("U0NAMELESS".to_owned(), Some(json!({"id": "U0NAMELESS"})));

    let (result, messages) = resolve_one(&api, &[], &format!("slack:C0PUBLICIN0/{timestamp}"))?;
    result?;

    let record = records(&messages)
        .first()
        .copied()
        .context("the message resolves")?;
    assert_eq!(record.text, "@lin decides");
    assert_eq!(record.author.as_deref(), Some("U0NAMELESS"));
    Ok(())
}

/// Through Slack's own client: a user Slack answers `user_not_found` for and a channel it
/// answers `channel_not_found` for keep their ids without a warning, a known user is named, and
/// Slack is called exactly once for each.
#[test]
fn a_live_resolve_names_mentions_through_slacks_client() -> Result<()> {
    if !crate::test_environment::isolate()? {
        return Ok(());
    }
    let timestamp = "1792951800.000100";
    let message = json!({
        "ok": true,
        "messages": [{
            "ts": timestamp,
            "user": "U0AUTHOR01",
            "text": "<@U0GONE0001> ask <@U0EXAMPLEA> in <#C0PRIVATE1|>",
        }],
    });
    let (api, requests, server) = fake_http_api(vec![
        r#"{"ok":true,"channels":[{"id":"C0EXAMPLE01","is_private":false,"is_member":true}]}"#
            .to_owned(),
        message.to_string(),
        r#"{"ok":true,"channel":{"name":"general"}}"#.to_owned(),
        r#"{"ok":true,"user":{"profile":{"display_name":"Kim"}}}"#.to_owned(),
        r#"{"ok":false,"error":"user_not_found"}"#.to_owned(),
        r#"{"ok":true,"user":{"real_name":"Grace Hopper"}}"#.to_owned(),
        r#"{"ok":false,"error":"channel_not_found"}"#.to_owned(),
    ])?;
    let credential = r#"{"access":"test-token","refresh":"r","expires":"2099-01-01T00:00:00Z","client_id":"cid","token_url":"https://unused.example/token","resource":"https://mcp.slack.com"}"#;
    let previous_credential = std::env::var_os("CTX_CREDENTIAL_SLACK");
    let previous_secret = std::env::var_os("CTX_SECRET_SLACK");
    std::env::remove_var("CTX_SECRET_SLACK");
    std::env::set_var("CTX_CREDENTIAL_SLACK", credential);
    let request = Request::Resolve(ResolveRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "slack".to_owned(),
            kind: "slack".to_owned(),
            scheme: "slack".to_owned(),
        },
        config: json!({"workspace": "acme"}),
        pointers: vec![format!("slack:C0EXAMPLE01/{timestamp}")],
        state_dir: std::env::temp_dir(),
    });
    let mut messages = Vec::new();
    let result = SlackSource::with_api(api).run(&request, &mut |message| {
        messages.push(message);
        Ok(())
    });
    match previous_credential {
        Some(value) => std::env::set_var("CTX_CREDENTIAL_SLACK", value),
        None => std::env::remove_var("CTX_CREDENTIAL_SLACK"),
    }
    if let Some(value) = previous_secret {
        std::env::set_var("CTX_SECRET_SLACK", value);
    }
    result?;
    server
        .join()
        .map_err(|_| anyhow!("fake Slack API server panicked"))??;
    let methods = requests
        .lock()
        .map_err(|error| anyhow!("locking requests: {error}"))?
        .iter()
        .map(|line| {
            line.split_whitespace()
                .nth(1)
                .and_then(|path| path.split('?').next())
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_owned()
        })
        .collect::<Vec<_>>();

    assert_eq!(
        methods,
        [
            "conversations.list",
            "conversations.replies",
            "conversations.info",
            "users.info",
            "users.info",
            "users.info",
            "conversations.info",
        ]
    );
    let resolved = records(&messages);
    assert_eq!(
        resolved
            .iter()
            .map(|record| (record.author.as_deref(), record.text.as_str()))
            .collect::<Vec<_>>(),
        [(Some("Kim"), "@U0GONE0001 ask @Grace Hopper in #C0PRIVATE1")]
    );
    assert!(warnings(&messages).is_empty(), "{:?}", warnings(&messages));
    Ok(())
}

#[test]
fn an_unlisted_configured_group_message_explains_how_to_enable_direct_messages() -> Result<()> {
    let api = FakeSlackApi {
        conversations: vec![json!({
            "id": "G0GROUPDM01", "is_mpim": true, "is_private": true, "is_member": true
        })],
        ..Default::default()
    };
    for enabled in [false, true] {
        let config = parse_config(&json!({
            "workspace": "example-org", "channels": ["G0GROUPDM01"], "direct_messages": enabled
        }))?;
        let (streams, warnings) = discover_streams(&api, &config, &mut |_| false)?;
        if enabled {
            assert_eq!(streams, ["G0GROUPDM01"]);
            assert!(warnings.is_empty(), "{warnings:?}");
        } else {
            assert!(streams.is_empty(), "{streams:?}");
            let [warning] = warnings.as_slice() else {
                bail!("expected one warning: {warnings:?}");
            };
            let warning = &warning.message;
            assert!(warning.contains("G0GROUPDM01"), "{warning}");
            assert!(warning.contains("group direct message"), "{warning}");
            assert!(warning.contains("direct_messages = true"), "{warning}");
        }
    }
    Ok(())
}
