//! Archived channels: what a fetch reads of one, and when it stops reading it.

use super::fixtures::*;

const LIVE: &str = "C0PUBLIC01";
const ARCHIVED: &str = "C0ARCHIVED1";
const ADA: &str = "U0ADA00001";

/// Slack for a person in one live public channel and in `ARCHIVED`, whose history is
/// `history` and which Slack lists as archived when `archived` is set.
fn api_with(history: Vec<Value>, archived: bool) -> FakeSlackApi {
    FakeSlackApi {
        conversations: vec![
            json!({"id": LIVE, "is_private": false, "is_member": true}),
            json!({"id": ARCHIVED, "is_private": false, "is_member": true, "is_archived": archived}),
        ],
        histories: BTreeMap::from([(ARCHIVED.to_owned(), history)]),
        users: BTreeMap::from([(
            ADA.to_owned(),
            Some(json!({"profile": {"display_name": "Ada Lovelace"}})),
        )]),
        ..Default::default()
    }
}

fn said(at: DateTime<Utc>, text: &str) -> Value {
    json!({"ts": slack_ts(at), "user": ADA, "text": text})
}

/// The message Slack writes into a channel's history when someone archives it, or with
/// `channel_unarchive`, unarchives it.
fn event(at: DateTime<Utc>, subtype: &str) -> Value {
    json!({"ts": slack_ts(at), "user": ADA, "subtype": subtype, "text": subtype})
}

/// A fetch whose window ends at `end`, with a cursor at `cursor` for each of `channels`.
fn first_fetch(
    root: &Path,
    end: DateTime<Utc>,
    cursor: DateTime<Utc>,
    channels: &[&str],
) -> FetchRequest {
    let mut request = fetch_request(root, end, Vec::new(), Vec::new());
    for channel in channels {
        request.cursors.insert(
            (*channel).to_owned(),
            cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
        );
    }
    request
}

/// The fetch after `previous`, whose window ends at `end`: each stream that `ran` ended moved
/// its cursor, as the fetch that publishes its window does.
fn next_fetch(previous: &FetchRequest, ran: &[Message], end: DateTime<Utc>) -> FetchRequest {
    let mut request = FetchRequest {
        window_end: end,
        cursors: previous.cursors.clone(),
        ..fetch_request(
            previous.state_dir.parent().unwrap_or(&previous.state_dir),
            end,
            Vec::new(),
            Vec::new(),
        )
    };
    request.config = previous.config.clone();
    for message in ran {
        if let Message::StreamEnd {
            stream,
            cursor: Some(cursor),
            ..
        } = message
        {
            request.cursors.insert(stream.clone(), cursor.clone());
        }
    }
    request
}

fn history_reads(api: &FakeSlackApi, channel: &str) -> usize {
    api.history_calls
        .borrow()
        .iter()
        .filter(|(read, _, _)| read == channel)
        .count()
}

/// The archive lines a fetch logged since the last call.
fn archive_lines() -> Vec<String> {
    crate::source::content_net::tests::take_logged()
        .into_iter()
        .filter(|line| line.contains(" is archived, and this fetch read it through "))
        .collect()
}

fn pointer(channel: &str, at: DateTime<Utc>) -> String {
    format!("slack:{channel}/{}", slack_ts(at))
}

