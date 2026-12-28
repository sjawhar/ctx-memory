//! A secondary limit pauses once and a second one holds the remaining streams.
use super::no_loss::{run_configured, scenario, Observed};
use super::stand::{Arrival, Throttle};
use anyhow::{Context as _, Result};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

const ENDS: [&str; 2] = ["2026-10-27T00:00:00Z", "2026-10-27T00:15:00Z"];
fn run(throttles: Vec<Throttle>, count: usize) -> Result<(Observed, Vec<Vec<Arrival>>)> {
    let mut stand = scenario();
    stand.throttle = throttles;
    let (observed, _, _, requests) = run_configured(
        stand,
        ENDS.get(..count).context("bad run count")?,
        "",
        &[],
        false,
    )?;
    Ok((observed, requests))
}
fn limited(ordinal: usize, remaining: u32, retry_after: Option<u64>) -> Throttle {
    Throttle {
        ordinal,
        status: 403,
        retry_after,
        remaining,
    }
}
fn golden() -> Result<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/github/golden/no_loss.json");
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}
fn record_set(windows: &[super::no_loss::WindowSeen]) -> Result<BTreeSet<String>> {
    windows
        .iter()
        .flat_map(|window| &window.records)
        .map(|record| serde_json::to_string(record).map_err(Into::into))
        .collect()
}
/// How many rate-limit waits the runs announced. The source announces each one on standard
/// error before it sleeps it, so a run that announced none waited for no rate limit, however
/// long the run took; the source's unit tests record the waits themselves.
fn announced_waits(observed: &Observed) -> usize {
    observed
        .stderr
        .iter()
        .flat_map(|s| s.lines())
        .filter(|line| line.contains("the source waits until"))
        .count()
}
#[test]
fn a_secondary_limit_pauses_the_reads_and_retries_once() -> Result<()> {
    let (_, control) = run(vec![], 1)?;
    let control = control.first().context("missing control run")?;
    let twentieth = control
        .get(19)
        .context("control has fewer than 20 requests")?;
    let next = control.get(20).context("control has no next request")?;
    let gap = next.at.duration_since(twentieth.answered);
    assert!(
        gap < Duration::from_secs(2),
        "the control run waited {gap:?} with nothing refused"
    );
    let (observed, requests) = run(vec![limited(20, 4000, Some(3))], 1)?;
    let requests = requests.first().context("missing run")?;
    let refusal = requests.get(19).context("missing refusal")?;
    let retry = requests.get(20).context("missing retry")?;
    assert_eq!(refusal.status, 403);
    assert_eq!(retry.target, refusal.target);
    let waited = retry.at.duration_since(refusal.answered);
    assert!(
        waited >= Duration::from_millis(2500),
        "the retry came {waited:?} after the refusal, before its 3 s retry-after"
    );
    let actual = serde_json::to_value(observed.windows.first().context("missing window")?)?;
    assert_eq!(
        actual,
        golden()?
            .pointer("/observed/windows/0")
            .context("missing golden window")?
            .clone()
    );
    assert_eq!(
        observed
            .stderr
            .iter()
            .flat_map(|s| s.lines())
            .filter(|s| s.starts_with(
                "github: GitHub limited the request rate (403, retry-after 3 s); the source waits until "
            ))
            .count(),
        1
    );
    assert_eq!(announced_waits(&observed), 1);
    Ok(())
}

