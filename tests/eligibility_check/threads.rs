//! The thread readers over a window that holds a message twice: as two copies of one version,
//! which a fetch before 0.4.4 wrote and its delta lists twice, or as two versions. Each takes
//! the message once, by the record that stands for it, as `ctx pending` and the eligibility rule
//! do: the thread view of `ctx pending --threads` and `ctx delta --threads`, and `ctx thread`,
//! `ctx resolve --thread` and `ctx context --thread`, which read the thread from the store.

use super::repeats::{comment_line, EDITED};
use super::*;

/// The thread every comment of the fixture's window is in.
const THREAD: &str = "github:example-org/tasks#7";

/// The bot's comment that names the person, which the rule keeps.
const NAMED_BOT_COMMENT: &str = "github:example-org/tasks#7/comment/12";

/// The data of `output`, a `ctx --json` answer that succeeded.
pub(super) fn data_of(output: &Output) -> Result<Value> {
    assert!(output.status.success(), "{output:?}");
    let answer: Value = serde_json::from_slice(&output.stdout)?;
    answer.get("data").cloned().context("the answer's data")
}

/// The entry of [`THREAD`] in a thread view's `threads`.
fn thread_in(view: &Value) -> Result<&Value> {
    view.get("threads")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|thread| thread.get("thread_key") == Some(&json!(THREAD)))
        .with_context(|| format!("no thread {THREAD} in {view}"))
}

/// The `(pointer, window)` of each occurrence a thread view's `delivered` names.
fn occurrences(thread: &Value) -> Vec<(String, String)> {
    thread
        .get("delivered")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|occurrence| {
            let text = |field: &str| {
                occurrence
                    .get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            (text("pointer"), text("window"))
        })
        .collect()
}

/// The pointers of a list of messages or records, in its order.
pub(super) fn pointers_of(list: Option<&Value>) -> Vec<String> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("pointer").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// A fetch before 0.4.4 that read the person's comment twice wrote it as two records and two
/// entries of the window's delta. The thread view of `ctx pending --threads` and of
/// `ctx delta --threads` names it once among the thread's new pointers and delivers it once, from
/// its window; `ctx delta --threads` lists it once among the delta's messages, the count
/// `runner/thread-trial.sh` takes of a window; and the thread's stored messages, in the views and
/// in `ctx thread`, count it once.
#[test]
fn the_thread_view_lists_a_message_the_window_holds_twice_once() -> Result<()> {
    let fixture = Fixture::new("threads-twice", false)?;
    fixture.edit_records(|records| {
        let copy = records
            .iter()
            .find(|record| is_record_of(record, PERSON_COMMENT))
            .cloned()
            .context("the person's record")?;
        records.push(copy);
        Ok(())
    })?;
    fixture.list_twice(PERSON_COMMENT)?;
    let pending = data_of(&fixture.ctx(&["--json", "pending", "--threads"])?)?;
    let delta = data_of(&fixture.ctx(&["--json", "delta", "--window", WINDOW, "--threads"])?)?;
    let shown = data_of(&fixture.ctx(&["--json", "thread", PERSON_COMMENT])?)?;

    let listed = [PERSON_COMMENT, NAMED_BOT_COMMENT];
    for (reader, view) in [("pending --threads", &pending), ("delta --threads", &delta)] {
        let thread = thread_in(view)?;
        assert_eq!(thread.get("new_pointers"), Some(&json!(listed)), "{reader}");
        assert_eq!(
            occurrences(thread),
            listed.map(|pointer| (pointer.to_owned(), WINDOW.to_owned())),
            "{reader}"
        );
        assert_eq!(thread.get("stored_messages"), Some(&json!(2)), "{reader}");
    }
    assert_eq!(pointers_of(delta.get("new_messages")), listed);
    assert_eq!(
        shown.pointer("/threads/0/stored_messages"),
        Some(&json!(2)),
        "{shown}"
    );
    Ok(())
}

/// What the thread readers answered of a window that holds the lines of [`EDITED`] that
/// [`thread_readers`] was given.
#[derive(Debug, PartialEq, Eq)]
struct Read {
    /// Whether `ctx pending --threads` and `ctx delta --threads` name it among the thread's new
    /// pointers, in that order.
    new: (bool, bool),
    /// How many occurrences of it each of those two views delivers.
    delivered: (usize, usize),
    /// The thread's stored messages in each view and in `ctx thread`.
    stored: (u64, u64, u64),
    /// How many of the messages `ctx resolve --thread` answers with are it.
    resolved: usize,
    /// Which of the lines' texts the resolved text holds, by their place.
    texts: Vec<usize>,
    /// The subjects `ctx context --thread` sends the context source.
    subjects: Value,
    /// The version `ctx pending --threads` delivers it at, when it delivers it.
    version: Option<String>,
}

