//! Operator replay and release through the current thread runner.

use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{ensure, Result};
use serde_json::{json, Value};

pub(super) struct ReplayFixture {
    pub(super) root: PathBuf,
}

impl ReplayFixture {
    pub(super) fn new(label: &str) -> Result<Self> {
        Ok(Self {
            root: crate::fixtures::scratch(label)?,
        })
    }

    pub(super) fn run(&self, body: &str) -> Result<Output> {
        Ok(Command::new("sh")
            .args(["-eu", "-c", r#"
                . "$RUNNER_LIB/ledger.sh"
                . "$RUNNER_LIB/threads.sh"
                validate_pending() { :; }
                as_agent_user() { return 1; }
                chown() { :; }
                date() {
                    if [ "$*" = "+%s" ]; then printf '1797041880\n'
                    else printf '2026-12-12T02:18:00Z\n'; fi
                }
                CTX_DATA_DIR="$TEST_ROOT/data"
                AGENT_USER=ctx-agent
                ledger_dir="$CTX_DATA_DIR/dispositions"
                runner_lib="$RUNNER_LIB"
                refuse() { echo "$*" >&2; exit 1; }
                job_ctx() {
                    printf '%s\n' "$*" >> "$TEST_ROOT/calls"
                    case "$*" in
                        'pending --threads --json') cat "$TEST_ROOT/pending.json" ;;
                        'thread --json '*)
                            printf '%s\n' '{"data":{"threads":[{"thread_key":"echo:C0EXAMPLE01","records":[],"stored_messages":2},{"thread_key":"echo:C0EXAMPLE02","records":[],"stored_messages":1}]}}' ;;
                        '--json thread --unit '*) printf '%s\n' '{"data":{"ledger":null}}' ;;
                        'extract --replay '*)
                            if [ -f "$TEST_ROOT/fail-extraction" ]; then
                                rm "$TEST_ROOT/fail-extraction"
                                return 1
                            fi
                            printf '%s\n' '{"type":"message_end"}' ;;
                        'extract release '*) printf '%s\n' '{"data":{"released":true}}' ;;
                        *) echo "unexpected ctx call: $*" >&2; return 1 ;;
                    esac
                }
                run_name=trial-test
                CTX_EXTRACT_WORKERS=2
                replay_mode=false
                eval "$TEST_BODY"
            "#])
            .env("RUNNER_LIB", crate::fixtures::runner_lib())
            .env("TEST_ROOT", &self.root)
            .env("TEST_BODY", body)
            .output()?)
    }

    pub(super) fn calls(&self) -> String {
        std::fs::read_to_string(self.root.join("calls")).unwrap_or_default()
    }
}

impl Drop for ReplayFixture {
    fn drop(&mut self) {
        let _ = crate::fixtures::remove_scratch(&self.root);
    }
}

#[test]
fn replay_runs_the_listed_threads_and_moves_no_marker() -> Result<()> {
    let h = ReplayFixture::new("thread-replay")?;
    std::fs::write(
        h.root.join("replay.txt"),
        "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE01/record\necho:C0EXAMPLE02/record\n",
    )?;
    let out = h.run("read_replay_threads \"$TEST_ROOT/replay.txt\"; run_threads")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    assert!(!calls.contains("marker advance"), "{calls}");
    assert!(!calls.contains("pending"), "{calls}");
    assert!(
        calls.contains("extract --replay --session trial-test --first 1 echo:C0EXAMPLE01"),
        "{calls}"
    );
    assert!(
        calls.contains("extract --replay --session trial-test --first 2 echo:C0EXAMPLE02"),
        "{calls}"
    );
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("extract --replay "))
            .count(),
        2,
        "{calls}"
    );
    Ok(())
}

#[test]
fn replay_refuses_a_threads_file_with_a_line_that_is_not_a_pointer() -> Result<()> {
    let h = ReplayFixture::new("thread-replay-bad")?;
    std::fs::write(
        h.root.join("replay.txt"),
        "echo:C0EXAMPLE01/record\nnot a pointer\n",
    )?;
    let out = h.run("read_replay_threads \"$TEST_ROOT/replay.txt\"")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("pointer"));
    assert!(!h.calls().contains("extract "));
    Ok(())
}

