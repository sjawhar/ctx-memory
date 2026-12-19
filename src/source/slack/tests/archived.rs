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
    // direct message keep the warnings they had, each about every pointer of its channel.
    assert_eq!(
        warnings
            .iter()
            .map(|warning| (warning.message.as_str(), warning.about.as_deref()))
            .collect::<Vec<_>>(),
        [
            (
                r#"configured Slack channel "G0ARCHIVED1" is archived; skipping"#,
                Some("slack:G0ARCHIVED1/")
            ),
            (
                r#"configured Slack channel "G0NOTMEMBR1" is not a conversation you are in that this source reads; skipping; a group direct message needs direct_messages = true"#,
                Some("slack:G0NOTMEMBR1/")
            ),
            (
                r#"configured Slack channel "G0GROUPDM01" is not a conversation you are in that this source reads; skipping; a group direct message needs direct_messages = true"#,
                Some("slack:G0GROUPDM01/")
            ),
            (
                r#"configured Slack channel "D0DIRECT001" is a direct or group message, which ctx fetches only with direct_messages = true; skipping"#,
                Some("slack:D0DIRECT001/")
            ),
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
    assert!(!warnings
        .iter()
        .any(|warning| warning.message.contains("archived")));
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
        archive_index(&root)?,
        json!({ARCHIVED: {
            "archived_at": "2026-12-15T01:43:00Z",
            "read_through": "2026-12-15T02:00:00Z",
        }})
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
    assert_eq!(archive_index(&root)?, Value::Null);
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
            "ctx fetch: source slack: Slack channel {ARCHIVED} is archived, and this fetch read it through the window end, as its history from 2026-11-15T01:30:00Z shows no archive event that still holds (2026-12-15T02:00:00Z); later fetches leave it out"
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
    assert_eq!(archive_index(&root)?, json!({}));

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

/// The archive index file in the source's state directory.
fn archive_index_path(root: &Path) -> std::path::PathBuf {
    root.join("state").join(ARCHIVE_INDEX_FILE)
}

/// The archive index file as JSON, or null when there is no file.
fn archive_index(root: &Path) -> Result<Value> {
    match std::fs::read_to_string(archive_index_path(root)) {
        Ok(text) => Ok(serde_json::from_str(&text)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error.into()),
    }
}

/// Runs fetches one after another, each 15 minutes after the one before, from `first`; answers
/// each fetch's messages.
fn fetches<C: SlackApi + ?Sized>(
    first: &FetchRequest,
    api: &C,
    count: i32,
) -> Result<Vec<Vec<Message>>> {
    let mut request = first.clone();
    let mut runs: Vec<Vec<Message>> = Vec::new();
    for later in 0..count {
        if let Some(ran) = runs.last() {
            request = next_fetch(
                &request,
                ran,
                first.window_end + Duration::minutes(15 * i64::from(later)),
            );
        }
        runs.push(fetch_discovered(&request, api)?);
    }
    Ok(runs)
}

#[test]
fn an_old_archive_in_a_seven_day_slice_does_not_stop_the_reads() -> Result<()> {
    // A cursor a month behind is read seven days at a time. The first slice holds an archive
    // the channel was unarchived from, inside the slice or after it; a message follows on day
    // 20, and the archive that holds on day 25.
    for unarchived_after in [Duration::hours(3), Duration::days(10)] {
        let root = scratch("archived-old-slice")?;
        let end = at("2026-12-15T02:00:00Z")?;
        let cursor = end - Duration::days(30);
        let day_20 = cursor + Duration::days(20);
        let api = api_with(
            vec![
                event(cursor + Duration::hours(2), "channel_archive"),
                event(cursor + unarchived_after, "channel_unarchive"),
                said(day_20, "written while live"),
                event(cursor + Duration::days(25), "channel_archive"),
            ],
            true,
        );

        let runs = fetches(&first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]), &api, 8)?;

        assert!(
            runs.iter()
                .any(|run| pointers(run).contains(&pointer(ARCHIVED, day_20))),
            "unarchived after {unarchived_after}: the day 20 message was not fetched"
        );
        // Five reads take the cursor through the window end, past the day 25 archive; then the
        // fetch leaves the channel out.
        assert_eq!(
            history_reads(&api, ARCHIVED),
            5,
            "unarchived after {unarchived_after}"
        );
        let last = runs.last().context("eight fetches ran")?;
        assert_eq!(hello_streams(last), [LIVE]);
    }
    Ok(())
}

