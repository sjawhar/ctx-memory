//! Tests of the eligibility rule.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::{AuthorKind, Eligibility, Reason, Verdict};
use crate::config::TreeConfig;
use crate::record::Record;
use crate::windows::{SourcedRecord, Window, WindowId};

const GITHUB_ONLY: &str = r#"
version = 1
id = "example"

[[sources]]
id = "github"
kind = "github"
"#;

const RULED: &str = r#"
version = 1
id = "example"

[[sources]]
id = "github"
kind = "github"
person_login = "example-person"
agent_logins = ["*-agent"]
"#;

const RULED_WITH_MAIL: &str = r#"
version = 1
id = "example"

[[sources]]
id = "github"
kind = "github"
person_login = "example-person"
agent_logins = ["*-agent"]

[[sources]]
id = "mail"
kind = "gmail"
github_notification_rule = "eligible-only"
"#;

const MAIL_WITHOUT_PERSON: &str = r#"
version = 1
id = "example"

[[sources]]
id = "github"
kind = "github"

[[sources]]
id = "mail"
kind = "gmail"
github_notification_rule = "eligible-only"
"#;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

fn tree_config(text: &str) -> Result<TreeConfig> {
    toml::from_str(text).context("parsing the test configuration")
}

fn at(time: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(time).map_or(DateTime::UNIX_EPOCH, |time| time.with_timezone(&Utc))
}

fn record(pointer: &str, label: &str, author: &str, text: &str, raw: Value) -> Record {
    Record {
        pointer: pointer.to_owned(),
        stream: pointer
            .split(['#', '@'])
            .next()
            .unwrap_or(pointer)
            .to_owned(),
        ts: at("2026-10-25T12:00:00Z"),
        label: Some(label.to_owned()),
        author: Some(author.to_owned()),
        author_id: None,
        thread: None,
        title: None,
        url: None,
        text: text.to_owned(),
        aliases: Vec::new(),
        context: false,
        raw,
    }
}

/// A GitHub notification mail as the Gmail source stores it: the whole message as `raw`.
fn notification(id: &str, headers: &[(&str, &str)], text: &str) -> Record {
    let headers: Vec<Value> = headers
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    Record {
        pointer: format!("gmail:{id}"),
        stream: "inbox".to_owned(),
        ts: at("2026-10-25T12:00:00Z"),
        label: Some("gmail".to_owned()),
        author: Some("notifications@github.com".to_owned()),
        author_id: None,
        thread: Some(format!("gmail:thread/{id}")),
        title: Some("[example-org/tasks] A change".to_owned()),
        url: None,
        text: text.to_owned(),
        aliases: Vec::new(),
        context: false,
        raw: json!({"id": id, "threadId": id, "payload": {"headers": headers}}),
    }
}

/// The verdict with `reason`; `kept` says what the test expects of it, and must agree with the
/// decision the reason makes.
fn verdict(kept: bool, reason: Reason, author_kind: AuthorKind) -> Verdict {
    let expected = Verdict::new(reason, author_kind);
    assert_eq!(
        expected.kept(),
        kept,
        "{reason:?} decides {:?}",
        expected.decision()
    );
    expected
}

#[test]
fn configured_is_off_without_person_login() -> Result<()> {
    assert!(Eligibility::configured(&tree_config(GITHUB_ONLY)?)?.is_off());
    assert!(Eligibility::off().is_off());
    assert!(!Eligibility::configured(&tree_config(RULED)?)?.is_off());
    Ok(())
}

#[test]
fn a_persons_message_is_kept_and_agents_and_bots_are_dropped() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED)?)?;
    let cases = [
        ("ada", None, true, Reason::Person, AuthorKind::Person),
        ("ada-agent", None, false, Reason::Agent, AuthorKind::Agent),
        (
            "ADA-Agent",
            Some("User"),
            false,
            Reason::Agent,
            AuthorKind::Agent,
        ),
        (
            "example-implementer[bot]",
            Some("Bot"),
            false,
            Reason::Bot,
            AuthorKind::Bot,
        ),
        ("Copilot", Some("Bot"), false, Reason::Bot, AuthorKind::Bot),
    ];
    for (login, kind, kept, reason, author_kind) in cases {
        let comment = record(
            "github:example-org/tasks#7/comment/11",
            "comment",
            login,
            "looks fine",
            json!({"author_type": kind}),
        );
        assert_eq!(
            rule.verdict(&comment),
            verdict(kept, reason, author_kind),
            "{login}"
        );
        assert_eq!(rule.admits(&comment), kept, "{login}");
    }
    Ok(())
}

