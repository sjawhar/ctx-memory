//! A GitHub source configured with a pointer scheme of its own (`scheme = "gh-alt"`) names
//! every record it fetches under that scheme, and keeps the stream ids and cursors of the
//! default `github` scheme.
//!
//! These checks run the real `ctx fetch` against a loopback GitHub that answers one
//! repository's listings ([`support::fake_http::FakeHttp`]), with the App key of
//! [`support::fake_github`]. The repository holds an issue with a comment, a pull request with
//! a review and a review comment, and one commit, so one fetch reads every kind of record.
//!
//! Each test is at the top level of this file, in no module, so `cargo test <name> -- --exact`
//! selects it by its bare name.

mod support;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use support::fake_github::FakeGithub;
use support::fake_http::FakeHttp;
use support::{remove_scratch, scratch};

/// The source's id, the same in every run.
const SOURCE: &str = "github";
/// The pointer scheme the second run configures.
const SCHEME: &str = "gh-alt";
const INSTALLATION: u64 = 1_000_002;
const OWNER: &str = "example-org";
const NAME: &str = "scheme-check";
/// The repository's stream, whatever the pointer scheme.
const STREAM: &str = "github:example-org/scheme-check";
/// The one commit on `main`.
const SHA: &str = "c0ffee1234567890abcdef1234567890abcdef12";
const WINDOW_END: &str = "2026-10-27T00:00:00Z";
/// The variable that names a `ctx` built from the commit before the repair.
const PRE_REPAIR_CTX: &str = "CTX_TEST_PRE_REPAIR_CTX";
/// Each kind of record the repository yields, in sorted order.
const KINDS: [&str; 6] = [
    "commit",
    "issue",
    "issue comment",
    "pull request",
    "review",
    "review comment",
];

/// A GitHub whose one installation covers `example-org/scheme-check`: issue #1 with comment
/// 9001, pull request #2 with review 7001 and review comment 8001, and commit [`SHA`] at the
/// head of `main`. Every path answers the same on each request, so two runs read the same.
fn github() -> Result<FakeHttp> {
    let api = FakeHttp::start()?;
    let repo = format!("/repos/{OWNER}/{NAME}");
    let html = format!("https://github.com/{OWNER}/{NAME}");
    let answers = [
        (
            format!("/app/installations/{INSTALLATION}/access_tokens"),
            201,
            json!({ "token": "ghs_example", "expires_at": "2099-01-01T00:00:00Z" }),
        ),
        (
            "/installation/repositories".to_owned(),
            200,
            json!({
                "total_count": 1,
                "repositories": [
                    { "id": 1008, "full_name": format!("{OWNER}/{NAME}"), "default_branch": "main" }
                ],
            }),
        ),
        (
            format!("{repo}/issues"),
            200,
            json!([
                {
                    "id": 5001,
                    "number": 1,
                    "title": "An issue",
                    "body": "the issue body",
                    "user": { "login": "ada", "id": 1 },
                    "html_url": format!("{html}/issues/1"),
                    "updated_at": "2026-10-26T10:00:00Z",
                },
                {
                    "id": 5002,
                    "number": 2,
                    "title": "A pull request",
                    "body": "the pull request body",
                    "user": { "login": "bob", "id": 2 },
                    "html_url": format!("{html}/pull/2"),
                    "pull_request": { "html_url": format!("{html}/pull/2") },
                    "updated_at": "2026-10-26T11:00:00Z",
                },
            ]),
        ),
        (
            format!("{repo}/issues/1/comments"),
            200,
            json!([{
                "id": 9001,
                "body": "an issue comment",
                "user": { "login": "bob", "id": 2 },
                "html_url": format!("{html}/issues/1#issuecomment-9001"),
                "created_at": "2026-10-26T10:00:00Z",
                "updated_at": "2026-10-26T10:00:00Z",
            }]),
        ),
        (format!("{repo}/issues/2/comments"), 200, json!([])),
        (
            format!("{repo}/pulls/2/reviews"),
            200,
            json!([{
                "id": 7001,
                "state": "APPROVED",
                "body": "a review",
                "user": { "login": "ada", "id": 1 },
                "html_url": format!("{html}/pull/2#pullrequestreview-7001"),
                "submitted_at": "2026-10-26T11:00:00Z",
            }]),
        ),
        (
            format!("{repo}/pulls/2/comments"),
            200,
            json!([{
                "id": 8001,
                "body": "a review comment",
                "user": { "login": "ada", "id": 1 },
                "html_url": format!("{html}/pull/2#discussion_r8001"),
                "created_at": "2026-10-26T11:00:00Z",
                "updated_at": "2026-10-26T11:00:00Z",
            }]),
        ),
        // The head (`sha=main&per_page=1`) and the head's history since the stored time both
        // list the one commit.
        (
            format!("{repo}/commits"),
            200,
            json!([{
                "sha": SHA,
                "html_url": format!("{html}/commit/{SHA}"),
                "commit": {
                    "message": "a commit",
                    "author": { "name": "Ada", "date": "2026-10-26T09:00:00Z" },
                    "committer": { "date": "2026-10-26T09:00:00Z" },
                },
                "author": { "login": "ada", "id": 1 },
            }]),
        ),
    ];
    for (path, status, body) in answers {
        api.json(&path, status, &body.to_string())?;
    }
    Ok(api)
}

