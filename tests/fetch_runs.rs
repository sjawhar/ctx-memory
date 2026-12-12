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
    source: Vec<Value>,
    index: Vec<Value>,
    publish: Vec<Value>,
    rate_limit: Vec<Value>,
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
        fake.answer("source.json", &Value::from(answers.source.clone()))?;
        fake.answer("index.json", &Value::from(answers.index.clone()))?;
        fake.answer("publish.json", &Value::from(answers.publish.clone()))?;
        fake.answer("rate_limit.json", &Value::from(answers.rate_limit.clone()))?;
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
	*'cloudaudit.googleapis.com%2Fsystem_event'*) kind=audit ;;
	*'lease is held by'*) kind=lease ;;
	*'ctx fetch: timing:'*) kind=timing ;;
	*'ctx fetch: source '*) kind=source ;;
	*'ctx fetch: index timing:'*) kind=index ;;
	*'ctx fetch: publish timing:'*) kind=publish ;;
	*'github: GitHub limited the request rate'*) kind=rate_limit ;;
	*) exit 65 ;;
	esac
	if [ -f "$here/$kind.filter" ]; then
		expected=$(cat "$here/$kind.filter")
		if [ "$3" != "$expected" ]; then
			printf 'unexpected %s filter: %s\nexpected: %s\n' "$kind" "$3" "$expected" >&2
			exit 65
		fi
	fi
	cat "$here/$kind.json"
	;;