#[test]
fn a_replay_that_succeeds_after_a_prior_failure_does_not_keep_a_transient_blocked_exit(
) -> Result<()> {
    let h = ReplayFixture::new("thread-replay-recovered")?;
    std::fs::write(h.root.join("replay.txt"), "echo:C0EXAMPLE01/record\n")?;
    std::fs::write(h.root.join("fail-extraction"), "")?;
    let body = "read_replay_threads \"$TEST_ROOT/replay.txt\"; run_threads";
    let first = h.run(body)?;
    assert!(
        !first.status.success(),
        "failed extraction reported success"
    );
    let second = h.run(body)?;
    ensure!(
        second.status.success(),
        "all replay keys recovered but the replay failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(!h.calls().contains("marker advance"));
    Ok(())
}
#[test]
fn thread_release_uses_the_server_ledger() -> Result<()> {
    let h = ReplayFixture::new("thread-release")?;
    let out = h.run("CTX_INGEST_MODE=threads; release_thread echo:C0EXAMPLE01 nothing-new")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(value, json!({"data":{"released":true}}));
    assert_eq!(
        h.calls(),
        "extract release echo:C0EXAMPLE01 --reason nothing-new\n"
    );
    assert!(!h.root.join("data/dispositions").exists());
    assert!(!h
        .root
        .join("data/agent-sessions/thread-state.json")
        .exists());
    Ok(())
}

fn windows_release_fixture(h: &ReplayFixture) -> Result<()> {
    std::fs::create_dir_all(h.root.join("data/agent-sessions"))?;
    std::fs::create_dir_all(h.root.join("data/dispositions"))?;
    std::fs::write(
        h.root.join("pending.json"),
        json!({"data":{
            "windows":[{"window":"20261212T001500Z-0000",
                "window_end":"2026-12-12T00:15:00Z",
                "listed_pointers":["echo:A/0","echo:A/1"]}],
            "threads":[{"thread_key":"echo:A","new_pointers":["echo:A/0","echo:A/1"],
                "windows":["20261212T001500Z-0000"],"delivered":[]}]
        }})
        .to_string(),
    )?;
    Ok(())
}

#[test]
fn release_records_its_reason_and_lets_the_next_cycle_pass_the_window() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let h = ReplayFixture::new("windows-release")?;
    windows_release_fixture(&h)?;
    let out = h.run(
        r#"CTX_INGEST_MODE=windows
        release_thread echo:A nothing-new
        marker_action "$pending" "$(passable_windows "$pending")"
    "#,
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("advance 20261212T001500Z-0000"));
    let state: Value = serde_json::from_slice(&std::fs::read(
        h.root.join("data/agent-sessions/thread-state.json"),
    )?)?;
    assert_eq!(
        state.pointer("/handled/echo:A/outcome"),
        Some(&json!("released:nothing-new"))
    );
    assert_eq!(
        std::fs::metadata(h.root.join("data/dispositions/20261212T001500Z-0000.jsonl"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let ledger =
        std::fs::read_to_string(h.root.join("data/dispositions/20261212T001500Z-0000.jsonl"))?;
    let entries: Vec<Value> = ledger
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?;
    assert_eq!(entries.len(), 2);
    for (entry, pointer) in entries.iter().zip(["echo:A/0", "echo:A/1"]) {
        assert_eq!(entry.get("pointer"), Some(&json!(pointer)));
        assert_eq!(entry.get("reason"), Some(&json!("released:nothing-new")));
    }
    assert!(!h.calls().contains("extract "));
    Ok(())
}

#[test]
fn release_refuses_a_key_the_pending_answer_does_not_list_and_a_reason_not_in_the_list(
) -> Result<()> {
    let h = ReplayFixture::new("windows-release-bad")?;
    windows_release_fixture(&h)?;
    for body in [
        "CTX_INGEST_MODE=windows; release_thread echo:Z nothing-new",
        "CTX_INGEST_MODE=windows; release_thread echo:A maybe",
    ] {
        assert!(!h.run(body)?.status.success());
    }
    assert!(!h.calls().contains("extract "));
    assert!(!h
        .root
        .join("data/agent-sessions/thread-state.json")
        .exists());
    Ok(())
}
