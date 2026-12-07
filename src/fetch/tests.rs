//! Unit tests for the fetch.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::eligible_records;
use crate::config::TreeConfig;
use crate::eligibility::Eligibility;
use crate::record::Record;

fn record(pointer: &str, label: &str, author: &str, raw: Value) -> Record {
    Record {
        pointer: pointer.to_owned(),
        stream: "github:example-org/tasks".to_owned(),
        ts: DateTime::<Utc>::UNIX_EPOCH,
        label: Some(label.to_owned()),
        author: Some(author.to_owned()),
        author_id: None,
        thread: None,
        title: None,
        url: None,
        text: "a message".to_owned(),
        aliases: Vec::new(),
        context: false,
        raw,
    }
}

#[test]
fn eligible_records_drops_what_the_rule_refuses_and_counts_it() -> Result<()> {
    let config: TreeConfig = toml::from_str(concat!(
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\n",
        "person_login = \"example-person\"\n"
    ))?;
    let rule = Eligibility::configured(&config)?;
    let (kept, refused) = eligible_records(
        vec![
            record(
                "github:example-org/tasks#7/comment/11",
                "comment",
                "ada",
                json!({"author_type": "User"}),
            ),
            record(
                "github:example-org/tasks#7/comment/12",
                "comment",
                "example-reviewer[bot]",
                json!({"author_type": "Bot"}),
            ),
            record(
                "github:example-org/tasks@d56570d",
                "commit",
                "ada",
                Value::Null,
            ),
        ],
        &rule,
    );
    assert_eq!(
        kept.iter()
            .map(|record| record.pointer.as_str())
            .collect::<Vec<_>>(),
        vec!["github:example-org/tasks#7/comment/11"]
    );
    assert_eq!(refused, 2);
    let (all, none) = eligible_records(kept, &Eligibility::off());
    assert_eq!((all.len(), none), (1, 0));
    Ok(())
}
