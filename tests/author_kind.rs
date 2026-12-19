//! What `ctx resolve` prints for a message an agent or a bot wrote: its author line names the
//! author with `(agent)` or `(bot)` after the name, as the eligibility rule tells who wrote it,
//! and a person's author line reads as before. The store keeps the author as the source wrote
//! it, so no stored message changes its version.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use ctx_memory::pointer::Pointer;
use ctx_memory::store::Store;
use serde_json::{json, Value};

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

const WINDOW: &str = "20261025T180000Z-0000";

/// A message an app posted as its bot user: Slack names the user and the bot.
const SLACK_BOT: &str = "slack:C0EXAMPLE01/1792951800.000100";
/// A message an integration posted with no user: Slack's `bot_message` subtype.
const SLACK_INTEGRATION: &str = "slack:C0EXAMPLE01/1792951830.000150";
/// A message a person wrote.
const SLACK_PERSON: &str = "slack:C0EXAMPLE01/1792951860.000200";
const GITHUB_BOT: &str = "github:example-org/widgets#42/comment/1";
const GITHUB_AGENT: &str = "github:example-org/widgets#42/comment/2";
const GITHUB_PERSON: &str = "github:example-org/widgets#42/comment/3";
const MAIL_BOT: &str = "gmail:aaaaaaaaaaaaaaaa";
const MAIL_PERSON: &str = "gmail:bbbbbbbbbbbbbbbb";

fn scratch(label: &str) -> Result<PathBuf> {
    let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-author-kind-{label}-test-{}-{suffix}",
        std::process::id()
    ));
    fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

