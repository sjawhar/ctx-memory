//! `[[ingest.rewind]]` through the `ctx` binary, on a Calendar source against the fake Google's
//! Calendar MCP server. The first fetch whose window ends at or after an entry's `at` lists that
//! calendar from the entry's `from`, says so in one line, and stores nothing the calendar
//! delivered before; every other calendar lists on from its own cursor, and so does that
//! calendar in every later fetch. The record of an applied rewind is written before the cursors
//! move, so a fetch stopped between the two, or a lost record, applies the rewind once more and
//! stores nothing twice. A malformed entry stops the fetch before it reads anything, and a fetch
//! that cannot take the fetch lease rewinds nothing.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Duration, NaiveDateTime, SecondsFormat, SubsecRound as _, Utc};
use ctx_memory::lease::Lease;
use serde_json::{json, Value};

use crate::credentials::calendar_listing;
use crate::fixtures::{remove_scratch, scratch};
use crate::support::fake_gcs::FakeGcs;
use crate::support::fake_google::{FakeGoogle, McpRoute};
use crate::support::fake_http::FakeHttp;
use crate::support::windows::published_manifests;

const PRIMARY: &str = "primary";
const TEAM: &str = "team@example.org";

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The event `id`, which starts at `start`, lasts an hour and was last updated when it starts.
fn event(id: &str, start: DateTime<Utc>) -> Value {
    json!({
        "id": id,
        "summary": format!("Meeting {id}"),
        "updated": rfc3339(start),
        "start": {"dateTime": rfc3339(start)},
        "end": {"dateTime": rfc3339(start + Duration::hours(1))}
    })
}

/// The times a test runs at: four window ends ten minutes apart, the last ten minutes ago, and
/// the rewind's `from`, three days before the first: earlier than the day before its backfill's
/// start, where the first fetch's listing begins.
struct Times {
    ends: [DateTime<Utc>; 4],
    from: DateTime<Utc>,
}

fn times() -> Times {
    let now = Utc::now().trunc_subsecs(0);
    let ends = [40, 30, 20, 10].map(|minutes| now - Duration::minutes(minutes));
    Times {
        from: ends[0] - Duration::hours(72),
        ends,
    }
}

/// When a listing's arguments start, read in UTC as the source writes them.
fn listed_from(arguments: &Value) -> Option<DateTime<Utc>> {
    let start = arguments.get("startTime")?.as_str()?;
    NaiveDateTime::parse_from_str(start, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|start| start.and_utc())
}

/// The listing of `calendar` that answers `events` to each call whose arguments `reaches` takes
/// too.
fn listing(
    calendar: &'static str,
    events: &Value,
    reaches: impl Fn(&Value) -> bool + Send + Sync + 'static,
) -> McpRoute {
    calendar_listing(events).when(move |arguments| {
        arguments.get("calendarId") == Some(&json!(calendar)) && reaches(arguments)
    })
}

/// The fake Google's Calendar MCP server for two calendars. Each listing names each calendar's
/// recent event; a listing of `primary` that starts at or before its old event, dated after
/// `from` and earlier than any fetch's listing reaches without a rewind, names that one too.
fn calendar_api(times: &Times) -> Result<FakeGoogle> {
    let recent = event("EVENT-RECENT", times.ends[0] - Duration::hours(2));
    let old_start = times.from + Duration::hours(1);
    let old = event("EVENT-OLD", old_start);
    let team = event("EVENT-TEAM", times.ends[0] - Duration::hours(3));
    FakeGoogle::start_mcp(vec![
        // Only a rewound listing reaches back to the old event; only `primary` is rewound here.
        listing(PRIMARY, &json!([old, recent.clone()]), move |arguments| {
            listed_from(arguments).is_some_and(|start| start <= old_start)
        }),
        listing(PRIMARY, &json!([recent]), |_| true),
        listing(TEAM, &json!([team]), |_| true),
    ])
}

/// A tree with one Calendar source reading both calendars, followed by `rest`.
fn tree_with(root: &Path, rest: &str) -> Result<PathBuf> {
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"{PRIMARY}\", \"{TEAM}\"]\n{rest}"
        ),
    )?;
    Ok(tree)
}

/// An `[[ingest.rewind]]` entry for `primary`.
fn entry(from: DateTime<Utc>, at: DateTime<Utc>) -> String {
    format!(
        "\n[[ingest.rewind]]\nsource = \"calendar\"\nstream = \"{PRIMARY}\"\nfrom = \"{}\"\nat = \"{}\"\n",
        rfc3339(from),
        rfc3339(at)
    )
}

