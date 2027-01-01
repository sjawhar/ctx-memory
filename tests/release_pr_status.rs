//! `scripts/release-pr-status`, which sets the commit status `test` on the release pull request's
//! head for `.github/workflows/release-pr.yml`: `pending` before that workflow calls ci.yml on the
//! head, then the call's result. Each test runs the script by its path, through its own shebang,
//! as the workflow does, with its inputs in the environment, a stub `gh` and a stub `sleep` first
//! on PATH. The stub `gh` answers only a status POST on the head, which it fails as many first
//! times as `post-fails` says, and refuses any other call; it keeps every call in `calls` and each
//! status it set in `states`. The stub `sleep` returns at once and keeps each delay in `sleeps`.

mod support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context as _, Result};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// The run the statuses link to: the release-plz run, by the run id the job's environment gives.
const RUN_URL: &str = "https://github.com/example/tree/actions/runs/777";

struct Rig {
    root: support::ScratchDir,
}

impl Rig {
    fn new(label: &str) -> Result<Self> {
        let root = support::scratch(label)?;
        fs::write(root.join("post-fails"), "0")?;
        for name in ["states", "calls", "sleeps"] {
            fs::write(root.join(name), "")?;
        }
        support::write_executable(
            &root.join("gh"),
            r#"#!/bin/sh
set -eu
echo "$*" >> "$FAKE_ROOT/calls"
[ "$1 $2 $3 $4" = 'api --method POST repos/example/tree/statuses/0123456789abcdef0123456789abcdef01234567' ] || exit 64
n=$(cat "$FAKE_ROOT/post-fails")
if [ "$n" -gt 0 ]; then
  echo $((n - 1)) > "$FAKE_ROOT/post-fails"
  echo 'HTTP 502: Bad Gateway' >&2
  exit 1
fi
for a in "$@"; do case $a in state=*) echo "${a#state=}" >> "$FAKE_ROOT/states" ;; esac; done
"#,
        )?;
        support::write_executable(
            &root.join("sleep"),
            "#!/bin/sh\necho \"$1\" >> \"$FAKE_ROOT/sleeps\"\n",
        )?;
        Ok(Self { root })
    }

    fn post_fails(&self, count: u32) -> Result<()> {
        fs::write(self.root.join("post-fails"), count.to_string())?;
        Ok(())
    }

    fn lines(&self, name: &str) -> Result<Vec<String>> {
        Ok(fs::read_to_string(self.root.join(name))?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    fn run(&self, args: &[&str]) -> Result<Output> {
        self.run_with(args, SHA)
    }

    fn run_with(&self, args: &[&str], sha: &str) -> Result<Output> {
        self.command(args, sha)
            .output()
            .context("running release-pr-status")
    }

    /// The script as the workflow runs it, with `args`, its environment and `sha` as SHA.
    fn command(&self, args: &[&str], sha: &str) -> Command {
        let mut command = Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/release-pr-status"
        ));
        command
            .args(args)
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
            .env("GITHUB_RUN_ID", "777")
            .env("SHA", sha);
        command
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The one call the script makes to set `test` to `state` with `description`.
fn post(state: &str, description: &str) -> String {
    format!(
        "api --method POST repos/example/tree/statuses/{SHA} -f state={state} -f context=test \
         -f description={description} -f target_url={RUN_URL}"
    )
}

/// Runs the script with `arg` and checks the exit code, the one POST it made, and that it read
/// nothing and waited for nothing.
fn sets(arg: &str, code: i32, state: &str, description: &str) -> Result<()> {
    let rig = Rig::new(&format!("release-status-{arg}"))?;
    let output = rig.run(&[arg])?;
    assert_eq!(output.status.code(), Some(code), "{}", text(&output));
    assert_eq!(rig.lines("calls")?, [post(state, description)]);
    assert_eq!(rig.lines("states")?, [state]);
    assert_eq!(rig.lines("sleeps")?, Vec::<String>::new());
    Ok(())
}

#[test]
fn pending_sets_pending_with_one_post_and_no_read() -> Result<()> {
    sets("pending", 0, "pending", "ci.yml is running on this commit")
}

#[test]
fn a_call_that_passed_sets_success() -> Result<()> {
    sets("success", 0, "success", "ci.yml passed on this commit")
}

#[test]
fn a_call_that_failed_sets_failure_and_exits_1() -> Result<()> {
    sets("failure", 1, "failure", "ci.yml failed on this commit")
}

#[test]
fn a_cancelled_or_timed_out_call_sets_error_and_exits_1() -> Result<()> {
    sets(
        "cancelled",
        1,
        "error",
        "ci.yml was cancelled or ran past its time limit on this commit",
    )
}

#[test]
fn a_call_that_never_started_sets_error_and_exits_1() -> Result<()> {
    sets("skipped", 1, "error", "ci.yml did not start on this commit")
}

/// A result GitHub does not document, or none, still ends `test`, so the pull request never stays
/// pending.
#[test]
fn any_other_result_sets_error_and_exits_1() -> Result<()> {
    sets(
        "neutral",
        1,
        "error",
        "ci.yml ended 'neutral' on this commit",
    )?;
    sets("", 1, "error", "ci.yml ended '' on this commit")
}

#[test]
fn a_failed_status_post_is_tried_again_after_10_s() -> Result<()> {
    let rig = Rig::new("release-status-post-retry")?;
    rig.post_fails(1)?;
    let output = rig.run(&["success"])?;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(
        rig.lines("calls")?,
        [
            post("success", "ci.yml passed on this commit"),
            post("success", "ci.yml passed on this commit")
        ]
    );
    assert_eq!(rig.lines("states")?, ["success"]);
    assert_eq!(rig.lines("sleeps")?, ["10"]);
    Ok(())
}

#[test]
fn a_status_post_that_fails_five_times_exits_1() -> Result<()> {
    let rig = Rig::new("release-status-post-exhausted")?;
    rig.post_fails(5)?;
    let output = rig.run(&["pending"])?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(
        rig.lines("calls")?,
        vec![post("pending", "ci.yml is running on this commit"); 5]
    );
    assert_eq!(rig.lines("states")?, Vec::<String>::new());
    assert_eq!(rig.lines("sleeps")?, vec!["10".to_owned(); 5]);
    assert!(
        text(&output).contains("the commit status test could not be set to pending"),
        "{}",
        text(&output)
    );
    Ok(())
}

#[test]
fn a_missing_or_malformed_input_exits_2_and_calls_nothing() -> Result<()> {
    let rig = Rig::new("release-status-inputs")?;
    let mut runs = Vec::new();
    for (args, sha) in [
        (&[][..], SHA),
        (&["success", "failure"][..], SHA),
        (&["success"][..], "0123456"),
    ] {
        runs.push(rig.run_with(args, sha)?);
    }
    for (name, value) in [
        ("GITHUB_REPOSITORY", "example"),
        ("GITHUB_SERVER_URL", "http://github.com"),
        ("GITHUB_RUN_ID", "run-777"),
    ] {
        let mut command = rig.command(&["success"], SHA);
        runs.push(command.env(name, value).output()?);
    }
    for output in runs {
        assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    }
    assert_eq!(rig.lines("calls")?, Vec::<String>::new());
    Ok(())
}

/// Runs git with `args` in `repo`, with no user or system configuration, and returns its output.
fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .context("running git")?;
    anyhow::ensure!(output.status.success(), "git {args:?}: {}", text(&output));
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// `tip` says, from the local checkout alone, whether this run's push is still main's tip, the
/// commit the job checked out. A run whose push main has moved past gets tip=false, unless main's
/// tip asked GitHub to start no run; the repository has no remote and the stub gh takes no call,
/// so the step sends no request.
#[test]
fn a_run_whose_push_main_has_moved_past_sets_nothing() -> Result<()> {
    let rig = Rig::new("release-status-tip")?;
    let repo = rig.root.join("main");
    fs::create_dir(&repo)?;
    git(&repo, &["init", "--quiet"])?;
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "older push"],
    )?;
    let older = git(&repo, &["rev-parse", "HEAD"])?;
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "newer push"],
    )?;
    let newer = git(&repo, &["rev-parse", "HEAD"])?;
    let tip = |pushed: &str| -> Result<(Option<i32>, String)> {
        let out = rig.root.join("github-output");
        fs::write(&out, "")?;
        let mut command = rig.command(&["tip"], SHA);
        let output = command
            .current_dir(&repo)
            .env("GITHUB_SHA", pushed)
            .env("GITHUB_OUTPUT", &out)
            .output()?;
        Ok((output.status.code(), fs::read_to_string(&out)?))
    };
    let mut outputs = vec![tip(&older)?, tip(&newer)?, tip("0123456")?];
    // main's tip asks GitHub to start no run for its push, so no newer run comes.
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "docs only [skip ci]"],
    )?;
    outputs.push(tip(&older)?);
    let expected = [
        (0, "tip=false\n"),
        (0, "tip=true\n"),
        (2, ""),
        (0, "tip=true\n"),
    ];
    let expected: Vec<_> = expected
        .iter()
        .map(|&(code, out)| (Some(code), out.to_owned()))
        .collect();
    assert_eq!(outputs, expected);
    assert_eq!(rig.lines("calls")?, Vec::<String>::new());
    assert_eq!(rig.lines("states")?, Vec::<String>::new());
    Ok(())
}

