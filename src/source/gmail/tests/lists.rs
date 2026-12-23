//! Mail the deployment withholds by its mailing list.

use super::fixtures::*;

/// The List-ID GitHub gives a private repository's notification mail, `<repo>.<owner>.github.com`
/// (docs.github.com/en/subscriptions-and-notifications/reference/email-notification-headers,
/// read 2026-11-21: `OWNER/REPOSITORY <REPOSITORY.OWNER.github.com>`).
const PRIVATE_LIST: &str = "private.example-org.github.com";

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