/// `ctx fetch` of the window that ends at `end`, against `api`.
fn fetch(root: &Path, tree: &Path, api: &FakeGoogle, end: DateTime<Utc>) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .arg("--memory")
        .arg(tree)
        .args(["fetch", "--window-end", &rfc3339(end)])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("CTX_GOOGLE_API_BASE", api.base())
        .env("CTX_CREDENTIAL_GOOGLE", "ya29.rewind-test")
        .env_remove("CTX_SERVER");
    // This test holds no lock on the environment, which another test may set an exclusion
    // variable in while this one runs.
    for variable in ctx_memory::source::EXCLUSION_VARIABLES {
        command.env_remove(variable);
    }
    command.output().context("running ctx fetch")
}

/// One calendar's entry in a window's manifest: the cursor the fetch gave it, the one it stored,
/// and how many records the window holds of it.
#[derive(Debug, PartialEq)]
struct Stream {
    used: Option<String>,
    next: Option<String>,
    records: u64,
}

fn stream(manifest: &Value, calendar: &str) -> Result<Stream> {
    let found = manifest
        .pointer("/sources/calendar/streams")
        .and_then(|streams| streams.get(calendar))
        .with_context(|| format!("no stream {calendar} in {manifest}"))?;
    let field = |name: &str| found.get(name).and_then(Value::as_str).map(str::to_owned);
    Ok(Stream {
        used: field("cursor_used"),
        next: field("cursor_next"),
        records: found
            .get("records")
            .and_then(Value::as_u64)
            .with_context(|| format!("no record count for {calendar} in {manifest}"))?,
    })
}

fn manifests(data: &Path) -> Result<Vec<Value>> {
    published_manifests(data)?
        .iter()
        .map(|path| -> Result<Value> { Ok(serde_json::from_slice(&std::fs::read(path)?)?) })
        .collect()
}

/// The fetch's `ctx fetch: rewind:` lines.
fn rewind_lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("ctx fetch: rewind:"))
        .map(str::to_owned)
        .collect()
}

