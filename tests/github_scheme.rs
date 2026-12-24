//! GitHub record pointers use the source's scheme; stream ids and cursors stay `github:`.
//! Each tree runs the real binary against its own loopback GitHub and request log.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use support::fake_github::FakeGithub;
use support::fake_http::{FakeHttp, Recorded};
use support::{remove_scratch, scratch};

const SOURCE: &str = "github";
const SCHEME: &str = "gh-alt";
const INSTALLATION: u64 = 1_000_002;
const OWNER: &str = "example-org";
const NAME: &str = "scheme-check";
const STREAM: &str = "github:example-org/scheme-check";
const SHA: &str = "c0ffee1234567890abcdef1234567890abcdef12";
const WINDOW_END: &str = "2026-10-27T00:00:00Z";
const EVENT_AT: &str = "2026-10-26T10:30:00Z";
const PERSON: &str = "example-person";
const KINDS: [&str; 7] = [
    "#<n>",
    "/comment/<id>",
    "/review/<id>",
    "/review-comment/<id>",
    "/review-request/<seconds>",
    "/assigned/<seconds>",
    "@<sha>",
];

fn github() -> Result<FakeHttp> {
    let api = FakeHttp::start()?;
    api.json(
        &format!("/app/installations/{INSTALLATION}/access_tokens"),
        201,
        &json!({"token": "ghs_example", "expires_at": "2099-01-01T00:00:00Z"}).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({"total_count": 1, "repositories": [{
            "id": 1008, "full_name": format!("{OWNER}/{NAME}"), "default_branch": "main",
        }]})
        .to_string(),
    )?;
    let repo = format!("/repos/{OWNER}/{NAME}");
    for (path, body) in rest_answers() {
        api.json(&format!("{repo}{path}"), 200, &body.to_string())?;
    }
    api.json(
        "/graphql",
        200,
        &json!({"data": {"repository": {"i0": issue_facts(), "i1": pull_facts()}}}).to_string(),
    )?;
    Ok(api)
}

fn rest_answers() -> Vec<(&'static str, Value)> {
    let html = format!("https://github.com/{OWNER}/{NAME}");
    vec![
        ("/issues", rest_issues()),
        (
            "/issues/1/comments",
            json!([{
                "id": 9001, "body": "an issue comment",
                "user": {"login": "bob", "id": 2, "type": "User"},
                "html_url": format!("{html}/issues/1#issuecomment-9001"),
                "created_at": "2026-10-26T10:00:00Z", "updated_at": "2026-10-26T10:00:00Z",
            }]),
        ),
        ("/issues/2/comments", json!([])),
        (
            "/pulls/2/reviews",
            json!([{
                "id": 7001, "state": "APPROVED", "body": "a review",
                "user": {"login": "ada", "id": 1, "type": "User"},
                "html_url": format!("{html}/pull/2#pullrequestreview-7001"),
                "submitted_at": "2026-10-26T11:00:00Z",
            }]),
        ),
        (
            "/pulls/2/comments",
            json!([{
                "id": 8001, "body": "a review comment",
                "user": {"login": "ada", "id": 1, "type": "User"},
                "html_url": format!("{html}/pull/2#discussion_r8001"),
                "created_at": "2026-10-26T11:00:00Z", "updated_at": "2026-10-26T11:00:00Z",
            }]),
        ),
        (
            "/commits",
            json!([{
                "sha": SHA, "html_url": format!("{html}/commit/{SHA}"),
                "commit": {
                    "message": "a commit",
                    "author": {"name": "Ada", "date": "2026-10-26T09:00:00Z"},
                    "committer": {"date": "2026-10-26T09:00:00Z"},
                },
                "author": {"login": "ada", "id": 1},
            }]),
        ),
    ]
}