/// The thread readers over the fixture's window with `lines`, record lines of [`EDITED`] in the
/// order the window holds them, each also listed in the delta, oldest first, as a delta written
/// before 0.4.4 lists two versions of a message.
fn thread_readers(label: &str, lines: &[(&str, &str)]) -> Result<Read> {
    let fixture = Fixture::new(label, false)?;
    // A context source that answers nothing; the answer names the subjects ctx sent it.
    let stub = fixture.path("context-stub");
    support::write_executable(
        &stub,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{\"items\":[]}'\n",
    )?;
    fs::write(
        fixture.path("tree/ctx.toml"),
        format!(
            "{}\n[context_source]\ncommand = ['{}']\ncallers = ['cycle@example.com']\nkey_pattern = 'OPS-[0-9]+'\n",
            config(),
            stub.display()
        ),
    )?;
    fixture.edit_records(|records| {
        for (ts, text) in lines {
            records.push(comment_line(
                EDITED,
                ts,
                "example-reviewer[bot]",
                "Bot",
                text,
            ));
        }
        Ok(())
    })?;
    fixture.edit_messages(|messages| {
        for (ts, text) in lines {
            messages.push(json!({"pointer": EDITED, "label": "comment", "ts": ts,
                "author": "example-reviewer[bot]", "is_reply": false, "thread": null,
                "excerpt": text, "matches": []}));
        }
        Ok(())
    })?;
    let pending = data_of(&fixture.ctx(&["--json", "pending", "--threads"])?)?;
    let delta = data_of(&fixture.ctx(&["--json", "delta", "--window", WINDOW, "--threads"])?)?;
    let shown = data_of(&fixture.ctx(&["--json", "thread", EDITED])?)?;
    let resolved = data_of(&fixture.ctx(&["--json", "resolve", "--thread", EDITED])?)?;
    let context = data_of(&fixture.ctx(&["--json", "context", "--thread", THREAD])?)?;

    let (in_pending, in_delta) = (thread_in(&pending)?, thread_in(&delta)?);
    let names = |thread: &Value| pointers_named(thread.get("new_pointers"));
    let delivered = |thread: &Value| {
        occurrences(thread)
            .iter()
            .filter(|(pointer, _)| pointer == EDITED)
            .count()
    };
    let stored = |value: Option<&Value>| value.and_then(Value::as_u64).unwrap_or_default();
    let text = resolved
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(Read {
        new: (names(in_pending), names(in_delta)),
        delivered: (delivered(in_pending), delivered(in_delta)),
        stored: (
            stored(in_pending.get("stored_messages")),
            stored(in_delta.get("stored_messages")),
            stored(shown.pointer("/threads/0/stored_messages")),
        ),
        resolved: pointers_of(resolved.pointer("/results/0/records"))
            .iter()
            .filter(|pointer| *pointer == EDITED)
            .count(),
        texts: (0..lines.len())
            .filter(|at| lines.get(*at).is_some_and(|(_, line)| text.contains(line)))
            .collect(),
        subjects: context.get("subjects").cloned().unwrap_or_default(),
        version: in_pending
            .get("delivered")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|occurrence| occurrence.get("pointer") == Some(&json!(EDITED)))
            .and_then(|occurrence| occurrence.get("version"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Whether a thread's `new_pointers` names [`EDITED`].
fn pointers_named(new_pointers: Option<&Value>) -> bool {
    new_pointers
        .and_then(Value::as_array)
        .is_some_and(|pointers| pointers.contains(&json!(EDITED)))
}

/// Two versions of one bot comment in one window, the newer the later line: the older names the
/// person and the newer does not, the reverse, or both name the person. Every thread reader
/// takes the message once, by the newer version: the views name it new and deliver it once
/// only when the rule keeps the newer, at the newer's version (the version a window holding the
/// newer alone delivers); the stored messages count it by the newer's verdict; `ctx resolve
/// --thread` answers the newer's text alone; and `ctx context --thread` sends only the newer's
/// key. Control: a window holding the older alone delivers another version.
#[test]
fn the_thread_readers_judge_two_versions_of_a_message_by_the_newer() -> Result<()> {
    let named = |key: &str| format!("@example-person please take a look at {key}");
    let plain = |key: &str| format!("lint passed for {key}");
    let cases = [
        (named("OPS-41"), plain("OPS-42"), false),
        (plain("OPS-41"), named("OPS-42"), true),
        (named("OPS-41"), named("OPS-42"), true),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (older, newer, kept) in &cases {
        let lines = [
            ("2026-10-25T11:10:00Z", older.as_str()),
            ("2026-10-25T11:20:00Z", newer.as_str()),
        ];
        let read = thread_readers("threads-two-versions", &lines)?;
        let newer_alone = thread_readers("threads-newer-alone", &lines[1..])?;
        observed.push(read);
        let count = usize::from(*kept);
        expected.push(Read {
            new: (*kept, *kept),
            delivered: (count, count),
            stored: [2 + u64::from(*kept); 3].into(),
            resolved: count,
            texts: if *kept { vec![1] } else { Vec::new() },
            subjects: if *kept { json!(["OPS-42"]) } else { json!([]) },
            version: newer_alone.version,
        });
    }
    assert_eq!(observed, expected);
    let older_alone = thread_readers(
        "threads-older-alone",
        &[("2026-10-25T11:10:00Z", named("OPS-41").as_str())],
    )?;
    assert!(older_alone.version.is_some());
    assert_ne!(
        older_alone.version,
        observed.last().and_then(|read| read.version.clone()),
        "the older version is delivered at a version of its own"
    );
    Ok(())
}
