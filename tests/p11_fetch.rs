#[path = "support/echo_env.rs"]
mod echo_env;

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::Value;

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

/// A test's scratch directory. It is removed when it goes out of scope, as when a test fails
/// before its own cleanup: a directory left behind would meet a later run given the same process
/// id, and fail it with "File exists".
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch(label: &str) -> Result<Scratch> {
    let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-p11-{label}-test-{}-{suffix}",
        std::process::id()
    ));
    // A directory of this name is a dead run's: no live process shares this process id.
    let _ = fs::remove_dir_all(&root);
    fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(Scratch(root))
}

fn remove_scratch(path: &Path) -> Result<()> {
    fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

/// A test that fails before it removes its scratch directory leaves none behind, so a later run
/// given the same process id cannot meet it there and fail with "File exists".
#[test]
fn a_test_that_fails_early_leaves_no_scratch_behind() {
    let mut made = None;
    let failed = (|| -> Result<()> {
        let root = scratch("fails-early")?;
        made = Some(root.to_path_buf());
        bail!("the test failed before it removed its scratch")
    })();
    assert!(failed.is_err(), "the early failure did not happen");
    let made = made.as_deref().map(Path::to_path_buf);
    assert!(made.is_some(), "no scratch was made");
    assert!(
        made.as_deref().is_some_and(|made| !made.exists()),
        "{made:?} was left behind"
    );
}

/// A run stopped by a signal runs no destructor, so its scratch directories stay. One with the
/// name a later run's `scratch` picks, as when that run gets the same process id, must not fail
/// it with "File exists": the later run starts from an empty directory.
#[test]
fn a_leftover_directory_of_the_same_name_does_not_fail_scratch() -> Result<()> {
    // Other tests take counter values too, so leave a directory at each value the next call can
    // reach while they run.
    let next = NEXT_TEST_DIR.load(Ordering::Relaxed);
    let leftovers: Vec<PathBuf> = (next..next + 1000)
        .map(|suffix| {
            std::env::temp_dir().join(format!(
                "ctx-memory-p11-leftover-test-{}-{suffix}",
                std::process::id()
            ))
        })
        .collect();
    for leftover in &leftovers {
        fs::create_dir(leftover)?;
        fs::write(leftover.join("a-dead-runs-file"), "")?;
    }
    let made = scratch("leftover");
    let fresh = match &made {
        Ok(root) => fs::read_dir(&**root)
            .map(Iterator::count)
            .map_err(|error| format!("reading {}: {error}", root.display())),
        Err(error) => Err(format!("{error:#}")),
    };
    drop(made);
    for leftover in &leftovers {
        let _ = fs::remove_dir_all(leftover);
    }
    let entries = fresh.map_err(|error| anyhow!(error))?;
    assert_eq!(entries, 0, "the scratch held a dead run's files");
    Ok(())
}

fn fixture_path() -> Result<PathBuf> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let inherited = std::env::var("PATH").context("PATH is not set")?;
    Ok(PathBuf::from(format!("{}:{inherited}", fixtures.display())))
}

fn tree(root: &Path) -> Result<PathBuf> {
    let tree = root.join("tree");
    fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\", \"C0EXAMPLE02\"]\n",
    )
    .with_context(|| format!("writing {}", tree.join("ctx.toml").display()))?;
    Ok(tree)
}

fn command(tree: &Path, state: &Path) -> Result<Command> {
    ctx(tree, state, &["--json"])
}

/// `ctx` with `global` flags before its command, on `tree`, with only the echo knobs a test sets.
fn ctx(tree: &Path, state: &Path, global: &[&str]) -> Result<Command> {
    let tree = tree.to_str().context("tree path is not valid UTF-8")?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .args(global)
        .args(["--memory", tree])
        .env("CTX_STATE_DIR", state)
        .env("PATH", fixture_path()?);
    echo_env::clear_echo_environment(&mut command);
    Ok(command)
}

fn fetch(tree: &Path, state: &Path, window_end: &str) -> Result<Output> {
    command(tree, state)?
        .args(["fetch", "--window-end", window_end])
        .output()
        .context("running ctx fetch")
}

