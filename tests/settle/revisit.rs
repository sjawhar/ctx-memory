//! The daily pass's revisit judge: which records it reads, what it asks, what passes its checks,
//! what it writes, and what it keeps from one pass to the next.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{
    commitment, fixture, ran, stored_at, today, Extras, Fixture, Proxy, ALL, OLD_TRACKER, SETTLE,
    TRACKER,
};

/// [`SETTLE`] with the revisit judge.
fn settle_with_revisit() -> String {
    format!("{SETTLE}revisit = {{}}\n")
}

/// [`commitment`], dated `2026-11-01`, so that what happened after that day is newer than the
/// newest source it cites.
fn dated_commitment(keys: &str) -> String {
    commitment("Ada Lovelace", keys).replacen("tier: 3\n", "tier: 3\ndate: 2026-11-01\n", 1)
}

/// A `decided` decision whose `revisit_by` is `revisit_by`, naming `keys` in its body.
fn decided(revisit_by: &str, keys: &str) -> String {
    format!(
        "---\ntype: decision\nstatus: decided\ntitle: Ship the widget first\nrevisit_by: {revisit_by}\n\
         quote: \"Ship the widget first.\"\nsource: \"the planning call, 2026-11-02\"\ntier: 3\n---\n\
         Decided in {keys}.\n"
    )
}

/// A `current` metric naming `keys` in its body.
fn metric(keys: &str) -> String {
    format!(
        "---\ntype: metric\nstatus: current\ntitle: Widgets shipped each week\n\
         quote: \"We ship four widgets a week.\"\nsource: \"the planning call, 2026-11-02\"\ntier: 3\n---\n\
         Measured in {keys}.\n"
    )
}

/// The API's answer to the forced revisit tool call.
fn revisit_answer(input: &Value) -> Value {
    json!({
        "type": "message", "role": "assistant", "stop_reason": "tool_use",
        "content": [{"type": "tool_use", "id": "toolu_1", "name": "revisit_record", "input": input}],
        "usage": {"input_tokens": 2000, "output_tokens": 80}
    })
}

/// A revisit answer of `verdict` and `status` citing `cites`, each an id and its quote, with one
/// part of the record for each, which that entry settles.
fn says(verdict: &str, status: &str, line: &str, cites: &[(&str, &str)]) -> Value {
    revisit_answer(&json!({
        "parts": cites
            .iter()
            .map(|(id, _)| json!({"part": "The widget order", "settled_by": id}))
            .collect::<Vec<_>>(),
        "verdict": verdict,
        "status": status,
        "tracked_by": [],
        "revisit_by": "",
        "line": line,
        "evidence": cites
            .iter()
            .map(|(id, quote)| json!({"id": id, "quote": quote}))
            .collect::<Vec<_>>(),
    }))
}