/// Runs `program` as `ctx --json fetch` of the window that ends at [`WINDOW_END`], on a tree of
/// its own under `root` whose one source reads [`INSTALLATION`], with `scheme` when one is
/// given, and with no exclusion setting.
fn fetch(program: &OsStr, api: &FakeHttp, root: &Path, scheme: Option<&str>) -> Result<Output> {
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree).with_context(|| format!("creating {}", tree.display()))?;
    let scheme = scheme.map_or_else(String::new, |scheme| format!("scheme = \"{scheme}\"\n"));
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"{SOURCE}\"\nkind = \"github\"\n{scheme}installations = [{INSTALLATION}]\n"
        ),
    )?;
    let mut command = Command::new(program);
    command
        .arg("--memory")
        .arg(&tree)
        .args(["--json", "fetch", "--window-end", WINDOW_END])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CTX_GITHUB_API", api.url(""))
        .env("CTX_CREDENTIAL_GITHUB_APP", FakeGithub::app_credential());
    for name in [
        "CTX_SERVER",
        "CTX_MEMORY",
        "CTX_MEMORY_REMOTE",
        "CTX_EXCLUDE",
        "CTX_LEASE_BUCKET",
        "CLOUD_RUN_JOB",
        "CTX_EMBED_MODEL",
        "CTX_GITHUB_INSTALLATIONS",
        "CTX_GITHUB_EXCLUDE_REPOSITORY_IDS",
        "CTX_SECRET_GITHUB_APP",
        "CTX_SECRET_GITHUB_TOKENS",
        "CTX_CREDENTIAL_GITHUB_APP_FILE",
    ] {
        command.env_remove(name);
    }
    command.output().context("running ctx fetch")
}

/// Everything a run printed, standard output first, for a failure message.
fn says(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The JSON a `ctx --json fetch` printed.
fn printed(output: &Output) -> Result<Value> {
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("decoding what ctx fetch printed: {}", says(output)))
}

/// Each line of the `records.jsonl` of the window `printed` names, under `root`'s data
/// directory.
fn window_lines(root: &Path, printed: &Value) -> Result<Vec<Value>> {
    let window = printed
        .pointer("/data/window")
        .and_then(Value::as_str)
        .context("the fetch printed no window")?;
    let path = root.join("data/windows").join(window).join("records.jsonl");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    text.lines()
        .map(|line| serde_json::from_str(line).with_context(|| format!("decoding {line}")))
        .collect()
}

fn read_json(path: &Path) -> Result<Value> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("decoding {}", path.display()))
}

/// What one successful fetch left: what it printed, its window's records, the `cursors.json`
/// it wrote, and the GitHub source's own `state.json`.
struct Written {
    says: String,
    printed: Value,
    lines: Vec<Value>,
    cursors: Value,
    state: Value,
}