*) exit 64 ;;
esac
"#,
        )?;
        make_executable(&gcloud)?;
        fake.set_now("2026-12-06T12:00:00Z")?;
        Ok(fake)
    }

    /// Makes `date -u +%s`, the script's reading of the clock, answer `now`.
    fn set_now(&self, now: &str) -> Result<()> {
        let date = self.root.join("date");
        fs::write(
            &date,
            format!(
                "#!/bin/sh\nif [ \"$*\" = '-u +%s' ]; then printf '%s\\n' '{}'; else exec /usr/bin/date \"$@\"; fi\n",
                time(now)?.timestamp()
            ),
        )?;
        make_executable(&date)
    }

    fn set_jq(&self, executable: &Path) -> Result<()> {
        let jq = self.root.join("jq");
        std::os::unix::fs::symlink(executable, &jq)?;
        Ok(())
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
            "--from",
            "2026-12-05T23:58:00Z",
            "--to",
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
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
            "2026-12-05T21:00:00Z",
        ],
    )?;
    let tolerant = fake.run(
        "us-west1,us-central1",
        &[
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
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
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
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

    let no_regions = fake.run("", &["--hours", "72", "--to", "2026-12-05T21:00:00Z"])?;
    let half_span = fake.run("us-central1", &["--from", "2026-12-05T18:00:00Z"])?;
    let both = fake.run(
        "us-central1",
        &[
            "--hours",
            "3",
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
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

#[test]
fn fetch_runs_counts_a_failed_execution_that_published_its_window() -> Result<()> {
    let slot = time("2026-12-05T18:00:00Z")?;
    let fake = Fake::new(
        "published-with-source-error",
        &Answers {
            listed: vec![(
                "us-central1",
                vec![execution("ctx-fetch-error", slot, 5, Some((120, false)))],
            )],
            timing: vec![entry(
                "ctx-fetch-error",
                slot,
                124,
                "ctx fetch: timing: index 2.0 s, sources 100.0 s, publish 5.0 s, total 107.0 s",
            )],
            ..Answers::default()
        },
    )?;
    let output = fake.run(
        "us-central1",
        &[
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
            "2026-12-05T18:15:00Z",
        ],
    )?;
    let printed = stdout(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(
        printed.contains("scheduled starts 1, executions 1, succeeded 0, published 1"),
        "{printed}"
    );
    assert!(printed.contains("median 120.0 s"), "{printed}");
    assert!(
        printed.contains("slots without a published window 0"),
        "{printed}"
    );
    assert!(
        printed.contains("phase medians: index 2.0 s, sources 100.0 s, publish 5.0 s"),
        "{printed}"
    );
    Ok(())
}

#[test]
fn fetch_runs_rejects_each_lease_held_execution_even_in_a_covered_slot() -> Result<()> {
    let slot = time("2026-12-05T18:00:00Z")?;
    let fake = Fake::new(
        "covered-lease-skip",
        &Answers {
            listed: vec![(
                "us-central1",
                vec![
                    execution("ctx-fetch-ok", slot, 5, Some((120, true))),
                    execution("ctx-fetch-skipped", slot, 45, Some((1, false))),
                ],
            )],
            lease_held: vec![entry(
                "ctx-fetch-skipped",
                slot,
                46,
                "Error: the fetch lease is held by fetch@ctx-fetch-ok",
            )],
            ..Answers::default()
        },
    )?;
    let output = fake.run(
        "us-central1",
        &[
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
            "2026-12-05T18:15:00Z",
        ],
    )?;
    let printed = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains("scheduled starts 1, executions 2, succeeded 1, published 1"),
        "{printed}"
    );
    assert!(
        printed.contains("slots without a published window 0"),
        "{printed}"
    );
    assert!(printed.contains("lease-held starts 1"), "{printed}");
    assert!(
        printed.contains("lease-held executions: ctx-fetch-skipped"),
        "{printed}"
    );
    Ok(())
}

fn measured_durations_with_jq(
    label: &str,
    durations: &[i64],
    maximum: Option<&str>,
    jq: Option<&Path>,
) -> Result<Output> {
    let slot = time("2026-12-05T18:00:00Z")?;
    let listed = durations
        .iter()
        .enumerate()
        .map(|(index, seconds)| {
            execution(
                &format!("ctx-fetch-{index}"),
                slot + Duration::minutes(15 * i64::try_from(index).unwrap_or_default()),
                5,
                Some((*seconds, true)),
            )
        })
        .collect();
    let fake = Fake::new(
        label,
        &Answers {
            listed: vec![("us-central1", listed)],
            ..Answers::default()
        },
    )?;
    if let Some(jq) = jq {
        fake.set_jq(jq)?;
    }
    let to = (slot + Duration::minutes(15 * i64::try_from(durations.len())?)).to_rfc3339();
    let mut arguments = vec!["--from", "2026-12-05T18:00:00Z", "--to", &to];
    if let Some(maximum) = maximum {
        arguments.extend(["--max-median-seconds", maximum]);
    }
    fake.run("us-central1", &arguments)
}

fn measured_durations(label: &str, durations: &[i64], maximum: Option<&str>) -> Result<Output> {
    measured_durations_with_jq(label, durations, maximum, None)
}

#[test]
fn fetch_runs_rejects_a_fully_covered_span_on_its_median_alone() -> Result<()> {
    let output = measured_durations("slow-covered", &[774, 774, 774, 774], None)?;
    let tolerant = measured_durations("slow-tolerated", &[774, 774, 774, 774], Some("900"))?;
    let printed = stdout(&output);
    assert!(
        printed.contains("slots without a published window 0"),
        "{printed}"
    );
    assert!(printed.contains("lease-held starts 0"), "{printed}");
    assert!(printed.contains("median 774.0 s"), "{printed}");
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert_eq!(tolerant.status.code(), Some(0), "{}", stdout(&tolerant));
    Ok(())
}

#[test]
fn fetch_runs_uses_odd_and_even_medians_and_includes_the_300_second_boundary() -> Result<()> {
    for (label, durations, median, code) in [
        ("odd", &[1000, 10, 100][..], "100.0", 0),
        ("even", &[1000, 100, 300, 200][..], "250.0", 0),
        ("boundary", &[301, 299][..], "300.0", 0),
        ("over-boundary", &[301, 300][..], "300.5", 1),
    ] {
        let output = measured_durations(label, durations, None)?;
        let printed = stdout(&output);
        assert_eq!(output.status.code(), Some(code), "{label}: {printed}");
        assert!(
            printed.contains(&format!("median {median} s")),
            "{label}: {printed}"
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires a jaq 3.1.1 binary"]
fn fetch_runs_reports_the_same_lines_under_jaq() -> Result<()> {
    let jaq = std::env::var_os("CTX_TEST_JAQ").context("set CTX_TEST_JAQ to a jaq 3.1.1 binary")?;
    let jq = Command::new("sh")
        .args(["-c", "command -v jq"])
        .output()
        .context("finding jq")?;
    anyhow::ensure!(jq.status.success(), "jq is not on PATH");
    let jq = String::from_utf8(jq.stdout)?.trim().to_owned();
    for (label, durations) in [
        ("odd", &[1000, 10, 100][..]),
        ("even", &[1000, 100, 300, 200][..]),
        ("boundary", &[301, 299][..]),
    ] {
        let jq = measured_durations_with_jq(label, durations, None, Some(Path::new(&jq)))?;
        let jaq = measured_durations_with_jq(label, durations, None, Some(Path::new(&jaq)))?;
        assert_eq!(
            jaq.status.code(),
            jq.status.code(),
            "{label}: {}{}",
            stdout(&jaq),
            String::from_utf8_lossy(&jaq.stderr)
        );
        assert_eq!(stdout(&jaq), stdout(&jq), "{label}");
    }
    let slot = time("2026-12-05T18:00:00Z")?;
    let fake = Fake::new("jaq-diagnostics", &Answers {
        listed: vec![("us-central1", vec![execution("one", slot, 5, Some((120, true)))])],
        source: vec![entry("one", slot, 10, "ctx fetch: source slack: 40.0 s")],
        index: vec![entry("one", slot, 10, "ctx fetch: index timing: copy 1.0 s, catch-up 2.0 s")],
        publish: vec![entry("one", slot, 10, "ctx fetch: publish timing: window 1.0 s, previous 2.0 s, delta 3.0 s, complete 4.0 s, index 5.0 s, cursors 6.0 s, keep 7.0 s")],
        rate_limit: vec![entry("one", slot, 10, "github: GitHub limited the request rate (429, retry-after 60 s); the source waits until 18:01:00Z and sends the request once more")],
        ..Answers::default()
    })?;
    let args = [
        "--from",
        "2026-12-05T18:00:00Z",
        "--to",
        "2026-12-05T18:15:00Z",
    ];
    fake.set_jq(Path::new(&jq))?;
    let jq = fake.run("us-central1", &args)?;
    fs::remove_file(fake.root.join("jq"))?;
    fake.set_jq(Path::new(&jaq))?;
    let jaq = fake.run("us-central1", &args)?;
    assert_eq!(
        jaq.status.code(),
        jq.status.code(),
        "{}",
        String::from_utf8_lossy(&jaq.stderr)
    );
    assert_eq!(
        stdout(&jaq),
        stdout(&jq),
        "{}",
        String::from_utf8_lossy(&jaq.stderr)
    );
    assert!(stdout(&jaq).contains("source medians: slack 40.0 s"));
    assert!(stdout(&jaq).contains("github rate-limit pauses 1"));
    Ok(())
}

#[test]
fn fetch_runs_names_each_sources_median() -> Result<()> {
    let slot = time("2026-12-05T18:00:00Z")?;
    let fake = Fake::new(
        "source-medians",
        &Answers {
            listed: vec![(
                "us-central1",
                vec![
                    execution("first", slot, 5, Some((120, true))),
                    execution("second", slot + Duration::minutes(15), 5, Some((120, true))),
                    execution("failed", slot, 5, Some((120, false))),
                ],
            )],
            source: vec![
                entry("first", slot, 10, "ctx fetch: source slack: 40.0 s"),
                entry("second", slot, 10, "ctx fetch: source slack: 50.0 s"),
                entry("first", slot, 10, "ctx fetch: source github: 20.0 s"),
                entry("second", slot, 10, "ctx fetch: source github: 40.0 s"),
                entry(
                    "first",
                    slot,
                    10,
                    "ctx fetch: source slack: calls history 1, 429s 0",
                ),
                entry("failed", slot, 10, "ctx fetch: source slack: 900.0 s"),
            ],
            ..Answers::default()
        },
    )?;
    let output = fake.run(
        "us-central1",
        &[
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
            "2026-12-05T18:30:00Z",
        ],
    )?;
    let printed = stdout(&output);
    assert!(
        printed.contains("source medians: slack 45.0 s, github 30.0 s"),
        "{printed}"
    );
    Ok(())
}

#[test]
fn fetch_runs_names_the_parts_of_index_and_publish() -> Result<()> {
    let slot = time("2026-12-05T18:00:00Z")?;
    let fake = Fake::new("part-medians", &Answers {
        listed: vec![("us-central1", vec![
            execution("first", slot, 5, Some((120, true))),
            execution("second", slot + Duration::minutes(15), 5, Some((120, true))),
        ])],
        index: vec![
            entry("first", slot, 10, "ctx fetch: index timing: copy 1.0 s, catch-up 1.0 s"),
            entry("second", slot, 10, "ctx fetch: index timing: copy 2.0 s, catch-up 3.0 s"),
        ],
        publish: vec![
            entry("first", slot, 10, "ctx fetch: publish timing: window 1.0 s, previous 2.0 s, delta 3.0 s, complete 4.0 s, index 5.0 s, cursors 6.0 s, keep 7.0 s"),
            entry("second", slot, 10, "ctx fetch: publish timing: window 3.0 s, previous 4.0 s, delta 5.0 s, complete 6.0 s, index 7.0 s, cursors 8.0 s, keep 9.0 s"),
        ],
        ..Answers::default()
    })?;
    let output = fake.run(
        "us-central1",
        &[
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
            "2026-12-05T18:30:00Z",
        ],
    )?;
    let printed = stdout(&output);
    assert!(
        printed.contains("index medians: copy 1.5 s, catch-up 2.0 s"),
        "{printed}"
    );
    assert!(printed.contains("publish medians: window 2.0 s, previous 3.0 s, delta 4.0 s, complete 5.0 s, index 6.0 s, cursors 7.0 s, keep 8.0 s"), "{printed}");
    Ok(())
}

#[test]
fn fetch_runs_counts_github_rate_limit_pauses() -> Result<()> {
    let slot = time("2026-12-05T18:00:00Z")?;
    for count in [0, 1] {
        let fake = Fake::new("rate-limit", &Answers {
            listed: vec![("us-central1", vec![execution("first", slot, 5, Some((120, true)))])],
            rate_limit: (0..count).map(|_| entry("first", slot, 10, "github: GitHub limited the request rate (429, retry-after 60 s); the source waits until 18:01:00Z and sends the request once more")).chain([
                entry("first", slot, 11, "github: GitHub limited the request rate without a retry (403, retry-after 3 s); the run has no budget to retry"),
                entry("first", slot, 12, "github: GitHub limited the request rate again (429, retry-after 60 s); the run sends no more GitHub requests, and each stream it did not finish holds its cursor"),
            ]).collect(),
            ..Answers::default()
        })?;
        let output = fake.run(
            "us-central1",
            &[
                "--from",
                "2026-12-05T18:00:00Z",
                "--to",
                "2026-12-05T18:15:00Z",
            ],
        )?;
        let printed = stdout(&output);
        assert!(
            printed.contains(&format!("github rate-limit pauses {count}")),
            "{printed}"
        );
    }
    Ok(())
}

#[test]
fn fetch_runs_measures_fixed_bounds_and_hours_ending_at_the_given_to() -> Result<()> {
    let slot = time("2026-12-05T18:00:00Z")?;
    let fake = Fake::new(
        "fixed-span",
        &Answers {
            listed: vec![(
                "us-central1",
                (0..4)
                    .map(|index| {
                        execution(
                            &format!("ctx-fetch-{index}"),
                            slot + Duration::minutes(15 * index),
                            5,
                            Some((120, true)),
                        )
                    })
                    .collect(),
            )],
            ..Answers::default()
        },
    )?;
    for arguments in [
        vec![
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
            "2026-12-05T19:00:00Z",
        ],
        vec!["--hours", "1", "--to", "2026-12-05T19:00:00Z"],
    ] {
        let output = fake.run("us-central1", &arguments)?;
        let printed = stdout(&output);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            printed.contains("span 2026-12-05T18:00:00Z to 2026-12-05T19:00:00Z"),
            "{printed}"
        );
    }
    Ok(())
}

/// A span whose end is less than 15 minutes ago is UNKNOWN, with the time it can be read, and
/// neither bound moves. With no `--to` there is no fixed span to read: a usage error, and
/// gcloud is never called.
#[test]
fn fetch_runs_leaves_a_recent_span_unknown_without_shifting_it() -> Result<()> {
    let fake = Fake::new("not-ready", &Answers::default())?;
    for arguments in [
        vec![
            "--from",
            "2026-12-03T11:46:00Z",
            "--to",
            "2026-12-06T11:46:00Z",
        ],
        vec!["--hours", "72", "--to", "2026-12-06T11:46:00Z"],
    ] {
        let output = fake.run("us-central1", &arguments)?;
        let printed = stdout(&output);
        assert_eq!(output.status.code(), Some(1), "{printed}");
        assert!(printed.starts_with("UNKNOWN:"), "{printed}");
        assert!(printed.contains("2026-12-06T12:01:00Z"), "{printed}");
    }
    for arguments in [vec!["--hours", "72"], Vec::new()] {
        let output = fake.run("us-central1", &arguments)?;
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}: {said}");
        assert!(said.contains("--to names the span's end"), "{said}");
    }
    assert!(fake.calls().is_empty(), "an unreadable span called gcloud");
    Ok(())
}

/// A run that started in the span and had not ended when the span was read leaves the span
/// UNKNOWN rather than counting its slot as one that published nothing: read again once the
/// run has ended and published, the same span passes.
#[test]
fn fetch_runs_leaves_a_span_unknown_while_a_run_in_it_has_not_ended() -> Result<()> {
    let quarters = slots("2026-12-06T10:00:00Z", 5)?;
    // Every run takes two minutes but the last, which runs 17 minutes: still running at 11:16,
    // when a span that ends at 11:01 can first be read.
    let listed = |last: Option<(i64, bool)>| -> Vec<Value> {
        quarters
            .iter()
            .enumerate()
            .map(|(index, slot)| {
                let run = if index + 1 == quarters.len() {
                    last
                } else {
                    Some((120, true))
                };
                execution(&format!("ctx-fetch-{index}"), *slot, 5, run)
            })
            .collect()
    };
    let span = [
        "--from",
        "2026-12-06T10:00:00Z",
        "--to",
        "2026-12-06T11:01:00Z",
    ];
    let running = Fake::new(
        "running",
        &Answers {
            listed: vec![("us-central1", listed(None))],
            ..Answers::default()
        },
    )?;
    running.set_now("2026-12-06T11:16:00Z")?;
    let ended = Fake::new(
        "ended",
        &Answers {
            listed: vec![("us-central1", listed(Some((1020, true))))],
            ..Answers::default()
        },
    )?;
    ended.set_now("2026-12-06T12:30:00Z")?;

    let while_running = running.run("us-central1", &span)?;
    let once_ended = ended.run("us-central1", &span)?;
    let printed = stdout(&while_running);

    assert_eq!(while_running.status.code(), Some(1), "{printed}");
    assert!(
        printed.starts_with(
            "UNKNOWN: ctx-fetch-4 started in the span and had not ended when read; read the span again once they end"
        ),
        "{printed}"
    );
    assert!(!printed.contains("without a published window"), "{printed}");
    let printed = stdout(&once_ended);
    assert_eq!(
        once_ended.status.code(),
        Some(0),
        "{printed}{}",
        String::from_utf8_lossy(&once_ended.stderr)
    );
    assert!(
        printed.contains(
            "published 5, median 120.0 s (2.0 min), slots 5, slots without a published window 0"
        ),
        "{printed}"
    );
    Ok(())
}

#[test]
fn fetch_runs_accepts_a_span_exactly_fifteen_minutes_old() -> Result<()> {
    let slot = time("2026-12-06T11:30:00Z")?;
    let fake = Fake::new(
        "ready-boundary",
        &Answers {
            listed: vec![(
                "us-central1",
                vec![execution("ctx-fetch-boundary", slot, 5, Some((120, true)))],
            )],
            ..Answers::default()
        },
    )?;
    let output = fake.run(
        "us-central1",
        &[
            "--from",
            "2026-12-06T11:30:00Z",
            "--to",
            "2026-12-06T11:45:00Z",
        ],
    )?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    Ok(())
}

#[test]
fn fetch_runs_scopes_each_log_filter_to_its_job_regions_and_time_bounds() -> Result<()> {
    let quarters = slots("2026-12-06T00:00:00Z", 8)?;
    let fake = Fake::new(
        "filters",
        &Answers {
            listed: vec![(
                "us-central1",
                quarters
                    .iter()
                    .enumerate()
                    .map(|(index, slot)| {
                        execution(&format!("ctx-fetch-{index}"), *slot, 5, Some((120, true)))
                    })
                    .collect(),
            )],
            ..Answers::default()
        },
    )?;
    let job = "resource.type=\"cloud_run_job\" AND resource.labels.job_name=\"ctx-fetch\" AND resource.labels.location=(\"us-west1\" OR \"us-central1\")";
    for (kind, condition, end) in [
        (
            "audit",
            "logName:\"cloudaudit.googleapis.com%2Fsystem_event\"",
            "2026-12-06T03:00:00Z",
        ),
        (
            "lease",
            "textPayload:\"lease is held by\"",
            "2026-12-06T02:00:00Z",
        ),
        (
            "timing",
            "textPayload:\"ctx fetch: timing:\"",
            "2026-12-06T03:00:00Z",
        ),
        (
            "source",
            "textPayload:\"ctx fetch: source \"",
            "2026-12-06T03:00:00Z",
        ),
        (
            "index",
            "textPayload:\"ctx fetch: index timing:\"",
            "2026-12-06T03:00:00Z",
        ),
        (
            "publish",
            "textPayload:\"ctx fetch: publish timing:\"",
            "2026-12-06T03:00:00Z",
        ),
        (
            "rate_limit",
            "textPayload:\"github: GitHub limited the request rate\"",
            "2026-12-06T03:00:00Z",
        ),
    ] {
        fs::write(fake.root.join(format!("{kind}.filter")),
            format!("{job} AND {condition} AND timestamp>=\"2026-12-06T00:00:00Z\" AND timestamp<\"{end}\""))?;
    }
    let output = fake.run(
        "us-west1,us-central1",
        &[
            "--from",
            "2026-12-05T23:58:00Z",
            "--to",
            "2026-12-06T01:59:00Z",
        ],
    )?;
    let printed = stdout(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|call| call.starts_with("logging read "))
            .count(),
        7
    );
    assert!(
        printed.contains("span 2026-12-05T23:58:00Z to 2026-12-06T01:59:00Z"),
        "{printed}"
    );
    Ok(())
}

#[test]
fn fetch_runs_refuses_non_utc_bounds_and_leading_zero_hours() -> Result<()> {
    let fake = Fake::new("utc-usage", &Answers::default())?;
    for arguments in [
        vec!["--hours", "08", "--to", "2026-12-05T19:00:00Z"],
        vec![
            "--from",
            "2026-12-05T18:00:00",
            "--to",
            "2026-12-05T19:00:00Z",
        ],
        vec![
            "--from",
            "2026-12-05T18:00:00Z",
            "--to",
            "2026-12-05T19:00:00+01:00",
        ],
    ] {
        let output = fake.run("us-central1", &arguments)?;
        assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    }
    assert_eq!(fake.calls(), Vec::<String>::new());
    Ok(())
}
