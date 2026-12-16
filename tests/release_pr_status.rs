//! `scripts/release-pr-status`, which release-plz.yml's job release-pr runs to report ci.yml's
//! result on the release pull request's head as the commit status `test`. Each test runs the
//! script by its path, through its own shebang, as the workflow does, with its inputs in the
//! environment, a stub `gh` and a stub `sleep` first on PATH. The stub `gh` reads its answers from
//! files: what `run list` finds, what `run view` answers, and how many of the first calls of each
//! kind fail; it keeps each commit status it set, in order, in `states`. The stub `sleep` returns
//! at once and keeps each delay it was given in `sleeps`, so the tests pin the waits and limits.

mod support;

use std::fs;
use std::process::{Command, Output};

use anyhow::{Context as _, Result};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// ci.yml's run by hand on this commit, 4242, alone.
const THIS_RUN: &str =
    r#"[{"databaseId": 4242, "headSha": "0123456789abcdef0123456789abcdef01234567"}]"#;

/// The newer run of another commit of the branch, 9999, then this commit's, 4242.
const ANOTHER_FIRST: &str = r#"[{"databaseId": 9999, "headSha": "ffffffffffffffffffffffffffffffffffffffff"}, {"databaseId": 4242, "headSha": "0123456789abcdef0123456789abcdef01234567"}]"#;

/// Another commit's run alone.
const ANOTHER_ONLY: &str =
    r#"[{"databaseId": 9999, "headSha": "ffffffffffffffffffffffffffffffffffffffff"}]"#;

struct Rig {
    root: support::ScratchDir,
}

impl Rig {
    /// `runs` is the JSON list of ci.yml's runs by hand on the branch, newest first, to which
    /// `run list` applies the script's own `--jq` filter, as gh does; `view` is what `run view`
    /// answers.
    fn new(label: &str, runs: &str, view: &str) -> Result<Self> {
        let root = support::scratch(label)?;
        fs::write(root.join("runs.json"), runs)?;
        fs::write(root.join("view"), view)?;
        for name in ["list-fails", "view-fails", "post-fails"] {
            fs::write(root.join(name), "0")?;
        }
        for name in ["post-fails-each", "states", "calls", "sleeps"] {
            fs::write(root.join(name), "")?;
        }
        support::write_executable(
            &root.join("gh"),
            r#"#!/bin/sh
set -eu
echo "$*" >> "$FAKE_ROOT/calls"
# fail <kind>: whether this call is one of the first <kind>-fails calls of its kind, counted.
fail() {
  n=$(cat "$FAKE_ROOT/$1-fails")
  if [ "$n" -gt 0 ]; then echo $((n - 1)) > "$FAKE_ROOT/$1-fails"; return 0; fi
  return 1
}
case "$1 $2" in
  'workflow run')
    [ "$*" = 'workflow run ci.yml --repo example/tree --ref release-plz-x' ] || exit 64 ;;
  'run list')
    if fail list; then echo 'HTTP 502: Bad Gateway' >&2; exit 1; fi
    filter='' prev=''
    for a in "$@"; do [ "$prev" = --jq ] && filter=$a; prev=$a; done
    [ -n "$filter" ] || exit 64
    jq -r "$filter" "$FAKE_ROOT/runs.json" ;;
  'run view')
    [ "$3" = 4242 ] || exit 64
    if fail view; then echo 'HTTP 502: Bad Gateway' >&2; exit 1; fi
    cat "$FAKE_ROOT/view" ;;
  'api --method')
    [ "$3 $4" = 'POST repos/example/tree/statuses/0123456789abcdef0123456789abcdef01234567' ] || exit 64
    state=''
    for a in "$@"; do case $a in state=*) state=${a#state=} ;; esac; done
    if fail post; then echo 'HTTP 502: Bad Gateway' >&2; exit 1; fi
    # post-fails-each: the first POST of each state fails once.
    if [ -s "$FAKE_ROOT/post-fails-each" ] && ! grep -qx "$state" "$FAKE_ROOT/post-fails-each.seen" 2>/dev/null; then
      echo "$state" >> "$FAKE_ROOT/post-fails-each.seen"; echo 'HTTP 502: Bad Gateway' >&2; exit 1
    fi
    echo "$state" >> "$FAKE_ROOT/states" ;;
  *) exit 64 ;;
