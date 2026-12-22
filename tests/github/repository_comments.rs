//! Compare the published windows of both GitHub modes and a targeted item-mode witness.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use super::fixtures::{ctx_fetch_in, ctx_fetch_source, scratch, Scratch};
use super::stand::{CommentPageFault, Served, Stand, StandRepo};

const END: &str = "2026-10-27T00:00:00Z";
const UPDATED: &str = "2026-10-26T12:00:00Z";
const OLD: &str = "2026-10-01T12:00:00Z";
const SETTINGS: &str = "person_login = \"example-person\"\nagent_logins = [\"*-agent\"]\n";
const REPAIR: &str = "github:example-org/tasks#60/review-comment/4";

fn pull(number: u64, updated: &str, login: &str) -> Value {
    json!({"number": number, "id": number, "state":"open", "title":"A change", "body":"Draft text",
        "updated_at":updated, "user":{"id": number, "login":login}, "pull_request": {},
        "html_url":format!("https://example.invalid/pull/{number}")})
}

fn comment(id: u64, login: &str, body: &str) -> Value {
    json!({"id":id, "body":body, "user":{"login":login,"id":id},
        "updated_at":UPDATED, "created_at":OLD})
}

fn item_facts(number: u64) -> Value {
    let page = json!({"hasNextPage":false,"hasPreviousPage":false});
    let person = json!({"__typename":"User","login":"example-person"});
    let actor = json!({"__typename":"User","login":"example-reviewer"});
    let requested = json!({"__typename":"ReviewRequestedEvent","requestedReviewer":person,
        "createdAt":UPDATED,"actor":actor});
    let assignment = json!({"__typename":"AssignedEvent","assignee":person,
        "createdAt":UPDATED,"actor":actor});
    let selected = number == 58;
    json!({"__typename":"PullRequest","number":number,"state":"OPEN","title":"A change",
        "url":format!("https://example.invalid/pull/{number}"),"isDraft":false,
        "headRefOid":"1111111111111111111111111111111111111111","baseRefName":"main","reviewDecision":"REVIEW_REQUIRED",
        "assignees":{"pageInfo":page,"nodes":selected.then_some(vec![person.clone()]).unwrap_or_default()},
        "reviewRequests":{"pageInfo":page,"nodes":selected.then_some(vec![json!({"asCodeOwner":false,"requestedReviewer":person})]).unwrap_or_default()},
        "timelineItems":{"pageInfo":page,"nodes":selected.then_some(vec![requested, assignment]).unwrap_or_default()}})
}

fn publish(
    label: &str,
    repository_mode: bool,
    witness: bool,
    fault: Option<CommentPageFault>,
) -> Result<(Scratch, Output)> {
    let mut reply = comment(3, "human", "A reply on the diff");
    if let Some(fields) = reply.as_object_mut() {
        fields.insert("in_reply_to_id".to_owned(), json!(77));
    }
    let mut discussion = vec![
        comment(1, "human", "Human feedback"),
        comment(2, "automation[bot]", "Edited for @example-person"),
    ];
    if matches!(fault, Some(CommentPageFault::MalformedLink)) {
        // A later row cannot prove the cutoff if the page's metadata is malformed.
        let mut later = comment(5, "human", "Outside the fetch window");
        later
            .as_object_mut()
            .context("fixture comment object")?
            .insert("updated_at".to_owned(), json!("2026-10-27T00:01:00Z"));
        discussion.push(later);
    }
    if matches!(
        fault,
        Some(CommentPageFault::ShortIntermediate | CommentPageFault::EmptyContinuation)
    ) {
        discussion.extend((10..211).map(|id| comment(id, "human", "A tied comment")));
    }
    let stand = Stand {
        repos: vec![
            StandRepo {
                id: 17,
                owner: "example-org".to_owned(),
                name: "tasks".to_owned(),
                issues: vec![
                    pull(58, UPDATED, "automation[bot]"),
                    pull(59, UPDATED, "automation[bot]"),
                    pull(60, if witness { UPDATED } else { OLD }, "automation[bot]"),
                ],
                comments: [(58, discussion)].into(),
                review_comments: [
                    (58, vec![reply]),
                    (
                        60,
                        vec![comment(
                            4,
                            "automation[bot]",
                            "Edited inline for @example-person",
                        )],
                    ),
                ]
                .into(),
                ..StandRepo::default()
            },
            StandRepo {
                id: 18,
                owner: "example-org".to_owned(),
                name: "other".to_owned(),
                issues: vec![pull(61, UPDATED, "automation[bot]")],
                comments: [(61, vec![comment(8, "human", "Unlisted repository reply")])].into(),
                ..StandRepo::default()
            },
        ],
        facts: (58..=60)
            .map(|n| (("example-org/tasks".to_owned(), n), item_facts(n)))
            .chain(std::iter::once((
                ("example-org/other".to_owned(), 61),
                item_facts(61),
            )))
            .collect(),
        comment_fault: fault,
        ..Stand::default()
    }
    .serve()?;
    let root = scratch(label)?;
    let mut settings = SETTINGS.to_owned();
    if repository_mode {
        settings.push_str("repository_comment_reads = [\"example-org/tasks\"]\n");
    }
    let capture = root.join("capture.json");
    let path = capture.to_str().context("fixture path is UTF-8")?;
    let output = ctx_fetch_in(
        stand.address,
        &root,
        &settings,
        END,
        &[],
        &[("CTX_GITHUB_COMMENT_CAPTURE", path)],
    )?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let window = root.join("data/windows/20261027T000000Z-0000");
    std::fs::rename(&capture, window.join("comment-feed.json"))
        .context("fetch must write its own capture")?;
    std::fs::write(window.join("fetch.stderr"), &output.stderr)?;
    Ok((root, output))
}

