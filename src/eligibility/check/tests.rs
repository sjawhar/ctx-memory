//! Tests of C1's named checks.

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::{judge, mentions_person, Check, Expectations, Outcome, RequestLine, Row};
use crate::config::TreeConfig;
use crate::eligibility::report::MessageReport;
use crate::eligibility::tests::MAIL_WITH_ITS_OWN_SCHEME;
use crate::eligibility::{AuthorKind, Eligibility, People, PersonRule, Reason};
use crate::record::Record;
use crate::source::github::{RequestTo, RequestVerdict, Wait, Why};

fn row(pointer: &str, author: &str, text: &str, reason: Reason) -> Row {
    let kind = if author.ends_with("[bot]") {
        AuthorKind::Bot
    } else {
        AuthorKind::Person
    };
    Row {
        report: MessageReport {
            pointer: pointer.to_owned(),
            ts: DateTime::<Utc>::UNIX_EPOCH,
            verdict: reason.decision(),
            reason,
            author: Some(author.to_owned()),
            author_kind: kind,
            label: None,
        },
        record: Record {
            pointer: pointer.to_owned(),
            stream: String::new(),
            ts: DateTime::<Utc>::UNIX_EPOCH,
            label: None,
            author: Some(author.to_owned()),
            author_id: None,
            thread: None,
            title: None,
            url: None,
            text: text.to_owned(),
            aliases: Vec::new(),
            context: false,
            raw: Value::Null,
        },
        notification_mail: false,
    }
}

fn people() -> Result<People> {
    People::new("example-person", &[])
}

/// GitHub's notification mail as the Gmail source stores it, judged `reason`: from `sender`
/// for `reasons`, each header left out when `None`; a mail without `reasons` is not GitHub's,
/// as the rule judges it.
fn mail_row(sender: Option<&str>, reasons: Option<&str>, text: &str, reason: Reason) -> Row {
    let pointer = "gmail:aaaaaaaaaaaaaaaa";
    let mut item = row(pointer, "GitHub <notifications@github.com>", text, reason);
    let headers: Vec<Value> = [("X-GitHub-Reason", reasons), ("X-GitHub-Sender", sender)]
        .into_iter()
        .filter_map(|(name, value)| Some(json!({"name": name, "value": value?})))
        .collect();
    item.record.raw = json!({"id": "aaaaaaaaaaaaaaaa", "payload": {"headers": headers}});
    item.notification_mail = reasons.is_some();
    item
}

/// The texts of `report`'s findings of `check`.
fn findings(report: &super::CheckReport, check: Check) -> Vec<&str> {
    report
        .findings
        .iter()
        .filter(|finding| finding.check == check)
        .map(|finding| finding.text.as_str())
        .collect()
}

/// The check judges as GitHub's notification mail the rows the rule judges so, whatever their
/// scheme: a Gmail source may name its own.
#[test]
fn a_notification_mail_is_judged_as_mail_whatever_its_scheme() -> Result<()> {
    let mut item = mail_row(
        Some("example-reviewer[bot]"),
        Some("mention; review_requested"),
        "a review comment",
        Reason::NamesPerson,
    );
    "workmail:aaaaaaaaaaaaaaaa".clone_into(&mut item.report.pointer);
    "workmail:aaaaaaaaaaaaaaaa".clone_into(&mut item.record.pointer);
    let report = judge(&[item], &people()?, &Expectations::default());
    assert_eq!(
        findings(&report, Check::BotsKeptOnlyForThePerson),
        ["kept workmail:aaaaaaaaaaaaaaaa as names-person"],
        "{report:?}"
    );
    Ok(())
}

/// `check` builds each row with `Row::new`, which asks the rule whether it judges the record as
/// GitHub's notification mail: under a Gmail source that names its own scheme the row is marked,
/// and the same record under `gmail:`, which no Gmail rule covers in that tree, is not.
#[test]
fn a_row_is_marked_as_mail_under_the_scheme_the_rule_covers() -> Result<()> {
    let config: TreeConfig = toml::from_str(MAIL_WITH_ITS_OWN_SCHEME)?;
    let eligibility = Eligibility::configured(&config)?;
    for (pointer, marked) in [
        ("workmail:aaaaaaaaaaaaaaaa", true),
        ("gmail:aaaaaaaaaaaaaaaa", false),
    ] {
        let Row {
            mut report,
            mut record,
            ..
        } = mail_row(
            Some("example-reviewer[bot]"),
            Some("mention; review_requested"),
            "a review comment",
            Reason::NamesPerson,
        );
        pointer.clone_into(&mut report.pointer);
        pointer.clone_into(&mut record.pointer);
        assert_eq!(
            Row::new(report, record, &eligibility).notification_mail,
            marked,
            "{pointer}"
        );
    }
    Ok(())
}