fn window_id(output: &Output) -> Result<String> {
    let value: Value = serde_json::from_slice(&output.stdout).context("decoding fetch output")?;
    value
        .get("data")
        .and_then(|data| data.get("window"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .context("fetch output includes its completed window")
}

#[test]
fn a_capture_path_is_checked_only_when_a_github_source_is_selected() -> Result<()> {
    use std::io::Write as _;

    let root = scratch("unselected-github-capture")?;
    let tree = tree(&root)?;
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(tree.join("ctx.toml"))?,
        "\n[[sources]]\nid = \"work\"\nkind = \"github\"\nperson_login = \"example-person\""
    )?;
    let request = root.join("echo-request.json");
    let capture = root.join("missing").join("comment-feed.json");
    let with_github = command(&tree, &root.join("state"))?
        .args([
            "fetch",
            "--source",
            "echo",
            "--source",
            "work",
            "--window-end",
            "2026-10-25T18:00:00Z",
        ])
        .env("ECHO_REQUEST_OUT", &request)
        .env("CTX_GITHUB_COMMENT_CAPTURE", &capture)
        .env("CTX_GITHUB_API", "http://127.0.0.1:1")
        .env("CTX_CREDENTIAL_GITHUB_APP", "{}")
        .output()?;
    let stderr = String::from_utf8(with_github.stderr)?;
    assert!(
        !with_github.status.success()
            && stderr.contains("checking the GitHub comment capture directory"),
        "{stderr}"
    );
    assert!(!request.try_exists()?, "echo ran before capture preflight");

    let output = command(&tree, &root.join("state"))?
        .args([
            "fetch",
            "--source",
            "echo",
            "--window-end",
            "2026-10-25T18:00:00Z",
        ])
        .env("ECHO_REQUEST_OUT", &request)
        .env("CTX_GITHUB_COMMENT_CAPTURE", &capture)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(request.is_file(), "the selected source did not run");
    assert!(!capture.try_exists()?);
    window_id(&output)?;
    Ok(())
}

#[test]
fn a_non_github_source_named_github_ignores_the_capture_path() -> Result<()> {
    let root = scratch("echo-named-github")?;
    let tree = tree(&root)?;
    let config = tree.join("ctx.toml");
    let settings = fs::read_to_string(&config)?.replacen("id = \"echo\"", "id = \"github\"", 1);
    fs::write(config, settings)?;
    let request = root.join("echo-request.json");
    let capture = root.join("missing").join("comment-feed.json");
    let output = command(&tree, &root.join("state"))?
        .args([
            "fetch",
            "--source",
            "github",
            "--window-end",
            "2026-10-25T18:00:00Z",
        ])
        .env("ECHO_REQUEST_OUT", &request)
        .env("CTX_GITHUB_COMMENT_CAPTURE", &capture)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(request.is_file(), "the selected echo source did not run");
    assert!(!capture.try_exists()?);
    window_id(&output)?;
    Ok(())
}

/// Waits until `path` exists. A fetch starts `ctx`, loads the tree and starts its source
/// before the source writes anything, and on a loaded machine that takes seconds: two
/// seconds, which this waited once, failed every run under load.
fn wait_for_file(path: &Path) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    while !path.exists() {
        if std::time::Instant::now() > deadline {
            bail!("timed out waiting for {}", path.display());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
fn concurrent_fetch_returns_the_single_flight_error() -> Result<()> {
    let root = scratch("concurrent")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let request = root.join("request.json");
    let resume = root.join("resume");
    let mut first = command(&tree, &state)?;
    // The first fetch holds its lock until the test lets its source go on, so the second one
    // meets it however long either takes to start.
    first
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .env("ECHO_REQUEST_OUT", &request)
        .env("ECHO_WAIT_FOR", &resume);
    let first = first.spawn().context("starting first fetch")?;
    let second =
        wait_for_file(&request).and_then(|()| fetch(&tree, &state, "2026-10-25T18:00:00Z"));
    fs::write(&resume, "")?;
    let first_output = first
        .wait_with_output()
        .context("waiting for first fetch")?;
    let second = second?;
    remove_scratch(&root)?;

    assert!(first_output.status.success());
    assert_eq!(second.status.code(), Some(2));
    // The answer says only that the fetch failed; standard error says why.
    let value: Value = serde_json::from_slice(&second.stdout)?;
    let message = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .context("second fetch reports an error")?;
    assert_eq!(message, "the fetch failed; its standard error says why");
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(stderr.contains("fetch already running"), "{stderr}");
    Ok(())
}

#[test]
fn fetch_windows_are_unique_and_each_moves_the_cursor() -> Result<()> {
    let root = scratch("unique-window")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let first = fetch(&tree, &state, "2026-10-25T18:00:00Z")?;
    let second = fetch(&tree, &state, "2026-10-25T19:00:00Z")?;
    let first_id = window_id(&first)?;
    let second_id = window_id(&second)?;
    let windows = state.join("example/windows");
    let completed = fs::read_dir(&windows)
        .with_context(|| format!("reading {}", windows.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    let cursors: Value = serde_json::from_slice(
        &fs::read(state.join("example/cursors.json")).context("reading written cursors")?,
    )?;
    remove_scratch(&root)?;

    assert_eq!(first.status.code(), Some(0));
    assert_eq!(second.status.code(), Some(0));
    assert_ne!(first_id, second_id);
    assert!(first_id.starts_with("20261025T180000Z-"));
    assert!(second_id.starts_with("20261025T190000Z-"));
    assert_eq!(completed.len(), 2);
    let stream = cursors
        .get("sources")
        .and_then(|sources| sources.get("echo"))
        .and_then(|source| source.get("C0EXAMPLE01"))
        .context("the echo stream has a stored cursor")?;
    assert_eq!(
        stream.get("cursor").and_then(Value::as_str),
        Some("2026-10-25T19:00:00Z")
    );
    assert_eq!(
        stream.get("window").and_then(Value::as_str),
        Some(second_id.as_str())
    );
    Ok(())
}

#[test]
fn data_dir_holds_windows_cursors_and_marker() -> Result<()> {
    let root = scratch("data-dir")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let data = root.join("data");
    let fetched = command(&tree, &state)?
        .env("CTX_DATA_DIR", &data)
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()
        .context("fetching into a shared data directory")?;
    let window = window_id(&fetched)?;
    let advanced = command(&tree, &state)?
        .env("CTX_DATA_DIR", &data)
        .args(["marker", "advance", &window])
        .output()
        .context("advancing the marker in a shared data directory")?;
    let layout = [
        (data.join(format!("windows/{window}/manifest.json")), true),
        (data.join("cursors.json"), true),
        (data.join("marker.json"), true),
        (data.join("fetch-index/index.sqlite3"), true),
        (state.join("example/fetch-index.sqlite3"), true),
        (state.join("example/store.sqlite3"), false),
        (state.join("example/windows"), false),
        (state.join("example/cursors.json"), false),
        (state.join("example/marker.json"), false),
    ]
    .map(|(path, expected)| (path.exists(), expected, path));
    remove_scratch(&root)?;

    assert_eq!(fetched.status.code(), Some(0));
    assert_eq!(advanced.status.code(), Some(0));
    for (found, expected, path) in &layout {
        assert_eq!(found, expected, "{} exists", path.display());
    }
    Ok(())
}

/// A fetch into the shared data directory `data`, from the state directory `state`, with the
/// echo knobs `knobs`.
fn shared_fetch(
    tree: &Path,
    state: &Path,
    data: &Path,
    window_end: &str,
    knobs: &[(&str, &str)],
) -> Result<Output> {
    let output = command(tree, state)?
        .env("CTX_DATA_DIR", data)
        .envs(knobs.iter().copied())
        .args(["fetch", "--window-end", window_end])
        .output()
        .context("running ctx fetch")?;
    if !output.status.success() {
        bail!(
            "ctx fetch exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(output)
}

/// The lines of a fetch's standard error that start with `ctx fetch: `.
fn fetch_lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("ctx fetch: "))
        .map(str::to_owned)
        .collect()
}

/// Whether `line` is the fetch's timing line: each phase in seconds, to one decimal.
fn is_timing(line: &str) -> bool {
    let Some(phases) = line.strip_prefix("ctx fetch: timing: ") else {
        return false;
    };
    let names = ["index", "sources", "publish", "total"];
    let parts = phases.split(", ").collect::<Vec<_>>();
    parts.len() == names.len()
        && parts.iter().zip(names).all(|(part, name)| {
            part.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix(' '))
                .and_then(|rest| rest.strip_suffix(" s"))
                .and_then(|seconds| seconds.split_once('.'))
                .is_some_and(|(whole, tenths)| {
                    !whole.is_empty()
                        && whole.bytes().all(|byte| byte.is_ascii_digit())
                        && tenths.len() == 1
                        && tenths.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
}

/// The warnings of `window`'s manifest in the data directory `data`.
fn manifest_warnings(data: &Path, window: &str) -> Result<Vec<String>> {
    let manifest: Value = serde_json::from_slice(
        &fs::read(data.join(format!("windows/{window}/manifest.json")))
            .context("reading the window manifest")?,
    )?;
    Ok(manifest
        .get("warnings")
        .and_then(Value::as_array)
        .context("the manifest lists its warnings")?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect())
}

/// Every fetch job execution starts with an empty state directory. The fetch reads the index
/// the last one kept on the share, rather than every window, and keeps it again, saying which
/// it did and how long each phase took.
#[test]
fn a_second_fetch_keeps_the_index_and_catches_up_nothing() -> Result<()> {
    let root = scratch("index-kept")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    let first = shared_fetch(
        &tree,
        &root.join("first"),
        &data,
        "2026-10-25T18:00:00Z",
        &[],
    )?;
    let kept = data.join("fetch-index/index.sqlite3").is_file();
    let second = shared_fetch(
        &tree,
        &root.join("second"),
        &data,
        "2026-10-25T19:00:00Z",
        &[],
    )?;
    remove_scratch(&root)?;
    let (first, second) = (fetch_lines(&first), fetch_lines(&second));

    let phase = |lines: &[String], prefix: &str| {
        lines
            .iter()
            .position(|line| line.starts_with(prefix))
            .unwrap_or(usize::MAX)
    };
    assert!(
        first
            .iter()
            .any(|line| line == "ctx fetch: index: rebuilt (no kept index), 0 window(s) caught up"),
        "{first:?}"
    );
    assert!(kept, "the first fetch kept no index on the share");
    assert!(
        second
            .iter()
            .any(|line| line.starts_with("ctx fetch: index: kept, ")
                && line.ends_with(" bytes, 0 window(s) caught up")),
        "{second:?}"
    );
    for lines in [&first, &second] {
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("ctx fetch: index kept: ")
                    && line.ends_with(" bytes")),
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|line| is_timing(line)).count(),
            1,
            "{lines:?}"
        );
        assert!(
            phase(lines, "ctx fetch: index: ") < phase(lines, "ctx fetch: index kept: ")
                && phase(lines, "ctx fetch: index kept: ") < phase(lines, "ctx fetch: timing: ")
                && lines.last().is_some_and(|line| is_timing(line)),
            "the lines are out of order: {lines:?}"
        );
    }
    Ok(())
}

#[test]
fn the_fetch_names_how_long_each_part_of_index_and_publish_took() -> Result<()> {
    let root = scratch("phase-parts")?;
    let tree = tree(&root)?;
    let output = shared_fetch(
        &tree,
        &root.join("state"),
        &root.join("data"),
        "2026-10-25T18:00:00Z",
        &[],
    )?;
    remove_scratch(&root)?;
    let lines = fetch_lines(&output);
    let parse = |prefix: &str, names: &[&str]| -> Result<Vec<f64>> {
        let matching: Vec<_> = lines
            .iter()
            .filter_map(|line| line.strip_prefix(prefix))
            .collect();
        assert_eq!(matching.len(), 1, "{prefix}: {lines:?}");
        let parts: Vec<_> = matching
            .first()
            .context("missing timing line")?
            .split(", ")
            .collect();
        assert_eq!(parts.len(), names.len(), "{prefix}: {parts:?}");
        parts
            .iter()
            .zip(names)
            .map(|(part, name)| {
                let number = part
                    .strip_prefix(&format!("{name} "))
                    .and_then(|part| part.strip_suffix(" s"))
                    .context("missing phase name or seconds")?;
                let (whole, tenth) = number.split_once('.').context("missing decimal")?;
                assert!(!whole.is_empty() && whole.bytes().all(|b| b.is_ascii_digit()));
                assert_eq!(tenth.len(), 1);
                Ok(number.parse()?)
            })
            .collect()
    };
    let index = parse("ctx fetch: index timing: ", &["copy", "catch-up"])?;
    let publish = parse(
        "ctx fetch: publish timing: ",
        &[
            "window", "previous", "delta", "complete", "index", "cursors", "keep",
        ],
    )?;
    let total = parse(
        "ctx fetch: timing: ",
        &["index", "sources", "publish", "total"],
    )?;
    let rounding = |parts: &[f64]| parts.iter().map(|_| 0.05).sum::<f64>() + 0.05;
    assert!(
        index.iter().sum::<f64>()
            <= total.first().context("missing index")? + rounding(&index) + f64::EPSILON
    );
    assert!(
        publish.iter().sum::<f64>()
            <= total.get(2).context("missing publish")? + rounding(&publish) + f64::EPSILON
    );
    let index_line = lines
        .iter()
        .position(|line| line.starts_with("ctx fetch: index: "))
        .context("missing index line")?;
    let index_timing = lines
        .iter()
        .position(|line| line.starts_with("ctx fetch: index timing: "))
        .context("missing index timing")?;
    assert_eq!(index_timing, index_line + 1);
    let mut last = lines.iter().rev();
    assert!(is_timing(last.next().context("missing total timing")?));
    assert!(last
        .next()
        .context("missing publish timing")?
        .starts_with("ctx fetch: publish timing: "));
    Ok(())
}

/// Each source says how long it ran, in a line of its own once it ends and before the fetch's
/// timing line, so the slow source of a slow run is read from the log rather than estimated.
#[test]
fn each_source_says_how_long_it_ran() -> Result<()> {
    let root = scratch("source-timing")?;
    let tree = root.join("tree");
    fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n\n[[sources]]\nid = \"second\"\nkind = \"echo\"\nscheme = \"second\"\nstreams = [\"C0EXAMPLE02\"]\n",
    )?;
    let output = command(&tree, &root.join("state"))?
        .env("ECHO_SLEEP", "1")
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()
        .context("running ctx fetch")?;
    remove_scratch(&root)?;
    let lines = fetch_lines(&output);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let timed = lines
        .iter()
        .enumerate()
        .filter_map(|(at, line)| {
            let (source, seconds) = line.strip_prefix("ctx fetch: source ")?.split_once(": ")?;
            let seconds = seconds.strip_suffix(" s")?;
            let (_, tenths) = seconds.split_once('.')?;
            (tenths.len() == 1).then_some(())?;
            Some((at, source.to_owned(), seconds.parse::<f64>().ok()?))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        timed
            .iter()
            .map(|(_, source, _)| source.as_str())
            .collect::<Vec<_>>(),
        ["echo", "second"],
        "{lines:?}"
    );
    for (at, source, seconds) in &timed {
        assert!(
            *seconds >= 1.0,
            "{source} slept a second but says {seconds} s"
        );
        assert!(
            lines
                .iter()
                .position(|line| line.starts_with("ctx fetch: timing: "))
                .is_some_and(|timing| *at < timing),
            "{lines:?}"
        );
    }
    Ok(())
}

/// A kept index can lack a window: the write-back after it failed, or a run before it kept an
/// older copy. The next fetch reads that window before its sources run, so a message the window
/// delivered is not new when a source sends it again.
#[test]
fn a_kept_index_that_lacks_a_window_catches_it_up_and_still_dedupes() -> Result<()> {
    let root = scratch("index-lacks-window")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    let kept = data.join("fetch-index/index.sqlite3");
    let snapshot = root.join("snapshot.sqlite3");
    shared_fetch(
        &tree,
        &root.join("first"),
        &data,
        "2026-10-25T18:00:00Z",
        &[("ECHO_VERSION", "v1")],
    )?;
    fs::copy(&kept, &snapshot).context("copying the first kept index")?;
    shared_fetch(
        &tree,
        &root.join("second"),
        &data,
        "2026-10-25T19:00:00Z",
        &[("ECHO_VERSION", "v2")],
    )?;
    fs::copy(&snapshot, &kept).context("restoring the first kept index")?;
    let third = shared_fetch(
        &tree,
        &root.join("third"),
        &data,
        "2026-10-25T20:00:00Z",
        &[("ECHO_VERSION", "v2")],
    )?;
    let window = window_id(&third)?;
    let warnings = manifest_warnings(&data, &window)?;
    let lines = fetch_lines(&third);
    remove_scratch(&root)?;

    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("ctx fetch: index: kept, ")
                && line.ends_with(" bytes, 1 window(s) caught up")),
        "{lines:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("were delivered again unchanged")),
        "the window the kept index lacked did not count as delivered: {warnings:?}"
    );
    Ok(())
}

#[test]
fn a_hand_removed_record_is_delivered_on_the_next_fetch() -> Result<()> {
    let root = scratch("index-hand-removal")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    let first = shared_fetch(
        &tree,
        &root.join("first"),
        &data,
        "2026-10-25T18:00:00Z",
        &[],
    )?;
    let first_id = window_id(&first)?;
    let path = data.join("windows").join(&first_id).join("records.jsonl");
    let records = fs::read_to_string(&path)?;
    let kept = records
        .lines()
        .find(|line| line.contains("echo:C0EXAMPLE01/record"))
        .context("missing kept record")?;
    assert!(records.contains("echo:C0EXAMPLE02/record"));
    fs::write(&path, format!("{kept}\n"))?;
    let second = shared_fetch(
        &tree,
        &root.join("second"),
        &data,
        "2026-10-25T19:00:00Z",
        &[],
    )?;
    let second_id = window_id(&second)?;
    let delivered = fs::read_to_string(data.join("windows").join(second_id).join("records.jsonl"))?;
    let lines = fetch_lines(&second);
    remove_scratch(&root)?;
    assert!(delivered.contains("echo:C0EXAMPLE02/record"), "{delivered}");
    assert!(
        !delivered.contains("echo:C0EXAMPLE01/record"),
        "{delivered}"
    );
    assert!(
        lines.iter().any(|line| line
            == &format!(
                "ctx fetch: index: rebuilt (indexed window {first_id} changed), 1 window(s) read"
            )),
        "{lines:?}"
    );
    Ok(())
}

/// Removing a window rebuilds at catch-up. Rewriting its records or changing their mode rebuilds
/// when the source sends a message that window delivered, and the log names the window.
#[test]
fn a_removed_or_changed_indexed_window_makes_the_next_fetch_say_it_rebuilt() -> Result<()> {
    let root = scratch("index-window-changed")?;
    let tree = tree(&root)?;
    let mut said = Vec::new();
    for case in ["untouched", "removed", "rewritten", "chmod"] {
        let data = root.join(case).join("data");
        let first = shared_fetch(
            &tree,
            &root.join(case).join("first"),
            &data,
            "2026-10-25T18:00:00Z",
            &[],
        )?;
        let id = window_id(&first)?;
        let window = data.join("windows").join(&id);
        let records = window.join("records.jsonl");
        match case {
            "removed" => fs::remove_dir_all(&window)?,
            "rewritten" => {
                let text = fs::read_to_string(&records)?;
                let kept = text.lines().next().context("the window holds no record")?;
                assert!(
                    text.lines().count() > 1,
                    "the window holds one record: {text}"
                );
                fs::write(&records, format!("{kept}\n"))?;
            }
            "chmod" => {
                // The change time moves only when the file system's clock ticks: every few
                // milliseconds on Linux, every second on some file systems.
                use std::os::unix::fs::MetadataExt as _;
                let changed = |metadata: &fs::Metadata| (metadata.ctime(), metadata.ctime_nsec());
                let before = changed(&fs::metadata(&records)?);
                let mut tries = 0;
                while changed(&fs::metadata(&records)?) == before {
                    if tries == 300 {
                        bail!(
                            "a chmod did not move the change time of {}",
                            records.display()
                        );
                    }
                    tries += 1;
                    thread::sleep(Duration::from_millis(10));
                    fs::set_permissions(&records, fs::metadata(&records)?.permissions())?;
                }
            }
            _ => {}
        }
        let second = shared_fetch(
            &tree,
            &root.join(case).join("second"),
            &data,
            "2026-10-25T19:00:00Z",
            &[],
        )?;
        let line = fetch_lines(&second)
            .into_iter()
            .find(|line| match case {
                "rewritten" | "chmod" => {
                    line.starts_with("ctx fetch: index: rebuilt (indexed window ")
                }
                _ => line.starts_with("ctx fetch: index: "),
            })
            .unwrap_or_default();
        said.push((case, id, line));
    }
    remove_scratch(&root)?;

    let rebuilt = "ctx fetch: index: rebuilt (indexed window removed or changed)";
    for (case, id, line) in &said {
        let expected = match *case {
            "untouched" => {
                line.starts_with("ctx fetch: index: kept, ")
                    && line.ends_with(" bytes, 0 window(s) caught up")
            }
            "removed" => *line == format!("{rebuilt}, 0 window(s) caught up"),
            _ => {
                *line
                    == format!(
                        "ctx fetch: index: rebuilt (indexed window {id} changed), 1 window(s) read"
                    )
            }
        };
        assert!(expected, "{case}: {line}");
    }
    Ok(())
}

#[test]
fn a_failed_index_write_back_still_publishes_and_a_fresh_fetch_catches_up() -> Result<()> {
    let root = scratch("index-write-failed")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    let kept = data.join("fetch-index/index.sqlite3");
    fs::create_dir_all(&kept)?;
    let fetched = shared_fetch(
        &tree,
        &root.join("first"),
        &data,
        "2026-10-25T18:00:00Z",
        &[("ECHO_VERSION", "v1")],
    )?;
    let published = window_id(&fetched)?;
    for file in ["manifest.json", "records.jsonl", "rendered.md"] {
        assert!(data.join("windows").join(&published).join(file).is_file());
    }
    let cursors: Value = serde_json::from_slice(&fs::read(data.join("cursors.json"))?)?;
    for stream in ["C0EXAMPLE01", "C0EXAMPLE02"] {
        let cursor = cursors
            .get("sources")
            .and_then(|sources| sources.get("echo"))
            .and_then(|source| source.get(stream))
            .context("the successful stream has a cursor")?;
        assert_eq!(
            cursor.get("cursor").and_then(Value::as_str),
            Some("2026-10-25T18:00:00Z")
        );
        assert_eq!(
            cursor.get("window").and_then(Value::as_str),
            Some(published.as_str())
        );
    }
    let lines = fetch_lines(&fetched);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("ctx fetch: index not kept: "))
            .count(),
        1,
        "{lines:?}"
    );
    let left = fs::read_dir(data.join("fetch-index"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(left, vec![std::ffi::OsString::from("index.sqlite3")]);
    fs::remove_dir(&kept)?;
    let fresh = shared_fetch(
        &tree,
        &root.join("fresh"),
        &data,
        "2026-10-25T19:00:00Z",
        &[("ECHO_VERSION", "v1")],
    )?;
    let warnings = manifest_warnings(&data, &window_id(&fresh)?)?;
    assert!(
        fetch_lines(&fresh)
            .iter()
            .any(|line| line.ends_with("1 window(s) caught up")),
        "{:?}",
        fetch_lines(&fresh)
    );
    assert!(warnings
        .iter()
        .any(|warning| warning.contains("were delivered again unchanged")));
    assert!(kept.is_file());
    remove_scratch(&root)?;
    Ok(())
}

/// A `lag.json` this build cannot read costs the lag readings, not the fetch: the fetch says so
/// in one line, publishes its window, and writes the file again from this window on.
#[test]
fn an_unreadable_lag_file_is_said_in_one_line_and_written_again() -> Result<()> {
    let root = scratch("lag-unreadable")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    fs::create_dir_all(&data)?;
    fs::write(data.join("lag.json"), "{not json")?;
    let fetched = shared_fetch(
        &tree,
        &root.join("state"),
        &data,
        "2026-10-25T18:00:00Z",
        &[],
    )?;
    let lines = fetch_lines(&fetched);
    let written: Value = serde_json::from_slice(&fs::read(data.join("lag.json"))?)?;
    remove_scratch(&root)?;

    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("ctx fetch: lag unreadable: "))
            .count(),
        1,
        "{lines:?}"
    );
    assert_eq!(
        written,
        serde_json::json!({"version": 1, "sources": {"echo": {
            "C0EXAMPLE01": "2026-10-25T18:00:00Z",
            "C0EXAMPLE02": "2026-10-25T18:00:00Z",
        }}})
    );
    Ok(())
}

/// A `lag.json` the fetch cannot write fails nothing: the window is published and the fetch
/// says in one line that the lag was not kept.
#[test]
fn a_lag_file_that_cannot_be_written_fails_nothing() -> Result<()> {
    let root = scratch("lag-unwritable")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    fs::create_dir_all(data.join("lag.json"))?;
    let fetched = shared_fetch(
        &tree,
        &root.join("state"),
        &data,
        "2026-10-25T18:00:00Z",
        &[],
    )?;
    let published = window_id(&fetched)?;
    let complete = data
        .join("windows")
        .join(&published)
        .join("manifest.json")
        .is_file();
    let lines = fetch_lines(&fetched);
    remove_scratch(&root)?;

    assert!(complete, "the window was not published");
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("ctx fetch: lag not kept: "))
            .count(),
        1,
        "{lines:?}"
    );
    Ok(())
}

/// The lag lines of a fetch's standard error.
fn lag_lines(output: &Output) -> Vec<String> {
    fetch_lines(output)
        .into_iter()
        .filter(|line| line.starts_with("ctx fetch: lag: "))
        .collect()
}

