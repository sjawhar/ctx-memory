//! Thread ingest's runner contract, exercised through the actual shell functions with a `ctx`
//! stand-in. The stand-in stores entries independently per thread and records marker moves.

use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, runner_lib, scratch};

const W1: &str = "20261030T120000Z-0000";
const A: &str = "echo:A";
const B: &str = "echo:B";
const C: &str = "echo:C";
const D: &str = "echo:D";

// The stand-in's per-thread entry files avoid sharing a writable JSON document between the
// parallel workers. `starts/` is a barrier: in the concurrency test no worker can finish until
// four have actually entered `ctx extract`.
const HARNESS: &str = r#"
set -eu
CTX_DATA_DIR="$TEST_ROOT/data"
CTX_EXTRACT_WORKERS=4
CTX_INGEST_MODE=threads
run_name=runner-test
replay_mode=false
replay_file=
CTX_CYCLE_MAX_WINDOWS=
CTX_JOB_TIMEOUT_SECONDS=
runner_lib="$RUNNER_LIB"
mkdir -p "$TEST_ROOT/entries" "$TEST_ROOT/starts" "$CTX_DATA_DIR"
. "$runner_lib/ledger.sh"
. "$runner_lib/threads.sh"
validate_pending() { :; }
refuse() { echo "run-cycle: $*" >&2; exit 1; }
job_ctx() { ctx "$@"; }
ctx() {
    [ "${1-}" != --json ] || shift
    case "${1-}" in
    pending)
        mark=$(cat "$TEST_ROOT/marker" 2>/dev/null || :)
        jq -c --arg mark "$mark" '.data.windows |= map(select(.window > $mark)) |
            .data.threads |= map(.windows |= map(select(. > $mark)) | select(.windows | length > 0))' "$TEST_ROOT/pending" ;;
    marker)
        case "${2-}" in
        advance) printf '%s\n' "$3" > "$TEST_ROOT/marker"; printf 'advance %s\n' "$3" >> "$TEST_ROOT/moves" ;;
        page) printf 'page %s %s\n' "$3" "$4" >> "$TEST_ROOT/moves" ;;
        show) jq -nc --arg w "$(cat "$TEST_ROOT/marker" 2>/dev/null || :)" '{data:{marker: (if $w=="" then null else {window:$w} end)}}' ;;
        *) return 2 ;;
        esac ;;
    thread)
        shift
        key=
        for arg in "$@"; do case "$arg" in --*) ;; *) key=$arg ;; esac; done
        file="$TEST_ROOT/entries/$(printf '%s' "$key" | tr ':/ ' '___')"
        if [ -f "$file" ]; then entry=$(cat "$file"); else entry=null; fi
        jq -nc --argjson entry "$entry" '{data:{ledger:$entry}}' ;;
    extract)
        shift
        if [ "${1-}" = release ]; then
            key=$2
            printf '%s\n' "$key" >> "$TEST_ROOT/releases"
            file="$TEST_ROOT/entries/$(printf '%s' "$key" | tr ':/ ' '___')"
            jq -nc --arg w "$TEST_WINDOW" '{covered_through:$w,outcome:"released"}' > "$file"
            return 0
        fi
        session=runner-test
        number=1
        while [ "$#" -gt 0 ]; do
            case "$1" in
            --session) session=$2; shift 2 ;;
            --first) number=$2; shift 2 ;;
            --replay|--json) shift ;;
            --max-tokens) shift 2 ;;
            *) break ;;
            esac
        done
        result=0
        for key in "$@"; do
            printf '%s\n' "$key" >> "$TEST_ROOT/calls"
            file="$TEST_ROOT/entries/$(printf '%s' "$key" | tr ':/ ' '___')"
            if [ -f "$TEST_ROOT/barrier" ]; then
                : > "$TEST_ROOT/starts/$(printf '%s' "$key" | tr ':/ ' '___')"
                n=0
                while [ "$(find "$TEST_ROOT/starts" -type f | wc -l)" -lt 4 ]; do
                    n=$((n+1)); [ "$n" -lt 100 ] || return 1; sleep 0.1
                done
            fi
            kind=$(jq -r --arg key "$key" '.[$key] // "written"' "$TEST_ROOT/outcomes")
            if [ "$kind" = held ] || [ "$kind" = held-no-details ]; then
                result=1
                if [ "$kind" = held-no-details ]; then
                    printf '{"type":"message_end","session":"%s.t%s","message":{"stopReason":"refusal"}}\n' "$session" "$number"
                else
                    printf '{"type":"message_end","session":"%s.t%s","message":{"stopReason":"refusal","stopDetails":{"type":"refusal"}}}\n' "$session" "$number"
                fi
                printf 'ctx extract: %s held: model refusal\n' "$key"
            else
                [ "$kind" = unchanged ] || [ "$kind" = filtered ] || printf '%s\n' "$key" >> "$TEST_ROOT/model-calls"
                jq -nc --arg w "$TEST_WINDOW" --arg kind "$kind" '{covered_through:$w,outcome:$kind}' > "$file"
                printf '{"type":"message_end","session":"%s.t%s","message":{"stopReason":"%s"},"cost":0}\n' "$session" "$number" "$kind"
            fi
            number=$((number+1))
        done
        return "$result" ;;
    *) return 2 ;;
    esac
}
pending=$(cat "$TEST_ROOT/pending")
"#;

