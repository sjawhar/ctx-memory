//! A window that holds a message twice: as two copies of one version, beside a context copy,
//! or as two versions. Every reader of the window takes it once, by one record.

use super::*;

impl Fixture {
    /// Lists `pointer` a second time in the window's delta, right after its first entry, as a
    /// fetch that read the message twice wrote it.
    fn list_twice(&self, pointer: &str) -> Result<()> {
        self.edit_messages(|messages| {
            let at = messages
                .iter()
                .position(|message| message["pointer"] == pointer)
                .context("the delta lists the message")?;
            let copy = messages.get(at).cloned().context("the message")?;
            messages.insert(at + 1, copy);
            Ok(())
        })
    }
}

/// Whether `record`, a line of the window's `records.jsonl`, is the record of `pointer`.
fn is_record_of(record: &Value, pointer: &str) -> bool {
    record.pointer("/record/pointer").and_then(Value::as_str) == Some(pointer)
}

/// `record` as a context record: one a fetch wrote for a reply's sake, which is no new message.
fn as_context(record: &mut Value) -> Result<()> {
    record
        .get_mut("record")
        .and_then(Value::as_object_mut)
        .context("a record line")?
        .insert("context".to_owned(), json!(true));
    Ok(())
}

/// The rows `--rows` wrote for `pointer`, as `(verdict, reason)`.
fn rows_of(rows: &Path, pointer: &str) -> Result<Vec<(String, String)>> {
    let mut found = Vec::new();
    for line in fs::read_to_string(rows)?.lines() {
        let row: Value = serde_json::from_str(line)?;
        if row.get("pointer").and_then(Value::as_str) == Some(pointer) {
            let text = |field: &str| {
                row.get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            found.push((text("verdict"), text("reason")));
        }
    }
    Ok(found)
}

/// A fetch that read one comment twice, because its issue changed while the fetch paged through
/// GitHub's feed, wrote it as two records and two entries of the window's delta. The check judges
/// it once, as every other reader of the window counts it, so the rule's drop of the bot's
/// comment is judged rather than reported unknown.
#[test]
fn a_dropped_message_the_window_holds_twice_is_judged_once() -> Result<()> {
    let fixture = Fixture::new("twice-dropped", false)?;
    fixture.edit_records(|records| {
        let copy = records
            .iter()
            .find(|record| is_record_of(record, PLAIN_BOT_COMMENT))
            .cloned()
            .context("the bot's record")?;
        records.push(copy);
        Ok(())
    })?;
    fixture.list_twice(PLAIN_BOT_COMMENT)?;
    let rows = fixture.path("rows.jsonl");
    let output = fixture.check(&["--rows", &rows.display().to_string()])?;
    let printed = stdout(&output);

    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(!printed.contains("UNKNOWN"), "{printed}");
    assert_eq!(
        rows_of(&rows, PLAIN_BOT_COMMENT)?,
        vec![("dropped".to_owned(), "bot".to_owned())]
    );
    Ok(())
}

/// The controls of [`a_dropped_message_the_window_holds_twice_is_judged_once`]: a message the
/// delta lists, once or twice, that the window holds no record of, or only a context record of,
/// is still unknown to the check, its one row says `unknown` for `missing-record`, and
/// `ctx pending` still refuses the window.
#[test]
fn a_message_without_its_own_record_stays_unknown_however_often_the_delta_lists_it() -> Result<()> {
    for context_only in [false, true] {
        for twice in [false, true] {
            let case = format!("context only: {context_only}, listed twice: {twice}");
            let fixture = Fixture::new("unknown-controls", false)?;
            fixture.edit_records(|records| {
                if context_only {
                    as_context(
                        records
                            .iter_mut()
                            .find(|record| is_record_of(record, PERSON_COMMENT))
                            .context("the person's record")?,
                    )
                } else {
                    records.retain(|record| !is_record_of(record, PERSON_COMMENT));
                    Ok(())
                }
            })?;
            if twice {
                fixture.list_twice(PERSON_COMMENT)?;
            }
            let rows = fixture.path("rows.jsonl");
            let checked = fixture.check(&["--rows", &rows.display().to_string()])?;
            let pending = fixture.ctx(&["pending"])?;

            assert_eq!(
                checked.status.code(),
                Some(1),
                "{case}: {}",
                stdout(&checked)
            );
            assert!(
                stdout(&checked)
                    .starts_with(&format!("UNKNOWN: no source record for {PERSON_COMMENT}")),
                "{case}: {}",
                stdout(&checked)
            );
            assert_eq!(
                rows_of(&rows, PERSON_COMMENT)?,
                vec![("unknown".to_owned(), "missing-record".to_owned())],
                "{case}"
            );
            let refusal = String::from_utf8_lossy(&pending.stderr);
            assert_eq!(pending.status.code(), Some(2), "{case}: {refusal}");
            assert!(
                refusal.contains(&format!(
                    "UNKNOWN: window {WINDOW} has no source record for {PERSON_COMMENT}"
                )),
                "{case}: {refusal}"
            );
        }
    }
    Ok(())
}

/// A window can hold a message's own record beside a context record of it, which a reply of the
/// same fetch carried it as. The check judges the message by its own record, whichever comes
/// first, as `ctx pending` does.
#[test]
fn the_check_judges_a_message_by_its_own_record_beside_a_context_copy() -> Result<()> {
    for context_first in [false, true] {
        let fixture = Fixture::new("context-copy", false)?;
        fixture.edit_records(|records| {
            let at = records
                .iter()
                .position(|record| is_record_of(record, PERSON_COMMENT))
                .context("the person's record")?;
            let mut copy = records.get(at).cloned().context("the person's record")?;
            as_context(&mut copy)?;
            records.insert(if context_first { at } else { at + 1 }, copy);
            Ok(())
        })?;
        let rows = fixture.path("rows.jsonl");
        let output = fixture.check(&["--rows", &rows.display().to_string()])?;
        let printed = stdout(&output);

        assert_eq!(
            output.status.code(),
            Some(0),
            "context first: {context_first}: {printed}"
        );
        assert_eq!(
            rows_of(&rows, PERSON_COMMENT)?,
            vec![("kept".to_owned(), "person".to_owned())],
            "context first: {context_first}"
        );
    }
    Ok(())
}

/// A comment the tests store two versions of in one window, as a fetch that read it twice, with
/// an edit between the reads, stores them.
const EDITED: &str = "github:example-org/tasks#7/comment/14";

/// A record line of the GitHub comment `pointer` at `ts`, by `author` of GitHub's account kind
/// `kind`, saying `text`.
fn comment_line(pointer: &str, ts: &str, author: &str, kind: &str, text: &str) -> Value {
    let stream = pointer.split(['#', '@']).next().unwrap_or(pointer);
    json!({"source": "github", "record": {"pointer": pointer, "stream": stream, "ts": ts,
        "label": "comment", "author": author, "text": text, "raw": {"author_type": kind}}})
}

/// The `(ts, excerpt)` of each entry of `messages`, an answer's or a delta's new messages, for
/// `pointer`.
fn entries_of(messages: Option<&Value>, pointer: &str) -> Vec<(String, String)> {
    messages
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|message| message.get("pointer").and_then(Value::as_str) == Some(pointer))
        .map(|message| {
            let text = |field: &str| {
                message
                    .get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            (text("ts"), text("excerpt"))
        })
        .collect()
}

/// Two versions of one bot comment in one window: the older names the person and the newer
/// does not, or the reverse. The newer version is the later line of `records.jsonl`, the order
/// the fetch received them, which is the order the store keeps a message's versions in.
/// `ctx delta --write` lists the message once, as the newer version, and `ctx pending` and
/// `ctx eligible --check` judge it alike, by the newer version's own record.
#[test]
fn pending_and_the_check_judge_two_versions_of_a_message_by_the_newer() -> Result<()> {
    let named = "@example-person please take a look";
    let plain = "lint passed";
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for newer_names_the_person in [false, true] {
        let (older, newer) = if newer_names_the_person {
            (plain, named)
        } else {
            (named, plain)
        };
        let fixture = Fixture::new("two-versions", false)?;
        fixture.edit_records(|records| {
            for (ts, text) in [
                ("2026-10-25T11:10:00Z", older),
                ("2026-10-25T11:20:00Z", newer),
            ] {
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
        let written = fixture.ctx(&["--content-net", "delta", "--window", WINDOW, "--write"])?;
        let pending = fixture.ctx(&["--json", "pending"])?;
        let rows = fixture.path("rows.jsonl");
        let checked = fixture.check(&["--rows", &rows.display().to_string()])?;

        assert!(written.status.success(), "{written:?}");
        assert!(pending.status.success(), "{pending:?}");
        assert_eq!(checked.status.code(), Some(0), "{}", stdout(&checked));
        let delta: Value = serde_json::from_slice(&fs::read(fixture.window_file("delta.json"))?)?;
        let answer: Value = serde_json::from_slice(&pending.stdout)?;
        let listed = !entries_of(answer.pointer("/data/delta/new_messages"), EDITED).is_empty();
        // (newer names the person, delta entries, listed by pending, the check's rows)
        observed.push((
            newer_names_the_person,
            entries_of(delta.get("new_messages"), EDITED),
            listed,
            rows_of(&rows, EDITED)?,
        ));
        let verdict = if newer_names_the_person {
            ("kept", "names-person")
        } else {
            ("dropped", "bot")
        };
        expected.push((
            newer_names_the_person,
            vec![("2026-10-25T11:20:00Z".to_owned(), newer.to_owned())],
            newer_names_the_person,
            vec![(verdict.0.to_owned(), verdict.1.to_owned())],
        ));
    }
    assert_eq!(observed, expected);
    Ok(())
}

/// A delta an earlier fetch wrote can list both versions of one message, by time, the newer
/// last. Every reader takes that last entry: `ctx pending` lists the message once, at the newer
/// version's time and text, which is where the marker cuts pages, and `ctx eligible` puts its
/// row there too.
#[test]
fn a_delta_that_lists_two_versions_of_a_message_is_read_at_the_newer() -> Result<()> {
    let versions = [
        ("2026-10-25T11:10:00Z", "first draft"),
        ("2026-10-25T11:20:00Z", "second draft"),
    ];
    let fixture = Fixture::new("two-versions-listed", false)?;
    fixture.edit_records(|records| {
        for (ts, text) in versions {
            records.push(comment_line(EDITED, ts, "ada", "User", text));
        }
        Ok(())
    })?;
    fixture.edit_messages(|messages| {
        for (ts, text) in versions {
            messages.push(
                json!({"pointer": EDITED, "label": "comment", "ts": ts, "author": "ada",
                "is_reply": false, "thread": null, "excerpt": text, "matches": []}),
            );
        }
        Ok(())
    })?;
    let pending = fixture.ctx(&["--json", "pending"])?;
    let rows = fixture.ctx(&["--json", "eligible", "--window", WINDOW])?;

    assert!(pending.status.success(), "{pending:?}");
    assert!(rows.status.success(), "{rows:?}");
    let answer: Value = serde_json::from_slice(&pending.stdout)?;
    let judged: Value = serde_json::from_slice(&rows.stdout)?;
    let newer = vec![("2026-10-25T11:20:00Z".to_owned(), "second draft".to_owned())];
    assert_eq!(
        entries_of(answer.pointer("/data/delta/new_messages"), EDITED),
        newer
    );
    let row_times: Vec<String> = entries_of(judged.pointer("/data/windows/0/messages"), EDITED)
        .into_iter()
        .map(|(ts, _)| ts)
        .collect();
    assert_eq!(row_times, vec!["2026-10-25T11:20:00Z".to_owned()]);
    Ok(())
}
