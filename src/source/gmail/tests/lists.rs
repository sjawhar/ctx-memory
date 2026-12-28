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
        ExcludedLists::from_parts(&[], Some("{private.example-org.github.com")),
        ExcludedLists::from_parts(&["private.example-org}.github.com".to_owned()], None),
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
/// several, with `in:anywhere`, so a list's mail in the trash or spam counts too, names the
/// threads that hold the lists' mail, and every message of such a thread is withheld unread,
/// logged by its pointer, and named as seen by the cursor; the message of another thread is
/// stored once a search around its thread's dates finds no list's mail. Control: with no
/// list excluded, no such search is made, and the whole thread is stored.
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
            threads: BTreeMap::from([("dddddddddddddddd".to_owned(), vec![other.clone()])]),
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
            calls.push(format!("search {list_search} in:anywhere after:{after}"));
            calls.push("thread ids dddddddddddddddd".to_owned());
            calls.push(format!(
                "search {list_search} in:anywhere {{(after:{} before:{})}}",
                seconds("2026-10-24T17:30:00Z")?,
                seconds("2026-10-26T17:30:00Z")?
            ));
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

/// A candidate dated after the window end waits for the next fetch, even in a thread that holds
/// an excluded list's mail: here GitHub's notification, dated in the fetch's span, and a
/// person's direct reply to it, dated after the window end. The notification is withheld, and
/// the reply is neither withheld, read, stored nor named as seen. The next fetch, whose span
/// begins after the notification, finds it by the reply's thread and withholds the reply.
/// Control: when the thread's older mail is no list's, that fetch stores the reply.
#[test]
fn a_reply_in_a_thread_whose_list_mail_is_older_than_the_fetch_is_withheld() -> Result<()> {
    let notification = with(
        message("0000000000000a01", "2026-10-25T16:30:00Z", "CI failed")?,
        "sender",
        json!("notifications@github.com"),
    );
    let reply = message("0000000000000a02", "2026-10-25T18:30:00Z", "Looking at it")?;
    let searches = |from: &str| -> Result<[String; 2]> {
        let after = seconds(from)?;
        Ok([
            format!(
                "search -category:promotions -category:social after:{after} -list:{PRIVATE_LIST}"
            ),
            format!("search list:{PRIVATE_LIST} in:anywhere after:{after}"),
        ])
    };
    let mailbox = |list_found: Vec<Value>| -> Result<FakeGmailApi> {
        Ok(FakeGmailApi {
            found: vec![thread(THREAD, 2, &[&notification, &reply])],
            list_found,
            messages: by_id(&[notification.clone(), reply.clone()])?,
            threads: BTreeMap::from([(
                THREAD.to_owned(),
                vec![notification.clone(), reply.clone()],
            )]),
            ..FakeGmailApi::default()
        })
    };
    let config = json!({"exclude_list_ids": [PRIVATE_LIST]});
    let of_the_list = || vec![thread(THREAD, 2, &[&notification])];

    let api = mailbox(of_the_list())?;
    let mut request = fetch_request(Some("2026-10-25T17:00:00Z;"))?;
    request.config = config.clone();
    crate::source::content_net::tests::take_logged();
    let messages = run_fetch(&api, &request)?;
    let logged = crate::source::content_net::tests::take_logged();

    assert_eq!(pointers(&messages), [] as [String; 0]);
    assert_eq!(api.calls(), searches("2026-10-25T16:00:00Z")?);
    assert_eq!(logged, [withheld_for_its_list("0000000000000a01")]);
    let Some((StreamStatus::Ok, Some(cursor))) = stream_end(&messages) else {
        bail!("the fetch proposed no cursor: {messages:?}");
    };
    assert_eq!(cursor, "2026-10-25T18:00:00Z;");

    for (list_found, stored) in [(of_the_list(), false), (Vec::new(), true)] {
        let api = mailbox(list_found)?;
        let mut request = fetch_request(Some(&cursor))?;
        request.config = config.clone();
        request.window_end = time("2026-10-25T19:00:00Z")?;
        let messages = run_fetch(&api, &request)?;
        let logged = crate::source::content_net::tests::take_logged();

        let mut calls = searches("2026-10-25T17:00:00Z")?.to_vec();
        calls.push(format!("thread ids {THREAD}"));
        // The thread's two dates, 16:30 and 18:30, share a span.
        calls.push(format!(
            "search list:{PRIVATE_LIST} in:anywhere {{(after:{} before:{})}}",
            seconds("2026-10-24T16:30:00Z")?,
            seconds("2026-10-26T18:30:00Z")?
        ));
        if stored {
            calls.push("message 0000000000000a02 PLAIN_TEXT".to_owned());
            assert_eq!(pointers(&messages), ["gmail:0000000000000a02"]);
            assert_eq!(logged, [] as [String; 0]);
        } else {
            assert_eq!(pointers(&messages), [] as [String; 0]);
            assert_eq!(logged, [withheld_for_its_list("0000000000000a02")]);
        }
        assert_eq!(api.calls(), calls, "stored: {stored}");
        assert_eq!(
            stream_end(&messages),
            Some((
                StreamStatus::Ok,
                Some("2026-10-25T19:00:00Z;0000000000000a02".to_owned())
            )),
            "stored: {stored}"
        );
    }
    Ok(())
}