/// The runner library a test runs: this checkout's, or the one `CTX_TEST_THREAD_RUNNER_LIB`
/// names, so a test can be run against another runner (main's, or a deliberately broken copy).
fn test_runner_lib() -> PathBuf {
    std::env::var_os("CTX_TEST_THREAD_RUNNER_LIB").map_or_else(runner_lib, PathBuf::from)
}

struct Harness(PathBuf);
impl Harness {
    fn new(label: &str, threads: &[&str], outcomes: &Value) -> Result<Self> {
        let root = scratch(label)?;
        let pending = json!({"data":{
            "windows":[{"window":W1,"listed_pointers":threads}],
            "threads":threads.iter().map(|key|json!({"thread_key":key,"new_pointers":[key],"windows":[W1]})).collect::<Vec<_>>()
        }});
        std::fs::write(root.join("pending"), pending.to_string())?;
        std::fs::write(root.join("outcomes"), outcomes.to_string())?;
        Ok(Self(root))
    }
    fn run(&self, command: &str) -> Result<Output> {
        Command::new("sh")
            .arg("-c")
            .arg(format!("{HARNESS}\n{command}\n"))
            .env("TEST_ROOT", &self.0)
            .env("TEST_WINDOW", W1)
            .env("RUNNER_LIB", test_runner_lib())
            .output()
            .context("running the thread runner")
    }
    fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.0.join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
    fn succeeded(&self, command: &str) -> Result<String> {
        let out = self.run(command)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?)
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        let _ = remove_scratch(&self.0);
    }
}

#[test]
fn marker_waits_when_only_one_of_two_threads_is_covered() -> Result<()> {
    let h = Harness::new("extract-marker", &[A, B], &json!({(B):"held"}))?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(h.lines("moves").is_empty(), "{:?}", h.lines("moves"));
    assert_eq!(h.lines("calls").len(), 2);
    Ok(())
}

#[test]
fn a_held_thread_holds_its_window_until_release() -> Result<()> {
    let h = Harness::new("extract-release", &[A], &json!({(A):"held"}))?;
    let out =
        h.succeeded("run_threads || :; release_thread 'echo:A' 'operator checked'; run_threads")?;
    assert_eq!(h.lines("releases"), vec![A]);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    assert!(
        out.contains("run-cycle: the session was stopped by a model refusal:"),
        "{out}"
    );
    Ok(())
}

