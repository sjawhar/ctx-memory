//! The content net's variables in the environment of the process that runs the Gmail, Drive and
//! Calendar sources: each drops an item whose text names an excluded key or term before it is a
//! record.

use anyhow::Result;
use ctx_memory::source::{self, Request};
use serde_json::{json, Value};

use crate::drive::{document, listing, text_of};
use crate::fixtures::{fetch_request, remove_scratch, run_conformance, scratch, source_spec};
use crate::gmail::{gmail_message, mailbox};
use crate::support::fake_google::{clear_google_environment, FakeGoogle, McpReply, McpRoute};

/// The variable the tests that name no other set: the keys of the content net.
const KEYS: &[(&str, &str)] = &[("CTX_EXCLUDE_KEYS", "OTHER,SYNTH")];

/// One built-in source's run: its kind, scheme, `[[sources]]` settings and request
/// configuration, the stream and cursor it starts from, what the fake Google's MCP servers
/// answer, and the variables an excluding run sets.
struct Run<'a> {
    kind: &'a str,
    scheme: &'a str,
    settings: &'a str,
    config: Value,
    cursor: Option<(&'a str, &'a str)>,
    routes: Vec<McpRoute>,
    variables: &'a [(&'a str, &'a str)],
}

impl Run<'_> {
    /// Runs the source once, with `variables` set when `excluded`, and returns the pointers it
    /// stored, sorted.
    fn stored(self, excluded: bool) -> Result<Vec<String>> {
        let root = scratch(&format!("content-net-{}-{excluded}", self.kind))?;
        let server = FakeGoogle::start_mcp(self.routes)?;
        server.use_in_environment("ya29.content-net-test");
        ctx_memory::source::enable_content_net();
        if excluded {
            for (name, value) in self.variables {
                std::env::set_var(name, value);
            }
        }
        let outcome = (|| {
            let spec = source_spec(self.kind, self.settings)?;
            let mut request = fetch_request(&root, self.kind, self.scheme, self.config)?;
            if let (Request::Fetch(fetch), Some((stream, at))) = (&mut request, self.cursor) {
                fetch.cursors.insert(stream.to_owned(), at.to_owned());
            }
            let source = source::open(&spec, self.scheme)?;
            anyhow::Ok(run_conformance(source.as_ref(), &request))
        })();
        for (name, _) in self.variables {
            std::env::remove_var(name);
        }
        clear_google_environment();
        remove_scratch(&root)?;
        let outcome = outcome?;
        assert!(!outcome.has_errors(), "{}: {:#?}", self.kind, outcome.error);
        let mut pointers = outcome
            .records
            .iter()
            .map(|record| record.pointer.clone())
            .collect::<Vec<_>>();
        pointers.sort();
        Ok(pointers)
    }
}

/// The mailbox whose search lists one message of each `(id, subject)`, received in the hour
/// before the window end.
fn mail(messages: &[(&str, &str)]) -> Result<Vec<McpRoute>> {
    let messages = messages
        .iter()
        .map(|(id, subject)| gmail_message(id, "2026-10-25T16:00:00Z", subject, "first"))
        .collect::<Result<Vec<_>>>()?;
    Ok(mailbox(&messages.iter().collect::<Vec<_>>()))
}

/// The Gmail source drops, from what its search lists, a message whose subject names an excluded
/// issue. Control: without the variable it stores it.
#[test]
fn gmail_drops_mail_that_names_a_key_the_environment_excludes() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    for excluded in [true, false] {
        let stored = Run {
            kind: "gmail",
            scheme: "gmail",
            settings: "",
            config: json!({}),
            cursor: Some(("me", "2026-10-24T00:00:00Z;")),
            variables: KEYS,
            routes: mail(&[
                ("dddddddddddddddd", "Re: SYNTH-12 rollout"),
                ("aaaaaaaaaaaaaaaa", "Lunch"),
            ])?,
        }
        .stored(excluded)?;
        let want: &[&str] = if excluded {
            &["gmail:aaaaaaaaaaaaaaaa"]
        } else {
            &["gmail:aaaaaaaaaaaaaaaa", "gmail:dddddddddddddddd"]
        };
        assert_eq!(stored, want, "excluded: {excluded}");
    }
    Ok(())
}

