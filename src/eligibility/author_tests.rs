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

/// A GitHub source the rule does not judge, in a tree whose one other GitHub source names a
/// person, tells an agent's comment by that source's agent patterns.
#[test]
fn an_unjudged_github_source_reads_the_one_person_s_agent_patterns() -> Result<()> {
    let lending = format!(
        "{RULED}\n[[sources]]\nid = \"github-other\"\nkind = \"github\"\nscheme = \"gh-other\"\n"
    );
    let rule = Eligibility::configured(&tree_config(&lending)?)?;
    for (login, account, kind) in [
        ("ci-agent", Some("User"), AuthorKind::Agent),
        ("example-implementer[bot]", Some("Bot"), AuthorKind::Bot),
        ("ada", Some("User"), AuthorKind::Person),
    ] {
        let comment = record(
            "gh-other:example-org/tasks#7/comment/11",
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

const SIGNATURE: &str = "<!-- posted-by: agent -->";

fn signed_rule() -> Result<Eligibility> {
    Eligibility::configured(&tree_config(&format!(
        "{RULED}agent_signatures = [\"{SIGNATURE}\"]\n"
    ))?)
}

/// `login`'s review comment `text`, from an account of GitHub's type `account`.
fn comment(login: &str, account: &str, text: &str) -> Record {
    record(
        "github:example-org/tasks#7/comment/11",
        "comment",
        login,
        text,
        json!({"author_type": account}),
    )
}

/// An agent that posts from a person's login says so in its text's first or last line: such a
/// message is an agent's, and is dropped as one unless it names the person.
#[test]
fn a_signed_message_is_an_agent_s_whatever_login_posted_it() -> Result<()> {
    let rule = signed_rule()?;
    for (text, kept, reason) in [
        (
            format!("Approved at 1111111.\n\n{SIGNATURE}"),
            false,
            Reason::Agent,
        ),
        (
            format!("Approved.\r\n  {SIGNATURE} \r\n\r\n"),
            false,
            Reason::Agent,
        ),
        (SIGNATURE.to_owned(), false, Reason::Agent),
        (
            format!("\r\n {SIGNATURE}\r\n\r\nTwo cuts, then I approve.\r\nEND"),
            false,
            Reason::Agent,
        ),
        (
            format!("@example-person please look.\n{SIGNATURE}"),
            true,
            Reason::NamesPerson,
        ),
    ] {
        for login in ["ada", "example-person"] {
            assert_eq!(
                rule.verdict(&comment(login, "User", &text)),
                verdict(kept, reason, AuthorKind::Agent),
                "{login}: {text:?}"
            );
        }
    }
    let bot = comment("build-bot[bot]", "Bot", &format!("Built.\n{SIGNATURE}"));
    assert_eq!(
        rule.verdict(&bot),
        verdict(false, Reason::Bot, AuthorKind::Bot)
    );
    Ok(())
}

/// Only the whole first or last line signs a message: a person who quotes a signature, or writes
/// about it, is still a person, and no line signs anything in a tree that names no signature.
#[test]
fn a_message_that_only_mentions_a_signature_is_a_person_s() -> Result<()> {
    let person = verdict(true, Reason::Person, AuthorKind::Person);
    let rule = signed_rule()?;
    for text in [
        format!("> Approved.\n> {SIGNATURE}\n\nI disagree."),
        format!("> {SIGNATURE}"),
        format!("End each post with {SIGNATURE}"),
        format!("End each post with this line:\n\n    {SIGNATURE}\n"),
        format!("End each post with this line:\n\n \t{SIGNATURE}"),
        format!("End each post with this line:\n```\n{SIGNATURE}\n```"),
        format!("Approved.\n{SIGNATURE}\nI took this over."),
        format!("{SIGNATURE} is what an agent posts first."),
        format!("    {SIGNATURE}\n\nThis is the line to post first."),
        SIGNATURE.to_uppercase(),
        String::new(),
    ] {
        assert_eq!(
            rule.verdict(&comment("ada", "User", &text)),
            person,
            "{text:?}"
        );
    }
    let unset = Eligibility::configured(&tree_config(RULED)?)?;
    let signed = comment("ada", "User", &format!("Approved.\n{SIGNATURE}"));
    assert_eq!(unset.verdict(&signed), person);
    Ok(())
}

/// `*` in a signature stands for any run of characters, for a line that varies from post to post.
/// Controls: a line that only holds the pattern's words, another case, a quoted line, also for a
/// pattern that starts with `*`, and the pattern's line between two others.
#[test]
fn a_star_in_a_signature_matches_the_part_of_the_line_that_varies() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(&format!(
        "{RULED}agent_signatures = [\"Posted by the proxy for *\", \"*(Drafted by *, per *)*\"]\n"
    ))?)?;
    let authors = rule.github_agents();
    for (text, kind) in [
        (
            "Posted by the proxy for reviewer A7. Verdict: fix one test.\n\nEND",
            AuthorKind::Agent,
        ),
        (
            "One thing to fix.\n\n*(Drafted by model 5, per Ada)*",
            AuthorKind::Agent,
        ),
        (
            "It was Posted by the proxy for reviewer A7.",
            AuthorKind::Person,
        ),
        ("posted by the proxy for reviewer A7.", AuthorKind::Person),
        (
            "> Posted by the proxy for reviewer A7.\n\nI disagree.",
            AuthorKind::Person,
        ),
        (
            "Done.\nPosted by the proxy for reviewer A7.\nI took this over.",
            AuthorKind::Person,
        ),
        (
            "> *(Drafted by model 5, per Ada)*\n\nI disagree.",
            AuthorKind::Person,
        ),
        (
            "I disagree with this:\n\n > *(Drafted by model 5, per Ada)*",
            AuthorKind::Person,
        ),
    ] {
        let reason = match kind {
            AuthorKind::Agent => Reason::Agent,
            _ => Reason::Person,
        };
        assert_eq!(
            rule.verdict(&comment("ada", "User", text)),
            verdict(kind == AuthorKind::Person, reason, kind),
            "{text:?}"
        );
        assert_eq!(
            authors.kind("ada", Some("User"), text, None),
            kind,
            "{text:?}"
        );
    }
    Ok(())
}

/// A text whose lines were joined into one is signed when it starts with a signature, also one
/// that holds a `*` and ends before the text does, whatever white space follows it.
#[test]
fn a_joined_text_is_signed_by_a_pattern_it_starts_with() -> Result<()> {
    let authors = Eligibility::configured(&tree_config(&format!(
        "{RULED}agent_signatures = [\"Posted for * by an agent\"]\n"
    ))?)?
    .github_agents();
    for (text, kind) in [
        (
            "Posted for Ada by an agent Two cuts, then I appr",
            AuthorKind::Agent,
        ),
        (
            "Posted for Ada by an agent\u{a0} Two cuts, then I appr",
            AuthorKind::Agent,
        ),
        (
            "Posted for Ada by an agents' friend Two cuts",
            AuthorKind::Person,
        ),
    ] {
        assert_eq!(
            authors.kind("ada", Some("User"), text, Some("END")),
            kind,
            "{text:?}"
        );
    }
    Ok(())
}

/// A comment that the context source's program cut short is signed by its first line, or by the
/// whole text's last line, which the program gives apart. One whose lines it joined into one is
/// signed by the words it starts with. Controls: a first line that goes on after the signature or
/// is indented as code, a longer first word, a signature within the text, and a bot's text, which
/// stays a bot's.
#[test]
fn a_cut_comment_is_signed_by_its_start_or_by_its_last_line() -> Result<()> {
    let authors = signed_rule()?.github_agents();
    for (login, text, ending, kind) in [
        (
            "ada",
            format!("{SIGNATURE} Two cuts, then I appr"),
            Some("END"),
            AuthorKind::Agent,
        ),
        (
            "ada",
            format!("\r\n {SIGNATURE}\r\nTwo cuts, then I appr"),
            Some("END"),
            AuthorKind::Agent,
        ),
        (
            "ada",
            format!("{SIGNATURE} is what an agent posts first.\nTwo cuts."),
            Some("Two cuts."),
            AuthorKind::Person,
        ),
        (
            "ada",
            format!("    {SIGNATURE}\n\nThis is the line to post first."),
            Some("This is the line to post first."),
            AuthorKind::Person,
        ),
        (
            "ada",
            "Two cuts, then I appr".to_owned(),
            Some(SIGNATURE),
            AuthorKind::Agent,
        ),
        (
            "ada",
            format!("Two cuts.\n{SIGNATURE}"),
            None,
            AuthorKind::Agent,
        ),
        (
            "ada",
            format!("{SIGNATURE}s are lines that agents post."),
            Some("END"),
            AuthorKind::Person,
        ),
        (
            "ada",
            format!("Two cuts. {SIGNATURE} I took this over."),
            Some("END"),
            AuthorKind::Person,
        ),
        (
            "build-bot[bot]",
            format!("{SIGNATURE} Built."),
            None,
            AuthorKind::Bot,
        ),
    ] {
        assert_eq!(
            authors.kind(login, Some("User"), &text, ending),
            kind,
            "{login}: {text:?}"
        );
    }
    Ok(())
}

/// A GitHub source the rule does not judge reads the one person's signatures, as it reads their
/// agent patterns.
#[test]
fn an_unjudged_github_source_reads_the_one_person_s_signatures() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(&format!(
        "{RULED}agent_signatures = [\"{SIGNATURE}\"]\n\n[[sources]]\nid = \"github-other\"\nkind = \"github\"\nscheme = \"gh-other\"\n"
    ))?)?;
    let mut signed = comment("ada", "User", &format!("Approved.\n{SIGNATURE}"));
    signed.pointer = "gh-other:example-org/tasks#7/comment/11".to_owned();
    assert_eq!(
        rule.verdict(&signed),
        verdict(true, Reason::NotRuled, AuthorKind::Agent)
    );
    Ok(())
}