/// A model can refuse without a stop-details object; the refusal alert must still get its line.
#[test]
fn a_refusal_without_details_prints_the_refusal_line() -> Result<()> {
    let h = Harness::new(
        "extract-refusal-no-details",
        &[A],
        &json!({(A):"held-no-details"}),
    )?;
    let out = h.run("run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8(out.stdout)?;
    assert!(
        text.contains("run-cycle: the session was stopped by a model refusal: runner-test.t1"),
        "{text}"
    );
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    Ok(())
}

/// A thread held on one cycle is tried again on the next; the new entry lets its window pass.
#[test]
fn a_held_thread_can_recover_on_the_next_cycle() -> Result<()> {
    let h = Harness::new("extract-recovery", &[A], &json!({(A):"held"}))?;
    let first = h.run("run_threads")?;
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    std::fs::write(h.0.join("outcomes"), json!({(A):"written"}).to_string())?;
    let second = h.run("run_threads")?;
    assert!(second.status.success(), "{second:?}");
    assert_eq!(h.lines("calls"), vec![A, A]);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}
#[test]
fn a_filtered_thread_passes_its_window() -> Result<()> {
    let h = Harness::new("extract-filtered", &[A], &json!({(A):"filtered"}))?;
    h.succeeded("run_threads")?;
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    assert_eq!(h.lines("model-calls"), Vec::<String>::new());
    Ok(())
}

#[test]
fn four_workers_run_at_once_and_each_thread_goes_to_one_worker() -> Result<()> {
    let h = Harness::new("extract-workers", &[A, B, C, D], &json!({}))?;
    std::fs::write(h.0.join("barrier"), "")?;
    h.succeeded("run_threads")?;
    let mut calls = h.lines("calls");
    calls.sort();
    assert_eq!(calls, vec![A, B, C, D]);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

#[test]
fn unchanged_threads_make_no_model_request_and_move_the_marker() -> Result<()> {
    let h = Harness::new(
        "extract-unchanged",
        &[A, B],
        &json!({(A):"unchanged", (B):"unchanged"}),
    )?;
    h.succeeded("run_threads")?;
    assert_eq!(h.lines("model-calls"), Vec::<String>::new());
    assert_eq!(h.lines("calls").len(), 2);
    assert_eq!(h.lines("moves"), vec![format!("advance {W1}")]);
    Ok(())
}

/// `run-cycle.sh`'s thread-mode branch, from its comment to the windows-mode setup after it.
fn thread_branch() -> Result<String> {
    let script = crate::fixtures::runner("run-cycle.sh")?;
    let (_, branch) = script
        .split_once("# Thread mode makes no agent sessions.")
        .context("thread mode branch")?;
    let (_, branch) = branch.split_once('\n').context("thread mode comment")?;
    let (branch, _) = branch
        .split_once("# The session's transcript directory")
        .context("end of thread mode branch")?;
    Ok(branch.to_owned())
}

/// Thread mode does not intercept a maintenance pass. The branch below is taken directly from
/// the entrypoint, so the test fails if maintenance starts extract instead of continuing.
#[test]
fn maintenance_in_thread_mode_does_not_start_extraction() -> Result<()> {
    let branch = thread_branch()?;
    let script = format!(
        "set -eu\nCTX_INGEST_MODE=threads\npass=waiting-on\nrelease_key=\nreplay_file=\n\
         prepare_model_key() {{ :; }}\nrun_threads() {{ echo extraction-started; }}\n\
         {branch}\necho maintenance-continues\n"
    );
    let output = Command::new("sh").arg("-c").arg(script).output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        "maintenance-continues"
    );
    Ok(())
}

/// `ctx extract` reads the model key from `CTX_MODEL_KEY_FILE`, so the thread branch must name
/// the key file it wrote, to the processes it starts. Without it every extraction of a real run
/// is held for a missing key.
#[test]
fn thread_mode_names_the_key_file_for_ctx_extract() -> Result<()> {
    let branch = thread_branch()?;
    let program = format!(
        "set -eu\nCTX_INGEST_MODE=threads\npass=\nrelease_key=\nreplay_file=\n\
         KEY_FILE=/run/ctx-agent/model-key\nunset CTX_MODEL_KEY_FILE\n\
         prepare_model_key() {{ :; }}\n\
         run_threads() {{ sh -c 'printf %s \"${{CTX_MODEL_KEY_FILE-unset}}\"'; }}\n{branch}\n"
    );
    let output = Command::new("sh").arg("-c").arg(program).output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "/run/ctx-agent/model-key"
    );
    Ok(())
}

/// Every literal ingest-skill reference in `text` whose target under `skill` is missing.
fn missing_references(text: &str, skill: &std::path::Path) -> Result<Vec<String>> {
    let pattern = regex::Regex::new(r"skill://ctx-memory-ingest/references/([a-zA-Z0-9_-]+\.md)")?;
    Ok(pattern
        .captures_iter(text)
        .filter_map(|capture| capture.get(1))
        .filter(|name| !skill.join("references").join(name.as_str()).is_file())
        .map(|name| name.as_str().to_owned())
        .collect())
}

