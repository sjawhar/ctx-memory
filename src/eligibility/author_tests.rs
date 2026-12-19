//! Tests of who the rule says wrote a message: its author kind, on the messages it judges and on
//! those it keeps without judging.

use anyhow::Result;
use serde_json::{json, Value};

use super::tests::{at, notification, record, tree_config, verdict, RULED};
use super::{AuthorKind, Eligibility, Reason};
use crate::record::Record;

const RULED_WITH_SLACK: &str = r#"
version = 1
id = "example"

[[sources]]
id = "github"
kind = "github"
person_login = "example-person"
agent_logins = ["*-agent"]

[[sources]]
id = "slack"
kind = "slack"
"#;

const UNRULED: &str = r#"
version = 1
id = "example"

[[sources]]
id = "slack"
kind = "slack"

[[sources]]
id = "github"
kind = "github"

[[sources]]
id = "mail"
kind = "gmail"
"#;

fn slack(raw: Value) -> Record {
    Record {
        pointer: "slack:C0EXAMPLE01/1792951800.000100".to_owned(),
        stream: "C0EXAMPLE01".to_owned(),
        ts: at("2026-10-25T12:00:00Z"),
        label: Some("#general".to_owned()),
        author: Some("example-reports".to_owned()),
        author_id: raw.get("user").and_then(Value::as_str).map(str::to_owned),
        thread: None,
        title: None,
        url: None,
        text: "Runner minutes yesterday: 1,200.".to_owned(),
        aliases: Vec::new(),
        context: false,
        raw,
    }
}

/// The rule judges no Slack message, and still tells who wrote one from what Slack says of it:
/// a bot when an app posted it (`bot_id`), an integration did (`bot_message`) or Slackbot did
/// (`USLACKBOT`), a person when it names only a user, and unknown when it names neither.
#[test]
fn a_slack_message_is_a_bot_s_when_slack_says_an_app_sent_it() -> Result<()> {
    let cases = [
        (
            json!({"user": "U0EXAMPLEB", "bot_id": "B0EXAMPLE1", "app_id": "A0EXAMPLE1"}),
            AuthorKind::Bot,
        ),
        (
            json!({"subtype": "bot_message", "username": "example-deploys"}),
            AuthorKind::Bot,
        ),
        (json!({"user": "USLACKBOT"}), AuthorKind::Bot),
        (json!({"user": "U0EXAMPLEA"}), AuthorKind::Person),
        (json!({"subtype": "channel_join"}), AuthorKind::Unknown),
    ];
    for config in [RULED_WITH_SLACK, UNRULED] {
        let rule = Eligibility::configured(&tree_config(config)?)?;
        for (raw, kind) in &cases {
            let message = slack(raw.clone());
            assert_eq!(
                rule.verdict(&message),
                verdict(true, Reason::NotRuled, *kind),
                "{raw}"
            );
        }
    }
    Ok(())
}

/// A GitHub source that names no person is not ruled, and still tells a bot from a person as
/// the rule does; with no agent pattern, no login is an agent's.
#[test]
fn an_unruled_github_source_tells_bots_from_people() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(UNRULED)?)?;
    assert!(rule.is_off());
    let cases = [
        ("example-implementer[bot]", Some("Bot"), AuthorKind::Bot),
        ("Copilot", Some("Bot"), AuthorKind::Bot),
        ("build-bot[bot]", None, AuthorKind::Bot),
        ("ada", Some("User"), AuthorKind::Person),
        ("ada-agent", Some("User"), AuthorKind::Person),
    ];
    for (login, account, kind) in cases {
        let comment = record(
            "github:example-org/tasks#7/comment/11",
            "comment",
            login,
            "looks fine",
            json!({"author_type": account}),
        );
        assert_eq!(
            rule.verdict(&comment),
            verdict(true, Reason::NotRuled, kind),
            "{login}"
        );
    }
    Ok(())
}

/// Mail the rule does not judge still names who sent GitHub's notification mail, by its
/// `X-GitHub-Sender`; other mail names no kind.
#[test]
fn unruled_github_mail_names_its_sender_s_kind() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(UNRULED)?)?;
    for (mail, kind) in [
        (from("example-implementer[bot]"), AuthorKind::Bot),
        (from("ada"), AuthorKind::Person),
        (
            notification("bbbbbbbbbbbbbbbb", &[], "A letter."),
            AuthorKind::Unknown,
        ),
    ] {
        assert_eq!(
            rule.verdict(&mail),
            verdict(true, Reason::NotRuled, kind),
            "{mail:?}"
        );
    }
    Ok(())
}

/// GitHub's notification mail `sender` sent about a comment.
fn from(sender: &str) -> Record {
    notification(
        "aaaaaaaaaaaaaaaa",
        &[("X-GitHub-Reason", "comment"), ("X-GitHub-Sender", sender)],
        "Closed as completed.",
    )
}

/// A Gmail source the rule does not judge, in a tree whose one GitHub source names a person,
/// tells an agent's mail by that source's agent patterns.
#[test]
fn unruled_mail_reads_the_one_person_s_agent_patterns() -> Result<()> {
    let lending = format!("{RULED}\n[[sources]]\nid = \"mail\"\nkind = \"gmail\"\n");
    let rule = Eligibility::configured(&tree_config(&lending)?)?;
    for (sender, kind) in [
        ("ci-agent", AuthorKind::Agent),
        ("example-implementer[bot]", AuthorKind::Bot),
        ("ada", AuthorKind::Person),
    ] {
        assert_eq!(
            rule.verdict(&from(sender)),
            verdict(true, Reason::NotRuled, kind),
            "{sender}"
        );
    }
    Ok(())
}

/// ctx marks an agent's and a bot's author always, and a person's or an unknown author's only
/// where the author text itself ends in a sign ctx writes, in any case and before any trailing
/// space, so the last sign on a line is always ctx's.
#[test]
fn a_name_that_ends_in_a_sign_is_marked_with_its_true_kind() {
    for (kind, author, marked) in [
        (AuthorKind::Person, Some("Ada"), None),
        (
            AuthorKind::Person,
            Some("Ada (bot)"),
            Some(AuthorKind::Person),
        ),
        (
            AuthorKind::Person,
            Some("Ada (BOT) "),
            Some(AuthorKind::Person),
        ),
        (
            AuthorKind::Person,
            Some("Grace (agent)"),
            Some(AuthorKind::Person),
        ),
        (AuthorKind::Person, Some("Ada (botanist)"), None),
        (
            AuthorKind::Unknown,
            Some("ada@example.org (person)"),
            Some(AuthorKind::Unknown),
        ),
        (
            AuthorKind::Unknown,
            Some("x (unknown)"),
            Some(AuthorKind::Unknown),
        ),
        (AuthorKind::Unknown, None, None),
        (AuthorKind::Bot, Some("X (person)"), Some(AuthorKind::Bot)),
        (AuthorKind::Agent, Some("ci-agent"), Some(AuthorKind::Agent)),
    ] {
        assert_eq!(kind.marked(author), marked, "{kind:?} {author:?}");
    }
}
