//! The pass as a whole: what it reads, what it writes, and what it does with an older server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};
use sha2::Digest as _;

use super::{
    another_writer, commitment, fixture, question, ran, Before, Extras, Proxy, ALL, SETTLE,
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
