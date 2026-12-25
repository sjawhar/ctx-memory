//! Mail the deployment withholds by its mailing list.

use super::fixtures::*;

/// The List-ID GitHub gives a private repository's notification mail, `<repo>.<owner>.github.com`
/// (docs.github.com/en/subscriptions-and-notifications/reference/email-notification-headers,
/// read 2026-11-21: `OWNER/REPOSITORY <REPOSITORY.OWNER.github.com>`).
const PRIVATE_LIST: &str = "private.example-org.github.com";
/// Another list the tests exclude beside [`PRIVATE_LIST`].
const OTHER_LIST: &str = "other.example-org.github.com";

/// The thread [`THREAD`] of GitHub's notification mail of [`PRIVATE_LIST`]: the notification,
/// which carries the list's `List-Id`, and a person's direct reply to it, which does not, so the
/// `-list:` term of a fetch's search leaves out the first alone; and a message of another
/// thread.
fn list_thread() -> Result<[Value; 3]> {
    let notification = with(
        message("0000000000000a01", "2026-10-25T17:10:00.250Z", "CI failed")?,
        "sender",
        json!("notifications@github.com"),
    );
    let reply = message("0000000000000a02", "2026-10-25T17:20:00Z", "Looking at it")?;
    let other = with(
        message("0000000000000a03", "2026-10-25T17:30:00Z", "Lunch")?,
        "threadId",
        json!("dddddddddddddddd"),
    );
    Ok([notification, reply, other])
}