/// A source whose stream fails, or which fails as a whole, still prints its line, and the line
/// grows from the last window in which the stream read to its end: a failure holds a stream
/// back as a stop does. One fetch reads both streams; the next fails one of them; the third
/// fails the source before it says hello, so the run vouches for no stream list and its line
/// names no stream, though its configuration names both.
#[test]
fn a_failing_source_says_how_far_behind_it_falls() -> Result<()> {
    let root = scratch("lag-failing")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let mut lines = Vec::new();
    for (window_end, knob) in [
        ("2026-10-25T18:00:00Z", None),
        (
            "2026-10-25T19:00:00Z",
            Some(("ECHO_FAIL_STREAM", "C0EXAMPLE02")),
        ),
        ("2026-10-25T21:00:00Z", Some(("ECHO_EXIT", "1"))),
    ] {
        let output = command(&tree, &state)?
            .envs(knob)
            .args(["fetch", "--window-end", window_end])
            .output()
            .context("running ctx fetch")?;
        lines.push(lag_lines(&output));
    }
    remove_scratch(&root)?;

    assert_eq!(
        lines,
        [
            vec!["ctx fetch: lag: source echo 0 s (stream C0EXAMPLE01)".to_owned()],
            vec!["ctx fetch: lag: source echo 3600 s (stream C0EXAMPLE02)".to_owned()],
            vec!["ctx fetch: lag: source echo 10800 s (stream unlisted)".to_owned()],
        ]
    );
    Ok(())
}

/// A hello that lists its streams vouches for them even when it also says `unlisted`: the list
/// wins over a flag that contradicts it, so the lag the run shows is not hidden. The echo source
/// ends C0EXAMPLE02 stopped in each run, so its lag grows from the first run's window end.
#[test]
fn a_hello_that_lists_its_streams_vouches_for_them_though_it_says_unlisted() -> Result<()> {
    let root = scratch("lag-unlisted-listed")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let mut lines = Vec::new();
    for window_end in ["2026-10-25T18:00:00Z", "2026-10-25T21:00:00Z"] {
        let output = command(&tree, &state)?
            .env("ECHO_HELLO_UNLISTED", "1")
            .env("ECHO_STOP_STREAM", "C0EXAMPLE02")
            .args(["fetch", "--window-end", window_end])
            .output()
            .context("running ctx fetch")?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        lines.push(lag_lines(&output));
    }
    remove_scratch(&root)?;

    assert_eq!(
        lines,
        [
            vec!["ctx fetch: lag: source echo 0 s (stream C0EXAMPLE01)".to_owned()],
            vec!["ctx fetch: lag: source echo 10800 s (stream C0EXAMPLE02)".to_owned()],
        ]
    );
    Ok(())
}

/// A fetch that publishes no window prints no lag line and leaves `lag.json` as the last
/// published window left it: the lag counts only windows the ingest can read. The second
/// fetch stops at publishing, because a window of its own id appears while its source runs.
#[test]
fn a_fetch_that_publishes_no_window_says_no_lag_and_keeps_the_lag_file() -> Result<()> {
    let root = scratch("lag-unpublished")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    shared_fetch(
        &tree,
        &root.join("first"),
        &data,
        "2026-10-25T18:00:00Z",
        &[],
    )?;
    let kept = fs::read(data.join("lag.json"))?;
    let request = root.join("request.json");
    let go = root.join("go");
    let fetch = command(&tree, &root.join("second"))?
        .env("CTX_DATA_DIR", &data)
        .env("ECHO_REQUEST_OUT", &request)
        .env("ECHO_WAIT_FOR", &go)
        .args(["fetch", "--window-end", "2026-10-25T22:00:00Z"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("starting ctx fetch")?;
    wait_for_file(&request)?;
    let windows = data.join("windows");
    let staged = fs::read_dir(&windows)?
        .filter_map(Result::ok)
        .find_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_prefix(".tmp-").map(str::to_owned)
        })
        .context("the fetch staged a window")?;
    fs::create_dir(windows.join(&staged))?;
    fs::write(&go, "")?;
    let output = fetch.wait_with_output().context("waiting for ctx fetch")?;
    let after = fs::read(data.join("lag.json"))?;
    remove_scratch(&root)?;

    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(output.status.code(), Some(0), "{said}");
    assert!(said.contains("already exists"), "{said}");
    assert_eq!(
        String::from_utf8_lossy(&after),
        String::from_utf8_lossy(&kept),
        "lag.json moved with no window published"
    );
    assert_eq!(lag_lines(&output), Vec::<String>::new(), "{said}");
    Ok(())
}

#[test]
fn a_damaged_kept_index_is_rebuilt() -> Result<()> {
    let root = scratch("index-damaged")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    shared_fetch(
        &tree,
        &root.join("first"),
        &data,
        "2026-10-25T18:00:00Z",
        &[],
    )?;
    fs::write(
        data.join("fetch-index/index.sqlite3"),
        b"these bytes are no SQLite database ".repeat(128),
    )?;
    let second = shared_fetch(
        &tree,
        &root.join("second"),
        &data,
        "2026-10-25T19:00:00Z",
        &[],
    )?;
    let window = window_id(&second)?;
    let warnings = manifest_warnings(&data, &window)?;
    let lines = fetch_lines(&second);
    remove_scratch(&root)?;

    assert!(
        lines.iter().any(|line| line
            .starts_with("ctx fetch: index: rebuilt (kept index unreadable")
            && line.ends_with("), 1 window(s) caught up")),
        "{lines:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("were delivered again unchanged")),
        "the rebuilt index forgot what the first window delivered: {warnings:?}"
    );
    Ok(())
}

#[test]
fn an_interrupted_fetch_leaves_a_staged_window_and_no_cursor() -> Result<()> {
    let root = scratch("staged-window")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let request = root.join("request.json");
    let mut fetch = command(&tree, &state)?;
    fetch
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .env("ECHO_REQUEST_OUT", &request)
        // Long enough that the test stops the fetch while it is staged, however slow the
        // machine; the kernel kills the source when the fetch dies, and its `sleep` runs out.
        .env("ECHO_SLEEP", "60");
    let mut fetch = fetch.spawn().context("starting fetch")?;
    wait_for_file(&request)?;
    fetch.kill().context("stopping staged fetch")?;
    let _ = fetch.wait().context("waiting for staged fetch")?;

    let pending = command(&tree, &state)?
        .arg("pending")
        .output()
        .context("listing pending windows")?;
    let windows = state.join("example/windows");
    let entries = fs::read_dir(&windows)
        .with_context(|| format!("reading {}", windows.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    let cursors = state.join("example/cursors.json").exists();
    remove_scratch(&root)?;

    assert!(entries.iter().any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp-20261025T180000Z-")
    }));
    assert!(!cursors, "an interrupted fetch moves no cursor");
    assert_eq!(pending.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&pending.stdout)?;
    assert_eq!(
        value
            .get("data")
            .and_then(|data| data.get("windows"))
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0),
        "a staged window is not pending"
    );
    Ok(())
}

#[test]
fn fetch_advances_ok_streams_only() -> Result<()> {
    let root = scratch("cursors")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let mut failing = command(&tree, &state)?;
    failing
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .env("ECHO_FAIL_STREAM", "C0EXAMPLE02");
    let fetched = failing.output().context("fetching with a failed stream")?;
    let window = window_id(&fetched)?;
    let cursors: Value = serde_json::from_slice(
        &fs::read(state.join("example/cursors.json")).context("reading written cursors")?,
    )?;
    let shown = command(&tree, &state)?
        .args(["cursor", "show"])
        .output()
        .context("showing cursors")?;
    remove_scratch(&root)?;

    assert_eq!(fetched.status.code(), Some(1));
    let streams = cursors
        .get("sources")
        .and_then(|sources| sources.get("echo"))
        .context("the echo source has stored cursors")?;
    assert_eq!(
        streams
            .get("C0EXAMPLE01")
            .and_then(|stream| stream.get("cursor"))
            .and_then(Value::as_str),
        Some("2026-10-25T18:00:00Z")
    );
    assert_eq!(
        streams
            .get("C0EXAMPLE01")
            .and_then(|stream| stream.get("window"))
            .and_then(Value::as_str),
        Some(window.as_str())
    );
    assert!(
        streams.get("C0EXAMPLE02").is_none(),
        "a failed stream holds its own cursor"
    );
    assert_eq!(shown.status.code(), Some(0));
    let fetched: Value = serde_json::from_slice(&fetched.stdout)?;
    let advanced = fetched
        .get("data")
        .and_then(|data| data.get("cursors"))
        .and_then(|cursors| cursors.get("advanced"))
        .and_then(Value::as_array)
        .context("fetch reports the cursors it moved")?;
    assert_eq!(advanced.len(), 1);
    assert_eq!(
        advanced
            .first()
            .and_then(|stream| stream.get("stream"))
            .and_then(Value::as_str),
        Some("C0EXAMPLE01")
    );
    Ok(())
}

/// The `backfill_hours` the source was asked for in a fetch ending at `window_end`.
fn requested_backfill(
    tree: &Path,
    state: &Path,
    window_end: &str,
    environment: &[(&str, &str)],
) -> Result<u64> {
    let request = state
        .parent()
        .context("the state directory has a parent")?
        .join(format!("request-{window_end}.json"));
    let mut fetch = command(tree, state)?;
    fetch
        .args(["fetch", "--window-end", window_end])
        .env("ECHO_REQUEST_OUT", &request);
    for (name, value) in environment {
        fetch.env(name, value);
    }
    fetch.output().context("running ctx fetch")?;
    let request: Value = serde_json::from_slice(
        &fs::read(&request).with_context(|| format!("reading {}", request.display()))?,
    )?;
    request
        .get("backfill_hours")
        .and_then(Value::as_u64)
        .context("the request names its backfill hours")
}

#[test]
fn a_stream_whose_first_read_failed_reads_its_next_backfill_from_where_that_began() -> Result<()> {
    let root = scratch("backfill-failed-stream")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    // C0EXAMPLE02 has no cursor, so it reads the backfill window, from 2026-10-24T18:00:00Z;
    // it fails, so nothing of that read is stored.
    let first = requested_backfill(
        &tree,
        &state,
        "2026-10-25T18:00:00Z",
        &[("ECHO_FAIL_STREAM", "C0EXAMPLE02")],
    )?;
    // Three hours later, a window of the configured length would start at 21:00 and step over
    // the three hours before it; the backfill reaches back to 18:00 the day before.
    let second = requested_backfill(&tree, &state, "2026-10-25T21:00:00Z", &[])?;
    // That read was stored, so the next fetch reads the configured window again.
    let third = requested_backfill(&tree, &state, "2026-10-25T22:00:00Z", &[])?;
    remove_scratch(&root)?;

    assert_eq!((first, second, third), (24, 27, 24));
    Ok(())
}

#[test]
fn a_backfill_reaches_back_to_the_first_read_that_was_not_stored() -> Result<()> {
    let root = scratch("backfill-repeated-failure")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let failing = [("ECHO_FAIL_STREAM", "C0EXAMPLE02")];
    let first = requested_backfill(&tree, &state, "2026-10-25T18:00:00Z", &failing)?;
    let second = requested_backfill(&tree, &state, "2026-10-25T19:00:00Z", &failing)?;
    // Half an hour more than a whole hour: the window reaches back past that start rather than
    // short of it.
    let third = requested_backfill(&tree, &state, "2026-10-25T20:30:00Z", &[])?;
    remove_scratch(&root)?;

    assert_eq!((first, second, third), (24, 25, 27));
    Ok(())
}

#[test]
fn a_source_that_failed_before_naming_its_streams_reads_its_next_backfill_from_where_it_began(
) -> Result<()> {
    let root = scratch("backfill-no-hello")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    requested_backfill(
        &tree,
        &state,
        "2026-10-25T18:00:00Z",
        &[("ECHO_NO_HELLO", "1")],
    )?;
    let second = requested_backfill(&tree, &state, "2026-10-25T20:00:00Z", &[])?;
    remove_scratch(&root)?;

    assert_eq!(second, 26);
    Ok(())
}

#[test]
fn the_fetch_after_an_interrupted_one_reads_its_backfill_from_where_that_began() -> Result<()> {
    let root = scratch("backfill-interrupted")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let request = root.join("interrupted-request.json");
    let mut interrupted = command(&tree, &state)?;
    interrupted
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .env("ECHO_REQUEST_OUT", &request)
        .env("ECHO_SLEEP", "60");
    let mut interrupted = interrupted.spawn().context("starting fetch")?;
    wait_for_file(&request)?;
    interrupted.kill().context("stopping the fetch")?;
    let _ = interrupted
        .wait()
        .context("waiting for the stopped fetch")?;
    let next = requested_backfill(&tree, &state, "2026-10-25T19:00:00Z", &[])?;
    remove_scratch(&root)?;

    assert_eq!(next, 25);
    Ok(())
}

#[test]
fn a_failed_stream_that_has_a_cursor_leaves_the_backfill_alone() -> Result<()> {
    let root = scratch("backfill-cursor-failure")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    requested_backfill(&tree, &state, "2026-10-25T18:00:00Z", &[])?;
    // C0EXAMPLE02 holds its cursor, so the next fetch reads on from it, not from the backfill.
    requested_backfill(
        &tree,
        &state,
        "2026-10-25T19:00:00Z",
        &[("ECHO_FAIL_STREAM", "C0EXAMPLE02")],
    )?;
    let third = requested_backfill(&tree, &state, "2026-10-25T21:00:00Z", &[])?;
    remove_scratch(&root)?;

    assert_eq!(third, 24);
    Ok(())
}

#[test]
fn a_source_removed_and_added_back_reads_from_its_unstored_start() -> Result<()> {
    let root = scratch("backfill-removed-source")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let configured = fs::read_to_string(tree.join("ctx.toml"))?;
    requested_backfill(
        &tree,
        &state,
        "2026-10-25T18:00:00Z",
        &[("ECHO_FAIL_STREAM", "C0EXAMPLE02")],
    )?;
    // The source is out of the configuration for one fetch. Its cursors stay in `cursors.json`,
    // and so does its backfill start.
    fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"other\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n",
    )?;
    fetch(&tree, &state, "2026-10-25T19:00:00Z")?;
    fs::write(tree.join("ctx.toml"), configured)?;
    let back = requested_backfill(&tree, &state, "2026-10-25T21:00:00Z", &[])?;
    remove_scratch(&root)?;

    assert_eq!(back, 27);
    Ok(())
}

/// The warnings of the window a fetch ending at `window_end` completed.
fn window_warnings(tree: &Path, state: &Path, window_end: &str) -> Result<Vec<String>> {
    let fetched = fetch(tree, state, window_end)?;
    let window = window_id(&fetched)?;
    let manifest: Value = serde_json::from_slice(
        &fs::read(state.join(format!("example/windows/{window}/manifest.json")))
            .context("reading the window manifest")?,
    )?;
    Ok(manifest
        .get("warnings")
        .and_then(Value::as_array)
        .context("the manifest lists its warnings")?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect())
}