fn compare(old: &Path, candidate: &Path, witness: Option<&Path>) -> Result<Output> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut paths = format!("{},{}", old.display(), candidate.display());
    let mut command = Command::new(root.join("scripts/github-comment-parity"));
    if let Some(witness) = witness {
        use std::fmt::Write as _;
        write!(paths, ",{}", witness.display())?;
        command.args(["--unlisted-parent-edit", &format!("{END}={REPAIR}")]);
    }
    command
        .args([
            "--window",
            &paths,
            "--repository",
            "github:example-org/tasks",
        ])
        .output()
        .context("running comment parity harness")
}

#[test]
fn comment_modes_publish_equal_content_except_for_the_proved_unlisted_parent_edit() -> Result<()> {
    if !super::support::test_environment::isolate()? {
        return Ok(());
    }
    let window = "data/windows/20261027T000000Z-0000";
    let (old, _) = publish("comment-parity-item", false, false, None)?;
    let (candidate, report) = publish("comment-parity-repository", true, false, None)?;
    let (witness, _) = publish("comment-parity-witness", false, true, None)?;
    let (old, candidate, witness) = (
        old.join(window),
        candidate.join(window),
        witness.join(window),
    );
    let losing_control = compare(&old, &candidate, None)?;
    assert!(!losing_control.status.success());
    let refused = String::from_utf8_lossy(&losing_control.stderr);
    assert!(refused.contains("unproved repository-only"), "{refused}");
    let observed = compare(&old, &candidate, Some(&witness))?;
    assert!(
        observed.status.success(),
        "{}",
        String::from_utf8_lossy(&observed.stderr)
    );
    // Presence in the captured feed must defeat the repair claim even when the
    // window has no published record for that parent.
    let witness_capture: Value =
        serde_json::from_slice(&std::fs::read(witness.join("comment-feed.json"))?)?;
    let old_capture = old.join("comment-feed.json");
    let original = std::fs::read(&old_capture)?;
    let mut listed: Value = serde_json::from_slice(&original)?;
    let parent = witness_capture
        .pointer("/feed/github:example-org~1tasks#60")
        .context("witness parent")?;
    listed
        .get_mut("feed")
        .and_then(Value::as_object_mut)
        .context("captured old feed")?
        .insert("github:example-org/tasks#60".to_owned(), parent.clone());
    std::fs::write(&old_capture, serde_json::to_vec(&listed)?)?;
    let listed_control = compare(&old, &candidate, Some(&witness))?;
    assert!(!listed_control.status.success());
    assert!(String::from_utf8_lossy(&listed_control.stderr).contains("captured feed"));
    std::fs::write(&old_capture, original)?;
    parity_refusal_controls(&old, &candidate, &witness)?;
    let records = std::fs::read_to_string(candidate.join("records.jsonl"))?;
    for expected in [
        "#58/comment/1",
        "#58/comment/2",
        "#58/review-comment/3",
        REPAIR,
        "#58/assigned/",
        "#58/review-request/",
    ] {
        assert!(records.contains(expected), "missing {expected}");
    }
    let report = String::from_utf8(report.stderr)?;
    assert!(report.contains("\"comment-parent\":1"), "{report}");
    assert!(
        report.contains("\"repository-issue-comments\":1"),
        "{report}"
    );
    assert!(
        report.contains("\"repository-review-comments\":1"),
        "{report}"
    );
    Ok(())
}

