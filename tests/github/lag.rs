//! `ctx fetch` says, for each source, how far behind its furthest-behind stream is: one line a
//! source, once its window is published.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};

use super::fixtures::{busy_comment, busy_issue, scratch, Busy, BUSY_STREAM};

/// Runs `ctx --json fetch` for the window that ends at `window_end`, against the GitHub at
/// `api`, of two sources: the echo fixture, whose two streams read to their end every run, and
/// GitHub, which may spend `budget` requests when one is given.
fn fetch(api: SocketAddr, root: &Path, window_end: &str, budget: Option<u32>) -> Result<Output> {
    fetch_with(api, root, window_end, budget, &[], &[])
}

/// [`fetch`], with `arguments` after `fetch` and `environment` set.
pub(super) fn fetch_with(
    api: SocketAddr,
    root: &Path,
    window_end: &str,
    budget: Option<u32>,
    arguments: &[&str],
    environment: &[(&str, &str)],
) -> Result<Output> {
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree).with_context(|| format!("creating {}", tree.display()))?;
    let budget = budget.map_or_else(String::new, |budget| format!("request_budget = {budget}\n"));
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"example\"\n\n\
             [[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\n\
             streams = [\"C0EXAMPLE01\", \"C0EXAMPLE02\"]\n\n\
             [[sources]]\nid = \"github\"\nkind = \"github\"\n{budget}"
        ),
    )?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = std::env::var("PATH").context("PATH is not set")?;
    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .arg("--json")
        .arg("--memory")
        .arg(&tree)
        .args(["fetch", "--window-end", window_end])
        .args(arguments)
        .env("PATH", format!("{}:{path}", fixtures.display()))
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CTX_GITHUB_API", format!("http://{api}"))
        .env("CTX_CREDENTIAL_GITHUB_APP", credential)
        .env("CTX_GITHUB_INSTALLATIONS", "1000002")
        .env("CTX_GITHUB_EVENTS_URL", crate::support::fake_lane::url()?);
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
        command.env_remove(name);
    }
    crate::echo_env::clear_echo_environment(&mut command);
    command.envs(environment.iter().copied());
    command.output().context("running ctx fetch")
}

/// The manifest of the window a [`fetch`] under `root` published, as its file holds it.
pub(super) fn manifest_text(root: &Path, output: &Output) -> Result<String> {
    let printed: Value = serde_json::from_slice(&output.stdout).context("decoding fetch output")?;
    let window = printed
        .pointer("/data/window")
        .and_then(Value::as_str)
        .context("the fetch names its window")?;
    let manifest: PathBuf = root.join("data/windows").join(window).join("manifest.json");
    std::fs::read_to_string(&manifest).with_context(|| format!("reading {}", manifest.display()))
}

/// The warnings of the window a [`fetch`] under `root` published, read from its manifest.
fn window_warnings(root: &Path, output: &Output) -> Result<Vec<String>> {
    let manifest: Value = serde_json::from_str(&manifest_text(root, output)?)?;
    Ok(manifest
        .get("warnings")
        .and_then(Value::as_array)
        .map_or_default(|warnings| {
            warnings
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        }))
}

/// Each source's lag line, and whether it comes once the window is published: after the line
/// that says how long the last source ran, and before the fetch's timing line.
fn lag_lines(output: &Output) -> Vec<(String, bool)> {
    let lines: Vec<&str> = std::str::from_utf8(&output.stderr)
        .unwrap_or_default()
        .lines()
        .collect();
    let last_source = lines
        .iter()
        .rposition(|line| line.starts_with("ctx fetch: source "));
    let timing = lines
        .iter()
        .position(|line| line.starts_with("ctx fetch: timing: "));
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("ctx fetch: lag: source "))
        .map(|(at, line)| {
            let published = last_source.is_some_and(|source| source < at)
                && timing.is_some_and(|timing| at < timing);
            ((*line).to_owned(), published)
        })
        .collect()
}