/// The line the content net logs for message `id`, withheld for its thread's list.
fn withheld_for_its_list(id: &str) -> String {
    format!(r#"{{"event":"withheld","reason":"private-list-id","pointer":"gmail:{id}"}}"#)
}

/// The eligibility rule's key is the source's own, so a tree that sets it loads; the rule
/// itself reads the value ([`crate::eligibility`]).
#[test]
fn the_notification_rule_key_parses() {
    for rule in ["all", "eligible-only"] {
        assert!(
            parse_config(&json!({"github_notification_rule": rule})).is_ok(),
            "{rule}"
        );
    }
    assert!(parse_config(&json!({"github_notification_rule": "some"})).is_err());
}

/// Gmail's MCP tools give no `List-Id`, so a fetch's search leaves each excluded list's mail out
/// with a `-list:` term, the List-ID lowercased, after the configured query and the time; a
/// configured query of its own comes first. Control: with no list excluded, the search has no
/// such term.
#[test]
fn an_excluded_list_is_left_out_of_the_search() -> Result<()> {
    let after = seconds("2026-10-25T16:00:00Z")?;
    for (config, query) in [
        (
            json!({"exclude_list_ids": ["Private.Example-Org.github.com", "other.example-org.github.com"]}),
            format!(
                "-category:promotions -category:social after:{after} -list:other.example-org.github.com -list:{PRIVATE_LIST}"
            ),
        ),
        (
            json!({"query": "in:inbox", "exclude_list_ids": [PRIVATE_LIST]}),
            format!("in:inbox after:{after} -list:{PRIVATE_LIST}"),
        ),
        (
            json!({}),
            format!("-category:promotions -category:social after:{after}"),
        ),
    ] {
        let api = FakeGmailApi::default();
        let mut request = fetch_request(Some("2026-10-25T17:00:00Z;"))?;
        request.config = config;
        let messages = run_fetch(&api, &request)?;
        assert!(
            matches!(stream_end(&messages), Some((StreamStatus::Ok, Some(_)))),
            "{messages:?}"
        );
        assert_eq!(api.calls(), [format!("search {query}")]);
    }
    Ok(())
}

/// `CTX_GMAIL_EXCLUDE_LIST_IDS` adds List-IDs to the configuration's, so neither list takes a
/// list off the other, and an entry that is not an id alone is an error rather than one that
/// matches nothing.
#[test]
fn the_environment_adds_list_ids_to_the_configurations() -> Result<()> {
    let configured = vec!["Private.Example-Org.github.com".to_owned()];
    let both = ExcludedLists::from_parts(
        &configured,
        Some(" other.example-org.github.com ,, private.example-org.github.com"),
    )?;
    assert_eq!(
        both.terms().collect::<Vec<_>>(),
        [
            "-list:other.example-org.github.com",
            "-list:private.example-org.github.com"
        ]
    );
    let configured_alone = ExcludedLists::from_parts(&configured, None)?;
    assert_eq!(
        configured_alone.terms().collect::<Vec<_>>(),
        ["-list:private.example-org.github.com"]
    );
    assert_eq!(
        ExcludedLists::from_parts(&[], Some(""))?,
        ExcludedLists::default()
    );
    for refused in [
        ExcludedLists::from_parts(&[" ".to_owned()], None),
        ExcludedLists::from_parts(
            &[],
            Some("example-org/private <private.example-org.github.com>"),
        ),
        ExcludedLists::from_parts(&["<private.example-org.github.com>".to_owned()], None),
        ExcludedLists::from_parts(&[], Some("private.example-org.github.com;")),
        ExcludedLists::from_parts(&[], Some("private..example-org.github.com")),
        ExcludedLists::from_parts(&[], Some("not-a-list-id")),
        ExcludedLists::from_parts(&[], Some(".example-org.github.com")),
    ] {
        assert!(refused.is_err(), "{refused:?}");
    }
    Ok(())
}

/// A List-ID is at most 255 octets (RFC 2919 §2): one of 255 is taken, one of 256 is refused.
#[test]
fn a_list_id_longer_than_255_octets_is_refused() {
    let id = |length: usize| format!("{}.github.com", "a".repeat(length - ".github.com".len()));
    assert!(ExcludedLists::from_parts(&[id(255)], None).is_ok());
    assert!(ExcludedLists::from_parts(&[id(256)], None).is_err());
}

/// A thread the fetch's search finds can hold an excluded list's mail beside the message the
/// search matched, which the `-list:` terms leave out alone: here GitHub's notification and a
/// person's direct reply to it. While a list is excluded and mail is left to read, one more
/// search over the fetch's span, `list:<id>` for one list and `{list:<id> list:<id>}` for
/// several, names the threads that hold the lists' mail, and every message of such a thread is
/// withheld unread, logged by its pointer, and named as seen by the cursor; the message of
/// another thread is stored. Control: with no list excluded, no such search is made, and the
/// whole thread is stored.
#[test]
fn a_fetch_withholds_every_message_of_a_thread_that_holds_an_excluded_lists_mail() -> Result<()> {
    let [notification, reply, other] = list_thread()?;
    let after = seconds("2026-10-25T16:00:00Z")?;
    let ids = ["0000000000000a01", "0000000000000a02", "0000000000000a03"];
    for (lists, list_search) in [
        (vec![PRIVATE_LIST], Some(format!("list:{PRIVATE_LIST}"))),
        (
            vec![OTHER_LIST, PRIVATE_LIST],
            Some(format!("{{list:{OTHER_LIST} list:{PRIVATE_LIST}}}")),
        ),
        (vec![], None),
    ] {
        let api = FakeGmailApi {
            found: vec![
                thread(THREAD, 2, &[&notification, &reply]),
                thread("dddddddddddddddd", 1, &[&other]),
            ],
            list_found: vec![thread(THREAD, 2, &[&notification])],
            messages: by_id(&[notification.clone(), reply.clone(), other.clone()])?,
            ..FakeGmailApi::default()
        };
        let mut request = fetch_request(Some("2026-10-25T17:00:00Z;"))?;
        request.config = json!({"exclude_list_ids": lists});
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api, &request)?;
        let logged = crate::source::content_net::tests::take_logged();

        let mut main = format!("search -category:promotions -category:social after:{after}");
        for id in &lists {
            main.push_str(" -list:");
            main.push_str(id);
        }
        let mut calls = vec![main];
        let stored: &[&str] = if let Some(list_search) = &list_search {
            calls.push(format!("search {list_search} after:{after}"));
            &["0000000000000a03"]
        } else {
            &ids
        };
        calls.extend(stored.iter().map(|id| format!("message {id} PLAIN_TEXT")));
        assert_eq!(api.calls(), calls, "{lists:?}");
        assert_eq!(
            pointers(&messages),
            stored
                .iter()
                .map(|id| format!("gmail:{id}"))
                .collect::<Vec<_>>(),
            "{lists:?}"
        );
        assert_eq!(
            stream_end(&messages),
            Some((
                StreamStatus::Ok,
                Some(format!("2026-10-25T18:00:00Z;{}", ids.join(",")))
            )),
            "{lists:?}"
        );
        let withheld = if list_search.is_some() {
            vec![
                withheld_for_its_list("0000000000000a01"),
                withheld_for_its_list("0000000000000a02"),
            ]
        } else {
            Vec::new()
        };
        assert_eq!(logged, withheld, "{lists:?}");
    }
    Ok(())
}