fn assert_ok(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The cursor a rewind from `from` hands `primary`: the bare time, which a calendar lists from.
fn handed(from: DateTime<Utc>) -> String {
    rfc3339(from)
}

/// Asserts that `lines` is one rewind line, of `primary` from `from`.
fn assert_rewound(lines: &[String], from: DateTime<Utc>) -> Result<()> {
    let [line] = lines else {
        bail!("{lines:?} is not one rewind line");
    };
    let start = format!(
        "ctx fetch: rewind: source calendar stream {PRIMARY} reads from {} in place of the cursor window ",
        rfc3339(from)
    );
    assert!(line.starts_with(&start), "{line}");
    Ok(())
}

/// The first fetch stores each calendar's recent event. The second, at the entry's `at`, lists
/// `primary` from `from`, stores the old event and not the recent one again. The third reads on
/// from the cursor the second stored. Control: `team`, which no entry names, reads on from its
/// own cursor in every fetch.
#[test]
fn a_rewind_reads_its_calendar_from_its_time_once() -> Result<()> {
    let times = times();
    let api = calendar_api(&times)?;
    let root = scratch("rewind-calendar-once")?;
    let tree = tree_with(&root, "")?;
    let first = fetch(&root, &tree, &api, times.ends[0])?;
    tree_with(&root, &entry(times.from, times.ends[1]))?;
    let second = fetch(&root, &tree, &api, times.ends[1])?;
    let third = fetch(&root, &tree, &api, times.ends[2])?;
    let windows = manifests(&root.join("data"));
    remove_scratch(&root)?;

    for output in [&first, &second, &third] {
        assert_ok(output);
    }
    let windows = windows?;
    let [w1, w2, w3] = windows.as_slice() else {
        bail!("{} windows were published, not three", windows.len());
    };
    let (primary1, team1) = (stream(w1, PRIMARY)?, stream(w1, TEAM)?);
    assert_eq!((primary1.used.as_deref(), primary1.records), (None, 1));
    assert_eq!((team1.used.as_deref(), team1.records), (None, 1));

    let (primary2, team2) = (stream(w2, PRIMARY)?, stream(w2, TEAM)?);
    assert_eq!(primary2.used, Some(handed(times.from)));
    assert_eq!(
        primary2.records, 1,
        "the old event was not stored, or the recent one twice"
    );
    assert_eq!(team2.used, team1.next, "team was moved by primary's entry");
    assert_eq!(team2.records, 0);
    assert_rewound(&rewind_lines(&second), times.from)?;

    let primary3 = stream(w3, PRIMARY)?;
    assert_eq!(
        primary3.used, primary2.next,
        "the spent entry rewound primary again"
    );
    assert_eq!(primary3.records, 0);
    assert_eq!(rewind_lines(&first), Vec::<String>::new());
    assert_eq!(rewind_lines(&third), Vec::<String>::new());
    Ok(())
}

/// What happens to `primary`'s rewind over four fetches, with `between` run on the tree's root
/// after the second fetch, the one that applies it.
struct Run {
    outputs: [Output; 4],
    primary: [Stream; 4],
    record: Value,
}

fn run(label: &str, at_offset: Duration, between: impl Fn(&Path) -> Result<()>) -> Result<Run> {
    let times = times();
    let api = calendar_api(&times)?;
    let root = scratch(label)?;
    let tree = tree_with(&root, "")?;
    let data = root.join("data");
    let [first_end, second_end, third_end, fourth_end] = times.ends;

    let first = fetch(&root, &tree, &api, first_end)?;
    tree_with(&root, &entry(times.from, second_end + at_offset))?;
    let before = std::fs::read(data.join("cursors.json"))?;
    let second = fetch(&root, &tree, &api, second_end)?;
    let record = std::fs::read(data.join("rewinds.json"));
    // The cursors as they were before the second fetch, for `between` to put back.
    std::fs::write(root.join("cursors-before.json"), &before)?;
    between(&root)?;
    let third = fetch(&root, &tree, &api, third_end)?;
    let fourth = fetch(&root, &tree, &api, fourth_end)?;
    let windows = manifests(&data);
    remove_scratch(&root)?;

    let outputs = [first, second, third, fourth];
    for output in &outputs {
        assert_ok(output);
    }
    let windows = windows?;
    let [w1, w2, w3, w4] = windows.as_slice() else {
        bail!("{} windows were published, not four", windows.len());
    };
    Ok(Run {
        outputs,
        primary: [
            stream(w1, PRIMARY)?,
            stream(w2, PRIMARY)?,
            stream(w3, PRIMARY)?,
            stream(w4, PRIMARY)?,
        ],
        record: serde_json::from_slice(&record?)?,
    })
}

impl Run {
    /// Asserts that the second fetch applied the rewind, stored the old event, and recorded the
    /// rewind.
    fn assert_applied_by_the_second(&self, from: DateTime<Utc>) -> Result<()> {
        assert_rewound(&rewind_lines(&self.outputs[1]), from)?;
        assert_eq!(self.primary[1].used, Some(handed(from)));
        assert_eq!(self.primary[1].records, 1);
        assert_eq!(
            self.record
                .pointer("/applied/0/stream")
                .and_then(Value::as_str),
            Some(PRIMARY),
            "{}",
            self.record
        );
        Ok(())
    }

    /// Asserts that the third fetch applied the rewind again and stored nothing twice, and the
    /// fourth read on from the cursor the third stored.
    fn assert_applied_again_by_the_third(&self, from: DateTime<Utc>) -> Result<()> {
        assert_rewound(&rewind_lines(&self.outputs[2]), from)?;
        assert_eq!(self.primary[2].used, Some(handed(from)));
        assert_eq!(self.primary[2].records, 0, "an event was stored twice");
        assert_eq!(rewind_lines(&self.outputs[3]), Vec::<String>::new());
        assert_eq!(self.primary[3].used, self.primary[2].next);
        Ok(())
    }
}

/// Control for the two below: with nothing between them, the third fetch reads on from the
/// cursor the second stored.
#[test]
fn a_recorded_rewind_whose_cursor_move_is_stored_applies_once() -> Result<()> {
    let from = times().from;
    let run = run("rewind-calendar-control", Duration::zero(), |_| Ok(()))?;
    run.assert_applied_by_the_second(from)?;
    assert_eq!(rewind_lines(&run.outputs[2]), Vec::<String>::new());
    assert_eq!(run.primary[2].used, run.primary[1].next);
    Ok(())
}

/// A fetch that stops after it wrote the record and before it moved the cursors leaves the
/// record and the cursors as they were before it: the third fetch here finds them so. The
/// rewind did not take, so it applies again, once, and the store keeps nothing twice.
#[test]
fn a_fetch_stopped_between_the_record_and_the_cursor_move_applies_the_rewind_again() -> Result<()> {
    let from = times().from;
    let run = run("rewind-calendar-stopped", Duration::zero(), |root| {
        std::fs::copy(
            root.join("cursors-before.json"),
            root.join("data/cursors.json"),
        )?;
        Ok(())
    })?;
    run.assert_applied_by_the_second(from)?;
    run.assert_applied_again_by_the_third(from)
}

/// A lost record applies the rewind once more: the calendar is read again from `from`, and the
/// store keeps nothing twice.
#[test]
fn a_lost_record_applies_the_rewind_once_more_and_stores_nothing_twice() -> Result<()> {
    let from = times().from;
    let run = run("rewind-calendar-lost", Duration::zero(), |root| {
        std::fs::remove_file(root.join("data/rewinds.json"))?;
        Ok(())
    })?;
    run.assert_applied_by_the_second(from)?;
    run.assert_applied_again_by_the_third(from)
}

/// An entry that reaches the fetch job after its `at`, by which time a fetch moved the
/// calendar's cursor past `at`, still applies, once.
#[test]
fn a_rewind_merged_after_its_at_still_applies_once() -> Result<()> {
    let from = times().from;
    let run = run("rewind-calendar-late", Duration::minutes(-15), |_| Ok(()))?;
    run.assert_applied_by_the_second(from)?;
    assert_eq!(rewind_lines(&run.outputs[2]), Vec::<String>::new());
    assert_eq!(rewind_lines(&run.outputs[3]), Vec::<String>::new());
    Ok(())
}

/// An entry that names a stream its source cannot have stops the fetch as the tree loads,
/// naming the entry, before any source runs: no window is written and no cursor moves.
#[test]
fn a_malformed_rewind_stops_the_fetch_naming_it_and_moves_no_cursor() -> Result<()> {
    let times = times();
    let api = calendar_api(&times)?;
    let root = scratch("rewind-calendar-malformed")?;
    let tree = tree_with(&root, "")?;
    let first = fetch(&root, &tree, &api, times.ends[0])?;
    let before = std::fs::read(root.join("data/cursors.json"));
    tree_with(
        &root,
        &format!(
            "\n[[ingest.rewind]]\nsource = \"calendar\"\nstream = \"team calendar\"\nfrom = \"{}\"\nat = \"{}\"\n",
            rfc3339(times.from),
            rfc3339(times.ends[1])
        ),
    )?;
    let second = fetch(&root, &tree, &api, times.ends[1])?;
    let after = std::fs::read(root.join("data/cursors.json"));
    let windows = published_manifests(&root.join("data"));
    remove_scratch(&root)?;

    assert_ok(&first);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("ingest.rewind entry 1 (source calendar, stream team calendar)"),
        "{stderr}"
    );
    assert_eq!(before?, after?, "the refused fetch moved a cursor");
    assert_eq!(windows?.len(), 1, "the refused fetch wrote a window");
    Ok(())
}

