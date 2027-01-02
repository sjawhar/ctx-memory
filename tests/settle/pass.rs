//! The pass as a whole: what it reads, what it writes, and what it does with an older server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};
use sha2::Digest as _;

use super::support::fake_http::{FakeHttp, Response};
use super::{
    another_writer, argv_of, asks, commitment, fixture, question, ran, Before, Extras, Proxy, ALL,
    SETTLE,
};

/// A record another writer changes between the pass's read and its write is refused as
/// `stale_record`; the pass reads it again once and writes it then, keeping the other writer's
/// change.
#[test]
fn a_stale_record_is_read_again_once() -> Result<()> {
    let path = "commitments/raced.md";
    let fixture = fixture(
        "settle-stale",
        Some(SETTLE),
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let target = fixture.server.local_address()?;
    let raced = Arc::new(Mutex::new(false));
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .no_proxy()
        .build()?;
    let before: Before = Box::new(move |request| {
        if request.path != "/v1/records/put" {
            return Ok(());
        }
        let mut once = raced.lock().map_err(|_| anyhow!("poisoned"))?;
        if *once {
            return Ok(());
        }
        *once = true;
        another_writer(&http, target, path, "Another writer's line.")
    });
    let proxy = Proxy::start(target, before, Box::new(|_, answer| Ok(answer)))?;
    let run = fixture.settle_through(&proxy.origin, &ALL)?;
    let (text, frontmatter) = fixture.show(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(proxy.puts_of(path)?, 2, "{}", ran(&run));
    assert_eq!(frontmatter.get("status"), Some(&json!("completed")));
    assert!(text.contains("Another writer's line."), "{text}");
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// `--dry-run` says what the pass would do and writes nothing.
#[test]
fn a_dry_run_writes_nothing() -> Result<()> {
    let fixture = fixture(
        "settle-dry-run",
        Some(SETTLE),
        &[(
            "commitments/merged.md",
            commitment("Ada Lovelace", "ACME-1"),
        )],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/merged.md")?;
    let main_before = fixture.main()?;
    let run = fixture.settle(&["--daily", "--slice", "all", "--dry-run"])?;
    let after = fixture.text("commitments/merged.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout.contains(
            "settle: closed commitments/merged.md: ACME-1 merged: The widget shipped with it.\n"
        ),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .contains("settle: dry run; nothing was written\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);
    assert_eq!(fixture.main()?, main_before);
    Ok(())
}

/// The slice of `path`: the first byte of its SHA-256, modulo 24.
fn slice_of(path: &str) -> u8 {
    sha2::Sha256::digest(path.as_bytes())
        .first()
        .map_or(0, |byte| byte % 24)
}

/// The 24 daily slices cover each open record exactly once: the record whose path's SHA-256
/// starts with a byte that is the slice, modulo 24.
#[test]
fn the_24_slices_cover_each_path_exactly_once() -> Result<()> {
    let paths: Vec<String> = (1..=30)
        .map(|n| format!("commitments/widget-{n:02}.md"))
        .collect();
    let keys: Vec<String> = (0..paths.len())
        .map(|n| format!("ACME-{}", n + 100))
        .collect();
    let records: Vec<(&str, String)> = paths
        .iter()
        .zip(&keys)
        .map(|(path, key)| (path.as_str(), commitment("Ada Lovelace", key)))
        .collect();
    let states: Vec<(&str, &str)> = keys.iter().map(|key| (key.as_str(), "merged")).collect();
    let fixture = fixture(
        "settle-slices",
        Some(SETTLE),
        &records,
        &states,
        &Extras::default(),
    )?;
    let mut seen: Vec<(String, u8)> = Vec::new();
    for slice in 0..24_u8 {
        let run = fixture.settle(&["--daily", "--slice", &slice.to_string(), "--dry-run"])?;
        anyhow::ensure!(run.exit_code == 0, "{}", ran(&run));
        for line in run.stdout.lines() {
            if let Some(rest) = line.strip_prefix("settle: closed ") {
                let (path, _) = rest
                    .split_once(": ")
                    .context("a closed line names a path")?;
                seen.push((path.to_owned(), slice));
            }
        }
    }
    seen.sort();
    let mut expected: Vec<(String, u8)> = paths
        .iter()
        .map(|path| (path.clone(), slice_of(path)))
        .collect();
    expected.sort();

    assert_eq!(seen, expected);
    Ok(())
}

/// A server whose rules answer has no `settle`, as one older than the pass answers, makes the
/// pass a no-op that says so and exits 0; so does a tree with no `[settle]` table.
#[test]
fn an_older_servers_rules_answer_makes_it_a_no_op() -> Result<()> {
    let path = "commitments/merged.md";
    let tabled = fixture(
        "settle-older-server",
        Some(SETTLE),
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let older = Proxy::start(
        tabled.server.local_address()?,
        Box::new(|_| Ok(())),
        Box::new(|request, answer| {
            if request.path != "/v1/command"
                || !super::argv_of(request)?.iter().any(|word| word == "rules")
            {
                return Ok(answer);
            }
            without_settle(answer)
        }),
    )?;
    let before = tabled.text(path)?;
    let run = tabled.settle_through(&older.origin, &ALL)?;
    let after = tabled.text(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        run.stdout,
        "settle: the server names no [settle] table; nothing to do\n",
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);

    let untabled = fixture(
        "settle-no-table",
        None,
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let before = untabled.text(path)?;
    let run = untabled.settle(&ALL)?;
    let after = untabled.text(path)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        run.stdout,
        "settle: the server names no [settle] table; nothing to do\n",
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);
    Ok(())
}

/// The answer to a forwarded `rules` with no `settle` in its data, as an older server gives it.
fn without_settle(answer: super::Response) -> Result<super::Response> {
    let mut captured: Value = serde_json::from_slice(&answer.body)?;
    let stdout = captured
        .get("stdout")
        .and_then(Value::as_str)
        .context("the rules answer printed nothing")?;
    let mut envelope: Value = serde_json::from_str(stdout)?;
    if let Some(data) = envelope.get_mut("data").and_then(Value::as_object_mut) {
        data.remove("settle");
        data.remove("settle_error");
    }
    if let Some(object) = captured.as_object_mut() {
        object.insert("stdout".to_owned(), json!(format!("{envelope}\n")));
    }
    Ok(super::Response {
        body: captured.to_string().into_bytes(),
        ..answer
    })
}

/// `--hourly` takes the open records a person the table names owns or waits on, and no other.
#[test]
fn the_hourly_pass_takes_the_records_of_the_tables_people() -> Result<()> {
    let fixture = fixture(
        "settle-hourly",
        Some(SETTLE),
        &[
            ("commitments/ada.md", commitment("Ada Lovelace", "ACME-1")),
            (
                "questions/waits-on-ada.md",
                question("Grace Hopper", "Ada Lovelace", "ACME-2"),
            ),
            ("commitments/grace.md", commitment("Grace Hopper", "ACME-8")),
        ],
        &[
            ("ACME-1", "merged"),
            ("ACME-2", "answered"),
            ("ACME-8", "merged"),
        ],
        &Extras::default(),
    )?;
    let hourly = fixture.settle(&["--hourly"])?;
    let ada = fixture.status("commitments/ada.md")?;
    let waits = fixture.status("questions/waits-on-ada.md")?;
    let grace_after_hourly = fixture.status("commitments/grace.md")?;
    let daily = fixture.settle(&ALL)?;
    let grace_after_daily = fixture.status("commitments/grace.md")?;

    assert_eq!(hourly.exit_code, 0, "{}", ran(&hourly));
    assert_eq!(ada, "completed");
    assert_eq!(waits, "answered");
    assert_eq!(grace_after_hourly, "open", "{}", ran(&hourly));
    assert!(
        hourly
            .stdout
            .ends_with("settle: 2 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&hourly)
    );
    assert_eq!(daily.exit_code, 0, "{}", ran(&daily));
    assert_eq!(grace_after_daily, "completed");
    Ok(())
}

/// Five commitments, all on one merged item.
fn five() -> Vec<(&'static str, String)> {
    [
        "commitments/w1.md",
        "commitments/w2.md",
        "commitments/w3.md",
        "commitments/w4.md",
        "commitments/w5.md",
    ]
    .map(|path| (path, commitment("Ada Lovelace", "ACME-1")))
    .to_vec()
}

/// A slice of every record, with `budget` ms to send a request again in after pauses of 100 ms, of
/// which one record has a fifteenth.
fn slice_with(fixture: &super::Fixture, origin: &str, budget: &str) -> Result<super::Local> {
    fixture.client_in(
        origin,
        &["settle", "--daily", "--slice", "all"],
        &[
            ("CTX_TEST_RETRY_BUDGET_MS", budget),
            ("CTX_TEST_RETRY_PAUSE_MS", "100"),
        ],
    )
}

/// How many of `proxy`'s commands start with `words`.
fn times(proxy: &Proxy, words: &[&str]) -> Result<usize> {
    Ok(proxy
        .commands()?
        .iter()
        .filter(|argv| asks(argv, words))
        .count())
}

/// A record the server never answers for is asked for once more, once the server has answered for
/// something else, and is then unreadable, with why. The pass reads the rest and passes: its
/// runner reads no later slice until one that failed passes, so this record would otherwise hold
/// up every other.
#[test]
fn a_record_the_server_never_answers_for_does_not_stop_the_rest() -> Result<()> {
    let failing = "commitments/w2.md";
    for (status, sends) in [(401, 2), (503, 8)] {
        let fixture = fixture(
            "settle-read-failed",
            Some(SETTLE),
            &five(),
            &[("ACME-1", "merged")],
            &Extras::default(),
        )?;
        let proxy = Proxy::start(
            fixture.server.local_address()?,
            Box::new(|_| Ok(())),
            Box::new(move |request, answer| {
                let shows =
                    argv_of(request).is_ok_and(|argv| asks(&argv, &["record", "show", failing]));
                Ok(if shows {
                    Response::json(status, "<html></html>")
                } else {
                    answer
                })
            }),
        )?;
        let run = slice_with(&fixture, &proxy.origin, "15000")?;
        assert_eq!(run.exit_code, 0, "{status}: {}", ran(&run));
        let sent = times(&proxy, &["record", "show", failing])?;
        assert!(
            (2..=sends).contains(&sent),
            "{status}: {sent} {}",
            ran(&run)
        );
        assert!(
            run.stdout.contains(&format!(
                "settle: unreadable {failing}: reading ctx record show"
            )),
            "{status}: {}",
            ran(&run)
        );
        assert!(
            run.stdout
                .ends_with("settle: 4 closed, 0 unconfirmed, 0 left, 1 unreadable\n"),
            "{status}: {}",
            ran(&run)
        );
    }
    Ok(())
}

/// How a server stops answering in the middle of a pass.
#[derive(Clone, Copy, Debug)]
enum Stops {
    /// It answers `401`: it no longer takes the caller's token.
    Refuses,
    /// It answers `401`, and the caller's next token cannot be minted.
    RefusesUnrenewed,
    /// A gateway answers in its place.
    Away,
}

/// A pass whose server stops answering asks it for no more, names each record it did not read, and
/// exits 1: a pass that says it passed is taken to have read every record.
#[test]
fn a_pass_ends_at_a_server_that_stops_answering() -> Result<()> {
    for stops in [Stops::Refuses, Stops::RefusesUnrenewed, Stops::Away] {
        let fixture = fixture(
            "settle-server-gone",
            Some(SETTLE),
            &five(),
            &[("ACME-1", "merged")],
            &Extras::default(),
        )?;
        let main_before = fixture.main()?;
        let stopped = Arc::new(AtomicUsize::new(0));
        let proxy = Proxy::start(
            fixture.server.local_address()?,
            Box::new(|_| Ok(())),
            Box::new(move |request, answer| {
                if argv_of(request).is_ok_and(|argv| asks(&argv, &["record", "show"])) {
                    stopped.store(1, Ordering::SeqCst);
                }
                let status = if matches!(stops, Stops::Away) {
                    503
                } else {
                    401
                };
                Ok(if stopped.load(Ordering::SeqCst) == 0 {
                    answer
                } else {
                    Response::json(status, "<html></html>")
                })
            }),
        )?;
        let metadata = FakeHttp::start()?;
        let identity = "/computeMetadata/v1/instance/service-accounts/default/identity";
        metadata.json(identity, 200, "token-one")?;
        metadata.then_json(identity, 500, "")?;
        let host = metadata.address().to_string();
        let mut settings = vec![
            ("CTX_TEST_RETRY_BUDGET_MS", "1500"),
            ("CTX_TEST_RETRY_PAUSE_MS", "100"),
        ];
        if matches!(stops, Stops::RefusesUnrenewed) {
            settings.extend([
                ("CTX_SERVER_AUDIENCE", proxy.origin.as_str()),
                ("GCE_METADATA_HOST", host.as_str()),
            ]);
        }
        let run = fixture.client_in(
            &proxy.origin,
            &["settle", "--daily", "--slice", "all"],
            &settings,
        )?;
        assert_eq!(run.exit_code, 1, "{stops:?}: {}", ran(&run));
        assert_eq!(
            run.stdout
                .matches(": the server stopped answering, so this one was not read\n")
                .count(),
            4,
            "{stops:?}: {}",
            ran(&run)
        );
        assert!(
            run.stdout
                .ends_with("settle: 0 closed, 0 unconfirmed, 0 left, 5 unreadable\n"),
            "{stops:?}: {}",
            ran(&run)
        );
        assert_eq!(
            run.stdout.contains("minting another failed"),
            matches!(stops, Stops::RefusesUnrenewed),
            "{stops:?}: {}",
            ran(&run)
        );
        assert_eq!(fixture.main()?, main_before, "{stops:?}");
    }
    Ok(())
}

/// A pass more than half of whose records failed exits 1, though the server answers for other
/// things: here it drops every context read, or answers each read of a record with an error of its
/// own.
#[test]
fn a_pass_that_could_not_read_most_records_fails() -> Result<()> {
    for drops_context in [true, false] {
        let fixture = fixture(
            "settle-most-failed",
            Some(SETTLE),
            &five(),
            &[("ACME-1", "merged")],
            &Extras::default(),
        )?;
        let main_before = fixture.main()?;
        let error = json!({"error": {"message": "the index cannot be read"}}).to_string();
        let answer_with = json!({"stdout": error, "stderr": "", "exit_code": 2}).to_string();
        let proxy = Proxy::start(
            fixture.server.local_address()?,
            Box::new(move |request| {
                anyhow::ensure!(
                    !(drops_context && request.path.starts_with("/v1/context")),
                    "dropped"
                );
                Ok(())
            }),
            Box::new(move |request, answer| {
                let shows = argv_of(request).is_ok_and(|argv| asks(&argv, &["record", "show"]));
                Ok(if shows && !drops_context {
                    Response::json(200, &answer_with)
                } else {
                    answer
                })
            }),
        )?;
        let run = slice_with(&fixture, &proxy.origin, "15000")?;
        assert_eq!(run.exit_code, 1, "{drops_context}: {}", ran(&run));
        assert_eq!(
            times(&proxy, &["record", "show"])?,
            10,
            "{drops_context}: {}",
            ran(&run)
        );
        assert!(
            run.stdout
                .ends_with("settle: 0 closed, 0 unconfirmed, 0 left, 5 unreadable\n"),
            "{drops_context}: {}",
            ran(&run)
        );
        assert_eq!(fixture.main()?, main_before, "{drops_context}");
    }
    Ok(())
}

/// A server away for a while, late in a pass that has run longer than a command sends a request
/// again for, costs no record: the pass waits for it, and asks for the record it was at once more.
#[test]
fn a_server_away_late_in_a_long_pass_costs_no_record() -> Result<()> {
    let fixture = fixture(
        "settle-server-away",
        Some(SETTLE),
        &five(),
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let away: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let proxy = Proxy::start(
        fixture.server.local_address()?,
        Box::new(|request| {
            if argv_of(request).is_ok_and(|argv| asks(&argv, &["record", "show"])) {
                std::thread::sleep(Duration::from_millis(1200));
            }
            Ok(())
        }),
        Box::new(move |request, answer| {
            let last = argv_of(request)
                .is_ok_and(|argv| asks(&argv, &["record", "show", "commitments/w5.md"]));
            let mut since = away
                .lock()
                .map_err(|_| anyhow!("the time it went is poisoned"))?;
            if last && since.is_none() {
                *since = Some(Instant::now());
            }
            let gone = since.is_some_and(|since| since.elapsed() < Duration::from_millis(1500));
            Ok(if gone {
                Response::json(503, "<html></html>")
            } else {
                answer
            })
        }),
    )?;
    let run = slice_with(&fixture, &proxy.origin, "4500")?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .ends_with("settle: 5 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    let last = ["record", "show", "commitments/w5.md"];
    assert_eq!(times(&proxy, &last)?, 2, "{}", ran(&run));
    Ok(())
}

/// The daily pass over [`five`], by the matter judge or, with `revisit`, by the revisit judge, with
/// the third record on `ACME-2` and a context source that fails when `fails_when` holds.
fn with_a_source_that_fails(fails_when: &str, revisit: bool) -> Result<super::Local> {
    let mut records = five();
    if let Some((_, text)) = records.get_mut(2) {
        *text = commitment("Ada Lovelace", "ACME-2");
    }
    let table = if revisit {
        format!("{SETTLE}revisit = {{}}\n")
    } else {
        SETTLE.to_owned()
    };
    let fixture = fixture(
        "settle-source-fails",
        Some(&table),
        &records,
        &[("ACME-1", "open"), ("ACME-2", "open")],
        &Extras {
            fails_when: Some(fails_when),
            ..Extras::default()
        },
    )?;
    let main_before = fixture.main()?;
    let run = fixture.settle(&ALL)?;
    assert_eq!(fixture.main()?, main_before, "{}", ran(&run));
    Ok(run)
}

/// With the context source down, as when the allowance of the program's account is used up, the
/// pass reads three records, asks for no more, names each of the rest, and exits 1, so its runner
/// writes no stamp and tries the same records again.
#[test]
fn a_pass_stops_reading_when_the_context_source_gives_no_answer() -> Result<()> {
    for revisit in [false, true] {
        let run = with_a_source_that_fails("true", revisit)?;
        assert_eq!(run.exit_code, 1, "{revisit}: {}", ran(&run));
        for (why, times) in [
            (": the context source is unavailable: ", 3),
            (
                ": the context source was unavailable for the last 3 records, so this one was not read\n",
                2,
            ),
        ] {
            assert_eq!(
                run.stdout.matches(why).count(),
                times,
                "{revisit}: {}",
                ran(&run)
            );
        }
    }
    Ok(())
}

/// A context source that is unavailable for some records only, as when its program leaves the rest
/// of an allowance to others, ends no reading: an answer between them ends the row. But a pass it
/// was unavailable for three records of exits 1, so its runner reads them again in the next run.
/// With one such record it exits 0, since a record the source can never answer for would otherwise
/// hold up every later slice.
#[test]
fn a_pass_reads_on_past_records_the_context_source_gives_no_answer_for() -> Result<()> {
    for revisit in [false, true] {
        for (failing, exit_code, last) in [
            ("ACME-1", 1, "0 unconfirmed, 1 left, 4 unreadable\n"),
            ("ACME-2", 0, "0 unconfirmed, 4 left, 1 unreadable\n"),
        ] {
            let fails_when = format!(r#".subjects | any(test("{failing}"))"#);
            let run = with_a_source_that_fails(&fails_when, revisit)?;
            let told = format!("{failing}, {revisit}: {}", ran(&run));
            assert_eq!(run.exit_code, exit_code, "{told}");
            assert!(run.stdout.ends_with(last), "{told}");
            assert!(!run.stdout.contains("so this one was not read"), "{told}");
        }
    }
    Ok(())
}
