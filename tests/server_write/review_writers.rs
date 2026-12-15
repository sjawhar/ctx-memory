use anyhow::{Context as _, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::fixtures::{good_record, put_body};
use crate::support::{fetch_window, fixture_clone, git, Server};

const PATH: &str = "decisions/reviewed.md";
const PUT: &str = "/v1/records/put";

fn shown(server: &Server) -> Result<(String, String)> {
    let reply = server.command(&["--json", "record", "show", PATH])?;
    let envelope: Value = serde_json::from_str(reply.text("stdout")?)
        .with_context(|| format!("decoding record show: {}", reply.body))?;
    let text = envelope
        .pointer("/data/text")
        .and_then(Value::as_str)
        .with_context(|| format!("record show has no text: {envelope}"))?;
    let sha = envelope
        .pointer("/data/sha256")
        .and_then(Value::as_str)
        .with_context(|| format!("record show has no sha256: {envelope}"))?;
    Ok((text.to_owned(), sha.to_owned()))
}

fn guarded(content: &str, sha: &str, session: &str) -> Value {
    json!({ "path": PATH, "content": content, "expect_sha256": sha, "session": session })
}

#[test]
fn two_reviewers_of_one_record_lose_no_update() -> Result<()> {
    let tree = fixture_clone("review-two-writers")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let start = good_record();
    let created = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(&start, "absent", "review-1"),
    )?;
    assert_eq!(created.status, 200, "{}", created.body);

    // The unguarded control must lose the first reviewer's line from the same stale read.
    let (control_a, control_sha) = shown(&server)?;
    let (control_b, control_b_sha) = shown(&server)?;
    assert_eq!(
        (control_a.as_str(), control_sha.as_str()),
        (control_b.as_str(), control_b_sha.as_str())
    );
    let first = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(&format!("{control_a}Line X.\n"), &control_sha, "review-1"),
    )?;
    assert_eq!(first.status, 200, "{}", first.body);
    let unguarded = server.post_as(
        "grace@example.com",
        PUT,
        &put_body(PATH, &format!("{control_b}Line Y.\n"), "review-2"),
    )?;
    assert_eq!(unguarded.status, 200, "{}", unguarded.body);
    let control_head = git(&tree, &["show", &format!("HEAD:{PATH}")])?;
    assert_eq!(control_head + "\n", format!("{start}Line Y.\n"));

    let reset = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(PATH, &start, "review-reset"),
    )?;
    assert_eq!(reset.status, 200, "{}", reset.body);
    let (read_a, sha_a) = shown(&server)?;
    let (read_b, sha_b) = shown(&server)?;
    assert_eq!(read_a, start);
    assert_eq!(read_b, start);
    assert_eq!(sha_a, format!("{:x}", Sha256::digest(start.as_bytes())));
    assert_eq!(sha_b, sha_a);

    let first = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(&format!("{read_a}Line X.\n"), &sha_a, "review-1"),
    )?;
    assert_eq!(first.status, 200, "{}", first.body);
    let before_stale = git(&tree, &["rev-parse", "HEAD"])?;
    let stale = server.post_as(
        "grace@example.com",
        PUT,
        &guarded(&format!("{read_b}Line Y.\n"), &sha_b, "review-2"),
    )?;
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert_eq!(stale.field("code")?, &json!("stale_record"));
    assert_eq!(stale.field("paths")?, &json!([PATH]));
    assert_eq!(git(&tree, &["rev-parse", "HEAD"])?, before_stale);

    let (reread, fresh_sha) = shown(&server)?;
    assert_eq!(reread, format!("{start}Line X.\n"));
    assert_ne!(fresh_sha, sha_b);
    let retry = server.post_as(
        "grace@example.com",
        PUT,
        &guarded(&format!("{reread}Line Y.\n"), &fresh_sha, "review-2"),
    )?;
    assert_eq!(retry.status, 200, "{}", retry.body);
    assert_eq!(
        git(&tree, &["show", &format!("HEAD:{PATH}")])? + "\n",
        format!("{start}Line X.\nLine Y.\n")
    );
    Ok(())
}