impl Written {
    /// Reads what the fetch under `root` left, once it succeeded.
    fn read(root: &Path, output: &Output, run: &str) -> Result<Self> {
        let says = says(output);
        ensure!(output.status.success(), "the {run} fetch failed: {says}");
        let printed = printed(output)?;
        let lines = window_lines(root, &printed)?;
        let data = root.join("data");
        Ok(Self {
            says,
            printed,
            lines,
            cursors: read_json(&data.join("cursors.json"))?,
            state: read_json(&data.join("sources").join(SOURCE).join("state.json"))?,
        })
    }

    /// The pointer of each record, in the window's order.
    fn pointers(&self) -> Vec<Option<&str>> {
        self.lines
            .iter()
            .map(|line| line.pointer("/record/pointer").and_then(Value::as_str))
            .collect()
    }

    /// The kind of each record, sorted.
    fn kinds(&self) -> Result<Vec<&'static str>> {
        let mut kinds = self
            .lines
            .iter()
            .map(|line| line.get("record").and_then(kind))
            .collect::<Option<Vec<_>>>()
            .with_context(|| format!("a record of no known kind: {:?}", self.lines))?;
        kinds.sort_unstable();
        Ok(kinds)
    }

    /// The streams the source's manifest entry names.
    fn streams(&self) -> Option<Vec<&String>> {
        self.printed
            .pointer(&format!("/data/sources/{SOURCE}/streams"))
            .and_then(Value::as_object)
            .map(|streams| streams.keys().collect())
    }
}

/// What kind of item `record` is, by its pointer's form after the scheme, and by its label for
/// an issue or a pull request.
fn kind(record: &Value) -> Option<&'static str> {
    let pointer = record.get("pointer")?.as_str()?;
    let (_, locator) = pointer.split_once(':')?;
    let repository = format!("{OWNER}/{NAME}");
    let rest = locator.strip_prefix(repository.as_str())?;
    if rest.starts_with('@') {
        return Some("commit");
    }
    let item = rest.strip_prefix('#')?;
    Some(if item.contains("/review-comment/") {
        "review comment"
    } else if item.contains("/review/") {
        "review"
    } else if item.contains("/comment/") {
        "issue comment"
    } else if record.get("label")?.as_str()? == "pull_request" {
        "pull request"
    } else {
        "issue"
    })
}

/// A window line keyed by its record's pointer, with the pointer's leading `github:` replaced by
/// [`SCHEME`]`:` when `rescheme`, and nothing else changed.
fn keyed(line: &Value, rescheme: bool) -> Result<(String, Value)> {
    let mut line = line.clone();
    let slot = line
        .pointer_mut("/record/pointer")
        .with_context(|| format!("a line with no pointer: {line}"))?;
    let pointer = slot.as_str().context("a pointer that is not text")?.to_owned();
    let pointer = if rescheme {
        let locator = pointer
            .strip_prefix("github:")
            .with_context(|| format!("{pointer} does not start with github:"))?;
        format!("{SCHEME}:{locator}")
    } else {
        pointer
    };
    *slot = Value::String(pointer.clone());
    Ok((pointer, line))
}

