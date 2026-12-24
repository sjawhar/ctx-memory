//! A four-window replay against the released reader.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{anyhow, ensure, Context as _, Result};
use serde::Serialize;
use serde_json::{json, Value};

use super::fixtures::scratch;
use super::stand::{Arrival, Stand, StandRepo, Throttle};

static NEXT_SCENARIO: AtomicUsize = AtomicUsize::new(0);

const OLD: &str = "2026-10-26T23:30:00Z";
const ENDS: [&str; 4] = [
    "2026-10-27T00:00:00Z",
    "2026-10-27T00:15:00Z",
    "2026-10-27T00:30:00Z",
    "2026-10-27T00:45:00Z",
];

fn item(number: u64, at: &str, pull: bool) -> Value {
    let mut item = json!({"id": 5000 + number, "number": number, "title": format!("item {number}"), "body":"a discussion", "state":"open", "user":{"login":"ada","id":1,"type":"User"}, "assignees":[], "updated_at":at});
    if let (true, Some(object)) = (pull, item.as_object_mut()) {
        object.insert(
            "pull_request".into(),
            json!({"url":format!("https://api.github.com/repos/example-org/alpha/pulls/{number}")}),
        );
    }
    item
}
fn comment(id: u64, at: &str, login: &str) -> Value {
    json!({"id":id,"body":format!("comment {id}"),"user":{"login":login,"id":2,"type":if login.ends_with("[bot]") {"Bot"} else {"User"}},"created_at":at,"updated_at":at})
}
fn repo(name: &str, id: u64) -> StandRepo {
    StandRepo {
        owner: "example-org".into(),
        name: name.into(),
        id,
        pushed_at: Some(OLD.into()),
        ..StandRepo::default()
    }
}
fn fact() -> Value {
    let page = json!({"hasNextPage":false,"hasPreviousPage":false});
    json!({"__typename":"PullRequest","number":3,"state":"OPEN","isDraft":false,"title":"Change 3","url":"https://github.com/example-org/gamma/pull/3","headRefOid":"1111111111111111111111111111111111111111","baseRefName":"main","baseRef":{"branchProtectionRule":null},"reviewDecision":"REVIEW_REQUIRED","author":{"__typename":"User","login":"ada"},"assignees":{"pageInfo":page,"nodes":[]},"reviewRequests":{"pageInfo":page,"nodes":[{"asCodeOwner":false,"requestedReviewer":{"__typename":"User","login":"example-person"}}]},"timelineItems":{"pageInfo":page,"nodes":[{"__typename":"ReviewRequestedEvent","createdAt":OLD,"actor":{"__typename":"User","login":"ada"},"requestedReviewer":{"__typename":"User","login":"example-person"}}]}})
}
pub(super) fn scenario() -> Stand {
    let mut alpha = repo("alpha", 9_100_000_001);
    for n in 1..=7 {
        alpha.issues.push(item(n, OLD, n >= 4));
        let count = if n == 7 { 250 } else { n };
        alpha.comments.insert(
            n,
            (1..=count)
                .map(|i| {
                    comment(
                        n * 1000 + i,
                        OLD,
                        if i == 2 && n != 7 {
                            "ci-agent"
                        } else if i == 3 && n != 7 {
                            "helper[bot]"
                        } else {
                            "bob"
                        },
                    )
                })
                .collect(),
        );
    }
    alpha.review_comments.insert(
        7,
        (1..=120).map(|i| comment(70000 + i, OLD, "ada")).collect(),
    );
    let mut beta = repo("beta", 9_100_000_002);
    for n in 1..=3 {
        beta.issues.push(item(
            n,
            if n == 2 { "2026-10-27T00:05:00Z" } else { OLD },
            true,
        ));
    }
    beta.comments.insert(
        2,
        vec![
            comment(20001, "2026-10-26T23:58:00Z", "ada"),
            comment(20002, "2026-10-27T00:04:00Z", "bob"),
        ],
    );
    let mut gamma = repo("gamma", 9_100_000_003);
    gamma.issues.push(item(3, OLD, true));
    let mut quiet = repo("quiet", 9_100_000_004);
    quiet.issues.push(item(1, "2026-10-24T00:00:00Z", false));
    let mut epsilon = repo("epsilon", 9_100_000_005);
    epsilon.issues.push(item(1, OLD, false));
    epsilon.comments.insert(1, vec![comment(50001, OLD, "bob")]);
    let mut stand = Stand {
        repos: vec![alpha, beta, gamma, quiet, epsilon],
        ..Stand::default()
    };
    stand.facts.insert(("example-org/gamma".into(), 3), fact());
    stand
}
fn set(value: &mut Value, key: &str, data: Value) -> Option<()> {
    value.as_object_mut()?.insert(key.to_owned(), data);
    Some(())
}

