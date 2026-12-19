//! Human-readable rendering for records captured in a fetch window.

use crate::eligibility::Eligibility;
use crate::record;
use crate::windows::SourcedRecord;

/// Renders window records grouped by their configured source, each author named with its kind
/// as `eligibility` tells it ([`record::render`]).
#[must_use]
pub fn window(records: &[SourcedRecord], eligibility: &Eligibility) -> String {
    let mut rendered = String::new();
    let mut source: Option<&str> = None;
    for sourced in records {
        if source != Some(sourced.source.as_str()) {
            if !rendered.is_empty() {
                rendered.push('\n');
            }
            rendered.push_str("# ");
            rendered.push_str(&sourced.source);
            rendered.push_str("\n\n");
            source = Some(&sourced.source);
        }
        rendered.push_str(&record::render(
            &sourced.record,
            eligibility.author_kind(&sourced.record),
        ));
        rendered.push_str("\n\n");
    }
    rendered
}

#[cfg(test)]
mod tests {
    use anyhow::{Context as _, Result};
    use serde_json::{json, Value};

    use super::window;
    use crate::config::TreeConfig;
    use crate::eligibility::Eligibility;
    use crate::record::Record;
    use crate::windows::SourcedRecord;

    fn sourced(source: &str, pointer: &str, author: &str, raw: Value) -> SourcedRecord {
        SourcedRecord {
            source: source.to_owned(),
            record: Record {
                pointer: pointer.to_owned(),
                stream: "example".to_owned(),
                ts: chrono::DateTime::UNIX_EPOCH,
                label: None,
                author: Some(author.to_owned()),
                author_id: None,
                thread: None,
                title: None,
                url: None,
                text: "A message.".to_owned(),
                aliases: Vec::new(),
                context: false,
                raw,
            },
        }
    }

    /// A window's `rendered.md` names each agent's and bot's message with its author's kind,
    /// and a person's as it always has.
    #[test]
    fn a_window_names_each_bot_and_agent_author_with_its_kind() -> Result<()> {
        let config: TreeConfig = toml::from_str(concat!(
            "version = 1\nid = \"example\"\n\n",
            "[[sources]]\nid = \"slack\"\nkind = \"slack\"\n\n",
            "[[sources]]\nid = \"github\"\nkind = \"github\"\n",
            "person_login = \"example-person\"\nagent_logins = [\"*-agent\"]\n",
        ))
        .context("parsing the test configuration")?;
        let rendered = window(
            &[
                sourced(
                    "slack",
                    "slack:C0EXAMPLE01/1.000",
                    "example-reports",
                    json!({"user": "U0EXAMPLEB", "bot_id": "B0EXAMPLE1"}),
                ),
                sourced(
                    "slack",
                    "slack:C0EXAMPLE01/2.000",
                    "Grace Hopper",
                    json!({"user": "U0EXAMPLEA"}),
                ),
                sourced(
                    "github",
                    "github:example-org/tasks#7/comment/1",
                    "example-implementer[bot]",
                    json!({"author_type": "Bot"}),
                ),
                sourced(
                    "github",
                    "github:example-org/tasks#7/comment/2",
                    "ci-agent",
                    json!({"author_type": "User"}),
                ),
            ],
            &Eligibility::configured(&config)?,
        );
        let authors: Vec<&str> = rendered
            .lines()
            .filter(|line| line.starts_with('['))
            .collect();
        assert_eq!(
            authors,
            [
                "[1970-01-01T00:00:00+00:00] example-reports (bot) [top-level]",
                "[1970-01-01T00:00:00+00:00] Grace Hopper [top-level]",
                "[1970-01-01T00:00:00+00:00] example-implementer[bot] (bot) [top-level]",
                "[1970-01-01T00:00:00+00:00] ci-agent (agent) [top-level]",
            ],
            "{rendered}"
        );
        Ok(())
    }
}