#[test]
fn a_malformed_repository_comment_link_holds_the_stream() -> Result<()> {
    if !super::support::test_environment::isolate()? {
        return Ok(());
    }
    let (root, result) = publish(
        "comment-bad-link",
        true,
        false,
        Some(CommentPageFault::MalformedLink),
    )?;
    let stderr = String::from_utf8(result.stderr)?;
    let window = root.join("data/windows/20261027T000000Z-0000");
    let manifest: Value = serde_json::from_slice(&std::fs::read(window.join("manifest.json"))?)?;
    assert_cursor_held(&manifest)?;
    assert!(
        stderr.contains(r#""stopped":"comment-coverage""#),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn a_short_intermediate_page_cannot_prove_the_comment_cutoff() -> Result<()> {
    if !super::support::test_environment::isolate()? {
        return Ok(());
    }
    let (root, result) = publish(
        "comment-short-offset",
        true,
        false,
        Some(CommentPageFault::ShortIntermediate),
    )?;
    let stderr = String::from_utf8(result.stderr)?;
    let manifest: Value = serde_json::from_slice(&std::fs::read(
        root.join("data/windows/20261027T000000Z-0000/manifest.json"),
    )?)?;
    assert_cursor_held(&manifest)?;
    assert!(
        stderr.contains("\"event\":\"repository-comment-fallback\""),
        "{stderr}"
    );
    Ok(())
}

fn assert_cursor_held(manifest: &Value) -> Result<()> {
    let stream = manifest
        .pointer("/sources/github/streams/github:example-org~1tasks")
        .context("task stream")?;
    let cursor = stream
        .get("cursor_next")
        .and_then(Value::as_str)
        .context("task cursor")?;
    assert_ne!(cursor, END);
    Ok(())
}

fn parity_refusal_controls(old: &Path, candidate: &Path, witness: &Path) -> Result<()> {
    let path = candidate.join("records.jsonl");
    let original = std::fs::read_to_string(&path)?;
    let target = "#58/comment/1";
    let (selected, rest): (Vec<_>, Vec<_>) =
        original.lines().partition(|line| line.contains(target));
    assert_eq!(selected.len(), 1);
    std::fs::write(&path, rest.join("\n"))?;
    let missing = compare(old, candidate, Some(witness))?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("1 item-only pointers"));
    std::fs::write(
        &path,
        original.replace("Human feedback", "Different feedback"),
    )?;
    let changed = compare(old, candidate, Some(witness))?;
    assert!(!changed.status.success());
    assert!(String::from_utf8_lossy(&changed.stderr).contains("1 with different content"));
    std::fs::write(&path, original)?;

    let path = candidate.join("fetch.stderr");
    let original = std::fs::read_to_string(&path)?;
    let mut changed = String::new();
    for line in original.lines() {
        if line.contains("\"event\":\"request-counts\"")
            && line.contains("github:example-org/other")
        {
            changed.push_str(&line.replace("\"issue-feed\":1", "\"issue-feed\":2"));
        } else {
            changed.push_str(line);
        }
        changed.push('\n');
    }
    std::fs::write(&path, &changed)?;
    let mismatch = compare(old, candidate, Some(witness))?;
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr)
        .contains("unlisted repository made different requests"));
    std::fs::write(&path, original)?;
    Ok(())
}