/// The old thread-only procedures are gone and every remaining prompt and skill reference has
/// a target. A missing `threads.md` planted in a fixture is detected, while a real target is not.
#[test]
fn no_prompt_or_skill_references_a_missing_file() -> Result<()> {
    let root = scratch("extract-skill-links")?;
    let fixture = root.join("fixture");
    std::fs::create_dir_all(fixture.join("references"))?;
    std::fs::write(fixture.join("references/windows.md"), "fixture")?;
    let planted = "skill://ctx-memory-ingest/references/threads.md";
    assert_eq!(missing_references(planted, &fixture)?, vec!["threads.md"]);
    assert_eq!(
        missing_references("skill://ctx-memory-ingest/references/windows.md.", &fixture)?,
        Vec::<String>::new()
    );
    remove_scratch(&root)?;

    let repo = crate::fixtures::repo();
    let skill = repo.join("skills/ctx-memory-ingest");
    for name in [
        "threads.md",
        "review.md",
        "cross-thread.md",
        "other-thread.md",
    ] {
        assert!(
            !skill.join("references").join(name).exists(),
            "{name} still exists"
        );
    }
    let mut files = vec![repo.join("runner/run-cycle.sh"), skill.join("SKILL.md")];
    for directory in [repo.join("runner/lib"), skill.join("references")] {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                files.push(entry.path());
            }
        }
    }
    for file in files {
        let text = std::fs::read_to_string(&file)?;
        let missing = missing_references(&text, &skill)?;
        assert!(missing.is_empty(), "{}: {missing:?}", file.display());
    }
    Ok(())
}

/// The same too-long message, released by main's original runner and this runner, must leave
/// identical disposition lines, state and output. Both calls use one time read from the clock.
#[test]
fn windows_release_matches_main_for_a_long_message() -> Result<()> {
    let baseline = Harness::new("release-main", &[A], &json!({}))?;
    let current = Harness::new("release-windows", &[A], &json!({}))?;
    let now = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()?;
    ensure!(now.status.success(), "reading the clock");
    let now = String::from_utf8(now.stdout)?.trim().to_owned();
    let initial = json!({"version":1,"handled":{},"failed":{(A):{"count":2}},
        "notes":[{"thread":A,"for":A},{"thread":B}],"reviews":[],"review_waiting":[]});
    for h in [&baseline, &current] {
        std::fs::create_dir_all(h.0.join("data/agent-sessions"))?;
        std::fs::create_dir_all(h.0.join("data/dispositions"))?;
        std::fs::write(
            h.0.join("data/agent-sessions/thread-state.json"),
            initial.to_string(),
        )?;
        let mut pending: Value = serde_json::from_slice(&std::fs::read(h.0.join("pending"))?)?;
        *pending
            .pointer_mut("/data/threads/0")
            .and_then(Value::as_object_mut)
            .context("the fixture's pending answer lists a thread")?
            .entry("text")
            .or_insert(Value::Null) = json!("x".repeat(262_145));
        std::fs::write(h.0.join("pending"), pending.to_string())?;
    }
    let setup = format!(
        "CTX_INGEST_MODE=windows\nAGENT_USER=ctx-agent\nledger_dir=\"$CTX_DATA_DIR/dispositions\"\n\
         as_agent_user() {{ return 1; }}\nchown() {{ :; }}\ndate() {{ printf '%s\\n' '{now}'; }}\n"
    );
    let base_script =
        format!("{setup}\n. \"$BASELINE\"\nload_thread_state\nrelease_thread '{A}' nothing-new");
    let base = Command::new("sh")
        .arg("-c")
        .arg(format!("{HARNESS}\n{base_script}\n"))
        .env("TEST_ROOT", &baseline.0)
        .env("TEST_WINDOW", W1)
        .env("RUNNER_LIB", runner_lib())
        .env(
            "BASELINE",
            crate::fixtures::repo().join("tests/fixtures/release-main.sh"),
        )
        .output()?;
    ensure!(
        base.status.success(),
        "baseline: {}",
        String::from_utf8_lossy(&base.stderr)
    );
    let actual = current.run(&format!("{setup}\nrelease_thread '{A}' nothing-new"))?;
    ensure!(
        actual.status.success(),
        "current: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    for path in [
        format!("data/dispositions/{W1}.jsonl"),
        "data/agent-sessions/thread-state.json".to_owned(),
    ] {
        let expected =
            std::fs::read(baseline.0.join(&path)).context("main wrote its release output")?;
        let observed =
            std::fs::read(current.0.join(&path)).context("this runner wrote its release output")?;
        assert_eq!(observed, expected, "{path}");
    }
    assert_eq!(actual.stdout, base.stdout);
    assert!(!current.0.join("releases").exists());
    Ok(())
}