#[test]
fn a_listed_archived_channel_gets_a_warning_of_its_own() -> Result<()> {
    let api = FakeSlackApi {
        conversations: vec![
            json!({"id": "G0ARCHIVED1", "is_private": true, "is_member": true, "is_archived": true}),
            json!({"id": "G0GROUPDM01", "is_private": true, "is_mpim": true, "is_member": true}),
            json!({"id": "G0PRIVLIST0", "is_private": true, "is_member": true}),
        ],
        ..Default::default()
    };
    let config = parse_config(&json!({
        "workspace": "acme",
        "channels": ["G0ARCHIVED1", "G0NOTMEMBR1", "G0GROUPDM01", "D0DIRECT001", "G0PRIVLIST0"],
    }))?;

    let (streams, warnings) = discover_streams(&api, &config, &mut |_| false)?;

    assert_eq!(streams, ["G0PRIVLIST0"]);
    // A channel the user is not in, a group message while direct messages are off, and a
    // direct message keep the warnings they had.
    assert_eq!(
        warnings,
        [
            r#"configured Slack channel "G0ARCHIVED1" is archived; skipping"#,
            r#"configured Slack channel "G0NOTMEMBR1" is not a conversation you are in that this source reads; skipping; a group direct message needs direct_messages = true"#,
            r#"configured Slack channel "G0GROUPDM01" is not a conversation you are in that this source reads; skipping; a group direct message needs direct_messages = true"#,
            r#"configured Slack channel "D0DIRECT001" is a direct or group message, which ctx fetches only with direct_messages = true; skipping"#,
        ]
    );
    // The listing says which channels are archived, so discovery asks about none of them.
    assert!(
        api.channel_calls.borrow().is_empty(),
        "{:?}",
        api.channel_calls.borrow()
    );

    // A resolve keeps archived channels: what a fetch read there before is still in scope.
    let (streams, warnings) = discover_streams(&api, &config, &mut |_| true)?;
    assert_eq!(streams, ["G0ARCHIVED1", "G0PRIVLIST0"]);
    assert!(!warnings.iter().any(|warning| warning.contains("archived")));
    Ok(())
}

#[test]
fn a_message_posted_between_the_last_read_and_the_archive_is_fetched() -> Result<()> {
    let root = scratch("archived-gap")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let posted = cursor + Duration::minutes(5);
    let archived_at = cursor + Duration::minutes(13);
    let api = api_with(
        vec![
            said(posted, "the last words"),
            event(archived_at, "channel_archive"),
        ],
        true,
    );

    let messages = fetch_discovered(&first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]), &api)?;

    assert_eq!(hello_streams(&messages), [ARCHIVED, LIVE]);
    assert!(
        pointers(&messages).contains(&pointer(ARCHIVED, posted)),
        "{messages:?}"
    );
    assert_eq!(
        stream_cursor(&messages, ARCHIVED).as_deref(),
        Some("2026-12-15T02:00:00Z")
    );
    Ok(())
}

#[test]
fn a_fetch_leaves_out_an_archived_channel_once_it_read_through_the_archive() -> Result<()> {
    let root = scratch("archived-dropped")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let archived_at = cursor + Duration::minutes(13);
    let api = api_with(
        vec![
            said(cursor + Duration::minutes(5), "the last words"),
            event(archived_at, "channel_archive"),
        ],
        true,
    );
    archive_lines();

    let first = first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]);
    let ran = fetch_discovered(&first, &api)?;
    assert_eq!(
        archive_lines(),
        [format!(
            "ctx fetch: source slack: Slack channel {ARCHIVED} is archived, and this fetch read it through its archive event (2026-12-15T01:43:00Z); later fetches leave it out"
        )]
    );
    assert_eq!(
        read_archive_index(&root.join("state"))?,
        BTreeMap::from([(ARCHIVED.to_owned(), "2026-12-15T01:43:00Z".to_owned())])
    );

    let mut previous = first;
    let mut ran = ran;
    for later in 1..=2 {
        let request = next_fetch(&previous, &ran, end + Duration::minutes(15 * later));
        ran = fetch_discovered(&request, &api)?;
        assert_eq!(hello_streams(&ran), [LIVE], "fetch {later}");
        previous = request;
    }
    // One read of the archived channel in all: the one that went through its archive.
    assert_eq!(history_reads(&api, ARCHIVED), 1);
    assert_eq!(archive_lines(), Vec::<String>::new());
    Ok(())
}