#[test]
fn a_retry_is_not_sent_when_the_refusal_drops_below_the_floor() -> Result<()> {
    let (observed, requests) = run(vec![limited(20, 1999, Some(3))], 1)?;
    assert_eq!(
        announced_waits(&observed),
        0,
        "rate-floor refusal announced a wait"
    );
    assert!(
        observed.stderr.iter().flat_map(|s| s.lines()).any(|line|
            line == "github: GitHub limited the request rate without a retry (403, retry-after 3 s); GitHub's remaining rate limit is low"
        ),
        "the rate-floor refusal was not logged"
    );
    let first = requests.first().context("missing run")?;
    let refusal = first.get(19).context("missing refusal")?;
    assert_eq!(refusal.status, 403);
    assert!(
        !first
            .iter()
            .skip(20)
            .any(|request| request.target == refusal.target),
        "a retry crossed the rate floor: {first:?}"
    );
    // A sleep that bypasses the governor announces nothing, so the gap after the refusal shows
    // it: one gap, not the whole run, which the machine's load can stretch. Without a wait the
    // next request follows within milliseconds; a wait adds the refusal's 3 s retry-after.
    let next = first.get(20).context("no request after the refusal")?;
    let gap = next.at.duration_since(refusal.answered);
    assert!(
        gap < Duration::from_secs(2),
        "the run waited {gap:?} after the rate-floor refusal"
    );
    assert!(observed
        .windows
        .first()
        .context("missing window")?
        .warnings
        .iter()
        .any(|warning| warning.contains("GitHub's remaining rate limit is low")));
    Ok(())
}
#[test]
fn a_spent_primary_limit_is_not_waited_for() -> Result<()> {
    let (observed, requests) = run(vec![limited(20, 0, None)], 2)?;
    let first = requests.first().context("missing run")?;
    let refused = first.get(19).context("missing refusal")?;
    assert_eq!(refused.status, 403);
    // A wait that bypasses the governor announces nothing, so the gap after the refusal shows
    // it: one gap, not the whole run.
    let next = first.get(20).context("no later request")?;
    let gap = next.at.duration_since(refused.answered);
    assert!(
        gap < Duration::from_secs(2),
        "the run waited {gap:?} after a spent primary limit"
    );
    assert_eq!(
        announced_waits(&observed),
        0,
        "a spent primary limit was waited for"
    );
    assert_eq!(
        observed
            .stderr
            .iter()
            .flat_map(|s| s.lines())
            .filter(|line| *line == "github: GitHub limited the request rate: the installation's budget is spent (403, remaining 0); the source sends this installation no request until the budget resets")
            .count(),
        1,
        "a spent primary limit logged no refusal line"
    );
    assert!(observed
        .windows
        .first()
        .context("missing window")?
        .warnings
        .iter()
        .any(|warning| warning.contains("GitHub refused the request to protect its rate limit")));
    let expected: BTreeSet<_> = golden()?
        .pointer("/observed/windows/0/records")
        .and_then(Value::as_array)
        .context("missing records")?
        .iter()
        .map(serde_json::to_string)
        .collect::<std::result::Result<_, _>>()?;
    let actual = record_set(&observed.windows)?;
    assert!(
        expected.is_subset(&actual),
        "held records missing after recovery: {:?}",
        expected.difference(&actual).collect::<Vec<_>>()
    );
    Ok(())
}
#[test]
fn a_second_secondary_limit_stops_every_later_request() -> Result<()> {
    let (observed, requests) = run(
        vec![limited(20, 4000, Some(1)), limited(40, 4000, Some(1))],
        2,
    )?;
    let first = requests.first().context("missing run")?;
    assert_eq!(first.len(), 40, "a request followed the second limit");
    assert_eq!(first.last().context("missing last request")?.status, 403);
    let streams = &observed.windows.first().context("missing window")?.sources;
    for name in ["gamma", "quiet", "epsilon"] {
        let path = format!("/github/streams/github:example-org~1{name}/cursor_next");
        assert_eq!(
            streams.pointer(&path).and_then(Value::as_str),
            Some("2026-10-26T00:00:00Z"),
            "{name} did not hold its cursor"
        );
    }
    assert_eq!(
        observed
            .stderr
            .iter()
            .flat_map(|s| s.lines())
            .filter(|s| s.starts_with("github: GitHub limited the request rate again"))
            .count(),
        1
    );
    let golden = golden()?;
    let expected: BTreeSet<_> = golden
        .pointer("/observed/windows")
        .and_then(Value::as_array)
        .context("missing golden windows")?
        .iter()
        .take(2)
        .flat_map(|w| {
            w.get("records")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .map(serde_json::to_string)
        .collect::<std::result::Result<_, _>>()?;
    let actual = record_set(&observed.windows)?;
    assert!(
        actual == expected,
        "missing: {:?}, extra: {:?}",
        expected.difference(&actual).collect::<Vec<_>>(),
        actual.difference(&expected).collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn a_second_limit_reports_the_unread_facts_of_each_held_stream() -> Result<()> {
    let (observed, requests) = run(
        vec![limited(20, 4000, Some(0)), limited(40, 4000, Some(0))],
        1,
    )?;
    assert_eq!(requests.first().context("missing run")?.len(), 40);
    let lines: Vec<_> = observed.stderr.iter().flat_map(|s| s.lines()).collect();
    for name in ["gamma", "quiet", "epsilon"] {
        let expected = format!(
            r#"{{"event":"facts-unread","stream":"github:example-org/{name}","reason":"rest-throttled","count":null,"retryable":false}}"#
        );
        assert!(
            lines.contains(&expected.as_str()),
            "missing {expected}: {lines:?}"
        );
    }
    Ok(())
}

#[test]
fn a_graphql_limit_reports_throttling_for_each_held_stream() -> Result<()> {
    let (_, baseline) = run(Vec::new(), 1)?;
    let first = baseline.first().context("missing baseline")?;
    let index = first
        .iter()
        .position(|request| request.target == "/graphql")
        .context("baseline sent no GraphQL query")?;
    let (observed, requests) = run(
        vec![
            limited(index + 1, 4000, Some(0)),
            limited(index + 2, 4000, Some(0)),
        ],
        1,
    )?;
    assert_eq!(
        requests.first().context("missing limited run")?.len(),
        index + 2
    );
    let lines: Vec<_> = observed.stderr.iter().flat_map(|s| s.lines()).collect();
    for name in ["alpha", "beta", "gamma", "quiet", "epsilon"] {
        let expected = format!(
            r#"{{"event":"facts-unread","stream":"github:example-org/{name}","reason":"rest-throttled","count":null,"retryable":false}}"#
        );
        assert!(
            lines.contains(&expected.as_str()),
            "missing {expected}: {lines:?}"
        );
    }
    Ok(())
}
#[test]
fn a_long_retry_after_does_not_hold_the_run() -> Result<()> {
    let (observed, _) = run(vec![limited(20, 4000, Some(3600))], 1)?;
    assert_eq!(
        announced_waits(&observed),
        0,
        "a long retry-after was waited for"
    );
    assert!(observed
        .stderr
        .iter()
        .any(|line| line.contains("over the 60 s a run waits")));
    Ok(())
}

#[test]
fn discovery_secondary_limits_retry_the_same_request() -> Result<()> {
    for ordinal in [1, 2] {
        let (observed, requests) = run(vec![limited(ordinal, 4000, Some(1))], 1)?;
        let requests = requests.first().context("missing run")?;
        let refusal = requests.get(ordinal - 1).context("missing refusal")?;
        let retry = requests.get(ordinal).context("missing retry")?;
        assert_eq!(refusal.target, retry.target);
        assert!(retry.at.duration_since(refusal.answered) >= Duration::from_millis(900));
        assert_eq!(
            serde_json::to_value(observed.windows.first().context("missing window")?)?,
            golden()?
                .pointer("/observed/windows/0")
                .context("missing golden window")?
                .clone()
        );
    }
    Ok(())
}

#[test]
fn a_second_discovery_limit_prevents_all_later_requests() -> Result<()> {
    let (observed, requests) = run(
        vec![limited(1, 4000, Some(1)), limited(2, 4000, Some(1))],
        2,
    )?;
    assert_eq!(requests.first().context("missing run")?.len(), 2);
    assert_eq!(
        observed
            .stderr
            .iter()
            .flat_map(|s| s.lines())
            .filter(|s| s.starts_with("github: GitHub limited the request rate again"))
            .count(),
        1
    );
    assert!(!requests.get(1).context("missing recovery run")?.is_empty());
    Ok(())
}

#[test]
fn a_retry_refused_by_a_primary_limit_stops_the_run() -> Result<()> {
    let (observed, requests) = run(vec![limited(20, 4000, Some(0)), limited(21, 0, None)], 1)?;
    assert_eq!(requests.first().context("missing run")?.len(), 21);
    assert_eq!(
        observed
            .stderr
            .iter()
            .flat_map(|s| s.lines())
            .filter(|s| s.starts_with("github: GitHub limited the request rate again"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn a_discovery_retry_refused_by_a_primary_limit_stops_the_run() -> Result<()> {
    let (observed, requests) = run(vec![limited(1, 4000, Some(0)), limited(2, 0, None)], 1)?;
    assert_eq!(requests.first().context("missing run")?.len(), 2);
    assert_eq!(
        observed
            .stderr
            .iter()
            .flat_map(|s| s.lines())
            .filter(|s| s.starts_with("github: GitHub limited the request rate again"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn a_discovery_limit_retries_only_the_refused_page() -> Result<()> {
    let mut stand = scenario();
    stand.paged_repositories = true;
    stand.throttle = vec![limited(3, 4000, Some(0))];
    let (_, _, _, requests) = run_configured(
        stand,
        ENDS.get(..1).context("missing first end")?,
        "",
        &[],
        false,
    )?;
    let listing: Vec<_> = requests
        .first()
        .context("missing run")?
        .iter()
        .filter(|arrival| arrival.target.starts_with("/installation/repositories?"))
        .map(|arrival| arrival.target.as_str())
        .collect();
    assert_eq!(
        listing,
        vec![
            "/installation/repositories?per_page=100",
            "/installation/repositories?per_page=100&page=2",
            "/installation/repositories?per_page=100&page=2",
        ]
    );
    Ok(())
}

#[test]
fn a_discovery_stop_keeps_every_existing_github_cursor() -> Result<()> {
    let (baseline, requests) = run(Vec::new(), 1)?;
    let count = requests.first().context("missing first run")?.len();
    assert!(count > 2, "the first run did not exercise GitHub");
    let (stopped, requests) = run(
        vec![
            limited(count + 1, 4000, Some(0)),
            limited(count + 2, 4000, Some(0)),
        ],
        2,
    )?;
    let before = baseline
        .cursors
        .pointer("/sources/github")
        .and_then(Value::as_object)
        .context("missing initial GitHub cursors")?;
    let after = stopped
        .cursors
        .pointer("/sources/github")
        .and_then(Value::as_object)
        .context("missing held GitHub cursors")?;
    assert_eq!(before.len(), 5);
    assert_eq!(before.len(), after.len());
    for (stream, cursor) in before {
        assert_eq!(
            cursor.get("cursor"),
            after.get(stream).and_then(|value| value.get("cursor")),
            "{stream} changed"
        );
    }
    assert_eq!(requests.get(1).context("missing stopped run")?.len(), 2);
    Ok(())
}

#[test]
fn a_rest_retry_is_not_sent_without_a_budget_unit() -> Result<()> {
    let mut stand = scenario();
    stand.throttle = vec![limited(3, 4000, Some(3))];
    let (observed, _, _, requests) = run_configured(
        stand,
        ENDS.get(..1).context("missing first end")?,
        "request_budget = 1\n",
        &[],
        false,
    )?;
    assert_eq!(
        announced_waits(&observed),
        0,
        "budget exhaustion used the run's pause"
    );
    assert!(
        observed.stderr.iter().flat_map(|s| s.lines()).any(|line|
            line == "github: GitHub limited the request rate without a retry (403, retry-after 3 s); the run has no budget to retry"
        ),
        "the refusal that used the pause was not logged"
    );
    let requests = requests.first().context("missing run")?;
    assert_eq!(requests.len(), 3, "a retry was sent without budget");
    assert_eq!(requests.last().context("missing refusal")?.status, 403);
    assert!(observed
        .windows
        .first()
        .context("missing window")?
        .warnings
        .iter()
        .any(|w| w.contains("request budget ran out")));
    Ok(())
}