/// A release follows the deployment's mode; it must not force thread mode at argument parsing.
#[test]
fn release_respects_windows_mode() -> Result<()> {
    let script = crate::fixtures::runner("run-cycle.sh")?;
    let (_, section) = script
        .split_once("# The run's mode:")
        .context("mode setup")?;
    let (_, section) = section.split_once('\n').context("mode comment")?;
    let (section, _) = section
        .split_once("# The execution's name")
        .context("mode end")?;
    let program = format!(
        "set -eu\nCTX_INGEST_MODE=windows\nset -- release '{A}' nothing-new\n{section}\nprintf '%s\\n' \"$CTX_INGEST_MODE\"\n"
    );
    let output = Command::new("sh").arg("-c").arg(program).output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout)?.trim(), "windows");
    Ok(())
}

/// The lease supervisor stops in-flight extract processes before it returns the lease. An
/// unsupervised shell is the control: its child writes the completion marker after it is killed.
#[test]
fn termination_stops_an_in_flight_extract_before_the_lease_returns() -> Result<()> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let h = Harness::new("extract-termination", &[A], &json!({}))?;
    let script = format!(
        r#"{HARNESS}
job_ctx() {{
    if [ "${{1-}}" = extract ]; then
        sh -c 'sleep 2; printf done > "$TEST_ROOT/completed"' &
        printf started > "$TEST_ROOT/started"
        wait "$!"
    else
        ctx "$@"
    fi
}}
run_threads
"#
    );
    let mut command = if std::env::var_os("CTX_TEST_NO_LEASE_CONTROL").is_some() {
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        command
    } else {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
        command.args(["lease", "run", "ingest", "--", "sh", "-c", &script]);
        command
    };
    let mut child = command
        .env("TEST_ROOT", &h.0)
        .env("TEST_WINDOW", W1)
        .env("RUNNER_LIB", test_runner_lib())
        .env_remove("CTX_LEASE_BUCKET")
        .env_remove("CTX_SERVER")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !h.0.join("started").exists() {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("runner exited before extraction started: {status}");
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("extract did not start");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let signal = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    assert!(signal.success());
    let status = child.wait()?;
    assert!(!status.success(), "{status}");
    std::thread::sleep(Duration::from_millis(2400));
    assert!(
        !h.0.join("completed").exists(),
        "an extract child survived lease shutdown"
    );
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    Ok(())
}

/// An unreadable oldest thread gets a worker before newer work even if its key sorts last.
#[test]
fn an_oldest_held_thread_is_not_starved_by_newer_keys() -> Result<()> {
    let h = Harness::new("extract-oldest", &[A], &json!({("echo:Z"):"held"}))?;
    let later = "20261030T121500Z-0000";
    let pending = json!({"data":{
        "windows":[{"window":W1,"listed_pointers":["echo:Z"]},
                   {"window":later,"listed_pointers":[A]}],
        "threads":[{"thread_key":A,"new_pointers":[A],"windows":[later]},
                   {"thread_key":"echo:Z","new_pointers":["echo:Z"],"windows":[W1]}]
    }});
    std::fs::write(h.0.join("pending"), pending.to_string())?;
    let out = h.run("CTX_EXTRACT_WORKERS=1; run_threads")?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(h.lines("calls"), vec!["echo:Z", A]);
    assert_eq!(h.lines("moves"), Vec::<String>::new());
    Ok(())
}