#[test]
fn a_bot_message_that_names_the_person_is_kept() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED)?)?;
    let bot = |text: &str| {
        record(
            "github:example-org/tasks#7/comment/12",
            "comment",
            "example-reviewer[bot]",
            text,
            json!({"author_type": "Bot"}),
        )
    };
    assert_eq!(
        rule.verdict(&bot("@example-person please look")),
        verdict(true, Reason::NamesPerson, AuthorKind::Bot)
    );
    assert_eq!(
        rule.verdict(&bot("cc (@Example-Person), thanks")),
        verdict(true, Reason::NamesPerson, AuthorKind::Bot)
    );
    for text in [
        "@example-person-agent please look",
        "mail x@example-person.com",
        "example-person without the at sign",
    ] {
        assert_eq!(
            rule.verdict(&bot(text)),
            verdict(false, Reason::Bot, AuthorKind::Bot),
            "{text}"
        );
    }
    let mut titled = bot("nothing here");
    titled.title = Some("Review for @example-person".to_owned());
    assert_eq!(
        rule.verdict(&titled),
        verdict(true, Reason::NamesPerson, AuthorKind::Bot)
    );
    Ok(())
}

#[test]
fn every_commit_is_dropped_even_the_persons() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED)?)?;
    let commit = record(
        "github:example-org/tasks@d56570d",
        "commit",
        "example-person",
        "@example-person fix the build",
        Value::Null,
    );
    assert_eq!(
        rule.verdict(&commit),
        verdict(false, Reason::Commit, AuthorKind::Person)
    );
    Ok(())
}

#[test]
fn an_item_assigned_to_the_person_is_kept_whoever_wrote_it() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED)?)?;
    let issue = record(
        "github:example-org/tasks#7",
        "issue",
        "example-implementer[bot]",
        "a task",
        json!({"author_type": "Bot", "state": "open", "assignees": ["Example-Person"]}),
    );
    assert_eq!(
        rule.verdict(&issue),
        verdict(true, Reason::Assigned, AuthorKind::Bot)
    );
    let unassigned = record(
        "github:example-org/tasks#8",
        "pull_request",
        "example-implementer[bot]",
        "a change",
        json!({"author_type": "Bot", "state": "open", "assignees": ["someone-else"]}),
    );
    assert_eq!(
        rule.verdict(&unassigned),
        verdict(false, Reason::Bot, AuthorKind::Bot)
    );
    let assigned = record(
        "github:example-org/tasks#7/assigned/1796534880",
        "assigned",
        "example-implementer[bot]",
        "example-implementer[bot] assigned @example-person.",
        json!({"assignee": "example-person", "actor": "example-implementer[bot]", "actor_type": "Bot"}),
    );
    assert_eq!(
        rule.verdict(&assigned),
        verdict(true, Reason::Assigned, AuthorKind::Bot)
    );
    let assigned_elsewhere = record(
        "github:example-org/tasks#7/assigned/1796534881",
        "assigned",
        "example-implementer[bot]",
        "example-implementer[bot] assigned @other.",
        json!({"assignee": "other", "actor": "example-implementer[bot]", "actor_type": "Bot"}),
    );
    assert_eq!(
        rule.verdict(&assigned_elsewhere),
        verdict(false, Reason::Bot, AuthorKind::Bot)
    );
    Ok(())
}