/// One fetch with the default scheme and one with `scheme = "gh-alt"`, each with its own tree
/// and data directory and the same source id: both store every kind of record, the gh-alt run's
/// records are the default run's with only the pointer's scheme changed, and both write the
/// same stream ids and cursors.
#[test]
fn configured_scheme_covers_every_record_kind() -> Result<()> {
    let api = github()?;
    let ctx = OsStr::new(env!("CARGO_BIN_EXE_ctx"));
    let default_root = scratch("github-scheme-default")?;
    let alt_root = scratch("github-scheme-alt")?;
    let default = fetch(ctx, &api, &default_root, None)
        .and_then(|output| Written::read(&default_root, &output, "default"));
    let alt = fetch(ctx, &api, &alt_root, Some(SCHEME))
        .and_then(|output| Written::read(&alt_root, &output, SCHEME));
    remove_scratch(&default_root)?;
    remove_scratch(&alt_root)?;
    let (default, alt) = (default?, alt?);

    for (run, written) in [("default", &default), (SCHEME, &alt)] {
        assert!(
            !written.says.contains("source scheme") && !written.says.contains("is invalid"),
            "the {run} fetch refused a record: {}",
            written.says
        );
        assert_eq!(
            written.printed.pointer("/data/exit_status"),
            Some(&json!("ok")),
            "the {run} fetch: {}",
            written.says
        );
        assert_eq!(written.kinds()?, KINDS, "the {run} fetch's records");
    }
    let prefixed = |written: &Written, prefix: &str| {
        written
            .pointers()
            .iter()
            .all(|pointer| pointer.is_some_and(|pointer| pointer.starts_with(prefix)))
    };
    assert!(prefixed(&default, "github:"), "{:?}", default.pointers());
    assert!(prefixed(&alt, "gh-alt:"), "{:?}", alt.pointers());

    // Each gh-alt record is the default run's record with only its pointer's scheme changed:
    // the same set and count, and every other field (stream, ts, label, author, author_id,
    // thread, title, url, text, aliases, context, raw) and the source equal.
    let expected = default
        .lines
        .iter()
        .map(|line| keyed(line, true))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let stored = alt
        .lines
        .iter()
        .map(|line| keyed(line, false))
        .collect::<Result<BTreeMap<_, _>>>()?;
    assert_eq!(alt.lines.len(), default.lines.len());
    assert_eq!(expected.len(), default.lines.len(), "a pointer repeats");
    assert_eq!(stored, expected);

    // The stream ids and the cursors stay the default scheme's.
    assert_eq!(default.streams(), Some(vec![&STREAM.to_owned()]));
    assert_eq!(alt.streams(), default.streams());
    assert_eq!(
        default
            .cursors
            .get("sources")
            .and_then(|sources| sources.get(SOURCE))
            .and_then(|streams| streams.get(STREAM))
            .and_then(|cursor| cursor.get("cursor")),
        Some(&json!(format!("feed={WINDOW_END},head={SHA}@{WINDOW_END}"))),
        "{}",
        default.cursors
    );
    assert_eq!(alt.cursors, default.cursors, "cursors.json differs");
    assert_eq!(
        alt.printed.pointer("/data/sources"),
        default.printed.pointer("/data/sources"),
        "the stream results differ"
    );
    assert_eq!(
        alt.printed.pointer("/data/cursors"),
        default.printed.pointer("/data/cursors"),
        "the cursor moves differ"
    );
    assert_eq!(alt.state, default.state, "the GitHub source's state differs");
    Ok(())
}

/// The build before the repair names a gh-alt source's records `github:…`, so the fetch's
/// protocol check refuses the first one: the source and its stream fail with that error in what
/// `ctx --json fetch` prints, the window stores no record, and `ctx` exits 1.
#[test]
#[ignore = "runs the ctx that CTX_TEST_PRE_REPAIR_CTX names, built from the commit before the repair"]
fn pre_repair_build_rejects_the_custom_scheme() -> Result<()> {
    let program = std::env::var_os(PRE_REPAIR_CTX)
        .filter(|value| !value.is_empty())
        .with_context(|| {
            format!("set {PRE_REPAIR_CTX} to the path of a ctx built from the commit before the repair")
        })?;
    let api = github()?;
    let root = scratch("github-scheme-pre-repair")?;
    let run = fetch(&program, &api, &root, Some(SCHEME)).and_then(|output| {
        let printed = printed(&output)?;
        let lines = window_lines(&root, &printed)?;
        Ok((output, printed, lines))
    });
    remove_scratch(&root)?;
    let (output, printed, lines) = run?;

    let refusal =
        format!("record pointer github:{OWNER}/{NAME}#1 does not use source scheme {SCHEME}");
    assert_eq!(output.status.code(), Some(1), "{}", says(&output));
    assert_eq!(
        printed.pointer("/data/exit_status"),
        Some(&json!("error")),
        "{}",
        says(&output)
    );
    assert_eq!(
        printed.pointer(&format!("/data/sources/{SOURCE}")),
        Some(&json!({
            "kind": "github",
            "status": "error",
            "error": refusal,
            "streams": {
                STREAM: {
                    "status": "error",
                    "error": refusal,
                    "cursor_used": null,
                    "cursor_next": null,
                    "records": 0,
                    "label": null,
                    "owner": null,
                }
            },
        })),
        "{}",
        says(&output)
    );
    assert!(lines.is_empty(), "the window stored records: {lines:?}");
    Ok(())
}