/// A fetch that finds the fetch lease held elsewhere stops before it reads a cursor, so it
/// rewinds nothing and moves nothing. Control: once the lease is free, the same configuration
/// rewinds the calendar.
#[test]
fn no_rewind_applies_without_the_fetch_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let times = times();
    let api = calendar_api(&times)?;
    let root = scratch("rewind-calendar-lease")?;
    let tree = tree_with(&root, "")?;
    let first = fetch(&root, &tree, &api, times.ends[0])?;
    tree_with(&root, &entry(times.from, times.ends[1]))?;

    let metadata = FakeHttp::start()?;
    metadata.json(
        "/computeMetadata/v1/instance/service-accounts/default/token",
        200,
        &json!({ "access_token": "ya29.lease", "expires_in": 3599 }).to_string(),
    )?;
    let storage = Arc::new(FakeGcs::start()?);
    std::env::set_var("GCE_METADATA_HOST", metadata.address().to_string());
    std::env::set_var("CTX_STORAGE_URL", storage.url());
    let leased = || -> Result<Output> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
        command
            .arg("--memory")
            .arg(&tree)
            .args(["fetch", "--window-end", &rfc3339(times.ends[1])])
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env("CTX_GOOGLE_API_BASE", api.base())
            .env("CTX_CREDENTIAL_GOOGLE", "ya29.rewind-test")
            .env("CTX_LEASE_BUCKET", "ctx-leases")
            .env("GCE_METADATA_HOST", metadata.address().to_string())
            .env("CTX_STORAGE_URL", storage.url())
            .env_remove("CTX_SERVER");
        for variable in ctx_memory::source::EXCLUSION_VARIABLES {
            command.env_remove(variable);
        }
        command.output().context("running ctx fetch")
    };
    let holder = Lease::acquire("ctx-leases", "fetch", "fetch@another-machine")?;
    let before = std::fs::read(root.join("data/cursors.json"));
    let refused = leased()?;
    let after = std::fs::read(root.join("data/cursors.json"));
    holder.release()?;
    let freed = leased()?;
    let windows = manifests(&root.join("data"));
    remove_scratch(&root)?;

    assert_ok(&first);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "the fetch ran while another held the lease: {stderr}"
    );
    assert!(stderr.contains("fetch@another-machine"), "{stderr}");
    assert_eq!(rewind_lines(&refused), Vec::<String>::new());
    assert_eq!(before?, after?, "the refused fetch moved a cursor");

    assert_ok(&freed);
    assert_rewound(&rewind_lines(&freed), times.from)?;
    let windows = windows?;
    let [_, second] = windows.as_slice() else {
        bail!("{} windows were published, not two", windows.len());
    };
    assert_eq!(stream(second, PRIMARY)?.used, Some(handed(times.from)));
    Ok(())
}