/// With nothing new, a fetch that excludes a list makes its one search alone: messages the
/// cursor names, one dated before the overlap and one its labels drop unread leave no mail to
/// read, so no search for the lists' threads is made.
#[test]
fn a_fetch_with_nothing_new_makes_no_search_for_the_lists_threads() -> Result<()> {
    let [notification, reply, _] = list_thread()?;
    let older = message("0000000000000a04", "2026-10-25T15:00:00Z", "older")?;
    let promotion = with(
        message("0000000000000a05", "2026-10-25T17:40:00Z", "sale")?,
        "labelIds",
        json!(["CATEGORY_PROMOTIONS"]),
    );
    let api = FakeGmailApi {
        found: vec![
            thread(THREAD, 2, &[&notification, &reply]),
            thread("dddddddddddddddd", 2, &[&older, &promotion]),
        ],
        list_found: vec![thread(THREAD, 2, &[&notification])],
        ..FakeGmailApi::default()
    };
    let mut request = fetch_request(Some(
        "2026-10-25T17:45:00Z;0000000000000a01,0000000000000a02",
    ))?;
    request.config = json!({"exclude_list_ids": [PRIVATE_LIST]});
    let messages = run_fetch(&api, &request)?;

    assert_eq!(pointers(&messages), [] as [String; 0]);
    assert_eq!(
        api.calls(),
        [format!(
            "search -category:promotions -category:social after:{} -list:{PRIVATE_LIST}",
            seconds("2026-10-25T16:45:00Z")?
        )]
    );
    assert_eq!(
        stream_end(&messages),
        Some((
            StreamStatus::Ok,
            Some(
                "2026-10-25T18:00:00Z;0000000000000a01,0000000000000a02,0000000000000a05"
                    .to_owned()
            )
        ))
    );
    Ok(())
}

/// A resolve withholds every message of a thread that holds an excluded list's mail too. One
/// more search, for the lists' mail over the span of the messages the pointer names, from a
/// second before the earliest to a second after the latest (of a message alone, its own
/// second), names the thread, so a resolve of the thread answers neither message and a resolve
/// of the list's message answers nothing; each is logged by its pointer. Control: when that
/// search names no thread, both resolves answer, and with no list excluded no such search is
/// made.
#[test]
fn a_resolve_withholds_a_thread_that_holds_an_excluded_lists_mail() -> Result<()> {
    let [notification, reply, _] = list_thread()?;
    let span = |from: &str, to: &str| -> Result<String> {
        Ok(format!(
            "search list:{PRIVATE_LIST} after:{} before:{}",
            seconds(from)?,
            seconds(to)?
        ))
    };
    let of_thread = span("2026-10-25T17:09:59Z", "2026-10-25T17:20:01Z")?;
    let of_message = span("2026-10-25T17:09:59Z", "2026-10-25T17:10:01Z")?;
    let excluded = json!({"exclude_list_ids": [PRIVATE_LIST]});
    let found = vec![thread(THREAD, 2, &[&notification])];
    for (case, config, list_found, answered) in [
        ("found", &excluded, found.clone(), false),
        ("not found", &excluded, Vec::new(), true),
        ("no list", &json!({}), found, true),
    ] {
        let api = FakeGmailApi {
            list_found,
            messages: by_id(std::slice::from_ref(&notification))?,
            threads: BTreeMap::from([(
                THREAD.to_owned(),
                vec![notification.clone(), reply.clone()],
            )]),
            ..FakeGmailApi::default()
        };
        crate::source::content_net::tests::take_logged();
        let of_the_thread = run_resolve(&api, config, &[&format!("gmail:thread/{THREAD}")])?;
        let of_the_message = run_resolve(&api, config, &["gmail:0000000000000a01"])?;
        let logged = crate::source::content_net::tests::take_logged();

        let searched = config.get("exclude_list_ids").is_some();
        let mut calls = vec![format!("thread {THREAD}")];
        calls.extend(searched.then(|| of_thread.clone()));
        calls.push("message 0000000000000a01 PLAIN_TEXT".to_owned());
        calls.extend(searched.then(|| of_message.clone()));
        assert_eq!(api.calls(), calls, "{case}");
        if answered {
            assert_eq!(
                pointers(&of_the_thread),
                ["gmail:0000000000000a01", "gmail:0000000000000a02"],
                "{case}"
            );
            assert_eq!(
                pointers(&of_the_message),
                ["gmail:0000000000000a01"],
                "{case}"
            );
            assert_eq!(logged, [] as [String; 0], "{case}");
        } else {
            assert_eq!(pointers(&of_the_thread), [] as [String; 0], "{case}");
            assert_eq!(pointers(&of_the_message), [] as [String; 0], "{case}");
            assert_eq!(
                logged,
                [
                    withheld_for_its_list("0000000000000a01"),
                    withheld_for_its_list("0000000000000a02"),
                    withheld_for_its_list("0000000000000a01"),
                ],
                "{case}"
            );
        }
    }
    Ok(())
}
