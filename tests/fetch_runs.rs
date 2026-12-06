//! `scripts/fetch-runs`, the driver that reads how long the fetch job's runs took and which of
//! its quarter hours published no window, against a fake `gcloud` that answers from files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

/// What the fake `gcloud` answers.
#[derive(Default)]
struct Answers {
    /// What `gcloud run jobs executions list` lists, for each region.
    listed: Vec<(&'static str, Vec<Value>)>,
    /// The job's system-event audit log entries, each holding an execution as it ended.
    audit: Vec<Value>,
    /// The log entries of the starts that found the lease held.
    lease_held: Vec<Value>,
    /// The log entries of the fetch's timing line.
    timing: Vec<Value>,
}

/// A scratch directory holding the fake `gcloud` and the answers it gives.
struct Fake {
    root: PathBuf,
}

impl Fake {
    /// A fake `gcloud` that answers each command `scripts/fetch-runs` runs from `answers`.
    fn new(label: &str, answers: &Answers) -> Result<Self> {
        let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "ctx-memory-fetch-runs-{label}-test-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
        let fake = Self { root };
        for (region, listed) in &answers.listed {
            fake.answer(
                &format!("executions-{region}.json"),
                &Value::from(listed.clone()),
            )?;
        }
        fake.answer("audit.json", &Value::from(answers.audit.clone()))?;
        fake.answer("lease.json", &Value::from(answers.lease_held.clone()))?;
        fake.answer("timing.json", &Value::from(answers.timing.clone()))?;
        let gcloud = fake.root.join("gcloud");
        fs::write(
            &gcloud,
            r#"#!/bin/sh
set -eu
here=$(dirname "$0")
printf '%s\n' "$*" >>"$here/calls"
case "$1 $2" in
"run jobs")
	region=
	while [ $# -gt 0 ]; do
		if [ "$1" = --region ]; then region=$2; fi
		shift
	done
	cat "$here/executions-$region.json" 2>/dev/null || printf '[]\n'
	;;
"logging read")
	case "$3" in
	*'cloudaudit.googleapis.com%2Fsystem_event'*) cat "$here/audit.json" ;;
	*'lease is held by'*) cat "$here/lease.json" ;;
	*'ctx fetch: timing:'*) cat "$here/timing.json" ;;
	*) printf '[]\n' ;;
	esac
	;;
*) exit 64 ;;
esac
"#,
        )?;
        make_executable(&gcloud)?;
        Ok(fake)
    }

    fn answer(&self, name: &str, value: &Value) -> Result<()> {
        fs::write(self.root.join(name), serde_json::to_vec(value)?)
            .with_context(|| format!("writing {name}"))
    }

    /// Runs `scripts/fetch-runs` with `arguments`, the fake first on `PATH`.
    fn run(&self, regions: &str, arguments: &[&str]) -> Result<Output> {
        let path = format!(
            "{}:{}",
            self.root.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fetch-runs"))
            .args(arguments)
            .env("PATH", path)
            .env("CTX_FETCH_JOB", "ctx-fetch")
            .env("CTX_FETCH_REGIONS", regions)
            .output()
            .context("running scripts/fetch-runs")
    }

    /// Every command line the fake was called with.
    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("making {} executable", path.display()))
}

fn time(text: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(text)?.with_timezone(&Utc))
}