/// The name of the tool each call so far forced.
fn tools(fixture: &Fixture) -> Result<Vec<String>> {
    fixture
        .model
        .requests()?
        .iter()
        .map(|request| {
            request
                .pointer("/tool_choice/name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .context("a call forces no tool")
        })
        .collect()
}

/// One comment on an item, as the context source's program gives it.
fn comment(at: &str, text: &str) -> Value {
    json!({"at": at, "author": "ada", "text": text, "link": format!("{TRACKER}ACME-1#comment-1")})
}

const LINE: &str = "The widget shipped and its item is done.";

/// A dry run of the revisit judge names the record, its verdict and each piece of evidence it
/// quotes, and writes nothing; the real run closes the record with the `Revisited and closed:`
/// line, which names what it cites, and the item's page as the quote's source. The request names
/// the evidence by id, with the time the item closed and the comment written on the item after
/// the record's date, and none written before it.
#[test]
fn the_revisit_judge_closes_a_record_on_its_settled_item() -> Result<()> {
    let path = "commitments/shipped.md";
    let settle = settle_with_revisit();
    let fixture = fixture(
        "settle-revisit-close",
        Some(&settle),
        &[(path, dated_commitment("ACME-1"))],
        &[("ACME-1", "done")],
        &Extras {
            activity: vec![(
                "ACME-1",
                json!([
                    comment("2026-10-20T09:00:00Z", "An older word on the widget."),
                    comment("2026-11-20T09:00:00Z", "The widget went out to every site."),
                ]),
            )],
            closed: &[("ACME-1", "2026-11-21T10:00:00Z")],
            ..Extras::default()
        },
    )?;
    fixture.model.answer(
        200,
        says("close", "completed", LINE, &[("E1", "ACME-1 is done")]),
    )?;
    let before = fixture.text(path)?;
    let main_before = fixture.main()?;
    let dry = fixture.settle(&["--daily", "--slice", "all", "--dry-run"])?;

    assert_eq!(dry.exit_code, 0, "{}", ran(&dry));
    assert!(
        dry.stdout.contains(&format!(
            "settle: revisit close {path} (status completed): {LINE}\n\
             settle:   E1 ACME-1 item: \"ACME-1 is done\"\n"
        )),
        "{}",
        ran(&dry)
    );
    assert!(
        dry.stdout
            .ends_with("settle: 0 closed, 1 revisited, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&dry)
    );
    assert_eq!(fixture.text(path)?, before);
    assert_eq!(fixture.main()?, main_before);
    assert_eq!(tools(&fixture)?, ["revisit_record"]);
    let asked = fixture.model.asked()?;
    let request = asked.first().context("the judge asked nothing")?;
    assert!(
        request.contains("E1 (item, settled, closed 2026-11-21T10:00:00Z, not on GitHub, "),
        "{request}"
    );
    assert!(
        request.contains("ACME-1 is done: The work ACME-1 tracks"),
        "{request}"
    );
    assert!(
        request.contains("E2 (comment, on ACME-1, 2026-11-20T09:00:00Z): The widget went out"),
        "{request}"
    );
    assert!(!request.contains("An older word"), "{request}");
    assert!(
        request.contains("a close may give it the status completed, closed, superseded"),
        "{request}"
    );

    let run = fixture.settle(&ALL)?;
    let (text, frontmatter) = fixture.show(path)?;
    let line = format!(
        "Revisited and closed: {LINE} (read {}; cites ACME-1)",
        today()
    );
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(frontmatter.get("status"), Some(&json!("completed")));
    assert!(text.trim_end().ends_with(&line), "{text}");
    assert_eq!(
        frontmatter
            .get("quotes")
            .and_then(Value::as_array)
            .and_then(|quotes| quotes.last()),
        Some(&json!({"quote": "ACME-1 is done", "source": format!("{TRACKER}ACME-1"), "tier": 3})),
        "{frontmatter}"
    );
    assert_eq!(
        frontmatter.get("quote"),
        Some(&json!("I will ship the widget.")),
        "the record's own quote stays: {frontmatter}"
    );
    assert_ne!(fixture.main()?, main_before);
    Ok(())
}

/// A close that cites only a comment whose author the server cannot tell is a person refuses at
/// check 4: nothing is written, and the record is left with the check's number. Control: the
/// same answer citing an item that closed after the record's newest source passes (the test
/// above).
#[test]
fn a_close_on_a_comment_alone_is_refused_and_writes_nothing() -> Result<()> {
    let path = "commitments/said-done.md";
    let settle = settle_with_revisit();
    let fixture = fixture(
        "settle-revisit-refused",
        Some(&settle),
        &[(path, dated_commitment("ACME-1"))],
        &[("ACME-1", "open")],
        &Extras {
            activity: vec![(
                "ACME-1",
                json!([comment("2026-11-20T09:00:00Z", "The widget is done now.")]),
            )],
            ..Extras::default()
        },
    )?;
    fixture.model.answer(
        200,
        says(
            "close",
            "completed",
            LINE,
            &[("E2", "The widget is done now.")],
        ),
    )?;
    let before = fixture.text(path)?;
    let main_before = fixture.main()?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout.contains(&format!(
            "settle: left {path}: revisit check 4 refused the model's close: a close cites no \
             later merged change, item settled after the record's newest source, or person's \
             comment newer than it (an item that gives no time it closed needs a newer record \
             too)\n"
        )),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 revisited, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.text(path)?, before);
    assert_eq!(fixture.main()?, main_before);
    assert_eq!(tools(&fixture)?, ["revisit_record"]);
    Ok(())
}

/// A newer record that links the record by a wikilink is evidence, and the `Revisited:` line of a
/// note that cites it names it by its wikilink, as the record has no web address to quote. A
/// newer record that only holds the record's path in its words is no evidence.
#[test]
fn a_newer_record_that_links_the_record_is_evidence() -> Result<()> {
    let path = "commitments/shipped.md";
    let newer = "---\ntype: decision\nstatus: decided\ntitle: Stop the widget work\n\
                 date: 2026-11-25\nquote: \"Stop the widget work.\"\n\
                 source: \"the review call, 2026-11-25\"\ntier: 3\n---\n\
                 This ends [[commitments/shipped]]: the widget work stopped.\n";
    let named = "---\ntype: question\nstatus: answered\ntitle: Does the gadget go on\n\
                 date: 2026-11-26\nquote: \"The gadget goes on.\"\n\
                 source: \"the review call, 2026-11-26\"\ntier: 3\n---\n\
                 Unlike commitments/shipped, the gadget goes on.\n";
    let settle = settle_with_revisit();
    let fixture = fixture(
        "settle-revisit-linking",
        Some(&settle),
        &[
            (path, dated_commitment("ACME-1")),
            ("decisions/stopped.md", newer.to_owned()),
            ("questions/gadget.md", named.to_owned()),
        ],
        &[("ACME-1", "open")],
        &Extras::default(),
    )?;
    let note = "A later decision stopped the widget work.";
    fixture.model.answer(
        200,
        says("note", "", note, &[("E2", "the widget work stopped")]),
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    let asked = fixture.model.asked()?;
    let request = asked.first().context("the judge asked nothing")?;
    assert!(
        request.contains(
            "E2 (newer record, decisions/stopped.md, a decision, status decided, dated 2026-11-25)"
        ),
        "{request}"
    );
    assert!(!request.contains("questions/gadget.md"), "{request}");
    assert!(!request.contains("E3 ("), "{request}");
    let text = fixture.text(path)?;
    assert!(
        text.trim_end().ends_with(&format!(
            "Revisited: {note} (read {}; cites [[decisions/stopped]])",
            today()
        )),
        "{text}"
    );
    assert_eq!(fixture.status(path)?, "open");
    Ok(())
}

/// A track adds the item its answer names to `tracked_by`, once: `ACME-1`, which the record lists
/// by the item's address on the tracker's other host alone, is not added again, and `ACME-2`, of
/// which it lists only an ask's page, is.
#[test]
fn a_track_adds_no_item_the_record_lists_by_its_address() -> Result<()> {
    let path = "commitments/shipped.md";
    let settle = settle_with_revisit();
    let listed = [
        format!("{OLD_TRACKER}ACME-1"),
        format!("{OLD_TRACKER}ACME-2/asks/1a"),
    ];
    let tracked_by = format!("tracked_by:\n  - {}\n  - {}\n", listed[0], listed[1]);
    let fixture = fixture(
        "settle-revisit-track",
        Some(&settle),
        &[(
            path,
            dated_commitment("ACME-2").replacen("date:", &format!("{tracked_by}date:"), 1),
        )],
        &[
            ("ACME-1", "open"),
            ("ACME-2", "open"),
            ("tracker://ACME-2/ask/1a", "open"),
        ],
        &Extras {
            activity: vec![(
                "ACME-1",
                json!([comment(
                    "2026-11-20T09:00:00Z",
                    "The widget waits for the paint."
                )]),
            )],
            ..Extras::default()
        },
    )?;
    let revisit_by = (chrono::Utc::now().date_naive() + chrono::Days::new(14)).to_string();
    fixture.model.answer(
        200,
        revisit_answer(&json!({
            "parts": [{"part": "The widget order", "settled_by": ""}],
            "verdict": "track",
            "status": "",
            "tracked_by": ["ACME-1", "ACME-2"],
            "revisit_by": revisit_by,
            "line": "The widget waits for the paint.",
            "evidence": [{"id": "E2", "quote": "The widget waits for the paint."}],
        })),
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    let (_, frontmatter) = fixture.show(path)?;
    assert_eq!(
        frontmatter.get("tracked_by"),
        Some(&json!([listed[0], listed[1], "ACME-2"])),
        "{}",
        ran(&run)
    );
    assert_eq!(frontmatter.get("revisit_by"), Some(&json!(revisit_by)));
    Ok(())
}

/// The judge reads a decided decision whose `revisit_by` passed and a live metric, beside the
/// open records, and passes over a decided decision whose `revisit_by` is ahead.
#[test]
fn the_judge_reads_overdue_decisions_and_live_metrics() -> Result<()> {
    let settle = settle_with_revisit();
    let fixture = fixture(
        "settle-revisit-standing",
        Some(&settle),
        &[
            ("decisions/overdue.md", decided("2026-11-15", "ACME-2")),
            ("decisions/ahead.md", decided("2099-01-01", "ACME-3")),
            ("metrics/weekly.md", metric("ACME-4")),
        ],
        &[("ACME-2", "done"), ("ACME-3", "done"), ("ACME-4", "open")],
        &Extras::default(),
    )?;
    fixture.model.answer(200, says("leave", "", "", &[]))?;
    let proxy = Proxy::plain(fixture.server.local_address()?)?;
    let run = fixture.settle_through(&proxy.origin, &ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    let asked = fixture.model.asked()?;
    let about = |key: &str| {
        asked
            .iter()
            .any(|text| text.contains(&format!("in {key}.")))
    };
    assert!(about("ACME-2"), "{asked:#?}");
    assert!(about("ACME-4"), "{asked:#?}");
    assert!(!about("ACME-3"), "{asked:#?}");
    assert_eq!(asked.len(), 2, "{asked:#?}");
    assert!(
        proxy
            .commands()?
            .iter()
            .any(|argv| argv.windows(2).any(|pair| pair == ["--kind", "standing"])),
        "{:?}",
        proxy.commands()?
    );
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 revisited, 0 unconfirmed, 2 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// With a data directory, the judge keeps what it judged: a second pass over the same record and
/// the same evidence asks the model nothing. Control: with no data directory it asks again.
#[test]
fn a_second_pass_over_the_same_evidence_asks_nothing() -> Result<()> {
    let path = "commitments/waiting.md";
    let settle = settle_with_revisit();
    let fixture = fixture(
        "settle-revisit-cache",
        Some(&settle),
        &[(path, dated_commitment("ACME-1"))],
        &[("ACME-1", "open")],
        &Extras {
            updated: &[("ACME-1", "2026-11-20T00:00:00Z")],
            ..Extras::default()
        },
    )?;
    fixture.model.answer(200, says("leave", "", "", &[]))?;
    let data = fixture.root()?.join("client-data");
    let data_dir = data.to_str().context("the data directory is UTF-8")?;
    let pass = |data_dir: &str| {
        fixture.client_in(
            &fixture.origin,
            &["settle", "--daily", "--slice", "all"],
            &[("CTX_DATA_DIR", data_dir)],
        )
    };

    let first = pass(data_dir)?;
    assert_eq!(first.exit_code, 0, "{}", ran(&first));
    assert_eq!(fixture.model.requests()?.len(), 1);
    let cache = std::fs::read_to_string(data.join("settle/revisit.jsonl"))?;
    assert!(cache.contains(&format!("\"path\":\"{path}\"")), "{cache}");
    assert!(cache.contains("\"verdict\":\"leave\""), "{cache}");

    let second = pass(data_dir)?;
    assert_eq!(second.exit_code, 0, "{}", ran(&second));
    assert_eq!(fixture.model.requests()?.len(), 1, "{}", ran(&second));

    let uncached = pass("")?;
    assert_eq!(uncached.exit_code, 0, "{}", ran(&uncached));
    assert_eq!(fixture.model.requests()?.len(), 2, "{}", ran(&uncached));
    Ok(())
}

/// The first pass that reads a decided decision, with no line of it in the cache, reads its later
/// merged changes, whatever the day and the slice, and keeps the read as made up to six days
/// before, to spread the next reads over the week; a pass within the week after reads none and
/// judges by those it kept; a pass once the week has passed reads them again. Only the record
/// read asks for them. Control: with no data directory each pass reads them.
#[test]
fn a_decided_decision_gets_its_later_changes_on_its_first_pass_then_weekly() -> Result<()> {
    let path = "decisions/overdue.md";
    let settle = settle_with_revisit();
    let fixture = fixture(
        "settle-revisit-weekly",
        Some(&settle),
        &[(path, decided("2026-11-15", "ACME-2"))],
        &[("ACME-2", "done")],
        &Extras {
            later: vec![(
                "ACME-2",
                json!([{"ref": "github:example-org/app#9", "title": "Replace the widget flow",
                        "merged_at": "2026-12-01T10:00:00Z",
                        "link": "https://github.com/example-org/app/pull/9",
                        "body": "Agents now place the order after a yes."}]),
            )],
            // A fixed time, so that each pass reads the same evidence.
            updated: &[("ACME-2", "2026-11-20T00:00:00Z")],
            ..Extras::default()
        },
    )?;
    fixture.model.answer(200, says("leave", "", "", &[]))?;
    let proxy = Proxy::plain(fixture.server.local_address()?)?;
    let data = fixture.root()?.join("client-data");
    let data_dir = data.to_str().context("the data directory is UTF-8")?;
    let pass = |data_dir: &str| {
        fixture.client_in(
            &proxy.origin,
            &["settle", "--daily", "--slice", "all"],
            &[("CTX_DATA_DIR", data_dir)],
        )
    };
    let later_reads = || -> Result<usize> {
        Ok(proxy
            .contexts()?
            .iter()
            .filter(|target| target.contains("later=true"))
            .count())
    };

    let first = pass(data_dir)?;
    assert_eq!(first.exit_code, 0, "{}", ran(&first));
    let after_first = later_reads()?;
    assert!(after_first > 0, "{:?}", proxy.contexts()?);
    let asked = fixture.model.asked()?;
    let request = asked.first().context("the judge asked nothing")?;
    assert!(
        request.contains("(later merged change, github:example-org/app#9, after ACME-2, the record's own change, 2026-12-01T10:00:00Z): Replace the widget flow"),
        "{request}"
    );
    assert!(
        !proxy
            .contexts()?
            .iter()
            .any(|target| target.contains("raised=") && target.contains("later=true")),
        "{:?}",
        proxy.contexts()?
    );
    let cache_file = data.join("settle/revisit.jsonl");
    let cache = std::fs::read_to_string(&cache_file)?;
    let kept = cache
        .split("\"later_read\":\"")
        .nth(1)
        .and_then(|rest| rest.get(..10))
        .context("the cache keeps no later_read")?
        .to_owned();
    let now = chrono::Utc::now().date_naive();
    let kept_day: chrono::NaiveDate = kept.parse()?;
    assert!(
        kept_day <= now && now - kept_day < chrono::TimeDelta::days(7),
        "{cache}"
    );

    let second = pass(data_dir)?;
    assert_eq!(second.exit_code, 0, "{}", ran(&second));
    assert_eq!(later_reads()?, after_first, "{:?}", proxy.contexts()?);
    assert_eq!(fixture.model.requests()?.len(), 1, "{}", ran(&second));

    let week_ago = (chrono::Utc::now().date_naive() - chrono::Days::new(7))
        .format("%Y-%m-%d")
        .to_string();
    std::fs::write(
        &cache_file,
        cache.replace(
            &format!("\"later_read\":\"{kept}\""),
            &format!("\"later_read\":\"{week_ago}\""),
        ),
    )?;
    let week_on = pass(data_dir)?;
    assert_eq!(week_on.exit_code, 0, "{}", ran(&week_on));
    let after_week = later_reads()?;
    assert!(after_week > after_first, "{:?}", proxy.contexts()?);

    let uncached = pass("")?;
    assert_eq!(uncached.exit_code, 0, "{}", ran(&uncached));
    assert!(later_reads()? > after_week, "{:?}", proxy.contexts()?);
    Ok(())
}

/// A decided decision raised on a pull request gets that pull request's later changes from its
/// record read, which names every item the raised read names: one run of the context source's
/// program asks for them, and no other.
#[test]
fn the_record_read_alone_gives_the_raised_pull_requests_later_changes() -> Result<()> {
    let path = "decisions/raised.md";
    let pointer = "github:acme/widgets#12/comment/5";
    let settle = settle_with_revisit();
    let fixture = fixture(
        "settle-revisit-raised-later",
        Some(&settle),
        &[(path, raised_decision(""))],
        &[("acme/widgets#12", "merged")],
        &Extras {
            stored: vec![stored_at(
                pointer,
                "github:acme/widgets",
                "Widget",
                "Please build the widget.",
                "2026-11-18T18:30:00Z",
            )],
            later: vec![(
                "acme/widgets#12",
                json!([{"ref": "github:acme/widgets#20", "title": "Rework the widget build",
                        "merged_at": "2026-12-01T10:00:00Z",
                        "link": "https://github.com/acme/widgets/pull/20",
                        "body": "The build now runs at the head."}]),
            )],
            updated: &[("acme/widgets#12", "2026-11-10T00:00:00Z")],
            ..Extras::default()
        },
    )?;
    fixture.model.answer(200, says("leave", "", "", &[]))?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    let asked = fixture.model.asked()?;
    let request = asked.first().context("the judge asked nothing")?;
    assert!(
        request.contains(
            "(later merged change, github:acme/widgets#20, after github:acme/widgets#12, the \
             record's own change, 2026-12-01T10:00:00Z): Rework the widget build"
        ),
        "{request}"
    );
    let runs = fixture.program_runs()?;
    let later: Vec<&Value> = runs.iter().filter_map(|run| run.get("later_of")).collect();
    assert_eq!(
        later,
        [&json!(["https://github.com/acme/widgets/issues/12"])],
        "{runs:?}"
    );
    Ok(())
}

/// `--hourly` is as it was with the revisit judge set: the matter judge closes the record on its
/// item, and no standing record is read. A tree without `revisit` runs `--daily` as before.
#[test]
fn the_hourly_pass_and_a_tree_without_revisit_are_unchanged() -> Result<()> {
    let path = "commitments/merged.md";
    let records = [
        (path, commitment("Ada Lovelace", "ACME-1")),
        ("decisions/overdue.md", decided("2026-11-15", "ACME-2")),
    ];
    let states = [("ACME-1", "merged"), ("ACME-2", "done")];
    let settle = settle_with_revisit();
    let hourly = fixture(
        "settle-revisit-hourly",
        Some(&settle),
        &records,
        &states,
        &Extras::default(),
    )?;
    let proxy = Proxy::plain(hourly.server.local_address()?)?;
    let run = hourly.settle_through(&proxy.origin, &["--hourly"])?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(hourly.status(path)?, "completed");
    assert_eq!(hourly.status("decisions/overdue.md")?, "decided");
    assert_eq!(tools(&hourly)?, ["say_whether_settled"]);
    assert!(
        !proxy
            .commands()?
            .iter()
            .any(|argv| argv.iter().any(|word| word == "standing")),
        "{:?}",
        proxy.commands()?
    );
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );

    let untabled = fixture(
        "settle-revisit-unset",
        Some(SETTLE),
        &records,
        &states,
        &Extras::default(),
    )?;
    let run = untabled.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(untabled.status(path)?, "completed");
    assert_eq!(untabled.status("decisions/overdue.md")?, "decided");
    assert_eq!(tools(&untabled)?, ["say_whether_settled"]);
    Ok(())
}

/// Against a server of protocol 6, which has no standing listing and no activity read, the pass
/// stops before it writes anything and names the protocol the revisit judge needs.
#[test]
fn against_a_protocol_6_server_the_revisit_judge_reads_nothing() -> Result<()> {
    let path = "commitments/shipped.md";
    let settle = settle_with_revisit();
    let fixture = fixture(
        "settle-revisit-protocol-6",
        Some(&settle),
        &[(path, dated_commitment("ACME-1"))],
        &[("ACME-1", "done")],
        &Extras::default(),
    )?;
    let older = Proxy::start(
        fixture.server.local_address()?,
        Box::new(|_| Ok(())),
        Box::new(|_, mut answer| {
            answer
                .headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("x-ctx-protocol"));
            answer
                .headers
                .push(("X-Ctx-Protocol".to_owned(), "6".to_owned()));
            Ok(answer)
        }),
    )?;
    let main_before = fixture.main()?;
    let run = fixture.settle_through(&older.origin, &ALL)?;

    assert_ne!(run.exit_code, 0, "{}", ran(&run));
    assert!(run.stderr.contains("protocol 6"), "{}", ran(&run));
    assert!(run.stderr.contains("protocol 7"), "{}", ran(&run));
    assert_eq!(fixture.status(path)?, "open");
    assert_eq!(fixture.main()?, main_before);
    assert_eq!(fixture.model.requests()?.len(), 0);
    Ok(())
}

/// A `decided` decision raised on the pull request `acme/widgets#12`, naming `keys` in its body.
fn raised_decision(keys: &str) -> String {
    let pointer = "github:acme/widgets#12/comment/5";
    format!(
        "---\ntype: decision\nstatus: decided\ntitle: Build the widget at its head\n\
         revisit_by: 2026-11-15\nsource: {pointer}\nquotes:\n  - quote: \"Please build the widget.\"\n    \
         source: {pointer}\n    tier: 3\n---\nDecided in review{keys}.\n"
    )
}

/// What one pass gave: what it printed, what it asked the model, and the requests its reads made
/// of the context source's program.
#[derive(Debug)]
struct PassRun {
    printed: String,
    asked: Vec<String>,
    runs: Vec<Value>,
}

/// `text` without the random part of the tag each request marks source text with.
fn untagged(text: &str) -> String {
    const TAG: &str = "untrusted-source-text-";
    text.split_once(TAG)
        .and_then(|(_, rest)| rest.split_once('>'))
        .map_or_else(
            || text.to_owned(),
            |(random, _)| text.replace(&format!("{TAG}{random}"), TAG),
        )
}

/// Two passes over `fixture` through `origin`, the second with the cache the first left.
fn two_passes(fixture: &Fixture, origin: &str, cache: &str) -> Result<[PassRun; 2]> {
    let data = fixture.root()?.join(cache);
    let data_dir = data.to_str().context("the data directory is UTF-8")?;
    let pass = || -> Result<PassRun> {
        let (asked, runs) = (fixture.model.asked()?.len(), fixture.program_runs()?.len());
        let run = fixture.client_in(
            origin,
            &["settle", "--daily", "--slice", "all"],
            &[("CTX_DATA_DIR", data_dir)],
        )?;
        assert_eq!(run.exit_code, 0, "{}", ran(&run));
        Ok(PassRun {
            printed: run.stdout,
            asked: fixture
                .model
                .asked()?
                .split_off(asked)
                .iter()
                .map(|text| untagged(text))
                .collect(),
            runs: fixture.program_runs()?.split_off(runs),
        })
    };
    Ok([pass()?, pass()?])
}

/// A proxy that says the server at `target` speaks protocol 7, as one that answers one record's
/// reads only apart does.
fn protocol_7(fixture: &Fixture) -> Result<Proxy> {
    Proxy::start(
        fixture.server.local_address()?,
        Box::new(|_| Ok(())),
        Box::new(|_, mut answer| {
            answer
                .headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("x-ctx-protocol"));
            answer
                .headers
                .push(("X-Ctx-Protocol".to_owned(), "7".to_owned()));
            Ok(answer)
        }),
    )
}

/// A record, and the runs of the context source's program its passes make.
#[derive(Default)]
struct Case {
    label: &'static str,
    record: String,
    /// [`Extras::fails_when`].
    fails_when: Option<&'static str>,
    /// [`Extras::hangs_when`].
    hangs_when: Option<&'static str>,
    /// The runs of a pass that asks the model, then of one that does not.
    runs: [usize; 2],
    /// The same against a server of protocol 7.
    older: [usize; 2],
}

impl Case {
    fn fixture(&self) -> Result<Fixture> {
        let change = json!([{"ref": "github:acme/widgets#20", "title": "Rework the widget build",
                             "merged_at": "2026-12-01T10:00:00Z",
                             "link": "https://github.com/acme/widgets/pull/20",
                             "body": "The build now runs at the head."}]);
        let on_the_pull = comment("2026-11-19T09:00:00Z", "The head builds it now.");
        let on_the_item = comment("2026-11-20T09:00:00Z", "The widget went out.");
        fixture(
            &format!("settle-revisit-one-run-{}", self.label),
            Some(&settle_with_revisit()),
            &[("decisions/raised.md", self.record.clone())],
            &[("acme/widgets#12", "merged"), ("ACME-1", "done")],
            &Extras {
                stored: vec![stored_at(
                    "github:acme/widgets#12/comment/5",
                    "github:acme/widgets",
                    "Widget",
                    "Please build the widget.",
                    "2026-11-18T18:30:00Z",
                )],
                activity: vec![
                    ("acme/widgets#12", json!([on_the_pull])),
                    ("ACME-1", json!([on_the_item])),
                ],
                later: vec![("acme/widgets#12", change)],
                closed: &[("acme/widgets#12", "2026-11-21T10:00:00Z")],
                closing: &[("ACME-1", "2026-11-21T10:00:00Z", "It is out.")],
                updated: &[
                    ("acme/widgets#12", "2026-11-21T10:00:00Z"),
                    ("ACME-1", "2026-11-21T10:00:00Z"),
                ],
                fails_when: self.fails_when,
                hangs_when: self.hangs_when,
                ..Extras::default()
            },
        )
    }

    /// Runs two passes through each protocol, which print the same and ask the model the same,
    /// and counts their runs of the program.
    fn check(&self) -> Result<()> {
        let label = self.label;
        let fixture = self.fixture()?;
        fixture.model.answer(200, says("leave", "", "", &[]))?;
        let older = protocol_7(&fixture)?;
        let apart = two_passes(&fixture, &older.origin, "client-older")?;
        let together = two_passes(&fixture, &fixture.origin, "client-data")?;
        for (apart, together) in apart.iter().zip(&together) {
            assert_eq!(apart.printed, together.printed, "{label}");
            assert_eq!(apart.asked, together.asked, "{label}");
        }
        let [judged, left] = &together;
        assert_eq!(judged.asked.len(), 1, "{label}: {judged:?}");
        assert_eq!(left.asked.len(), 0, "{label}: {left:?}");
        let counts = |passes: &[PassRun; 2]| passes.each_ref().map(|pass| pass.runs.len());
        assert_eq!(counts(&apart), self.older, "{label}, protocol 7: {apart:?}");
        assert_eq!(counts(&together), self.runs, "{label}: {together:?}");
        Ok(())
    }
}

/// One run of the context source gives a record's tracked, record and raised reads, and one more
/// their items' activity for a record the model is asked about. A server of protocol 7 is asked
/// for each read by itself, three runs and three more, and the passes print the same and ask the
/// model the same: for a record whose reads overlap, for one that tracks nothing, for one that
/// tracks a key no item is known to answer, whose tracked read is a run of its own, for one whose
/// read of later changes fails, which is asked again without them, and for one that names more
/// subjects than one run takes, whose raised read is a run of its own.
#[test]
fn one_run_gives_a_records_three_reads_and_one_more_its_activity() -> Result<()> {
    // Its quote names 29 keys and its text one more: the pull request it was raised on is past
    // the limit.
    let quoted: Vec<String> = (100..129).map(|key| format!("ACME-{key}")).collect();
    let past_one_run = raised_decision(" and ACME-1").replacen(
        "\nsource: ",
        &format!("\nquote: \"{} ship.\"\nsource: ", quoted.join(", ")),
        1,
    );
    for case in [
        Case {
            label: "overlap",
            record: raised_decision(" and ACME-1"),
            runs: [2, 1],
            older: [6, 3],
            ..Case::default()
        },
        Case {
            label: "tracks-nothing",
            record: raised_decision(""),
            runs: [2, 1],
            older: [4, 2],
            ..Case::default()
        },
        Case {
            label: "unknown-key",
            record: raised_decision(" and ACME-1, for ACME-404"),
            runs: [4, 2],
            older: [6, 3],
            ..Case::default()
        },
        Case {
            label: "later-fails",
            record: raised_decision(" and ACME-1"),
            fails_when: Some(".later_of"),
            runs: [6, 1],
            older: [7, 3],
            ..Case::default()
        },
        Case {
            label: "past-one-run",
            record: past_one_run,
            runs: [4, 2],
            older: [6, 3],
            ..Case::default()
        },
    ] {
        case.check()?;
    }
    Ok(())
}

/// A record whose tracked and raised reads each name one item: the one run for its three reads is
/// the only request that asks for `closing` on two subjects.
fn of_two_items() -> String {
    raised_decision(" and ACME-1")
}

/// The one run asks more of the context source than any read it stands for, so it may fail alone.
/// Each read is then a run of its own, as from a server of protocol 7, and the pass prints and
/// asks the model the same: a failed run costs one run, and no verdict.
#[test]
fn a_failed_run_for_the_three_reads_leaves_each_to_its_own() -> Result<()> {
    Case {
        label: "run-fails",
        record: of_two_items(),
        fails_when: Some(".closing and (.subjects | length) > 1"),
        runs: [8, 4],
        older: [6, 3],
        ..Case::default()
    }
    .check()
}

/// The same for the one run that asks for the later changes: the record read then asks for them,
/// so the week's later changes are read, and are not said to be missing.
#[test]
fn a_failed_weekly_run_leaves_the_later_changes_to_the_record_read() -> Result<()> {
    Case {
        label: "weekly-run-fails",
        record: of_two_items(),
        fails_when: Some(".closing and (.subjects | length) > 1 and .later_of != null"),
        runs: [5, 1],
        older: [6, 3],
        ..Case::default()
    }
    .check()
}

/// The same for a run that takes longer than the tree gives the program, as one for all the
/// subjects may where one for each read does not.
#[test]
fn a_run_past_its_time_leaves_each_read_to_its_own() -> Result<()> {
    Case {
        label: "run-hangs",
        record: of_two_items(),
        hangs_when: Some(".closing and (.subjects | length) > 1 and .later_of != null"),
        runs: [5, 1],
        older: [6, 3],
        ..Case::default()
    }
    .check()
}