/// release-pr.yml as written: in the job release-pr, only the checkout, which keeps no credential,
/// comes before the tip step, and every step after it runs only while the tip step said tip=true
/// or, for the pending step, once the package step (gated on it) named the head; ci and status run
/// only on the head the pending step wrote after `test` was set pending. So a run that started late
/// or was run again after main moved makes no release-plz write, sets no status and calls nothing.
#[test]
fn release_pr_yml_writes_nothing_once_main_has_moved_past() -> Result<()> {
    let workflow = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/.github/workflows/release-pr.yml"
    ))?;
    let (job, later) = workflow
        .split_once("\n  ci:\n")
        .context("release-pr.yml has a job ci")?;
    let (ci, status) = later
        .split_once("\n  status:\n")
        .context("release-pr.yml has a job status")?;
    let steps: Vec<&str> = job.split("\n      - ").skip(1).collect();
    let tip = steps
        .iter()
        .position(|step| step.contains("run: scripts/release-pr-status tip"))
        .context("release-pr has a tip step")?;
    assert_eq!(tip, 1, "only the checkout comes before the tip step");
    let checkout = steps.first().context("release-pr has steps")?;
    assert!(
        checkout.starts_with("uses: actions/checkout@")
            && checkout.contains("persist-credentials: false")
    );
    for step in steps.iter().skip(2) {
        let gated = step.contains("if: steps.tip.outputs.tip == 'true'")
            || step.contains("if: steps.package.outputs.branch != ''");
        assert!(gated, "this step runs after main moved past: {step}");
    }
    for id in ["release-plz", "package"] {
        let step = steps
            .iter()
            .find(|step| step.contains(&format!("id: {id}\n")))
            .with_context(|| format!("release-pr has the step {id}"))?;
        assert!(
            step.contains("if: steps.tip.outputs.tip == 'true'"),
            "{step}"
        );
    }
    assert!(job.contains("sha: ${{ steps.pending.outputs.sha }}"));
    assert!(job.contains(
        "scripts/release-pr-status pending\n          printf 'sha=%s\\n' \"$SHA\" >> \"$GITHUB_OUTPUT\""
    ));
    assert!(
        ci.contains("if: needs.release-pr.outputs.sha != ''"),
        "{ci}"
    );
    assert!(
        status.contains("if: always() && needs.release-pr.outputs.sha != ''"),
        "{status}"
    );
    Ok(())
}