#[test]
fn two_empty_required_pages_do_not_prove_an_overfull_second() -> Result<()> {
    if !super::support::test_environment::isolate()? {
        return Ok(());
    }
    let (root, result) = publish(
        "comment-empty-offset",
        true,
        false,
        Some(CommentPageFault::EmptyContinuation),
    )?;
    let window = root.join("data/windows/20261027T000000Z-0000");
    let manifest: Value = serde_json::from_slice(&std::fs::read(window.join("manifest.json"))?)?;
    assert_cursor_held(&manifest)?;
    let records = std::fs::read_to_string(window.join("records.jsonl"))?;
    assert!(
        records.contains("#58/comment/210"),
        "item fallback must recover the last row"
    );
    assert!(String::from_utf8(result.stderr)?.contains("\"event\":\"repository-comment-fallback\""));
    Ok(())
}

#[test]
fn replay_after_publication_and_before_cursor_save_does_not_duplicate_a_comment() -> Result<()> {
    if !super::support::test_environment::isolate()? {
        return Ok(());
    }
    let stand = Stand {
        repos: vec![StandRepo {
            id: 17,
            owner: "example-org".to_owned(),
            name: "tasks".to_owned(),
            issues: vec![pull(58, UPDATED, "automation[bot]")],
            comments: [(58, vec![comment(1, "human", "Retain this comment")])].into(),
            ..StandRepo::default()
        }],
        facts: [(("example-org/tasks".to_owned(), 58), item_facts(58))].into(),
        ..Stand::default()
    }
    .serve()?;
    let root = scratch("comment-published-retry")?;
    let settings = format!("{SETTINGS}repository_comment_reads = [\"example-org/tasks\"]\n");
    let fetch = || ctx_fetch_in(stand.address, &root, &settings, END, &[], &[]);
    let first = fetch()?;
    ensure!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let window = root.join("data/windows/20261027T000000Z-0000");
    assert!(std::fs::read_to_string(window.join("records.jsonl"))?.contains("#58/comment/1"));
    // Keep the published window and source checkpoint, but simulate an interrupted cursor save.
    std::fs::remove_file(root.join("data/cursors.json"))?;
    let retry = fetch()?;
    ensure!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    let replay = root.join("data/windows/20261027T000000Z-0001");
    assert!(!std::fs::read_to_string(replay.join("records.jsonl"))?.contains("#58/comment/1"));
    Ok(())
}

fn capture_stand(comment_fault: Option<CommentPageFault>) -> Result<Served> {
    Stand {
        repos: vec![StandRepo {
            id: 17,
            owner: "example-org".to_owned(),
            name: "tasks".to_owned(),
            issues: vec![pull(58, UPDATED, "automation[bot]")],
            comments: [(58, vec![comment(1, "human", "Captured comment")])].into(),
            ..StandRepo::default()
        }],
        facts: [(("example-org/tasks".to_owned(), 58), item_facts(58))].into(),
        comment_fault,
        ..Stand::default()
    }
    .serve()
}

#[test]
fn invalid_capture_requests_are_refused_before_reading_github() -> Result<()> {
    if !super::support::test_environment::isolate()? {
        return Ok(());
    }
    let stand = capture_stand(None)?;
    let root = scratch("capture-preflight")?;
    let capture = root.join("comment-feed.json");
    let path = capture.to_str().context("capture path is UTF-8")?;
    let settings = format!("{SETTINGS}repository_comment_reads = [\"example-org/tasks\"]\n");
    let missing = root.join("missing").join("comment-feed.json");
    let invalid = ctx_fetch_in(
        stand.address,
        &root,
        &settings,
        END,
        &[],
        &[(
            "CTX_GITHUB_COMMENT_CAPTURE",
            missing.to_str().context("capture path is UTF-8")?,
        )],
    )?;
    let stderr = String::from_utf8(invalid.stderr)?;
    assert!(!invalid.status.success(), "{stderr}");
    assert!(
        !root.join("data/cursors.json").try_exists()?,
        "an invalid capture path moved the cursors"
    );
    assert!(
        stderr.contains("checking the GitHub comment capture directory"),
        "{stderr}"
    );

    let direct = |op, capture| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
        command
            .arg("--memory")
            .arg(root.join("tree"))
            .args(["source", "run", "github", "--op", op])
            .env("CTX_GITHUB_API", format!("http://{}", stand.address))
            .env_remove("CTX_SERVER");
        if capture {
            command.env("CTX_GITHUB_COMMENT_CAPTURE", path);
        } else {
            command.env_remove("CTX_GITHUB_COMMENT_CAPTURE");
        }
        command.output()
    };
    let direct_fetch = direct("fetch", true)?;
    let stderr = String::from_utf8(direct_fetch.stderr)?;
    assert!(
        !direct_fetch.status.success()
            && stderr.contains("CTX_GITHUB_COMMENT_CAPTURE is only supported by ctx fetch"),
        "{stderr}"
    );
    let ordinary_resolve = direct("resolve", false)?;
    let resolve_with_capture = direct("resolve", true)?;
    let ordinary_error = String::from_utf8(ordinary_resolve.stderr)?;
    let capture_error = String::from_utf8(resolve_with_capture.stderr)?;
    assert!(ordinary_error.contains("source does not support Resolve"));
    assert_eq!(resolve_with_capture.status, ordinary_resolve.status);
    assert_eq!(capture_error, ordinary_error);
    assert_eq!(resolve_with_capture.stdout, ordinary_resolve.stdout);
    assert!(!capture.try_exists()?);
    let fixture = stand
        .stand
        .lock()
        .map_err(|_| anyhow::anyhow!("fixture lock poisoned"))?;
    assert!(
        fixture.arrivals.is_empty(),
        "a refused capture request spent GitHub requests"
    );
    Ok(())
}