/// The counts say how many rows the check judged as GitHub's notification mail, and say 0 when
/// it judged none, so a reader can tell a check that saw mail from one that saw none.
#[test]
fn the_counts_say_how_many_rows_were_judged_as_mail() -> Result<()> {
    let github = row(
        "github:example-org/tasks#7/comment/11",
        "ada",
        "fine",
        Reason::Person,
    );
    let report = judge(&[github], &people()?, &Expectations::default());
    assert_eq!(
        report.counts.get("rows notification-mail"),
        Some(&0),
        "{report:?}"
    );
    let mail = mail_row(
        Some("ada"),
        Some("comment"),
        "a reply",
        Reason::ThreadInvolvesPerson,
    );
    let report = judge(&[mail], &people()?, &Expectations::default());
    assert_eq!(
        report.counts.get("rows notification-mail"),
        Some(&1),
        "{report:?}"
    );
    Ok(())
}

/// A notification mail is judged by its text alone, as the rule judges it: its Subject carries
/// the issue's title, not words of the mail, and the GitHub source gives a comment no title.
#[test]
fn a_notification_mail_is_judged_by_its_text_not_its_subject() -> Result<()> {
    let subject = "Re: [example-org/tools] Ask @example-person about the crash (Issue #12)";
    let bot = Some("example-reviewer[bot]");
    let mut dropped = mail_row(
        bot,
        Some("comment"),
        "lint passed",
        Reason::NotificationNotForPerson,
    );
    dropped.record.title = Some(subject.to_owned());
    let report = judge(&[dropped], &people()?, &Expectations::default());
    assert_eq!(
        findings(&report, Check::MentionsKept),
        Vec::<&str>::new(),
        "{report:?}"
    );
    let mut kept = mail_row(bot, Some("comment"), "lint passed", Reason::NamesPerson);
    kept.record.title = Some(subject.to_owned());
    let report = judge(&[kept], &people()?, &Expectations::default());
    assert_eq!(
        findings(&report, Check::BotsKeptOnlyForThePerson),
        ["kept gmail:aaaaaaaaaaaaaaaa as names-person"],
        "{report:?}"
    );
    Ok(())
}

/// A kept GitHub notification mail that no person sent is reported unless its text names
/// the person, whatever reason the rule gave: a rule that read the thread's `mention` as this
/// mail's kept a bot's review comment as `names-person`.
#[test]
fn a_kept_notification_mail_no_person_sent_must_name_the_person() -> Result<()> {
    let with_agents = People::new("example-person", &["*-agent".to_owned()])?;
    let bot = Some("example-reviewer[bot]");
    let reported = "kept gmail:aaaaaaaaaaaaaaaa as";
    for (item, expected) in [
        (
            mail_row(
                bot,
                Some("mention; review_requested"),
                "a review comment",
                Reason::NamesPerson,
            ),
            Some("names-person"),
        ),
        (
            mail_row(
                Some("example-agent"),
                Some("comment"),
                "a status update",
                Reason::ThreadInvolvesPerson,
            ),
            Some("thread-involves-person"),
        ),
        (
            mail_row(
                None,
                Some("author"),
                "Closed as completed.",
                Reason::ThreadInvolvesPerson,
            ),
            Some("thread-involves-person"),
        ),
        (
            mail_row(
                bot,
                Some("mention"),
                "@example-person please look",
                Reason::NamesPerson,
            ),
            None,
        ),
        (
            mail_row(
                Some("ada"),
                Some("comment; author"),
                "a reply",
                Reason::ThreadInvolvesPerson,
            ),
            None,
        ),
        (
            mail_row(
                bot,
                Some("mention"),
                "a review comment",
                Reason::NotificationNotForPerson,
            ),
            None,
        ),
        (mail_row(None, None, "lunch?", Reason::NotRuled), None),
    ] {
        let report = judge(&[item], &with_agents, &Expectations::default());
        let found = findings(&report, Check::BotsKeptOnlyForThePerson);
        let wanted: Vec<String> = expected
            .map(|reason| format!("{reported} {reason}"))
            .into_iter()
            .collect();
        assert_eq!(found, wanted, "{report:?}");
    }
    Ok(())
}