/// A GitHub stream the run's request budget stopped is behind by the time since the end of the
/// last window in which it read to its end, and stays so, growing, while the budget holds it; a
/// stream that reads to its end is 0 s behind. Four fetches an hour or two apart: the first and
/// the last read GitHub to its end; between them a budget of one request stops the stream at
/// the comments of an issue that changed after the first window. The echo source reads both its
/// streams to their end every run, so its line reads 0 and names the first of them by name.
#[test]
fn the_fetch_prints_each_sources_largest_lag() -> Result<()> {
    let (api, busy) = Busy {
        issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
        comments: [(1, vec![busy_comment(11, "2026-10-26T12:30:00Z")])].into(),
        ..Busy::default()
    }
    .serve()?;
    let root = scratch("lag")?;
    let runs = [
        ("2026-10-27T00:00:00Z", None),
        ("2026-10-27T01:00:00Z", Some(1)),
        ("2026-10-27T03:00:00Z", Some(1)),
        ("2026-10-27T04:00:00Z", None),
    ];
    let mut lags = Vec::new();
    let mut held = Vec::new();
    for (run, (window_end, budget)) in runs.into_iter().enumerate() {
        if run == 1 {
            // An issue that changes after the first window, so a run has a follow-up to read.
            let mut busy = busy
                .lock()
                .map_err(|_| anyhow!("the GitHub was poisoned"))?;
            busy.issues.push(busy_issue(2, "2026-10-27T00:30:00Z"));
            busy.comments
                .insert(2, vec![busy_comment(21, "2026-10-27T00:40:00Z")]);
        }
        let output = fetch(api, &root, window_end, budget)?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        held.push(
            window_warnings(&root, &output)?
                .iter()
                .any(|warning| warning.contains("the run's request budget ran out")),
        );
        lags.push(lag_lines(&output));
    }

    // The control: the budget held the stream in the two middle runs, and only there.
    assert_eq!(held, [false, true, true, false]);
    let line = |source: &str, seconds: u32, stream: &str| {
        (
            format!("ctx fetch: lag: source {source} {seconds} s (stream {stream})"),
            true,
        )
    };
    let echo = line("echo", 0, "C0EXAMPLE01");
    assert_eq!(
        lags,
        [
            vec![echo.clone(), line("github", 0, BUSY_STREAM)],
            vec![echo.clone(), line("github", 3_600, BUSY_STREAM)],
            vec![echo.clone(), line("github", 10_800, BUSY_STREAM)],
            vec![echo, line("github", 0, BUSY_STREAM)],
        ]
    );
    Ok(())
}

/// A source that ran without error and named no stream has none now: its entries leave
/// `lag.json` and it prints no line, so a repository the deployment excludes by id is never
/// named, and a line over the alert's bound does not stay there for good. Control: before the
/// exclusion, the line names the repository at 0 s.
#[test]
fn a_source_that_names_no_stream_forgets_its_streams() -> Result<()> {
    let (api, _) = Busy {
        issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
        ..Busy::default()
    }
    .serve()?;
    let root = scratch("lag-forgets")?;
    let excluding = [("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS", "9000000001")];
    let read = fetch(api, &root, "2026-10-27T00:00:00Z", None)?;
    let mut excluded = Vec::new();
    for window_end in ["2026-10-27T01:00:00Z", "2026-10-27T03:00:00Z"] {
        let output = fetch_with(api, &root, window_end, None, &["--content-net"], &excluding)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        excluded.push(lag_lines(&output));
    }
    let kept: Value = serde_json::from_slice(&std::fs::read(root.join("data/lag.json"))?)?;

    let line = |source: &str, stream: &str| {
        (
            format!("ctx fetch: lag: source {source} 0 s (stream {stream})"),
            true,
        )
    };
    assert_eq!(
        lag_lines(&read),
        [line("echo", "C0EXAMPLE01"), line("github", BUSY_STREAM)]
    );
    assert_eq!(
        excluded,
        [
            vec![line("echo", "C0EXAMPLE01")],
            vec![line("echo", "C0EXAMPLE01")]
        ]
    );
    assert_eq!(kept.pointer("/sources/github"), None, "{kept}");
    assert!(!kept.to_string().contains("example-org/busy"), "{kept}");
    Ok(())
}

