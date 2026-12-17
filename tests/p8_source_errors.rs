#[path = "support/echo_env.rs"]
mod echo_env;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use ctx_memory::{record::Record, store::Store};
use echo_env::clear_echo_environment;
use serde_json::Value;

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

fn scratch(label: &str) -> Result<PathBuf> {
    let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-{label}-test-{}-{suffix}",
        std::process::id()
    ));
    std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

fn remove_scratch(path: &Path) -> Result<()> {
    std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

fn binary() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
}

fn fixture_path() -> Result<PathBuf> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let inherited = std::env::var("PATH").context("PATH is not set")?;
    Ok(PathBuf::from(format!("{}:{inherited}", fixtures.display())))
}

fn tree(root: &Path, document: Option<&str>) -> Result<PathBuf> {
    let tree = root.join("tree");
    std::fs::create_dir(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n",
    )?;
    if let Some(document) = document {
        std::fs::write(tree.join("decision.md"), document)?;
    }
    Ok(tree)
}

#[test]
fn live_resolve_source_failure_exits_one_and_is_per_pointer() -> Result<()> {
    let root = scratch("resolve-source-error")?;
    let tree = tree(&root, None)?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let mut command = binary();
    command
        .args(["--json", "--memory", tree_text, "resolve", "echo:x"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("PATH", fixture_path()?)
        .env("ECHO_EXIT", "1");
    clear_echo_environment(&mut command);
    command.env("ECHO_EXIT", "1");
    let output = command.output().context("running failed live resolve")?;
    remove_scratch(&root)?;

    assert_eq!(output.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    let error = value
        .get("data")
        .and_then(|data| data.get("results"))
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .and_then(|result| result.get("error"))
        .and_then(Value::as_str)
        .context("resolve response reports a source error")?;
    assert!(error.contains("exit 1"));
    Ok(())
}

#[test]
fn live_cite_source_failure_exits_one_and_is_reported_per_pointer() -> Result<()> {
    let root = scratch("cite-source-error")?;
    let tree = tree(
        &root,
        Some("---\ntype: decision\nquote: \"echo\"\n---\necho:x\n"),
    )?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let mut command = binary();
    command
        .args(["--json", "--memory", tree_text, "cite", "verify", "--live"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("PATH", fixture_path()?)
        .env("ECHO_EXIT", "1");
    clear_echo_environment(&mut command);
    command.env("ECHO_EXIT", "1");
    let output = command
        .output()
        .context("running failed live cite verification")?;
    remove_scratch(&root)?;

    assert_eq!(output.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    let why = value
        .get("data")
        .and_then(|data| data.get("broken"))
        .and_then(Value::as_array)
        .and_then(|broken| broken.first())
        .and_then(|entry| entry.get("why"))
        .and_then(Value::as_str)
        .context("citation response reports a source error")?;
    assert!(why.contains("exit 1"));
    Ok(())
}

#[test]
fn store_only_verify_does_not_assume_external_builtin_named_schemes_are_verbatim() -> Result<()> {
    let root = scratch("external-slack-scheme")?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"slack\"\n",
    )?;
    std::fs::write(
        tree.join("decision.md"),
        "---\ntype: decision\nquote: \"stored text\"\n---\nslack:C0EXAMPLE01/1700000000.000001\n",
    )?;
    let timestamp = DateTime::parse_from_rfc3339("2023-11-14T22:13:20Z")?.with_timezone(&Utc);
    let store = Store::open(
        &root.join("state/example/store.sqlite3"),
        &root.join("state/example/sources.json"),
        &root.join("state/example/resolved"),
    )?;
    store.put_all(
        "echo",
        &[Record {
            pointer: "slack:C0EXAMPLE01/1700000000.000001".to_owned(),
            stream: "C0EXAMPLE01".to_owned(),
            ts: timestamp,
            label: None,
            author: None,
            author_id: None,
            thread: None,
            title: None,
            url: None,
            text: "stored text".to_owned(),
            aliases: Vec::new(),
            context: false,
            raw: Value::Null,
        }],
        timestamp,
    )?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--json", "--memory", tree_text, "cite", "verify"])
        .env("CTX_STATE_DIR", root.join("state"))
        .output()
        .context("running store-only citation verification")?;
    remove_scratch(&root)?;

    // A quote nothing could check fails `cite verify`, as it fails the writer.
    assert_eq!(output.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    let data = value
        .get("data")
        .context("citation verification has data")?;
    assert_eq!(data.get("checked").and_then(Value::as_u64), Some(0));
    assert_eq!(
        data.get("skipped")
            .and_then(|skipped| skipped.get("slack"))
            .and_then(Value::as_u64),
        Some(1)
    );
    Ok(())
}

/// A fetch's text output, which is what the fetch job's log holds, says why a source failed on
/// that source's line, and says the same as the JSON envelope does.
#[test]
fn fetch_text_output_says_why_a_source_failed() -> Result<()> {
    let root = scratch("fetch-source-error-text")?;
    let tree = tree(&root, None)?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let run = |json: bool| -> Result<std::process::Output> {
        let mut command = binary();
        clear_echo_environment(&mut command);
        if json {
            command.arg("--json");
        }
        command
            .args(["--memory", tree_text, "fetch"])
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env("PATH", fixture_path()?)
            .env("ECHO_EXIT", "1")
            .output()
            .context("running a fetch whose source fails")
    };
    let text = run(false)?;
    let json = run(true)?;
    remove_scratch(&root)?;

    assert_eq!(text.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&json.stdout)?;
    let why = value
        .pointer("/data/sources/echo/error")
        .and_then(Value::as_str)
        .context("the JSON envelope names why the source failed")?;
    let stdout = String::from_utf8(text.stdout)?;
    assert!(
        stdout
            .lines()
            .any(|line| line == format!("echo: error: {why}")),
        "no line says why the source failed: {stdout:?}"
    );
    Ok(())
}

/// A source can run and still hold a stream that failed; the fetch's text output names that
/// stream and why it failed on a line of its own, as the JSON envelope's manifest does.
#[test]
fn fetch_text_output_says_why_a_stream_failed() -> Result<()> {
    let root = scratch("fetch-stream-error-text")?;
    let tree = tree(&root, None)?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let run = |json: bool| -> Result<std::process::Output> {
        let mut command = binary();
        clear_echo_environment(&mut command);
        if json {
            command.arg("--json");
        }
        command
            .args(["--memory", tree_text, "fetch"])
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env("PATH", fixture_path()?)
            .env("ECHO_FAIL_STREAM", "C0EXAMPLE01")
            .output()
            .context("running a fetch whose stream fails")
    };
    let text = run(false)?;
    let json = run(true)?;
    remove_scratch(&root)?;

    assert_eq!(text.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&json.stdout)?;
    let why = value
        .pointer("/data/sources/echo/streams/C0EXAMPLE01/error")
        .and_then(Value::as_str)
        .context("the JSON envelope names why the stream failed")?;
    let stdout = String::from_utf8(text.stdout)?;
    assert!(
        stdout
            .lines()
            .any(|line| line == format!("  stream C0EXAMPLE01: error: {why}")),
        "no line says why the stream failed: {stdout:?}"
    );
    Ok(())
}

/// A text-mode fetch of the echo source under `root`, with `environment` set for the source.
fn fetch_echo(
    root: &Path,
    tree: &Path,
    environment: &[(&str, &str)],
) -> Result<std::process::Output> {
    fetch_echo_with(root, tree, &[], environment)
}

/// [`fetch_echo`], with `global`, such as `--json`, before the command.
fn fetch_echo_with(
    root: &Path,
    tree: &Path,
    global: &[&str],
    environment: &[(&str, &str)],
) -> Result<std::process::Output> {
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let mut command = binary();
    clear_echo_environment(&mut command);
    command
        .args(global)
        .args(["--memory", tree_text, "fetch"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("PATH", fixture_path()?)
        .env_remove("CTX_EXCLUDE")
        .envs(environment.iter().copied());
    command
        .output()
        .context("running a fetch of the echo source")
}

/// A fetch that fails after a source ran, here because the data directory's list of verbatim
/// sources is of a version this build does not read, still writes the job log's lines of that
/// source: the warnings and errors the window would not have carried whole are said nowhere
/// else. Its own error is the job log's too: with `--json`, its answer on standard output says
/// only that the fetch failed, since an error's words come from wherever it arose, and standard
/// error says why. Control: the text-mode fetch's standard error says why as well.
#[test]
fn a_fetch_that_fails_after_a_source_ran_still_says_what_it_withheld() -> Result<()> {
    for json in [false, true] {
        let root = scratch(&format!("fetch-fails-after-source-{json}"))?;
        let tree = tree(&root, None)?;
        std::fs::create_dir_all(root.join("data"))?;
        std::fs::write(
            root.join("data/sources.json"),
            r#"{"version": 2, "sources": {}}"#,
        )?;
        let global: &[&str] = if json { &["--json"] } else { &[] };
        let output = fetch_echo_with(
            &root,
            &tree,
            global,
            &[("ECHO_WARNING", "skipped echo:C0EXAMPLE01/private-plan")],
        );
        remove_scratch(&root)?;
        let output = output?;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;

        assert_eq!(output.status.code(), Some(2), "{stdout}{stderr}");
        assert!(
            stderr.lines().any(|line| line
                .starts_with("ctx fetch: not in the window: source echo")
                && line.contains("skipped echo:C0EXAMPLE01/private-plan")),
            "json {json}: {stderr}"
        );
        assert!(
            stderr.contains("unsupported source metadata version 2"),
            "json {json}: {stderr}"
        );
        if json {
            let answer: Value = serde_json::from_str(&stdout)?;
            assert_eq!(
                answer.pointer("/error/message").and_then(Value::as_str),
                Some("the fetch failed; its standard error says why"),
                "{stdout}"
            );
        }
    }
    Ok(())
}

/// The manifest of the one window a fetch under `root` published, as its file holds it.
fn published_manifest(root: &Path) -> Result<String> {
    let windows = root.join("data/windows");
    let mut manifests = Vec::new();
    for entry in
        std::fs::read_dir(&windows).with_context(|| format!("listing {}", windows.display()))?
    {
        let manifest = entry?.path().join("manifest.json");
        if manifest.is_file() {
            manifests.push(manifest);
        }
    }
    let [manifest] = manifests.as_slice() else {
        anyhow::bail!(
            "{} holds {} windows, not one",
            windows.display(),
            manifests.len()
        );
    };
    std::fs::read_to_string(manifest).with_context(|| format!("reading {}", manifest.display()))
}

/// Each output of a fetch that names `secret`: of the window's manifest and the fetch's standard
/// output, the two an ingest reads.
fn naming<'a>(secret: &str, manifest: &'a str, stdout: &'a str) -> Vec<&'static str> {
    [("manifest.json", manifest), ("stdout", stdout)]
        .into_iter()
        .filter(|(_, text)| text.contains(secret))
        .map(|(output, _)| output)
        .collect()
}

/// An external source's warning is its own words, which can name anything, an item the
/// deployment excludes among them: the window's manifest and the fetch's standard output carry
/// none of them, and its standard error, the job log, carries the warning whole. Control: the
/// manifest still says that the stream warned.
#[test]
fn an_external_sources_warning_reaches_the_job_log_and_not_the_window() -> Result<()> {
    let root = scratch("fetch-external-warning")?;
    let tree = tree(&root, None)?;
    let output = fetch_echo(
        &root,
        &tree,
        &[("ECHO_WARNING", "skipped echo:C0EXAMPLE01/private-plan")],
    )?;
    let manifest = published_manifest(&root);
    remove_scratch(&root)?;
    let manifest = manifest?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(output.status.success(), "{stdout}{stderr}");
    assert_eq!(
        naming("private-plan", &manifest, &stdout),
        Vec::<&str>::new(),
        "{manifest}\n{stdout}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("source echo stream C0EXAMPLE01")
                && line.contains("skipped echo:C0EXAMPLE01/private-plan")),
        "{stderr}"
    );
    let warnings: Value = serde_json::from_str(&manifest)?;
    assert!(
        warnings
            .get("warnings")
            .and_then(Value::as_array)
            .is_some_and(|warnings| warnings
                .iter()
                .filter_map(Value::as_str)
                .any(|warning| warning.starts_with("source echo stream C0EXAMPLE01: "))),
        "the window does not say the stream warned: {manifest}"
    );
    Ok(())
}

/// A source-protocol error quotes what the source sent: a record pointer the session refused
/// fails the source and each of its unfinished streams with that pointer in the cause. The
/// manifest's `sources.echo.error` and its stream's `error`, and the fetch's standard output,
/// which prints them, name no such pointer; the job log names it. Control: the manifest and the
/// exit status still say the source and its stream failed.
#[test]
fn a_protocol_error_quoting_a_sources_pointer_reaches_the_job_log_and_not_the_window() -> Result<()>
{
    let root = scratch("fetch-protocol-error")?;
    let tree = tree(&root, None)?;
    let output = fetch_echo(&root, &tree, &[("ECHO_BAD_SCHEME", "1")])?;
    let manifest = published_manifest(&root);
    remove_scratch(&root)?;
    let manifest = manifest?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;

    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert_eq!(
        naming("other:C0EXAMPLE01/record", &manifest, &stdout),
        Vec::<&str>::new(),
        "{manifest}\n{stdout}"
    );
    assert!(
        stderr.lines().any(|line| line.contains("source echo")
            && line.contains("record pointer other:C0EXAMPLE01/record")),
        "{stderr}"
    );
    let value: Value = serde_json::from_str(&manifest)?;
    for status in [
        "/sources/echo/status",
        "/sources/echo/streams/C0EXAMPLE01/status",
    ] {
        assert_eq!(
            value.pointer(status).and_then(Value::as_str),
            Some("error"),
            "{status}: {manifest}"
        );
    }
    for error in [
        "/sources/echo/error",
        "/sources/echo/streams/C0EXAMPLE01/error",
    ] {
        assert!(
            value.pointer(error).and_then(Value::as_str).is_some(),
            "{error}: {manifest}"
        );
    }
    Ok(())
}

/// An external source that fails says why on its own standard error, which the fetch quotes:
/// the manifest and the fetch's standard output carry none of it, and the job log does.
/// Control: the manifest still says the source failed.
#[test]
fn an_external_sources_failure_reaches_the_job_log_and_not_the_window() -> Result<()> {
    let root = scratch("fetch-external-failure")?;
    let tree = tree(&root, None)?;
    let output = fetch_echo(
        &root,
        &tree,
        &[
            ("ECHO_EXIT", "1"),
            (
                "ECHO_STDERR",
                "could not read echo:C0EXAMPLE01/private-plan",
            ),
        ],
    )?;
    let manifest = published_manifest(&root);
    remove_scratch(&root)?;
    let manifest = manifest?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;

    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert_eq!(
        naming("private-plan", &manifest, &stdout),
        Vec::<&str>::new(),
        "{manifest}\n{stdout}"
    );
    assert!(
        stderr.lines().any(|line| line.contains("source echo")
            && line.contains("could not read echo:C0EXAMPLE01/private-plan")),
        "{stderr}"
    );
    let value: Value = serde_json::from_str(&manifest)?;
    assert_eq!(
        value
            .pointer("/sources/echo/status")
            .and_then(Value::as_str),
        Some("error"),
        "{manifest}"
    );
    Ok(())
}

/// The mode of `path`, its permission bits.
fn mode(path: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    Ok(std::fs::metadata(path)
        .with_context(|| format!("reading the mode of {}", path.display()))?
        .permissions()
        .mode()
        & 0o777)
}

/// The sources' state, the cursors and the lags can name what the deployment excludes, and no
/// session reads them: a fetch writes `cursors.json` and `lag.json` for its own user alone, and
/// closes to every other user a file under `sources/` an earlier build or a source left open, as
/// it found it. Its own user reads them still: the next fetch moves on from the cursor the first
/// wrote. Control: a window's files keep the mode any file the fetch's user makes has.
#[test]
fn the_fetch_keeps_its_state_from_other_users() -> Result<()> {
    let root = scratch("fetch-private-state")?;
    let tree = tree(&root, None)?;
    let data = root.join("data");
    let left_open = data.join("sources/echo/left-open.json");
    std::fs::create_dir_all(data.join("sources/echo"))?;
    std::fs::write(&left_open, "{}")?;
    std::fs::write(data.join("lag.json"), r#"{"version":1,"sources":{}}"#)?;
    let reference = root.join("reference");
    std::fs::write(&reference, "")?;
    let result = (|| -> Result<_> {
        use std::os::unix::fs::PermissionsExt as _;
        for path in [&left_open, &data.join("lag.json")] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
        }
        let first = fetch_echo_with(&root, &tree, &["--json"], &[])?;
        let manifest: Value = serde_json::from_str(&published_manifest(&root)?)?;
        let window = data.join("windows").read_dir()?.find_map(|entry| {
            entry
                .ok()
                .map(|entry| entry.path())
                .filter(|path| path.join("manifest.json").is_file())
        });
        let modes = [
            mode(&left_open)?,
            mode(&data.join("cursors.json"))?,
            mode(&data.join("lag.json"))?,
        ];
        let window_mode = mode(&window.context("no window")?.join("manifest.json"))?;
        let second = fetch_echo_with(&root, &tree, &["--json"], &[])?;
        Ok((
            first,
            manifest,
            modes,
            window_mode,
            second,
            mode(&reference)?,
        ))
    })();
    let second_manifests = std::fs::read_dir(data.join("windows"))
        .map(|entries| {
            entries
                .filter_map(std::result::Result::ok)
                .filter_map(|entry| {
                    std::fs::read_to_string(entry.path().join("manifest.json")).ok()
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    remove_scratch(&root)?;
    let (first, manifest, modes, window_mode, second, reference) = result?;

    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(modes, [0o600; 3], "left open, cursors, lag");
    assert_eq!(window_mode, reference, "the window's manifest");
    // The second fetch read the cursor the first wrote, from a file only their user can read.
    let proposed = manifest
        .pointer("/sources/echo/streams/C0EXAMPLE01/cursor_next")
        .and_then(Value::as_str)
        .context("the first window proposes a cursor")?;
    assert!(
        second_manifests.iter().any(|text| {
            serde_json::from_str::<Value>(text).is_ok_and(|later| {
                later
                    .pointer("/sources/echo/streams/C0EXAMPLE01/cursor_used")
                    .and_then(Value::as_str)
                    == Some(proposed)
            })
        }),
        "no later window used the cursor {proposed}: {second_manifests:?}"
    );
    Ok(())
}
