//! How a pass splits the open records into chunks (`chunk_records`).

use std::process::Command;

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, scratch, script_function};
use crate::pass_fixtures::{
    open_record, pass_settings, record_hash, separate_records, PassRig, EXECUTION,
};

/// `chunk_records` of the waiting-on pass over `ctx open --json --threads`' answer listing
/// `items`, `per_chunk` a chunk, on UTC day `day`. The answer goes through a file: the runner
/// hands it to the function in a variable, which no argument-length limit bounds, as a
/// command-line argument would be.
fn chunks_of(items: &[Value], per_chunk: usize, day: u64) -> Result<std::process::Output> {
    let dir = scratch("chunk-records")?;
    let answer = dir.join("open.json");
    std::fs::write(
        &answer,
        json!({"version": 1, "command": "open", "data": {"items": items}}).to_string(),
    )?;
    let output = Command::new("sh")
        .args(["-eu", "-c"])
        .arg(format!(
            "{}\n{}\n{}\npass=waiting-on\nchunk_records \"$(cat \"$1\")\" \"$2\" \"$3\"",
            pass_settings()?,
            script_function("refuse")?,
            script_function("chunk_records")?
        ))
        .arg("sh")
        .arg(&answer)
        .arg(per_chunk.to_string())
        .arg(day.to_string())
        .output()
        .context("running chunk_records");
    remove_scratch(&dir)?;
    output
}

