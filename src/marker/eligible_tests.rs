//! What `ctx pending` leaves out under the eligibility rule: the messages it refuses, in windows
//! fetched before the rule existed, whose files are never rewritten.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use chrono::{DateTime, TimeZone as _, Utc};
use serde_json::{json, Value};

use super::{page_in, pending_in, Pending, Serving};
use crate::config::{DataDir, TreeConfig};
use crate::delta::{Delta, NewMessage};
use crate::eligibility::{AuthorKind, Eligibility};
use crate::exclude::Exclusion;
use crate::record::Record;
use crate::windows::{Manifest, SourcedRecord, Status};

const WINDOW: &str = "20261030T020000Z-0000";

static NEXT: AtomicUsize = AtomicUsize::new(0);
static OFF: Eligibility = Eligibility::off();

fn scratch() -> Result<PathBuf> {
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-eligible-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

fn ruled() -> Result<Eligibility> {
    let config: TreeConfig = toml::from_str(
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
    )?;
    Eligibility::configured(&config)
}

fn serving<'a>(
    exclusion: &'a Exclusion,
    eligibility: &'a Eligibility,
    page_messages: usize,
) -> Serving<'a> {
    Serving {
        exclusion,
        eligibility,
        budget: usize::MAX,
        page_messages,
        served: None,
    }
}

fn time(minute: u32) -> Result<DateTime<Utc>> {
    Utc.with_ymd_and_hms(2026, 10, 30, 1, minute, 0)
        .single()
        .context("a valid test time")
}

/// One message of the window: its pointer, who wrote it, and GitHub's kind of that account.
struct Message {
    pointer: &'static str,
    author: &'static str,
    kind: Value,
}

const fn message(pointer: &'static str, author: &'static str, kind: Value) -> Message {
    Message {
        pointer,
        author,
        kind,
    }
}

/// Writes window `WINDOW` whose records and delta list `messages`, a minute apart, as a fetch
/// before the rule wrote them; returns the bytes of its `delta.json`.
fn window(data: &DataDir, messages: &[Message]) -> Result<Vec<u8>> {
    let end = time(59)?;
    let dir = data.windows().join(WINDOW);
    std::fs::create_dir_all(&dir)?;
    let manifest = Manifest {
        version: 1,
        window: WINDOW.to_owned(),
        generated_at: end,
        window_end: end,
        sources: BTreeMap::new(),
        warnings: Vec::new(),
        exit_status: Status::Ok,
        replay_of: None,
        replay_cohort: None,
    };
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    let mut records = Vec::new();
    let mut new_messages = Vec::new();
    for (minute, listed) in (0_u32..).zip(messages) {
        let label = if listed.pointer.contains('@') {
            "commit"
        } else {
            "comment"
        };
        let record = Record {
            pointer: listed.pointer.to_owned(),
            stream: "github:example-org/tasks".to_owned(),
            ts: time(minute)?,
            label: Some(label.to_owned()),
            author: Some(listed.author.to_owned()),
            author_id: None,
            thread: None,
            title: None,
            url: None,
            text: "a message".to_owned(),
            aliases: Vec::new(),
            context: false,
            raw: json!({"author_type": listed.kind}),
        };
        serde_json::to_writer(
            &mut records,
            &SourcedRecord {
                source: "github".to_owned(),
                record,
            },
        )?;
        records.push(b'\n');
        new_messages.push(NewMessage {
            pointer: listed.pointer.to_owned(),
            label: Some(label.to_owned()),
            ts: time(minute)?,
            author: Some(listed.author.to_owned()),
            author_kind: AuthorKind::Unknown,
            is_reply: false,
            thread: None,
            excerpt: "a message".to_owned(),
            matches: Vec::new(),
        });
    }
    std::fs::write(dir.join("records.jsonl"), records)?;
    std::fs::write(dir.join("rendered.md"), b"# window\n")?;
    let delta = serde_json::to_vec(&Delta {
        version: 1,
        window: WINDOW.to_owned(),
        window_end: end,
        generated_at: end,
        previous_window: None,
        new_messages,
        unreviewed: Vec::new(),
        closed_since_previous: Vec::new(),
        opened_since_previous: Vec::new(),
        omitted_messages: None,
        omitted_changes: None,
    })?;
    std::fs::write(dir.join("delta.json"), &delta)?;
    Ok(delta)
}

fn listed(pending: &Pending) -> Vec<String> {
    pending.delta.as_ref().map_or_default(|delta| {
        delta
            .new_messages
            .iter()
            .map(|message| message.pointer.clone())
            .collect()
    })
}

#[test]
fn an_ineligible_message_never_appears_in_a_pending_delta() -> Result<()> {
    let root = scratch()?;
    let data = DataDir::new(root.clone());
    let written = window(
        &data,
        &[
            message(
                "github:example-org/tasks#7/comment/11",
                "ada",
                json!("User"),
            ),
            message(
                "github:example-org/tasks#7/comment/12",
                "example-reviewer[bot]",
                json!("Bot"),
            ),
            message("github:example-org/tasks@d56570d", "ada", Value::Null),
        ],
    )?;
    let exclusion = Exclusion::default();
    let rule = ruled()?;
    let under_rule = pending_in(&data, None, &serving(&exclusion, &rule, usize::MAX))?;
    let without = pending_in(&data, None, &serving(&exclusion, &OFF, usize::MAX))?;
    let after = std::fs::read(data.windows().join(WINDOW).join("delta.json"))?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        listed(&under_rule),
        vec!["github:example-org/tasks#7/comment/11".to_owned()]
    );
    assert_eq!(listed(&without).len(), 3, "control: the rule off lists all");
    assert_eq!(after, written, "the window's delta.json is not rewritten");
    Ok(())
}