#[test]
fn an_archived_channel_with_no_cursor_is_never_read() -> Result<()> {
    let root = scratch("archived-no-cursor")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let api = api_with(
        vec![
            said(cursor + Duration::minutes(5), "words no fetch read"),
            event(cursor + Duration::minutes(13), "channel_archive"),
        ],
        true,
    );

    // Neither as a channel the user is in, nor as one the configuration names.
    let found = fetch_discovered(&first_fetch(&root, end, cursor, &[LIVE]), &api)?;
    let mut named = first_fetch(&root, end, cursor, &[LIVE]);
    named
        .config
        .as_object_mut()
        .context("the fetch request's configuration is an object")?
        .insert("channels".to_owned(), json!([ARCHIVED]));
    let listed = fetch_discovered(&named, &api)?;

    for messages in [&found, &listed] {
        assert_eq!(hello_streams(messages), [LIVE]);
        assert!(records(messages).is_empty(), "{messages:?}");
    }
    assert_eq!(
        warnings(&listed),
        [format!(
            "configured Slack channel \"{ARCHIVED}\" is archived; skipping"
        )]
    );
    assert_eq!(history_reads(&api, ARCHIVED), 0);
    assert!(read_archive_index(&root.join("state"))?.is_empty());
    Ok(())
}

#[test]
fn an_archived_channel_whose_history_shows_no_archive_is_read_once() -> Result<()> {
    let root = scratch("archived-no-event")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let posted = cursor + Duration::minutes(5);
    let api = api_with(vec![said(posted, "the last words")], true);
    archive_lines();

    let first = first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]);
    let ran = fetch_discovered(&first, &api)?;
    assert!(pointers(&ran).contains(&pointer(ARCHIVED, posted)));
    assert_eq!(
        archive_lines(),
        [format!(
            "ctx fetch: source slack: Slack channel {ARCHIVED} is archived, and this fetch read it through the window end, as its history shows no archive event (2026-12-15T02:00:00Z); later fetches leave it out"
        )]
    );

    let next = fetch_discovered(&next_fetch(&first, &ran, end + Duration::minutes(15)), &api)?;
    assert_eq!(hello_streams(&next), [LIVE]);
    assert_eq!(history_reads(&api, ARCHIVED), 1);
    Ok(())
}

#[test]
fn an_unarchived_channel_is_read_again_and_so_is_its_next_archive() -> Result<()> {
    let root = scratch("archived-unarchived")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let mut history = vec![
        said(cursor + Duration::minutes(5), "the last words"),
        event(cursor + Duration::minutes(13), "channel_archive"),
    ];
    archive_lines();
    let first = first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]);
    let ran = fetch_discovered(&first, &api_with(history.clone(), true))?;
    assert_eq!(archive_lines().len(), 1);

    // Someone unarchives the channel and writes in it again: it is read as any live channel,
    // and the index forgets its archive.
    let back = end + Duration::minutes(7);
    history.push(event(end + Duration::minutes(5), "channel_unarchive"));
    history.push(said(back, "back again"));
    let second = next_fetch(&first, &ran, end + Duration::minutes(15));
    let ran = fetch_discovered(&second, &api_with(history.clone(), false))?;
    assert!(pointers(&ran).contains(&pointer(ARCHIVED, back)));
    assert!(read_archive_index(&root.join("state"))?.is_empty());

    // Archived again: the fetch reads what came before this archive, then stops again.
    let goodbye = end + Duration::minutes(18);
    history.push(said(goodbye, "goodbye again"));
    history.push(event(end + Duration::minutes(20), "channel_archive"));
    let api = api_with(history, true);
    let third = next_fetch(&second, &ran, end + Duration::minutes(30));
    let ran = fetch_discovered(&third, &api)?;
    assert!(pointers(&ran).contains(&pointer(ARCHIVED, goodbye)));
    assert_eq!(
        archive_lines(),
        [format!(
            "ctx fetch: source slack: Slack channel {ARCHIVED} is archived, and this fetch read it through its archive event (2026-12-15T02:20:00Z); later fetches leave it out"
        )]
    );
    let fourth = fetch_discovered(&next_fetch(&third, &ran, end + Duration::minutes(45)), &api)?;
    assert_eq!(hello_streams(&fourth), [LIVE]);
    assert_eq!(history_reads(&api, ARCHIVED), 1);
    Ok(())
}