fn stamp(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// One execution as `gcloud run jobs executions list --format=json` lists it: started
/// `delay` seconds after `slot`, and, when it ran `seconds`, succeeded or failed by `succeeded`.
fn execution(name: &str, slot: DateTime<Utc>, delay: i64, run: Option<(i64, bool)>) -> Value {
    let start = slot + Duration::seconds(delay);
    let mut status = serde_json::Map::new();
    status.insert("startTime".to_owned(), json!(stamp(start)));
    if let Some((seconds, succeeded)) = run {
        status.insert(
            "completionTime".to_owned(),
            json!(stamp(start + Duration::seconds(seconds))),
        );
        let count = if succeeded {
            "succeededCount"
        } else {
            "failedCount"
        };
        status.insert(count.to_owned(), json!(1));
    }
    json!({
        "apiVersion": "run.googleapis.com/v1",
        "kind": "Execution",
        "metadata": { "name": name, "creationTimestamp": stamp(slot) },
        "status": status,
    })
}

/// One log entry of execution `name`, written `delay` seconds after `slot`.
fn entry(name: &str, slot: DateTime<Utc>, delay: i64, text: &str) -> Value {
    json!({
        "insertId": format!("{name}-{delay}"),
        "labels": { "run.googleapis.com/execution_name": name },
        "textPayload": text,
        "timestamp": stamp(slot + Duration::seconds(delay)),
    })
}

/// The system-event audit log entry Cloud Run writes when execution `name` ends, which holds
/// the execution as it was then.
fn ended(name: &str, region: &str, execution: &Value) -> Value {
    json!({
        "logName": "projects/example/logs/cloudaudit.googleapis.com%2Fsystem_event",
        "resource": {
            "type": "cloud_run_job",
            "labels": { "job_name": "ctx-fetch", "location": region },
        },
        "labels": { "run.googleapis.com/execution_name": name },
        "protoPayload": {
            "status": { "message": format!("Execution {name} has ended.") },
            "response": execution,
        },
    })
}

/// The quarter hours from `from`, `count` of them.
fn slots(from: &str, count: i64) -> Result<Vec<DateTime<Utc>>> {
    let first = time(from)?;
    Ok((0..count)
        .map(|index| first + Duration::minutes(15 * index))
        .collect())
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn fetch_runs_passes_a_span_of_short_runs_with_every_slot_covered() -> Result<()> {
    let quarters = slots("2026-12-06T00:00:00Z", 8)?;
    let mut listed = Vec::new();
    let mut timing = Vec::new();
    for (index, slot) in quarters.iter().enumerate() {
        let name = format!("ctx-fetch-{index}");
        // Cloud Run starts an execution up to a minute or so after the scheduled time.
        listed.push(execution(&name, *slot, 53, Some((200, true))));
        timing.push(entry(
            &name,
            *slot,
            250,
            "ctx fetch: timing: index 4.0 s, sources 150.5 s, publish 30.0 s, total 190.0 s",
        ));
    }
    let fake = Fake::new(
        "pass",
        &Answers {
            listed: vec![("us-central1", listed)],
            timing,
            ..Answers::default()
        },
    )?;

    let output = fake.run(
        "us-central1",
        &[
            "--since",
            "2026-12-05T23:58:00Z",
            "--until",
            "2026-12-06T02:00:00Z",
        ],
    )?;
    let calls = fake.calls();
    let printed = stdout(&output);

    assert_eq!(
        output.status.code(),
        Some(0),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        printed.contains(
            "published 8, median 200.0 s (3.3 min), slots 8, slots without a published window 0, lease-held starts 0"
        ),
        "{printed}"
    );
    assert!(
        printed.contains("phase medians: index 4.0 s, sources 150.5 s, publish 30.0 s"),
        "{printed}"
    );
    assert!(
        calls.iter().any(|call| call
            == "run jobs executions list --job ctx-fetch --region us-central1 --page-size 20 --format=json"),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.contains("cloudaudit.googleapis.com%2Fsystem_event")),
        "the executions Cloud Run no longer lists were not read: {calls:?}"
    );
    Ok(())
}

/// The 72 hours the throughput audit measured: runs of 12.9 minutes, and starts that found the
/// lease held by the run before. Each of those starts left its quarter hour with no window.
/// Cloud Run no longer lists the executions of the region the job ran in first, so only the
/// audit log holds them; it holds the other region's too, which are listed as well.
#[test]
fn fetch_runs_fails_the_span_the_audit_measured() -> Result<()> {
    let quarters = slots("2026-12-05T18:00:00Z", 12)?;
    let mut central = Vec::new();
    let mut audit = Vec::new();
    let mut lease_held = Vec::new();
    for (index, slot) in quarters.iter().enumerate() {
        let name = format!("ctx-fetch-{index}");
        let run = if index % 2 == 0 {
            execution(&name, *slot, 41, Some((774, true)))
        } else {
            lease_held.push(entry(
                &name,
                *slot,
                60,
                "Error: the fetch lease is held by fetch@ctx-fetch-0 (renewed 12 seconds ago)",
            ));
            execution(&name, *slot, 41, Some((30, false)))
        };
        let region = if index < 6 { "us-west1" } else { "us-central1" };
        audit.push(ended(&name, region, &run));
        if region == "us-central1" {
            central.push(run);
        }
    }
    let fake = Fake::new(
        "audit",
        &Answers {
            listed: vec![("us-west1", Vec::new()), ("us-central1", central)],
            audit,
            lease_held,
            ..Answers::default()
        },
    )?;

    let output = fake.run(
        "us-west1,us-central1",
        &[
            "--since",
            "2026-12-05T18:00:00Z",
            "--until",
            "2026-12-05T21:00:00Z",
        ],
    )?;
    let tolerant = fake.run(
        "us-west1,us-central1",
        &[
            "--since",
            "2026-12-05T18:00:00Z",
            "--until",
            "2026-12-05T21:00:00Z",
            "--max-median-seconds",
            "900",
        ],
    )?;
    let printed = stdout(&output);

    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains(
            "published 6, median 774.0 s (12.9 min), slots 12, slots without a published window 6, lease-held starts 6"
        ),
        "{printed}"
    );
    assert!(
        !printed.contains("phase medians"),
        "a span with no timing line names phase medians: {printed}"
    );
    assert_eq!(
        tolerant.status.code(),
        Some(1),
        "uncovered slots pass once the median does: {}",
        stdout(&tolerant)
    );
    Ok(())
}

#[test]
fn fetch_runs_says_unknown_when_nothing_is_listed() -> Result<()> {
    let fake = Fake::new(
        "unknown",
        &Answers {
            listed: vec![("us-central1", Vec::new())],
            ..Answers::default()
        },
    )?;

    let output = fake.run(
        "us-central1",
        &[
            "--since",
            "2026-12-05T18:00:00Z",
            "--until",
            "2026-12-05T21:00:00Z",
        ],
    )?;
    let printed = stdout(&output);

    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.starts_with("UNKNOWN: no execution listed for ctx-fetch in us-central1"),
        "{printed}"
    );
    Ok(())
}

#[test]
fn fetch_runs_refuses_a_call_without_its_job_regions_or_span() -> Result<()> {
    let fake = Fake::new("usage", &Answers::default())?;

    let no_regions = fake.run("", &["--hours", "72"])?;
    let half_span = fake.run("us-central1", &["--since", "2026-12-05T18:00:00Z"])?;
    let both = fake.run(
        "us-central1",
        &[
            "--hours",
            "3",
            "--since",
            "2026-12-05T18:00:00Z",
            "--until",
            "2026-12-05T21:00:00Z",
        ],
    )?;
    let calls = fake.calls();

    assert_eq!(
        [
            no_regions.status.code(),
            half_span.status.code(),
            both.status.code()
        ],
        [Some(2), Some(2), Some(2)]
    );
    assert_eq!(
        calls,
        Vec::<String>::new(),
        "a usage error still called gcloud"
    );
    Ok(())
}