#[test]
fn a_page_ending_at_a_message_the_rule_drops_is_still_recorded() -> Result<()> {
    let root = scratch()?;
    let data = DataDir::new(root.clone());
    window(
        &data,
        &[
            message(
                "github:example-org/tasks#7/comment/11",
                "ada",
                json!("User"),
            ),
            message(
                "github:example-org/tasks#7/comment/12",
                "example-reviewer[bot]",
                json!("Bot"),
            ),
            message(
                "github:example-org/tasks#7/comment/13",
                "ada",
                json!("User"),
            ),
            message(
                "github:example-org/tasks#7/comment/14",
                "ada",
                json!("User"),
            ),
        ],
    )?;
    let exclusion = Exclusion::default();
    let rule = ruled()?;
    // A page of two, listed before the rule turned on, ends at the bot's comment.
    let first = pending_in(&data, None, &serving(&exclusion, &OFF, 2))?;
    let ends_at = first
        .windows
        .first()
        .and_then(|window| window.page.as_ref())
        .and_then(|page| page.ends_at.clone())
        .context("the first answer lists a page")?;
    let recorded = page_in(
        &data,
        WINDOW,
        &ends_at,
        "test",
        &serving(&exclusion, &rule, 2),
    );
    let next = pending_in(&data, None, &serving(&exclusion, &rule, 2))?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(ends_at, "github:example-org/tasks#7/comment/12");
    assert!(recorded.is_ok(), "{recorded:?}");
    assert_eq!(
        listed(&next),
        vec![
            "github:example-org/tasks#7/comment/13".to_owned(),
            "github:example-org/tasks#7/comment/14".to_owned(),
        ]
    );
    Ok(())
}

#[test]
fn open_flag_replies_obey_the_rule_and_empty_flags_disappear() -> Result<()> {
    let root = scratch()?;
    let data = DataDir::new(root.clone());
    window(
        &data,
        &[
            message(
                "github:example-org/tasks#7/comment/11",
                "ada",
                json!("User"),
            ),
            message(
                "github:example-org/tasks#7/comment/12",
                "example-reviewer[bot]",
                json!("Bot"),
            ),
        ],
    )?;
    let path = data.windows().join(WINDOW).join("delta.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let replies = value
        .get("new_messages")
        .and_then(Value::as_array)
        .context("messages")?
        .iter()
        .map(|message| {
            json!({
                "pointer": message["pointer"], "ts": message["ts"], "author": message["author"],
                "excerpt": message["excerpt"], "how": "thread"
            })
        })
        .collect::<Vec<_>>();
    let bot = replies.get(1).context("bot reply")?;
    *value.get_mut("unreviewed").context("unreviewed")? = json!([
        {"record":"decisions/shared.md","kind":"decision","status":"open","title":"shared","owner":null,"last_reviewed":null,"replies":replies},
        {"record":"decisions/bot.md","kind":"decision","status":"open","title":"bot","owner":null,"last_reviewed":null,"replies":[bot]}
    ]);
    std::fs::write(&path, serde_json::to_vec(&value)?)?;
    let exclusion = Exclusion::default();
    let rule = ruled()?;
    let answer = pending_in(&data, None, &serving(&exclusion, &rule, usize::MAX))?;
    let delta = answer.delta.context("a pending delta")?;
    assert_eq!(delta.unreviewed.len(), 1);
    let flag = delta.unreviewed.first().context("kept flag")?;
    assert_eq!(flag.replies.len(), 1);
    assert_eq!(
        flag.replies.first().context("kept reply")?.pointer,
        "github:example-org/tasks#7/comment/11"
    );
    assert_eq!(std::fs::read(&path)?, serde_json::to_vec(&value)?);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

/// A message a window's delta lists twice is one new message of the window, and its reply
/// under the open record it matched, which that delta names twice too, is one reply. Control:
/// the window's `delta.json` still names both.
#[test]
fn a_message_the_delta_lists_twice_is_one_message_with_one_reply() -> Result<()> {
    let root = scratch()?;
    let data = DataDir::new(root.clone());
    window(
        &data,
        &[message(
            "github:example-org/tasks#7/comment/11",
            "ada",
            json!("User"),
        )],
    )?;
    let path = data.windows().join(WINDOW).join("delta.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let messages = value
        .get_mut("new_messages")
        .and_then(Value::as_array_mut)
        .context("messages")?;
    let first = messages.first().cloned().context("the message")?;
    messages.push(first.clone());
    let field = |name: &str| first.get(name).cloned().unwrap_or_default();
    let reply = json!({
        "pointer": field("pointer"), "ts": field("ts"), "author": field("author"),
        "excerpt": field("excerpt"), "how": "thread"
    });
    *value.get_mut("unreviewed").context("unreviewed")? = json!([
        {"record":"decisions/shared.md","kind":"decision","status":"open","title":"shared","owner":null,"last_reviewed":null,"replies":[reply, reply]}
    ]);
    let written = serde_json::to_vec(&value)?;
    std::fs::write(&path, &written)?;
    let exclusion = Exclusion::default();
    let answer = pending_in(&data, None, &serving(&exclusion, &OFF, usize::MAX))?;
    let after = std::fs::read(&path)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        answer.windows.first().map(|window| window.new_messages),
        Some(1)
    );
    assert_eq!(
        listed(&answer),
        vec!["github:example-org/tasks#7/comment/11".to_owned()]
    );
    let delta = answer.delta.context("a pending delta")?;
    assert_eq!(
        delta.unreviewed.first().map(|flag| flag.replies.len()),
        Some(1)
    );
    assert_eq!(after, written, "the window's delta.json is not rewritten");
    Ok(())
}