#[test]
fn a_capture_appears_only_after_a_successful_fetch_and_never_overwrites() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    if !super::support::test_environment::isolate()? {
        return Ok(());
    }
    let stand = capture_stand(Some(CommentPageFault::Unavailable))?;
    let root = scratch("capture-on-success")?;
    let capture = root.join("comment-feed.json");
    let path = capture.to_str().context("capture path is UTF-8")?;
    let settings = format!("{SETTINGS}repository_comment_reads = [\"example-org/tasks\"]\n");

    let fetch = || {
        ctx_fetch_source(
            stand.address,
            &root,
            "work",
            &settings,
            END,
            &["--source", "work"],
            &[("CTX_GITHUB_COMMENT_CAPTURE", path)],
        )
    };
    let failed = fetch()?;
    let stderr = String::from_utf8(failed.stderr)?;
    assert!(
        !failed.status.success() && stderr.contains("503"),
        "{stderr}"
    );
    assert!(
        !capture.try_exists()?,
        "the failed fetch left a capture file"
    );

    stand
        .stand
        .lock()
        .map_err(|_| anyhow::anyhow!("fixture lock poisoned"))?
        .comment_fault = None;
    let succeeded = fetch()?;
    ensure!(
        succeeded.status.success(),
        "{}",
        String::from_utf8_lossy(&succeeded.stderr)
    );
    let contents = std::fs::read(&capture)?;
    let evidence: Value = serde_json::from_slice(&contents)?;
    assert!(evidence
        .pointer("/comments/github:example-org~1tasks#58~1comment~11")
        .is_some());
    assert_eq!(
        std::fs::metadata(&capture)?.permissions().mode() & 0o777,
        0o600
    );

    let refused = fetch()?;
    let stderr = String::from_utf8(refused.stderr)?;
    assert!(
        !refused.status.success() && stderr.contains("GitHub comment capture already exists"),
        "{stderr}"
    );
    assert_eq!(std::fs::read(&capture)?, contents);

    // Another writer can create the destination after the preflight check.
    std::fs::remove_file(&capture)?;
    let destination = capture.clone();
    stand
        .stand
        .lock()
        .map_err(|_| anyhow::anyhow!("fixture lock poisoned"))?
        .changes
        .push((
            "/installation/repositories".to_owned(),
            Box::new(move |_| {
                drop(std::fs::write(destination, b"other writer"));
            }),
        ));
    let raced = fetch()?;
    let stderr = String::from_utf8(raced.stderr)?;
    assert!(
        !raced.status.success()
            && stderr.contains("publishing new private file")
            && stderr.contains("File exists"),
        "{stderr}"
    );
    assert_eq!(std::fs::read(capture)?, b"other writer");
    for entry in std::fs::read_dir(&*root)? {
        let entry = entry?;
        assert!(
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".comment-feed.json."),
            "a capture temporary file remains: {}",
            entry.path().display()
        );
    }
    Ok(())
}
