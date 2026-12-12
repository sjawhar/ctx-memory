//! The probe compares whole and filtered GitHub reads, and rejects an empty comparison.
use anyhow::{Context as _, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Fake {
    dir: PathBuf,
}
impl Fake {
    fn new(mode: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-since-probe-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("mode"), mode)?;
        let gh = dir.join("gh");
        fs::write(
            &gh,
            r#"#!/bin/sh
set -eu
here=$(dirname "$0")
mode=$(cat "$here/mode")
case "$*" in
*'issues/1/comments?'*|*'pulls/1/comments?'*)
  case "$*" in
    *'issues/1/comments?per_page=100'|*'issues/1/comments?per_page=100&since=2026-10-26T23%3A58%3A59Z'|*'pulls/1/comments?sort=created&direction=asc&per_page=100'|*'pulls/1/comments?sort=created&direction=asc&per_page=100&since=2026-10-26T23%3A58%3A59Z') ;;
    *) echo "unexpected query: $*" >&2; exit 65 ;;
  esac
  case "$*" in *'&since='*) ;; *'--paginate '*) ;; *) echo "whole read is not paginated: $*" >&2; exit 65 ;; esac ;;
esac
case "$*" in
*'--include '*)
  printf 'HTTP/2.0 200 OK\r\n'
  if [ "$mode" = malformed ]; then printf 'Link: incomplete\r\n'; exit 0; fi
  if [ "$mode" = paged ] || { [ "$mode" = mixed ] && case "$*" in *'pulls/1/comments?'*) true ;; *) false ;; esac; }; then
    printf 'Link: <https://example.test/?page=2>; rel="next", <https://example.test/?page=3>; rel="last"\r\n'
  fi
  printf '\r\n' ;;
esac
case "$*" in
*'issues?'*)
  if [ "$mode" = empty ]; then echo '[]'; elif [ "$mode" = pull ] || [ "$mode" = mixed ]; then echo '[{"number":1,"pull_request":{}}]'; else echo '[{"number":1}]'; fi ;;
*'issues/1/comments?'*)
  case "$*" in
  *'since='*)
    count=0; [ ! -f "$here/count" ] || count=$(cat "$here/count")
    count=$((count + 1)); echo "$count" > "$here/count"
    if [ "$mode" = missing ] || [ "$mode" = paged ] || { [ "$mode" = transient ] && [ "$count" -eq 1 ]; }; then echo '[]'; else echo '[{"id":123,"updated_at":"2026-10-27T00:00:00Z"}]'; fi ;;
  *) echo '[{"id":123,"updated_at":"2026-10-27T00:00:00Z"}]' ;;
  esac ;;
*'pulls/1/comments?'*) echo '[{"id":456,"updated_at":"2026-10-27T00:00:00Z"}]' ;;
*) echo "unexpected gh arguments: $*" >&2; exit 65 ;;
esac
"#,
        )?;
        let mut permissions = fs::metadata(&gh)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(gh, permissions)?;
        Ok(Self { dir })
    }
    fn run(&self) -> Result<Output> {
        let path = format!("{}:{}", self.dir.display(), std::env::var("PATH")?);
        Command::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/github-since-probe"))
            .args([
                "--repo",
                "example-org/tasks",
                "--since",
                "2026-10-26T23:59:00Z",
            ])
            .env("PATH", path)
            .output()
            .context("running the since probe")
    }
}
impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
#[test]
fn equal_reads_pass_and_report_counts() -> Result<()> {
    let output = Fake::new("equal")?.run()?;
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("compared 1 listings, kept 1 comments, read whole 1, differing 0")
    );
    Ok(())
}
#[test]
fn missing_twice_fails_and_names_id() -> Result<()> {
    let output = Fake::new("missing")?.run()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output).contains("123"), "{}", text(&output));
    Ok(())
}
#[test]
fn a_difference_seen_once_is_not_reported() -> Result<()> {
    let output = Fake::new("transient")?.run()?;
    assert!(output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("differing 0"));
    Ok(())
}
#[test]
fn no_items_is_unknown() -> Result<()> {
    let output = Fake::new("empty")?.run()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output).contains("UNKNOWN: compared nothing"));
    Ok(())
}

#[test]
fn a_pull_request_compares_review_comments_too() -> Result<()> {
    let output = Fake::new("pull")?.run()?;
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("compared 2 listings, kept 2 comments, read whole 2, differing 0"),
        "{}",
        text(&output)
    );
    Ok(())
}

#[test]
fn a_paged_since_answer_is_counted_as_fallback_not_a_difference() -> Result<()> {
    let output = Fake::new("paged")?.run()?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output)
            .contains("compared 0 listings, kept 0 comments, read whole 1, differing 0, paged 1"),
        "{}",
        text(&output)
    );
    assert!(
        text(&output).contains("UNKNOWN: compared nothing"),
        "{}",
        text(&output)
    );
    Ok(())
}

#[test]
fn a_mixed_comparison_excludes_paged_listings_and_their_comments() -> Result<()> {
    let output = Fake::new("mixed")?.run()?;
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        text(&output)
            .contains("compared 1 listings, kept 1 comments, read whole 2, differing 0, paged 1"),
        "{}",
        text(&output)
    );
    Ok(())
}

#[test]
fn malformed_response_headers_fail_with_the_listing_name() -> Result<()> {
    let output = Fake::new("malformed")?.run()?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output)
            .contains("could not read response headers for example-org/tasks#1 issue-comments"),
        "{}",
        text(&output)
    );
    Ok(())
}