fn rest_issues() -> Value {
    let html = format!("https://github.com/{OWNER}/{NAME}");
    json!([
        {
            "id": 5001, "number": 1, "title": "An issue", "body": "the issue body",
            "user": {"login": "ada", "id": 1, "type": "User"},
            "state": "open", "assignees": [{"login": PERSON}],
            "html_url": format!("{html}/issues/1"), "updated_at": "2026-10-26T10:00:00Z",
        },
        {
            "id": 5002, "number": 2, "title": "A pull request", "body": "the pull request body",
            "user": {"login": "ada", "id": 1, "type": "User"},
            "state": "open", "assignees": [],
            "html_url": format!("{html}/pull/2"),
            "pull_request": {"html_url": format!("{html}/pull/2")},
            "updated_at": "2026-10-26T11:00:00Z",
        },
    ])
}

fn connection(nodes: &Value) -> Value {
    json!({"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": nodes})
}

fn issue_facts() -> Value {
    json!({
        "__typename": "Issue", "number": 1, "state": "OPEN", "title": "An issue",
        "url": format!("https://github.com/{OWNER}/{NAME}/issues/1"),
        "assignees": connection(&json!([{"login": PERSON}])),
        "timelineItems": connection(&json!([{
            "__typename": "AssignedEvent", "createdAt": EVENT_AT,
            "actor": {"__typename": "User", "login": "ada"},
            "assignee": {"__typename": "User", "login": PERSON},
        }])),
    })
}

fn pull_facts() -> Value {
    let reviewer = json!({"__typename": "User", "login": PERSON});
    json!({
        "__typename": "PullRequest", "number": 2, "state": "OPEN", "isDraft": false,
        "title": "A pull request", "url": format!("https://github.com/{OWNER}/{NAME}/pull/2"),
        "headRefOid": SHA, "baseRefName": "main", "baseRef": null,
        "reviewDecision": "REVIEW_REQUIRED", "author": {"__typename": "User", "login": "ada"},
        "assignees": connection(&json!([])),
        "reviewRequests": connection(&json!([{"asCodeOwner": false, "requestedReviewer": reviewer}])),
        "timelineItems": connection(&json!([{
            "__typename": "ReviewRequestedEvent", "createdAt": EVENT_AT,
            "actor": {"__typename": "User", "login": "ada"}, "requestedReviewer": reviewer,
        }])),
    })
}

/// Fetch and resolve share the same isolated environment. The test process is unchanged.
fn command(root: &Path, api: &FakeHttp) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    for name in [
        "CTX_SERVER",
        "CTX_SERVER_AUDIENCE",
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
        "CTX_JSON",
        "CTX_IMPERSONATE_SA",
        "CTX_SECRET_MANAGER_URL",
        "CTX_STORAGE_URL",
        "CTX_IAM_CREDENTIALS_URL",
        "GCE_METADATA_HOST",
        "CTX_SESSION",
        "OMP_SESSION_ID",
        "PI_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
    ]
    .into_iter()
    .chain(ctx_memory::source::EXCLUSION_VARIABLES)
    {
        command.env_remove(name);
    }
    command
        .current_dir(root)
        .arg("--memory")
        .arg(root.join("tree"))
        .arg("--json")
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CTX_GITHUB_API", api.url(""))
        .env("CTX_CREDENTIAL_GITHUB_APP", FakeGithub::app_credential());
    command
}

fn fetch(
    api: &FakeHttp,
    root: &Path,
    scheme: Option<&str>,
    ruled: bool,
    exclude: &[&str],
) -> Result<Output> {
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree).with_context(|| format!("creating {}", tree.display()))?;
    let scheme = scheme.map_or_else(String::new, |scheme| format!("scheme = \"{scheme}\"\n"));
    let rule = if ruled {
        "person_login = \"example-person\"\n"
    } else {
        ""
    };
    let exclusions = serde_json::to_string(exclude)?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"example\"\n\n[ingest]\nexclude = {exclusions}\n\n[[sources]]\nid = \"{SOURCE}\"\nkind = \"github\"\n{scheme}{rule}installations = [{INSTALLATION}]\n"
        ),
    )?;
    command(root, api)
        .env("CTX_GITHUB_EVENTS_URL", support::fake_lane::url()?)
        .args(["fetch", "--window-end", WINDOW_END])
        .output()
        .context("running ctx fetch")
}