#[test]
fn a_widened_backfill_is_named_in_the_window() -> Result<()> {
    let root = scratch("backfill-warning")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    requested_backfill(
        &tree,
        &state,
        "2026-10-25T18:00:00Z",
        &[("ECHO_FAIL_STREAM", "C0EXAMPLE02")],
    )?;
    let warnings = window_warnings(&tree, &state, "2026-10-25T21:00:00Z")?;
    remove_scratch(&root)?;

    assert!(
        warnings.iter().any(|warning| {
            warning.starts_with("source echo:") && warning.contains("2026-10-24T18:00:00Z")
        }),
        "{warnings:?}"
    );
    Ok(())
}

#[test]
fn a_source_whose_streams_all_have_cursors_names_no_backfill_in_its_window() -> Result<()> {
    let root = scratch("backfill-no-warning")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    fetch(&tree, &state, "2026-10-25T12:00:00Z")?;
    // The source fails before it names its streams, but every stream it has holds a cursor, so
    // no stream read the backfill.
    requested_backfill(
        &tree,
        &state,
        "2026-10-25T18:00:00Z",
        &[("ECHO_NO_HELLO", "1")],
    )?;
    let warnings = window_warnings(&tree, &state, "2026-10-25T21:00:00Z")?;
    remove_scratch(&root)?;

    assert!(
        !warnings.iter().any(|warning| warning.contains("backfill")),
        "{warnings:?}"
    );
    Ok(())
}

#[test]
fn a_backfill_file_this_build_cannot_read_stops_the_fetch_before_it_stages_a_window() -> Result<()>
{
    let root = scratch("backfill-unreadable")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    fs::create_dir_all(state.join("example"))?;
    fs::write(
        state.join("example/backfill.json"),
        r#"{"version":2,"sources":{}}"#,
    )?;
    let fetched = fetch(&tree, &state, "2026-10-25T18:00:00Z")?;
    let windows = state.join("example/windows");
    let staged = windows.exists() && fs::read_dir(&windows)?.next().is_some();
    remove_scratch(&root)?;

    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&fetched.stdout),
        String::from_utf8_lossy(&fetched.stderr)
    );
    assert_ne!(fetched.status.code(), Some(0), "{said}");
    assert!(said.contains("unsupported backfill version 2"), "{said}");
    assert!(!staged, "the fetch staged a window");
    Ok(())
}

#[test]
fn a_backfill_file_with_a_field_this_build_does_not_know_still_holds_its_start() -> Result<()> {
    let root = scratch("backfill-unknown-field")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    fs::create_dir_all(state.join("example"))?;
    // As a later build might write it.
    fs::write(
        state.join("example/backfill.json"),
        r#"{"version":1,"sources":{"echo":"2026-10-24T18:00:00Z"},"streams":{}}"#,
    )?;
    let backfill = requested_backfill(&tree, &state, "2026-10-25T21:00:00Z", &[])?;
    remove_scratch(&root)?;

    assert_eq!(backfill, 27);
    Ok(())
}

#[test]
fn an_older_window_end_does_not_move_a_newer_cursor() -> Result<()> {
    let root = scratch("older-window-end")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let newer = fetch(&tree, &state, "2026-10-25T19:00:00Z")?;
    let newer_id = window_id(&newer)?;
    let older = fetch(&tree, &state, "2026-10-25T18:00:00Z")?;
    let cursors: Value = serde_json::from_slice(
        &fs::read(state.join("example/cursors.json")).context("reading written cursors")?,
    )?;
    remove_scratch(&root)?;

    assert_eq!(newer.status.code(), Some(0));
    assert_eq!(
        older.status.code(),
        Some(0),
        "a late window completes instead of failing the fetch"
    );
    assert_eq!(
        cursors
            .get("sources")
            .and_then(|sources| sources.get("echo"))
            .and_then(|source| source.get("C0EXAMPLE01"))
            .and_then(|stream| stream.get("window"))
            .and_then(Value::as_str),
        Some(newer_id.as_str())
    );
    let older: Value = serde_json::from_slice(&older.stdout)?;
    let skipped = older
        .get("data")
        .and_then(|data| data.get("cursors"))
        .and_then(|cursors| cursors.get("skipped"))
        .and_then(Value::as_array)
        .context("fetch reports the cursors it held back")?;
    assert!(skipped.iter().any(|stream| {
        stream.get("stream") == Some(&Value::String("C0EXAMPLE01".to_owned()))
            && stream
                .get("why")
                .and_then(Value::as_str)
                .is_some_and(|why| why.contains("newer window"))
    }));
    Ok(())
}

#[test]
fn duplicate_stream_end_errors_the_stream_and_holds_its_cursor() -> Result<()> {
    let root = scratch("duplicate-stream-end")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let mut fetch = command(&tree, &state)?;
    fetch
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .env("ECHO_DUPLICATE_END", "C0EXAMPLE01");
    let fetched = fetch.output().context("fetching duplicate stream end")?;
    let stderr = String::from_utf8_lossy(&fetched.stderr).into_owned();
    let window = window_id(&fetched)?;
    let manifest: Value = serde_json::from_slice(&fs::read(
        state.join(format!("example/windows/{window}/manifest.json")),
    )?)?;
    let cursors = state.join("example/cursors.json").exists();
    remove_scratch(&root)?;

    let stream = manifest
        .get("sources")
        .and_then(|sources| sources.get("echo"))
        .and_then(|source| source.get("streams"))
        .and_then(|streams| streams.get("C0EXAMPLE01"))
        .context("manifest has the duplicate stream")?;
    assert_eq!(fetched.status.code(), Some(1));
    assert_eq!(
        stream.get("status"),
        Some(&Value::String("error".to_owned()))
    );
    assert_eq!(stream.get("cursor_next"), Some(&Value::Null));
    // The session's words quote what the source sent, so the window says only that the stream
    // failed, and the job log says why.
    assert_eq!(
        stream.get("error").and_then(Value::as_str),
        Some("the stream failed; the fetch's standard error says why")
    );
    assert!(
        stderr.lines().any(
            |line| line.starts_with("ctx fetch: not in the window: source echo")
                && line.contains("more than once")
        ),
        "{stderr}"
    );
    assert!(!cursors, "the errored stream keeps no cursor");
    let fetched: Value = serde_json::from_slice(&fetched.stdout)?;
    assert!(fetched
        .get("data")
        .and_then(|data| data.get("cursors"))
        .and_then(|cursors| cursors.get("skipped"))
        .and_then(Value::as_array)
        .is_some_and(|streams| {
            streams.iter().any(|stream| {
                stream.get("source") == Some(&Value::String("echo".to_owned()))
                    && stream.get("stream") == Some(&Value::String("C0EXAMPLE01".to_owned()))
                    && stream.get("why") == Some(&Value::String("stream errored".to_owned()))
            })
        }));
    Ok(())
}

#[test]
fn cursor_advance_is_gone() -> Result<()> {
    let root = scratch("cursor-advance-gone")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let fetched = fetch(&tree, &state, "2026-10-25T18:00:00Z")?;
    let window = window_id(&fetched)?;
    let output = command(&tree, &state)?
        .args(["cursor", "advance", &window])
        .output()
        .context("running the removed cursor advance command")?;
    remove_scratch(&root)?;

    assert_eq!(output.status.code(), Some(2));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    let message = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .context("the removed command reports an error")?;
    assert!(
        message.contains("unrecognized subcommand 'advance'"),
        "{message}"
    );
    Ok(())
}

#[test]
fn source_state_lives_beside_the_windows() -> Result<()> {
    // A source keeps between runs what the windows do not hold: the Slack source keeps the
    // threads whose parent is older than the window it is fetching (`src/source/slack/fetch.rs`
    // `read_thread_index`/`fetch_channel`). A fetch on a machine that does not hold that file
    // reads no replies for those threads and still moves the stream's cursor past them, so the
    // replies are lost. That state must therefore travel with the windows in `data_dir`.
    let root = scratch("source-state")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let data = root.join("data");
    let request = root.join("request.json");
    let fetched = command(&tree, &state)?
        .env("CTX_DATA_DIR", &data)
        .env("ECHO_REQUEST_OUT", &request)
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()
        .context("fetching into a shared data directory")?;
    let recorded = fs::read(&request).context("reading the request the source received")?;
    remove_scratch(&root)?;

    assert_eq!(fetched.status.code(), Some(0));
    let recorded: Value = serde_json::from_slice(&recorded).context("decoding the request")?;
    let state_dir = recorded
        .get("state_dir")
        .and_then(Value::as_str)
        .context("the fetch request names the source state directory")?;
    assert!(
        Path::new(state_dir).starts_with(&data),
        "source state {state_dir} is not under the data directory {}",
        data.display()
    );
    Ok(())
}

#[test]
fn a_fetch_with_a_fresh_state_directory_still_reads_tracked_threads() -> Result<()> {
    // Every production fetch runs in a new container with an empty state directory. The reply
    // a source reaches only through the file its previous fetch wrote must still arrive, and
    // the first fetch has already moved the cursor past it.
    let root = scratch("fresh-state")?;
    let tree = tree(&root)?;
    let data = root.join("data");
    let first = command(&tree, &root.join("state-first"))?
        .env("CTX_DATA_DIR", &data)
        .env("ECHO_THREAD_STATE", "1")
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()
        .context("fetching on the machine that tracked the thread")?;
    let second = command(&tree, &root.join("state-second"))?
        .env("CTX_DATA_DIR", &data)
        .env("ECHO_THREAD_STATE", "1")
        .args(["fetch", "--window-end", "2026-10-25T19:00:00Z"])
        .output()
        .context("fetching on a machine with an empty state directory")?;
    let window = window_id(&second)?;
    let records = data.join(format!("windows/{window}/records.jsonl"));
    let records =
        fs::read_to_string(&records).with_context(|| format!("reading {}", records.display()))?;
    remove_scratch(&root)?;

    assert_eq!(first.status.code(), Some(0));
    assert_eq!(second.status.code(), Some(0));
    let mut pointers = Vec::new();
    for line in records.lines() {
        let record: Value = serde_json::from_str(line).context("decoding a window record")?;
        pointers.push(
            record
                .get("record")
                .and_then(|record| record.get("pointer"))
                .and_then(Value::as_str)
                .context("a stored record names its pointer")?
                .to_owned(),
        );
    }
    assert!(
        pointers
            .iter()
            .any(|pointer| pointer == "echo:C0EXAMPLE01/reply"),
        "the reply to a tracked thread is lost on a fresh state directory: {pointers:?}"
    );
    Ok(())
}

#[test]
fn a_fetch_prints_the_warnings_of_its_window() -> Result<()> {
    let root = scratch("fetch-warnings")?;
    let tree = tree(&root)?;
    let state = root.join("state");
    let failing = ("ECHO_FAIL_STREAM", "C0EXAMPLE02");
    requested_backfill(&tree, &state, "2026-10-25T18:00:00Z", &[failing])?;
    // Stream 02 fails again, so its backfill start is held through both later fetches.
    let plain = ctx(&tree, &state, &[])?
        .args(["fetch", "--window-end", "2026-10-25T21:00:00Z"])
        .env(failing.0, failing.1)
        .output()
        .context("running a plain ctx fetch")?;
    let json = fetch(&tree, &state, "2026-10-25T22:00:00Z")?;
    remove_scratch(&root)?;

    let warning = "source echo: its backfill reaches back to 2026-10-24T18:00:00Z, where a read an earlier fetch did not store began";
    let printed = String::from_utf8_lossy(&plain.stdout);
    assert!(
        printed
            .lines()
            .any(|line| line == format!("warning: {warning}")),
        "{printed}"
    );
    let json: Value = serde_json::from_slice(&json.stdout)?;
    let warnings = json
        .pointer("/data/warnings")
        .and_then(Value::as_array)
        .context("the JSON answer lists the window's warnings")?;
    assert!(
        warnings
            .iter()
            .any(|listed| listed.as_str() == Some(warning)),
        "{json}"
    );
    Ok(())
}

/// A record the source sends twice in one fetch is written once, and the window's manifest
/// says how many records each stream repeated, so the fetch's log shows it. Control: a fetch
/// whose source sends each record once warns nothing of the kind.
#[test]
fn a_record_the_source_sends_twice_is_written_once_and_named_in_the_window() -> Result<()> {
    let mut found = Vec::new();
    for twice in [true, false] {
        let root = scratch(&format!("record-twice-{twice}"))?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let mut command = command(&tree, &state)?;
        command.args(["fetch", "--window-end", "2026-10-25T18:00:00Z"]);
        if twice {
            command.env("ECHO_TWICE", "C0EXAMPLE01");
        }
        let fetched = command.output().context("running ctx fetch")?;
        let dir = state.join(format!("example/windows/{}", window_id(&fetched)?));
        let records = fs::read_to_string(dir.join("records.jsonl"));
        let manifest = fs::read(dir.join("manifest.json"));
        remove_scratch(&root)?;
        let copies = records?
            .lines()
            .filter(|line| line.contains(r#""pointer":"echo:C0EXAMPLE01/record""#))
            .count();
        let manifest: Value = serde_json::from_slice(&manifest?)?;
        let warned: Vec<String> = manifest
            .get("warnings")
            .and_then(Value::as_array)
            .context("the manifest lists its warnings")?
            .iter()
            .filter_map(Value::as_str)
            .filter(|warning| warning.contains("more than once in this fetch"))
            .map(str::to_owned)
            .collect();
        found.push((twice, copies, warned));
    }
    assert_eq!(
        found,
        vec![
            (
                true,
                1,
                vec![
                    "source echo stream C0EXAMPLE01: 1 record(s) repeated a version of a message \
                     the source sent more than once in this fetch and are not written again"
                        .to_owned()
                ]
            ),
            (false, 1, Vec::new()),
        ]
    );
    Ok(())
}

/// A tree with the echo source and a GitHub source; `person_login` set when `ruled`.
fn github_tree(root: &Path, ruled: bool) -> Result<PathBuf> {
    github_tree_with_scheme(root, ruled, "github")
}

fn github_tree_with_scheme(root: &Path, ruled: bool, scheme: &str) -> Result<PathBuf> {
    let tree = root.join("tree");
    fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    let rule = if ruled {
        "person_login = \"example-person\"\n"
    } else {
        ""
    };
    fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nscheme = \"{scheme}\"\n{rule}"),
    )
    .with_context(|| format!("writing {}", tree.join("ctx.toml").display()))?;
    Ok(tree)
}

/// Writes a completed window `id` under `data` holding a GitHub record for each of `pointers`.
fn github_window(data: &Path, id: &str, pointers: &[&str]) -> Result<()> {
    let dir = data.join("windows").join(id);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::write(
        dir.join("manifest.json"),
        format!(
            "{{\"version\":1,\"window\":\"{id}\",\"generated_at\":\"2026-10-25T12:00:00Z\",\"window_end\":\"2026-10-25T12:00:00Z\",\"sources\":{{}},\"warnings\":[],\"exit_status\":\"ok\"}}"
        ),
    )?;
    let mut records = String::new();
    for pointer in pointers {
        let (_, locator) = pointer.split_once(':').context("a source scheme")?;
        let repository = locator.split(['#', '@']).next().context("a repository")?;
        let stream = format!("github:{repository}");
        std::fmt::Write::write_fmt(
            &mut records,
            format_args!(
                "{{\"source\":\"github\",\"record\":{{\"pointer\":\"{pointer}\",\"stream\":\"{stream}\",\"ts\":\"2026-10-25T11:00:00Z\",\"author\":\"ada\",\"text\":\"a message\",\"raw\":null}}}}\n"
            ),
        )?;
    }
    fs::write(dir.join("records.jsonl"), records)?;
    fs::write(dir.join("rendered.md"), "# window\n")?;
    Ok(())
}