/// A resolve answers no mail of a thread that holds an excluded list's mail, as a fetch stores
/// none: neither GitHub's notification nor the reply to it, asked for by the thread or by the
/// message, each logged by its pointer. Control: a search that finds no list's mail there, and
/// a deployment that excludes no list, answer them, the second with no search.
#[test]
fn a_resolve_answers_no_mail_of_an_excluded_lists_thread() -> Result<()> {
    let [notification, reply, _] = list_thread()?;
    let both = ["gmail:0000000000000a01", "gmail:0000000000000a02"];
    let excluding = json!({"exclude_list_ids": [PRIVATE_LIST]});
    for (config, of_a_list, answered) in [
        (&excluding, true, false),
        (&excluding, false, true),
        (&json!({}), true, true),
    ] {
        let api = FakeGmailApi {
            list_found: if of_a_list {
                vec![thread(THREAD, 2, &[&notification])]
            } else {
                Vec::new()
            },
            messages: by_id(&[notification.clone(), reply.clone()])?,
            threads: BTreeMap::from([(
                THREAD.to_owned(),
                vec![notification.clone(), reply.clone()],
            )]),
            ..FakeGmailApi::default()
        };
        crate::source::content_net::tests::take_logged();
        let of_the_thread = run_resolve(&api, config, &[&format!("gmail:thread/{THREAD}")])?;
        let of_the_messages = run_resolve(&api, config, &both)?;
        let logged = crate::source::content_net::tests::take_logged();

        let case = format!("{config}, a list's mail there: {of_a_list}");
        let want: &[&str] = if answered { &both } else { &[] };
        assert_eq!(pointers(&of_the_thread), want, "{case}");
        assert_eq!(pointers(&of_the_messages), want, "{case}");
        if answered {
            assert_eq!(logged, [] as [String; 0], "{case}");
        } else {
            let each = ["0000000000000a01", "0000000000000a02"].map(withheld_for_its_list);
            assert_eq!(logged, [each.clone(), each].concat(), "{case}");
        }
        let searches = api
            .calls()
            .iter()
            .filter(|call| call.starts_with("search "))
            .count();
        assert_eq!(searches, if config == &excluding { 2 } else { 0 }, "{case}");
    }
    Ok(())
}