/// Takes the repository ids out of the GitHub state under `root`, as a state an earlier build
/// wrote holds none.
fn forget_repository_ids(root: &Path) -> Result<()> {
    let path = root.join("data/sources/github/state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    state
        .as_object_mut()
        .context("the GitHub state is an object")?
        .remove("ids")
        .context("the GitHub state recorded the repository's id")?;
    std::fs::write(&path, serde_json::to_vec_pretty(&state)?)?;
    Ok(())
}

/// A source that could list none of its streams, as GitHub when it refuses every repository
/// listing and no listing recorded an id, keeps its streams and their clocks: its line gives the
/// age of its oldest stream under no stream's name, grows while the listings stay refused, and
/// names the stream again, its clock never restarted, once a listing answers and a budget of one
/// request holds it. A refusal changes neither the fetch's exit status nor its manifest's.
#[test]
fn a_source_whose_every_listing_is_refused_keeps_counting_under_no_name() -> Result<()> {
    let (api, busy) = Busy {
        issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
        comments: [(1, vec![busy_comment(11, "2026-10-26T12:30:00Z")])].into(),
        ..Busy::default()
    }
    .serve()?;
    let root = scratch("lag-refused")?;
    let mut lags = vec![lag_lines(&fetch(api, &root, "2026-10-27T00:00:00Z", None)?)];
    forget_repository_ids(&root)?;
    busy.lock()
        .map_err(|_| anyhow!("the GitHub was poisoned"))?
        .refuse_listing = true;
    let mut statuses = Vec::new();
    for window_end in ["2026-10-27T01:00:00Z", "2026-10-27T03:00:00Z"] {
        let output = fetch(api, &root, window_end, None)?;
        let manifest: Value = serde_json::from_str(&manifest_text(&root, &output)?)?;
        statuses.push((output.status.code(), manifest.get("exit_status").cloned()));
        lags.push(lag_lines(&output));
    }
    {
        let mut busy = busy
            .lock()
            .map_err(|_| anyhow!("the GitHub was poisoned"))?;
        busy.refuse_listing = false;
        // An issue that changed while the listings were refused: a follow-up the budget leaves.
        busy.issues.push(busy_issue(2, "2026-10-27T00:30:00Z"));
        busy.comments
            .insert(2, vec![busy_comment(21, "2026-10-27T00:40:00Z")]);
    }
    lags.push(lag_lines(&fetch(
        api,
        &root,
        "2026-10-27T04:00:00Z",
        Some(1),
    )?));

    assert_eq!(
        statuses,
        [(Some(0), Some(json!("ok"))), (Some(0), Some(json!("ok")))],
        "a refusal changed the fetch's exit status"
    );
    let line = |source: &str, seconds: u32, stream: &str| {
        (
            format!("ctx fetch: lag: source {source} {seconds} s (stream {stream})"),
            true,
        )
    };
    let echo = line("echo", 0, "C0EXAMPLE01");
    assert_eq!(
        lags,
        [
            vec![echo.clone(), line("github", 0, BUSY_STREAM)],
            vec![echo.clone(), line("github", 3_600, "unlisted")],
            vec![echo.clone(), line("github", 10_800, "unlisted")],
            vec![echo, line("github", 14_400, BUSY_STREAM)],
        ]
    );
    Ok(())
}

/// A repository the deployment excludes by id is never named while every listing is refused,
/// though `lag.json` still holds it from before its exclusion: the source's line, its manifest
/// and its output name no stream. Control: before the exclusion, the line names it.
#[test]
fn an_excluded_repository_is_never_named_while_every_listing_is_refused() -> Result<()> {
    let (api, busy) = Busy {
        issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
        ..Busy::default()
    }
    .serve()?;
    let root = scratch("lag-refused-excluded")?;
    let read = fetch(api, &root, "2026-10-27T00:00:00Z", None)?;
    busy.lock()
        .map_err(|_| anyhow!("the GitHub was poisoned"))?
        .refuse_listing = true;
    let excluding = [("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS", "9000000001")];
    let refused = fetch_with(
        api,
        &root,
        "2026-10-27T01:00:00Z",
        None,
        &["--content-net"],
        &excluding,
    )?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    let manifest = manifest_text(&root, &refused)?;
    let kept = std::fs::read_to_string(root.join("data/lag.json"))?;

    let line = |source: &str, seconds: u32, stream: &str| {
        (
            format!("ctx fetch: lag: source {source} {seconds} s (stream {stream})"),
            true,
        )
    };
    assert_eq!(
        lag_lines(&read),
        [
            line("echo", 0, "C0EXAMPLE01"),
            line("github", 0, BUSY_STREAM)
        ]
    );
    assert!(!said.contains("example-org/busy"), "{said}");
    assert!(!manifest.contains("example-org/busy"), "{manifest}");
    assert!(kept.contains(BUSY_STREAM), "lag.json kept no clock: {kept}");
    assert_eq!(
        lag_lines(&refused),
        [
            line("echo", 0, "C0EXAMPLE01"),
            line("github", 3_600, "unlisted")
        ]
    );
    Ok(())
}

/// A run that fails before it names its streams keeps their clocks, as a refused listing does,
/// and names no stream either: a repository the deployment excluded since the last run that
/// listed it is never named, though `lag.json` still holds it. The GitHub source fails here
/// minting its installation token. Control: before the exclusion, the line names it.
#[test]
fn a_run_that_fails_before_it_names_its_streams_names_none() -> Result<()> {
    let (api, busy) = Busy {
        issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
        ..Busy::default()
    }
    .serve()?;
    let root = scratch("lag-failed-excluded")?;
    let read = fetch(api, &root, "2026-10-27T00:00:00Z", None)?;
    busy.lock()
        .map_err(|_| anyhow!("the GitHub was poisoned"))?
        .fail_tokens = true;
    let excluding = [("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS", "9000000001")];
    let failed = fetch_with(
        api,
        &root,
        "2026-10-27T01:00:00Z",
        None,
        &["--content-net"],
        &excluding,
    )?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    let manifest = manifest_text(&root, &failed)?;
    let kept = std::fs::read_to_string(root.join("data/lag.json"))?;

    let line = |source: &str, seconds: u32, stream: &str| {
        (
            format!("ctx fetch: lag: source {source} {seconds} s (stream {stream})"),
            true,
        )
    };
    assert_eq!(
        lag_lines(&read),
        [
            line("echo", 0, "C0EXAMPLE01"),
            line("github", 0, BUSY_STREAM)
        ]
    );
    assert!(
        manifest.contains(r#""exit_status": "error""#),
        "the GitHub source did not fail: {manifest}"
    );
    assert!(!said.contains("example-org/busy"), "{said}");
    assert!(!manifest.contains("example-org/busy"), "{manifest}");
    assert!(kept.contains(BUSY_STREAM), "lag.json kept no clock: {kept}");
    assert_eq!(
        lag_lines(&failed),
        [
            line("echo", 0, "C0EXAMPLE01"),
            line("github", 3_600, "unlisted")
        ]
    );
    Ok(())
}

/// A run whose hello named no stream and which then failed vouches for no stream list: it keeps
/// the source's entries and their clocks and names no stream, so a repository the deployment
/// excluded since the last run that listed it is never named. Here GitHub lists the repository,
/// the deployment excludes it by id and its mail by List-ID, the hello names nothing, and the
/// state file, a directory now, cannot be read. Control: before the exclusion, the line names
/// it.
#[test]
fn an_empty_hello_then_a_failure_names_no_stream() -> Result<()> {
    let (api, _) = Busy {
        issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
        ..Busy::default()
    }
    .serve()?;
    let root = scratch("lag-empty-hello-failed")?;
    let read = fetch(api, &root, "2026-10-27T00:00:00Z", None)?;
    let state = root.join("data/sources/github/state.json");
    std::fs::remove_file(&state)?;
    std::fs::create_dir(&state)?;
    let excluding = [
        ("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS", "9000000001"),
        ("CTX_GMAIL_EXCLUDE_LIST_IDS", "busy.example-org.github.com"),
    ];
    let failed = fetch_with(
        api,
        &root,
        "2026-10-27T03:00:00Z",
        None,
        &["--content-net"],
        &excluding,
    )?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    let manifest = manifest_text(&root, &failed)?;
    let kept = std::fs::read_to_string(root.join("data/lag.json"))?;

    let line = |source: &str, seconds: u32, stream: &str| {
        (
            format!("ctx fetch: lag: source {source} {seconds} s (stream {stream})"),
            true,
        )
    };
    assert_eq!(
        lag_lines(&read),
        [
            line("echo", 0, "C0EXAMPLE01"),
            line("github", 0, BUSY_STREAM)
        ]
    );
    assert!(
        manifest.contains(r#""exit_status": "error""#),
        "the GitHub source did not fail: {manifest}"
    );
    // The content-net log names each repository the exclusion drops, by design, so the
    // deployment can see the drop; no other line may.
    let named: Vec<&str> = said
        .lines()
        .filter(|line| {
            line.contains("example-org/busy") && !line.starts_with(r#"{"event":"withheld","#)
        })
        .collect();
    assert_eq!(named, Vec::<&str>::new(), "{said}");
    assert!(!manifest.contains("example-org/busy"), "{manifest}");
    assert!(kept.contains(BUSY_STREAM), "lag.json kept no clock: {kept}");
    assert_eq!(
        lag_lines(&failed),
        [
            line("echo", 0, "C0EXAMPLE01"),
            line("github", 10_800, "unlisted")
        ]
    );
    Ok(())
}
