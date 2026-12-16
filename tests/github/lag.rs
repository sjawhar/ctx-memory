//! `ctx fetch` says, for each source, how far behind its furthest-behind stream is: one line,
//! right after the line that says how long the source ran.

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
        .env("PATH", format!("{}:{path}", fixtures.display()))
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CTX_GITHUB_API", format!("http://{api}"))
        .env("CTX_CREDENTIAL_GITHUB_APP", credential)
        .env("CTX_GITHUB_INSTALLATIONS", "1000002");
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
    command.output().context("running ctx fetch")
}

/// The warnings of the window a [`fetch`] under `root` published, read from its manifest.
fn window_warnings(root: &Path, output: &Output) -> Result<Vec<String>> {
    let printed: Value = serde_json::from_slice(&output.stdout).context("decoding fetch output")?;
    let window = printed
        .pointer("/data/window")
        .and_then(Value::as_str)
        .context("the fetch names its window")?;
    let manifest: PathBuf = root.join("data/windows").join(window).join("manifest.json");
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(&manifest)
            .with_context(|| format!("reading {}", manifest.display()))?,
    )?;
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

/// Each source's lag line, and whether it comes right after the line that says how long the
/// source ran.
fn lag_lines(output: &Output) -> Vec<(String, bool)> {
    let lines: Vec<&str> = std::str::from_utf8(&output.stderr)
        .unwrap_or_default()
        .lines()
        .collect();
    lines
        .iter()
        .enumerate()
        .filter_map(|(at, line)| {
            let source = line
                .strip_prefix("ctx fetch: lag: source ")?
                .split(' ')
                .next()?;
            let after_its_time = at
                .checked_sub(1)
                .and_then(|before| lines.get(before))
                .is_some_and(|before| {
                    before
                        .strip_prefix(&format!("ctx fetch: source {source}: "))
                        .is_some_and(|seconds| seconds.ends_with(" s") && !seconds.contains(';'))
                });
            Some(((*line).to_owned(), after_its_time))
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