/// Each issue and pull request the windows after the marker name goes on the GitHub source's
/// watch list, once, and a commit names none.
#[test]
fn watch_waiting_seeds_the_items_the_waiting_windows_name() -> Result<()> {
    let root = scratch("watch-waiting")?;
    let tree = github_tree(&root, true)?;
    let state = root.join("state");
    let data = root.join("data");
    github_window(
        &data,
        "20261025T120000Z-0000",
        &[
            "github:example-org/tasks#58/comment/1",
            "github:example-org/tasks#58",
        ],
    )?;
    github_window(
        &data,
        "20261025T130000Z-0000",
        &[
            "github:example-org/tasks@d56570d",
            "github:example-org/other#3",
        ],
    )?;
    let fetched = command(&tree, &state)?
        .env("CTX_DATA_DIR", &data)
        .args([
            "fetch",
            "--watch-waiting",
            "--source",
            "echo",
            "--window-end",
            "2026-10-25T18:00:00Z",
        ])
        .output()
        .context("running ctx fetch --watch-waiting")?;
    let watch = fs::read_to_string(data.join("sources/github/watch.json"));
    remove_scratch(&root)?;

    let stderr = String::from_utf8_lossy(&fetched.stderr);
    assert_eq!(fetched.status.code(), Some(0), "{stderr}");
    assert!(
        stderr
            .lines()
            .any(|line| line == "ctx fetch: watch: seeded 2 item(s) from 2 window(s)"),
        "{stderr}"
    );
    let watch: Value = serde_json::from_str(&watch.context("the watch list was written")?)?;
    assert_eq!(
        watch,
        serde_json::json!({"version": 1, "items": {
            "github:example-org/other": [3],
            "github:example-org/tasks": [58],
        }})
    );
    Ok(())
}

#[test]
fn watch_waiting_seeds_the_items_of_records_under_a_configured_scheme() -> Result<()> {
    let root = scratch("watch-waiting-configured-scheme")?;
    let tree = github_tree_with_scheme(&root, true, "gh-alt")?;
    let state = root.join("state");
    let data = root.join("data");
    github_window(
        &data,
        "20261025T120000Z-0000",
        &[
            "gh-alt:example-org/tasks#58/comment/1",
            "gh-alt:example-org/tasks#58",
        ],
    )?;
    github_window(
        &data,
        "20261025T130000Z-0000",
        &[
            "gh-alt:example-org/tasks@d56570d",
            "gh-alt:example-org/other#3",
        ],
    )?;
    let fetched = command(&tree, &state)?
        .env("CTX_DATA_DIR", &data)
        .args([
            "fetch",
            "--watch-waiting",
            "--source",
            "echo",
            "--window-end",
            "2026-10-25T18:00:00Z",
        ])
        .output()
        .context("running configured-scheme waiting seed")?;
    let watch = fs::read_to_string(data.join("sources/github/watch.json"));
    remove_scratch(&root)?;
    let stderr = String::from_utf8_lossy(&fetched.stderr);
    assert_eq!(fetched.status.code(), Some(0), "not seeded: {fetched:?}");
    assert!(
        stderr
            .lines()
            .any(|line| line == "ctx fetch: watch: seeded 2 item(s) from 2 window(s)"),
        "not seeded: {fetched:?}"
    );
    let watch: Value = serde_json::from_str(&watch.context("not seeded: no watch list")?)?;
    assert_eq!(
        watch,
        serde_json::json!({"version": 1, "items": {
            "github:example-org/other": [3],
            "github:example-org/tasks": [58],
        }}),
        "not seeded: {fetched:?}"
    );
    Ok(())
}

#[test]
fn watch_waiting_needs_a_person_login() -> Result<()> {
    let root = scratch("watch-waiting-unruled")?;
    let tree = github_tree(&root, false)?;
    let state = root.join("state");
    let fetched = command(&tree, &state)?
        .env("CTX_DATA_DIR", root.join("data"))
        .args([
            "fetch",
            "--watch-waiting",
            "--source",
            "echo",
            "--window-end",
            "2026-10-25T18:00:00Z",
        ])
        .output()
        .context("running ctx fetch --watch-waiting")?;
    remove_scratch(&root)?;

    assert_eq!(fetched.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&fetched.stderr);
    assert!(
        stderr.contains("--watch-waiting needs a github source with person_login"),
        "{stderr}"
    );
    Ok(())
}

/// `ctx fetch --watch-items` adds the items a file names to the GitHub source's watch list,
/// each once, and refuses a line that names no item before it writes a list.
#[test]
fn watch_items_seeds_the_items_a_file_names() -> Result<()> {
    let root = scratch("watch-items")?;
    let tree = github_tree(&root, true)?;
    let state = root.join("state");
    let data = root.join("data");
    let listed = root.join("items.txt");
    fs::write(
        &listed,
        "github:example-org/tasks#58\n\ngithub:example-org/other#3\ngithub:example-org/tasks#58\n",
    )?;
    let bad = root.join("bad.txt");
    fs::write(
        &bad,
        "github:example-org/tasks#58\ngithub:example-org/tasks@d56570d\n",
    )?;
    let fetch = |file: &Path| -> Result<std::process::Output> {
        command(&tree, &state)?
            .env("CTX_DATA_DIR", &data)
            .args(["fetch", "--watch-items"])
            .arg(file)
            .args(["--source", "echo", "--window-end", "2026-10-25T18:00:00Z"])
            .output()
            .context("running ctx fetch --watch-items")
    };
    let refused = fetch(&bad);
    let refused_watch = data.join("sources/github/watch.json").exists();
    let fetched = fetch(&listed);
    let watch = fs::read_to_string(data.join("sources/github/watch.json"));
    remove_scratch(&root)?;

    let refused = refused?;
    assert_ne!(refused.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("github:example-org/tasks@d56570d is not github:<owner>/<repo>#<number>"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(!refused_watch, "a refused file wrote a watch list");
    let fetched = fetched?;
    let stderr = String::from_utf8_lossy(&fetched.stderr);
    assert_eq!(fetched.status.code(), Some(0), "{stderr}");
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("ctx fetch: watch: seeded 2 item(s) from ")),
        "{stderr}"
    );
    let watch: Value = serde_json::from_str(&watch.context("the watch list was written")?)?;
    assert_eq!(
        watch,
        serde_json::json!({"version": 1, "items": {
            "github:example-org/other": [3],
            "github:example-org/tasks": [58],
        }})
    );
    Ok(())
}

/// Stopping a fetch, observed through `/proc`.
#[cfg(target_os = "linux")]
mod stopping {
    use super::*;

    /// The state letter and process group of `pid` in `/proc`, or `None` once it has gone.
    fn process(pid: &str) -> Option<(char, String)> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name, in parentheses, may hold spaces; the fields after it do not.
        let (_, after) = stat.rsplit_once(')')?;
        let mut fields = after.split_whitespace();
        let state = fields.next()?.chars().next()?;
        let group = fields.nth(1)?.to_owned();
        Some((state, group))
    }

    /// Whether `pid` still runs. A zombie has stopped, and waits only for its parent to read it.
    fn running(pid: &str) -> bool {
        process(pid).is_some_and(|(state, _)| state != 'Z')
    }

    /// Whether any process of process group `group` still runs.
    fn group_running(group: &str) -> Result<bool> {
        for entry in fs::read_dir("/proc")? {
            let name = entry?.file_name();
            let Some(pid) = name
                .to_str()
                .filter(|name| name.bytes().all(|b| b.is_ascii_digit()))
            else {
                continue;
            };
            if process(pid).is_some_and(|(state, of)| state != 'Z' && of == group) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Waits up to 20 seconds for `stopped` to hold: ample for a signal to land on a loaded
    /// machine, and far short of the ten minutes the echo source waits.
    fn eventually(mut stopped: impl FnMut() -> Result<bool>) -> Result<bool> {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if stopped()? {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(50));
        }
        stopped()
    }

    /// The command line of a fetch.
    const FETCH: &[&str] = &["fetch", "--window-end", "2026-10-25T18:00:00Z"];

    /// A `ctx` running an echo source that has started a ten-minute `sleep`. Dropping it kills
    /// whatever of the two is left, so a failing test leaves nothing running.
    struct Waiting {
        ctx: std::process::Child,
        /// The source's process id, which is also its process group.
        source: String,
        /// The `sleep` the source started.
        sleeper: String,
    }

    impl Drop for Waiting {
        fn drop(&mut self) {
            let _ = self.ctx.kill();
            let _ = self.ctx.wait();
            // Only a group this test knows the host id of; an empty `source` names none.
            if !self.source.is_empty() {
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", self.source)])
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    /// Starts `command` with an echo source that sleeps ten minutes, far longer than
    /// `eventually` waits, so a source that stops did not just finish; returns once the source
    /// has started its `sleep`. Each of `signals` starts with `disposition`: the test harness may
    /// run with a signal ignored, as a background job runs with SIGINT ignored, and an ignored
    /// signal stays ignored across exec.
    fn start(
        mut command: Command,
        root: &Path,
        signals: &[libc::c_int],
        disposition: libc::sighandler_t,
    ) -> Result<Waiting> {
        use std::os::unix::process::CommandExt as _;

        let pid_file = root.join("source.pid");
        command
            .env("ECHO_PID_OUT", &pid_file)
            .env("ECHO_SLEEP", "600")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let signals = signals.to_vec();
        // `signal` is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                for signal in &signals {
                    libc::signal(*signal, disposition);
                }
                Ok(())
            });
        }
        let ctx = command.spawn().context("starting ctx")?;
        let mut waiting = Waiting {
            ctx,
            source: String::new(),
            sleeper: String::new(),
        };
        wait_for_file(&pid_file)?;
        let named = fs::read_to_string(&pid_file)?;
        let mut ids = named.split_whitespace();
        ids.next()
            .context("the source names itself")?
            .clone_into(&mut waiting.source);
        ids.next()
            .context("the source names its sleep")?
            .clone_into(&mut waiting.sleeper);
        Ok(waiting)
    }

    /// `ctx <arguments>` on a fresh tree under `root`, as [`start`] runs it.
    fn waiting(
        root: &Path,
        arguments: &[&str],
        signals: &[libc::c_int],
        disposition: libc::sighandler_t,
    ) -> Result<Waiting> {
        let tree = tree(root)?;
        let mut command = command(&tree, &root.join("state"))?;
        command.args(arguments);
        start(command, root, signals, disposition)
    }

    fn send(signal: &str, pid: &str) -> Result<()> {
        let sent = Command::new("kill")
            .args([format!("-{signal}").as_str(), "--", pid])
            .status()
            .context("running kill")?;
        if !sent.success() {
            bail!("kill -{signal} {pid} failed");
        }
        Ok(())
    }

    /// Whether neither the source, nor the `sleep` it started, nor anything else of its group
    /// still runs.
    fn all_stopped(waiting: &Waiting) -> Result<bool> {
        Ok(!running(&waiting.source)
            && !running(&waiting.sleeper)
            && !group_running(&waiting.source)?)
    }

    #[test]
    fn a_fetch_asked_to_stop_stops_its_source_and_what_the_source_started() -> Result<()> {
        use std::os::unix::process::ExitStatusExt as _;

        for (name, number) in [
            ("TERM", libc::SIGTERM),
            ("INT", libc::SIGINT),
            ("HUP", libc::SIGHUP),
        ] {
            let root = scratch(&format!("stop-{name}"))?;
            let mut fetch = waiting(&root, FETCH, &[number], libc::SIG_DFL)?;
            send(name, &fetch.ctx.id().to_string())?;
            let status = fetch.ctx.wait().context("waiting for the stopped fetch")?;
            let stopped = eventually(|| all_stopped(&fetch))?;
            drop(fetch);
            remove_scratch(&root)?;

            assert_eq!(status.signal(), Some(number), "the fetch ends by SIG{name}");
            assert!(stopped, "SIG{name} left the source or its sleep running");
        }
        Ok(())
    }

    #[test]
    fn a_fetch_started_with_an_interrupt_ignored_keeps_ignoring_it() -> Result<()> {
        let root = scratch("stop-ignored")?;
        let mut fetch = waiting(&root, FETCH, &[libc::SIGINT], libc::SIG_IGN)?;
        send("INT", &fetch.ctx.id().to_string())?;
        thread::sleep(Duration::from_secs(1));
        let still = fetch.ctx.try_wait()?.is_none() && running(&fetch.source);
        send("TERM", &fetch.ctx.id().to_string())?;
        let _ = fetch.ctx.wait()?;
        let stopped = eventually(|| all_stopped(&fetch))?;
        drop(fetch);
        remove_scratch(&root)?;

        assert!(still, "an ignored SIGINT stopped the fetch or its source");
        assert!(stopped, "SIGTERM left the source or its sleep running");
        Ok(())
    }

    #[test]
    fn a_fetch_killed_outright_still_stops_its_source() -> Result<()> {
        let root = scratch("stop-killed")?;
        let mut fetch = waiting(&root, FETCH, &[], libc::SIG_DFL)?;
        send("KILL", &fetch.ctx.id().to_string())?;
        let _ = fetch.ctx.wait()?;
        // A killed fetch runs no code of its own, so only the source itself is told, by the
        // kernel; what the source started is left to it.
        let stopped = eventually(|| Ok(!running(&fetch.source)))?;
        drop(fetch);
        remove_scratch(&root)?;

        assert!(stopped, "a killed fetch left its source running");
        Ok(())
    }

    #[test]
    fn a_source_run_asked_to_stop_stops_its_source() -> Result<()> {
        let root = scratch("stop-source-run")?;
        let mut run = waiting(
            &root,
            &["source", "run", "echo", "--op", "fetch"],
            &[libc::SIGTERM],
            libc::SIG_DFL,
        )?;
        send("TERM", &run.ctx.id().to_string())?;
        let _ = run.ctx.wait()?;
        let stopped = eventually(|| all_stopped(&run))?;
        drop(run);
        remove_scratch(&root)?;

        assert!(stopped, "SIGTERM left the source or its sleep running");
        Ok(())
    }

    /// The flags that run a command as the first process of a new PID namespace, as a container
    /// runs its entry point, with no privilege; `--kill-child` ends the namespace with `unshare`.
    const FIRST_PROCESS: &[&str] = &[
        "--user",
        "--map-root-user",
        "--pid",
        "--fork",
        "--kill-child",
    ];

    #[test]
    fn a_fetch_that_is_the_first_process_of_its_namespace_ends_when_asked_to_stop() -> Result<()> {
        use std::os::unix::process::ExitStatusExt as _;

        let usable = Command::new("unshare")
            .args(FIRST_PROCESS)
            .arg("true")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !usable {
            eprintln!("skipped: this machine cannot run unshare {FIRST_PROCESS:?}");
            return Ok(());
        }
        let root = scratch("stop-first-process")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
        let mut command = Command::new("unshare");
        command
            .args(FIRST_PROCESS)
            .args([env!("CARGO_BIN_EXE_ctx"), "--json", "--memory", tree_text])
            .args(FETCH)
            .env("CTX_STATE_DIR", &state)
            .env("PATH", fixture_path()?);
        let mut fetch = start(command, &root, &[libc::SIGTERM], libc::SIG_DFL)?;
        // The source names itself and its `sleep` by their ids inside the namespace, which name
        // other processes, or none, on this host. Killing `unshare` (`--kill-child`) ends the
        // whole namespace, so the guard needs no group to kill.
        fetch.source.clear();
        fetch.sleeper.clear();
        // The namespace's first process is `ctx`, the only child of `unshare`. A process that is
        // first in its namespace gets only the signals it has a handler for, and a default
        // action it asks for on itself does nothing.
        let unshare = fetch.ctx.id();
        let ctx = fs::read_to_string(format!("/proc/{unshare}/task/{unshare}/children"))?
            .trim()
            .to_owned();
        send("TERM", &ctx)?;
        let ended = eventually(|| Ok(fetch.ctx.try_wait()?.is_some()))?;
        let status = fetch.ctx.try_wait()?;
        let published = fs::read_dir(state.join("example/windows"))?
            .filter_map(Result::ok)
            .any(|entry| !entry.file_name().to_string_lossy().starts_with('.'));
        drop(fetch);
        remove_scratch(&root)?;

        assert!(
            ended,
            "SIGTERM did not end a fetch that is first in its namespace"
        );
        assert!(
            status.is_some_and(|status| status.code() == Some(128 + libc::SIGTERM)
                || status.signal() == Some(libc::SIGTERM)),
            "{status:?}"
        );
        assert!(
            !published,
            "the stopped fetch went on and published its window"
        );
        Ok(())
    }
}

