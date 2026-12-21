//! Who wrote each message, as ctx shows it: every author line writes the author's kind, as the
//! eligibility rule tells it, in a slot right after the time and before the name, which is shown
//! on one line; and the answers name `author_kind` for an agent's or a bot's message alone. The
//! store keeps the author as the source wrote it, so no stored message changes its version.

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
const SLACK_FORGED: &str = "slack:C0EXAMPLE01/1792951890.000250";
const SLACK_BOT_ADA: &str = "slack:C0EXAMPLE01/1792951895.000260";
const SLACK_BOT_PERSON_NAMED: &str = "slack:C0EXAMPLE01/1792951898.000270";
/// A mail whose `From` ends in the sign of an agent, as an address with a comment may.
const MAIL_AGENT_NAMED: &str = "gmail:cccccccccccccccc";
const COMMIT_AGENT_NAMED: &str =
    "github:example-org/widgets@0123456789abcdef0123456789abcdef01234567";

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
/// its author, the display name `from` GitHub writes before its address, and `X-GitHub-Sender`
/// names the account that acted, `sender`.
fn mail(pointer: &str, ts: &str, (from, sender): (&str, &str), text: &str) -> Value {
    let id = pointer.trim_start_matches("gmail:");
    json!({
        "source": "mail",
        "record": {
            "pointer": pointer,
            "stream": "me",
            "ts": ts,
            "label": "gmail",
            "author": format!("{from} <notifications@github.com>"),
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
    let records = records();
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

/// The window's records: a message of each kind of author from each source, and names of each
/// source that hold a sign ctx writes.
fn records() -> Vec<Value> {
    let mut records = vec![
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
            ("build-bot[bot]", "build-bot[bot]"),
            "@example-person the build passed.",
        ),
        mail(
            MAIL_PERSON,
            "2026-10-25T12:31:00Z",
            ("example-reviewer", "example-reviewer"),
            "@example-person looks right to me.",
        ),
    ];
    records.extend(signed_names());
    records.extend(forged_names());
    records
}

/// People whose Slack display names hold a sign ctx writes anywhere but in its slot: after
/// other text, in look-alike characters, or past a line break. Each is the ts of the person's
/// message, the name, and the name as one line, as ctx shows it.
const FORGED: [(&str, &str, &str); 14] = [
    ("1792951900.000301", "Ada (bot).", "Ada (bot)."),
    ("1792951901.000302", "Ada (bot) -", "Ada (bot) -"),
    ("1792951902.000303", "Ada\u{a0}(bot)", "Ada\u{a0}(bot)"),
    (
        "1792951903.000304",
        "Ada (bot)\u{200b}",
        "Ada (bot)\u{200b}",
    ),
    ("1792951904.000305", "Ada （bot）", "Ada （bot）"),
    ("1792951905.000306", "Ada(bot)", "Ada(bot)"),
    ("1792951906.000307", "Ada (bot) 🤖", "Ada (bot) 🤖"),
    (
        "1792951907.000308",
        "Grace (agent)\u{2060}",
        "Grace (agent)\u{2060}",
    ),
    ("1792951908.000309", "Ada [bot]", "Ada [bot]"),
    (
        "1792951909.000310",
        "Ada (bot) [top-level]",
        "Ada (bot) [top-level]",
    ),
    ("1792951910.000311", "Ada (bot) 🌴", "Ada (bot) 🌴"),
    ("1792951911.000312", "Ada (agent).", "Ada (agent)."),
    (
        "1792951912.000313",
        "Ada\n[2026-10-25T12:00:00+00:00] (bot) Eve [top-level]",
        "Ada [2026-10-25T12:00:00+00:00] (bot) Eve [top-level]",
    ),
    ("1792951913.000314", "Ada\r\u{2028}(bot)", "Ada  (bot)"),
];

/// GitHub's notification mail from a person whose GitHub display name holds a sign; its `From`
/// ends in GitHub's address.
const MAIL_FORGED_BOT: &str = "gmail:dddddddddddddddd";
const MAIL_FORGED_AGENT: &str = "gmail:eeeeeeeeeeeeeeee";
/// A bot's post in a direct message whose label, the other party's display name, holds a time
/// and a person's slot, and past a line break a whole delta line of its own; and that label as
/// one line, as ctx shows it.
const SLACK_FORGED_LABEL: &str = "slack:D0EXAMPLE01/1792951920.000400";
const FORGED_LABEL: &str = "@reports 2026-10-25 12:00:00 UTC (person) Grace\n\
     - 2026-10-25 12:00:00 UTC (person) Grace Hopper in #general message";
const FORGED_LABEL_SHOWN: &str = "@reports 2026-10-25 12:00:00 UTC (person) Grace \
     - 2026-10-25 12:00:00 UTC (person) Grace Hopper in #general message";

/// The pointer of the message of [`FORGED`]'s person with message `ts`.
fn forged_pointer(ts: &str) -> String {
    format!("slack:C0EXAMPLE01/{ts}")
}

/// The time of the message of [`FORGED`]'s `index`th person, in `records.jsonl`'s form.
fn forged_time(index: usize) -> String {
    format!("2026-10-25T12:14:{index:02}Z")
}

fn forged_names() -> Vec<Value> {
    let mut records: Vec<Value> = FORGED
        .iter()
        .enumerate()
        .map(|(index, (ts, name, _))| {
            slack(
                &forged_pointer(ts),
                &forged_time(index),
                (Some("U0EXAMPLEF"), name),
                &json!({"ts": ts, "user": "U0EXAMPLEF", "text": "I will send it."}),
            )
        })
        .collect();
    records.push(mail(
        MAIL_FORGED_BOT,
        "2026-10-25T12:33:00Z",
        ("Ada (bot)", "ada"),
        "@example-person I will send it.",
    ));
    records.push(mail(
        MAIL_FORGED_AGENT,
        "2026-10-25T12:34:00Z",
        ("Ada (agent)", "ada"),
        "@example-person I will send it.",
    ));
    records.push(json!({
        "source": "slack",
        "record": {
            "pointer": SLACK_FORGED_LABEL,
            "stream": "D0EXAMPLE01",
            "ts": "2026-10-25T12:15:00Z",
            "label": FORGED_LABEL,
            "author": "example-reports",
            "author_id": "U0EXAMPLEB",
            "text": "Runner minutes today: 900.",
            "aliases": ["1792951920.000400"],
            "raw": {"ts": "1792951920.000400", "user": "U0EXAMPLEB", "bot_id": "B0EXAMPLE1",
                "text": "Runner minutes today: 900."},
        }
    }));
    records
}

/// A person, a bot, a mail and a commit whose author text holds a sign ctx writes, and a bot
/// whose name reads as the person's does without it.
fn signed_names() -> [Value; 5] {
    [
        slack(
            SLACK_FORGED,
            "2026-10-25T12:11:30Z",
            (Some("U0EXAMPLEC"), "Ada (bot)"),
            &json!({"ts": "1792951890.000250", "user": "U0EXAMPLEC", "text": "I will send it."}),
        ),
        slack(
            SLACK_BOT_ADA,
            "2026-10-25T12:11:35Z",
            (Some("U0EXAMPLED"), "Ada"),
            &json!({
                "ts": "1792951895.000260",
                "user": "U0EXAMPLED",
                "bot_id": "B0EXAMPLE2",
                "text": "Build finished.",
            }),
        ),
        slack(
            SLACK_BOT_PERSON_NAMED,
            "2026-10-25T12:11:38Z",
            (Some("U0EXAMPLEE"), "X (person)"),
            &json!({
                "ts": "1792951898.000270",
                "user": "U0EXAMPLEE",
                "bot_id": "B0EXAMPLE3",
                "text": "Nightly report.",
            }),
        ),
        json!({
            "source": "mail",
            "record": {
                "pointer": MAIL_AGENT_NAMED,
                "stream": "me",
                "ts": "2026-10-25T12:32:00Z",
                "label": "gmail",
                "author": "ada@example.org (agent)",
                "thread": "gmail:thread/cccccccccccccccc",
                "title": "Lunch",
                "text": "I will bring the slides.",
                "raw": {"id": "cccccccccccccccc", "threadId": "cccccccccccccccc",
                    "payload": {"headers": [{"name": "From", "value": "ada@example.org (agent)"}]}},
            }
        }),
        json!({
            "source": "github",
            "record": {
                "pointer": COMMIT_AGENT_NAMED,
                "stream": "github:example-org/widgets",
                "ts": "2026-10-25T12:23:00Z",
                "label": "commit",
                "author": "Ada (agent).",
                "text": "Fix the widget.",
                "raw": null,
            }
        }),
    ]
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
            "[2026-10-25T12:10:00+00:00] (bot) example-reports [top-level]",
            "[2026-10-25T12:10:30+00:00] (bot) unknown [top-level]",
        ]
    );
    Ok(())
}

#[test]
fn a_github_bot_s_comment_reads_with_its_kind() -> Result<()> {
    assert_eq!(
        author_lines(&[GITHUB_BOT])?,
        ["[2026-10-25T12:20:00+00:00] (bot) build-bot[bot] [top-level]"]
    );
    Ok(())
}

#[test]
fn an_agent_login_s_comment_reads_as_an_agent_s() -> Result<()> {
    assert_eq!(
        author_lines(&[GITHUB_AGENT])?,
        ["[2026-10-25T12:21:00+00:00] (agent) ci-example-agent [top-level]"]
    );
    Ok(())
}

#[test]
fn github_mail_a_bot_sent_reads_with_its_kind() -> Result<()> {
    assert_eq!(
        author_lines(&[MAIL_BOT])?,
        [concat!(
            "[2026-10-25T12:30:00+00:00] (bot) build-bot[bot] <notifications@github.com> ",
            "[reply in thread gmail:thread/aaaaaaaaaaaaaaaa]"
        )]
    );
    Ok(())
}

#[test]
fn a_person_s_message_reads_as_a_person_s() -> Result<()> {
    assert_eq!(
        author_lines(&[SLACK_PERSON, GITHUB_PERSON, MAIL_PERSON])?,
        [
            "[2026-10-25T12:11:00+00:00] (person) Grace Hopper [top-level]",
            "[2026-10-25T12:22:00+00:00] (person) example-reviewer [top-level]",
            concat!(
                "[2026-10-25T12:31:00+00:00] (person) example-reviewer <notifications@github.com> ",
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
            &ctx_memory::config::DataDir::new(root.join("data")),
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
        String::from_utf8_lossy(&printed.stdout).contains("(bot) example-reports"),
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

/// What an answer must name: `bot` for every bot's message and `agent` for the agent login's,
/// and nothing for anyone else's, a person whose name holds a sign among them. The commit is
/// not listed: the rule drops every commit.
fn expected() -> Kinds {
    let kind = |kind: &str| Some(kind.to_owned());
    let mut messages: Vec<(String, Option<String>)> = [
        (SLACK_BOT, kind("bot")),
        (SLACK_INTEGRATION, kind("bot")),
        (SLACK_PERSON, None),
        (GITHUB_BOT, kind("bot")),
        (GITHUB_AGENT, kind("agent")),
        (GITHUB_PERSON, None),
        (MAIL_BOT, kind("bot")),
        (MAIL_PERSON, None),
        (SLACK_FORGED, None),
        (SLACK_BOT_ADA, kind("bot")),
        (SLACK_BOT_PERSON_NAMED, kind("bot")),
        (MAIL_AGENT_NAMED, None),
        (MAIL_FORGED_BOT, None),
        (MAIL_FORGED_AGENT, None),
        (SLACK_FORGED_LABEL, kind("bot")),
    ]
    .into_iter()
    .map(|(pointer, kind)| (pointer.to_owned(), kind))
    .collect();
    messages.extend(FORGED.iter().map(|(ts, _, _)| (forged_pointer(ts), None)));
    let replies = [
        (SLACK_BOT.to_owned(), kind("bot")),
        (SLACK_PERSON.to_owned(), None),
    ];
    (
        messages.into_iter().collect(),
        replies.into_iter().collect(),
    )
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

/// `ctx delta` names the same kinds in its JSON answer, and writes each author's kind in the
/// slot before the author in the text it prints.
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
        "- 2026-10-25 12:10:00 UTC (bot) example-reports in #general message",
        "- 2026-10-25 12:11:00 UTC (person) Grace Hopper in #general message",
        "- 2026-10-25 12:21:00 UTC (agent) ci-example-agent in comment message",
        "- 2026-10-25 12:22:00 UTC (person) example-reviewer in comment message",
        "  - 2026-10-25 12:10:00 UTC (bot) example-reports (stream)",
        "  - 2026-10-25 12:11:00 UTC (person) Grace Hopper (stream)",
        "- 2026-10-25 12:11:30 UTC (person) Ada (bot) in #general message",
        "- 2026-10-25 12:11:35 UTC (bot) Ada in #general message",
    ] {
        assert!(printed.contains(line), "no {line:?} in:\n{printed}");
    }
    Ok(())
}

/// Whatever a name holds, the kind ctx writes in the slot after the time decides: a person whose
/// name holds a sign anywhere, in look-alike characters or past a line break, reads `(person)`
/// there, in `ctx resolve` and in the text `ctx delta` prints, and a bot named as the person's
/// name reads `(bot)`. A name is shown on one line, so it cannot reach the next line's slot.
#[test]
fn a_name_reads_its_true_kind_in_the_slot_whatever_it_holds() -> Result<()> {
    let forged: Vec<String> = FORGED.iter().map(|(ts, _, _)| forged_pointer(ts)).collect();
    let mut pointers = vec![
        SLACK_FORGED,
        SLACK_BOT_ADA,
        SLACK_BOT_PERSON_NAMED,
        MAIL_AGENT_NAMED,
        COMMIT_AGENT_NAMED,
        MAIL_FORGED_BOT,
        MAIL_FORGED_AGENT,
    ];
    pointers.extend(forged.iter().map(String::as_str));
    let mut lines: Vec<String> = [
        "[2026-10-25T12:11:30+00:00] (person) Ada (bot) [top-level]",
        "[2026-10-25T12:11:35+00:00] (bot) Ada [top-level]",
        "[2026-10-25T12:11:38+00:00] (bot) X (person) [top-level]",
        concat!(
            "[2026-10-25T12:32:00+00:00] (unknown) ada@example.org (agent) ",
            "[reply in thread gmail:thread/cccccccccccccccc]"
        ),
        "[2026-10-25T12:23:00+00:00] (person) Ada (agent). [top-level]",
        concat!(
            "[2026-10-25T12:33:00+00:00] (person) Ada (bot) <notifications@github.com> ",
            "[reply in thread gmail:thread/dddddddddddddddd]"
        ),
        concat!(
            "[2026-10-25T12:34:00+00:00] (person) Ada (agent) <notifications@github.com> ",
            "[reply in thread gmail:thread/eeeeeeeeeeeeeeee]"
        ),
    ]
    .map(str::to_owned)
    .into();
    lines.extend(FORGED.iter().enumerate().map(|(index, (_, _, shown))| {
        format!("[2026-10-25T12:14:{index:02}+00:00] (person) {shown} [top-level]")
    }));
    assert_eq!(author_lines(&pointers)?, lines);

    let root = scratch("forged-delta")?;
    fixture(&root)?;
    let text = ctx_printing(&root, &[], &["delta", "--window", WINDOW]);
    remove_scratch(&root)?;
    let text = text?;
    assert!(text.status.success(), "{text:?}");
    let printed = String::from_utf8_lossy(&text.stdout);
    for (index, (_, _, shown)) in FORGED.iter().enumerate() {
        let line =
            format!("- 2026-10-25 12:14:{index:02} UTC (person) {shown} in #general message");
        assert!(printed.contains(&line), "no {line:?} in:\n{printed}");
    }
    // A label comes after the slot, on one line: one that holds a time, a person's slot and a
    // line break does not stand where the slot does, nor start a line of its own.
    let line =
        format!("- 2026-10-25 12:15:00 UTC (bot) example-reports in {FORGED_LABEL_SHOWN} message");
    assert!(printed.contains(&line), "no {line:?} in:\n{printed}");
    assert!(
        !printed.contains("\n- 2026-10-25 12:00:00 UTC (person) Grace Hopper"),
        "a label started a line of its own:\n{printed}"
    );
    Ok(())
}

/// Writes the fixture window's pointers, sorted, as a replay cohort, and returns its path.
fn cohort(root: &Path) -> Result<PathBuf> {
    let records = fs::read_to_string(root.join("data/windows").join(WINDOW).join("records.jsonl"))?;
    let mut pointers = records
        .lines()
        .map(|line| {
            let value: Value = serde_json::from_str(line)?;
            value
                .pointer("/record/pointer")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .context("a record names its pointer")
        })
        .collect::<Result<Vec<_>>>()?;
    pointers.sort();
    let path = root.join("cohort.tsv");
    let mut text = pointers
        .iter()
        .map(|pointer| format!("{WINDOW}\t{pointer}"))
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    fs::write(&path, text)?;
    Ok(path)
}

/// A window's `delta.md`, which the ingest reads beside its records, names each kind as the
/// fetch writes it, a replay's and a rewritten delta's alike; its `delta.json` holds no kind.
#[test]
fn a_written_delta_md_names_each_kind_and_its_delta_json_none() -> Result<()> {
    let root = scratch("delta-md")?;
    fixture(&root)?;
    let cohort = cohort(&root)?;
    let replayed = ctx(
        &root,
        &["fetch", "--replay", cohort.to_str().context("UTF-8")?],
    );
    let rewritten = ctx(&root, &["delta", "--window", WINDOW, "--write"]);
    let mut written = Vec::new();
    for entry in fs::read_dir(root.join("data/windows"))? {
        let dir = entry?.path();
        written.push((
            dir.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned),
            fs::read_to_string(dir.join("delta.md")),
            fs::read_to_string(dir.join("delta.json")),
        ));
    }
    remove_scratch(&root)?;
    answer(&replayed?)?;
    answer(&rewritten?)?;
    assert_eq!(written.len(), 2, "the fixture's window and the replay's");
    for (window, markdown, json) in written {
        let (markdown, json) = (markdown?, json?);
        for line in [
            "- 2026-10-25 12:10:00 UTC (bot) example-reports in #general message",
            "- 2026-10-25 12:21:00 UTC (agent) ci-example-agent in comment message",
            "- 2026-10-25 12:11:00 UTC (person) Grace Hopper in #general message",
            "- 2026-10-25 12:11:30 UTC (person) Ada (bot) in #general message",
        ] {
            assert!(
                markdown.contains(line),
                "{window:?}: no {line:?} in:\n{markdown}"
            );
        }
        assert!(
            !json.contains("author_kind"),
            "{window:?}: delta.json names a kind"
        );
    }
    Ok(())
}

/// `ctx open` names the kind of each unreviewed reply's author as the answers do.
#[test]
fn ctx_open_names_each_unreviewed_reply_s_kind() -> Result<()> {
    let root = scratch("open")?;
    fixture(&root)?;
    let out = ctx(&root, &["open"]);
    remove_scratch(&root)?;
    let data = answer(&out?)?;
    let item = data
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|item| item.get("path") == Some(&json!("questions/report.md")))
        })
        .with_context(|| format!("no open question in {data}"))?;
    let replies: BTreeMap<String, Option<String>> = item
        .get("unreviewed")
        .and_then(Value::as_array)
        .with_context(|| format!("no unreviewed replies in {item}"))?
        .iter()
        .map(|reply| {
            (
                reply
                    .get("pointer")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                reply
                    .get("author_kind")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(replies, expected().1, "{item}");
    Ok(())
}

/// A tree none of whose sources tells who wrote a message builds no store for an answer, and
/// the text it prints still writes every author's kind in the slot, `unknown` for each, with
/// `--threads` or without; its JSON names no kind.
#[test]
fn the_slot_reads_unknown_where_no_source_tells_authors() -> Result<()> {
    let root = scratch("untold")?;
    fixture(&root)?;
    write(
        &root.join("tree/ctx.toml"),
        &format!(
            concat!(
                "version = 1\nid = \"example\"\ndata_dir = {:?}\n\n",
                "[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\n",
                "streams = [\"C0EXAMPLE01\"]\n",
            ),
            root.join("data").display().to_string()
        ),
    )?;
    let echo = json!({"source": "echo", "record": {
        "pointer": "echo:C0EXAMPLE01/1",
        "stream": "C0EXAMPLE01",
        "ts": "2026-10-25T12:40:00Z",
        "label": "#ops",
        "author": "Ada (bot)",
        "text": "I will send it.",
        "raw": null,
    }});
    let dir = root.join("data/windows").join(WINDOW);
    write(
        &dir.join("records.jsonl"),
        &format!("{}\n", serde_json::to_string(&echo)?),
    )?;
    write_delta(&dir, &[echo])?;
    let json = ctx(&root, &["delta", "--window", WINDOW]);
    let plain = ctx_printing(&root, &[], &["delta", "--window", WINDOW]);
    let threads = ctx_printing(&root, &[], &["delta", "--window", WINDOW, "--threads"]);
    remove_scratch(&root)?;
    let data = answer(&json?)?;
    assert_eq!(data.pointer("/new_messages/0/author_kind"), None, "{data}");
    for out in [plain?, threads?] {
        assert!(out.status.success(), "{out:?}");
        let printed = String::from_utf8_lossy(&out.stdout);
        let line = "- 2026-10-25 12:40:00 UTC (unknown) Ada (bot) in #ops message";
        assert!(printed.contains(line), "no {line:?} in:\n{printed}");
    }
    Ok(())
}