fn says(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn printed(output: &Output) -> Result<Value> {
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("decoding what ctx printed: {}", says(output)))
}

fn read_json(path: &Path) -> Result<Value> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("decoding {}", path.display()))
}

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

struct Written {
    says: String,
    printed: Value,
    lines: Vec<Value>,
    cursors: Value,
    state: Value,
}

impl Written {
    fn read(root: &Path, output: &Output) -> Result<Self> {
        let says = says(output);
        ensure!(output.status.success(), "the fetch failed: {says}");
        let printed = printed(output)?;
        ensure!(
            printed.pointer("/data/exit_status") == Some(&json!("ok")),
            "the fetch did not finish successfully: {says}"
        );
        let data = root.join("data");
        Ok(Self {
            lines: window_lines(root, &printed)?,
            cursors: read_json(&data.join("cursors.json"))?,
            state: read_json(&data.join("sources").join(SOURCE).join("state.json"))?,
            says,
            printed,
        })
    }

    fn pointers(&self) -> Result<BTreeSet<String>> {
        self.lines
            .iter()
            .map(|line| {
                line.pointer("/record/pointer")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .with_context(|| format!("a line has no pointer: {line}; {}", self.says))
            })
            .collect()
    }

    fn kinds(&self) -> Result<BTreeSet<&'static str>> {
        self.lines
            .iter()
            .map(|line| {
                line.get("record")
                    .and_then(kind)
                    .with_context(|| format!("an unknown record kind: {line}; {}", self.says))
            })
            .collect()
    }
}

fn kind(record: &Value) -> Option<&'static str> {
    let pointer = record.get("pointer")?.as_str()?;
    let (_, locator) = pointer.split_once(':')?;
    if locator.contains('@') {
        return Some("@<sha>");
    }
    let (_, item) = locator.split_once('#')?;
    Some(if item.contains("/review-comment/") {
        "/review-comment/<id>"
    } else if item.contains("/review-request/") {
        "/review-request/<seconds>"
    } else if item.contains("/assigned/") {
        "/assigned/<seconds>"
    } else if item.contains("/review/") {
        "/review/<id>"
    } else if item.contains("/comment/") {
        "/comment/<id>"
    } else if item.bytes().all(|byte| byte.is_ascii_digit()) && !item.is_empty() {
        "#<n>"
    } else {
        return None;
    })
}