/// `ctx fetch --replay`: the messages a cohort file lists, delivered again as new windows.
mod replay {
    use super::*;

    use ctx_memory::pointer::Pointer;
    use ctx_memory::store::Store;
    use fs2::FileExt as _;
    use sha2::{Digest as _, Sha256};

    /// Writes the tree's `ctx.toml`: an echo source that reads `streams`, and `exclude` as the
    /// deployment's `[ingest] exclude`.
    fn configure(tree: &Path, streams: &[&str], exclude: &[&str]) -> Result<()> {
        let quoted = |names: &[&str]| {
            names
                .iter()
                .map(|name| format!("\"{name}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        fs::write(
            tree.join("ctx.toml"),
            format!(
                "version = 1\nid = \"example\"\n\n[ingest]\nexclude = [{}]\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [{}]\n",
                quoted(exclude),
                quoted(streams)
            ),
        )
        .context("writing ctx.toml")
    }

    /// A fetch of `streams` ending at `window_end`, with the echo knobs `environment` sets.
    /// Answers the window's id.
    fn fetch_streams(
        tree: &Path,
        state: &Path,
        streams: &[&str],
        window_end: &str,
        environment: &[(&str, &str)],
    ) -> Result<String> {
        configure(tree, streams, &[])?;
        let output = command(tree, state)?
            .args(["fetch", "--window-end", window_end])
            .envs(environment.iter().copied())
            .output()
            .context("running ctx fetch")?;
        ensure_success(&output)?;
        window_id(&output)
    }

    fn ensure_success(output: &Output) -> Result<()> {
        if !output.status.success() {
            bail!(
                "ctx exited {}: {}{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    /// Writes the cohort file `name` beside the tree, one `<window>\t<pointer>` line each.
    fn cohort_named(root: &Path, name: &str, lines: &[(&str, &str)]) -> Result<PathBuf> {
        let path = root.join(name);
        let text = lines
            .iter()
            .map(|(window, pointer)| [*window, "\t", *pointer, "\n"].concat())
            .collect::<String>();
        fs::write(&path, text).context("writing the cohort")?;
        Ok(path)
    }

    fn cohort(root: &Path, lines: &[(&str, &str)]) -> Result<PathBuf> {
        cohort_named(root, "cohort.tsv", lines)
    }

    /// `ctx --json fetch --replay <cohort> <arguments>`.
    fn replay(tree: &Path, state: &Path, cohort: &Path, arguments: &[&str]) -> Result<Output> {
        command(tree, state)?
            .arg("fetch")
            .arg("--replay")
            .arg(cohort)
            .args(arguments)
            .output()
            .context("running ctx fetch --replay")
    }

    /// A replay's JSON answer, read field by field: a field it lacks, or of another type, fails
    /// the read rather than read as empty.
    #[derive(Debug)]
    struct Answer {
        /// Each window it wrote, as `(window, replay_of, new messages)`.
        windows: Vec<(String, String, u64)>,
        replayed: Vec<String>,
        excluded: u64,
        remaining: u64,
    }

    impl Answer {
        /// The origin and new messages of each window the run wrote.
        fn origins(&self) -> Vec<(String, u64)> {
            self.windows
                .iter()
                .map(|(_, of, new)| (of.clone(), *new))
                .collect()
        }
    }

    fn string(value: &Value, pointer: &str) -> Result<String> {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("the answer has no string at {pointer}: {value}"))
    }

    fn number(value: &Value, pointer: &str) -> Result<u64> {
        value
            .pointer(pointer)
            .and_then(Value::as_u64)
            .with_context(|| format!("the answer has no number at {pointer}: {value}"))
    }

    fn array<'v>(value: &'v Value, pointer: &str) -> Result<&'v Vec<Value>> {
        value
            .pointer(pointer)
            .and_then(Value::as_array)
            .with_context(|| format!("the answer has no list at {pointer}: {value}"))
    }

    /// The answer of a replay, which must have exited 0 and answered as `ctx fetch`.
    fn answer(output: &Output) -> Result<Answer> {
        ensure_success(output)?;
        let raw: Value =
            serde_json::from_slice(&output.stdout).context("decoding the replay's answer")?;
        if string(&raw, "/command")? != "fetch" {
            bail!("the replay did not answer as ctx fetch: {raw}");
        }
        let windows = array(&raw, "/data/windows")?
            .iter()
            .map(|window| {
                array(window, "/cursors/advanced")?;
                array(window, "/cursors/skipped")?;
                Ok((
                    string(window, "/window")?,
                    string(window, "/replay_of")?,
                    number(window, "/delta/new_messages")?,
                ))
            })
            .collect::<Result<_>>()?;
        let replayed = array(&raw, "/data/replayed")?
            .iter()
            .map(|origin| {
                origin
                    .as_str()
                    .map(str::to_owned)
                    .context("a replayed origin is not a string")
            })
            .collect::<Result<_>>()?;
        Ok(Answer {
            windows,
            replayed,
            excluded: number(&raw, "/data/excluded")?,
            remaining: number(&raw, "/data/remaining")?,
        })
    }

    /// The error of a replay that failed, which must have exited 2: its answer on standard output
    /// says only that the fetch failed, and standard error says why.
    fn failure(output: &Output) -> Result<String> {
        if output.status.code() != Some(2) {
            bail!(
                "the replay exited {}, not 2: {}",
                output.status,
                String::from_utf8_lossy(&output.stdout)
            );
        }
        let message = string(&serde_json::from_slice(&output.stdout)?, "/error/message")?;
        if message != "the fetch failed; its standard error says why" {
            bail!("the replay's answer says more than that it failed: {message}");
        }
        Ok(String::from_utf8_lossy(&output.stderr).into_owned())
    }

    fn data(state: &Path) -> PathBuf {
        state.join("example")
    }

    /// Every entry of the windows directory, staged ones among them, sorted.
    fn window_entries(state: &Path) -> Result<Vec<String>> {
        let mut entries = fs::read_dir(data(state).join("windows"))?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort();
        Ok(entries)
    }

    /// The window's records, as `(pointer, text, context)`, in its order.
    fn records(state: &Path, window: &str) -> Result<Vec<(String, String, bool)>> {
        let path = data(state)
            .join("windows")
            .join(window)
            .join("records.jsonl");
        fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?
            .lines()
            .map(|line| {
                let value: Value = serde_json::from_str(line)?;
                let context = value
                    .pointer("/record/context")
                    .and_then(Value::as_bool)
                    .unwrap_or_default();
                Ok((
                    string(&value, "/record/pointer")?,
                    string(&value, "/record/text")?,
                    context,
                ))
            })
            .collect()
    }

    fn manifest(state: &Path, window: &str) -> Result<Value> {
        let path = data(state)
            .join("windows")
            .join(window)
            .join("manifest.json");
        Ok(serde_json::from_slice(
            &fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )?)
    }

    /// How many windows of the data directory replay `origin`.
    fn replays_of(state: &Path, origin: &str) -> Result<usize> {
        let mut count = 0;
        for entry in window_entries(state)? {
            if !entry.starts_with('.')
                && manifest(state, &entry)?
                    .get("replay_of")
                    .and_then(Value::as_str)
                    == Some(origin)
            {
                count += 1;
            }
        }
        Ok(count)
    }

    /// The text of the version of `pointer` the store answers with now (`Store::get`).
    fn current_text(state: &Path, pointer: &str) -> Result<Option<String>> {
        let store = Store::open(
            &data(state).join("store.sqlite3"),
            &ctx_memory::config::DataDir::new(data(state)),
            &data(state).join("resolved"),
        )?;
        let (scheme, locator) = pointer.split_once(':').context("a pointer has a scheme")?;
        Ok(store
            .get(&Pointer {
                scheme: scheme.to_owned(),
                locator: locator.to_owned(),
            })?
            .map(|record| record.text))
    }

    /// The new messages `ctx pending` lists for `window`.
    fn pending_new_messages(tree: &Path, state: &Path, window: &str) -> Result<Option<u64>> {
        let pending = command(tree, state)?
            .arg("pending")
            .output()
            .context("running ctx pending")?;
        ensure_success(&pending)?;
        let pending: Value = serde_json::from_slice(&pending.stdout)?;
        Ok(array(&pending, "/data/windows")?
            .iter()
            .find(|listed| listed.get("window").and_then(Value::as_str) == Some(window))
            .and_then(|listed| listed.get("new_messages"))
            .and_then(Value::as_u64))
    }

    const ONE: &str = "echo:C0EXAMPLE01/record";
    const TWO: &str = "echo:C0EXAMPLE02/record";
    const THREE: &str = "echo:C0EXAMPLE03/record";
    const FOUR: &str = "echo:C0EXAMPLE04/record";
    const FIVE: &str = "echo:C0EXAMPLE05/record";

    /// A message that changed after its origin window is replayed as the store holds it now, and
    /// indexing the replay window leaves that version the current one.
    #[test]
    fn a_replayed_message_is_the_stores_current_version() -> Result<()> {
        let root = scratch("replay-current")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let streams = ["C0EXAMPLE01", "C0EXAMPLE02"];
        let origin = fetch_streams(
            &tree,
            &state,
            &streams,
            "2026-11-08T18:00:00Z",
            &[("ECHO_VERSION", "v1")],
        )?;
        let later = fetch_streams(
            &tree,
            &state,
            &streams,
            "2026-11-09T18:00:00Z",
            &[("ECHO_VERSION", "v2")],
        )?;
        let cohort = cohort(&root, &[(origin.as_str(), ONE)])?;
        let sha256 = format!("{:x}", Sha256::digest(fs::read(&cohort)?));
        let output = replay(&tree, &state, &cohort, &[])?;
        let result = (|| -> Result<_> {
            let answer = answer(&output)?;
            let window = answer
                .windows
                .first()
                .map(|(window, _, _)| window.clone())
                .context("the replay wrote no window")?;
            Ok((
                records(&state, &window)?,
                manifest(&state, &window)?,
                current_text(&state, ONE)?,
                records(&state, &origin)?,
                records(&state, &later)?,
                answer,
            ))
        })();
        remove_scratch(&root)?;
        let (replayed, manifest, current, origin_records, later_records, answer) = result?;

        assert!(
            origin_records.contains(&(ONE.to_owned(), "echo C0EXAMPLE01 v1".to_owned(), false))
                && later_records
                    .contains(&(ONE.to_owned(), "echo C0EXAMPLE01 v2".to_owned(), false)),
            "the origin window does not hold the old version and the later one the new: {origin_records:?} {later_records:?}"
        );
        assert_eq!(answer.origins(), vec![(origin.clone(), 1)], "{answer:?}");
        assert_eq!(
            (replayed, current.as_deref()),
            (
                vec![(ONE.to_owned(), "echo C0EXAMPLE01 v2".to_owned(), false)],
                Some("echo C0EXAMPLE01 v2")
            ),
            "the replay window does not hold the current version alone, or indexing it made \
             another version current"
        );
        assert_eq!(
            (
                manifest.get("replay_of").and_then(Value::as_str),
                manifest.get("replay_cohort").and_then(Value::as_str)
            ),
            (Some(origin.as_str()), Some(sha256.as_str())),
            "{manifest}"
        );
        assert_eq!((answer.excluded, answer.remaining), (0, 0), "{answer:?}");
        Ok(())
    }

    /// An excluded message is left out without the store being asked for it, so one the store
    /// does not hold fails nothing; a message the store already delivered unchanged is a new
    /// message of the replay window; and no cursor moves.
    #[test]
    fn a_replay_leaves_out_excluded_messages_delivers_held_ones_as_new_and_moves_no_cursor(
    ) -> Result<()> {
        let root = scratch("replay-exclude")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let streams = ["C0EXAMPLE01", "C0EXAMPLE02"];
        let origin = fetch_streams(&tree, &state, &streams, "2026-11-08T18:00:00Z", &[])?;
        configure(&tree, &streams, &["echo:C0EXAMPLE02/*"])?;
        let cursors = data(&state).join("cursors.json");
        let before = fs::read(&cursors)?;
        let cohort = cohort(
            &root,
            &[
                (origin.as_str(), ONE),
                (origin.as_str(), "echo:C0EXAMPLE02/missing"),
                (origin.as_str(), TWO),
            ],
        )?;
        let output = replay(&tree, &state, &cohort, &[])?;
        let result = (|| -> Result<_> {
            let answer = answer(&output)?;
            let window = answer
                .windows
                .first()
                .map(|(window, _, _)| window.clone())
                .context("the replay wrote no window")?;
            Ok((
                records(&state, &window)?,
                pending_new_messages(&tree, &state, &window)?,
                fs::read(&cursors)?,
                answer,
            ))
        })();
        remove_scratch(&root)?;
        let (replayed, listed, after, answer) = result?;

        assert_eq!(
            replayed,
            vec![(ONE.to_owned(), "echo C0EXAMPLE01".to_owned(), false)],
            "the replay window does not hold the held message alone, as new"
        );
        assert_eq!(
            (answer.origins(), answer.excluded),
            (vec![(origin, 1)], 2),
            "{answer:?}"
        );
        assert_eq!(
            listed,
            Some(1),
            "ctx pending does not list the replay window's message as new"
        );
        assert_eq!(before, after, "the replay moved a cursor");
        Ok(())
    }

    /// A message the store first held only as context, the way a source sends the message a
    /// reply answers, is a new message of the replay window.
    #[test]
    fn a_message_first_stored_as_context_is_replayed_as_new() -> Result<()> {
        let root = scratch("replay-context")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let origin = fetch_streams(
            &tree,
            &state,
            &["C0EXAMPLE01"],
            "2026-11-08T18:00:00Z",
            &[("ECHO_CONTEXT", "1")],
        )?;
        let cohort = cohort(&root, &[(origin.as_str(), ONE)])?;
        let output = replay(&tree, &state, &cohort, &[]);
        let result = (|| -> Result<_> {
            let answer = answer(&output?)?;
            let window = answer
                .windows
                .first()
                .map(|(window, _, _)| window.clone())
                .context("the replay wrote no window")?;
            Ok((records(&state, &origin)?, records(&state, &window)?, answer))
        })();
        remove_scratch(&root)?;
        let (origin_records, replayed, answer) = result?;

        assert_eq!(
            origin_records,
            vec![(ONE.to_owned(), "echo C0EXAMPLE01".to_owned(), true)],
            "the origin window does not hold the message as context"
        );
        assert_eq!(
            (replayed, answer.origins()),
            (
                vec![(ONE.to_owned(), "echo C0EXAMPLE01".to_owned(), false)],
                vec![(origin, 1)]
            ),
            "the replay did not deliver the context message as new: {answer:?}"
        );
        Ok(())
    }

    /// A replay window holds its messages as a fetch's window does, by source, then time, then
    /// pointer, not in the cohort's pointer order.
    #[test]
    fn a_replay_window_holds_its_messages_in_time_order() -> Result<()> {
        let root = scratch("replay-order")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let earlier = fetch_streams(&tree, &state, &["C0EXAMPLE02"], "2026-11-08T18:00:00Z", &[])?;
        fetch_streams(&tree, &state, &["C0EXAMPLE01"], "2026-11-09T18:00:00Z", &[])?;
        let cohort = cohort(&root, &[(earlier.as_str(), ONE), (earlier.as_str(), TWO)])?;
        let output = replay(&tree, &state, &cohort, &[]);
        let result = (|| -> Result<_> {
            let answer = answer(&output?)?;
            let window = answer
                .windows
                .first()
                .map(|(window, _, _)| window.clone())
                .context("the replay wrote no window")?;
            records(&state, &window)
        })();
        remove_scratch(&root)?;
        let pointers = result?
            .into_iter()
            .map(|(pointer, _, _)| pointer)
            .collect::<Vec<_>>();

        assert_eq!(
            pointers,
            vec![TWO.to_owned(), ONE.to_owned()],
            "the replay window does not hold the older message first"
        );
        Ok(())
    }

    /// Each run goes on after the origin windows the runs before it replayed, in processes of
    /// their own, within its message and window limits, and `remaining` counts down to 0.
    #[test]
    fn replay_runs_go_on_until_nothing_remains() -> Result<()> {
        let root = scratch("replay-continue")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let first = fetch_streams(
            &tree,
            &state,
            &["C0EXAMPLE01", "C0EXAMPLE02"],
            "2026-11-08T18:00:00Z",
            &[],
        )?;
        let second = fetch_streams(
            &tree,
            &state,
            &["C0EXAMPLE03", "C0EXAMPLE04"],
            "2026-11-09T18:00:00Z",
            &[],
        )?;
        let third = fetch_streams(&tree, &state, &["C0EXAMPLE05"], "2026-11-10T18:00:00Z", &[])?;
        let cohort = cohort(
            &root,
            &[
                (first.as_str(), ONE),
                (first.as_str(), TWO),
                (second.as_str(), THREE),
                (second.as_str(), FOUR),
                (third.as_str(), FIVE),
            ],
        )?;
        let sha256 = format!("{:x}", Sha256::digest(fs::read(&cohort)?));
        let runs = [
            &["--max-messages", "2"][..],
            &["--max-messages", "350", "--max-windows", "1"][..],
            &[][..],
            &[][..],
        ]
        .iter()
        .map(|arguments| answer(&replay(&tree, &state, &cohort, arguments)?))
        .collect::<Result<Vec<_>>>();
        let progress = fs::read(data(&state).join("replay/cohort.tsv.json"));
        remove_scratch(&root)?;
        let runs = runs?;
        let progress: Value = serde_json::from_slice(&progress?)?;

        let seen = runs
            .iter()
            .map(|answer| (answer.origins(), answer.replayed.clone(), answer.remaining))
            .collect::<Vec<_>>();
        assert_eq!(
            seen,
            vec![
                (vec![(first.clone(), 2)], vec![first.clone()], 2),
                (vec![(second.clone(), 2)], vec![second.clone()], 1),
                (vec![(third.clone(), 1)], vec![third.clone()], 0),
                (vec![], vec![], 0),
            ],
            "{runs:?}"
        );
        assert_eq!(
            progress,
            serde_json::json!({"version": 1, "cohort": sha256, "replayed": [first, second, third]})
        );
        Ok(())
    }

    /// An origin window with more messages than one run may write is taken whole as the first
    /// window of a run, and the next run goes on after it.
    #[test]
    fn an_origin_window_larger_than_a_run_is_taken_whole() -> Result<()> {
        let root = scratch("replay-large")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let large = fetch_streams(
            &tree,
            &state,
            &["C0EXAMPLE01", "C0EXAMPLE02", "C0EXAMPLE03"],
            "2026-11-08T18:00:00Z",
            &[],
        )?;
        let next = fetch_streams(&tree, &state, &["C0EXAMPLE04"], "2026-11-09T18:00:00Z", &[])?;
        let cohort = cohort(
            &root,
            &[
                (large.as_str(), ONE),
                (large.as_str(), TWO),
                (large.as_str(), THREE),
                (next.as_str(), FOUR),
            ],
        )?;
        let runs = (0..2)
            .map(|_| answer(&replay(&tree, &state, &cohort, &["--max-messages", "2"])?))
            .collect::<Result<Vec<_>>>();
        remove_scratch(&root)?;
        let runs = runs?;

        let seen = runs
            .iter()
            .map(|answer| (answer.origins(), answer.remaining))
            .collect::<Vec<_>>();
        assert_eq!(
            seen,
            vec![(vec![(large.clone(), 3)], 1), (vec![(next.clone(), 1)], 0)],
            "{runs:?}"
        );
        Ok(())
    }

    /// `--max-messages` counts the messages a run keeps, not the cohort lines the deployment
    /// excludes: an origin window that keeps one message of three leaves room for the next.
    #[test]
    fn max_messages_counts_the_messages_a_run_keeps() -> Result<()> {
        let root = scratch("replay-kept")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let first = fetch_streams(
            &tree,
            &state,
            &["C0EXAMPLE01", "C0EXAMPLE02", "C0EXAMPLE03"],
            "2026-11-08T18:00:00Z",
            &[],
        )?;
        let next = fetch_streams(&tree, &state, &["C0EXAMPLE04"], "2026-11-09T18:00:00Z", &[])?;
        configure(
            &tree,
            &["C0EXAMPLE04"],
            &["echo:C0EXAMPLE02/*", "echo:C0EXAMPLE03/*"],
        )?;
        let cohort = cohort(
            &root,
            &[
                (first.as_str(), ONE),
                (first.as_str(), TWO),
                (first.as_str(), THREE),
                (next.as_str(), FOUR),
            ],
        )?;
        let output = replay(&tree, &state, &cohort, &["--max-messages", "2"]);
        remove_scratch(&root)?;
        let answer = answer(&output?)?;

        assert_eq!(
            (answer.origins(), answer.excluded, answer.remaining),
            (vec![(first, 1), (next, 1)], 2, 0),
            "{answer:?}"
        );
        Ok(())
    }

    /// An origin window none of whose messages is kept makes no window, and counts as replayed,
    /// in this run's answer and in the next run's progress.
    #[test]
    fn an_origin_window_that_keeps_no_message_makes_no_window() -> Result<()> {
        let root = scratch("replay-empty")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let excluded = fetch_streams(&tree, &state, &["C0EXAMPLE01"], "2026-11-08T18:00:00Z", &[])?;
        let kept = fetch_streams(&tree, &state, &["C0EXAMPLE02"], "2026-11-09T18:00:00Z", &[])?;
        configure(&tree, &["C0EXAMPLE02"], &["echo:C0EXAMPLE01/*"])?;
        let cohort = cohort(&root, &[(excluded.as_str(), ONE), (kept.as_str(), TWO)])?;
        let before = window_entries(&state)?;
        let first = replay(&tree, &state, &cohort, &["--max-windows", "1"]);
        let after = window_entries(&state);
        let again = replay(&tree, &state, &cohort, &[]);
        let last = window_entries(&state);
        remove_scratch(&root)?;
        let (first, again, after, last) = (answer(&first?)?, answer(&again?)?, after?, last?);

        assert_eq!(
            (
                first.origins(),
                first.replayed.clone(),
                first.excluded,
                first.remaining
            ),
            (vec![(kept.clone(), 1)], vec![excluded, kept], 1, 0),
            "{first:?}"
        );
        assert_eq!(
            after.len(),
            before.len() + 1,
            "the replay wrote other than one window: {before:?} {after:?}"
        );
        assert_eq!(
            (again.windows.len(), again.replayed.len(), again.remaining),
            (0, 0, 0),
            "the next run did not find both origin windows replayed: {again:?}"
        );
        assert_eq!(after, last, "the next run wrote a window");
        Ok(())
    }

    /// A run that published a window and could not note it in the progress file fails, and the
    /// next run counts that window's origin as replayed rather than deliver it a second time.
    #[test]
    fn a_window_published_but_not_noted_is_not_replayed_again() -> Result<()> {
        let root = scratch("replay-unnoted")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let origin = fetch_streams(&tree, &state, &["C0EXAMPLE01"], "2026-11-08T18:00:00Z", &[])?;
        let cohort = cohort(&root, &[(origin.as_str(), ONE)])?;
        let progress = data(&state).join("replay");
        fs::create_dir(&progress)?;
        fs::set_permissions(
            &progress,
            std::os::unix::fs::PermissionsExt::from_mode(0o555),
        )?;
        // The test rests on the mode refusing the write, which it does not for root.
        if fs::write(progress.join("probe"), "").is_ok() {
            remove_scratch(&root)?;
            bail!("a directory of mode 0555 took a write, as it does for root: run this test as another user");
        }
        let unnoted = replay(&tree, &state, &cohort, &[]);
        let published = replays_of(&state, &origin);
        fs::set_permissions(
            &progress,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )?;
        let again = replay(&tree, &state, &cohort, &[]);
        let total = replays_of(&state, &origin);
        remove_scratch(&root)?;
        let message = failure(&unnoted?)?;
        let again = answer(&again?)?;

        assert!(
            message.contains("cohort.tsv.json"),
            "the run did not fail on the progress file: {message}"
        );
        assert_eq!(published?, 1, "the failed run published no window to note");
        assert_eq!(
            (again.windows.len(), again.remaining, total?),
            (0, 0, 1),
            "the next run delivered the published origin window again: {again:?}"
        );
        Ok(())
    }

    /// The progress file holds its cohort's SHA-256: a cohort file changed under the same name is
    /// refused, and another cohort, under another name, over the same origin windows is replayed
    /// in its own right rather than read as already done.
    #[test]
    fn a_cohort_is_known_by_its_sha256() -> Result<()> {
        let root = scratch("replay-sha")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let origin = fetch_streams(
            &tree,
            &state,
            &["C0EXAMPLE01", "C0EXAMPLE02"],
            "2026-11-08T18:00:00Z",
            &[],
        )?;
        let first = cohort(&root, &[(origin.as_str(), ONE)])?;
        let replayed = replay(&tree, &state, &first, &[]);
        cohort(&root, &[(origin.as_str(), TWO)])?;
        let changed = replay(&tree, &state, &first, &[]);
        let second = cohort_named(&root, "second.tsv", &[(origin.as_str(), TWO)])?;
        let another = replay(&tree, &state, &second, &[]);
        remove_scratch(&root)?;
        let (replayed, message, another) =
            (answer(&replayed?)?, failure(&changed?)?, answer(&another?)?);

        assert_eq!(
            replayed.origins(),
            vec![(origin.clone(), 1)],
            "{replayed:?}"
        );
        assert!(
            message.contains("SHA-256"),
            "a changed cohort was not refused by its SHA-256: {message}"
        );
        assert_eq!(
            another.origins(),
            vec![(origin, 1)],
            "another cohort over the same origin window was not replayed: {another:?}"
        );
        Ok(())
    }

    /// A replay window sorts after the newest window even when that window ends after the clock,
    /// and after the window the marker holds even when no window on the share is as new, so `ctx
    /// pending` lists it.
    #[test]
    fn a_replay_window_sorts_after_the_newest_window_and_the_marker() -> Result<()> {
        let root = scratch("replay-ahead")?;
        let tree = tree(&root)?;
        let ahead_state = root.join("ahead");
        let marker_state = root.join("marker");
        let result = (|| -> Result<_> {
            let origin = fetch_streams(
                &tree,
                &ahead_state,
                &["C0EXAMPLE01"],
                "2026-11-08T18:00:00Z",
                &[],
            )?;
            let ahead = fetch_streams(
                &tree,
                &ahead_state,
                &["C0EXAMPLE02"],
                "2099-01-01T00:00:00Z",
                &[],
            )?;
            let cohort = cohort(&root, &[(origin.as_str(), ONE)])?;
            let after_newest = answer(&replay(&tree, &ahead_state, &cohort, &[])?)?;

            let origin = fetch_streams(
                &tree,
                &marker_state,
                &["C0EXAMPLE01"],
                "2026-11-08T18:00:00Z",
                &[],
            )?;
            let marker = "20990601T000000Z-0000";
            fs::write(
                data(&marker_state).join("marker.json"),
                format!(
                    "{{\"version\":1,\"window\":\"{marker}\",\"advanced_at\":\"2026-11-20T00:00:00Z\",\"by\":\"a test\"}}"
                ),
            )?;
            let cohort = cohort_named(&root, "marker.tsv", &[(origin.as_str(), ONE)])?;
            let after_marker = answer(&replay(&tree, &marker_state, &cohort, &[])?)?;
            let window = after_marker
                .windows
                .first()
                .map(|(window, _, _)| window.clone())
                .context("the replay after the marker wrote no window")?;
            let listed = pending_new_messages(&tree, &marker_state, &window)?;
            Ok((ahead, after_newest, marker, window, listed))
        })();
        remove_scratch(&root)?;
        let (ahead, after_newest, marker, window, listed) = result?;

        let newest = after_newest
            .windows
            .first()
            .map_or_default(|(window, _, _)| window.clone());
        assert!(
            newest > ahead,
            "the replay window {newest} does not sort after the newest window {ahead}"
        );
        assert!(
            window.as_str() > marker,
            "the replay window {window} does not sort after the marker's window {marker}"
        );
        assert_eq!(
            listed,
            Some(1),
            "ctx pending does not list the replay window"
        );
        Ok(())
    }

    /// A kept message the store does not hold stops the run, naming it, before any window of the
    /// run is written, the windows before it in the run included.
    #[test]
    fn a_message_the_store_does_not_hold_fails_the_run_with_nothing_written() -> Result<()> {
        let root = scratch("replay-unknown")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let first = fetch_streams(&tree, &state, &["C0EXAMPLE01"], "2026-11-08T18:00:00Z", &[])?;
        let second = fetch_streams(&tree, &state, &["C0EXAMPLE02"], "2026-11-09T18:00:00Z", &[])?;
        let unknown = "echo:C0EXAMPLE09/record";
        let cohort = cohort(&root, &[(first.as_str(), ONE), (second.as_str(), unknown)])?;
        let before = window_entries(&state)?;
        let output = replay(&tree, &state, &cohort, &[]);
        let after = window_entries(&state);
        let progress = data(&state).join("replay/cohort.tsv.json").exists();
        remove_scratch(&root)?;
        let message = failure(&output?)?;

        assert!(
            message.contains(unknown) && message.contains(&second),
            "the failure does not name the message and its origin window: {message}"
        );
        assert_eq!(before, after?, "the failed replay wrote a window");
        assert!(!progress, "the failed replay noted a window as replayed");
        Ok(())
    }

    /// A replay while another fetch holds the lock fails at once with the fetch's own error and
    /// writes nothing; once the lock is free, the same replay runs.
    #[test]
    fn a_held_fetch_lock_fails_the_replay_with_nothing_written() -> Result<()> {
        let root = scratch("replay-locked")?;
        let tree = tree(&root)?;
        let state = root.join("state");
        let origin = fetch_streams(&tree, &state, &["C0EXAMPLE01"], "2026-11-08T18:00:00Z", &[])?;
        let cohort = cohort(&root, &[(origin.as_str(), ONE)])?;
        let before = window_entries(&state)?;
        let lock = fs::OpenOptions::new()
            .write(true)
            .open(data(&state).join("fetch.lock"))?;
        lock.try_lock_exclusive()?;
        let locked = replay(&tree, &state, &cohort, &[]);
        let after = window_entries(&state);
        let progress = data(&state).join("replay/cohort.tsv.json").exists();
        // Closing the file releases its lock.
        drop(lock);
        let unlocked = replay(&tree, &state, &cohort, &[]);
        remove_scratch(&root)?;
        let message = failure(&locked?)?;

        assert!(message.contains("fetch already running"), "{message}");
        assert_eq!(before, after?, "the locked replay wrote a window");
        assert!(!progress, "the locked replay noted a window as replayed");
        let unlocked = answer(&unlocked?)?;
        assert_eq!(unlocked.windows.len(), 1, "{unlocked:?}");
        Ok(())
    }
}

fn concurrent_sources_tree(
    root: &Path,
    second: bool,
    first_sleep: f64,
    second_sleep: f64,
) -> Result<PathBuf> {
    use std::fmt::Write as _;
    let tree = tree(root)?;
    std::os::unix::fs::symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ctx-source-echo"),
        root.join("ctx-source-echo2"),
    )?;
    let mut config = format!(
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"first\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\nsleep_seconds = {first_sleep}\n",
    );
    if second {
        write!(
            config,
            "\n[[sources]]\nid = \"second\"\nkind = \"echo2\"\nscheme = \"second\"\nstreams = [\"C0EXAMPLE02\"]\nsleep_seconds = {second_sleep}\n"
        )?;
    }
    fs::write(tree.join("ctx.toml"), config)?;
    Ok(tree)
}

fn source_phase_seconds(output: &Output) -> Result<f64> {
    let lines = fetch_lines(output);
    let timing = lines
        .iter()
        .find(|line| line.starts_with("ctx fetch: timing: "))
        .context("fetch has no timing line")?;
    let value = timing
        .split(", ")
        .find_map(|part| part.strip_prefix("sources "))
        .and_then(|part| part.strip_suffix(" s"))
        .context("timing line has no sources phase")?;
    Ok(value.parse()?)
}

fn timed_sources(second: bool) -> Result<f64> {
    let root = scratch("sources-timing")?;
    let tree = concurrent_sources_tree(&root, second, 1.5, 1.5)?;
    let output = command(&tree, &root.join("state"))?
        .env(
            "PATH",
            format!("{}:{}", root.display(), fixture_path()?.display()),
        )
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seconds = source_phase_seconds(&output)?;
    remove_scratch(&root)?;
    Ok(seconds)
}

#[test]
fn one_source_takes_its_own_time() -> Result<()> {
    let seconds = timed_sources(false)?;
    assert!(seconds >= 1.5, "one source took {seconds} s");
    Ok(())
}

/// Each source waits, as it starts, until the other has started too: sources run one after the
/// other never meet, the first fails once it has waited 120 s, and the fetch fails. The meeting
/// needs no clock, so a loaded machine cannot fail it.
#[test]
fn sources_run_at_the_same_time() -> Result<()> {
    let root = scratch("sources-meet")?;
    let tree = concurrent_sources_tree(&root, true, 0.0, 0.0)?;
    let meet = root.join("meet");
    fs::create_dir(&meet)?;
    let output = command(&tree, &root.join("state"))?
        .env(
            "PATH",
            format!("{}:{}", root.display(), fixture_path()?.display()),
        )
        .env("ECHO_MEET", &meet)
        .env("ECHO_MEET_COUNT", "2")
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()?;
    let started: BTreeSet<String> = fs::read_dir(&meet)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    remove_scratch(&root)?;
    // ctx does not pass a source's standard error on, so the fetch's exit status is what shows a
    // source that waited in vain.
    assert!(
        output.status.success(),
        "the sources did not run at the same time: {stderr}"
    );
    assert_eq!(
        started,
        BTreeSet::from(["echo".to_owned(), "second".to_owned()]),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn sources_of_the_same_kind_run_in_configuration_order() -> Result<()> {
    let root = scratch("source-kind-order")?;
    let tree = tree(&root)?;
    fs::write(tree.join("ctx.toml"), concat!(
        "version = 1\nid = \"example\"\n",
        "[[sources]]\nid = \"first\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n",
        "[[sources]]\nid = \"second\"\nkind = \"echo\"\nscheme = \"other\"\nstreams = [\"C0EXAMPLE02\"]\n"
    ))?;
    let wrapper = root.join("ctx-source-echo");
    support::write_executable(
        &wrapper,
        r#"#!/bin/sh
set -eu
request=$(cat)
case "$request" in
  *C0EXAMPLE01*) id=first ;;
  *C0EXAMPLE02*) id=second ;;
  *) exit 1 ;;
esac
printf 'start %s\n' "$id" >>"$ECHO_ORDER_LOG"
printf '%s\n' "$request" | "$ECHO_REAL_SOURCE"
printf 'end %s\n' "$id" >>"$ECHO_ORDER_LOG"
"#,
    )?;
    let order = root.join("order");
    let output = command(&tree, &root.join("state"))?
        .env(
            "PATH",
            format!("{}:{}", root.display(), fixture_path()?.display()),
        )
        .env("ECHO_ORDER_LOG", &order)
        .env(
            "ECHO_REAL_SOURCE",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ctx-source-echo"),
        )
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()?;
    let events = fs::read_to_string(&order)?;
    remove_scratch(&root)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(events, "start first\nend first\nstart second\nend second\n");
    Ok(())
}