esac
"#,
        )?;
        support::write_executable(
            &root.join("sleep"),
            "#!/bin/sh\necho \"$1\" >> \"$FAKE_ROOT/sleeps\"\n",
        )?;
        Ok(Self { root })
    }

    fn fails(&self, kind: &str, count: u32) -> Result<()> {
        fs::write(self.root.join(format!("{kind}-fails")), count.to_string())?;
        Ok(())
    }

    fn lines(&self, name: &str) -> Result<Vec<String>> {
        Ok(fs::read_to_string(self.root.join(name))?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    fn calls(&self, prefix: &str) -> Result<usize> {
        Ok(self
            .lines("calls")?
            .iter()
            .filter(|line| line.starts_with(prefix))
            .count())
    }

    fn run(&self) -> Result<Output> {
        Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/release-pr-status"
        ))
        .env(
            "PATH",
            format!(
                "{}:{}",
                self.root.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("FAKE_ROOT", &*self.root)
        .env("GITHUB_REPOSITORY", "example/tree")
        .env("GITHUB_SERVER_URL", "https://github.com")
        .env("BRANCH", "release-plz-x")
        .env("SHA", SHA)
        .output()
        .context("running release-pr-status")
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// `count` copies of `delay`.
fn waits(delay: &str, count: usize) -> Vec<String> {
    vec![delay.to_owned(); count]
}

#[test]
fn a_passing_run_sets_pending_then_success() -> Result<()> {
    let rig = Rig::new("release-status-pass", THIS_RUN, "completed success\n")?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["pending", "success"]);
    assert_eq!(rig.lines("sleeps")?, Vec::<String>::new());
    assert!(
        text(&output).contains("https://github.com/example/tree/actions/runs/4242"),
        "{}",
        text(&output)
    );
    Ok(())
}

#[test]
fn a_failed_run_sets_failure_and_exits_1() -> Result<()> {
    let rig = Rig::new("release-status-fail", THIS_RUN, "completed failure\n")?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["pending", "failure"]);
    Ok(())
}

#[test]
fn a_run_that_never_appears_sets_error_after_30_reads_10_s_apart() -> Result<()> {
    let rig = Rig::new("release-status-missing", "[]", "completed success\n")?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["error"]);
    assert_eq!(rig.calls("run list")?, 30);
    assert_eq!(rig.lines("sleeps")?, waits("10", 30));
    assert!(
        text(&output).contains("no run of ci.yml appeared"),
        "{}",
        text(&output)
    );
    Ok(())
}

#[test]
fn a_run_that_never_ends_sets_error_after_180_reads_30_s_apart() -> Result<()> {
    let rig = Rig::new("release-status-timeout", THIS_RUN, "in_progress \n")?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["pending", "error"]);
    assert_eq!(rig.calls("run view")?, 180);
    assert_eq!(rig.lines("sleeps")?, waits("30", 180));
    Ok(())
}

#[test]
fn a_failed_run_list_is_tried_again_after_10_s() -> Result<()> {
    let rig = Rig::new("release-status-list", THIS_RUN, "completed success\n")?;
    rig.fails("list", 1)?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["pending", "success"]);
    assert_eq!(rig.lines("sleeps")?, ["10"]);
    Ok(())
}

#[test]
fn a_failed_run_view_is_tried_again_after_30_s() -> Result<()> {
    let rig = Rig::new("release-status-view", THIS_RUN, "completed success\n")?;
    rig.fails("view", 1)?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["pending", "success"]);
    assert_eq!(rig.lines("sleeps")?, ["30"]);
    Ok(())
}

#[test]
fn each_failed_status_post_is_tried_again_after_10_s() -> Result<()> {
    let rig = Rig::new("release-status-post", THIS_RUN, "completed success\n")?;
    fs::write(rig.root.join("post-fails-each"), "yes\n")?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["pending", "success"]);
    assert_eq!(rig.calls("api --method POST")?, 4);
    assert_eq!(rig.lines("sleeps")?, ["10", "10"]);
    Ok(())
}

#[test]
fn a_status_post_that_fails_five_times_exits_1() -> Result<()> {
    let rig = Rig::new(
        "release-status-post-exhausted",
        THIS_RUN,
        "completed success\n",
    )?;
    rig.fails("post", 5)?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(rig.lines("states")?, Vec::<String>::new());
    assert_eq!(rig.calls("api --method POST")?, 5);
    assert_eq!(rig.lines("sleeps")?, waits("10", 5));
    assert!(
        text(&output).contains("the commit status test could not be set to pending"),
        "{}",
        text(&output)
    );
    Ok(())
}

#[test]
fn another_commits_newer_run_is_passed_over_for_this_commits() -> Result<()> {
    let rig = Rig::new(
        "release-status-other-first",
        ANOTHER_FIRST,
        "completed success\n",
    )?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["pending", "success"]);
    assert!(
        text(&output).contains("https://github.com/example/tree/actions/runs/4242"),
        "{}",
        text(&output)
    );
    Ok(())
}

#[test]
fn only_another_commits_run_sets_error_after_30_reads() -> Result<()> {
    let rig = Rig::new(
        "release-status-other-only",
        ANOTHER_ONLY,
        "completed success\n",
    )?;
    let output = rig.run()?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(rig.lines("states")?, ["error"]);
    assert_eq!(rig.calls("run list")?, 30);
    assert_eq!(rig.calls("run view")?, 0);
    Ok(())
}