/// Gmail's search finds nothing, and says no error, for a query of too many terms, so a search
/// for the lists' mail names at most 20 lists and 15 spans, and as many searches as it takes
/// cover the rest: the list's mail is found whichever of them names it. Dates within a day of
/// each other share a span. The fetch's own search leaves out the first 20 lists, and the mail
/// of the others is withheld by its thread.
#[test]
fn a_long_thread_and_many_lists_are_searched_in_parts() -> Result<()> {
    let lists = (0..25)
        .map(|number| format!("list{number:02}.example.org"))
        .collect::<Vec<_>>();
    let reply = message("0000000000000b99", "2026-10-25T17:30:00Z", "Any news?")?;
    // Twenty messages, three days apart, each with another ten minutes after it.
    let older = (0..20)
        .flat_map(|number| [(number, 0), (number, 10)])
        .map(|(number, minutes)| {
            let at = time("2026-08-20T00:00:00Z")?
                + chrono::Duration::days(3 * number)
                + chrono::Duration::minutes(minutes);
            message(
                &format!("0000000000000{number:02}{}", minutes / 10),
                &at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "older",
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let mut whole = older.clone();
    whole.push(reply.clone());
    for of_the_list in [older.first(), older.last(), None] {
        let api = FakeGmailApi {
            found: vec![thread(THREAD, whole.len(), &[&reply])],
            list_found: of_the_list
                .map(|message| thread(THREAD, whole.len(), &[message]))
                .into_iter()
                .collect(),
            messages: by_id(std::slice::from_ref(&reply))?,
            threads: BTreeMap::from([(THREAD.to_owned(), whole.clone())]),
            ..FakeGmailApi::default()
        };
        let mut request = fetch_request(Some("2026-10-25T17:00:00Z;0000000000000199"))?;
        request.config = json!({"exclude_list_ids": lists});
        let messages = run_fetch(&api, &request)?;

        assert_eq!(pointers(&messages).is_empty(), of_the_list.is_some());
        let (searches, own): (Vec<_>, Vec<_>) = api
            .calls()
            .into_iter()
            .filter(|call| call.starts_with("search "))
            .partition(|call| call.starts_with("search {list:"));
        let [own] = own.as_slice() else {
            bail!("the fetch made one search of its own: {own:?}");
        };
        assert_eq!(own.matches("-list:").count(), 20, "{own}");
        // Two groups of lists, over the fetch's own span and over two parts of 21 spans.
        assert_eq!(searches.len(), 6, "{searches:#?}");
        for list in &lists {
            let naming = searches
                .iter()
                .filter(|search| search.contains(&format!("list:{list}")))
                .count();
            assert_eq!(naming, 3, "{list}: {searches:#?}");
        }
        for search in &searches {
            assert!(search.matches("list:").count() <= 20, "{search}");
            assert!(search.matches("before:").count() <= 15, "{search}");
        }
        let spans = searches
            .iter()
            .map(|search| search.matches("before:").count())
            .sum::<usize>();
        assert_eq!(spans, 2 * 21, "{searches:#?}");
    }
    Ok(())
}

/// Gmail searches by the time a message came, and gives the date its sender wrote, so list mail
/// is looked for around its date: mail that came after a slice's end though dated before it,
/// mail whose sender's clock ran ahead, and mail a moderator held for hours. In each case a
/// person's message in its thread is stored by neither the fetch nor a resolve. Control: with no
/// list's mail in the thread, both paths give that message.
#[test]
fn list_mail_that_came_at_another_time_than_its_date_still_marks_its_thread() -> Result<()> {
    for (case, person, listed, arrived) in [
        (
            "after the slice's end",
            "2026-10-07T17:00:00Z",
            "2026-10-08T16:59:30Z",
            "2026-10-08T17:01:00Z",
        ),
        (
            "its clock hours ahead",
            "2026-10-02T17:00:00Z",
            "2026-10-01T15:00:00Z",
            "2026-10-01T05:00:00Z",
        ),
        (
            "held for hours",
            "2026-10-02T17:00:00Z",
            "2026-10-01T10:00:00Z",
            "2026-10-01T15:30:00Z",
        ),
    ] {
        for of_a_list in [true, false] {
            let person = message("0000000000000c01", person, "Looking at it")?;
            let listed = message("0000000000000c02", listed, "CI failed")?;
            let api = FakeGmailApi {
                found: vec![thread(THREAD, 2, &[&listed, &person])],
                list_found: if of_a_list {
                    vec![thread(THREAD, 2, &[&listed])]
                } else {
                    Vec::new()
                },
                arrived: BTreeMap::from([("0000000000000c02".to_owned(), time(arrived)?)]),
                messages: by_id(&[person.clone(), listed.clone()])?,
                threads: BTreeMap::from([(
                    THREAD.to_owned(),
                    vec![listed.clone(), person.clone()],
                )]),
                ..FakeGmailApi::default()
            };
            // A slice of seven days, to 2026-10-08T17:00:00Z.
            let mut request = fetch_request(Some("2026-10-01T17:00:00Z;"))?;
            request.config = json!({"exclude_list_ids": [PRIVATE_LIST]});
            let fetched = pointers(&run_fetch(&api, &request)?);
            let resolved = pointers(&run_resolve(
                &api,
                &request.config,
                &["gmail:0000000000000c01"],
            )?);
            assert_eq!(
                fetched.contains(&"gmail:0000000000000c01".to_owned()),
                !of_a_list,
                "{case}: {fetched:?}"
            );
            assert_eq!(resolved.is_empty(), of_a_list, "{case}: {resolved:?}");
        }
    }
    Ok(())
}

/// Nothing says a thread holds no list's mail when Google names none of its messages, or one
/// without its date, so a new message of it is stored on no path. It is logged and recorded as
/// one whose thread could not be read, not as a list's mail. Control: with no list excluded, it
/// is stored and nothing is said.
#[test]
fn mail_of_a_thread_that_cannot_be_read_is_withheld_and_recorded() -> Result<()> {
    let id = "0000000000000d01";
    let new = message(id, "2026-10-25T17:30:00Z", "Any news?")?;
    let undated = without(
        message("0000000000000d00", "2026-10-25T10:00:00Z", "")?,
        "date",
    );
    let unread =
        format!(r#"{{"event":"withheld","reason":"thread-unread","pointer":"gmail:{id}"}}"#);
    for whole in [Vec::new(), vec![undated, new.clone()]] {
        for excluded in [true, false] {
            let api = FakeGmailApi {
                found: vec![thread(THREAD, 1, &[&new])],
                messages: by_id(std::slice::from_ref(&new))?,
                threads: BTreeMap::from([(THREAD.to_owned(), whole.clone())]),
                ..FakeGmailApi::default()
            };
            let mut request = fetch_request(Some("2026-10-25T17:00:00Z;"))?;
            if excluded {
                request.config = json!({"exclude_list_ids": [PRIVATE_LIST]});
            }
            crate::source::content_net::tests::take_logged();
            let messages = run_fetch(&api, &request)?;
            let resolved = run_resolve(&api, &request.config, &[&format!("gmail:{id}")])?;
            let logged = crate::source::content_net::tests::take_logged();
            assert_eq!(pointers(&messages).is_empty(), excluded);
            assert_eq!(pointers(&resolved).is_empty(), excluded);
            if excluded {
                assert_eq!(logged, [unread.clone(), unread.clone()]);
                assert_eq!(
                    warnings(&messages),
                    [
                        format!("Gmail message {id} was withheld: exclusions set; its thread's messages or their dates unread, so not checked for a list's mail"),
                        "1 message(s) were withheld because an exclusion could not be checked: 1 for their threads and 0 for their headers, whose raw text Google refused for 0; a warning names each, for a resolve to take once it can be checked".to_owned(),
                    ]
                );
            } else {
                assert_eq!(logged, [] as [String; 0]);
                assert_eq!(warnings(&messages), [] as [String; 0]);
            }
        }
    }
    Ok(())
}

/// A thread deleted since the search found it has no message to ask the lists of, which stops
/// nothing; any other error of the call stops the fetch.
#[test]
fn a_thread_that_is_gone_is_told_from_a_failed_call() -> Result<()> {
    use crate::api::google::fake_google::{FakeGoogle, McpReply, McpRoute};
    use crate::api::google::{Mcp, Product, Usage};

    for (code, status, gone) in [(404, "NOT_FOUND", true), (403, "PERMISSION_DENIED", false)] {
        let reply = McpReply::ToolError {
            text: status.to_owned(),
            google_error: Some(json!({"code": code, "status": status, "message": status})),
        };
        let server = FakeGoogle::start_mcp(vec![McpRoute::new("gmail", "get_thread", reply)])?;
        let dir = tempfile::tempdir()?;
        let api = McpGmailApi::new(Mcp::for_test(
            Product::Gmail,
            server.base(),
            "ya29.test",
            "0123456789ab",
            Usage::new(dir.path().to_path_buf(), "gmail".to_owned()),
            || DateTime::from_timestamp(1_792_951_200, 0).unwrap_or_default(),
        ));
        let want = gone.then(Vec::<Value>::new);
        assert_eq!(api.thread_ids(THREAD).ok(), want, "{status}");
    }
    Ok(())
}