#[test]
fn a_source_that_cannot_be_prepared_runs_no_source() -> Result<()> {
    let root = scratch("prepare-before-running")?;
    let tree = concurrent_sources_tree(&root, true, 1.0, 0.0)?;
    let state = root.join("state");
    let sources = state.join("example/sources");
    fs::create_dir_all(&sources)?;
    fs::write(sources.join("second"), "not a directory")?;
    let request = root.join("request.json");
    let output = command(&tree, &state)?
        .env("ECHO_REQUEST_OUT", &request)
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()?;
    let ran = request.exists();
    remove_scratch(&root)?;
    assert!(!output.status.success());
    assert!(
        !ran,
        "the first source ran before the second failed preparation"
    );
    Ok(())
}

#[test]
fn a_failed_source_beside_a_slow_one_holds_only_its_own_cursor() -> Result<()> {
    let root = scratch("one-source-fails")?;
    let tree = concurrent_sources_tree(&root, true, 1.0, 0.0)?;
    let state = root.join("state");
    let output = command(&tree, &state)?
        .env(
            "PATH",
            format!("{}:{}", root.display(), fixture_path()?.display()),
        )
        .env("ECHO_FAIL_STREAM", "C0EXAMPLE02")
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()?;
    let id = window_id(&output)?;
    let data = state.join("example");
    let records = fs::read_to_string(data.join("windows").join(&id).join("records.jsonl"))?;
    let manifest: Value = serde_json::from_slice(&fs::read(
        data.join("windows").join(&id).join("manifest.json"),
    )?)?;
    let cursors: Value = serde_json::from_slice(&fs::read(data.join("cursors.json"))?)?;
    remove_scratch(&root)?;
    assert_eq!(output.status.code(), Some(1));
    assert!(records.contains("echo:C0EXAMPLE01/record"), "{records}");
    assert_eq!(
        manifest
            .pointer("/sources/first/status")
            .and_then(Value::as_str),
        Some("ok")
    );
    assert_eq!(
        manifest
            .pointer("/sources/second/streams/C0EXAMPLE02/status")
            .and_then(Value::as_str),
        Some("error")
    );
    assert_eq!(
        cursors
            .pointer("/sources/first/C0EXAMPLE01/cursor")
            .and_then(Value::as_str),
        Some("2026-10-25T18:00:00Z")
    );
    assert!(
        cursors.pointer("/sources/second/C0EXAMPLE02").is_none(),
        "{cursors}"
    );
    Ok(())
}