/// GitHub ends each notification mail with its own footer, so mail is told by its sender alone,
/// even a mail whose text ends with a signature.
#[test]
fn a_signature_signs_no_mail() -> Result<()> {
    let rule = Eligibility::configured(&tree_config(&format!(
        "{RULED}agent_signatures = [\"{SIGNATURE}\"]\n\n[[sources]]\nid = \"mail\"\nkind = \"gmail\"\n"
    ))?)?;
    let mut mail = from("ada");
    mail.text = format!("Approved.\n{SIGNATURE}");
    assert_eq!(
        rule.verdict(&mail),
        verdict(true, Reason::NotRuled, AuthorKind::Person)
    );
    Ok(())
}

/// A signature that no trimmed line can equal signs nothing, so the tree is refused.
#[test]
fn a_signature_no_line_can_equal_is_refused() -> Result<()> {
    for bad in [
        "",
        "  ",
        " -- agent",
        "-- agent ",
        "> -- agent",
        "a\\nb",
        "a\\rb",
    ] {
        let config = tree_config(&format!("{RULED}agent_signatures = [\"{bad}\"]\n"))?;
        let error = Eligibility::configured(&config)
            .err()
            .map(|error| format!("{error:#}"))
            .unwrap_or_default();
        assert!(error.contains("agent_signatures"), "{bad:?}: {error}");
    }
    let config = tree_config(&format!("{RULED}agent_signatures = \"-- agent\"\n"))?;
    let error = Eligibility::configured(&config)
        .err()
        .map(|error| format!("{error:#}"))
        .unwrap_or_default();
    assert!(error.contains("agent_signatures"), "{error}");
    Ok(())
}
