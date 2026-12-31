use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use chrono::{DateTime, TimeZone as _, Utc};

use super::{build, held, ContextAccess, Options, MAX_TOKENS};
use crate::config::DataDir;
use crate::context::Context;
use crate::ledger::{self, Entry, Outcome, ENTRY_VERSION};
use crate::record::Record;
use crate::store::{Keep, Store};
use crate::windows::read_probe::{reads_of, RECORDS};
use crate::windows::{Manifest, SourcedRecord, Status};

const ITEM: &str = "github:example-org/tasks#7";
const PERSON: &str = "github:example-org/tasks#7/comment/11";
const BOT: &str = "github:example-org/tasks#7/comment/13";
/// The thread of [`OTHER_PERSON`] and [`OTHER_BOT`], which the tree cites a message of.
const OTHER: &str = "github:example-org/tasks#9";
const OTHER_PERSON: &str = "github:example-org/tasks#9/comment/21";
const OTHER_BOT: &str = "github:example-org/tasks#9/comment/23";
/// The window of both people's comments.
const PEOPLE: &str = "20261025T100000Z-0000";
/// The window of the bot's comment in [`ITEM`], the newest window of that thread.
const BOT_HERE: &str = "20261025T110000Z-0000";
/// The window of the bot's comment in [`OTHER`].
const BOT_THERE: &str = "20261025T120000Z-0000";
/// A ledger entry's window later than every window of the share.
const LATER: &str = "20261025T230000Z-0000";

fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 25, hour, 0, 0)
        .single()
        .unwrap_or(DateTime::UNIX_EPOCH)
}

/// A GitHub comment by `author`, written at `hour`.
fn comment(pointer: &str, author: &str, text: &str, hour: u32) -> Record {
    Record {
        pointer: pointer.to_owned(),
        stream: "github:example-org/tasks".to_owned(),
        ts: at(hour),
        label: Some("comment".to_owned()),
        author: Some(author.to_owned()),
        author_id: None,
        thread: None,
        title: None,
        url: None,
        text: text.to_owned(),
        aliases: Vec::new(),
        context: false,
        raw: serde_json::Value::Null,
    }
}

/// Writes a completed window `id`, fetched at `hour`, holding `records` of the GitHub source.
fn window(data: &DataDir, id: &str, hour: u32, records: &[Record]) -> Result<()> {
    sourced_window(data, id, hour, "github", records)
}

/// Writes a completed window `id`, fetched at `hour`, holding `records` of the source `source`.
fn sourced_window(
    data: &DataDir,
    id: &str,
    hour: u32,
    source: &str,
    records: &[Record],
) -> Result<()> {
    let dir = data.windows().join(id);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let manifest = Manifest {
        version: 1,
        window: id.to_owned(),
        generated_at: at(hour),
        window_end: at(hour),
        sources: BTreeMap::new(),
        warnings: Vec::new(),
        exit_status: Status::Ok,
        replay_of: None,
        replay_cohort: None,
    };
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    let mut jsonl = Vec::new();
    for record in records {
        serde_json::to_writer(
            &mut jsonl,
            &SourcedRecord {
                source: source.to_owned(),
                record: record.clone(),
            },
        )?;
        jsonl.push(b'\n');
    }
    std::fs::write(dir.join("records.jsonl"), jsonl)?;
    std::fs::write(dir.join("rendered.md"), b"# window\n")?;
    Ok(())
}

/// A tree at `root` whose rule drops a bot's comment that names nobody, with a record that
/// cites [`PERSON`] and [`OTHER_PERSON`]; the share of [`PEOPLE`], [`BOT_HERE`] and
/// [`BOT_THERE`]; and a ledger entry of [`ITEM`] at [`LATER`], so the newest window of the
/// thread's stored messages bounds what its unit covers.
fn tree(root: &Path) -> Result<DataDir> {
    std::fs::create_dir_all(root.join("questions"))?;
    std::fs::write(
        root.join("ctx.toml"),
        format!(
            "version = 1\nid = \"unit\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"github\"\n\
             kind = \"github\"\nperson_login = \"example-person\"\n",
            root.join("data").display()
        ),
    )?;
    std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    std::fs::write(
        root.join("questions/fix.md"),
        format!(
            "---\ntype: question\nstatus: open\nquestion: Does the fix hold?\nsource: \
             {PERSON}\n---\nThe report is {OTHER_PERSON}.\n"
        ),
    )?;
    let data = DataDir::new(root.join("data"));
    window(
        &data,
        PEOPLE,
        10,
        &[
            comment(PERSON, "ada", "the widget crashes on start", 10),
            comment(OTHER_PERSON, "ada", "the gears stall on start", 10),
        ],
    )?;
    window(
        &data,
        BOT_HERE,
        11,
        &[comment(BOT, "ci[bot]", "lint passed on every target", 11)],
    )?;
    window(
        &data,
        BOT_THERE,
        12,
        &[comment(OTHER_BOT, "ci[bot]", "deploy passed", 12)],
    )?;
    std::fs::create_dir_all(data.thread_ledger())?;
    ledger::write(
        &data,
        &Entry {
            version: ENTRY_VERSION,
            thread_key: ITEM.to_owned(),
            thread_version: "v".to_owned(),
            extractor_version: "x".to_owned(),
            covered_through: LATER.to_owned(),
            outcome: Outcome::Unchanged,
            commit: None,
            reason: None,
            by: "test".to_owned(),
            at: at(23),
        },
    )?;
    Ok(data)
}