fn run_two_slack_sources(
    root: &Path,
    address: std::net::SocketAddr,
    storage: &support::fake_gcs::FakeGcs,
) -> Result<(Output, Value)> {
    let tree = tree(root)?;
    fs::write(tree.join("ctx.toml"), concat!(
        "version = 1\nid = \"example\"\n",
        "[[sources]]\nid = \"first\"\nkind = \"slack\"\nscheme = \"slack\"\nworkspace = \"example\"\n",
        "[[sources]]\nid = \"second\"\nkind = \"slack\"\nscheme = \"other-slack\"\nworkspace = \"example\"\n"
    ))?;
    // Refuse Web API connections locally after the real credential rotation.
    let output = command(&tree, &root.join("state"))?
        .env("CTX_LEASE_BUCKET", "example-bucket")
        .env("CTX_STORAGE_URL", storage.url())
        .env("GCE_METADATA_HOST", address.to_string())
        .env("CTX_SECRET_MANAGER_URL", format!("http://{address}"))
        .env("CTX_SECRET_SLACK", "projects/example/secrets/slack")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .args(["fetch", "--window-end", "2026-10-25T18:00:00Z"])
        .output()?;
    let id = window_id(&output)?;
    let manifest = serde_json::from_slice(&fs::read(
        root.join("state/example/windows")
            .join(id)
            .join("manifest.json"),
    )?)?;
    Ok((output, manifest))
}

fn slack_metadata_response() -> support::fake_http::Response {
    let token = "metadata-token";
    support::fake_http::Response::json(200, serde_json::json!({"access_token": token}).to_string())
}

fn slack_refresh_response() -> support::fake_http::Response {
    let access = "new-access";
    let refresh = "new-refresh";
    support::fake_http::Response::json(
        200,
        serde_json::json!({"access_token": access, "refresh_token": refresh, "expires_in":43200})
            .to_string(),
    )
}

#[test]
fn two_slack_sources_redeem_and_save_one_rotating_credential() -> Result<()> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde_json::json;
    use std::sync::{Arc, Condvar, Mutex};
    use support::fake_http::{self, Response};

    #[derive(Default)]
    struct State {
        credential: Value,
        reads: usize,
        refreshes: usize,
        saves: usize,
    }
    let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
    let serving = Arc::clone(&state);
    let address = fake_http::serve("Slack credential fixture", move |request, body| {
        let (lock, changed) = &*serving;
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/computeMetadata/v1/instance/service-accounts/default/token") => {
                Ok(slack_metadata_response())
            }
            ("GET", "/v1/projects/example/secrets/slack/versions/latest:access") => {
                let mut state = lock
                    .lock()
                    .map_err(|_| anyhow!("Slack fixture lock poisoned"))?;
                state.reads += 1;
                changed.notify_all();
                Ok(Response::json(
                    200,
                    json!({"payload":{"data": STANDARD.encode(state.credential.to_string())}})
                        .to_string(),
                ))
            }
            ("POST", "/token") => {
                let mut state = lock
                    .lock()
                    .map_err(|_| anyhow!("Slack fixture lock poisoned"))?;
                state.refreshes += 1;
                let (_state, _) = changed
                    .wait_timeout_while(state, Duration::from_secs(3), |state| state.reads < 2)
                    .map_err(|_| anyhow!("Slack fixture lock poisoned"))?;
                Ok(slack_refresh_response())
            }
            ("POST", "/v1/projects/example/secrets/slack:addVersion") => {
                let payload: Value = serde_json::from_slice(body)?;
                let encoded = payload
                    .pointer("/payload/data")
                    .and_then(Value::as_str)
                    .context("missing secret data")?;
                let credential: Value = serde_json::from_slice(&STANDARD.decode(encoded)?)?;
                let mut state = lock
                    .lock()
                    .map_err(|_| anyhow!("Slack fixture lock poisoned"))?;
                state.saves += 1;
                state.credential = credential;
                Ok(Response::json(200, r#"{"name":"version-2"}"#))
            }
            _ => Ok(Response::json(404, "{}")),
        }
    })?;
    state
        .0
        .lock()
        .map_err(|_| anyhow!("Slack fixture lock poisoned"))?
        .credential = json!({
        "access":"old-access", "refresh":"old-refresh", "expires":"2000-01-01T00:00:00Z",
        "client_id":"example-client", "token_url":format!("http://{address}/token"), "resource":"example"
    });
    let storage = support::fake_gcs::FakeGcs::start()?;
    let root = scratch("slack-rotation-lane")?;
    let (output, manifest) = run_two_slack_sources(&root, address, &storage)?;
    let state = state
        .0
        .lock()
        .map_err(|_| anyhow!("Slack fixture lock poisoned"))?;
    assert_eq!(
        state.refreshes,
        1,
        "credential refresh count: {manifest}, {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        state.saves, 1,
        "the rotated credential was saved more than once"
    );
    assert_eq!(
        state.credential.get("refresh").and_then(Value::as_str),
        Some("new-refresh")
    );
    assert!(manifest
        .pointer("/sources/first")
        .is_some_and(Value::is_object));
    assert!(manifest
        .pointer("/sources/second")
        .is_some_and(Value::is_object));
    drop(state);
    remove_scratch(&root)?;
    Ok(())
}