/// The rule's mention pattern and the check's second reading of it agree, and both fold case in
/// ASCII alone, as GitHub's logins are ASCII: `ſ` (U+017F) is not `s`, and a character outside
/// ASCII is no part of a login, so it bounds a mention.
#[test]
fn the_rule_and_the_check_read_a_mention_alike() -> Result<()> {
    let people = people()?;
    let wrong: Vec<String> = [
        ("@example-person, please", true),
        ("@EXAMPLE-PERSON please look", true),
        ("@example-perſon please look", false),
        ("x@example-person.com", false),
        ("@example-person-agent", false),
        ("ſ@example-person", true),
        ("@example-personſ", true),
        ("@example-person\u{212A}", true),
    ]
    .into_iter()
    .filter_map(|(text, names)| {
        let read = (
            people.names_person(text),
            mentions_person(text, people.person()),
        );
        (read != (names, names)).then(|| format!("{text:?}: (rule, check) {read:?}, want {names}"))
    })
    .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// A dropped GitHub notification mail whose text names the person is reported, whoever sent
/// it.
#[test]
fn a_dropped_notification_mail_that_names_the_person_fails_mentions_kept() -> Result<()> {
    for (sender, text, reported) in [
        (Some("ada"), "@example-person what do you think?", true),
        (
            Some("example-reviewer[bot]"),
            "@example-person please look",
            true,
        ),
        (Some("ada"), "a comment for everyone", false),
    ] {
        let item = mail_row(
            sender,
            Some("subscribed"),
            text,
            Reason::NotificationNotForPerson,
        );
        let report = judge(&[item], &people()?, &Expectations::default());
        let wanted = if reported {
            vec!["dropped gmail:aaaaaaaaaaaaaaaa"]
        } else {
            Vec::new()
        };
        assert_eq!(findings(&report, Check::MentionsKept), wanted, "{report:?}");
    }
    Ok(())
}

#[test]
fn mentions_person_takes_only_a_whole_login() {
    assert!(mentions_person("@Example-Person, please", "example-person"));
    assert!(mentions_person("(@example-person)", "example-person"));
    for text in [
        "@example-person-agent",
        "x@example-person.com",
        "example-person",
    ] {
        assert!(!mentions_person(text, "example-person"), "{text}");
    }
}

#[test]
fn judge_finds_a_dropped_mention() -> Result<()> {
    let rows = [
        row(
            "github:example-org/tasks#7/comment/11",
            "ada",
            "fine",
            Reason::Person,
        ),
        row(
            "github:example-org/tasks#7/comment/12",
            "example-reviewer[bot]",
            "@example-person please look",
            Reason::Bot,
        ),
    ];
    let report = judge(&rows, &people()?, &Expectations::default());
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report
        .findings
        .iter()
        .any(|finding| finding.check == Check::MentionsKept
            && finding.text == "dropped github:example-org/tasks#7/comment/12"));
    Ok(())
}

#[test]
fn judge_finds_a_dropped_mention_by_an_agent() -> Result<()> {
    let with_agents = People::new("example-person", &["*-agent".to_owned()])?;
    let mut agent = row(
        "github:example-org/tasks#7/comment/14",
        "example-agent",
        "@example-person please look",
        Reason::Agent,
    );
    agent.report.author_kind = AuthorKind::Agent;
    let report = judge(&[agent], &with_agents, &Expectations::default());
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.check == Check::MentionsKept
                && finding.text == "dropped github:example-org/tasks#7/comment/14"),
        "{report:?}"
    );
    // Control: the same login with no agent pattern is a person, whose dropped mention is
    // no concern of this check.
    let person = row(
        "github:example-org/tasks#7/comment/14",
        "example-agent",
        "@example-person please look",
        Reason::Agent,
    );
    let report = judge(&[person], &people()?, &Expectations::default());
    assert!(
        report
            .findings
            .iter()
            .all(|finding| finding.check != Check::MentionsKept),
        "{report:?}"
    );
    Ok(())
}

#[test]
fn judge_finds_a_ready_record_for_a_waiting_request() -> Result<()> {
    let rows = [row(
        "github:example-org/tasks#60/review-request/1796534880",
        "example-implementer[bot]",
        "Ready",
        Reason::ReviewRequestReady,
    )];
    let expectations = Expectations {
        requests: Some(vec![RequestLine {
            item: "github:example-org/tasks#60".into(),
            to: RequestTo::Person,
            verdict: RequestVerdict::Waiting,
            why: Why::Waiting(Wait::UnreviewedHead),
            checks: Vec::new(),
        }]),
        ..Expectations::default()
    };
    let report = judge(&rows, &people()?, &expectations);
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report
        .findings
        .iter()
        .any(|finding| finding.check == Check::RequestsNotStored));
    Ok(())
}