fn scratch(label: &str) -> Result<PathBuf> {
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-unit-{label}-{}-{}",
        std::process::id(),
        line!()
    ));
    std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

const OPTIONS: Options = Options {
    replay: false,
    max_tokens: MAX_TOKENS,
};

/// A tree at `root` with no eligibility rule, reading a GitHub and a Slack source, whose share
/// holds no window yet.
fn ruleless_tree(root: &Path) -> Result<DataDir> {
    std::fs::write(
        root.join("ctx.toml"),
        format!(
            "version = 1\nid = \"unit\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"github\"\n\
             kind = \"github\"\n\n[[sources]]\nid = \"slack\"\nkind = \"slack\"\n",
            root.join("data").display()
        ),
    )?;
    std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    Ok(DataDir::new(root.join("data")))
}

/// The text of [`ITEM`], opened long before the window, which a fetch keeps only as context
/// beside a new comment.
fn item_as_context() -> Record {
    let mut text = comment(ITEM, "ada", "the widget needs a new gear", 1);
    text.context = true;
    text
}

/// Whether the unit of `input` gives each of `pointers` as new, `None` for one it does not give.
fn new_in_unit(context: &Context, input: &str, pointers: &[&str]) -> Result<Vec<Option<bool>>> {
    let unit = build(context, input, OPTIONS, ContextAccess::Withheld)?;
    Ok(pointers
        .iter()
        .map(|pointer| {
            unit.messages
                .iter()
                .find(|message| message.pointer == *pointer)
                .map(|message| message.new)
        })
        .collect())
}

