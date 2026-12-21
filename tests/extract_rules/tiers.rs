//! A new quote's tier comes from its message, never from the model: 3 for what an agent or a
//! calendar wrote and for generated notes and transcripts, 2 for a colleague by a fact
//! `extract.toml` holds, and 1 for anyone else, a colleague's own Drive document among them.

use anyhow::Result;
use serde_json::json;

use ctx_memory::eligibility::AuthorKind;
use ctx_memory::extract::tier::{tier, Facts};
use ctx_memory::extract_toml::Config;
use ctx_memory::unit::Cited;

fn settings(tiers: &serde_json::Value) -> Result<Config> {
    Config::from_json(&json!({"tiers": tiers, "meetings": {"transcript_streams": ["meet"]}}))
}

fn colleagues() -> serde_json::Value {
    json!({
        "email_domains": ["example.com"],
        "github_user_ids": ["583231"],
        "github_logins": ["kim-lee"],
        "slack_user_ids": ["U0KIM"]
    })
}

fn facts<'a>(
    kind: &'a str,
    stream: &'a str,
    author: Option<&'a str>,
    author_id: Option<&'a str>,
) -> Facts<'a> {
    Facts {
        kind: Some(kind),
        stream,
        author,
        author_id,
        gmail_relay: None,
        author_kind: AuthorKind::Person,
        title: None,
    }
}

#[test]
fn a_quote_s_tier_comes_from_its_message() -> Result<()> {
    let config = settings(&colleagues())?;
    let agent = Facts {
        author_kind: AuthorKind::Agent,
        ..facts(
            "github",
            "github:example-org/widgets",
            Some("build-agent"),
            Some("9"),
        )
    };
    let notes = Facts {
        title: Some("Weekly sync  - 2026/10/30 10:28 PDT - Notes by Gemini"),
        ..facts("drive", "drive", Some("Kim Lee"), None)
    };
    let transcript = facts("drive", "meet", Some("Kim Lee"), None);
    let event = facts("calendar", "primary", Some("kim@example.com"), None);
    let mail = facts("gmail", "gmail", Some("Kim Lee <kim@example.com>"), None);
    let comment = facts(
        "github",
        "github:example-org/widgets",
        Some("kim-lee"),
        Some("583231"),
    );
    let issue_event = facts(
        "github",
        "github:example-org/widgets",
        Some("kim-lee"),
        None,
    );
    let slack = facts("slack", "C0EXAMPLE01", Some("Kim Lee"), Some("U0KIM"));
    let counterparty = facts("slack", "C0EXAMPLE01", Some("Ana Ortiz"), Some("U0ANA"));
    let document = Facts {
        title: Some("Release plan"),
        ..facts("drive", "drive", Some("Kim Lee"), None)
    };
    let namesake = facts("slack", "C0EXAMPLE01", Some("Kim Lee"), Some("U0IMPOSTOR"));
    for (name, message, expected) in [
        ("an agent", &agent, 3),
        ("Gemini notes", &notes, 3),
        ("a meet transcript", &transcript, 3),
        ("a Calendar event", &event, 3),
        ("a colleague's address", &mail, 2),
        ("a colleague's GitHub id", &comment, 2),
        ("a colleague's GitHub login with no id", &issue_event, 2),
        ("a colleague's Slack id", &slack, 2),
        ("a counterparty", &counterparty, 1),
        ("a colleague's own Drive document", &document, 1),
        ("a colleague's display name with another id", &namesake, 1),
    ] {
        assert_eq!(tier(message, &config), expected, "{name}");
    }
    // The same facts, read from a cited excerpt's `kind`, `author_kind` and `author_id`.
    let cited = |kind: &str, author_kind: &str, author_id: Option<&str>| -> Result<Cited> {
        Ok(serde_json::from_value(json!({
            "pointer": "github:example-org/gears#3/comment/401", "cited_by": ["r1"],
            "ts": "2026-10-30T10:00:00Z", "stream": "github:example-org/gears", "kind": kind,
            "author": "kim-lee", "author_id": author_id, "author_kind": author_kind,
            "excerpt": "The farm built it.", "eligible": author_kind == "person"
        }))?)
    };
    for (name, excerpt, expected) in [
        (
            "an agent's excerpt",
            cited("github", "agent", Some("9"))?,
            3,
        ),
        (
            "a colleague's excerpt",
            cited("github", "person", Some("583231"))?,
            2,
        ),
        (
            "a counterparty's excerpt",
            cited("github", "person", Some("1"))?,
            1,
        ),
    ] {
        assert_eq!(
            tier(&Facts::of_cited(&excerpt), &config),
            expected,
            "{name}"
        );
    }
    // Controls: without the colleague's numeric GitHub id, or Slack id, their quote is a
    // counterparty's.
    let mut without = colleagues();
    if let Some(tiers) = without.as_object_mut() {
        tiers.insert("github_user_ids".to_owned(), json!([]));
        tiers.insert("slack_user_ids".to_owned(), json!([]));
    }
    let without = settings(&without)?;
    assert_eq!(tier(&comment, &without), 1);
    assert_eq!(tier(&slack, &without), 1);
    Ok(())
}