fn remove_scratch(path: &Path) -> Result<()> {
    fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

fn write(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::write(path, content).with_context(|| format!("writing {}", path.display()))
}

/// One Slack message as a window's `records.jsonl` holds it, `raw` being Slack's own message.
fn slack(pointer: &str, ts: &str, author: (Option<&str>, &str), raw: &Value) -> Value {
    json!({
        "source": "slack",
        "record": {
            "pointer": pointer,
            "stream": "C0EXAMPLE01",
            "ts": ts,
            "label": "#general",
            "author": author.1,
            "author_id": author.0,
            "text": raw.get("text"),
            "aliases": [pointer.rsplit_once('/').map_or(pointer, |(_, ts)| ts)],
            "raw": raw,
        }
    })
}

/// One GitHub comment as a window's `records.jsonl` holds it: GitHub's kind of the account
/// that wrote it is its `raw.author_type`.
fn github(pointer: &str, ts: &str, login: &str, account: &str, text: &str) -> Value {
    json!({
        "source": "github",
        "record": {
            "pointer": pointer,
            "stream": "github:example-org/widgets",
            "ts": ts,
            "label": "comment",
            "author": login,
            "text": text,
            "raw": {"author_type": account},
        }
    })
}

/// One GitHub notification mail as a window's `records.jsonl` holds it: the mail's `From` is
/// its author, and `X-GitHub-Sender` names the account that acted.
fn mail(pointer: &str, ts: &str, sender: &str, text: &str) -> Value {
    let id = pointer.trim_start_matches("gmail:");
    json!({
        "source": "mail",
        "record": {
            "pointer": pointer,
            "stream": "me",
            "ts": ts,
            "label": "gmail",
            "author": format!("{sender} <notifications@github.com>"),
            "thread": format!("gmail:thread/{id}"),
            "title": "Re: [example-org/widgets] A change (#42)",
            "text": text,
            "raw": {"id": id, "threadId": id, "payload": {"headers": [
                {"name": "X-GitHub-Reason", "value": "mention"},
                {"name": "X-GitHub-Sender", "value": sender},
            ]}},
        }
    })
}

/// A tree that reads Slack, GitHub under the eligibility rule with one agent pattern, and
/// GitHub's notification mail under the same rule, and one window that holds a message of
/// each kind of author from each source, with the delta a fetch wrote for it.
fn fixture(root: &Path) -> Result<()> {
    write(
        &root.join("tree/ctx.toml"),
        &format!(
            concat!(
                "version = 1\nid = \"example\"\ndata_dir = {:?}\n\n",
                "[[sources]]\nid = \"slack\"\nkind = \"slack\"\n\n",
                "[[sources]]\nid = \"github\"\nkind = \"github\"\n",
                "person_login = \"example-person\"\nagent_logins = [\"*-example-agent\"]\n\n",
                "[[sources]]\nid = \"mail\"\nkind = \"gmail\"\n",
                "github_notification_rule = \"eligible-only\"\n",
            ),
            root.join("data").display().to_string()
        ),
    )?;
    let dir = root.join("data/windows").join(WINDOW);
    write(
        &dir.join("manifest.json"),
        &format!(
            "{{\"version\":1,\"window\":\"{WINDOW}\",\"generated_at\":\"2026-10-25T18:00:00Z\",\"window_end\":\"2026-10-25T18:00:00Z\",\"sources\":{{}},\"warnings\":[],\"exit_status\":\"ok\"}}"
        ),
    )?;
    let records = [
        slack(
            SLACK_BOT,
            "2026-10-25T12:10:00Z",
            (Some("U0EXAMPLEB"), "example-reports"),
            &json!({
                "ts": "1792951800.000100",
                "user": "U0EXAMPLEB",
                "bot_id": "B0EXAMPLE1",
                "app_id": "A0EXAMPLE1",
                "bot_profile": {"id": "B0EXAMPLE1", "name": "example-reports"},
                "text": "Runner minutes yesterday: 1,200.",
            }),
        ),
        slack(
            SLACK_INTEGRATION,
            "2026-10-25T12:10:30Z",
            (None, "unknown"),
            &json!({
                "ts": "1792951830.000150",
                "subtype": "bot_message",
                "username": "example-deploys",
                "text": "Deploy finished.",
            }),
        ),
        slack(
            SLACK_PERSON,
            "2026-10-25T12:11:00Z",
            (Some("U0EXAMPLEA"), "Grace Hopper"),
            &json!({"ts": "1792951860.000200", "user": "U0EXAMPLEA", "text": "I can look."}),
        ),
        github(
            GITHUB_BOT,
            "2026-10-25T12:20:00Z",
            "build-bot[bot]",
            "Bot",
            "@example-person the build passed.",
        ),
        github(
            GITHUB_AGENT,
            "2026-10-25T12:21:00Z",
            "ci-example-agent",
            "User",
            "@example-person I opened the fix.",
        ),
        github(
            GITHUB_PERSON,
            "2026-10-25T12:22:00Z",
            "example-reviewer",
            "User",
            "Looks right to me.",
        ),
        mail(
            MAIL_BOT,
            "2026-10-25T12:30:00Z",
            "build-bot[bot]",
            "@example-person the build passed.",
        ),
        mail(
            MAIL_PERSON,
            "2026-10-25T12:31:00Z",
            "example-reviewer",
            "@example-person looks right to me.",
        ),
    ];
    let mut jsonl = String::new();
    for line in &records {
        jsonl.push_str(&serde_json::to_string(line)?);
        jsonl.push('\n');
    }
    write(&dir.join("records.jsonl"), &jsonl)?;
    write(&dir.join("rendered.md"), "# window\n")?;
    write(
        &root.join("tree/questions/report.md"),
        "---\ntype: question\nstatus: open\nrevisit_by: 2026-12-01\n---\nWhat the runners cost.\n",
    )?;
    write_delta(&dir, &records)
}

/// The window's delta, as a fetch wrote it: each record a new message, and the two Slack
/// messages replies after the last review of an open question. It names no author's kind.
fn write_delta(dir: &Path, records: &[Value]) -> Result<()> {
    let field = |line: &Value, name: &str| line.pointer(&format!("/record/{name}")).cloned();
    let messages: Vec<Value> = records
        .iter()
        .map(|line| {
            json!({
                "pointer": field(line, "pointer"),
                "label": field(line, "label"),
                "ts": field(line, "ts"),
                "author": field(line, "author"),
                "is_reply": false,
                "thread": null,
                "excerpt": field(line, "text"),
                "matches": [],
            })
        })
        .collect();
    let replies: Vec<Value> = messages
        .iter()
        .filter(|message| {
            [SLACK_BOT, SLACK_PERSON]
                .iter()
                .any(|pointer| message.get("pointer") == Some(&json!(pointer)))
        })
        .map(|message| {
            json!({
                "pointer": message.get("pointer"),
                "ts": message.get("ts"),
                "author": message.get("author"),
                "how": "stream",
                "excerpt": message.get("excerpt"),
            })
        })
        .collect();
    let delta = json!({
        "version": 1,
        "window": WINDOW,
        "window_end": "2026-10-25T18:00:00Z",
        "generated_at": "2026-10-25T18:00:00Z",
        "previous_window": null,
        "new_messages": messages,
        "unreviewed": [{
            "record": "questions/report.md",
            "kind": "question",
            "status": "open",
            "title": "report",
            "owner": null,
            "last_reviewed": null,
            "replies": replies,
        }],
        "closed_since_previous": [],
        "opened_since_previous": [],
    });
    write(&dir.join("delta.json"), &serde_json::to_string(&delta)?)
}

fn ctx(root: &Path, arguments: &[&str]) -> Result<Output> {
    ctx_printing(root, &["--json"], arguments)
}

/// `ctx` with `flags` before the command: `--json` for its JSON answer, none for its text.
fn ctx_printing(root: &Path, flags: &[&str], arguments: &[&str]) -> Result<Output> {
    let tree = root.join("tree");
    let tree = tree.to_str().context("tree path is not valid UTF-8")?;
    Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(flags)
        .args(["--memory", tree])
        .args(arguments)
        .env("CTX_STATE_DIR", root.join("state"))
        .env_remove("CTX_DATA_DIR")
        .env_remove("CTX_SERVER")
        .env_remove("CTX_EXCLUDE_KEYS")
        .env_remove("CTX_EXCLUDE_TERMS")
        .env_remove("CTX_EXCLUDE_REPOSITORIES")
        .env_remove("CTX_EXCLUDE_EMAILS")
        .env("PATH", "/nonexistent")
        .output()
        .with_context(|| format!("running ctx {}", arguments.join(" ")))
}

/// The author line `ctx resolve` prints for each of `pointers`, in order: the first line of
/// each one's text.
fn author_lines(pointers: &[&str]) -> Result<Vec<String>> {
    let root = scratch("lines")?;
    fixture(&root)?;
    let mut arguments = vec!["resolve"];
    arguments.extend_from_slice(pointers);
    let out = ctx(&root, &arguments);
    remove_scratch(&root)?;
    let out = out?;
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    anyhow::ensure!(out.status.success(), "ctx resolve failed: {printed}");
    let value: Value = serde_json::from_slice(&out.stdout).context("decoding ctx resolve")?;
    value
        .pointer("/data/results")
        .and_then(Value::as_array)
        .with_context(|| format!("ctx resolve lists no results: {printed}"))?
        .iter()
        .map(|result| {
            result
                .get("text")
                .and_then(Value::as_str)
                .and_then(|text| text.lines().next())
                .map(str::to_owned)
                .with_context(|| format!("a result has no text: {result}"))
        })
        .collect()
}

#[test]
fn a_slack_bot_s_message_reads_with_its_kind() -> Result<()> {
    assert_eq!(
        author_lines(&[SLACK_BOT, SLACK_INTEGRATION])?,
        [
            "[2026-10-25T12:10:00+00:00] example-reports (bot) [top-level]",
            "[2026-10-25T12:10:30+00:00] unknown (bot) [top-level]",
        ]
    );
    Ok(())
}

#[test]
fn a_github_bot_s_comment_reads_with_its_kind() -> Result<()> {
    assert_eq!(
        author_lines(&[GITHUB_BOT])?,
        ["[2026-10-25T12:20:00+00:00] build-bot[bot] (bot) [top-level]"]
    );
    Ok(())
}

#[test]
fn an_agent_login_s_comment_reads_as_an_agent_s() -> Result<()> {
    assert_eq!(
        author_lines(&[GITHUB_AGENT])?,
        ["[2026-10-25T12:21:00+00:00] ci-example-agent (agent) [top-level]"]
    );
    Ok(())
}

#[test]
fn github_mail_a_bot_sent_reads_with_its_kind() -> Result<()> {
    assert_eq!(
        author_lines(&[MAIL_BOT])?,
        [concat!(
            "[2026-10-25T12:30:00+00:00] build-bot[bot] <notifications@github.com> (bot) ",
            "[reply in thread gmail:thread/aaaaaaaaaaaaaaaa]"
        )]
    );
    Ok(())
}

#[test]
fn a_person_s_message_reads_as_before() -> Result<()> {
    assert_eq!(
        author_lines(&[SLACK_PERSON, GITHUB_PERSON, MAIL_PERSON])?,
        [
            "[2026-10-25T12:11:00+00:00] Grace Hopper [top-level]",
            "[2026-10-25T12:22:00+00:00] example-reviewer [top-level]",
            concat!(
                "[2026-10-25T12:31:00+00:00] example-reviewer <notifications@github.com> ",
                "[reply in thread gmail:thread/bbbbbbbbbbbbbbbb]"
            ),
        ]
    );
    Ok(())
}

/// The kind is read from the stored message each time it is printed: the store keeps the
/// author as the source wrote it, so the version of each message (its text, title, label and
/// author) is the one it had, and nothing is read or judged again.
#[test]
fn the_store_keeps_the_author_as_the_source_wrote_it() -> Result<()> {
    let root = scratch("stored")?;
    fixture(&root)?;
    let printed = ctx(&root, &["resolve", SLACK_BOT, GITHUB_BOT]);
    let stored = |pointer: &str| -> Result<Option<String>> {
        let store = Store::open(
            &root.join("state/example/store.sqlite3"),
            &root.join("data/sources.json"),
            &root.join("state/example/resolved"),
        )?;
        let (scheme, locator) = pointer.split_once(':').context("a canonical pointer")?;
        let parsed = Pointer {
            scheme: scheme.to_owned(),
            locator: locator.to_owned(),
        };
        Ok(store
            .get(&parsed)?
            .context("the store holds the message")?
            .author)
    };
    let authors = (stored(SLACK_BOT), stored(GITHUB_BOT));
    remove_scratch(&root)?;
    let printed = printed?;
    assert!(printed.status.success(), "{printed:?}");
    assert!(
        String::from_utf8_lossy(&printed.stdout).contains("example-reports (bot)"),
        "{printed:?}"
    );
    assert_eq!(authors.0?.as_deref(), Some("example-reports"));
    assert_eq!(authors.1?.as_deref(), Some("build-bot[bot]"));
    Ok(())
}

/// The kind each message of a delta answer names, by pointer: its new messages, and the replies
/// of its open items, `None` where it names none.
type Kinds = (
    BTreeMap<String, Option<String>>,
    BTreeMap<String, Option<String>>,
);

fn kinds(delta: &Value) -> Result<Kinds> {
    let listed = |path: &str| -> Result<BTreeMap<String, Option<String>>> {
        let mut kinds = BTreeMap::new();
        for entry in delta
            .pointer(path)
            .and_then(Value::as_array)
            .with_context(|| format!("no list at {path} in {delta}"))?
        {
            let pointer = entry
                .get("pointer")
                .and_then(Value::as_str)
                .with_context(|| format!("an entry names no pointer: {entry}"))?;
            let kind = entry
                .get("author_kind")
                .and_then(Value::as_str)
                .map(str::to_owned);
            kinds.insert(pointer.to_owned(), kind);
        }
        Ok(kinds)
    };
    let mut replies = BTreeMap::new();
    for (index, _) in delta
        .get("unreviewed")
        .and_then(Value::as_array)
        .with_context(|| format!("no open items in {delta}"))?
        .iter()
        .enumerate()
    {
        replies.extend(listed(&format!("/unreviewed/{index}/replies"))?);
    }
    Ok((listed("/new_messages")?, replies))
}

/// What an answer must name: `bot` for every bot's message, `agent` for the agent login's, and
/// nothing for a person's.
fn expected() -> Kinds {
    let kind = |kind: &str| Some(kind.to_owned());
    let messages = [
        (SLACK_BOT, kind("bot")),
        (SLACK_INTEGRATION, kind("bot")),
        (SLACK_PERSON, None),
        (GITHUB_BOT, kind("bot")),
        (GITHUB_AGENT, kind("agent")),
        (GITHUB_PERSON, None),
        (MAIL_BOT, kind("bot")),
        (MAIL_PERSON, None),
    ];
    let replies = [(SLACK_BOT, kind("bot")), (SLACK_PERSON, None)];
    let owned = |entries: &[(&str, Option<String>)]| {
        entries
            .iter()
            .map(|(pointer, kind)| ((*pointer).to_owned(), kind.clone()))
            .collect()
    };
    (owned(&messages), owned(&replies))
}

/// The `data` of a JSON answer that exited 0.
fn answer(out: &Output) -> Result<Value> {
    anyhow::ensure!(
        out.status.success(),
        "ctx failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).context("decoding the answer")?;
    value.get("data").cloned().context("the answer has no data")
}

/// `ctx pending` names the kind of each agent's and bot's message it lists, read from the
/// message as the store holds it, and nothing for a person's; the window's delta stays as the
/// fetch wrote it.
#[test]
fn a_pending_answer_names_each_bot_and_agent_author_s_kind() -> Result<()> {
    let root = scratch("pending")?;
    fixture(&root)?;
    let delta_file = root.join("data/windows").join(WINDOW).join("delta.json");
    let before = fs::read(&delta_file)?;
    let out = ctx(&root, &["pending"]);
    let after = fs::read(&delta_file);
    remove_scratch(&root)?;
    let data = answer(&out?)?;
    let delta = data.get("delta").context("the answer holds no delta")?;
    assert_eq!(kinds(delta)?, expected(), "{delta}");
    assert_eq!(after?, before, "the window's delta.json changed");
    Ok(())
}

/// `ctx delta` names the same kinds in its JSON answer, and puts each after the author in the
/// text it prints.
#[test]
fn a_delta_answer_names_each_bot_and_agent_author_s_kind() -> Result<()> {
    let root = scratch("delta")?;
    fixture(&root)?;
    let json = ctx(&root, &["delta", "--window", WINDOW]);
    let text = ctx_printing(&root, &[], &["delta", "--window", WINDOW]);
    remove_scratch(&root)?;
    let data = answer(&json?)?;
    assert_eq!(kinds(&data)?, expected(), "{data}");
    let text = text?;
    let printed = String::from_utf8_lossy(&text.stdout);
    assert!(text.status.success(), "{text:?}");
    for line in [
        "#general 2026-10-25 12:10:00 UTC example-reports (bot) message",
        "#general 2026-10-25 12:11:00 UTC Grace Hopper message",
        "comment 2026-10-25 12:21:00 UTC ci-example-agent (agent) message",
        "comment 2026-10-25 12:22:00 UTC example-reviewer message",
        "2026-10-25 12:10:00 UTC example-reports (bot) (stream)",
        "2026-10-25 12:11:00 UTC Grace Hopper (stream)",
    ] {
        assert!(printed.contains(line), "no {line:?} in:\n{printed}");
    }
    Ok(())
}