fn keyed(line: &Value, rescheme: bool) -> Result<(String, Value)> {
    let mut line = line.clone();
    let slot = line
        .pointer_mut("/record/pointer")
        .context("a line has no record pointer")?;
    let pointer = slot.as_str().context("a pointer is not text")?.to_owned();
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

struct Tree {
    root: support::ScratchDir,
    api: FakeHttp,
    written: Written,
    requests: Vec<Recorded>,
}

/// Also used by the reader tests: the ruled tree and its own request log remain available.
fn fetched(label: &str, scheme: Option<&str>, ruled: bool, exclude: &[&str]) -> Result<Tree> {
    let api = github()?;
    let root = scratch(label)?;
    let output = fetch(&api, &root, scheme, ruled, exclude)?;
    let written = Written::read(&root, &output)
        .with_context(|| format!("reading tree {label}: {}", says(&output)))?;
    let requests = api.requests()?;
    Ok(Tree {
        root,
        api,
        written,
        requests,
    })
}

fn compare_state(default: &Written, other: &Written) -> Result<()> {
    let diagnostics = format!("default: {}\nother: {}", default.says, other.says);
    for written in [default, other] {
        let streams = written
            .printed
            .pointer(&format!("/data/sources/{SOURCE}/streams"))
            .and_then(Value::as_object)
            .with_context(|| format!("the source printed no streams: {diagnostics}"))?;
        assert_eq!(
            streams.keys().map(String::as_str).collect::<Vec<_>>(),
            [STREAM],
            "{diagnostics}"
        );
    }
    assert_eq!(
        other.cursors, default.cursors,
        "cursors.json differs: {diagnostics}"
    );
    assert_eq!(
        other.printed.pointer("/data/sources"),
        default.printed.pointer("/data/sources"),
        "the stream results differ: {diagnostics}"
    );
    assert_eq!(
        other.printed.pointer("/data/cursors"),
        default.printed.pointer("/data/cursors"),
        "the cursor moves differ: {diagnostics}"
    );
    assert_eq!(
        other.state, default.state,
        "state.json differs: {diagnostics}"
    );
    Ok(())
}

fn compare_records(default: &Written, other: &Written, rescheme: bool) -> Result<()> {
    let expected = default
        .lines
        .iter()
        .map(|line| keyed(line, rescheme))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let stored = other
        .lines
        .iter()
        .map(|line| keyed(line, false))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let diagnostics = format!("default: {}\nother: {}", default.says, other.says);
    assert_eq!(
        expected.len(),
        default.lines.len(),
        "a pointer repeats: {diagnostics}"
    );
    assert_eq!(
        stored.len(),
        other.lines.len(),
        "a pointer repeats: {diagnostics}"
    );
    assert_eq!(other.lines.len(), default.lines.len(), "{diagnostics}");
    assert_eq!(stored, expected, "{diagnostics}");
    Ok(())
}

fn resolved(tree: &Tree, pointer: &str) -> Result<(Value, String)> {
    let output = command(&tree.root, &tree.api)
        .args(["resolve", pointer])
        .output()
        .context("running ctx resolve")?;
    let diagnostics = says(&output);
    ensure!(
        output.status.success(),
        "resolve {pointer} failed: {diagnostics}"
    );
    let printed = printed(&output)?;
    let results = printed
        .pointer("/data/results")
        .and_then(Value::as_array)
        .with_context(|| format!("resolve has no results: {diagnostics}"))?;
    ensure!(
        results.len() == 1,
        "resolve needs one result: {diagnostics}"
    );
    let result = results.first().context("one resolve result")?;
    ensure!(
        result.get("pointer").and_then(Value::as_str) == Some(pointer)
            && result.get("text").is_some_and(Value::is_string)
            && result.get("error").is_some_and(Value::is_null),
        "resolve {pointer} returned no text or an error: {diagnostics}"
    );
    Ok((result.clone(), diagnostics))
}

fn compare_resolves(default: &Tree, alt: &Tree) -> Result<()> {
    for pointer in alt.written.pointers()? {
        let locator = pointer
            .strip_prefix("gh-alt:")
            .context("a gh-alt pointer")?;
        let default_pointer = format!("github:{locator}");
        let (expected, default_says) = resolved(default, &default_pointer)?;
        let (found, alt_says) = resolved(alt, &pointer)?;
        let normalized = serde_json::to_string(&expected)?.replace("github:", "gh-alt:");
        let normalized: Value = serde_json::from_str(&normalized)?;
        assert_eq!(
            found, normalized,
            "default: {default_says}\ngh-alt: {alt_says}"
        );
    }
    Ok(())
}

#[test]
fn configured_scheme_covers_every_record_kind() -> Result<()> {
    let mut kinds = BTreeSet::new();
    let mut diagnostics = String::new();
    for ruled in [false, true] {
        let default = fetched("github-scheme-default", None, ruled, &[])?;
        let alt = fetched("github-scheme-alt", Some(SCHEME), ruled, &[])?;
        diagnostics.push_str(&default.written.says);
        diagnostics.push_str(&alt.written.says);
        for (tree, prefix) in [(&default, "github:"), (&alt, "gh-alt:")] {
            let pointers = tree.written.pointers()?;
            assert!(
                !pointers.is_empty() && pointers.iter().all(|pointer| pointer.starts_with(prefix)),
                "{pointers:?}; {}",
                tree.written.says
            );
        }
        kinds.extend(alt.written.kinds()?);
        compare_resolves(&default, &alt)?;
        compare_records(&default.written, &alt.written, true)?;
        compare_state(&default.written, &alt.written)?;
        remove_scratch(&default.root)?;
        remove_scratch(&alt.root)?;
    }
    assert_eq!(kinds, BTreeSet::from(KINDS), "{diagnostics}");
    Ok(())
}

/// Literal baseline records, not records produced by calling the converters under test.
fn expected_items(ruled: bool) -> Vec<Value> {
    let pull_raw = if ruled {
        json!({
            "author_type": "User", "state": "open", "assignees": [], "draft": false,
            "head": SHA, "review_decision": "REVIEW_REQUIRED", "classic_protection": "absent",
            "review_requests": [{"reviewer": PERSON, "team": false, "as_code_owner": false}],
        })
    } else {
        json!({"author_type": "User", "state": "open", "assignees": []})
    };
    vec![
        json!({
            "pointer": "github:example-org/scheme-check#1", "stream": STREAM,
            "ts": "2026-10-26T10:00:00Z", "label": "issue", "author": "ada", "author_id": "1",
            "title": "An issue", "url": "https://github.com/example-org/scheme-check/issues/1",
            "text": "the issue body", "thread": null, "aliases": [], "context": false,
            "raw": {"author_type": "User", "state": "open", "assignees": [PERSON]},
        }),
        json!({
            "pointer": "github:example-org/scheme-check#2", "stream": STREAM,
            "ts": "2026-10-26T11:00:00Z", "label": "pull_request", "author": "ada", "author_id": "1",
            "title": "A pull request", "url": "https://github.com/example-org/scheme-check/pull/2",
            "text": "the pull request body", "thread": null, "aliases": [], "context": false,
            "raw": pull_raw,
        }),
    ]
}

fn expected_followups() -> Vec<Value> {
    vec![
        json!({
            "pointer": "github:example-org/scheme-check#1/comment/9001", "stream": STREAM,
            "ts": "2026-10-26T10:00:00Z", "label": "comment", "author": "bob", "author_id": "2",
            "title": null, "url": "https://github.com/example-org/scheme-check/issues/1#issuecomment-9001",
            "text": "an issue comment", "thread": null, "aliases": [], "context": false,
            "raw": {"author_type": "User"},
        }),
        json!({
            "pointer": "github:example-org/scheme-check#2/review/7001", "stream": STREAM,
            "ts": "2026-10-26T11:00:00Z", "label": "APPROVED", "author": "ada", "author_id": "1",
            "title": null, "url": "https://github.com/example-org/scheme-check/pull/2#pullrequestreview-7001",
            "text": "a review", "thread": null, "aliases": [], "context": false,
            "raw": {"author_type": "User"},
        }),
        json!({
            "pointer": "github:example-org/scheme-check#2/review-comment/8001", "stream": STREAM,
            "ts": "2026-10-26T11:00:00Z", "label": "review-comment", "author": "ada", "author_id": "1",
            "title": null, "url": "https://github.com/example-org/scheme-check/pull/2#discussion_r8001",
            "text": "a review comment", "thread": null, "aliases": [], "context": false,
            "raw": {"author_type": "User"},
        }),
    ]
}

fn event_seconds() -> Result<i64> {
    Ok(chrono::DateTime::parse_from_rfc3339(EVENT_AT)?.timestamp())
}

fn expected_events() -> Result<Vec<Value>> {
    let seconds = event_seconds()?;
    Ok(vec![
        json!({
            "pointer": format!("github:example-org/scheme-check#1/assigned/{seconds}"), "stream": STREAM,
            "ts": EVENT_AT, "label": "assigned", "author": "ada", "author_id": null,
            "title": "An issue", "url": "https://github.com/example-org/scheme-check/issues/1",
            "text": "ada assigned @example-person.", "thread": null, "aliases": [], "context": false,
            "raw": {"assignee": PERSON, "actor": "ada", "actor_type": "User"},
        }),
        json!({
            "pointer": format!("github:example-org/scheme-check#2/review-request/{seconds}"), "stream": STREAM,
            "ts": EVENT_AT, "label": "review-request", "author": "ada", "author_id": null,
            "title": "A pull request", "url": "https://github.com/example-org/scheme-check/pull/2",
            "text": "ada asked @example-person to review this pull request.",
            "thread": null, "aliases": [], "context": false,
            "raw": {
                "kind": "by_name", "actor": "ada", "actor_type": "User", "requested": PERSON,
                "as_code_owner": false, "head": SHA, "code_owner_required": null,
                "classic_protection": "absent",
                "review_requests": [{"reviewer": PERSON, "team": false, "as_code_owner": false}],
                "reviews": null,
            },
        }),
    ])
}

fn expected_records(ruled: bool) -> Result<BTreeMap<String, Value>> {
    let mut records = expected_items(ruled);
    records.extend(expected_followups());
    if ruled {
        records.extend(expected_events()?);
    } else {
        records.push(json!({
            "pointer": format!("github:example-org/scheme-check@{SHA}"), "stream": STREAM,
            "ts": "2026-10-26T09:00:00Z", "label": "commit", "author": "Ada", "author_id": null,
            "title": null, "url": format!("https://github.com/example-org/scheme-check/commit/{SHA}"),
            "text": "a commit", "thread": null, "aliases": [], "context": false, "raw": null,
        }));
    }
    records
        .into_iter()
        .map(|record| {
            let pointer = record
                .get("pointer")
                .and_then(Value::as_str)
                .context("a literal record pointer")?
                .to_owned();
            Ok((pointer, record))
        })
        .collect()
}

fn compare_baseline(written: &Written, ruled: bool) -> Result<()> {
    let stored = written
        .lines
        .iter()
        .map(|line| {
            let record = line.get("record").context("a window record")?;
            let pointer = record
                .get("pointer")
                .and_then(Value::as_str)
                .context("a stored pointer")?;
            Ok((pointer.to_owned(), record.clone()))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    assert_eq!(stored.len(), written.lines.len(), "{}", written.says);
    assert_eq!(stored, expected_records(ruled)?, "{}", written.says);
    Ok(())
}

#[test]
fn a_github_source_with_no_scheme_or_github_writes_the_records_of_the_merge_base() -> Result<()> {
    for ruled in [false, true] {
        let omitted = fetched("github-scheme-omitted", None, ruled, &[])?;
        let explicit = fetched("github-scheme-explicit", Some("github"), ruled, &[])?;
        compare_baseline(&omitted.written, ruled)?;
        compare_baseline(&explicit.written, ruled)?;
        compare_records(&omitted.written, &explicit.written, false)?;
        compare_state(&omitted.written, &explicit.written)?;
        remove_scratch(&omitted.root)?;
        remove_scratch(&explicit.root)?;
    }
    Ok(())
}

fn assert_pointers(tree: &Tree, suffixes: &[&str]) -> Result<()> {
    let expected: BTreeSet<String> = suffixes
        .iter()
        .map(|suffix| format!("{SCHEME}:{OWNER}/{NAME}{suffix}"))
        .collect();
    assert_eq!(tree.written.pointers()?, expected, "{}", tree.written.says);
    assert_eq!(
        tree.written.lines.len(),
        expected.len(),
        "{}",
        tree.written.says
    );
    Ok(())
}

fn assert_unread(tree: &Tree, suffix: &str) {
    let path = format!("/repos/{OWNER}/{NAME}/{suffix}");
    assert!(
        !tree.requests.iter().any(|request| request.path == path),
        "unexpected request for {path}: {:?}; {}",
        tree.requests,
        tree.written.says
    );
}

#[test]
fn an_exclude_pattern_under_the_configured_scheme_drops_what_it_names() -> Result<()> {
    let partial = fetched(
        "github-scheme-exclude-commits",
        Some(SCHEME),
        false,
        &[
            "gh-alt:example-org/scheme-check@*",
            "gh-alt:example-org/scheme-check#1/comment/9001",
        ],
    )?;
    assert_pointers(
        &partial,
        &["#1", "#2", "#2/review/7001", "#2/review-comment/8001"],
    )?;
    assert_unread(&partial, "commits");
    remove_scratch(&partial.root)?;

    let issues = fetched(
        "github-scheme-exclude-issues",
        Some(SCHEME),
        false,
        &["gh-alt:example-org/scheme-check#*"],
    )?;
    assert_pointers(&issues, &[&format!("@{SHA}")])?;
    assert_unread(&issues, "issues");
    remove_scratch(&issues.root)?;

    let assigned = fetched(
        "github-scheme-exclude-assigned",
        Some(SCHEME),
        true,
        &["gh-alt:example-org/scheme-check#1/assigned/*"],
    )?;
    assert_pointers(
        &assigned,
        &[
            "#1",
            "#1/comment/9001",
            "#2",
            "#2/review/7001",
            "#2/review-comment/8001",
            &format!("#2/review-request/{}", event_seconds()?),
        ],
    )?;
    remove_scratch(&assigned.root)?;
    Ok(())
}

fn merged_review_facts(tree: &Tree, scheme: &str) -> Value {
    let pointer = format!("{scheme}:{OWNER}/{NAME}#2");
    let raw = tree
        .written
        .lines
        .iter()
        .filter_map(|line| line.get("record"))
        .find(|record| {
            record.get("pointer") == Some(&json!(pointer))
                && record.get("label") == Some(&json!("pull_request"))
        })
        .and_then(|record| record.get("raw"));
    json!({
        "draft": raw.and_then(|raw| raw.get("draft")),
        "head": raw.and_then(|raw| raw.get("head")),
        "review_requests": raw.and_then(|raw| raw.get("review_requests")),
    })
}

#[test]
fn a_configured_schemes_pull_request_record_carries_its_review_facts() -> Result<()> {
    let expected = json!({
        "draft": false,
        "head": SHA,
        "review_requests": [{"reviewer": PERSON, "team": false, "as_code_owner": false}],
    });
    let default = fetched("github-review-facts-default", Some("github"), true, &[])?;
    let default_facts = merged_review_facts(&default, "github");
    assert_eq!(
        default_facts, expected,
        "review facts missing: github; {}",
        default.written.says
    );
    let alt = fetched("github-review-facts-alt", Some(SCHEME), true, &[])?;
    assert_eq!(
        merged_review_facts(&alt, SCHEME),
        default_facts,
        "review facts missing: gh-alt; {}",
        alt.written.says
    );
    remove_scratch(&default.root)?;
    remove_scratch(&alt.root)
}

#[test]
fn a_configured_scheme_leaves_its_commits_unread_while_the_rule_is_on() -> Result<()> {
    let path = format!("/repos/{OWNER}/{NAME}/commits");
    let control = fetched("github-commit-reader-control", Some(SCHEME), false, &[])?;
    assert!(
        control.requests.iter().any(|request| request.path == path),
        "unruled gh-alt did not read commits: {:?}; {}",
        control.requests,
        control.written.says
    );
    remove_scratch(&control.root)?;
    for scheme in ["github", SCHEME] {
        let tree = fetched(
            &format!("github-commit-reader-{scheme}"),
            Some(scheme),
            true,
            &[],
        )?;
        assert!(
            !tree.requests.iter().any(|request| request.path == path),
            "commits read under the rule: {scheme}; {:?}; {}",
            tree.requests,
            tree.written.says
        );
        remove_scratch(&tree.root)?;
    }
    Ok(())
}