#[test]
fn review_request_records_are_kept_by_kind() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED)?)?;
    let request = |author: &str, raw: Value| {
        record(
            "github:example-org/tasks#58/review-request/1796534880",
            "review-request",
            author,
            "a request",
            raw,
        )
    };
    let ready = json!({"kind": "ready", "actor": "example-implementer[bot]", "actor_type": "Bot",
        "requested": "example-person"});
    assert_eq!(
        rule.verdict(&request("example-implementer[bot]", ready.clone())),
        verdict(true, Reason::ReviewRequestReady, AuthorKind::Bot)
    );
    let by_name = json!({"kind": "by_name", "actor": "ada", "actor_type": "User",
        "requested": "Example-Person"});
    assert_eq!(
        rule.verdict(&request("ada", by_name.clone())),
        verdict(true, Reason::ReviewRequestByName, AuthorKind::Person)
    );
    assert_eq!(
        rule.verdict(&request(
            "example-implementer[bot]",
            json!({"kind": "by_name", "actor": "example-implementer[bot]", "actor_type": "Bot",
                "requested": "example-person"})
        )),
        verdict(false, Reason::ReviewRequestNotEligible, AuthorKind::Bot)
    );
    // A request the record says was asked of someone else, or of no one it names, is not the
    // person's, as when `person_login` changed after the window was fetched.
    for (author, kind, raw) in [
        ("example-implementer[bot]", AuthorKind::Bot, ready),
        ("ada", AuthorKind::Person, by_name),
    ] {
        let Value::Object(fields) = raw else {
            anyhow::bail!("the fixture's raw is not an object");
        };
        let mut elsewhere = fields.clone();
        elsewhere.insert("requested".to_owned(), json!("someone-else"));
        let mut unnamed = fields;
        unnamed.remove("requested");
        for raw in [Value::Object(elsewhere), Value::Object(unnamed)] {
            assert_eq!(
                rule.verdict(&request(author, raw.clone())),
                verdict(false, Reason::ReviewRequestNotEligible, kind),
                "{raw}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_record_stored_before_raw_facts_is_judged_by_login_and_text() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED)?)?;
    let old = |author: &str| {
        record(
            "github:example-org/tasks#7/comment/14",
            "comment",
            author,
            "an old comment",
            Value::Null,
        )
    };
    assert_eq!(
        rule.verdict(&old("x[bot]")),
        verdict(false, Reason::Bot, AuthorKind::Bot)
    );
    assert_eq!(
        rule.verdict(&old("ada")),
        verdict(true, Reason::Person, AuthorKind::Person)
    );
    let mut anonymous = old("ada");
    anonymous.author = None;
    assert_eq!(
        rule.verdict(&anonymous),
        verdict(false, Reason::Agent, AuthorKind::Unknown)
    );
    Ok(())
}

/// GitHub's notification mail sent for `reason`, with `sender` the account that acted.
fn mail(reason: &str, sender: &str, text: &str) -> Record {
    notification(
        "aaaaaaaaaaaaaaaa",
        &[("x-github-reason", reason), ("X-GitHub-Sender", sender)],
        text,
    )
}

#[test]
fn github_notification_mail_is_kept_only_when_it_names_or_needs_the_person() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED_WITH_MAIL)?)?;
    let cases = [
        (
            mail("mention", "example-implementer[bot]", "a mention"),
            verdict(true, Reason::NamesPerson, AuthorKind::Bot),
        ),
        (
            mail("assign", "example-implementer[bot]", "an assignment"),
            verdict(true, Reason::Assigned, AuthorKind::Bot),
        ),
        (
            mail("review_requested", "ada", "@ada requested your review"),
            verdict(true, Reason::ReviewRequestByName, AuthorKind::Person),
        ),
        (
            mail(
                "review_requested",
                "example-implementer[bot]",
                "@example-implementer[bot] requested your review",
            ),
            verdict(false, Reason::ReviewRequestNotEligible, AuthorKind::Bot),
        ),
        (
            mail(
                "review_requested",
                "ada",
                "@ada requested review from @example-org/infra on: example-org/tasks#58",
            ),
            verdict(false, Reason::ReviewRequestNotEligible, AuthorKind::Person),
        ),
        (
            mail("subscribed", "ada", "a comment for everyone"),
            verdict(false, Reason::NotificationNotForPerson, AuthorKind::Person),
        ),
        (
            mail("subscribed", "ada", "@example-person what do you think?"),
            verdict(true, Reason::NamesPerson, AuthorKind::Person),
        ),
        (
            mail("team_mention", "ada", "a note for the team"),
            verdict(false, Reason::NotificationNotForPerson, AuthorKind::Person),
        ),
        (
            mail("state_change", "ada", "Closed as completed."),
            verdict(false, Reason::NotificationNotForPerson, AuthorKind::Person),
        ),
        (
            mail("ci_activity", "example-implementer[bot]", "the run failed"),
            verdict(false, Reason::NotificationNotForPerson, AuthorKind::Bot),
        ),
    ];
    for (record, expected) in cases {
        assert_eq!(rule.verdict(&record), expected, "{}", record.text);
    }
    let plain = notification(
        "bbbbbbbbbbbbbbbb",
        &[("From", "Ada <ada@example.com>")],
        "lunch?",
    );
    assert_eq!(
        rule.verdict(&plain),
        verdict(true, Reason::NotRuled, AuthorKind::Unknown)
    );
    Ok(())
}