/// The record paths of each chunk `chunk_records` answered.
fn chunk_paths(output: &std::process::Output) -> Result<Vec<Vec<String>>> {
    ensure!(
        output.status.success(),
        "chunk_records failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let chunks: Vec<Vec<Value>> = serde_json::from_slice(&output.stdout)?;
    Ok(chunks
        .iter()
        .map(|chunk| {
            chunk
                .iter()
                .map(|record| record["path"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .collect())
}

/// Groups of records fill chunks in the order of their smallest thread key: a chunk takes
/// consecutive groups up to the chunk size, and a group larger than that, up to twice the chunk
/// size, is a chunk of its own. A record that cites none is a group of its own, keyed by its
/// path. Each entry carries the path and the hash the open read gave.
#[test]
fn chunk_records_fills_chunks_with_whole_groups_in_key_order() -> Result<()> {
    let mut items: Vec<Value> = (0..26)
        .map(|n| open_record(&format!("questions/t{n:02}.md"), &["echo:T"]))
        .collect();
    items.extend((0..4).map(|n| open_record(&format!("questions/u{n}.md"), &["echo:U"])));
    let chunks = chunk_paths(&chunks_of(&items, 25, 0)?)?;
    let expected_t: Vec<String> = (0..26).map(|n| format!("questions/t{n:02}.md")).collect();
    let expected_u: Vec<String> = (0..4).map(|n| format!("questions/u{n}.md")).collect();
    ensure!(
        chunks == vec![expected_t, expected_u],
        "the 26 records of T and the 4 of U are not two chunks: {chunks:?}"
    );

    let mixed = vec![
        open_record("questions/c.md", &[]),
        open_record("questions/x.md", &["echo:W", "echo:A"]),
        open_record("questions/y.md", &["echo:A"]),
        open_record("questions/a.md", &[]),
        open_record("questions/b.md", &[]),
    ];
    let chunks = chunk_paths(&chunks_of(&mixed, 2, 0)?)?;
    ensure!(
        chunks
            == vec![
                vec!["questions/x.md".to_owned(), "questions/y.md".to_owned()],
                vec!["questions/a.md".to_owned(), "questions/b.md".to_owned()],
                vec!["questions/c.md".to_owned()],
            ],
        "the group of A did not come first, or thread-less records did not fill chunks in path \
         order: {chunks:?}"
    );

    let output = chunks_of(&mixed, 2, 0)?;
    let value: Value = serde_json::from_slice(&output.stdout)?;
    ensure!(
        value.pointer("/0/0")
            == Some(&json!({"path": "questions/x.md", "sha256": record_hash("questions/x.md")})),
        "a chunk entry is not the record's path and hash alone: {value}"
    );
    Ok(())
}

/// Two records that cite one thread are one group, also when one of them cites a smaller thread
/// as well: A cites `echo:A` and `echo:Z`, B only `echo:Z`, and 25 records of threads between
/// those keys would part them in chunks of 25 if each record went with its smallest key alone.
/// They share a chunk, so the revisit pass can compare them. A record that cites the threads of
/// two groups already formed joins them: with `a` on `k:a` and `c` on `k:z` listed first, `b` on
/// both makes the three one group, the first chunk.
#[test]
fn chunk_records_groups_records_that_share_any_thread() -> Result<()> {
    let fillers: Vec<Value> = (0..25)
        .map(|n| {
            open_record(
                &format!("questions/f{n:02}.md"),
                &[&format!("echo:M{n:02}")],
            )
        })
        .collect();
    let mut items = vec![
        open_record("questions/a.md", &["echo:A", "echo:Z"]),
        open_record("questions/b.md", &["echo:Z"]),
    ];
    items.extend(fillers);
    // The control: by smallest key alone, A (echo:A) comes first and B (echo:Z) last, with the
    // 25 others between them, so B would be 26th, past a chunk of 25.
    let mut smallest: Vec<&str> = vec!["echo:A", "echo:Z"];
    smallest.extend((0..25).map(|_| "echo:M"));
    smallest.sort_unstable();
    ensure!(
        smallest.iter().rposition(|key| *key == "echo:Z") == Some(26),
        "the records would not be parted by their smallest keys, so this test checks nothing"
    );

    let chunks = chunk_paths(&chunks_of(&items, 25, 0)?)?;
    ensure!(
        chunks
            .iter()
            .any(|chunk| chunk.contains(&"questions/a.md".to_owned())
                && chunk.contains(&"questions/b.md".to_owned())),
        "A and B, which both cite echo:Z, are in different chunks: {chunks:?}"
    );
    ensure!(
        chunks.iter().map(Vec::len).sum::<usize>() == 27,
        "the chunks do not hold each record once: {chunks:?}"
    );

    let mut bridged = vec![
        open_record("questions/a.md", &["k:a"]),
        open_record("questions/c.md", &["k:z"]),
        open_record("questions/b.md", &["k:a", "k:z"]),
    ];
    bridged
        .extend((0..6).map(|n| open_record(&format!("questions/f{n}.md"), &[&format!("k:m{n}")])));
    let chunks = chunk_paths(&chunks_of(&bridged, 3, 0)?)?;
    ensure!(
        chunks.first()
            == Some(&vec![
                "questions/a.md".to_owned(),
                "questions/b.md".to_owned(),
                "questions/c.md".to_owned(),
            ]),
        "b, which cites the threads of a and of c, did not join them in one chunk: {chunks:?}"
    );
    Ok(())
}

/// A group of more than twice the chunk size is split into chunks of the chunk size, in the
/// order of each record's smallest key and then its path, and the pass says so in one line; a
/// group of exactly twice the chunk size is still one chunk, and no line says it was split.
#[test]
fn chunk_records_splits_a_group_over_twice_per_chunk_and_says_so() -> Result<()> {
    let one_thread = |count: usize| -> Vec<Value> {
        (0..count)
            .map(|n| open_record(&format!("questions/p{n:02}.md"), &["echo:T"]))
            .collect()
    };
    let paths = |range: std::ops::Range<usize>| -> Vec<String> {
        range.map(|n| format!("questions/p{n:02}.md")).collect()
    };

    let output = chunks_of(&one_thread(51), 25, 0)?;
    let chunks = chunk_paths(&output)?;
    ensure!(
        chunks == vec![paths(0..25), paths(25..50), paths(50..51)],
        "a group of 51 records is not three chunks of 25, 25 and 1 in path order: {chunks:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let said: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("split"))
        .collect();
    ensure!(
        said == ["run-cycle: waiting-on: 51 records that share threads were split into 3 chunks"],
        "the split is not said in one line: {stderr}"
    );

    let output = chunks_of(&one_thread(50), 25, 0)?;
    ensure!(
        chunk_paths(&output)? == vec![paths(0..50)]
            && !String::from_utf8_lossy(&output.stderr).contains("split"),
        "a group of twice the chunk size was split: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Each chunk lists its records from the offset the UTC day gives, the day's number modulo the
/// chunk's length, so a session that runs out of time stops at different records on different
/// days; a group split into chunks is turned the same way first, by the day's number modulo the
/// group's size, so different records share a chunk on different days. `run_pass` reads the day
/// from the clock.
#[test]
fn chunk_records_starts_each_chunk_at_a_different_record_each_day() -> Result<()> {
    let q =
        |ns: &[usize]| -> Vec<String> { ns.iter().map(|n| format!("questions/q{n}.md")).collect() };
    for (day, expected) in [(0, q(&[1, 2, 3])), (1, q(&[2, 3, 1])), (2, q(&[3, 1, 2]))] {
        let chunks = chunk_paths(&chunks_of(&separate_records(3), 3, day)?)?;
        ensure!(
            chunks == vec![expected.clone()],
            "day {day}: the chunk is not {expected:?}: {chunks:?}"
        );
    }

    let one_thread: Vec<Value> = (0..51)
        .map(|n| open_record(&format!("questions/p{n:02}.md"), &["echo:T"]))
        .collect();
    let chunks = chunk_paths(&chunks_of(&one_thread, 25, 1)?)?;
    let mut first: Vec<String> = chunks.first().cloned().unwrap_or_default();
    ensure!(
        first.first().map(String::as_str) == Some("questions/p02.md"),
        "on day 1 the split group's first chunk does not start at its third record: {chunks:?}"
    );
    first.sort();
    ensure!(
        first
            == (1..26)
                .map(|n| format!("questions/p{n:02}.md"))
                .collect::<Vec<_>>(),
        "on day 1 the split group's first chunk is not its records 1 to 25: {chunks:?}"
    );

    let rig = PassRig::new("pass-day", "waiting-on", &separate_records(3))?;
    rig.on_day(20_432)?;
    let verdict = rig.run("waiting-on", Some(3))?;
    ensure!(
        verdict.status.success(),
        "the pass failed: {}",
        verdict.stderr
    );
    let records = rig.session_file(&format!("{EXECUTION}.c1.records.json"))?;
    let listed: Vec<&str> = records
        .pointer("/records")
        .and_then(Value::as_array)
        .map(|records| records.iter().filter_map(|r| r["path"].as_str()).collect())
        .unwrap_or_default();
    ensure!(
        listed == ["questions/q3.md", "questions/q1.md", "questions/q2.md"],
        "on UTC day 20432 (20432 mod 3 is 2) the chunk does not start at its third record: \
         {records}"
    );
    Ok(())
}

/// A pass with more chunks than the runner keeps apart is refused before any session.
#[test]
fn a_pass_with_too_many_chunks_is_refused() -> Result<()> {
    let settings = pass_settings()?;
    let most: usize = settings
        .lines()
        .find_map(|line| line.strip_prefix("MAX_CHUNKS="))
        .context("passes.sh sets no MAX_CHUNKS")?
        .parse()?;
    let output = chunks_of(&separate_records(most + 1), 1, 0)?;
    ensure!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains(&format!("{} chunks", most + 1)),
        "{} chunks were not refused: {}",
        most + 1,
        String::from_utf8_lossy(&output.stderr)
    );
    let output = chunks_of(&separate_records(most), 1, 0)?;
    ensure!(
        output.status.success(),
        "{most} chunks were refused: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