#[test]
fn a_channel_an_older_release_read_live_is_read_again_at_its_next_archive() -> Result<()> {
    let root = scratch("archived-older-release")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let mut history = vec![
        said(cursor + Duration::minutes(5), "the last words"),
        event(cursor + Duration::minutes(13), "channel_archive"),
    ];
    let first = first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]);
    let ran = fetch_discovered(&first, &api_with(history.clone(), true))?;

    // A release that keeps no archive index reads the channel while it is live, through
    // 02:30, and leaves the index as it was. Then the channel is archived again.
    history.push(event(end + Duration::minutes(5), "channel_unarchive"));
    history.push(said(
        end + Duration::minutes(7),
        "read by the older release",
    ));
    let later = end + Duration::minutes(35);
    history.push(said(later, "after the older release's last read"));
    history.push(event(end + Duration::minutes(40), "channel_archive"));
    let mut next = next_fetch(&first, &ran, end + Duration::minutes(45));
    next.cursors.insert(
        ARCHIVED.to_owned(),
        (end + Duration::minutes(30)).to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    archive_lines();
    let api = api_with(history, true);
    let ran = fetch_discovered(&next, &api)?;

    assert!(
        pointers(&ran).contains(&pointer(ARCHIVED, later)),
        "{ran:?}"
    );
    assert_eq!(
        archive_lines(),
        [format!(
            "ctx fetch: source slack: Slack channel {ARCHIVED} is archived, and this fetch read it through its archive event (2026-12-15T02:40:00Z); later fetches leave it out"
        )]
    );
    Ok(())
}

#[test]
fn an_unreadable_archive_index_costs_one_read_and_one_log_line() -> Result<()> {
    // A file that is no JSON, and an entry whose time is no time, as a damaged file or another
    // release's format would leave them. Believed, the entry would leave the channel out.
    for content in [
        "not json".to_owned(),
        format!(
            r#"{{"{ARCHIVED}": {{"archived_at": "not a time", "read_through": "2026-12-15T01:30:00Z"}}}}"#
        ),
    ] {
        let root = scratch("archived-unreadable-index")?;
        std::fs::create_dir_all(root.join("state"))?;
        std::fs::write(archive_index_path(&root), &content)?;
        let end = at("2026-12-15T02:00:00Z")?;
        let cursor = end - Duration::minutes(30);
        let posted = cursor + Duration::minutes(5);
        let api = api_with(
            vec![
                said(posted, "the last words"),
                event(cursor + Duration::minutes(13), "channel_archive"),
            ],
            true,
        );
        crate::source::content_net::tests::take_logged();

        let first = first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]);
        let ran = fetch_discovered(&first, &api)?;

        let index_lines = |logged: Vec<String>| {
            logged
                .into_iter()
                .filter(|line| line.contains("the archive index"))
                .collect::<Vec<_>>()
        };
        let logged = index_lines(crate::source::content_net::tests::take_logged());
        assert_eq!(logged.len(), 1, "{content}: {logged:?}");
        assert!(
            pointers(&ran).contains(&pointer(ARCHIVED, posted)),
            "{content}"
        );
        // The read wrote the file again, so the next fetch leaves the channel out, and logs
        // nothing about the index.
        let next = fetch_discovered(&next_fetch(&first, &ran, end + Duration::minutes(15)), &api)?;
        assert_eq!(hello_streams(&next), [LIVE], "{content}");
        assert_eq!(
            index_lines(crate::source::content_net::tests::take_logged()),
            Vec::<String>::new()
        );
    }
    Ok(())
}

#[test]
fn an_archived_channel_slack_cannot_find_is_logged_as_not_found() -> Result<()> {
    let root = scratch("archived-not-found")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let mut api = api_with(Vec::new(), true);
    api.history_errors
        .insert(ARCHIVED.to_owned(), "channel_not_found".to_owned());
    archive_lines();

    let first = first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]);
    let ran = fetch_discovered(&first, &api)?;

    assert_eq!(
        archive_lines(),
        [format!(
            "ctx fetch: source slack: Slack channel {ARCHIVED} is archived, and this fetch read it through the window end, as Slack answers channel_not_found for it (2026-12-15T02:00:00Z); later fetches leave it out"
        )]
    );
    let next = fetch_discovered(&next_fetch(&first, &ran, end + Duration::minutes(15)), &api)?;
    assert_eq!(hello_streams(&next), [LIVE]);
    Ok(())
}

#[test]
fn a_window_lost_after_a_not_found_read_does_not_keep_the_channel_read() -> Result<()> {
    // Slack answers channel_not_found once, and that fetch's window is not published, so the
    // cursor stays. Then Slack serves the history, whose archive is older than the window end
    // the not-found read recorded.
    let root = scratch("archived-lost-not-found")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let mut not_found = api_with(Vec::new(), true);
    not_found
        .history_errors
        .insert(ARCHIVED.to_owned(), "channel_not_found".to_owned());
    let first = first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]);
    fetch_discovered(&first, &not_found)?;

    let api = api_with(
        vec![
            said(cursor + Duration::minutes(5), "the last words"),
            event(cursor + Duration::minutes(13), "channel_archive"),
        ],
        true,
    );
    let unpublished = next_fetch(&first, &[], end + Duration::minutes(15));
    let runs = fetches(&unpublished, &api, 5)?;

    assert_eq!(history_reads(&api, ARCHIVED), 1);
    let last = runs.last().context("five fetches ran")?;
    assert_eq!(hello_streams(last), [LIVE]);
    Ok(())
}