/// GitHub sends `author` mail for a thread the person opened and `comment` mail for one the
/// person commented in. A person's mail there is kept; a bot's or an agent's only when it names
/// the person.
#[test]
fn thread_mail_is_kept_when_a_person_wrote_it() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED_WITH_MAIL)?)?;
    let cases = [
        (
            mail("author", "ada", "Closed as completed."),
            verdict(true, Reason::PersonOnOwnThread, AuthorKind::Person),
        ),
        (
            mail("comment", "ada", "the fix ships in the next release"),
            verdict(true, Reason::PersonOnOwnThread, AuthorKind::Person),
        ),
        (
            mail("author", "example-implementer[bot]", "the run failed"),
            verdict(false, Reason::NotificationNotForPerson, AuthorKind::Bot),
        ),
        (
            mail("comment", "example-implementer[bot]", "lint passed"),
            verdict(false, Reason::NotificationNotForPerson, AuthorKind::Bot),
        ),
        (
            mail("author", "example-agent", "a status update"),
            verdict(false, Reason::NotificationNotForPerson, AuthorKind::Agent),
        ),
        (
            mail("comment", "example-agent", "a status update"),
            verdict(false, Reason::NotificationNotForPerson, AuthorKind::Agent),
        ),
        (
            mail(
                "author",
                "example-implementer[bot]",
                "@example-person the run failed",
            ),
            verdict(true, Reason::NamesPerson, AuthorKind::Bot),
        ),
        (
            mail(
                "comment",
                "example-agent",
                "@example-person a question for you",
            ),
            verdict(true, Reason::NamesPerson, AuthorKind::Agent),
        ),
    ];
    for (record, expected) in cases {
        assert_eq!(rule.verdict(&record), expected, "{}", record.text);
    }
    // A thread mail that names no sender has no person to keep it for.
    let unsigned = notification(
        "aaaaaaaaaaaaaaaa",
        &[("X-GitHub-Reason", "author")],
        "Closed as completed.",
    );
    assert_eq!(
        rule.verdict(&unsigned),
        verdict(false, Reason::NotificationNotForPerson, AuthorKind::Unknown)
    );
    Ok(())
}

/// Mail text that names nobody.
const NOBODY: &str = "the fix ships in the next release";
/// Mail text that names the person.
const NAMED: &str = "@example-person what do you think?";
/// The text of GitHub's mail when ada asks the person for a review by name.
const BY_NAME: &str = "@ada requested your review";
/// The text of GitHub's mail when ada asks a team for a review.
const TEAM: &str = "@ada requested review from @example-org/infra on: example-org/tasks#58";
/// [`TEAM`] in a mail whose text also names the person.
const TEAM_NAMED: &str =
    "@example-person, @ada requested review from @example-org/infra on: example-org/tasks#58";