#[test]
fn judge_is_unknown_with_no_rows() -> Result<()> {
    let report = judge(&[], &people()?, &Expectations::default());
    assert!(matches!(report.outcome, Outcome::Unknown(_)));
    let rows = [row(
        "github:example-org/tasks#7/comment/11",
        "ada",
        "fine",
        Reason::Person,
    )];
    let empty_log = Expectations {
        requests: Some(Vec::new()),
        ..Expectations::default()
    };
    assert!(matches!(
        judge(&rows, &people()?, &empty_log).outcome,
        Outcome::Unknown(_)
    ));
    Ok(())
}
#[test]
fn a_kept_commit_is_detected_independently_of_the_classifiers_reason() -> Result<()> {
    for pointer in [
        "github:example-org/tasks@d56570d",
        "github:example-org/tasks#7/comment/1",
    ] {
        let mut item = row(pointer, "ada", "change", Reason::Person);
        if pointer.contains('#') {
            item.record.label = Some("commit".to_owned());
        }
        let report = judge(&[item], &people()?, &Expectations::default());
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.check == Check::NoCommitKept),
            "{report:?}"
        );
    }
    Ok(())
}

#[test]
fn a_bot_commit_mention_is_not_a_message_that_must_be_kept() -> Result<()> {
    let item = row(
        "github:example-org/tasks@d56570d",
        "example-reviewer[bot]",
        "@example-person fix",
        Reason::Commit,
    );
    assert_eq!(
        judge(&[item], &people()?, &Expectations::default()).outcome,
        Outcome::Passed
    );
    Ok(())
}

#[test]
fn a_kept_bot_without_a_person_reason_fails_the_control() -> Result<()> {
    let mut item = row(
        "github:example-org/tasks#7/comment/1",
        "example-reviewer[bot]",
        "lint passed",
        Reason::Person,
    );
    item.report.author_kind = AuthorKind::Person;
    let report = judge(&[item], &people()?, &Expectations::default());
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.check == Check::BotsKeptOnlyForThePerson),
        "{report:?}"
    );
    Ok(())
}

/// A rule that read a signed comment as the person's own kept it for nothing that needs them, and
/// one that dropped a signed comment that names them lost it: the check reports both, whatever
/// author the report names. Only GitHub's text is signed, so a Slack message with the same last
/// line is still a person's.
#[test]
fn a_signed_comment_is_checked_as_an_agent_s() -> Result<()> {
    let signed = PersonRule {
        person_login: "example-person".to_owned(),
        agent_signatures: vec!["-- an agent".to_owned()],
        ..PersonRule::default()
    }
    .people()?;
    let comment = |text: &str, reason| {
        row(
            "github:example-org/tasks#7/comment/1",
            "example-person",
            text,
            reason,
        )
    };
    for (text, reason, check) in [
        (
            "Approved.\n-- an agent",
            Reason::Person,
            Check::BotsKeptOnlyForThePerson,
        ),
        (
            "@example-person please look.\n-- an agent",
            Reason::Agent,
            Check::MentionsKept,
        ),
    ] {
        let report = judge(&[comment(text, reason)], &signed, &Expectations::default());
        let found: Vec<Check> = report
            .findings
            .iter()
            .map(|finding| finding.check)
            .collect();
        assert_eq!(found, vec![check], "{text:?}");
    }
    let slack = row(
        "slack:C0EXAMPLE01/1792951800.000100",
        "Ada Lovelace",
        "Deployed.\n-- an agent",
        Reason::NotRuled,
    );
    for item in [comment("Approved.", Reason::Person), slack] {
        let report = judge(&[item], &signed, &Expectations::default());
        assert_eq!(report.outcome, Outcome::Passed, "{report:?}");
    }
    Ok(())
}