/// A message a window holds only as context was not delivered as new, so the store gives it no
/// window and the thread's unit gives it, as a message that is not new. Control: the new comment
/// beside it in the same window is new.
#[test]
fn a_message_first_stored_as_context_has_no_window_and_is_not_new() -> Result<()> {
    let root = scratch("context-first")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        window(
            &data,
            PEOPLE,
            10,
            &[
                item_as_context(),
                comment(PERSON, "ada", "the gear is in", 10),
            ],
        )?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let store = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?;
        assert_eq!(
            store.stored(ITEM)?.context("the item is stored")?.window,
            None
        );
        assert_eq!(
            new_in_unit(&context, ITEM, &[ITEM, PERSON])?,
            [Some(false), Some(true)]
        );
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A message first stored as context and delivered as new by a later window gets that window,
/// and its unit gives it as new.
#[test]
fn a_context_message_a_later_window_delivers_as_new_gets_that_window() -> Result<()> {
    let root = scratch("context-then-new")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        window(
            &data,
            PEOPLE,
            10,
            &[
                item_as_context(),
                comment(PERSON, "ada", "the gear is in", 10),
            ],
        )?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let first = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?
            .stored(ITEM)?
            .context("the item is stored")?
            .window;
        let mut text = item_as_context();
        text.context = false;
        window(&data, BOT_HERE, 11, &[text])?;
        let later = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?
            .stored(ITEM)?
            .context("the item is stored")?
            .window;
        assert_eq!(first, None);
        assert_eq!(later.as_deref(), Some(BOT_HERE));
        assert_eq!(new_in_unit(&context, ITEM, &[ITEM])?, [Some(true)]);
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A Slack thread's parent, which a fetch keeps as context beside a new reply, is among the
/// messages of the thread's unit, and is not new; the reply is.
#[test]
fn a_slack_parent_stored_as_context_is_in_its_threads_unit_and_not_new() -> Result<()> {
    const PARENT: &str = "slack:C0EXAMPLE01/1729850000.000100";
    const REPLY: &str = "slack:C0EXAMPLE01/1729853600.000200";
    let root = scratch("slack-parent")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        let slack = |pointer: &str, text: &str, hour: u32| Record {
            stream: "C0EXAMPLE01".to_owned(),
            label: Some("general".to_owned()),
            ..comment(pointer, "ada", text, hour)
        };
        let mut parent = slack(PARENT, "who has the gear?", 1);
        parent.context = true;
        let mut reply = slack(REPLY, "I do", 10);
        reply.thread = Some(PARENT.to_owned());
        sourced_window(&data, PEOPLE, 10, "slack", &[parent, reply])?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        assert_eq!(
            new_in_unit(&context, PARENT, &[PARENT, REPLY])?,
            [Some(false), Some(true)]
        );
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A Slack thread's parent that a window delivered as new and the ingest has not read yet, then
/// edited and carried by a later window only as context, as beside a reply the deployment
/// excludes: its newest version takes the window that delivered the message, so the unit still
/// gives it as new and covers that window.
#[test]
fn an_edited_parent_a_later_window_holds_as_context_keeps_the_window_that_delivered_it(
) -> Result<()> {
    const PARENT: &str = "slack:C0EXAMPLE01/1729850000.000100";
    let root = scratch("edited-parent")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        let slack = |text: &str| Record {
            stream: "C0EXAMPLE01".to_owned(),
            label: Some("general".to_owned()),
            ..comment(PARENT, "ada", text, 1)
        };
        sourced_window(&data, PEOPLE, 10, "slack", &[slack("who has the gear?")])?;
        let mut edited = slack("who has the small gear?");
        edited.context = true;
        sourced_window(&data, BOT_HERE, 11, "slack", &[edited])?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let store = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?;
        let stored = store.stored(PARENT)?.context("the parent is stored")?;
        let unit = build(&context, PARENT, OPTIONS, ContextAccess::Withheld)?;
        assert_eq!(
            (stored.record.text.as_str(), stored.window.as_deref()),
            ("who has the small gear?", Some(PEOPLE))
        );
        assert_eq!(new_in_unit(&context, PARENT, &[PARENT])?, [Some(true)]);
        assert_eq!(unit.covered_through.as_deref(), Some(PEOPLE));
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A GitHub item's text that a window delivered as new, held again by a later window as a
/// changed version only as context beside a new comment: its newest version keeps the window
/// that delivered the message, so the unit gives it as new.
#[test]
fn a_delivered_item_text_held_again_as_changed_context_keeps_its_window() -> Result<()> {
    let root = scratch("item-context-again")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        window(
            &data,
            PEOPLE,
            10,
            &[comment(ITEM, "ada", "the widget needs a new gear", 1)],
        )?;
        let mut edited = comment(ITEM, "ada", "the widget needs two new gears", 1);
        edited.context = true;
        window(
            &data,
            BOT_HERE,
            11,
            &[edited, comment(PERSON, "ada", "the gear is in", 11)],
        )?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let store = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?;
        assert_eq!(
            store
                .stored(ITEM)?
                .context("the item is stored")?
                .window
                .as_deref(),
            Some(PEOPLE)
        );
        assert_eq!(
            new_in_unit(&context, ITEM, &[ITEM, PERSON])?,
            [Some(true), Some(true)]
        );
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A version first held only as context, which no window delivered, and held again as context
/// after a window delivered another version of the message: it then takes that window, so the
/// message's newest version does not hide the delivery.
#[test]
fn a_context_version_held_again_takes_a_later_delivery_of_the_message() -> Result<()> {
    const LATER: &str = "20261025T120000Z-0000";
    let root = scratch("context-again")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        window(
            &data,
            PEOPLE,
            10,
            &[
                item_as_context(),
                comment(PERSON, "ada", "the gear is in", 10),
            ],
        )?;
        let edited = comment(ITEM, "ada", "the widget needs two new gears", 1);
        window(&data, BOT_HERE, 11, &[edited])?;
        window(&data, LATER, 12, &[item_as_context()])?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let store = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?;
        let stored = store.stored(ITEM)?.context("the item is stored")?;
        assert_eq!(
            (stored.record.text.as_str(), stored.window.as_deref()),
            ("the widget needs a new gear", Some(BOT_HERE))
        );
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// The store of `context` loaded while the window `id` cannot be read: the load leaves `id`
/// unread, and the next load reads it after every other window.
fn loaded_without(context: &Context, id: &str) -> Result<Store> {
    let data = context.data()?;
    std::fs::write(data.windows().join(id).join("records.jsonl"), b"{\n")?;
    Store::load(data, context.state()?, &Keep::of(context)?)
}

/// A Slack thread's parent whose delivering window the store reads only after a later window
/// that holds an edit of it as context: the message keeps the window that delivered it, so the
/// unit gives it as new and covers that window.
#[test]
fn a_parent_delivered_in_a_window_read_late_keeps_that_window() -> Result<()> {
    const PARENT: &str = "slack:C0EXAMPLE01/1729850000.000100";
    let root = scratch("late-delivery")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        let slack = |text: &str| Record {
            stream: "C0EXAMPLE01".to_owned(),
            label: Some("general".to_owned()),
            ..comment(PARENT, "ada", text, 1)
        };
        let delivered = [slack("who has the gear?")];
        sourced_window(&data, PEOPLE, 10, "slack", &delivered)?;
        let mut edited = slack("who has the small gear?");
        edited.context = true;
        sourced_window(&data, BOT_HERE, 11, "slack", &[edited])?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let early = loaded_without(&context, PEOPLE)?
            .stored(PARENT)?
            .context("the parent is stored")?;
        assert_eq!(
            early.window, None,
            "the first load reads only the context copy"
        );
        sourced_window(&data, PEOPLE, 10, "slack", &delivered)?;
        let store = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?;
        let stored = store.stored(PARENT)?.context("the parent is stored")?;
        let unit = build(&context, PARENT, OPTIONS, ContextAccess::Withheld)?;
        assert_eq!(
            (stored.record.text.as_str(), stored.window.as_deref()),
            ("who has the small gear?", Some(PEOPLE))
        );
        assert_eq!(new_in_unit(&context, PARENT, &[PARENT])?, [Some(true)]);
        assert_eq!(unit.covered_through.as_deref(), Some(PEOPLE));
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A GitHub item's text delivered by a window the store reads only after a later window that
/// holds the same version as context: the delivery gives that version its window, so the unit
/// gives the text as new.
#[test]
fn a_version_held_as_context_takes_a_delivery_read_later() -> Result<()> {
    let root = scratch("late-same-version")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        let delivered = [comment(ITEM, "ada", "the widget needs a new gear", 1)];
        window(&data, PEOPLE, 10, &delivered)?;
        window(
            &data,
            BOT_HERE,
            11,
            &[
                item_as_context(),
                comment(PERSON, "ada", "the gear is in", 11),
            ],
        )?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let early = loaded_without(&context, PEOPLE)?
            .stored(ITEM)?
            .context("the item is stored")?;
        assert_eq!(
            early.window, None,
            "the first load reads only the context copy"
        );
        window(&data, PEOPLE, 10, &delivered)?;
        let store = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?;
        assert_eq!(
            store
                .stored(ITEM)?
                .context("the item is stored")?
                .window
                .as_deref(),
            Some(PEOPLE)
        );
        assert_eq!(
            new_in_unit(&context, ITEM, &[ITEM, PERSON])?,
            [Some(true), Some(true)]
        );
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// One version delivered by two windows, the older of which a later fetch wrote, as a replay of
/// it does, and the store reads last: the version keeps the newer window.
#[test]
fn a_version_delivered_again_by_an_older_window_keeps_the_newer_window() -> Result<()> {
    let root = scratch("older-window-later")?;
    let result = (|| -> Result<()> {
        let data = ruleless_tree(&root)?;
        let delivered = [comment(ITEM, "ada", "the widget needs a new gear", 1)];
        window(&data, PEOPLE, 12, &delivered)?;
        window(&data, BOT_HERE, 11, &delivered)?;
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let early = loaded_without(&context, PEOPLE)?
            .stored(ITEM)?
            .context("the item is stored")?;
        assert_eq!(
            early.window.as_deref(),
            Some(BOT_HERE),
            "the first load reads only the newer window"
        );
        window(&data, PEOPLE, 12, &delivered)?;
        let store = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?;
        assert_eq!(
            store
                .stored(ITEM)?
                .context("the item is stored")?
                .window
                .as_deref(),
            Some(BOT_HERE)
        );
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A unit build, a stamp's read of the thread and the test of whether a cited thread has a
/// unit of its own read no window for a message the reader's eligibility rule noted: that
/// rule drops it, so only its window counts, and the index's note holds the window. Each
/// answers as it does over an index that holds every message whole, including the newest
/// window, which only the bot's noted comment is in. Control: a read of that noted message
/// itself reads its window, so the probe sees such a read.
#[test]
fn a_unit_reads_no_window_for_a_message_the_readers_rule_drops() -> Result<()> {
    let root = scratch("dropped-reads")?;
    let result = (|| -> Result<()> {
        let data = tree(&root)?;
        let compact = Context::open_isolated(&root, &root.join("compact"))?;
        let whole = Context::open_isolated(&root, &root.join("whole"))?;
        drop(Store::rebuild(
            whole.data()?,
            whole.state()?,
            &Keep::everything(),
        )?);
        let store = Store::load(compact.data()?, compact.state()?, &Keep::of(&compact)?)?;
        assert_eq!(
            [
                store.thread_messages(ITEM)?.dropped,
                store.thread_messages(OTHER)?.dropped
            ],
            [1, 1],
            "control: the reader's rule noted each bot's comment"
        );
        let reads = || [BOT_HERE, BOT_THERE].map(|id| reads_of(&data.windows().join(id), RECORDS));
        let before = reads();
        let unit = build(&compact, ITEM, OPTIONS, ContextAccess::Withheld)?;
        let stamp = held(&store, ITEM)?.context("the store holds the thread")?;
        let after = reads();
        drop(store.stored(BOT)?.context("the bot's comment is stored")?);
        let control = reads();

        let expected = build(&whole, ITEM, OPTIONS, ContextAccess::Withheld)?;
        let whole_store = Store::load(whole.data()?, whole.state()?, &Keep::of(&whole)?)?;
        let expected_stamp = held(&whole_store, ITEM)?.context("the whole index holds it")?;

        assert_eq!(
            after, before,
            "a window of a message the reader's rule drops was read"
        );
        assert!(
            control[0] > after[0],
            "control: a read of the noted message reads its window"
        );
        assert_eq!(
            serde_json::to_value(&unit)?,
            serde_json::to_value(&expected)?,
            "the unit differs from a whole index's"
        );
        assert_eq!(unit.covered_through.as_deref(), Some(BOT_HERE));
        assert!(
            unit.cited.iter().any(|cited| cited.pointer == OTHER_PERSON),
            "control: the unit gives the cited message of the other thread: {:?}",
            unit.cited
        );
        assert_eq!(
            (stamp.newest_window(), stamp.version(&compact)?),
            (
                expected_stamp.newest_window(),
                expected_stamp.version(&whole)?
            )
        );
        assert_eq!(stamp.newest_window(), Some(BOT_HERE));
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A settled record names the time of the newest message of the thread that its text cites and the
/// eligibility rule drops. Neither a person's later comment, which the unit gives, nor a bot's in
/// another thread counts, and nor does the thread's first message, though a bot wrote it and its last
/// change is later. Control: an open record that cites the same names none.
#[test]
fn a_settled_record_names_the_newest_message_it_cites_that_the_unit_leaves_out() -> Result<()> {
    let root = scratch("newest-unseen")?;
    let result = (|| -> Result<()> {
        let data = tree(&root)?;
        let reply = "github:example-org/tasks#7/comment/19";
        let earlier = "github:example-org/tasks#7/comment/9";
        window(
            &data,
            "20261025T140000Z-0000",
            14,
            &[
                comment(earlier, "ci[bot]", "lint started", 9),
                comment(reply, "ada", "thank you", 13),
                comment(ITEM, "ci[bot]", "Lint every target", 14),
            ],
        )?;
        for (kind, status) in [
            ("commitment", "completed"),
            ("decision", "decided"),
            ("question", "answered"),
            ("question", "open"),
        ] {
            std::fs::write(
                root.join(format!("questions/lint-{kind}-{status}.md")),
                format!(
                    "---\ntype: {kind}\nstatus: {status}\ntitle: Lint every target\nsource: \
                     {PERSON}\n---\n{BOT} follows {earlier} and answers {ITEM}. See {reply} and \
                     {OTHER_BOT}.\n"
                ),
            )?;
        }
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let unit = build(&context, ITEM, OPTIONS, ContextAccess::Withheld)?;
        let unseen: BTreeMap<_, _> = unit
            .records
            .iter()
            .map(|record| (record.path.as_str(), record.newest_unseen))
            .collect();
        assert_eq!(
            unseen,
            BTreeMap::from([
                ("questions/fix.md", None),
                ("questions/lint-commitment-completed.md", Some(at(11))),
                ("questions/lint-decision-decided.md", Some(at(11))),
                ("questions/lint-question-answered.md", Some(at(11))),
                ("questions/lint-question-open.md", None),
            ])
        );
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// A settled record names the time of the newest message of another thread that it cites, whoever
/// wrote it. Neither a message of the unit's own thread nor another issue itself counts, since an
/// issue bears the time of its last change. Controls: an open record that cites the same names none,
/// and nor does a settled one that cites no other thread.
#[test]
fn a_settled_record_names_the_newest_message_it_cites_of_another_thread() -> Result<()> {
    let root = scratch("newest-elsewhere")?;
    let result = (|| -> Result<()> {
        let data = tree(&root)?;
        window(
            &data,
            "20261025T140000Z-0000",
            14,
            &[comment(OTHER, "ada", "Stop the gears stalling", 14)],
        )?;
        for (name, status, also) in [
            (
                "settled",
                "answered",
                format!("{OTHER_PERSON}, {OTHER_BOT} and {OTHER}"),
            ),
            ("person", "answered", OTHER_PERSON.to_owned()),
            ("open", "open", format!("{OTHER_PERSON} and {OTHER_BOT}")),
            ("alone", "answered", "nothing else".to_owned()),
        ] {
            std::fs::write(
                root.join(format!("questions/gears-{name}.md")),
                format!(
                    "---\ntype: question\nstatus: {status}\ntitle: Do the gears stall?\nsource: \
                     {PERSON}\n---\nSee {BOT} and {also}.\n"
                ),
            )?;
        }
        let context = Context::open_isolated(&root, &root.join("state"))?;
        let unit = build(&context, ITEM, OPTIONS, ContextAccess::Withheld)?;
        let elsewhere: BTreeMap<_, _> = unit
            .records
            .iter()
            .map(|record| (record.path.as_str(), record.newest_elsewhere))
            .collect();
        assert_eq!(
            elsewhere,
            BTreeMap::from([
                ("questions/fix.md", None),
                ("questions/gears-alone.md", None),
                ("questions/gears-open.md", None),
                ("questions/gears-person.md", Some(at(10))),
                ("questions/gears-settled.md", Some(at(12))),
            ])
        );
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// The first take gives what the caller was granted, and every later one withholds.
#[test]
fn a_taken_context_access_leaves_withheld_behind() {
    let mut access = ContextAccess::Read;
    assert!(matches!(access.take(), ContextAccess::Read));
    assert!(matches!(access.take(), ContextAccess::Withheld));
    assert!(matches!(access, ContextAccess::Withheld));
}

/// A Gmail message's headers, named for what it shows; how the unit reads it ([`DIRECT`],
/// [`UNKNOWN`] or the original mailbox of a relay); and the tier a quote of it takes when
/// `example.com` is the colleague domain.
type TierCase = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static str,
    u8,
);

/// A case the unit gives no `gmail_relay`: `From` is its author.
const DIRECT: &str = "direct";

/// A relay whose headers name no one original mailbox.
const UNKNOWN: &str = "unknown relay";

/// The case also cited from another thread.
const OUTSIDE_RELAY: &str = "outside sender relayed by a colleague-domain list";

/// The case stored as an older record was: its `From` header name in another case gave it no
/// author. It is also cited from another thread.
const STORED_WITHOUT_AUTHOR: &str = "older record whose fRoM header gave no author";

/// Where a wrong reading of a case's headers could give its tier too, the headers are chosen so
/// that the wrong reading gives the other tier: an outside list's `From`, or a colleague's
/// mailbox first.
const GMAIL_TIER_CASES: &[TierCase] = &[
    (
        OUTSIDE_RELAY,
        &[
            ("From", "'Outside' via List <announcements@example.com>"),
            ("List-Id", "Announcements <announcements.example.com>"),
            ("X-Original-From", "Outside <outside@partner.example>"),
            ("Reply-To", "announcements@example.com"),
        ],
        "outside@partner.example",
        1,
    ),
    (
        "direct colleague",
        &[("From", "Colleague <person@example.com>")],
        DIRECT,
        2,
    ),
    (
        "colleague relayed by a colleague-domain list",
        &[
            ("From", "'Colleague' via List <announcements@example.com>"),
            ("List-Id", "<announcements.example.com>"),
            ("X-Original-From", "Colleague <person@example.com>"),
            ("Reply-To", "outside@partner.example"),
        ],
        "person@example.com",
        2,
    ),
    // This and the two outside-list cases below keep main's tier 1: their `From` is outside, and
    // an outside sender could write the same X-Original-From, List-Post and Reply-To itself.
    (
        "colleague relayed by an outside list",
        &[
            ("From", "'Colleague' via List <updates@lists.example.net>"),
            ("List-Id", "<updates.lists.example.net>"),
            ("X-Original-From", "Colleague <person@example.com>"),
        ],
        "person@example.com",
        1,
    ),
    (
        "outside From that writes X-Original-From a colleague",
        &[
            ("From", "Vendor Billing <billing@vendor.example>"),
            ("X-Original-From", "Boss <boss@example.com>"),
        ],
        "boss@example.com",
        1,
    ),
    (
        "outside From that is its own List-Post, Reply-To a colleague",
        &[
            ("From", "billing@vendor.example"),
            ("List-Post", "<mailto:billing@vendor.example>"),
            ("Reply-To", "Boss <boss@example.com>"),
        ],
        "boss@example.com",
        1,
    ),
    (
        "From is a colleague-domain list's List-Post, Reply-To a colleague",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("Reply-To", "Colleague <person@example.com>"),
        ],
        "person@example.com",
        2,
    ),
    (
        "From is List-Post, Reply-To an outside sender",
        &[
            ("From", "List <announcements@example.com>"),
            ("Sender", "announcements+bounces@lists.example.net"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("Reply-To", "outside@partner.example"),
        ],
        "outside@partner.example",
        1,
    ),
    (
        "From is List-Post, no X-Original-From or Reply-To",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Id", "<announcements.example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "From is List-Post, Reply-To the list",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Id", "<announcements.example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("Reply-To", "announcements@example.com"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "From is List-Post, Reply-To the list's +owners address",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("Reply-To", "announcements+owners@example.com"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "X-Original-From an outside sender, From a colleague",
        &[
            ("From", "Colleague <person@example.com>"),
            ("X-Original-From", "outside@partner.example"),
        ],
        "outside@partner.example",
        1,
    ),
    (
        "lower-case list-post with MAILTO, Reply-To an outside sender",
        &[
            ("From", "List <announcements@example.com>"),
            ("list-id", "<announcements.example.com>"),
            ("list-post", "<MAILTO:announcements@example.com>"),
            ("reply-to", "outside@partner.example"),
        ],
        "outside@partner.example",
        1,
    ),
    (
        "outside list's From is List-Post, lower-case reply-to a colleague",
        &[
            ("From", "List <updates@lists.example.net>"),
            ("List-Post", "<mailto:updates@lists.example.net>"),
            ("reply-to", "Colleague <person@example.com>"),
        ],
        "person@example.com",
        1,
    ),
    (
        "From is List-Post, two Reply-To mailboxes",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Id", "<announcements.example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("Reply-To", "person@example.com, outside@partner.example"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "mixed-case X-Original-From a colleague, outside list",
        &[
            ("From", "List <updates@lists.example.net>"),
            ("lIsT-iD", "<updates.lists.example.net>"),
            ("x-orIginal-frOm", "Colleague <PERSON@EXAMPLE.COM>"),
        ],
        "person@example.com",
        1,
    ),
    (
        "direct From with a second angle-addr",
        &[("From", "<person@example.com> <outside@partner.example>")],
        DIRECT,
        1,
    ),
    (
        "direct colleague From with an outside address in a comment",
        &[(
            "From",
            "Colleague <person@example.com> (copy <someone@outside.example>)",
        )],
        DIRECT,
        2,
    ),
    (
        "X-Original-From with a second angle-addr",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            (
                "X-Original-From",
                "<person@example.com> <outside@partner.example>",
            ),
        ],
        UNKNOWN,
        1,
    ),
    (
        "unusable X-Original-From does not fall back to a colleague Reply-To",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            (
                "X-Original-From",
                "outside@partner.example, person@example.com",
            ),
            ("Reply-To", "Colleague <person@example.com>"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "list without X-Original-From or List-Post reads as direct",
        &[
            ("From", "List <alias@example.com>"),
            ("Sender", "announcements+bounces@lists.example.net"),
            ("Reply-To", "outside@partner.example"),
        ],
        DIRECT,
        2,
    ),
    (
        "colleague list post, From not rewritten, Reply-To an outside sender",
        &[
            ("From", "person@example.com"),
            ("List-Id", "<updates.lists.example.net>"),
            ("List-Post", "<mailto:updates@example.com>"),
            ("Reply-To", "outside@partner.example"),
        ],
        DIRECT,
        2,
    ),
    (
        "colleague list post, From not rewritten",
        &[
            ("From", "person@example.com"),
            ("List-Id", "<updates.lists.example.net>"),
            ("List-Post", "<mailto:updates@example.com>"),
        ],
        DIRECT,
        2,
    ),
    (
        "List-Post holds comments and an https URL, then From as a percent-encoded mailto",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Id", "<unrelated.lists.example.net>"),
            (
                "List-Post",
                "(Post (here)) <https://lists.example.net/post> (web), \
                 (mail) <mailto:announcements%40example.com?subject=hello>",
            ),
        ],
        UNKNOWN,
        1,
    ),
    (
        "X-Original-From with a quoted local part",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("X-Original-From", "\"writer@alias\"@example.com"),
        ],
        "writer@alias@example.com",
        2,
    ),
    (
        "X-Original-From the colleague in From",
        &[
            ("From", "person@example.com"),
            ("List-Id", "<updates.lists.example.net>"),
            ("X-Original-From", "person@example.com"),
        ],
        "person@example.com",
        2,
    ),
    (
        "X-Original-From the list address",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("X-Original-From", "announcements@example.com"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "X-Original-From quoting a colleague address in an outside local part",
        &[
            ("From", "List <announcements@example.com>"),
            (
                "X-Original-From",
                "\"<person@example.com>\"@outside.example",
            ),
        ],
        "<person@example.com>@outside.example",
        1,
    ),
    (
        "From is the List-Post address of a to= query",
        &[
            ("From", "announcements@example.com"),
            ("List-Post", "<mailto:?to=announcements%40example.com>"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "direct outside sender, Reply-To a colleague",
        &[
            ("From", "outside@partner.example"),
            ("Reply-To", "person@example.com"),
        ],
        DIRECT,
        1,
    ),
    (
        "colleague relayed with a List-Post comment naming the colleague",
        &[
            ("From", "List <announcements@example.com>"),
            ("X-Original-From", "person@example.com"),
            (
                "List-Post",
                "<mailto:announcements@example.com> (Help: <mailto:person@example.com>)",
            ),
        ],
        "person@example.com",
        2,
    ),
    (
        "direct From quoting a colleague address in an outside local part",
        &[("From", "\"<person@example.com>\"@outside.example")],
        DIRECT,
        1,
    ),
    (
        "direct From with two mailboxes, an outside one first",
        &[("From", "outside@partner.example, person@example.com")],
        DIRECT,
        1,
    ),
    (
        "direct From with two mailboxes, a colleague's first",
        &[("From", "person@example.com, outside@partner.example")],
        DIRECT,
        1,
    ),
    (
        "From with two mailboxes, one the List-Post address",
        &[
            ("From", "outside@partner.example, announcements@example.com"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("Reply-To", "person@example.com"),
        ],
        DIRECT,
        1,
    ),
    (
        "two X-Original-From fields, a colleague's first, Reply-To a colleague",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("X-Original-From", "person@example.com"),
            ("X-Original-From", "outside@partner.example"),
            ("Reply-To", "person@example.com"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "From is List-Post, two Reply-To fields, a colleague's first",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:announcements@example.com>"),
            ("Reply-To", "person@example.com"),
            ("Reply-To", "outside@partner.example"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "From is the address of a second List-Post field",
        &[
            ("From", "List <announcements@example.com>"),
            ("List-Post", "<mailto:other@lists.example.net>"),
            ("List-Post", "<mailto:announcements@example.com>"),
        ],
        UNKNOWN,
        1,
    ),
    (
        "outside From in a second List-Post field, Reply-To a colleague",
        &[
            ("From", "outside@partner.example"),
            ("List-Post", "<mailto:updates@lists.example.net>"),
            ("List-Post", "<mailto:outside@partner.example>"),
            ("Reply-To", "person@example.com"),
        ],
        UNKNOWN,
        1,
    ),
    (
        STORED_WITHOUT_AUTHOR,
        &[("fRoM", "Person <person@example.com>")],
        DIRECT,
        2,
    ),
];

/// A tree at `root` whose Gmail thread `cccccccccccccccc` holds one message of each of
/// [`GMAIL_TIER_CASES`], its pointer the case's index, and whose record cites two messages of
/// another thread: the [`OUTSIDE_RELAY`] case and the [`STORED_WITHOUT_AUTHOR`] case.
fn gmail_tier_tree(root: &Path) -> Result<()> {
    use serde_json::json;

    let data = tree(root)?;
    // `window` stores records under the source id `github`; here that source is Gmail.
    std::fs::write(
        root.join("ctx.toml"),
        format!(
            "version = 1\nid = \"unit\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"github\"\n\
             kind = \"gmail\"\n",
            root.join("data").display()
        ),
    )?;
    std::fs::write(
        root.join("questions/fix.md"),
        "---\ntype: question\nstatus: open\nquestion: Does the fix hold?\nsource: \
         gmail:0000000000000000\n---\nThe reports are gmail:00000000000000ff and \
         gmail:00000000000000fe.\n",
    )?;
    let make = |id: &str, thread: &str, headers: &[(&str, &str)]| {
        let headers: Vec<_> = headers
            .iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect();
        crate::source::gmail::record_from_message(&json!({
            "id": id,
            "threadId": thread,
            "internalDate": "1792944000000",
            "payload": {"headers": headers, "body": {"data": "dGV4dA"}}
        }))
    };
    let headers_of = |name: &str| {
        GMAIL_TIER_CASES
            .iter()
            .find(|case| case.0 == name)
            .map(|case| case.1)
            .with_context(|| format!("the case {name}"))
    };
    let mut records = Vec::new();
    for (index, (name, headers, ..)) in GMAIL_TIER_CASES.iter().enumerate() {
        let mut record = make(&format!("{index:016x}"), "cccccccccccccccc", headers)?;
        if *name == STORED_WITHOUT_AUTHOR {
            record.author = None;
        }
        records.push(record);
    }
    records.push(make(
        "00000000000000ff",
        "dddddddddddddddd",
        headers_of(OUTSIDE_RELAY)?,
    )?);
    let mut older = make(
        "00000000000000fe",
        "dddddddddddddddd",
        headers_of(STORED_WITHOUT_AUTHOR)?,
    )?;
    older.author = None;
    records.push(older);
    window(&data, "20261025T130000Z-0000", 13, &records)
}

/// How the unit's JSON `wire`, as the extractor gets it, reads each message of `unit`, its
/// deserialized copy, by pointer: `gmail_relay` as [`DIRECT`] when absent, [`UNKNOWN`] for `{}`,
/// the mailbox for `{"original": …}` and nothing else; its tier; and the tier the same message
/// takes with its `gmail_relay` taken out, which is the tier its `From` alone gives.
fn message_reads<'a>(
    wire: &'a serde_json::Value,
    unit: &'a super::Unit,
    config: &crate::extract_toml::Config,
) -> Result<BTreeMap<&'a str, (&'a str, u8, u8)>> {
    use crate::extract::tier::{tier, Facts};

    wire.get("messages")
        .and_then(serde_json::Value::as_array)
        .context("the unit's messages")?
        .iter()
        .zip(&unit.messages)
        .map(|(view, message)| -> Result<_> {
            let relay = match view.get("gmail_relay") {
                None => Some(DIRECT),
                Some(relay) => match relay.as_object() {
                    Some(object) if object.is_empty() => Some(UNKNOWN),
                    Some(object) if object.len() == 1 => {
                        object.get("original").and_then(serde_json::Value::as_str)
                    }
                    _ => None,
                },
            }
            .unwrap_or("malformed gmail_relay");
            let rank = tier(&Facts::of_message(message), config);
            let mut plain = view.clone();
            if let Some(object) = plain.as_object_mut() {
                object.remove("gmail_relay");
            }
            let plain: super::Message = serde_json::from_value(plain)?;
            let from_alone = tier(&Facts::of_message(&plain), config);
            Ok((message.pointer.as_str(), (relay, rank, from_alone)))
        })
        .collect()
}

/// A stored Gmail relay is tiered by the original sender, not the list's address, and other
/// mail by its `From`. The same rule applies when the mail is an excerpt cited from another
/// thread.
#[test]
fn gmail_relay_tiers_follow_the_original_sender() -> Result<()> {
    use crate::extract::tier::{tier, Facts};
    use crate::extract_toml::Config;
    use serde_json::json;

    let root = scratch("gmail-relay-tiers")?;
    let _remove = RemoveOnDrop(root.clone());
    gmail_tier_tree(&root)?;
    let context = Context::open_isolated(&root, &root.join("gmail-state"))?;
    let unit = build(
        &context,
        "gmail:thread/cccccccccccccccc",
        OPTIONS,
        ContextAccess::Withheld,
    )?;
    let wire = serde_json::to_value(&unit)?;
    let unit: super::Unit = serde_json::from_value(wire.clone())?;
    let config = Config::from_json(&json!({"tiers": {"email_domains": ["example.com"]}}))?;
    let read = message_reads(&wire, &unit, &config)?;
    assert_eq!(read.len(), GMAIL_TIER_CASES.len(), "{read:?}");
    // The invariant, over every case: no header but `From` raises a tier. A message never takes a
    // tier above the one the same facts give with no relay, which is what its `From` alone gives.
    let above: Vec<String> = GMAIL_TIER_CASES
        .iter()
        .enumerate()
        .filter_map(|(index, (name, ..))| {
            let (_, rank, from_alone) = read.get(format!("gmail:{index:016x}").as_str())?;
            (rank > from_alone).then(|| format!("{name}: tier {rank} above {from_alone}"))
        })
        .collect();
    assert_eq!(above, Vec::<String>::new());
    let wrong: Vec<String> = GMAIL_TIER_CASES
        .iter()
        .enumerate()
        .filter_map(|(index, (name, _, want_relay, want_tier))| {
            match read.get(format!("gmail:{index:016x}").as_str()) {
                Some((relay, rank, _)) if (*relay, *rank) == (*want_relay, *want_tier) => None,
                Some((relay, rank, _)) => Some(format!(
                    "{name}: {relay}, tier {rank}; want {want_relay}, tier {want_tier}"
                )),
                None => Some(format!("{name}: not in the unit")),
            }
        })
        .collect();
    assert_eq!(wrong, Vec::<String>::new());
    let cited: BTreeMap<_, _> = unit
        .cited
        .iter()
        .map(|cited| {
            (
                cited.pointer.as_str(),
                tier(&Facts::of_cited(cited), &config),
            )
        })
        .collect();
    assert_eq!(
        cited,
        BTreeMap::from([("gmail:00000000000000fe", 2), ("gmail:00000000000000ff", 1)])
    );
    Ok(())
}

/// Gmail's MCP tools give no `X-Original-From`, `List-Post` or `Reply-To`, so the mail a Google
/// Group relays for another sender would read as the group's own and take a colleague's tier from
/// the group's address. Google Groups writes that sender into the display name of the group's
/// address, `'<Name>' via <Group>`, which the message's `addressDisplayNames` gives: such a
/// message is a relay whose original sender is unknown, and takes the tier of anyone else's mail.
/// Control: the group's mail under its own name is no relay and takes the colleague's tier.
#[test]
fn mcp_mail_a_google_group_relays_is_a_relay_of_an_unknown_sender() -> Result<()> {
    use crate::eligibility::AuthorKind;
    use crate::extract::tier::{tier, Facts};
    use crate::extract_toml::Config;
    use serde_json::json;

    let config = Config::from_json(&json!({"tiers": {"email_domains": ["example.com"]}}))?;
    for (name, relayed, want_tier) in [
        ("'Outside' via Announcements", true, 1),
        ("\"'outside@partner.example' via Announcements\"", true, 1),
        ("'O'Brien' via Announcements", true, 1),
        ("Announcements", false, 2),
        ("Ada via phone", false, 2),
    ] {
        let record = crate::source::gmail::record_from_message(&json!({
            "id": "0000000000000001",
            "threadId": "cccccccccccccccc",
            "internalDate": "1792944000000",
            "sender": "announcements@example.com",
            "addressDisplayNames": [
                {"emailAddress": "announcements@example.com", "displayName": name}
            ],
            "subject": "Release notes",
            "plaintextBody": "The release notes are out."
        }))?;
        let relay = crate::source::gmail::relay(&record.raw);
        assert_eq!(
            relay.as_ref().map(|relay| relay.original.as_deref()),
            relayed.then_some(None),
            "{name}"
        );
        let facts = Facts {
            kind: Some("gmail"),
            stream: &record.stream,
            author: record.author.as_deref(),
            author_id: None,
            gmail_relay: relay.as_ref(),
            author_kind: AuthorKind::Person,
            title: record.title.as_deref(),
        };
        assert_eq!(tier(&facts, &config), want_tier, "{name}");
    }
    Ok(())
}

/// Removes a scratch directory when it goes out of scope, a failed assert's unwinding included.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        // A directory that cannot be removed is left for the temporary directory's own cleanup.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