/// The mail `sender` sent for each case's `X-GitHub-Reason` value and text, judged; every case
/// whose verdict is not the one it expects is named in the failure.
fn judge_reasons(
    sender: &str,
    author_kind: AuthorKind,
    cases: &[(&str, &str, bool, Reason)],
) -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED_WITH_MAIL)?)?;
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|&(reasons, text, kept, reason)| {
            let judged = rule.verdict(&mail(reasons, sender, text));
            (judged != verdict(kept, reason, author_kind))
                .then(|| format!("{reasons:?} from {sender}, {text:?}: {judged:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// GitHub's `X-GitHub-Reason` can list several reasons, separated by `;`, in any order. A
/// person's mail is kept for the first of them that keeps it: a mention, an assignment, a
/// review asked by name, then the person's own thread.
#[test]
fn a_persons_mail_with_several_reasons_is_kept_for_the_one_that_keeps_it() -> Result<()> {
    judge_reasons(
        "ada",
        AuthorKind::Person,
        &[
            ("comment; author", NOBODY, true, Reason::PersonOnOwnThread),
            ("author; comment", NOBODY, true, Reason::PersonOnOwnThread),
            ("Comment ;AUTHOR", NOBODY, true, Reason::PersonOnOwnThread),
            ("comment, author", NOBODY, true, Reason::PersonOnOwnThread),
            ("comment; author", NAMED, true, Reason::PersonOnOwnThread),
            (
                "mention; comment; author",
                NOBODY,
                true,
                Reason::NamesPerson,
            ),
            (
                "comment; author; mention",
                NOBODY,
                true,
                Reason::NamesPerson,
            ),
            ("assign; mention", NOBODY, true, Reason::NamesPerson),
            ("assign; comment", NOBODY, true, Reason::Assigned),
            ("comment; assign", NOBODY, true, Reason::Assigned),
            ("review_requested; assign", BY_NAME, true, Reason::Assigned),
            (
                "review_requested; comment",
                BY_NAME,
                true,
                Reason::ReviewRequestByName,
            ),
            (
                "comment; review_requested",
                BY_NAME,
                true,
                Reason::ReviewRequestByName,
            ),
            (
                "review_requested; comment",
                TEAM,
                true,
                Reason::PersonOnOwnThread,
            ),
            (
                "review_requested; subscribed",
                TEAM,
                false,
                Reason::ReviewRequestNotEligible,
            ),
            (
                "subscribed; state_change",
                NOBODY,
                false,
                Reason::NotificationNotForPerson,
            ),
            ("subscribed; state_change", NAMED, true, Reason::NamesPerson),
        ],
    )
}

/// A bot's or an agent's mail with several reasons is kept for a mention, an assignment, or
/// text that names the person, never for the thread alone or a review request, a team's
/// included.
#[test]
fn an_automated_mail_with_several_reasons_is_kept_only_when_it_needs_the_person() -> Result<()> {
    for (sender, author_kind) in [
        ("example-implementer[bot]", AuthorKind::Bot),
        ("example-agent", AuthorKind::Agent),
    ] {
        judge_reasons(
            sender,
            author_kind,
            &[
                (
                    "comment; author",
                    NOBODY,
                    false,
                    Reason::NotificationNotForPerson,
                ),
                ("author; comment", NAMED, true, Reason::NamesPerson),
                (
                    "mention; comment; author",
                    NOBODY,
                    true,
                    Reason::NamesPerson,
                ),
                ("comment; mention", NOBODY, true, Reason::NamesPerson),
                ("assign; comment", NOBODY, true, Reason::Assigned),
                ("comment; assign", NOBODY, true, Reason::Assigned),
                (
                    "review_requested; comment",
                    NOBODY,
                    false,
                    Reason::ReviewRequestNotEligible,
                ),
                (
                    "review_requested; comment",
                    TEAM,
                    false,
                    Reason::ReviewRequestNotEligible,
                ),
                (
                    "review_requested; comment",
                    TEAM_NAMED,
                    true,
                    Reason::NamesPerson,
                ),
                (
                    "comment; review_requested",
                    NAMED,
                    true,
                    Reason::NamesPerson,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn mail_is_not_ruled_while_the_notification_rule_is_all() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED)?)?;
    let mail = notification(
        "cccccccccccccccc",
        &[("X-GitHub-Reason", "ci_activity")],
        "the run failed",
    );
    assert_eq!(
        rule.verdict(&mail),
        verdict(true, Reason::NotRuled, AuthorKind::Unknown)
    );
    Ok(())
}

#[test]
fn the_gmail_rule_needs_one_github_person_login() -> Result<()> {
    let refused = Eligibility::configured(&tree_config(MAIL_WITHOUT_PERSON)?);
    let message = refused.err().map(|error| format!("{error:#}"));
    assert!(
        message.as_deref().is_some_and(
            |message| message.contains("needs exactly one github source with person_login")
        ),
        "{message:?}"
    );
    Ok(())
}

#[test]
fn an_empty_person_or_pattern_is_refused() -> Result<()> {
    let empty_person = RULED.replace("\"example-person\"", "\"\"");
    assert!(Eligibility::configured(&tree_config(&empty_person)?).is_err());
    let empty_pattern = RULED.replace("[\"*-agent\"]", "[\"*-agent\", \"\"]");
    assert!(Eligibility::configured(&tree_config(&empty_pattern)?).is_err());
    Ok(())
}

#[test]
fn dropped_in_reads_each_window_once_per_rule() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-eligibility-test-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let id = WindowId::parse("20261025T120000Z-0000")?;
    let dir: PathBuf = root.join("windows").join(id.as_str());
    fs::create_dir_all(&dir)?;
    let records = [
        record(
            "github:example-org/tasks#7/comment/11",
            "comment",
            "ada",
            "looks fine",
            json!({"author_type": "User"}),
        ),
        record(
            "github:example-org/tasks#7/comment/12",
            "comment",
            "example-reviewer[bot]",
            "lint passed",
            json!({"author_type": "Bot"}),
        ),
        record(
            "github:example-org/tasks@d56570d",
            "commit",
            "ada",
            "fix",
            Value::Null,
        ),
    ];
    let mut lines = String::new();
    for record in records {
        lines.push_str(&serde_json::to_string(&SourcedRecord {
            source: "github".to_owned(),
            record,
        })?);
        lines.push('\n');
    }
    fs::write(dir.join("records.jsonl"), lines)?;
    let window = Window { id, dir };
    let rule = Eligibility::configured(&tree_config(RULED)?)?;

    let delta = crate::delta::Delta {
        version: 1,
        window: window.id.to_string(),
        window_end: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        generated_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        previous_window: None,
        new_messages: Vec::new(),
        unreviewed: Vec::new(),
        closed_since_previous: Vec::new(),
        opened_since_previous: Vec::new(),
        omitted_messages: None,
        omitted_changes: None,
    };
    let first = rule.dropped_in(&window, &delta)?;
    let second = rule.dropped_in(&window, &delta)?;
    fs::remove_file(window.dir.join("records.jsonl"))?;
    let third = rule.dropped_in(&window, &delta);
    let off = Eligibility::off().dropped_in(&window, &delta);
    fs::remove_dir_all(&root)?;

    assert_eq!(
        first.iter().cloned().collect::<Vec<_>>(),
        vec![
            "github:example-org/tasks#7/comment/12".to_owned(),
            "github:example-org/tasks@d56570d".to_owned(),
        ]
    );
    assert!(Arc::ptr_eq(&first, &second));
    assert!(third.is_ok_and(|third| Arc::ptr_eq(&first, &third)));
    assert!(off.is_ok_and(|off| off.is_empty()));
    Ok(())
}

#[test]
fn review_request_mail_keeps_a_text_mention_even_when_an_agent_sent_it() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(RULED_WITH_MAIL)?)?;
    for sender in ["example-implementer[bot]", "example-agent"] {
        let record = notification(
            "aaaaaaaaaaaaaaaa",
            &[
                ("X-GitHub-Reason", "review_requested"),
                ("X-GitHub-Sender", sender),
            ],
            "@example-person please review this change",
        );
        assert_eq!(
            rule.verdict(&record).reason,
            Reason::NamesPerson,
            "{sender}"
        );
        assert!(rule.admits(&record), "{sender}");
    }
    Ok(())
}