#[test]
fn an_entry_later_than_the_archive_read_does_not_keep_the_channel_read() -> Result<()> {
    // The index holds a later archive time than the history shows, and the channel's cursor is
    // past the cursor it recorded.
    let root = scratch("archived-later-entry")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(10);
    std::fs::create_dir_all(root.join("state"))?;
    std::fs::write(
        archive_index_path(&root),
        json!({ARCHIVED: {
            "archived_at": "2026-12-15T01:45:00Z",
            "read_through": "2026-12-15T01:45:00Z",
        }})
        .to_string(),
    )?;
    let api = api_with(
        vec![
            said(end - Duration::minutes(40), "the last words"),
            event(end - Duration::minutes(30), "channel_archive"),
        ],
        true,
    );

    let runs = fetches(&first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]), &api, 5)?;

    assert_eq!(history_reads(&api, ARCHIVED), 1);
    let last = runs.last().context("five fetches ran")?;
    assert_eq!(hello_streams(last), [LIVE]);
    Ok(())
}

#[test]
fn an_index_the_fetch_cannot_open_is_not_written_over() -> Result<()> {
    let root = scratch("archived-index-unopened")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let api = api_with(
        vec![
            said(cursor + Duration::minutes(5), "the last words"),
            event(cursor + Duration::minutes(13), "channel_archive"),
        ],
        true,
    );
    let first = first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]);
    let ran = fetch_discovered(&first, &api)?;
    let recorded = std::fs::read_to_string(archive_index_path(&root))?;

    // For one fetch the file cannot be opened: something else stands at its path. The fetch
    // reads the channel once more, and neither fails nor writes the index.
    std::fs::rename(archive_index_path(&root), root.join("archives.aside"))?;
    std::fs::create_dir(archive_index_path(&root))?;
    let second = next_fetch(&first, &ran, end + Duration::minutes(15));
    let ran = fetch_discovered(&second, &api)?;
    assert_eq!(history_reads(&api, ARCHIVED), 2);
    assert!(
        std::fs::read_dir(archive_index_path(&root))?
            .next()
            .is_none(),
        "the fetch wrote into the path it could not read"
    );

    // Once it can be opened again, the file holds what it held before.
    std::fs::remove_dir(archive_index_path(&root))?;
    std::fs::rename(root.join("archives.aside"), archive_index_path(&root))?;
    assert_eq!(
        std::fs::read_to_string(archive_index_path(&root))?,
        recorded
    );
    let runs = fetches(
        &next_fetch(&second, &ran, end + Duration::minutes(30)),
        &api,
        3,
    )?;
    let last = runs.last().context("three fetches ran")?;
    assert_eq!(hello_streams(last), [LIVE]);
    Ok(())
}

#[test]
fn an_archive_undone_by_an_unarchive_is_not_recorded() -> Result<()> {
    // The read through the window end holds an archive and the unarchive after it; Slack lists
    // the channel as archived again, by an archive after the window end.
    let root = scratch("archived-undone")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::minutes(30);
    let api = api_with(
        vec![
            event(cursor + Duration::minutes(5), "channel_archive"),
            event(cursor + Duration::minutes(10), "channel_unarchive"),
            event(end + Duration::minutes(1), "channel_archive"),
        ],
        true,
    );

    fetch_discovered(&first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]), &api)?;

    // The archive the read found does not hold, so the read stands for the archive.
    assert_eq!(
        archive_index(&root)?,
        json!({ARCHIVED: {
            "archived_at": "2026-12-15T02:00:00Z",
            "read_through": "2026-12-15T02:00:00Z",
        }})
    );
    Ok(())
}

#[test]
fn a_long_archived_channel_logs_how_far_back_its_last_read_looked() -> Result<()> {
    // The archive is in the first seven-day slice; the last read, through the window end,
    // looks back `thread_poll_days` from its cursor and no further.
    let root = scratch("archived-long-ago")?;
    let end = at("2026-12-15T02:00:00Z")?;
    let cursor = end - Duration::days(45);
    let api = api_with(
        vec![event(cursor + Duration::hours(2), "channel_archive")],
        true,
    );
    archive_lines();

    fetches(&first_fetch(&root, end, cursor, &[LIVE, ARCHIVED]), &api, 7)?;

    assert_eq!(
        archive_lines(),
        [format!(
            "ctx fetch: source slack: Slack channel {ARCHIVED} is archived, and this fetch read it through the window end, as its history from 2026-11-12T02:00:00Z shows no archive event that still holds (2026-12-15T03:30:00Z); later fetches leave it out"
        )]
    );
    Ok(())
}