/// A fetch given a window older than the one that set the calendar's cursor (`ctx fetch
/// --window-end <earlier>`) would read one run from `from` and then have its cursor move
/// refused, so the rest of the gap would never be read. It leaves the rewind waiting, records
/// nothing, and says so; the next fetch whose window is later applies it.
#[test]
fn a_fetch_older_than_the_cursors_window_leaves_the_rewind_for_a_later_one() -> Result<()> {
    let times = times();
    let api = calendar_api(&times)?;
    let root = scratch("rewind-calendar-backdated")?;
    let tree = tree_with(&root, "")?;
    let data = root.join("data");
    let first = fetch(&root, &tree, &api, times.ends[2])?;
    tree_with(
        &root,
        &entry(times.from, times.ends[0] - Duration::minutes(5)),
    )?;
    let older = fetch(&root, &tree, &api, times.ends[0])?;
    let record_after_older = std::fs::read(data.join("rewinds.json")).ok();
    let last = fetch(&root, &tree, &api, times.ends[3])?;
    let windows = manifests(&data);
    remove_scratch(&root)?;

    for output in [&first, &older, &last] {
        assert_ok(output);
    }
    let said = rewind_lines(&older);
    assert!(
        said.iter()
            .any(|line| line.contains("waits: the window that set its cursor")),
        "{said:?}"
    );
    assert!(
        record_after_older.is_none(),
        "the older fetch recorded a rewind it did not apply"
    );
    assert_rewound(&rewind_lines(&last), times.from)?;
    let windows = windows?;
    let newest = windows.last().context("no window")?;
    assert_eq!(stream(newest, PRIMARY)?.used, Some(handed(times.from)));
    Ok(())
}

/// A calendar with no cursor reads from its backfill start, so a `from` later than that start
/// would step over what lies between: the fetch leaves the entry alone, naming that start, and
/// records nothing. Control: a `from` before the backfill start applies, to a calendar that had
/// no cursor.
#[test]
fn a_from_later_than_a_new_calendars_backfill_start_is_not_applied() -> Result<()> {
    let times = times();
    let end = times.ends[0];
    for (label, from, applies) in [
        ("rewind-calendar-new-later", end - Duration::hours(1), false),
        (
            "rewind-calendar-new-earlier",
            end - Duration::hours(25),
            true,
        ),
    ] {
        let api = calendar_api(&times)?;
        let root = scratch(label)?;
        let tree = tree_with(&root, &entry(from, end - Duration::minutes(30)))?;
        let output = fetch(&root, &tree, &api, end)?;
        let record = std::fs::read(root.join("data/rewinds.json")).ok();
        remove_scratch(&root)?;

        assert_ok(&output);
        let lines = rewind_lines(&output);
        if applies {
            assert!(
                lines.iter().any(|line| line.contains("; it had no cursor")),
                "{label}: {lines:?}"
            );
            assert!(
                record.is_some(),
                "{label}: the applied rewind was not recorded"
            );
        } else {
            let expected = format!(
                "is not rewound: from {} is later than where it stands, {} (the start of its backfill, as it has no cursor)",
                rfc3339(from),
                rfc3339(end - Duration::hours(24))
            );
            assert!(
                lines.iter().any(|line| line.contains(&expected)),
                "{label}: {lines:?}"
            );
            assert!(
                record.is_none(),
                "{label}: a rewind left alone was recorded"
            );
        }
    }
    Ok(())
}