#[test]
fn raw_team_and_unreviewed_ready_records_fail_without_request_logs() -> Result<()> {
    let valid = serde_json::json!({
        "kind":"ready","requested":"example-person","as_code_owner":true,
        "code_owner_required":true,"head":"new",
        "review_requests":[{"reviewer":"example-person","team":false,"as_code_owner":true}],
        "reviews":[{"author":"example-reviewer[bot]","state":"APPROVED","commit":"new"}]
    });
    let mut team = valid.clone();
    *team.get_mut("review_requests").context("requests")? =
        serde_json::json!([{"reviewer":"research","team":true,"as_code_owner":true}]);
    let mut old = valid.clone();
    *old.pointer_mut("/reviews/0/commit")
        .context("review commit")? = serde_json::json!("old");
    let mut anonymous = valid.clone();
    anonymous
        .pointer_mut("/reviews/0")
        .and_then(serde_json::Value::as_object_mut)
        .context("anonymous review")?
        .remove("author");
    for (raw, expected) in [
        (valid, None),
        (team, Some("team-request")),
        (old, Some("unreviewed-head")),
        (anonymous, Some("unreviewed-head")),
    ] {
        let mut item = row(
            "github:example-org/tasks#7/review-request/1",
            "example-implementer[bot]",
            "ready",
            Reason::ReviewRequestReady,
        );
        item.record.raw = raw;
        let report = judge(&[item], &people()?, &Expectations::default());
        if let Some(expected) = expected {
            assert!(
                report
                    .findings
                    .iter()
                    .any(|finding| finding.check == Check::RequestsNotStored
                        && finding.text.contains(expected)),
                "{report:?}"
            );
            let mut printed = Vec::new();
            super::print_check(&report, &mut printed)?;
            let printed = String::from_utf8(printed)?;
            assert!(printed.contains(expected), "{printed}");
        } else {
            assert_eq!(report.outcome, Outcome::Passed, "{report:?}");
        }
    }
    Ok(())
}

fn configured_scheme_rows(scheme: &str) -> Vec<Row> {
    let mut rows = vec![
        row(
            &format!("{scheme}:example-org/tasks#7/comment/12"),
            "example-reviewer[bot]",
            "@example-person please look",
            Reason::Bot,
        ),
        row(
            &format!("{scheme}:example-org/tasks@d56570d"),
            "example-reviewer[bot]",
            "@example-person fix",
            Reason::Commit,
        ),
    ];
    for number in [58, 60] {
        let mut ready = row(
            &format!("{scheme}:example-org/tasks#{number}/review-request/1792951800"),
            "example-implementer[bot]",
            "Ready for review",
            Reason::ReviewRequestReady,
        );
        ready.record.label = Some("review-request".to_owned());
        ready.report.label = Some("review-request".to_owned());
        ready.record.raw = json!({
            "kind": "ready", "requested": "example-person", "as_code_owner": true,
            "code_owner_required": true, "head": "d56570d",
            "review_requests": [{
                "reviewer": "example-person", "team": false, "as_code_owner": true,
            }],
            "reviews": [{
                "author": "example-reviewer[bot]", "state": "APPROVED", "commit": "d56570d",
            }],
        });
        rows.push(ready);
    }
    for row in &mut rows {
        row.record.stream = "github:example-org/tasks".to_owned();
    }
    rows
}

fn configured_scheme_expectations() -> Expectations {
    Expectations {
        ready: vec![
            "github:example-org/tasks#58".to_owned(),
            "github:example-org/tasks#59".to_owned(),
        ],
        requests: Some(vec![
            RequestLine {
                item: "github:example-org/tasks#60".to_owned(),
                to: RequestTo::Person,
                verdict: RequestVerdict::Ready,
                why: Why::Ready,
                checks: Vec::new(),
            },
            RequestLine {
                item: "github:example-org/tasks#60".to_owned(),
                to: RequestTo::Person,
                verdict: RequestVerdict::Waiting,
                why: Why::Waiting(Wait::UnreviewedHead),
                checks: Vec::new(),
            },
        ]),
        ..Expectations::default()
    }
}

#[test]
fn rows_under_a_configured_scheme_are_checked_as_their_github_rows() -> Result<()> {
    let people = people()?;
    let expectations = configured_scheme_expectations();
    let default = judge(&configured_scheme_rows("github"), &people, &expectations);
    let alt = judge(&configured_scheme_rows("gh-alt"), &people, &expectations);
    let normalize = |report: &super::CheckReport| {
        report
            .findings
            .iter()
            .map(|finding| {
                (
                    finding.check.name(),
                    finding.text.replace("gh-alt:", "github:"),
                )
            })
            .collect::<Vec<_>>()
    };
    let expected = vec![
        (
            "mentions-kept",
            "dropped github:example-org/tasks#7/comment/12".to_owned(),
        ),
        (
            "expected-ready",
            "wrongly dropped github:example-org/tasks#59 (no request logged)".to_owned(),
        ),
        (
            "requests-not-stored",
            "stored github:example-org/tasks#60/review-request/1792951800 though its request was waiting (unreviewed-head)".to_owned(),
        ),
    ];
    assert!(
        default.outcome == Outcome::Failed
            && alt.outcome == Outcome::Failed
            && normalize(&default) == expected
            && normalize(&alt) == expected,
        "findings differ: github={default:?}; gh-alt={alt:?}; expected={expected:?}"
    );
    Ok(())
}