/// The Gmail source drops, from what its search lists, a message that names a repository
/// `CTX_EXCLUDE_REPOSITORIES` names, and one that names a phrase `CTX_EXCLUDE_TERMS` names, as a
/// deployment sets them, the one from its committed lists and the other from a secret. Control:
/// without the variables it stores all three.
#[test]
fn gmail_drops_mail_that_names_a_term_the_environment_excludes() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    for excluded in [true, false] {
        let stored = Run {
            kind: "gmail",
            scheme: "gmail",
            settings: "",
            config: json!({}),
            cursor: Some(("me", "2026-10-24T00:00:00Z;")),
            variables: &[
                ("CTX_EXCLUDE_REPOSITORIES", "example-org/synth"),
                ("CTX_EXCLUDE_TERMS", "Project Falcon"),
            ],
            routes: mail(&[
                ("dddddddddddddddd", "[example-org/synth] CI failed"),
                ("eeeeeeeeeeeeeeee", "Project Falcon notes"),
                ("aaaaaaaaaaaaaaaa", "[example-org/public-repo] CI failed"),
            ])?,
        }
        .stored(excluded)?;
        let want: &[&str] = if excluded {
            &["gmail:aaaaaaaaaaaaaaaa"]
        } else {
            &[
                "gmail:aaaaaaaaaaaaaaaa",
                "gmail:dddddddddddddddd",
                "gmail:eeeeeeeeeeeeeeee",
            ]
        };
        assert_eq!(stored, want, "excluded: {excluded}");
    }
    Ok(())
}

/// The Drive source drops, from a first fetch's listing, a document whose text links into an
/// excluded project. Control: without the variable it stores it.
#[test]
fn drive_drops_a_file_that_names_a_key_the_environment_excludes() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let (notes, plan) = (
        "1WeeklyNotesExample000000000",
        "1QuarterlyPlanExample0000000",
    );
    for excluded in [true, false] {
        let stored = Run {
            kind: "drive",
            scheme: "drive",
            settings: "meet = false\n",
            config: json!({ "meet": false }),
            cursor: None,
            variables: KEYS,
            routes: vec![
                listing(
                    "modifiedTime >",
                    vec![
                        document(notes, "Weekly notes"),
                        document(plan, "Quarterly plan"),
                    ],
                ),
                text_of(notes, "see dispatch://SYNTH/artifact/plan"),
                text_of(plan, "ship in March"),
            ],
        }
        .stored(excluded)?;
        let want: &[&str] = if excluded {
            &["drive:1QuarterlyPlanExample0000000"]
        } else {
            &[
                "drive:1QuarterlyPlanExample0000000",
                "drive:1WeeklyNotesExample000000000",
            ]
        };
        assert_eq!(stored, want, "excluded: {excluded}");
    }
    Ok(())
}

/// The Calendar source drops, from a first fetch's listing by time, an event whose description
/// names an excluded issue. Control: without the variable it stores it.
#[test]
fn calendar_drops_an_event_that_names_a_key_the_environment_excludes() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let event = |id: &str, description: &str| {
        json!({
            "id": id,
            "summary": "Sync",
            "description": description,
            "updated": "2026-10-25T08:00:00Z",
            "start": {"dateTime": "2026-10-25T09:00:00Z"},
            "end": {"dateTime": "2026-10-25T10:00:00Z"}
        })
    };
    for excluded in [true, false] {
        let stored = Run {
            kind: "calendar",
            scheme: "gcal",
            settings: "calendars = [\"primary\"]\n",
            config: json!({ "calendars": ["primary"] }),
            cursor: None,
            variables: KEYS,
            routes: vec![McpRoute::new(
                "calendar",
                "list_events",
                McpReply::Structured(json!({"events": [
                    event("EVENT-SYNTH", "Agenda: SYNTH-12"),
                    event("EVENT-OTHER", "Agenda"),
                ]})),
            )],
        }
        .stored(excluded)?;
        let want: &[&str] = if excluded {
            &["gcal:primary/EVENT-OTHER"]
        } else {
            &["gcal:primary/EVENT-OTHER", "gcal:primary/EVENT-SYNTH"]
        };
        assert_eq!(stored, want, "excluded: {excluded}");
    }
    Ok(())
}