fn apply_between_runs(run: usize, stand: &mut Stand) -> Option<()> {
    let alpha = stand.repos.first_mut()?;
    match run {
        1 => {
            alpha
                .comments
                .get_mut(&2)?
                .push(comment(2003, "2026-10-27T00:07:00Z", "ada"));
            set(
                alpha.issues.get_mut(1)?,
                "updated_at",
                json!("2026-10-27T00:07:00Z"),
            )?;
            let edited = alpha.comments.get_mut(&7)?.get_mut(119)?;
            set(edited, "updated_at", json!("2026-10-27T00:10:00Z"))?;
            set(edited, "body", json!("edited comment 7120"))?;
            set(
                alpha.issues.get_mut(6)?,
                "updated_at",
                json!("2026-10-27T00:10:00Z"),
            )?;
            let comments = alpha.comments.get_mut(&4)?;
            if comments.is_empty() {
                return None;
            }
            comments.remove(0);
            alpha.issues.push(item(8, "2026-10-27T00:12:00Z", true));
            alpha.reviews.insert(8, vec![json!({"id":80001,"body":"review","state":"COMMENTED","user":{"login":"bob","type":"User"},"submitted_at":"2026-10-27T00:12:00Z"})]);
            stand.repos.get_mut(4)?.pushed_at = Some("2026-10-27T00:08:00Z".into());
        }
        2 => {
            let edited = alpha.comments.get_mut(&1)?.first_mut()?;
            set(edited, "updated_at", json!("2026-10-27T00:30:00Z"))?;
            set(edited, "body", json!("edited at boundary"))?;
            set(
                alpha.issues.first_mut()?,
                "updated_at",
                json!("2026-10-27T00:30:00Z"),
            )?;
            let epsilon = stand.repos.get_mut(4)?;
            epsilon
                .comments
                .get_mut(&1)?
                .push(comment(50002, "2026-10-27T00:22:00Z", "ada"));
            set(
                epsilon.issues.first_mut()?,
                "updated_at",
                json!("2026-10-27T00:22:00Z"),
            )?;
        }
        _ => {}
    }
    Some(())
}
pub(super) fn between_runs(run: usize, stand: &mut Stand) {
    assert!(
        apply_between_runs(run, stand).is_some(),
        "scenario fixture missing a record"
    );
}
#[derive(Serialize)]
pub(super) struct Observed {
    pub(super) windows: Vec<WindowSeen>,
    pub(super) cursors: Value,
    pub(super) backfill: Value,
    pub(super) github_state: Value,
    pub(super) github_watch: Value,
    #[serde(skip)]
    pub(super) stderr: Vec<String>,
}
#[derive(Serialize)]
pub(super) struct WindowSeen {
    pub(super) id: String,
    pub(super) records: Vec<Value>,
    pub(super) record_order: Vec<String>,
    pub(super) sources: Value,
    pub(super) warnings: Vec<String>,
}
fn read_json(path: &Path) -> Result<Value> {
    if path.exists() {
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    } else {
        Ok(Value::Null)
    }
}
fn window(root: &Path, id: &str) -> Result<WindowSeen> {
    let dir = root.join("data/windows").join(id);
    let manifest = read_json(&dir.join("manifest.json"))?;
    let mut records: Vec<Value> = fs::read_to_string(dir.join("records.jsonl"))?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    let record_order = records
        .iter()
        .map(|r| {
            r.get("source")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    records.sort_by_key(|r| {
        (
            r.get("source")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            r.pointer("/record/pointer")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            r.pointer("/record/ts")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )
    });
    let mut warnings: Vec<String> = manifest
        .get("warnings")
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    warnings.sort();
    Ok(WindowSeen {
        id: id.into(),
        records,
        record_order,
        sources: manifest.get("sources").cloned().unwrap_or(Value::Null),
        warnings,
    })
}
pub(super) fn run_scenario(settings: &str, per_run: &[&str]) -> Result<(Observed, usize)> {
    let (observed, max, _, _) = run_configured(scenario(), &ENDS, settings, per_run, false)?;
    Ok((observed, max))
}

fn run_scenario_with_rendezvous(
    settings: &str,
    per_run: &[&str],
    rendezvous: bool,
) -> Result<(Observed, usize)> {
    let (observed, max, _, _) = run_configured(scenario(), &ENDS, settings, per_run, rendezvous)?;
    Ok((observed, max))
}

fn clear_rendezvous(paths: &[&Path]) -> Result<()> {
    for path in paths {
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn check_rendezvous(echo: &Path, github: &Path, timed_out: &Path) -> Result<()> {
    ensure!(
        !timed_out.exists(),
        "GitHub timed out waiting for the echo source"
    );
    ensure!(echo.exists(), "echo source never started");
    ensure!(github.exists(), "GitHub never started");
    Ok(())
}

pub(super) type Versions = BTreeMap<String, (String, String)>;
pub(super) type Snapshots = Vec<(Versions, Versions)>;

fn versions(stand: &Stand) -> Versions {
    let mut versions = BTreeMap::new();
    for repo in &stand.repos {
        for (kind, listing) in [
            ("comment", &repo.comments),
            ("review-comment", &repo.review_comments),
        ] {
            for (number, items) in listing {
                for item in items {
                    let login = item
                        .pointer("/user/login")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if login.ends_with("-agent") || login.ends_with("[bot]") {
                        continue;
                    }
                    if let (Some(id), Some(at), Some(body)) = (
                        item.get("id").and_then(Value::as_u64),
                        item.get("updated_at").and_then(Value::as_str),
                        item.get("body").and_then(Value::as_str),
                    ) {
                        versions.insert(
                            format!("github:{}/{}#{number}/{kind}/{id}", repo.owner, repo.name),
                            (at.to_owned(), body.to_owned()),
                        );
                    }
                }
            }
        }
    }
    versions
}

fn scenario_command(
    root: &Path,
    tree: &Path,
    address: std::net::SocketAddr,
    end: &str,
) -> Result<Command> {
    let credential =
        json!({"app_id":"1234567","private_key":include_str!("../fixtures/jwt-signing-key.pem")})
            .to_string();
    let path = format!(
        "{}/tests/fixtures:{}",
        env!("CARGO_MANIFEST_DIR"),
        std::env::var("PATH")?
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ctx"));
    cmd.args(["--json", "--memory"])
        .arg(tree)
        .args(["fetch", "--window-end", end])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CTX_GITHUB_API", format!("http://{address}"))
        .env("CTX_CREDENTIAL_GITHUB_APP", credential)
        .env("CTX_GITHUB_INSTALLATIONS", "1000002")
        .env("CTX_GITHUB_EVENTS_URL", crate::support::fake_lane::url()?)
        .env("PATH", path);
    for name in [
        "CTX_SERVER",
        "CTX_MEMORY",
        "CTX_MEMORY_REMOTE",
        "CTX_EXCLUDE",
        "CTX_LEASE_BUCKET",
        "CLOUD_RUN_JOB",
        "CTX_EMBED_MODEL",
        "CTX_SECRET_GITHUB_APP",
        "CTX_CREDENTIAL_GITHUB_APP_FILE",
    ] {
        cmd.env_remove(name);
    }
    Ok(cmd)
}

pub(super) fn run_configured(
    mut stand: Stand,
    ends: &[&str],
    settings: &str,
    per_run: &[&str],
    rendezvous: bool,
) -> Result<(Observed, usize, Snapshots, Vec<Vec<Arrival>>)> {
    let root = scratch(&format!(
        "no-loss-{}",
        NEXT_SCENARIO.fetch_add(1, Ordering::Relaxed)
    ))?;
    let echo_started = root.join("echo-started");
    let github_started = root.join("github-started");
    let timed_out = root.join("github-timed-out");
    if rendezvous {
        stand.rendezvous = Some((
            echo_started.clone(),
            github_started.clone(),
            timed_out.clone(),
        ));
    }
    let served = stand.serve()?;
    let tree = root.join("tree");
    fs::create_dir_all(&tree)?;
    let mut windows = Vec::new();
    let mut stderr = Vec::new();
    let mut snapshots = Vec::new();
    let mut requests = Vec::new();
    for (i, end) in ends.iter().enumerate() {
        if rendezvous {
            clear_rendezvous(&[&echo_started, &github_started, &timed_out])?;
        }
        if i > 0 {
            between_runs(
                i,
                &mut *served.stand.lock().map_err(|_| anyhow!("stand poisoned"))?,
            );
        }
        let before = versions(&*served.stand.lock().map_err(|_| anyhow!("stand poisoned"))?);
        let start = served
            .stand
            .lock()
            .map_err(|_| anyhow!("stand poisoned"))?
            .arrivals
            .len();
        let sleep_seconds = i32::from(!rendezvous);
        fs::write(tree.join("ctx.toml"), format!("version = 1\nid = \"example\"\n\n[[sources]]\nid = \"before\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\nsleep_seconds = {sleep_seconds}\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\nagent_logins = [\"*-agent\"]\n{settings}{}\n\n[[sources]]\nid = \"after\"\nkind = \"echo\"\nscheme = \"second\"\nstreams = [\"C0EXAMPLE02\"]\n", per_run.get(i).unwrap_or(&"")))?;
        let mut cmd = scenario_command(&root, &tree, served.address, end)?;
        if rendezvous {
            cmd.env("ECHO_REQUEST_OUT", &echo_started)
                .env("ECHO_WAIT_FOR", &github_started)
                .env("ECHO_WAIT_BOUND", "1");
        }
        let out = cmd.output()?;
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        if rendezvous {
            check_rendezvous(&echo_started, &github_started, &timed_out)?;
        }
        ensure!(
            out.status.success(),
            "fetch failed: {} {err}",
            String::from_utf8_lossy(&out.stdout)
        );
        let value: Value = serde_json::from_slice(&out.stdout)?;
        let id = value
            .pointer("/data/window")
            .and_then(Value::as_str)
            .context("missing window id")?;
        windows.push(window(&root, id)?);
        let after = versions(&*served.stand.lock().map_err(|_| anyhow!("stand poisoned"))?);
        let targets = served
            .stand
            .lock()
            .map_err(|_| anyhow!("stand poisoned"))?
            .arrivals
            .iter()
            .skip(start)
            .cloned()
            .collect();
        requests.push(targets);
        snapshots.push((before, after));
        stderr.push(err);
    }
    let observed = Observed {
        windows,
        cursors: read_json(&root.join("data/cursors.json"))?,
        backfill: read_json(&root.join("data/backfill.json"))?,
        github_state: historical_state(&root.join("data/sources/github/state.json"))?,
        github_watch: read_json(&root.join("data/sources/github/watch.json"))?,
        stderr,
    };
    let max = served.max_in_flight.load(Ordering::SeqCst);
    Ok((observed, max, snapshots, requests))
}

fn historical_state(path: &Path) -> Result<Value> {
    let mut state = read_json(path)?;
    if let Some(fields) = state.as_object_mut() {
        fields.remove("ids");
    }
    Ok(state)
}
fn pointers(window: &WindowSeen) -> Vec<&str> {
    window
        .records
        .iter()
        .filter_map(|r| r.pointer("/record/pointer").and_then(Value::as_str))
        .collect()
}
fn changing_scenario(drop_comment: bool) -> Stand {
    let mut stand = scenario();
    if drop_comment {
        stand.since_drops.insert(2003);
    }
    stand.changes.push((
        "/repos/example-org/alpha/issues/7/comments".into(),
        Box::new(|stand| {
            if let Some(comments) = stand
                .repos
                .iter_mut()
                .find(|repo| repo.name == "alpha")
                .and_then(|repo| repo.comments.get_mut(&7))
            {
                comments.retain(|value| value.get("id").and_then(Value::as_u64) != Some(7010));
            }
        }),
    ));
    stand.changes.push((
        "/repos/example-org/alpha/issues/7/comments?page=2".into(),
        Box::new(|stand| {
            if let Some(repo) = stand.repos.iter_mut().find(|repo| repo.name == "alpha") {
                if let Some(item) = repo.comments.get_mut(&7).and_then(|items| {
                    items
                        .iter_mut()
                        .find(|item| item.get("id").and_then(Value::as_u64) == Some(7120))
                }) {
                    let _ = set(item, "updated_at", json!("2026-10-27T00:02:00Z"));
                    let _ = set(item, "body", json!("edited during fetch"));
                }
                if let Some(issue) = repo
                    .issues
                    .iter_mut()
                    .find(|item| item.get("number").and_then(Value::as_u64) == Some(7))
                {
                    let _ = set(issue, "updated_at", json!("2026-10-27T00:02:00Z"));
                }
            }
        }),
    ));
    stand.changes.push((
        "/repos/example-org/beta/pulls/1/comments".into(),
        Box::new(|stand| {
            if let Some(repo) = stand.repos.iter_mut().find(|repo| repo.name == "beta") {
                repo.review_comments.entry(1).or_default().push(comment(
                    20100,
                    "2026-10-27T00:03:00Z",
                    "ada",
                ));
                if let Some(issue) = repo
                    .issues
                    .iter_mut()
                    .find(|item| item.get("number").and_then(Value::as_u64) == Some(1))
                {
                    let _ = set(issue, "updated_at", json!("2026-10-27T00:03:00Z"));
                }
            }
        }),
    ));
    stand
}

fn check_invariants(observed: &Observed, snapshots: &Snapshots, ends: &[&str]) -> Result<()> {
    let mut versions_seen = BTreeSet::new();
    let mut records_seen = BTreeSet::new();
    for ((window, (before, after)), end) in observed.windows.iter().zip(snapshots).zip(ends) {
        for sourced in &window.records {
            let record = sourced.get("record").context("record missing")?;
            let pointer = record
                .get("pointer")
                .and_then(Value::as_str)
                .context("pointer missing")?;
            let at = record
                .get("ts")
                .and_then(Value::as_str)
                .context("timestamp missing")?;
            ensure!(at <= *end, "{pointer} is after its window");
            ensure!(
                records_seen.insert((pointer.to_owned(), serde_json::to_string(record)?)),
                "{pointer} stored twice"
            );
            if pointer.contains("/comment/") || pointer.contains("/review-comment/") {
                let body = record
                    .get("text")
                    .and_then(Value::as_str)
                    .context("text missing")?;
                versions_seen.insert((pointer.to_owned(), at.to_owned(), body.to_owned()));
            }
        }
        for (pointer, (at, body)) in before {
            if at.as_str() <= *end && after.get(pointer) == Some(&(at.clone(), body.clone())) {
                ensure!(
                    versions_seen.contains(&(pointer.clone(), at.clone(), body.clone())),
                    "missing {pointer} at {at}"
                );
            }
        }
    }
    if let Some((_, last)) = snapshots.last() {
        for (pointer, (at, body)) in last {
            ensure!(
                versions_seen.contains(&(pointer.clone(), at.clone(), body.clone())),
                "missing final {pointer} at {at}"
            );
        }
    }
    Ok(())
}

fn changed_run(drop_comment: bool) -> Result<(Observed, Snapshots)> {
    let ends = [
        "2026-10-27T00:00:00Z",
        "2026-10-27T00:15:00Z",
        "2026-10-27T00:30:00Z",
        "2026-10-27T00:45:00Z",
        "2026-10-27T01:00:00Z",
    ];
    let (observed, _, snapshots, _) =
        run_configured(changing_scenario(drop_comment), &ends, "", &[], false)?;
    let (_, after_first) = snapshots.first().context("missing first snapshot")?;
    ensure!(
        !after_first.contains_key("github:example-org/alpha#7/comment/7010"),
        "deletion did not fire"
    );
    ensure!(after_first.get("github:example-org/alpha#7/comment/7120").is_some_and(|(at, body)| at == "2026-10-27T00:02:00Z" && body == "edited during fetch"), "edit did not fire");
    ensure!(
        after_first.contains_key("github:example-org/beta#1/review-comment/20100"),
        "review comment arrival did not fire"
    );
    Ok((observed, snapshots))
}
#[test]
fn edits_during_a_run_lose_no_comment_and_store_none_twice() -> Result<()> {
    let ends = [
        "2026-10-27T00:00:00Z",
        "2026-10-27T00:15:00Z",
        "2026-10-27T00:30:00Z",
        "2026-10-27T00:45:00Z",
        "2026-10-27T01:00:00Z",
    ];
    let (observed, snapshots) = changed_run(false)?;
    check_invariants(&observed, &snapshots, &ends)
}
#[test]
fn the_invariant_check_reports_a_comment_a_since_answer_left_out() -> Result<()> {
    let ends = [
        "2026-10-27T00:00:00Z",
        "2026-10-27T00:15:00Z",
        "2026-10-27T00:30:00Z",
        "2026-10-27T00:45:00Z",
        "2026-10-27T01:00:00Z",
    ];
    let (observed, snapshots) = changed_run(true)?;
    let error = check_invariants(&observed, &snapshots, &ends)
        .err()
        .context("the missing comment must fail")?;
    eprintln!("since_drops control: {error:#}");
    assert!(
        error
            .to_string()
            .contains("github:example-org/alpha#2/comment/2003"),
        "{error:#}"
    );
    Ok(())
}
#[test]
fn the_reader_matches_the_golden_windows() -> Result<()> {
    let (observed, _, _, requests) = run_configured(scenario(), &ENDS, "", &[], false)?;
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/github/golden/no_loss.json");
    let value = json!({"generated_by":"ctx 0.4.11","reader":"v0.4.11","observed":observed});
    if std::env::var("CTX_WRITE_GOLDEN").as_deref() == Ok("1") {
        ensure!(
            !golden.exists(),
            "the golden is v0.4.11's reader's; delete it in a commit of its own to write it again"
        );
        fs::create_dir_all(golden.parent().context("golden has no parent")?)?;
        fs::write(&golden, serde_json::to_vec_pretty(&value)?)?;
    }
    let first_window = observed.windows.first().context("missing first window")?;
    let first = pointers(first_window);
    assert_eq!(
        first
            .iter()
            .filter(|p| p.starts_with("github:example-org/alpha#7/comment/"))
            .count(),
        250
    );
    assert_eq!(
        first
            .iter()
            .filter(|p| p.starts_with("github:example-org/alpha#7/review-comment/"))
            .count(),
        120
    );
    assert!(first.contains(&"github:example-org/beta#2/comment/20001"));
    assert!(first
        .iter()
        .any(|p| p.starts_with("github:example-org/gamma#3/review-request/")));
    assert!(!first_window.records.iter().any(|r| matches!(
        r.pointer("/record/author").and_then(Value::as_str),
        Some("ci-agent" | "helper[bot]")
    )));
    let epsilon_pointer = "github:example-org/epsilon#1/comment/50002";
    assert!(
        pointers(observed.windows.get(2).context("missing third window")?)
            .contains(&epsilon_pointer),
        "missing {epsilon_pointer}"
    );
    let second = pointers(observed.windows.get(1).context("missing second window")?);
    for pointer in [
        "github:example-org/beta#2/comment/20002",
        "github:example-org/alpha#2/comment/2003",
        "github:example-org/alpha#7/comment/7120",
        "github:example-org/alpha#8/review/80001",
    ] {
        assert!(second.contains(&pointer), "missing {pointer}");
    }
    assert!(!second
        .iter()
        .any(|p| p.starts_with("github:example-org/epsilon")));
    let third = pointers(observed.windows.get(2).context("missing third window")?);
    assert!(
        third.contains(&"github:example-org/alpha#1/comment/1001"),
        "missing github:example-org/alpha#1/comment/1001"
    );
    let second_requests = requests.get(1).context("missing second run's requests")?;
    assert!(
        !second_requests.iter().any(|arrival| arrival
            .target
            .starts_with("/repos/example-org/epsilon/issues?")),
        "push-only epsilon was read: {second_requests:?}"
    );
    assert!(
        !pointers(observed.windows.get(3).context("missing fourth window")?)
            .iter()
            .any(|p| p.starts_with("github:"))
    );
    for w in &observed.windows {
        let order = &w.record_order;
        if let (Some(before), Some(github), Some(after)) = (
            order.iter().rposition(|s| s == "before"),
            order.iter().position(|s| s == "github"),
            order.iter().position(|s| s == "after"),
        ) {
            assert!(before < github && github < after);
        }
    }
    let expected = read_json(&golden)?;
    assert_eq!(value, expected, "the reader changed the golden windows");
    Ok(())
}

fn two_github_sources(throttle: Vec<Throttle>) -> Result<(usize, Vec<Arrival>)> {
    let mut stand = scenario();
    stand.hold_first_for_overlap = throttle.is_empty();
    stand.throttle = throttle;
    let served = stand.serve()?;
    let root = scratch("two-github-sources")?;
    let tree = root.join("tree");
    fs::create_dir_all(&tree)?;
    let exclusions =
        "exclude_repository_ids = [9100000001, 9100000002, 9100000003, 9100000004, 9100000005]";
    fs::write(tree.join("ctx.toml"), format!(
        "version = 1\nid = \"example\"\n[[sources]]\nid = \"github-one\"\nkind = \"github\"\nscheme = \"github\"\n{exclusions}\n[[sources]]\nid = \"github-two\"\nkind = \"github\"\nscheme = \"github2\"\n{exclusions}\n"
    ))?;
    let credential =
        json!({"app_id":"1234567","private_key":include_str!("../fixtures/jwt-signing-key.pem")})
            .to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["--json", "--memory"])
        .arg(&tree)
        .args(["fetch", "--content-net", "--window-end", ENDS[0]])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CTX_GITHUB_API", format!("http://{}", served.address))
        .env("CTX_CREDENTIAL_GITHUB_APP", credential)
        .env("CTX_GITHUB_INSTALLATIONS", "1000002")
        .env("CTX_GITHUB_EVENTS_URL", crate::support::fake_lane::url()?)
        .env_remove("CTX_SECRET_GITHUB_APP")
        .env_remove("CTX_CREDENTIAL_GITHUB_APP_FILE")
        .env_remove("CTX_LEASE_BUCKET")
        .env_remove("CLOUD_RUN_JOB")
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let answer: Value = serde_json::from_slice(&output.stdout)?;
    ensure!(
        answer.pointer("/data/sources/github-one").is_some()
            && answer.pointer("/data/sources/github-two").is_some(),
        "both GitHub sources must run"
    );
    let max = served.max_in_flight.load(Ordering::SeqCst);
    let arrivals = served
        .stand
        .lock()
        .map_err(|_| anyhow!("stand-in poisoned"))?
        .arrivals
        .clone();
    Ok((max, arrivals))
}

#[test]
fn github_never_has_two_requests_in_flight() -> Result<()> {
    let (_, max) = run_scenario("", &[])?;
    assert_eq!(max, 1);
    assert_eq!(
        two_github_sources(vec![])?.0,
        1,
        "two GitHub sources sent requests concurrently"
    );
    Ok(())
}

#[test]
fn a_second_limit_stops_later_github_sources() -> Result<()> {
    let limit = |ordinal| Throttle {
        ordinal,
        status: 403,
        retry_after: Some(0),
        remaining: 4000,
    };
    let (_, arrivals) = two_github_sources(vec![limit(2), limit(3)])?;
    assert_eq!(
        arrivals.len(),
        3,
        "a later source sent requests: {arrivals:?}"
    );
    Ok(())
}
#[test]
fn the_concurrent_sources_match_the_golden_windows() -> Result<()> {
    let (observed, _) = run_scenario_with_rendezvous("", &[], true)?;
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/github/golden/no_loss.json");
    let expected = read_json(&golden)?;
    let actual = json!({"generated_by":"ctx 0.4.11","reader":"v0.4.11","observed":&observed});
    let windows = expected
        .pointer("/observed/windows")
        .and_then(Value::as_array)
        .context("golden windows are missing")?;
    assert_eq!(
        observed.windows.len(),
        windows.len(),
        "window count changed"
    );
    for (index, (window, golden)) in observed.windows.iter().zip(windows).enumerate() {
        assert_eq!(
            json!(window.record_order),
            golden["record_order"],
            "record_order changed in window {index}"
        );
    }
    assert_eq!(
        actual, expected,
        "the reader changed the golden windows, including record_order"
    );
    Ok(())
}
