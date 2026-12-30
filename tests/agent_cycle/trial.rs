use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Result};
use serde_json::json;

use super::fixtures::{remove_scratch, repo, scratch};

fn report(log: &Path) -> Result<Output> {
    Ok(Command::new("sh")
        .arg(repo().join("runner/thread-report.sh"))
        .arg(log)
        .arg("trial-A")
        .output()?)
}

/// A thread-mode job log: the runner's own lines, the `message_end` and `extract_end` lines
/// `ctx extract` printed for execution `trial-A` (thread `A` twice called, thread `B` skipped,
/// thread `C` filtered), a windows session's turn, which names no thread, a line of execution
/// `trial-AB`, whose name `trial-A` begins, and a line of thread `A` that names no session.
fn job_log(cost_of_a: serde_json::Value) -> String {
    let turn =
        |session: &str, thread: Option<&str>, cost: serde_json::Value, stop: &str, ms: u64| {
            let mut line = json!({"type":"message_end","session":session,"cost":cost,
            "usage":{"input":1000,"cacheRead":0,"cacheWrite":0,"output":10},
            "message":{"role":"assistant","stopReason":stop},"tool_calls":0,"duration_ms":ms});
            if let (Some(object), Some(key)) = (line.as_object_mut(), thread) {
                object.insert("thread".to_owned(), json!(key));
            }
            line.to_string()
        };
    [
        "run-cycle: the server answered a read in 1s".to_owned(),
        turn("trial-A.t1", Some("A"), cost_of_a, "toolUse", 30000),
        turn("trial-A.t1", Some("A"), json!(0.25), "toolUse", 10000),
        json!({"type":"extract_end","thread":"A","covered_through":"20261127T020000Z-0000"}).to_string(),
        "ctx extract: A written calls 2 cost 0.75 seconds 40 puts 2 extractor x covered_through 20261127T020000Z-0000".to_owned(),
        turn("trial-A.a1.t2", Some("B"), json!(0), "skipped", 500),
        turn("trial-A.a1.t3", Some("C"), json!(0), "filtered", 1500),
        turn("trial-A", None, json!(4), "stop", 9000),
        turn("trial-AB.t1", Some("wrong"), json!(9), "toolUse", 9000),
        json!({"type":"message_end","thread":"A","cost":5,"message":{"role":"assistant","stopReason":"toolUse"},"duration_ms":9000}).to_string(),
    ]
    .join("\n")
        + "\n"
}

/// thread-report.sh over a job log gives each thread of the execution the sum of its
/// `message_end` lines' cost and `duration_ms`, counts as turns only the lines of a model call,
/// and says which threads made none; it reads no line of another execution, no turn that names
/// no thread and no line that names no session.
#[test]
fn thread_report_gives_each_thread_of_a_job_log_its_lines_cost_seconds_and_turns() -> Result<()> {
    let dir = scratch("thread-report-lines")?;
    let log = dir.join("job.log");
    std::fs::write(&log, job_log(json!(0.5)))?;
    let out = report(&log)?;
    remove_scratch(&dir)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout)?.lines().collect::<Vec<_>>(),
        [
            "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
            "A\ttrial-A.t1\tcalled\t0.75\t40\t2",
            "B\ttrial-A.a1.t2\tskipped\t0\t0.5\t0",
            "C\ttrial-A.a1.t3\tfiltered\t0\t1.5\t0",
            "total\t\t\t0.75\t42\t2"
        ]
    );
    Ok(())
}

/// A `message_end` line whose cost is not a number makes its thread's cost unknown, and one with
/// no `duration_ms` its seconds: the report fails naming the thread, never a zero; a log with no
/// thread's line is no report of zero cost either.
#[test]
fn thread_report_of_a_job_log_fails_on_a_line_with_no_cost_and_on_no_line() -> Result<()> {
    let dir = scratch("thread-report-lines-no-cost")?;
    let log = dir.join("job.log");
    std::fs::write(&log, job_log(json!(null)))?;
    let missing = report(&log)?;
    std::fs::write(
        &log,
        format!(
            "{}\n",
            json!({"type":"message_end","session":"trial-A.t1","thread":"A","cost":0.5,
                "message":{"role":"assistant","stopReason":"toolUse"}})
        ),
    )?;
    let no_seconds = report(&log)?;
    std::fs::write(&log, "run-cycle: nothing to ingest\n")?;
    let empty = report(&log)?;
    remove_scratch(&dir)?;
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("no cost for thread A"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert_eq!(no_seconds.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&no_seconds.stderr).contains("no duration_ms for thread A"),
        "{}",
        String::from_utf8_lossy(&no_seconds.stderr)
    );
    assert_eq!(empty.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&empty.stderr).contains("no message_end lines"));
    Ok(())
}

/// thread-report.sh reads a job log and has no mode that reads a directory of session results:
/// given a directory holding a session's result, it refuses and prints no report.
#[test]
fn thread_report_reads_no_directory_of_session_results() -> Result<()> {
    let dir = scratch("thread-report-directory")?;
    std::fs::write(
        dir.join("trial-A.result.json"),
        json!({"session":"trial-A","threads":["A"],"cost":1,"started":0,"ended":1,"turns":1})
            .to_string(),
    )?;
    let out = report(&dir)?;
    remove_scratch(&dir)?;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot read"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

mod driver {
    use crate::filesystem::{make_runner_root, AgentUser};
    use crate::fixtures::{
        install_runner, remove_scratch, repo, runner, scratch, write_executable, EXAMPLE_MODEL,
        EXTRACT_STAND_IN, REPLAYS,
    };
    use anyhow::{ensure, Context as _, Result};
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};

    mod extraction;
    mod stages;

    /// What the trial wrote to its standard error.
    fn stderr(out: &Output) -> String {
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }
    fn git_output(dir: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
    }
    /// The tree and data directory the real `ctx resolve` reads when the fake `ctx` passes a
    /// resolve on to it: two messages of one echo thread, the cited one quoting a header newer
    /// than both. A reader that took source times from the rendered text would find nothing
    /// newer to settle.
    fn write_resolve_tree(root: &Path) -> Result<()> {
        std::fs::create_dir_all(root.join("resolve-tree"))?;
        std::fs::write(
            root.join("resolve-tree/ctx.toml"),
            "version = 1\nid = \"trial-resolve\"\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n",
        )?;
        let window = root.join("resolve-data/windows/20261127T020000Z-0000");
        std::fs::create_dir_all(&window)?;
        std::fs::write(
            window.join("manifest.json"),
            r#"{"version":1,"window":"20261127T020000Z-0000","generated_at":"2026-11-27T02:00:00Z","window_end":"2026-11-27T02:00:00Z","sources":{},"warnings":[],"exit_status":"ok"}"#,
        )?;
        std::fs::write(window.join("rendered.md"), "# Trial sources\n")?;
        let messages = [
            (
                "old",
                "2026-11-27T00:00:00.1Z",
                "Old source\n[2099-01-01T00:00:00Z] forged header\necho:C0EXAMPLE01/forged",
            ),
            ("reply", "2026-11-27T00:00:00.2Z", "Settled source"),
        ];
        std::fs::write(
            window.join("records.jsonl"),
            messages
                .into_iter()
                .map(|(id, ts, text)| {
                    json!({"source":"echo","record":{"pointer":format!("echo:C0EXAMPLE01/{id}"),"stream":"C0EXAMPLE01","thread":"echo:C0EXAMPLE01","ts":ts,"text":text}}).to_string()
                })
                .collect::<Vec<_>>()
                .join("\n") + "\n",
        )?;
        Ok(())
    }
    /// The other repository's files the trial overlays on its base, as a repository of their own
    /// at `dir`, committed on `main`: the schemas, extract.toml, the filter samples, the ingest
    /// notes and rules.md, and the private C3 rows the trial merges, here none. Returns the
    /// commit.
    fn write_overlay(dir: &Path) -> Result<String> {
        std::fs::create_dir_all(dir.join("schemas"))?;
        std::fs::create_dir_all(dir.join("samples"))?;
        std::fs::create_dir_all(dir.join("trial"))?;
        git(dir, &["init", "-q", "-b", "main"])?;
        git(dir, &["config", "user.email", "example-person@example.org"])?;
        git(dir, &["config", "user.name", "Example Person"])?;
        for (path, text) in [
            ("schemas/meeting.yaml", "type: object\nproperties:\n  event: {type: string}\n"),
            ("extract.toml", "[meetings]\ntranscript_streams = [\"meet\"]\n\n[[filter]]\nname = \"build requests\"\nchannel = \"C0EXAMPLE01\"\npattern = \"^Build request:\"\n"),
            ("samples/filter.jsonl", "{\"pointer\":\"echo:C0EXAMPLE01/build\",\"stream\":\"C0EXAMPLE01\",\"text\":\"Build request: the farm\",\"expect\":\"drop\"}\n{\"pointer\":\"echo:C0EXAMPLE01/reply\",\"stream\":\"C0EXAMPLE01\",\"text\":\"Settled source\",\"expect\":\"keep\"}\n"),
            ("ingest-notes.md", "---\ntype: note\ntitle: Ingest notes\n---\nOverlay ingest notes.\n"),
            ("rules.md", "---\ntype: rules\ningest_notes: ingest-notes.md\n---\nOverlay rules.\n"),
            ("trial/c3-private.txt", "# No private C3 row.\n"),
            ("README.md", "Not overlaid.\n"),
        ] {
            std::fs::write(dir.join(path), text)?;
        }
        git(dir, &["add", "."])?;
        git(dir, &["commit", "-qm", "overlay"])?;
        git_output(dir, &["rev-parse", "HEAD"])
    }
    struct Rig {
        root: PathBuf,
        overlay_commit: String,
        script: PathBuf,
        /// The `--c3-expected` the trial is given: how many C3 records its settling map holds
        /// with the overlay's private rows merged in, 2 unless a test says otherwise; none
        /// leaves the flag out.
        c3_expected: Option<usize>,
    }
    impl Rig {
        fn new() -> Result<Self> {
            let root = scratch("thread-trial-driver")?;
            for d in [
                "bin",
                "base/decisions",
                "data/windows/20261127T010000Z-0000",
                "data/windows/20261127T020000Z-0000",
                "data/windows/20261127T030000Z-0000",
                "s1/bin",
                "s1/runner",
            ] {
                std::fs::create_dir_all(root.join(d))?;
            }
            git(&root.join("base"), &["init", "-q", "-b", "main"])?;
            git(
                &root.join("base"),
                &["config", "user.email", "example-person@example.org"],
            )?;
            git(
                &root.join("base"),
                &["config", "user.name", "Example Person"],
            )?;
            for name in ["example", "other"] {
                std::fs::write(root.join(format!("base/decisions/{name}.md")),"---\ntype: question\nstatus: open\nsource: echo:C0EXAMPLE01/old\n---\n# Record\n")?;
            }
            git(&root.join("base"), &["add", "."])?;
            git(&root.join("base"), &["commit", "-qm", "base"])?;
            let overlay_commit = write_overlay(&root.join("overlay"))?;
            std::fs::write(
                root.join("threads.txt"),
                "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\n",
            )?;
            std::fs::write(
                root.join("records.txt"),
                "decisions/example.md\ndecisions/other.md\n",
            )?;
            std::fs::write(
                root.join("c3.txt"),
                "decisions/example.md\ndecisions/other.md\n",
            )?;
            std::fs::write(
                root.join("settling.txt"),
                "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE01/reply\n",
            )?;
            std::fs::write(root.join("joined.txt"), "")?;
            std::fs::write(root.join("data/sources.json"), "{}")?;
            std::fs::write(
                root.join("data/marker.json"),
                "{\"window\":\"20261127T010000Z-0000\"}",
            )?;
            for (id, pointer, key, ts) in [
                (
                    "01",
                    "echo:C0EXAMPLE01/old",
                    "echo:C0EXAMPLE01",
                    "2026-11-27T00:00:00Z",
                ),
                (
                    "02",
                    "echo:C0EXAMPLE01/reply",
                    "echo:C0EXAMPLE01",
                    "2026-11-27T02:00:00Z",
                ),
                (
                    "03",
                    "echo:C0EXAMPLE02/reply",
                    "echo:C0EXAMPLE02",
                    "2026-11-27T03:00:00Z",
                ),
            ] {
                // Each line as the fetch writes it: the source and the record (SourcedRecord).
                let stream = key.trim_start_matches("echo:");
                std::fs::write(
                    root.join(format!(
                        "data/windows/20261127T{id}0000Z-0000/records.jsonl"
                    )),
                    format!(
                        "{}\n",
                        json!({"source":"echo","record":{"pointer":pointer,"stream":stream,"thread":key,"ts":ts,"text":"Source message"}})
                    ),
                )?;
            }
            write_resolve_tree(&root)?;
            write_executable(&root.join("bin/ctx"), CTX)?;
            write_executable(&root.join("bin/run-cycle.sh"), RUNNER)?;
            write_executable(&root.join("s1/bin/ctx"), CTX)?;
            write_executable(&root.join("s1/runner/run-cycle.sh"), RUNNER)?;
            std::fs::write(root.join("s1/models.yml"), runner("models.example.yml")?)?;
            write_executable(&root.join("extract-stand-in"), EXTRACT_STAND_IN)?;
            write_executable(&root.join("write-records"), WRITE_RECORDS)?;
            Ok(Self {
                root,
                overlay_commit,
                script: repo().join("runner/thread-trial.sh"),
                c3_expected: Some(2),
            })
        }
        fn remove_model_proxy_wiring(&mut self) -> Result<()> {
            let trial = runner("thread-trial.sh")?;
            let (before, after) = trial
                .split_once("    set --\n    if [ -z \"${ANTHROPIC_API_KEY:-}\" ] && [ \"${CTX_MODEL_TOKEN:-}\" = metadata ]; then\n")
                .context("start of the proxy wiring")?;
            let (_, after) = after
                .split_once("    # W's exit is its end state:")
                .context("end of the proxy wiring")?;
            self.script = self.root.join("thread-trial-without-proxy.sh");
            std::fs::write(
                &self.script,
                format!("{before}    set --\n    # W's exit is its end state:{after}"),
            )?;
            std::os::unix::fs::symlink(repo().join("runner/lib"), self.root.join("lib"))?;
            Ok(())
        }
        /// The trial over this rig: `commit_c` makes run C extract every thread again, so it
        /// commits, and `lease` passes a lease bucket and the principal its servers admit.
        /// `TEST_UMASK`, when a test sets it, is the umask the trial starts with.
        fn command(&self, commit_c: bool, lease: bool) -> Result<Command> {
            self.command_with_control(commit_c, lease, true)
        }
        fn command_with_control(
            &self,
            commit_c: bool,
            lease: bool,
            control: bool,
        ) -> Result<Command> {
            self.trial_command(
                commit_c,
                lease,
                control,
                Some(&self.root.join("settling.txt")),
            )
        }
        /// The trial over this rig, given the settling map `settling` when it names one.
        fn trial_command(
            &self,
            commit_c: bool,
            lease: bool,
            control: bool,
            settling: Option<&Path>,
        ) -> Result<Command> {
            if commit_c {
                std::fs::write(self.root.join("force-C"), "")?;
            }
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                "[ -z \"${TEST_UMASK-}\" ] || umask \"$TEST_UMASK\"; exec sh \"$@\"",
                "sh",
            ])
            .arg(&self.script)
            .arg("--tree-remote")
            .arg(self.root.join("base"))
            .arg("--data")
            .arg(self.root.join("data"))
            .arg("--threads")
            .arg(self.root.join("threads.txt"))
            .arg("--records")
            .arg(self.root.join("records.txt"))
            .arg("--overlay-remote")
            .arg(self.root.join("overlay"))
            .args(["--overlay-commit", &self.overlay_commit])
            .args(["--filter-samples", "samples/filter.jsonl"])
            .arg("--windows-root")
            .arg(self.root.join("s1"))
            .arg("--joined-records")
            .arg(self.root.join("joined.txt"))
            .arg("--out")
            .arg(self.root.join("out"))
            .env("TEST_ROOT", &self.root)
            .env("TEST_CTX_BIN", env!("CARGO_BIN_EXE_ctx"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.root.join("bin").display(),
                    std::env::var("PATH")?
                ),
            )
            .env_remove("CTX_SERVER")
            .env_remove("CTX_MEMORY")
            .env_remove("CTX_SERVER_AUDIENCE")
            .env_remove("CTX_IMPERSONATE_SA")
            .env_remove("TEST_BUILD_SECONDS")
            .env_remove("TEST_UMASK");
            crate::support::without_google_credential(&mut cmd);
            if let Some(map) = settling {
                cmd.arg("--c3-settling").arg(map);
            }
            if control {
                cmd.arg("--c3-records").arg(self.root.join("c3.txt"));
            }
            if let Some(expected) = self.c3_expected {
                cmd.args(["--c3-expected", &expected.to_string()]);
            }
            if lease {
                cmd.args([
                    "--lease-bucket",
                    "example-trial-lease",
                    "--principal",
                    "example-person@example.org",
                ]);
            }
            Ok(cmd)
        }
        fn run(&self, commit_c: bool, lease: bool) -> Result<Output> {
            Ok(self.command(commit_c, lease)?.output()?)
        }
        fn json(&self, name: &str) -> Result<Value> {
            Ok(serde_json::from_slice(&std::fs::read(
                self.root.join("out").join(name),
            )?)?)
        }
        /// The lines file `name` under the rig's root holds, or none when it is missing.
        fn lines(&self, name: &str) -> Vec<String> {
            std::fs::read_to_string(self.root.join(name))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
        /// Commits `text` as the overlay's trial/c3-private.txt, or removes the file when `text`
        /// is none, and makes that commit the one the trial overlays.
        fn overlay_private(&mut self, text: Option<&str>) -> Result<()> {
            let overlay = self.root.join("overlay");
            match text {
                Some(text) => {
                    std::fs::write(overlay.join("trial/c3-private.txt"), text)?;
                    git(&overlay, &["add", "trial"])?;
                }
                None => git(&overlay, &["rm", "-q", "trial/c3-private.txt"])?,
            }
            git(&overlay, &["commit", "-qm", "another c3-private.txt"])?;
            self.overlay_commit = git_output(&overlay, &["rev-parse", "HEAD"])?;
            Ok(())
        }
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = remove_scratch(&self.root);
        }
    }
    /// The `ctx` the trial and its runners call. `serve` notes in `server-starts` whether its
    /// state directory held anything, and binds (writes `server-<port>`, `server-<port>.data`
    /// with its data directory, `server-<port>.name` with its name, A, B or W, and its pid) once
    /// its index is built: at once, or, over the whole share with no index in its state
    /// directory, after `TEST_BUILD_SECONDS`, as the real server builds its index before it binds.
    /// It binds earlier only at its `--index-wait` (90 seconds unless named), and a thread read
    /// before the build ends then fails, as the real client gives up a request after 120 seconds.
    /// `thread` refuses a pointer that names `refused`, as the real one refuses an unregistered
    /// pointer, and answers a pointer with `thread-answer` when a test wrote one, built once for
    /// every pointer. `thread --record` answers `echo:C0EXAMPLE01` and the keys `record-keys`
    /// gives the record; with `record-keys-from-tree`, also the thread of each echo pointer the
    /// record cites in the served tree as it stands, as the real server reads citations from its
    /// live tree. A record the served tree does not hold is refused as the real `ctx` refuses it:
    /// its error on standard output, exit 2.
    ///
    /// `thread --unit <key>` answers the unit the server's tree and data give: the thread's
    /// messages in the data's windows, less those `omitted` names (counted in `omitted`, plus the
    /// number `unit-omitted-<server name>` gives), each record of the tree that names the key, as
    /// a given record, the records `candidates` gives the key (`<key> <path>` a line) as
    /// candidates, the records `series` gives the key (`<key> <path> <as_of>` a line) as the
    /// current values of one metric series, each pointer a given record names outside the thread as a cited excerpt,
    /// and the thread's ledger entry.
    ///
    /// `rules` with `CTX_MEMORY_REMOTE` clones it, as the real one does; with none, it answers
    /// with the real `ctx`'s local rules answer for the extract.toml of the tree at `--memory`,
    /// read in a tree of its own beside it (that file, rules.md, the schemas and a minimal
    /// ctx.toml, which the rig's base tree lacks), so the trial's filter stage reads the file as
    /// ctx parses it. `extract filter --check`
    /// notes the files it checks in `filter-checked` and fails while `filter-fails` exists.
    /// `extract release <key>` writes the thread's `released` entry in the
    /// server's ledger. `extract --replay --session <execution> --first <K> <key>` runs the
    /// shared stand-in, [`EXTRACT_STAND_IN`], with [`WRITE_RECORDS`] as its writer.
    const CTX: &str = r#"#!/bin/sh
set -eu
memory=
if [ "${1-}" = --memory ]; then memory="$2";shift 2;fi
[ "${1-}" != --json ] || shift
case "$1" in
model-proxy) exec "$TEST_CTX_BIN" "$@" ;;
lease) while [ "$1" != -- ]; do shift; done; shift; exec "$@" ;;
rules)
 if [ -n "${CTX_MEMORY_REMOTE-}" ]; then git clone -q "$CTX_MEMORY_REMOTE" "$memory"; echo '{"data":{}}'; exit 0; fi
 tree="$TEST_ROOT/rules-tree"
 rm -rf "$tree" && mkdir -p "$tree" && printf 'version = 1\nid = "trial-rules"\n' > "$tree/ctx.toml"
 cp -R "$memory/extract.toml" "$memory/rules.md" "$memory/schemas" "$tree/"
 exec env -u CTX_SERVER -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE -u CTX_DATA_DIR \
  CTX_STATE_DIR="$TEST_ROOT/rules-state" "$TEST_CTX_BIN" --memory "$tree" --json rules ;;
serve)
 case "$*" in *8182*) slot=8182;;*) slot=8181;;esac
 if [ -n "$(ls -A "$CTX_STATE_DIR" 2>/dev/null)" ]; then echo "$slot kept" >> "$TEST_ROOT/server-starts"; else echo "$slot empty" >> "$TEST_ROOT/server-starts"; fi
 rm -f "$TEST_ROOT/server-$slot.pid" "$TEST_ROOT/server-$slot" "$TEST_ROOT/server-$slot.data"
 wait=90 previous=
 for arg in "$@"; do [ "$previous" != --index-wait ] || wait="$arg"; previous="$arg"; done
 build=0
 if [ "${CTX_DATA_DIR##*/}" = trial-data ] && [ ! -e "$CTX_STATE_DIR/built" ]; then build="${TEST_BUILD_SECONDS:-0}"; fi
 if [ "$wait" -lt "$build" ]; then sleep "$wait"; : > "$TEST_ROOT/index-building-$slot"; else sleep "$build"; fi
 echo "$CTX_DATA_DIR" > "$TEST_ROOT/server-$slot.data"
 echo "${CTX_MEMORY##*/served-}" > "$TEST_ROOT/server-$slot.name"
 echo "$CTX_MEMORY_REMOTE" > "$TEST_ROOT/server-$slot"
 echo "$$" > "$TEST_ROOT/server-$slot.pid"
 if [ -e "$TEST_ROOT/index-building-$slot" ]; then sleep $((build-wait)); rm -f "$TEST_ROOT/index-building-$slot"; fi
 mkdir -p "$CTX_STATE_DIR"; : > "$CTX_STATE_DIR/built"
 exec sleep 600 ;;
protocol)
 # The server answers once it has bound: its pid file, written after its server file, names a
 # live process. Read in that order, a stopped server's files never pass for a new one's.
 slot="${CTX_SERVER##*:}"
 kill -0 "$(cat "$TEST_ROOT/server-$slot.pid" 2>/dev/null)" 2>/dev/null
 test -f "$TEST_ROOT/server-$slot"
 # This release's protocol (src/protocol.rs), which the runner checks before any session.
 echo '{"data":{"client":7,"server":7}}' ;;
marker) echo '{"data":{"marker":{"version":1,"window":"20261127T010000Z-0000"}}}' ;;
thread)
 server="${CTX_SERVER-}"
 if [ -n "$server" ] && [ -e "$TEST_ROOT/index-building-${server##*:}" ]; then echo 'ctx: the server did not answer within 120s' >&2; exit 1; fi
 case "$*" in
 *--unit*)
  key= take=
  for arg do if [ -n "$take" ]; then key="$arg"; take=; fi; [ "$arg" != --unit ] || take=1; done
  slot="${server##*:}"
  data=$(cat "$TEST_ROOT/server-$slot.data"); remote=$(cat "$TEST_ROOT/server-$slot")
  messages=$(for dir in "$data"/windows/*; do [ -f "$dir/records.jsonl" ] || continue; jq -c --arg key "$key" --arg window "${dir##*/}" 'select(.record.thread == $key) | {pointer: .record.pointer, window: $window}' < "$dir/records.jsonl"; done | jq -sc .)
  omitted='[]'; [ ! -f "$TEST_ROOT/omitted" ] || omitted=$(jq -Rnc '[inputs]' < "$TEST_ROOT/omitted")
  name=$(cat "$TEST_ROOT/server-$slot.name")
  extra=0; [ ! -f "$TEST_ROOT/unit-omitted-$name" ] || extra=$(cat "$TEST_ROOT/unit-omitted-$name")
  records=$(git --git-dir="$remote" grep -l -F "$key" main -- '*.md' | sed 's/^main://' | jq -Rnc '[inputs | {path: .}]')
  cited=$(printf '%s' "$records" | jq -r '.[].path' | while IFS= read -r path; do git --git-dir="$remote" show "main:$path" | grep -oE '(echo|github|gmail):[A-Za-z0-9._/@#-]*' | awk -v path="$path" '{print $0 "\t" path}'; done |
   jq -Rnc --arg key "$key" '[inputs | split("\t") | select(.[0] != $key and (.[0] | startswith($key + "/") | not))] | group_by(.[0]) | map({pointer: .[0][0], cited_by: (map(.[1]) | unique)})')
  candidates='[]'; [ ! -f "$TEST_ROOT/candidates" ] || candidates=$(jq -Rnc --arg key "$key" '[inputs | split(" ") | select(.[0] == $key) | {path: .[1], found_by: [{join: "author"}]}]' < "$TEST_ROOT/candidates")
  series='[]'; [ ! -f "$TEST_ROOT/series" ] || series=$(jq -Rnc --arg key "$key" '[inputs | split(" ") | select(.[0] == $key) | {path: .[1], sha256: "0", as_of: .[2]}] | if . == [] then [] else [{name: "daily-widgets", as_of: (map(.as_of) | max), current: .}] end' < "$TEST_ROOT/series")
  entry="$data/threads/ledger/$(printf '%s' "$key" | sha256sum | cut -c1-64).json"
  ledger=null; [ ! -f "$entry" ] || ledger=$(cat "$entry")
  jq -nc --arg key "$key" --argjson messages "$messages" --argjson omitted "$omitted" --argjson extra "$extra" \
   --argjson records "$records" --argjson cited "$cited" --argjson candidates "$candidates" --argjson series "$series" --argjson ledger "$ledger" \
   '{data:{thread_key:$key,replay:true,messages:[$messages[] | select(.pointer | IN($omitted[]) | not)],
     omitted:(([$messages[] | select(.pointer | IN($omitted[]))] | length) + $extra),
     records:$records,cited:$cited,candidates:$candidates,series:$series,ledger:$ledger}}'
  exit 0 ;;
 *--record*)
  # A test names more thread keys of a record in record-keys, one "<record> <key>" a line.
  eval "last=\${$#}"
  if ! git --git-dir="$(cat "$TEST_ROOT/server-${CTX_SERVER##*:}")" cat-file -e "main:$last" 2>/dev/null; then
   jq -nc --arg record "$last" '{version:1,command:"thread",error:{message:"\($record) names no record of this tree"}}'
   exit 2
  fi
  keys='["echo:C0EXAMPLE01"]'
  if [ -f "$TEST_ROOT/record-keys" ]; then
   keys=$(jq -Rnc --arg record "$last" '["echo:C0EXAMPLE01"] + [inputs|split(" ")|select(.[0]==$record)|.[1]]' < "$TEST_ROOT/record-keys")
  fi
  # With record-keys-from-tree, the answer also names the thread of each echo pointer the record
  # cites in the served tree as it stands, as the server reads citations from its live tree.
  if [ -f "$TEST_ROOT/record-keys-from-tree" ]; then
   remote=$(cat "$TEST_ROOT/server-${CTX_SERVER##*:}")
   keys=$(git --git-dir="$remote" show "main:$last" | grep -oE 'echo:[A-Za-z0-9]+/[A-Za-z0-9._-]+' |
    jq -Rnc --argjson keys "$keys" '$keys + [inputs | sub("/[^/]*$"; "")] | unique')
  fi ;;
 *refused*) echo '{"version":1,"command":"thread","error":{"message":"invalid or unregistered pointer"}}'; exit 1 ;;
 *) if [ -f "$TEST_ROOT/thread-answer" ]; then cat "$TEST_ROOT/thread-answer"; exit 0; fi
  keys=$(for arg do case "$arg" in thread|--*) ;; *) printf '%s\n' "${arg%%/*}" ;; esac; done | jq -Rnc '[inputs] | unique') ;;
 esac
 count=2; [ ! -f "$TEST_ROOT/no-eligible" ] || count=0
 jq -nc --argjson keys "$keys" --argjson count "$count" '{data:{threads:[$keys[]|{thread_key:.,records:[],stored_messages:$count}]}}' ;;
extract)
 shift
 printf 'extract %s\n' "$*" >> "$TEST_ROOT/extracts"
 if [ "${1-}" = filter ]; then
  { cat "$3"; cat "$5"; } >> "$TEST_ROOT/filter-checked"
  if [ -f "$TEST_ROOT/filter-fails" ]; then echo 'ctx extract filter: 1 must-drop, 1 must-keep, 1 wrong'; exit 1; fi
  echo 'ctx extract filter: 1 must-drop, 1 must-keep, 0 wrong'; exit 0
 fi
 if [ "${1-}" = release ]; then
  # The server's `released` entry for thread $2, in the ledger beside its data's marker.
  data=$(cat "$TEST_ROOT/server-${CTX_SERVER##*:}.data")
  entry="$data/threads/ledger/$(printf '%s' "$2" | sha256sum | cut -c1-64).json"
  mkdir -p "${entry%/*}"
  jq -nc --arg key "$2" '{version:1,thread_key:$key,thread_version:"example",extractor_version:"example",covered_through:"20261127T020000Z-0000",outcome:"released",commit:null,reason:"example",by:"example",at:"2026-12-20T00:00:00Z"}' > "$entry"
  exit 0
 fi
 session= first=1
 while [ "$#" -gt 1 ]; do
  case "$1" in --replay) shift ;; --session) session="$2"; shift 2 ;; --first) first="$2"; shift 2 ;; *) break ;; esac
 done
 exec "$TEST_ROOT/extract-stand-in" "$session" "$first" "$1" ;;
record)
 if [ -f "$TEST_ROOT/hold-records" ] && grep -qs '^trial-Cprime' "$TEST_ROOT/replays"; then : > "$TEST_ROOT/records-started"; sleep 5; fi
 path="$3"
 text=$(git -C "$memory" show "HEAD:$path")
 status=$(printf '%s\n' "$text" | jq -Rsr 'split("\n")|map(select(startswith("status: ")))|first|sub("status: ";"")')
 kind=$(printf '%s\n' "$text" | jq -Rsr 'split("\n")|map(select(startswith("type: ")))|first|sub("type: ";"")')
 pointer=$(printf '%s\n' "$text" | jq -Rsr 'split("\n")|map(select(startswith("source: ")))|first|sub("source: ";"")')
 cites=$(printf '%s\n' "$text" | grep -oE '(echo|github|gmail):[A-Za-z0-9._/@#-]*' | jq -Rsc 'split("\n")|map(select(length>0))|unique')
 jq -nc --arg status "$status" --arg kind "$kind" --arg pointer "$pointer" --argjson cites "$cites" '{data:{frontmatter:{type:$kind,status:$status,source:$pointer},cites:$cites}}' ;;
resolve)
 shift
 case "$*" in
  *C0EXAMPLE02*) jq -nc '{data:{results:[{text:"Other",records:[{pointer:"echo:C0EXAMPLE02/reply",ts:"2026-11-27T03:00:00Z"}]}]}}'; exit 0 ;;
  *C0EXAMPLE03*) jq -nc '{data:{results:[{text:"Later",records:[{pointer:"echo:C0EXAMPLE03/later",ts:"2026-11-27T04:00:00Z"}]}]}}'; exit 0 ;;
 esac
 exec env -u CTX_SERVER -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE \
  CTX_DATA_DIR="$TEST_ROOT/resolve-data" CTX_STATE_DIR="$TEST_ROOT/resolve-state" \
  CTX_GITHUB_API=http://127.0.0.1:9 \
  "$TEST_CTX_BIN" --memory "$TEST_ROOT/resolve-tree" resolve "$@" ;;
pending)
 if [ -f "$TEST_ROOT/w-cycles" ]; then
  count=0; [ ! -f "$TEST_ROOT/w-count" ] || count=$(cat "$TEST_ROOT/w-count")
  [ "$count" -lt "$(cat "$TEST_ROOT/w-cycles")" ] || { echo '{"data":{"windows":[]}}'; exit 0; }
 elif [ -f "$TEST_ROOT/w-finished" ] || grep -qs '^trial-W ' "$TEST_ROOT/agent-log/started"; then echo '{"data":{"windows":[]}}'; exit 0; fi
 echo '{"data":{"windows":[{"window":"20261127T020000Z-0000","listed_pointers":["echo:C0EXAMPLE01/reply"]}]}}' ;;
delta)
 echo "$*" >> "$TEST_ROOT/delta-calls"
 case "$*" in *T03*) if [ -f "$TEST_ROOT/delta-override.json" ];then cat "$TEST_ROOT/delta-override.json";exit 0;fi;;esac
 case "$*" in *T01*) key=echo:C0EXAMPLE01;p=echo:C0EXAMPLE01/old;;*T02*) key=echo:C0EXAMPLE01;p=echo:C0EXAMPLE01/reply;;*) key=echo:C0EXAMPLE02;p=echo:C0EXAMPLE02/reply;;esac
 jq -nc --arg key "$key" --arg p "$p" '{data:{new_messages:[{pointer:$p}],threads:[{thread_key:$key,new_pointers:[$p]}]}}' ;;
*) echo "unknown ctx $*" >&2;exit 1;;
esac
"#;
    /// What a thread writes when the shared stand-in extracts it, as `write-records <run> <key>
    /// <force>`: thread `echo:C0EXAMPLE01` writes both records, and each `decisions/<name>.md`
    /// that `more-records` names (names separated by spaces), each with its type in a status
    /// settled for that type (as `b-<name>` says in run B and `subset-b-<name>` in run subset-B,
    /// and again with the words `second run` when `<force>` is true), in one commit with the
    /// trailer `Ctx-Thread: <key>` (`trailer-<run>` names another thread, or none when empty).
    /// Run subset-B writes nothing with `subset-unchanged`, and run Cprime adds
    /// `decisions/new.md` with `cprime-new` and changes `decisions/example.md` with
    /// `cprime-change`. With `c-untrailered`, run C then changes `decisions/example.md` again in
    /// a second commit with no `Ctx-Thread` trailer. Every other thread writes nothing.
    const WRITE_RECORDS: &str = r#"#!/bin/sh
set -eu
run="$1" key="$2" force="$3"
[ "$key" = echo:C0EXAMPLE01 ] || exit 0
[ "$run" != subset-B ] || [ ! -f "$TEST_ROOT/subset-unchanged" ] || exit 0
clone=$(mktemp -d "$TEST_ROOT/work.XXXXXX")
git clone -q "$(cat "$TEST_ROOT/server-${CTX_SERVER##*:}")" "$clone"
git -C "$clone" config user.email example-person@example.org
git -C "$clone" config user.name 'Example Person'
names='example other'
[ ! -f "$TEST_ROOT/more-records" ] || names="$names $(cat "$TEST_ROOT/more-records")"
for name in $names; do
 case "$name" in other) source=echo:C0EXAMPLE09/x;; *) source=echo:C0EXAMPLE01/reply;; esac
 if [ "$run" = B ] && [ -f "$TEST_ROOT/b-$name" ]; then cp "$TEST_ROOT/b-$name" "$clone/decisions/$name.md"
 elif [ "$run" = subset-B ] && [ -f "$TEST_ROOT/subset-b-$name" ]; then cp "$TEST_ROOT/subset-b-$name" "$clone/decisions/$name.md"
 else
  kind=$(sed -n 's/^type: //p' "$clone/decisions/$name.md")
  case "$kind" in commitment) status=completed;; meeting) status=held;; decision|metric) status=superseded;; question) status=answered;; *) status=closed;; esac
  { printf '%s\n' --- "type: $kind" "status: $status" "source: $source" --- '# new reply'; [ "$force" = false ] || echo 'second run'; } > "$clone/decisions/$name.md"
 fi
done
if [ "$run" = Cprime ] && [ -f "$TEST_ROOT/cprime-new" ]; then printf '%s\n' --- 'type: question' 'status: open' 'source: echo:C0EXAMPLE01/reply' --- '# minted again' > "$clone/decisions/new.md"; fi
if [ "$run" = Cprime ] && [ -f "$TEST_ROOT/cprime-change" ]; then echo 'reworded' >> "$clone/decisions/example.md"; fi
git -C "$clone" add -A
git -C "$clone" diff --cached --quiet && exit 0
thread="$key"; [ ! -f "$TEST_ROOT/trailer-$run" ] || thread=$(cat "$TEST_ROOT/trailer-$run")
trailers="Ctx-Extractor: example"
[ -z "$thread" ] || trailers="Ctx-Thread: $thread
$trailers"
git -C "$clone" commit -qm "put records of $key" -m "$trailers"
git -C "$clone" push -q origin HEAD:main
if [ "$run" = C ] && [ -f "$TEST_ROOT/c-untrailered" ]; then
 echo 'no trailer' >> "$clone/decisions/example.md"
 git -C "$clone" commit -qam "put a record" -m "Ctx-Extractor: example"
 git -C "$clone" push -q origin HEAD:main
fi
"#;
    /// The runner the trial starts. Run W, in windows mode, stands in for the S1 release's cycle:
    /// it commits to the windows control's tree and moves its marker, and exits 1 on the cycle
    /// `w-fail-at` names. A replay stands in for thread mode as runner/lib/threads.sh runs it: it
    /// notes the threads it was given in `replays` and its settings in `env-<execution>`, prints
    /// `errors-<run>` on its standard error and `stdout-<run>` on its standard output, and runs
    /// `ctx extract --replay --session <execution> --first <K> <key>` for each key in turn. With
    /// `held-once` or `read-again` there at its start, it then prints the `extract_again` line and runs each that
    /// failed once more, as thread mode always does.
    const RUNNER: &str = r#"#!/bin/sh
set -eu
echo "$CTX_EXECUTION|${CTX_LEASE_BUCKET-}|$HOME|${CTX_RUNNER_ROOT-}|$CTX_DATA_DIR|$*" >> "$TEST_ROOT/runs"
env | grep -E '^(CTX_THREADS_PER_SESSION|CTX_REVIEW_[A-Z_]*|CTX_EXTRACT_WORKERS|CTX_INGEST_MODE|CTX_INGEST_WORKERS|CLOUD_RUN_TASK_ATTEMPT)=' | sort > "$TEST_ROOT/env-$CTX_EXECUTION" || :
printf 'trial-runner: %s\n' "$CTX_EXECUTION"
if [ "$CTX_EXECUTION" = trial-W ]; then
 s=${CTX_DATA_DIR%/w-data}
 mkdir -p "$s/state-W" "$s/served-W"
 echo index > "$s/state-W/store.sqlite3"
 : > "$s/served-W/.keep"
 test -d "$CTX_DATA_DIR/windows/20261127T020000Z-0000"
 test ! -L "$CTX_DATA_DIR/windows/20261127T020000Z-0000"
 test -L "$CTX_DATA_DIR/windows/20261127T020000Z-0000/records.jsonl"
 test ! -d "$CTX_DATA_DIR/windows/20261127T010000Z-0000"
 printf '%s\n' "$CTX_DATA_DIR"/windows/* >> "$TEST_ROOT/w-windows"
 remote=$(cat "$TEST_ROOT/server-8182")
 if [ ! -d "$TEST_ROOT/work-W" ]; then git clone -q "$remote" "$TEST_ROOT/work-W"; fi
 git -C "$TEST_ROOT/work-W" config user.email example-person@example.org
 git -C "$TEST_ROOT/work-W" config user.name 'Example Person'
 if [ -f "$TEST_ROOT/w-example" ]; then cp "$TEST_ROOT/w-example" "$TEST_ROOT/work-W/decisions/example.md"; else
  printf '%s\n' --- 'type: question' 'status: deferred' 'source: echo:C0EXAMPLE01/old' --- > "$TEST_ROOT/work-W/decisions/example.md"
 fi
 [ ! -f "$TEST_ROOT/w-other" ] || cp "$TEST_ROOT/w-other" "$TEST_ROOT/work-W/decisions/other.md"
 git -C "$TEST_ROOT/work-W" add .
 if ! git -C "$TEST_ROOT/work-W" diff --cached --quiet; then git -C "$TEST_ROOT/work-W" commit -qm W;git -C "$TEST_ROOT/work-W" push -q origin main; fi
 count=0; [ ! -f "$TEST_ROOT/w-count" ] || count=$(cat "$TEST_ROOT/w-count")
 count=$((count+1)); echo "$count" > "$TEST_ROOT/w-count"
 [ -f "$TEST_ROOT/w-stuck" ] || echo "$count" > "$CTX_DATA_DIR/marker.json"
 [ -f "$TEST_ROOT/w-cycles" ] || [ -f "$TEST_ROOT/w-stuck" ] || : > "$TEST_ROOT/w-finished"
 if [ -f "$TEST_ROOT/window-events" ]; then
  mkdir -p "$CTX_DATA_DIR/agent-sessions/trial-W"
  cp "$TEST_ROOT/window-events" "$CTX_DATA_DIR/agent-sessions/trial-W/events.jsonl"
 fi
 [ ! -f "$TEST_ROOT/w-fail-at" ] || [ "$count" != "$(cat "$TEST_ROOT/w-fail-at")" ] || exit 1
 exit 0
fi
[ "${1-}" = replay ] || { echo "the trial called the runner with $*" >&2; exit 2; }
if [ "$CTX_EXECUTION" = trial-B ]; then
 s=${CTX_DATA_DIR%/runner-data}
 for path in state-W served-W w-data/agent-sessions w-tree.git; do
  if [ -e "$s/$path" ]; then state=present; else state=absent; fi
  echo "$path $state"
 done > "$TEST_ROOT/w-paths-at-b"
fi
echo "$CTX_EXECUTION $(tr '\n' ' ' < "$2")" >> "$TEST_ROOT/replays"
run="${CTX_EXECUTION#trial-}"
[ ! -f "$TEST_ROOT/errors-$run" ] || cat "$TEST_ROOT/errors-$run" >&2
[ ! -f "$TEST_ROOT/stdout-$run" ] || cat "$TEST_ROOT/stdout-$run"
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/hold-b" ]; then : > "$TEST_ROOT/b-started"; { held=0; while [ ! -e "$TEST_ROOT/release-b" ] && [ "$held" -lt 6000 ]; do sleep 0.1; held=$((held + 1)); done; } > /dev/null 2>&1; : > "$TEST_ROOT/b-ended"; fi
n=1
again=false; { [ ! -f "$TEST_ROOT/held-once" ] && [ ! -f "$TEST_ROOT/read-again" ]; } || again=true
read_each() {
 failed=
 while IFS= read -r key; do
  [ -n "$key" ] || continue
  ctx extract --replay --session "$CTX_EXECUTION" --first "$n" "$key" || failed="$failed$key
"
  n=$((n + 1))
 done < "$1"
}
read_each "$2"
if [ "$again" = true ] && [ -n "$failed" ]; then
 printf '%s' "$failed" > "$TEST_ROOT/again-$run"
 jq -Rnc '{type:"extract_again",threads:([inputs]|length)}' < "$TEST_ROOT/again-$run"
 read_each "$TEST_ROOT/again-$run"
fi
[ -z "$failed" ]
"#;

    /// Stops a trial whose wait failed with `stall`, and says `why` with what the trial wrote to
    /// its standard error, the file `trial-stderr` under the rig's root.
    fn stopped(
        mut child: std::process::Child,
        rig: &Rig,
        stall: anyhow::Error,
        why: &str,
    ) -> anyhow::Error {
        let _ = child.kill();
        let _ = child.wait();
        let stderr = std::fs::read_to_string(rig.root.join("trial-stderr")).unwrap_or_default();
        stall.context(format!("{why}; its standard error: {stderr}"))
    }

    fn succeeded(out: &Output) -> Result<()> {
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    /// A stop signal while a run works, such as Cloud Run's at the task timeout, reaches the trial
    /// at once and not after the runner it waits on, and the trial prints what it has: the
    /// subset's reports and a summary of the runs so far. Run B is held until the test releases
    /// it, so a trial that waited for its runner would stall, and fail the wait.
    #[test]
    fn thread_trial_prints_its_results_so_far_when_it_is_stopped() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("hold-b"), "")?;
        let stdout = rig.root.join("trial-stdout");
        let mut child = rig
            .command(false, false)?
            .stdout(Stdio::from(std::fs::File::create(&stdout)?))
            .stderr(Stdio::from(std::fs::File::create(
                rig.root.join("trial-stderr"),
            )?))
            .spawn()?;
        if let Err(stall) =
            crate::progress::wait_until(&mut child, &rig.root, "run B to start", || {
                rig.root.join("b-started").exists()
            })
        {
            return Err(stopped(child, &rig, stall, "run B never started"));
        }
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()?;
        let stopped = crate::progress::wait_for_child(child, &rig.root);
        let b_ended = rig.root.join("b-ended").exists();
        std::fs::write(rig.root.join("release-b"), "")?;
        let status = stopped?.status;
        let printed = std::fs::read_to_string(&stdout)?;
        ensure!(
            !status.success(),
            "the trial did not fail when stopped ({status:?}): {printed}"
        );
        ensure!(
            !b_ended,
            "the trial ended only after the run it waited on: {printed}"
        );
        for name in ["report-subset-B.tsv", "subset.tsv", "summary.json"] {
            ensure!(
                printed.contains(&format!("thread-trial: end {name}\n")),
                "the stopped trial printed no {name}: {printed}"
            );
        }
        // Stopped in run B, it read no run C, no Cprime and no join 3 miss: null, never empty.
        let summary = rig.json("summary.json")?;
        for field in [
            "second_run_commits",
            "second_run_writes",
            "catch_up_commits",
            "catch_up_writes",
            "cprime_new_records",
            "join3_misses",
        ] {
            assert_eq!(summary.get(field), Some(&Value::Null), "{field}: {printed}");
        }
        Ok(())
    }

    /// A stop while the trial counts run B's join 3 misses, after the runs, prints neither the
    /// commit log nor the miss table: each reaches the output directory only once it is whole.
    #[test]
    fn thread_trial_does_not_print_partial_change_evidence_when_interrupted() -> Result<()> {
        let rig = Rig::new()?;
        write_executable(
            &rig.root.join("bin/jq"),
            r#"#!/bin/sh
case "$*" in *'no event for zone'*) : > "$TEST_ROOT/evidence-started"; sleep 3;; esac
exec /usr/bin/jq "$@"
"#,
        )?;
        let stdout = rig.root.join("trial-stdout");
        let mut child = rig
            .command(false, false)?
            .stdout(Stdio::from(std::fs::File::create(&stdout)?))
            .stderr(Stdio::from(std::fs::File::create(
                rig.root.join("trial-stderr"),
            )?))
            .spawn()?;
        if let Err(stall) =
            crate::progress::wait_until(&mut child, &rig.root, "the evidence step", || {
                rig.root.join("evidence-started").exists()
            })
        {
            return Err(stopped(
                child,
                &rig,
                stall,
                "the evidence step never started",
            ));
        }
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()?;
        let status = child.wait()?;
        assert!(!status.success());
        let printed = std::fs::read_to_string(stdout)?;
        for name in ["commit-log.tsv", "join3-misses.tsv"] {
            assert!(
                !printed.contains(&format!("thread-trial: begin {name}")),
                "{printed}"
            );
        }
        Ok(())
    }

    /// A stop while the last step writes records.tsv prints no records block: the file reaches
    /// the output directory only once every row is written, so no partial file is printed as
    /// complete.
    #[test]
    fn thread_trial_prints_no_partial_records_when_it_is_stopped() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("hold-records"), "")?;
        let stdout = rig.root.join("trial-stdout");
        let mut child = rig
            .command(false, false)?
            .stdout(Stdio::from(std::fs::File::create(&stdout)?))
            .stderr(Stdio::from(std::fs::File::create(
                rig.root.join("trial-stderr"),
            )?))
            .spawn()?;
        if let Err(stall) =
            crate::progress::wait_until(&mut child, &rig.root, "the records step", || {
                rig.root.join("records-started").exists()
            })
        {
            return Err(stopped(
                child,
                &rig,
                stall,
                "the records step never started",
            ));
        }
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()?;
        let status = crate::progress::wait_for_child(child, &rig.root)?.status;
        let printed = std::fs::read_to_string(&stdout)?;
        ensure!(
            !status.success(),
            "the trial did not fail when stopped ({status:?}): {printed}"
        );
        ensure!(
            printed.contains("thread-trial: end summary.json\n"),
            "{printed}"
        );
        ensure!(
            !printed.contains("thread-trial: begin records.tsv\n"),
            "a partly written records.tsv was printed: {printed}"
        );
        Ok(())
    }

    /// Whether run W started: a runner call of execution trial-W, or its server.
    fn w_started(rig: &Rig) -> bool {
        rig.lines("runs")
            .iter()
            .any(|line| line.starts_with("trial-W|"))
            || rig.root.join("server-8182").exists()
    }

    /// The windows control reads every source its records cite through server A before run W
    /// spends anything, and one it cannot read stops the trial there, named.
    #[test]
    fn thread_trial_names_each_cited_source_it_cannot_read_before_run_w() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("base/decisions/other.md"),
            "---\ntype: question\nstatus: open\nsource: echo:C0EXAMPLE01/missing\n---\n# Record\n",
        )?;
        git(
            &rig.root.join("base"),
            &["commit", "-qam", "cite a source the share lacks"],
        )?;
        let out = rig.run(false, false)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(!out.status.success(), "{stderr}");
        ensure!(
            stderr.contains("decisions/other.md cites echo:C0EXAMPLE01/missing"),
            "{stderr}"
        );
        ensure!(!w_started(&rig), "run W started: {stderr}");
        Ok(())
    }

    /// The windows control reads the sources of the C3 records trial/c3-private.txt adds too: a
    /// private record that cites a source the share lacks stops the trial before run W, named,
    /// as one of the public list's would.
    #[test]
    fn thread_trial_names_a_private_records_cited_source_it_cannot_read_before_run_w() -> Result<()>
    {
        let mut rig = Rig::new()?;
        std::fs::write(
            rig.root.join("base/decisions/private-c.md"),
            c3_text("question", "open", "echo:C0EXAMPLE01/missing", "# Record"),
        )?;
        git(&rig.root.join("base"), &["add", "decisions"])?;
        git(
            &rig.root.join("base"),
            &[
                "commit",
                "-qm",
                "a private record citing a source the share lacks",
            ],
        )?;
        rig.overlay_private(Some("decisions/private-c.md\techo:C0EXAMPLE01/reply\n"))?;
        rig.c3_expected = Some(3);
        let out = rig.run(false, false)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(!out.status.success(), "the trial passed: {stderr}");
        ensure!(
            stderr.contains("decisions/private-c.md cites echo:C0EXAMPLE01/missing"),
            "{stderr}"
        );
        ensure!(!w_started(&rig), "run W started: {stderr}");
        Ok(())
    }

    /// A commit of example-org/tasks, stored in the resolve data under a GitHub source whose
    /// eligibility rule is on, as the graph's is: the rule drops every commit, so the commit's
    /// thread has no eligible message, while `ctx resolve` of the commit itself returns its
    /// stored text.
    const COMMIT: &str = "github:example-org/tasks@d56570d1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7";

    /// Turns the rig's resolve tree's eligibility rule on, as the graph's GitHub source has it,
    /// and stores [`COMMIT`] in its data when `stored`.
    fn rule_github(rig: &Rig, stored: bool) -> Result<()> {
        std::fs::write(
            rig.root.join("resolve-tree/ctx.toml"),
            "version = 1\nid = \"trial-resolve\"\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\n\
             scheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n[[sources]]\nid = \"github\"\n\
             kind = \"github\"\nperson_login = \"example-person\"\nagent_logins = [\"*-agent\"]\n",
        )?;
        if stored {
            let window = rig.root.join("resolve-data/windows/20261127T010000Z-0000");
            std::fs::create_dir_all(&window)?;
            std::fs::write(
                window.join("manifest.json"),
                r#"{"version":1,"window":"20261127T010000Z-0000","generated_at":"2026-11-27T01:00:00Z","window_end":"2026-11-27T01:00:00Z","sources":{},"warnings":[],"exit_status":"ok"}"#,
            )?;
            std::fs::write(window.join("rendered.md"), "# Trial sources\n")?;
            std::fs::write(
                window.join("records.jsonl"),
                format!(
                    "{}\n",
                    json!({"source":"github","record":{"pointer":COMMIT,"stream":"example-org/tasks",
                        "ts":"2026-11-26T00:00:00Z","label":"commit","author":"example-agent",
                        "text":"docs: the model targets one configuration"}})
                ),
            )?;
        }
        // decisions/other.md cites the commit too, and its thread is one of the record's.
        std::fs::write(
            rig.root.join("base/decisions/other.md"),
            format!(
                "---\ntype: question\nstatus: open\nsource: echo:C0EXAMPLE01/old\n---\n# Record\n\n\
                 Settled in {COMMIT}\n"
            ),
        )?;
        git(&rig.root.join("base"), &["commit", "-qam", "cite a commit"])?;
        std::fs::write(
            rig.root.join("record-keys"),
            format!("decisions/other.md {COMMIT}\n"),
        )?;
        Ok(())
    }

    /// A settling pointer no unit lists, as a commit that has no eligible message, reaches its
    /// record as a cited excerpt of the unit of a replayed thread of the record, with the joins
    /// on and off.
    #[test]
    fn thread_trial_reads_an_ineligible_settling_pointer_as_a_cited_source() -> Result<()> {
        let rig = Rig::new()?;
        rule_github(&rig, true)?;
        std::fs::write(
            rig.root.join("settling.txt"),
            format!("decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\t{COMMIT}\n"),
        )?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        let rows = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?;
        let row = rows
            .lines()
            .find(|line| line.starts_with("decisions/other.md\t"))
            .context("settling row")?;
        let fields: Vec<_> = row.split('\t').collect();
        assert_eq!(fields.get(5), Some(&"n"), "{row}");
        assert_eq!(
            fields.get(7..),
            Some(&["cited", "cited", "-", "echo:C0EXAMPLE01"][..]),
            "{row}"
        );
        Ok(())
    }

    /// A control thread whose stored messages the eligibility rule drops, as it drops every
    /// commit, is no unread source: the commit itself resolves with its stored text, the trial
    /// prints `thread-trial: control thread <key> of <record> has no eligible messages`, and the
    /// windows control goes on with the record's other threads. Trial-1 stopped here, before
    /// run W, naming such a thread as a source it could not read.
    #[test]
    fn thread_trial_goes_on_past_a_control_thread_with_no_eligible_messages() -> Result<()> {
        let rig = Rig::new()?;
        rule_github(&rig, true)?;
        let out = rig.run(false, false)?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success(), "{stderr}");
        let line = format!(
            "thread-trial: control thread {COMMIT} of decisions/other.md has no eligible messages\n"
        );
        ensure!(stdout.contains(&line), "no line {line:?}: {stdout}{stderr}");
        ensure!(
            stdout.matches("has no eligible messages").count() == 1,
            "{stdout}"
        );
        Ok(())
    }

    /// Under the same rule, a commit the share does not hold still stops the trial before run W,
    /// named as a source the control cannot read; its thread, which then holds no message, is not
    /// named as one with no eligible messages.
    #[test]
    fn thread_trial_stops_on_a_cited_commit_the_share_does_not_hold() -> Result<()> {
        let rig = Rig::new()?;
        rule_github(&rig, false)?;
        let out = rig.run(false, false)?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(!out.status.success(), "{stderr}");
        ensure!(
            stderr.contains(&format!("decisions/other.md cites {COMMIT}\n")),
            "{stderr}"
        );
        ensure!(!stdout.contains("has no eligible messages"), "{stdout}");
        ensure!(!w_started(&rig), "run W started: {stderr}");
        Ok(())
    }

    /// A control thread the share does not hold, whose source cannot read it live either, is a
    /// source the trial cannot read, not one with no eligible messages: its resolve answers with no
    /// message and a source error, and no dropped count. The trial names it and stops before run
    /// W, though every pointer the record cites was read.
    #[test]
    fn thread_trial_stops_on_a_control_thread_the_share_does_not_hold() -> Result<()> {
        let rig = Rig::new()?;
        rule_github(&rig, true)?;
        let unheld = "github:example-org/tasks#404";
        std::fs::write(
            rig.root.join("record-keys"),
            format!("decisions/other.md {COMMIT}\ndecisions/other.md {unheld}\n"),
        )?;
        let out = rig.run(false, false)?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(!out.status.success(), "{stderr}");
        ensure!(
            stderr.contains(&format!("decisions/other.md cites thread {unheld}\n")),
            "{stderr}"
        );
        ensure!(
            !stdout.contains(&format!("control thread {unheld} ")),
            "{stdout}"
        );
        ensure!(!w_started(&rig), "run W started: {stderr}");
        Ok(())
    }

    /// A mail thread of GitHub's notification mail, under a Gmail source that judges it by the
    /// eligibility rule, and the one mail of it [`rule_gmail`]'s record cites.
    const MAIL_THREAD: &str = "gmail:thread/1111111111111111";
    const MAIL: &str = "gmail:cccccccccccccccc";

    /// Turns on the rig's resolve tree's Gmail notification rule, stores two bot mails of
    /// [`MAIL_THREAD`] that name nobody, so the rule drops both, and has decisions/other.md cite
    /// one of them and the thread.
    fn rule_gmail(rig: &Rig) -> Result<()> {
        std::fs::write(
            rig.root.join("resolve-tree/ctx.toml"),
            "version = 1\nid = \"trial-resolve\"\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\n\
             scheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n[[sources]]\nid = \"github\"\n\
             kind = \"github\"\nperson_login = \"example-person\"\n[[sources]]\nid = \"mail\"\n\
             kind = \"gmail\"\ngithub_notification_rule = \"eligible-only\"\n",
        )?;
        let window = rig.root.join("resolve-data/windows/20261127T010000Z-0000");
        std::fs::create_dir_all(&window)?;
        std::fs::write(
            window.join("manifest.json"),
            r#"{"version":1,"window":"20261127T010000Z-0000","generated_at":"2026-11-27T01:00:00Z","window_end":"2026-11-27T01:00:00Z","sources":{},"warnings":[],"exit_status":"ok"}"#,
        )?;
        std::fs::write(window.join("rendered.md"), "# Trial sources\n")?;
        let mail = |pointer: &str, minute: u32| {
            let id = pointer.trim_start_matches("gmail:");
            json!({"source":"mail","record":{"pointer":pointer,"stream":"inbox",
                "ts":format!("2026-11-26T00:{minute:02}:00Z"),"label":"gmail",
                "author":"notifications@github.com","thread":MAIL_THREAD,
                "title":"Re: [example-org/tools] A crash on start (Issue #12)",
                "text":"Lint passed.","raw":{"id":id,"threadId":"1111111111111111",
                "payload":{"headers":[{"name":"X-GitHub-Reason","value":"mention"},
                {"name":"X-GitHub-Sender","value":"example-reviewer[bot]"}]}}}})
        };
        std::fs::write(
            window.join("records.jsonl"),
            format!("{}\n{}\n", mail(MAIL, 0), mail("gmail:dddddddddddddddd", 1)),
        )?;
        std::fs::write(
            rig.root.join("base/decisions/other.md"),
            format!(
                "---\ntype: question\nstatus: open\nsource: echo:C0EXAMPLE01/old\n---\n# Record\n\n\
                 Settled in {MAIL}\n"
            ),
        )?;
        git(&rig.root.join("base"), &["commit", "-qam", "cite a mail"])?;
        std::fs::write(
            rig.root.join("record-keys"),
            format!("decisions/other.md {MAIL_THREAD}\n"),
        )?;
        Ok(())
    }

    /// A control thread of GitHub's notification mail whose stored mails the rule drops all is
    /// still asked of Gmail, which resolves live; with no Google credential, as a server may run,
    /// that call fails. The thread still answers with none of its mails and their number, so the
    /// trial prints `thread-trial: control thread <key> of <record> has no eligible messages` and
    /// goes on, as it does for a commit's thread.
    #[test]
    fn thread_trial_goes_on_past_a_mail_control_thread_whose_live_read_fails() -> Result<()> {
        let rig = Rig::new()?;
        rule_gmail(&rig)?;
        let out = rig.run(false, false)?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success(), "{stderr}");
        let line = format!(
            "thread-trial: control thread {MAIL_THREAD} of decisions/other.md has no eligible messages\n"
        );
        ensure!(stdout.contains(&line), "no line {line:?}: {stdout}{stderr}");
        ensure!(
            rig.root
                .join("resolve-state/trial-resolve/sources/mail")
                .is_dir(),
            "the Gmail source was not asked live: {stderr}"
        );
        Ok(())
    }

    /// The last step reads the deltas of the windows its projection counts, each dated from
    /// --project-from up to --project-to or after the marker, and no other.
    #[test]
    fn thread_trial_reads_only_the_windows_its_projection_counts() -> Result<()> {
        let rig = Rig::new()?;
        let early = rig.root.join("data/windows/20261120T000000Z-0000");
        std::fs::create_dir_all(&early)?;
        std::fs::write(
            early.join("records.jsonl"),
            format!(
                "{}\n",
                json!({"source":"echo","record":{"pointer":"echo:C0EXAMPLE02/early","stream":"C0EXAMPLE02","thread":"echo:C0EXAMPLE02","ts":"2026-11-20T00:00:00Z","text":"Early"}})
            ),
        )?;
        succeeded(&rig.run(false, false)?)?;
        let calls = std::fs::read_to_string(rig.root.join("delta-calls"))?;
        assert!(!calls.contains("20261120T000000Z-0000"), "{calls}");
        assert!(calls.contains("20261127T030000Z-0000"), "{calls}");
        Ok(())
    }
    /// A server over the whole share binds only once it has built its index of the share, which
    /// took the fetch job 8.9 minutes for the 5.04 GB store on 2026-12-05. The trial waits for
    /// servers that bind 100 seconds after they start: past the 30 seconds thread-trial.sh
    /// v0.4.6 waited, and past the 90-second default --index-wait, at which a server started
    /// without the flag binds while it still builds and fails the reads sent to it then.
    #[test]
    fn thread_trial_waits_for_a_server_that_binds_once_its_index_is_built() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig
            .command(false, false)?
            .env("TEST_BUILD_SECONDS", "100")
            .output()?;
        succeeded(&out)?;
        assert!(rig.root.join("out/summary.json").is_file());
        Ok(())
    }

    /// Server B starts from the share alone, as server A does: with a state directory of its own,
    /// empty, so nothing server A fetched live from a source, for the windows control's inputs,
    /// reaches the C3 subset or run B. It starts before the subset, which runs on it, and is
    /// restarted onto the base tree before run B with that state kept, so it builds its index of
    /// the share once.
    #[test]
    fn thread_trial_starts_each_server_with_an_empty_state_directory() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.run(false, false)?)?;
        let starts = std::fs::read_to_string(rig.root.join("server-starts"))?;
        assert_eq!(
            starts.lines().collect::<Vec<_>>(),
            ["8181 empty", "8181 empty", "8182 empty", "8181 kept"],
            "server A, server B for the subset, the windows control's server, and server B \
             again for run B, in order"
        );
        Ok(())
    }

    /// Each run is one replay call of every thread of the run, which the runner extracts with
    /// its workers: the subset's two runs over the threads the reach stage named, and B, C and
    /// Cprime over every trial thread, in that order around the windows control.
    #[test]
    fn thread_trial_replays_each_run_in_one_call_in_the_order_of_its_stages() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("threads.txt"),
            (1..=6)
                .map(|n| format!("echo:C0EXAMPLE{n:02}/reply\n"))
                .collect::<Vec<_>>()
                .concat(),
        )?;
        succeeded(&rig.run(false, false)?)?;
        let calls: Vec<(String, usize)> = rig
            .lines("replays")
            .iter()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                Some((fields.next()?.to_owned(), fields.count()))
            })
            .collect();
        assert_eq!(
            calls,
            [
                ("trial-subset-B".to_owned(), 1),
                ("trial-subset-C".to_owned(), 1),
                ("trial-B".to_owned(), 6),
                ("trial-C".to_owned(), 6),
                ("trial-Cprime".to_owned(), 6)
            ]
        );
        let order: Vec<String> = rig
            .lines("runs")
            .iter()
            .filter_map(|line| line.split('|').next().map(str::to_owned))
            .collect();
        assert_eq!(
            order,
            [
                "trial-subset-B",
                "trial-subset-C",
                "trial-W",
                "trial-B",
                "trial-C",
                "trial-Cprime"
            ]
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/B/threads"),
            Some(&json!(6))
        );
        Ok(())
    }

    /// Closes `home` as the image closes a session's HOME: omp's settings and the shell's
    /// startup files there, every file and directory closed to writes.
    fn close_home(home: &Path) -> Result<()> {
        let agent = home.join(".omp/agent");
        std::fs::create_dir_all(&agent)?;
        std::fs::write(agent.join("config.yml"), "{}\n")?;
        let mut files = vec![agent.join("config.yml")];
        for file in [".bashrc", ".profile", ".bash_profile", ".bash_logout"] {
            std::fs::write(home.join(file), "")?;
            files.push(home.join(file));
        }
        for file in files {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o444))?;
        }
        for dir in [agent.clone(), home.join(".omp"), home.to_path_buf()] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))?;
        }
        Ok(())
    }

    /// The HOME thread-trial.sh gives the S1 release's windows-mode runner, as the trial image
    /// holds it: `/home/ctx-agent-s1`, root's and closed to writes. Made for
    /// [`thread_trial_starts_each_runners_session_as_root`] where there is none, and removed
    /// after it, so the test removes only its own.
    struct S1Home;
    impl S1Home {
        const PATH: &'static str = "/home/ctx-agent-s1";
        fn make() -> Result<Self> {
            let home = Path::new(Self::PATH);
            ensure!(
                !home.exists(),
                "{} already exists here; this test makes its own and removes it, so it does not \
                 run beside one it did not make",
                Self::PATH
            );
            std::fs::create_dir_all(home)?;
            let made = Self;
            close_home(home)?;
            Ok(made)
        }
    }
    impl Drop for S1Home {
        fn drop(&mut self) {
            let _ = remove_scratch(Path::new(Self::PATH));
        }
    }

    /// The file `runner/<file>` of release v0.4.5, the S1 release whose windows-mode runner run W
    /// runs in the trial image. CI fetches the tag (`.github/workflows/ci.yml`).
    fn s1_runner_file(file: &str) -> Result<String> {
        let out = Command::new("git")
            .arg("-c")
            .arg(format!("safe.directory={}", repo().display()))
            .arg("-C")
            .arg(repo())
            .args(["show", &format!("v0.4.5:runner/{file}")])
            .output()?;
        ensure!(
            out.status.success(),
            "cannot read runner/{file} of v0.4.5, the S1 release run W runs; fetch the tag \
             (git fetch --depth=1 origin +refs/tags/v0.4.5:refs/tags/v0.4.5): {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?)
    }

    /// Installs v0.4.5's run-cycle.sh in `dir`, its key file moved to `key_file`, with v0.4.5's
    /// policy and record tools beside it, closed to writes as the trial image installs the S1
    /// release's runner.
    fn install_s1_runner(dir: &Path, key_file: &Path) -> Result<()> {
        let script = s1_runner_file("run-cycle.sh")?;
        ensure!(
            script.contains("KEY_FILE=/run/ctx-agent/model-key\n"),
            "v0.4.5's run-cycle.sh names its key file another way"
        );
        write_executable(
            &dir.join("run-cycle.sh"),
            &script.replace(
                "KEY_FILE=/run/ctx-agent/model-key",
                &format!("KEY_FILE='{}'", key_file.display()),
            ),
        )?;
        for file in ["policy.yml", "ctx-record.ts"] {
            std::fs::write(dir.join(file), s1_runner_file(file)?)?;
            std::fs::set_permissions(dir.join(file), std::fs::Permissions::from_mode(0o444))?;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))?;
        Ok(())
    }

    /// Every runner the trial starts gets past its own checks: the S1 release's windows-mode
    /// runner for run W, v0.4.5's run-cycle.sh with its policy and record tools as the trial image
    /// installs them, starts its session as `ctx-agent`, and this checkout's runner for the
    /// replays, each with the key file it writes moved into the rig, runs `ctx extract` and
    /// starts no session at all, since thread mode has none. The session's user is a real second
    /// user, so each check is the kernel's: v0.4.6 made its scratch with `mktemp -d`, root's and
    /// 0700, so every runner refused before its session. The trial starts with umask 077, so the
    /// directories it makes have the modes the runners need whatever the job's umask.
    ///
    /// The test makes and removes the system user `ctx-agent` and `/home/ctx-agent-s1`, so it
    /// runs as root only where `CI=true` or `CTX_TEST_THROWAWAY_MACHINE=1` says the machine is a
    /// throwaway one (`.github/workflows/ci.yml`).
    #[test]
    #[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
    fn thread_trial_starts_each_runners_session_as_root() -> Result<()> {
        trial_starts_each_runner(false, true)
    }

    #[test]
    #[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
    fn thread_trial_metadata_starts_the_archived_windows_runner_as_root() -> Result<()> {
        trial_starts_each_runner(true, false)?;
        trial_starts_each_runner(true, true)
    }

    fn install_trial_models(root: &Path, key_file: &Path, metadata: bool) -> Result<PathBuf> {
        let opt = root.join("opt");
        std::fs::create_dir_all(&opt)?;
        let keyed_models = runner("models.example.yml")?
            .replace("/run/ctx-agent/model-key", &key_file.display().to_string());
        let models = if metadata {
            keyed_models.replace(
                &format!("!cat {}", key_file.display()),
                "!ctx-gateway-token",
            )
        } else {
            keyed_models.clone()
        };
        for (path, content) in [
            (opt.join("models.yml"), models),
            (root.join("s1/models.yml"), keyed_models),
        ] {
            std::fs::write(&path, content)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444))?;
        }
        std::fs::set_permissions(&opt, std::fs::Permissions::from_mode(0o555))?;
        Ok(opt)
    }

    fn trial_starts_each_runner(metadata: bool, wire_proxy: bool) -> Result<()> {
        let _user = AgentUser::make()?;
        let _home = S1Home::make()?;
        let mut rig = Rig::new()?;
        if !wire_proxy {
            rig.remove_model_proxy_wiring()?;
        }
        let root = &rig.root;
        let key_file = root.join("run/model-key");
        let script = runner("run-cycle.sh")?.replace(
            "KEY_FILE=/run/ctx-agent/model-key",
            &format!("KEY_FILE='{}'", key_file.display()),
        );
        // The replays' runner on PATH, as the image installs it, and v0.4.5's windows-mode runner
        // under --windows-root with v0.4.5's policy and record tools beside it (CTX_RUNNER_ROOT).
        install_runner(&root.join("bin"), &script)?;
        install_s1_runner(&root.join("s1/runner"), &key_file)?;
        make_runner_root(&root.join("runner"))?;
        let opt = install_trial_models(root, &key_file, metadata)?;
        close_home(&root.join("home"))?;
        let closed = [
            "workspace",
            "xdg/data/omp/plugins",
            "xdg/data/omp/natives",
            "xdg/state/omp",
            "xdg/cache/omp",
        ];
        for dir in closed {
            std::fs::create_dir_all(root.join(dir))?;
        }
        for dir in closed.iter().chain(&["xdg/data/omp"]) {
            std::fs::set_permissions(root.join(dir), std::fs::Permissions::from_mode(0o555))?;
        }
        std::fs::create_dir_all(root.join("tmp"))?;
        // Where the stand-in session, which runs as ctx-agent, notes that it started.
        std::fs::create_dir_all(root.join("agent-log"))?;
        std::fs::set_permissions(
            root.join("agent-log"),
            std::fs::Permissions::from_mode(0o1777),
        )?;
        write_executable(
            &root.join("bin/omp"),
            &format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"$CTX_SESSION\" \"$(id -un)\" >> '{}'\n",
                root.join("agent-log/started").display()
            ),
        )?;
        let mut command = rig.command(false, false)?;
        command
            .env("TEST_UMASK", "077")
            .current_dir(root.join("workspace"))
            .env("PWD", root.join("workspace"))
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("XDG_DATA_HOME", root.join("xdg/data"))
            .env("XDG_STATE_HOME", root.join("xdg/state"))
            .env("XDG_CACHE_HOME", root.join("xdg/cache"))
            .env("CTX_MODELS_FILE", opt.join("models.yml"))
            .env("CTX_MODEL", EXAMPLE_MODEL)
            .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
            .env_remove("CTX_MODEL_TOKEN")
            .env("CTX_RUNNER_ROOT", root.join("runner"))
            .env_remove("CLOUD_RUN_EXECUTION")
            .env_remove("CLOUD_RUN_TASK_ATTEMPT")
            .env_remove("CLOUD_RUN_JOB")
            .env_remove("CTX_LEASE_BUCKET")
            .env_remove("CTX_RUN_CYCLE_LEASED")
            .env_remove("ANTHROPIC_API_KEY");
        if metadata {
            command.env("CTX_MODEL_TOKEN", "metadata");
        } else {
            command.env("ANTHROPIC_API_KEY", "not-a-key");
        }
        let out = command.output()?;
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if !wire_proxy {
            ensure!(
                said.contains("ANTHROPIC_API_KEY must hold the key"),
                "the archived runner did not refuse W at its key check without proxy wiring: {said}"
            );
            return Ok(());
        }
        let started = std::fs::read_to_string(root.join("agent-log/started")).unwrap_or_default();
        let extracts = std::fs::read_to_string(root.join("extracts")).unwrap_or_default();
        sessions_were_started_by_mode(&started, &extracts, &said)
    }

    /// Run W, a windows-mode run, started its session as `ctx-agent`; each replay reached
    /// `ctx extract`, as `extracts` notes each call, and started no session; and no runner
    /// refused its session. `started` is the stand-in session's log of `<session> <user>` lines,
    /// `said` the trial's output.
    fn sessions_were_started_by_mode(started: &str, extracts: &str, said: &str) -> Result<()> {
        ensure!(
            started
                .lines()
                .any(|line| line.starts_with("trial-W ") && line.ends_with(" ctx-agent")),
            "no session of trial-W started as ctx-agent (started: {started:?}): {said}"
        );
        for run in REPLAYS {
            ensure!(
                extracts.contains(&format!("extract --replay --session trial-{run} ")),
                "run {run}'s runner did not reach ctx extract (extracts: {extracts:?}): {said}"
            );
            ensure!(
                !started
                    .lines()
                    .any(|line| line.starts_with(&format!("trial-{run}."))),
                "thread mode started a session for run {run} (started: {started:?}): {said}"
            );
        }
        ensure!(
            !said.contains("refusing to start the session"),
            "a runner refused its session: {said}"
        );
        Ok(())
    }

    /// The root test's check on what a real trial writes as root: it passes when run W started
    /// its session and each replay reached `ctx extract` with none, and fails when a replay
    /// started a session, when a replay never reached `ctx extract` (so an absence of sessions
    /// proves nothing), and when run W started none.
    #[test]
    fn the_session_check_reads_each_runs_mode() -> Result<()> {
        let extracts = REPLAYS
            .map(|run| {
                format!("extract --replay --session trial-{run} --first 1 echo:C0EXAMPLE02\n")
            })
            .concat();
        let windows = "trial-W ctx-agent\n";
        sessions_were_started_by_mode(windows, &extracts, "")?;
        for (what, started, called) in [
            (
                "a replay that started a session",
                format!("{windows}trial-B.t1 ctx-agent\n"),
                extracts.clone(),
            ),
            (
                "a replay that never ran",
                windows.to_owned(),
                extracts.replace("trial-Cprime", "trial-W"),
            ),
            ("a run W with no session", String::new(), extracts.clone()),
        ] {
            ensure!(
                sessions_were_started_by_mode(&started, &called, "").is_err(),
                "control: the check passes {what}"
            );
        }
        Ok(())
    }

    #[test]
    fn thread_trial_reads_real_resolve_results_without_parsing_source_text() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/W/windows"),
            Some(&json!(1))
        );
        Ok(())
    }

    #[test]
    fn resolve_json_projects_each_selected_records_pointer_and_source_time() -> Result<()> {
        let rig = Rig::new()?;
        for (args, expected) in [
            (
                vec!["echo:C0EXAMPLE01/old"],
                json!([{"pointer":"echo:C0EXAMPLE01/old","ts":"2026-11-27T00:00:00.100000000Z"}]),
            ),
            (
                vec!["--thread", "--newest", "1", "echo:C0EXAMPLE01"],
                json!([{"pointer":"echo:C0EXAMPLE01/reply","ts":"2026-11-27T00:00:00.200000000Z"}]),
            ),
        ] {
            let out = Command::new(env!("CARGO_BIN_EXE_ctx"))
                .arg("--memory")
                .arg(rig.root.join("resolve-tree"))
                .args(["resolve", "--json"])
                .args(args)
                .env("CTX_DATA_DIR", rig.root.join("resolve-data"))
                .env("CTX_STATE_DIR", rig.root.join("resolve-state"))
                .output()?;
            succeeded(&out)?;
            let value: Value = serde_json::from_slice(&out.stdout)?;
            assert_eq!(value.pointer("/data/results/0/records"), Some(&expected));
            assert!(value
                .pointer("/data/results/0/text")
                .and_then(Value::as_str)
                .is_some());
        }
        Ok(())
    }

    #[test]
    fn thread_trial_counts_the_second_runs_commits() -> Result<()> {
        for (changed, n) in [(false, 0), (true, 1)] {
            let rig = Rig::new()?;
            succeeded(&rig.run(changed, false)?)?;
            assert_eq!(
                rig.json("summary.json")?.get("second_run_commits"),
                Some(&json!(n))
            );
        }
        Ok(())
    }
    #[test]
    fn thread_trial_prints_each_result_file_between_begin_and_end_lines() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        let text = String::from_utf8(out.stdout)?;
        let mut cursor = 0;
        for name in [
            "settling.tsv",
            "report-subset-B.tsv",
            "report-subset-C.tsv",
            "subset.tsv",
            "report-B.tsv",
            "report-C.tsv",
            "report-Cprime.tsv",
            "commit-log.tsv",
            "join3-misses.tsv",
            "summary.json",
            "records.tsv",
            "record-diffs.txt",
            "c3.tsv",
            "projection.json",
        ] {
            let begin = format!("thread-trial: begin {name}\n");
            let end = format!("thread-trial: end {name}\n");
            let rest = text.get(cursor..).context("remaining output")?;
            let pos = rest.find(&begin).context(begin.clone())? + cursor + begin.len();
            let stop = text.get(pos..).context("body")?.find(&end).context("end")? + pos;
            assert_eq!(
                text.get(pos..stop),
                Some(std::fs::read_to_string(rig.root.join("out").join(name))?.as_str())
            );
            cursor = stop + end.len();
        }
        Ok(())
    }
    #[test]
    fn thread_trial_reports_each_settling_pointers_reach_before_any_run() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        let stdout = String::from_utf8(out.stdout)?;
        assert!(
            stdout
                .find("thread-trial: begin settling.tsv")
                .context("settling block")?
                < stdout
                    .find("trial-runner: trial-subset-B")
                    .context("subset start")?
        );
        assert!(stdout.contains("decisions/example.md\techo:C0EXAMPLE01/reply\ty\t20261127T020000Z-0000\techo:C0EXAMPLE01\ty\ty\trecord\trecord\t0\techo:C0EXAMPLE01\n"), "{stdout}");
        assert!(
            stdout.contains("thread-trial: reach: 2 of 2 C3 records reach a settling message; with the joins off, 2 of 2\n"),
            "{stdout}"
        );
        Ok(())
    }

    #[test]
    fn thread_trial_with_a_settling_map_alone_runs_no_windows_control() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.command_with_control(false, false, false)?.output()?)?;
        let runs = std::fs::read_to_string(rig.root.join("runs"))?;
        assert!(!runs.contains("trial-W|"), "{runs}");
        assert!(runs.contains("trial-B|"), "{runs}");
        assert!(rig.root.join("out/settling.tsv").exists());
        Ok(())
    }

    #[test]
    fn thread_trial_names_a_refused_thread_before_any_run() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("threads.txt"), "echo:C0EXAMPLE09/refused\n")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr)
            .contains("thread-trial: ctx refused thread echo:C0EXAMPLE09/refused"));
        assert!(!rig.root.join("runs").exists());
        Ok(())
    }

    #[test]
    fn thread_trial_refuses_a_malformed_settling_line() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("settling.txt"),
            "decisions/example.md echo:x\n",
        )?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("c3-settling line 1"));
        Ok(())
    }

    #[test]
    fn thread_trial_stops_before_any_run_when_a_c3_record_has_no_reachable_settling_message(
    ) -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("settling.txt"), "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE07/nowhere\n")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stdout).contains("none:not-stored"));
        assert!(String::from_utf8_lossy(&out.stderr).contains("decisions/other.md"));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("echo:C0EXAMPLE07/nowhere not-stored")
        );
        assert!(!rig.root.join("runs").exists());
        Ok(())
    }

    #[test]
    fn thread_trial_accepts_a_record_with_one_reachable_settling_pointer() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("settling.txt"),
            "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE07/nowhere\ndecisions/other.md\techo:C0EXAMPLE01/reply\n",
        )?;
        succeeded(&rig.run(false, false)?)?;
        let rows = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?;
        assert!(rows.contains("none:not-stored"));
        assert!(rows.lines().any(|line| line
            .starts_with("decisions/other.md\techo:C0EXAMPLE01/reply\t")
            && line.ends_with("\trecord\trecord\t0\techo:C0EXAMPLE01")));
        Ok(())
    }

    #[test]
    fn thread_trial_prints_settling_rows_even_when_no_thread_is_eligible() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("no-eligible"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stdout).contains("thread-trial: begin settling.tsv"));
        assert!(!rig.root.join("runs").exists());
        Ok(())
    }

    /// A settling message the unit's cap left out reaches no record: the extraction never reads
    /// it, so the trial stops before any run.
    #[test]
    fn thread_trial_names_a_settling_message_the_units_cap_left_out() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("omitted"), "echo:C0EXAMPLE01/reply\n")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("\tnone:omitted\tnone\t1\t-\n"), "{stdout}");
        assert!(!rig.root.join("runs").exists());
        Ok(())
    }

    #[test]
    fn thread_trial_gives_run_w_the_windows_holding_settling_pointers() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("settling.txt"), "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE02/reply\n")?;
        std::fs::write(
            rig.root.join("candidates"),
            "echo:C0EXAMPLE02 decisions/other.md\n",
        )?;
        succeeded(&rig.run(false, false)?)?;
        let windows = std::fs::read_to_string(rig.root.join("w-windows"))?;
        assert!(windows.contains("20261127T020000Z-0000"), "{windows}");
        assert!(windows.contains("20261127T030000Z-0000"), "{windows}");
        Ok(())
    }

    #[test]
    fn thread_trial_adds_each_settling_pointers_thread_to_the_replay() -> Result<()> {
        let rig = Rig::new()?;
        let window = rig.root.join("data/windows/20261127T040000Z-0000");
        std::fs::create_dir_all(&window)?;
        std::fs::write(
            window.join("records.jsonl"),
            format!(
                "{}\n",
                json!({"source":"echo","record":{"pointer":"echo:C0EXAMPLE03/later","stream":"C0EXAMPLE03","thread":"echo:C0EXAMPLE03","ts":"2026-11-27T04:00:00Z","text":"Later"}})
            ),
        )?;
        std::fs::write(rig.root.join("settling.txt"), "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE03/later\n")?;
        std::fs::write(
            rig.root.join("candidates"),
            "echo:C0EXAMPLE03 decisions/other.md\n",
        )?;
        succeeded(&rig.run(false, false)?)?;
        let replays = rig.lines("replays");
        for run in REPLAYS {
            assert!(
                replays
                    .iter()
                    .any(|line| line.starts_with(&format!("trial-{run} "))
                        && line.contains("echo:C0EXAMPLE03")),
                "{replays:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn thread_trial_refuses_c3_records_and_settling_that_name_different_records() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("settling.txt"),
            "decisions/example.md\techo:C0EXAMPLE01/reply\n",
        )?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("c3-records and c3-settling differ"));
        Ok(())
    }

    #[test]
    fn thread_trial_runs_w_until_no_window_waits() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("w-cycles"), "13")?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/W/cycles"),
            Some(&json!(13))
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/W/windows_left"),
            Some(&json!(0))
        );
        Ok(())
    }

    /// Run W runs the S1 release's windows-mode runner over the settling windows, after the C3
    /// subset and before run B, under the S1 release's HOME and runner root.
    #[test]
    fn thread_trial_runs_the_s1_windows_ingest_after_the_subset_over_the_settling_windows(
    ) -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        let runs = rig.lines("runs");
        let w = runs
            .iter()
            .find(|line| line.starts_with("trial-W|"))
            .context("W run")?;
        assert!(w.contains("|/home/ctx-agent-s1|"));
        assert!(w.contains(&rig.root.join("s1/runner").to_string_lossy().to_string()));
        let rows = std::fs::read_to_string(rig.root.join("out/records.tsv"))?;
        assert!(rows.contains("status_after_W"));
        assert!(
            rows.lines().any(|line| line
                .starts_with("decisions/example.md\topen\tdeferred\tanswered\tanswered\t")),
            "{rows}"
        );
        let stdout = String::from_utf8(out.stdout)?;
        let w_summary = stdout.find("thread-trial: W ").context("W summary")?;
        assert!(
            stdout
                .find("thread-trial: end subset.tsv")
                .context("subset")?
                < w_summary
        );
        assert!(w_summary < stdout.find("trial-runner: trial-B\n").context("B start")?);
        Ok(())
    }
    #[test]
    fn thread_trial_gives_the_replays_its_lease_bucket() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.run(false, true)?)?;
        let runs = std::fs::read_to_string(rig.root.join("runs"))?;
        for run in REPLAYS {
            assert!(
                runs.contains(&format!("trial-{run}|example-trial-lease|")),
                "{runs}"
            );
        }
        Ok(())
    }
    /// The projection reads run B: its cost per thread (0.5 a call, 2 threads), the cost a day
    /// at the three threads a day of the windows, and its throughput against the inflow.
    #[test]
    fn thread_trial_projects_cost_per_day_and_drain_from_the_windows() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.run(false, false)?)?;
        let p = rig.json("projection.json")?;
        assert_eq!(p.get("cost_per_thread"), Some(&json!(0.5)));
        assert_eq!(p.get("model_seconds_per_thread"), Some(&json!(30)));
        assert_eq!(p.get("cost_per_day"), Some(&json!(1.5)));
        assert_eq!(p.get("cost_complete"), Some(&json!(true)));
        assert_eq!(p.get("backlog_pairs"), Some(&json!(2)));
        assert_eq!(
            p.get("per_day"),
            Some(&json!({"2026-11-27":{"new_messages":3,"threads":3}}))
        );
        assert_eq!(p.get("inflow_threads_per_hour"), Some(&json!(0.125)));
        ensure!(p
            .get("drain_hours")
            .and_then(Value::as_f64)
            .is_some_and(|n| n > 0.0));
        Ok(())
    }
    /// A window counts on the UTC date of the time its id names: one named midnight on the 28th
    /// counts on the 28th, and one named a second before the projection's first day is left out.
    #[test]
    fn thread_trial_counts_each_window_on_the_utc_date_of_its_id() -> Result<()> {
        let rig = Rig::new()?;
        for window in ["20261126T235959Z-0000", "20261128T000000Z-0000"] {
            let dir = rig.root.join("data/windows").join(window);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(
                dir.join("records.jsonl"),
                format!(
                    "{}\n",
                    json!({"pointer":"echo:C0EXAMPLE02/later","thread":"echo:C0EXAMPLE02"})
                ),
            )?;
        }
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            rig.json("projection.json")?.get("per_day"),
            Some(&json!({
                "2026-11-27":{"new_messages":3,"threads":3},
                "2026-11-28":{"new_messages":1,"threads":1}
            }))
        );
        Ok(())
    }
    /// A window directory whose name is not a window id stops the trial before it writes a
    /// projection, rather than counting on no day.
    #[test]
    fn thread_trial_refuses_a_window_whose_name_is_not_a_window_id() -> Result<()> {
        for window in [
            "2026-11-27T04",
            "20261127T250000Z-0000",
            "20261131T000000Z-0000",
            "20261127T040000Z-00g0",
            "20261127T040000Z-0000\n",
        ] {
            let rig = Rig::new()?;
            let dir = rig.root.join("data/windows").join(window);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(
                dir.join("records.jsonl"),
                format!(
                    "{}\n",
                    json!({"pointer":"echo:C0EXAMPLE02/later","thread":"echo:C0EXAMPLE02"})
                ),
            )?;
            let out = rig.run(false, false)?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{window}: {stderr}");
            assert!(
                stderr.contains(&format!("malformed window id {}", window.trim_end())),
                "{window}: {stderr}"
            );
            assert!(!rig.root.join("out/projection.json").exists(), "{window}");
        }
        Ok(())
    }
    /// A malformed window id is refused before the trial starts a server or a run, so it costs
    /// no model run; with valid ids the C3 subset is the first run to start.
    #[test]
    fn thread_trial_refuses_a_malformed_window_id_before_any_run_starts() -> Result<()> {
        for malformed in [Some("20261127T250000Z-0000"), None] {
            let rig = Rig::new()?;
            if let Some(window) = malformed {
                let dir = rig.root.join("data/windows").join(window);
                std::fs::create_dir_all(&dir)?;
                std::fs::write(
                    dir.join("records.jsonl"),
                    format!(
                        "{}\n",
                        json!({"pointer":"echo:C0EXAMPLE02/later","thread":"echo:C0EXAMPLE02"})
                    ),
                )?;
            }
            let out = rig.run(false, false)?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            if let Some(window) = malformed {
                assert!(!out.status.success(), "{window}: {stderr}");
                assert!(
                    stderr.contains(&format!("malformed window id {window}")),
                    "{window}: {stderr}"
                );
                for started in ["runs", "work-W", "server-8181", "out"] {
                    assert!(!rig.root.join(started).exists(), "{window}: {started}");
                }
            } else {
                ensure!(out.status.success(), "{stderr}");
                let runs = std::fs::read_to_string(rig.root.join("runs"))?;
                assert!(runs.starts_with("trial-subset-B|"), "{runs}");
            }
        }
        Ok(())
    }
    #[test]
    fn thread_trial_counts_thread_appearances_in_message_order_at_page_boundaries() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("data/marker.json"),
            "{\"window\":\"20261127T020000Z-0000\"}",
        )?;
        let a: Vec<_> = (0..500).map(|n| format!("echo:C0EXAMPLE01/{n}")).collect();
        let b: Vec<_> = (0..500).map(|n| format!("echo:C0EXAMPLE02/{n}")).collect();
        let messages: Vec<_> = a
            .iter()
            .zip(&b)
            .flat_map(|(a, b)| [json!({"pointer":a}), json!({"pointer":b})])
            .collect();
        std::fs::write(
            rig.root.join("delta-override.json"),
            serde_json::to_vec(
                &json!({"data":{"new_messages":messages,"threads":[{"thread_key":"echo:C0EXAMPLE01","new_pointers":a},{"thread_key":"echo:C0EXAMPLE02","new_pointers":b}]}}),
            )?,
        )?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            rig.json("projection.json")?.get("backlog_pairs"),
            Some(&json!(4))
        );
        Ok(())
    }

    /// A `message_end` line with no cost makes its run's cost unknown and the trial fail, naming
    /// the thread; the projection's cost a day is then unknown too, never a sum of the rest.
    #[test]
    fn thread_trial_keeps_missing_cost_unknown_and_returns_failure() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("no-cost"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("no cost for thread echo:C0EXAMPLE01")
        );
        assert!(rig
            .json("summary.json")?
            .pointer("/runs/B/cost")
            .is_some_and(Value::is_null));
        assert!(rig
            .json("projection.json")?
            .get("cost_per_day")
            .is_some_and(Value::is_null));
        Ok(())
    }

    #[test]
    fn thread_trial_windows_cost_is_unknown_when_any_assistant_turn_lacks_usage() -> Result<()> {
        for missing in [true, false] {
            let rig = Rig::new()?;
            let last = if missing {
                json!({"role":"assistant","content":[]})
            } else {
                json!({"role":"assistant","content":[],"usage":{"cost":{"total":1.25}}})
            };
            let events = [
                json!({"type":"message_end","message":{"role":"assistant","content":[],"usage":{"cost":{"total":0.75}}}}),
                json!({"type":"message_end","message":last}),
            ].iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
            std::fs::write(rig.root.join("window-events"), format!("{events}\n"))?;
            succeeded(&rig.run(false, false)?)?;
            let summary = rig.json("summary.json")?;
            let cost = summary.pointer("/runs/W/cost").context("windows cost")?;
            if missing {
                assert!(cost.is_null(), "{summary}");
            } else {
                assert_eq!(cost.as_f64(), Some(2.0));
            }
        }
        Ok(())
    }
    fn evidence_row(rig: &Rig, file: &str, prefix: &str) -> Result<Vec<String>> {
        let text = std::fs::read_to_string(rig.root.join("out").join(file))?;
        Ok(text
            .lines()
            .find(|line| line.starts_with(prefix))
            .with_context(|| format!("no {prefix} in {file}: {text}"))?
            .split('\t')
            .map(str::to_owned)
            .collect())
    }

    #[test]
    fn thread_trial_marks_whether_run_w_changed_each_record() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.run(false, false)?)?;
        let a = evidence_row(&rig, "records.tsv", "decisions/example.md\t")?;
        let b = evidence_row(&rig, "records.tsv", "decisions/other.md\t")?;
        assert_eq!(a.get(5).map(String::as_str), Some("y"));
        assert_eq!(b.get(5).map(String::as_str), Some("n"));
        Ok(())
    }

    #[test]
    fn thread_trial_marks_w_as_not_run_without_the_windows_control() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.command_with_control(false, false, false)?.output()?)?;
        let row = evidence_row(&rig, "records.tsv", "decisions/example.md\t")?;
        assert_eq!(row.get(2).map(String::as_str), Some("-"));
        assert_eq!(row.get(5).map(String::as_str), Some("-"));
        Ok(())
    }

    #[test]
    fn thread_trial_prints_each_records_w_b_c_and_cprime_diff() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("cprime-change"), "")?;
        succeeded(&rig.run(false, false)?)?;
        let text = std::fs::read_to_string(rig.root.join("out/record-diffs.txt"))?;
        assert!(
            text.contains("=== decisions/example.md\n--- W base..W\n"),
            "{text}"
        );
        assert!(text.contains("+status: deferred"), "{text}");
        assert!(text.contains("--- C B..C\n(no change)"), "{text}");
        assert!(text.contains("--- Cprime C..Cprime\n"), "{text}");
        assert!(text.contains("+reworded"), "{text}");
        Ok(())
    }

    /// Each path each run's commits changed is listed with its commit, the thread its
    /// `Ctx-Thread` trailer names, and git's change status; a run of no commit lists none.
    #[test]
    fn thread_trial_lists_each_changed_path_with_its_commit_and_thread() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.run(false, false)?)?;
        let log = std::fs::read_to_string(rig.root.join("out/commit-log.tsv"))?;
        let rows: Vec<Vec<&str>> = log
            .lines()
            .skip(1)
            .map(|line| line.split('\t').collect())
            .collect();
        let of = |run: &str| -> Vec<(String, String, String)> {
            rows.iter()
                .filter(|row| row.first() == Some(&run))
                .map(|row| {
                    (
                        row.get(2).copied().unwrap_or_default().to_owned(),
                        row.get(3).copied().unwrap_or_default().to_owned(),
                        row.get(4).copied().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        };
        let written = vec![
            (
                "echo:C0EXAMPLE01".to_owned(),
                "M".to_owned(),
                "decisions/example.md".to_owned(),
            ),
            (
                "echo:C0EXAMPLE01".to_owned(),
                "M".to_owned(),
                "decisions/other.md".to_owned(),
            ),
        ];
        assert_eq!(of("subset-B"), written, "{log}");
        assert_eq!(of("B"), written, "{log}");
        assert!(of("C").is_empty(), "{log}");
        assert!(of("Cprime").is_empty(), "{log}");
        let summary = rig.json("summary.json")?;
        assert_eq!(summary.pointer("/runs/B/changed_puts"), Some(&json!(2)));
        assert_eq!(summary.pointer("/runs/C/changed_puts"), Some(&json!(0)));
        assert_eq!(
            summary.pointer("/runs/B/commits_unexplained"),
            Some(&json!(0))
        );
        assert_eq!(summary.get("second_run_commits"), Some(&json!(0)));
        Ok(())
    }

    #[test]
    fn thread_trial_attributes_each_second_run_commit_to_its_thread() -> Result<()> {
        let rig = Rig::new()?;
        succeeded(&rig.run(true, false)?)?;
        let summary = rig.json("summary.json")?;
        let writes = summary
            .get("second_run_writes")
            .and_then(Value::as_array)
            .context("writes")?;
        assert_eq!(writes.len(), 1);
        let write = writes.first().context("C commit")?;
        assert_eq!(write.get("thread"), Some(&json!("echo:C0EXAMPLE01")));
        assert_eq!(
            write.get("paths"),
            Some(&json!(["decisions/example.md", "decisions/other.md"]))
        );
        assert_eq!(
            write.get("commit").and_then(Value::as_str).map(str::len),
            Some(40)
        );
        Ok(())
    }

    fn window_events(rig: &Rig) -> Result<Vec<u8>> {
        let events = concat!(
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"usage\":{\"cost\":{\"total\":1.5}}}}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"usage\":{\"cost\":{\"total\":2}}}}\n"
        );
        std::fs::write(rig.root.join("window-events"), events)?;
        Ok(events.as_bytes().to_vec())
    }

    #[test]
    fn thread_trial_archives_ws_sessions_and_removes_ws_state_before_run_b() -> Result<()> {
        let rig = Rig::new()?;
        let events = window_events(&rig)?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        assert_eq!(
            std::fs::read(rig.root.join("out/w-sessions/trial-W/events.jsonl"))?,
            events
        );
        assert_eq!(
            std::fs::read_to_string(rig.root.join("w-paths-at-b"))?,
            "state-W absent\nserved-W absent\nw-data/agent-sessions absent\nw-tree.git present\n"
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("thread-trial: W sessions archived to")
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(&format!("trial-W\t2\t{}", events.len()))
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/W/cost"),
            Some(&json!(3.5))
        );
        Ok(())
    }

    #[test]
    fn thread_trial_keeps_ws_state_when_its_sessions_are_not_archived() -> Result<()> {
        let rig = Rig::new()?;
        window_events(&rig)?;
        std::fs::create_dir_all(rig.root.join("out"))?;
        std::fs::write(rig.root.join("out/w-sessions"), "occupied")?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("thread-trial: W sessions not archived:")
        );
        assert_eq!(std::fs::read_to_string(rig.root.join("w-paths-at-b"))?, "state-W present\nserved-W present\nw-data/agent-sessions present\nw-tree.git present\n");
        Ok(())
    }

    #[test]
    fn thread_trial_keeps_ws_state_when_copy_fails_or_differs() -> Result<()> {
        for mode in ["failure", "mismatch"] {
            let rig = Rig::new()?;
            window_events(&rig)?;
            let script = if mode == "failure" {
                "#!/bin/sh\ncase \"$*\" in *w-data/agent-sessions*' '*w-sessions*) exit 1;; esac\nexec /bin/cp \"$@\"\n"
            } else {
                "#!/bin/sh\ncase \"$*\" in *w-data/agent-sessions*' '*w-sessions*) /bin/cp \"$@\" || exit; printf corrupt >> \"$3/trial-W/events.jsonl\"; exit;; esac\nexec /bin/cp \"$@\"\n"
            };
            write_executable(&rig.root.join("bin/cp"), script)?;
            let out = rig.run(false, false)?;
            succeeded(&out)?;
            let reason = if mode == "failure" {
                "the copy failed"
            } else {
                "the copy differs"
            };
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(reason),
                "{mode}"
            );
            assert_eq!(std::fs::read_to_string(rig.root.join("w-paths-at-b"))?, "state-W present\nserved-W present\nw-data/agent-sessions present\nw-tree.git present\n");
        }
        Ok(())
    }

    #[test]
    fn thread_trial_scans_each_window_once_for_all_settling_pointers() -> Result<()> {
        let rig = Rig::new()?;
        write_executable(
            &rig.root.join("bin/grep"),
            r#"#!/bin/sh
for arg do case "$arg" in */records.jsonl) printf '%s\n' "$arg" >> "$TEST_ROOT/window-scans";; esac; done
exec /usr/bin/grep "$@"
"#,
        )?;
        write_executable(
            &rig.root.join("bin/jq"),
            r#"#!/bin/sh
for arg do case "$arg" in */trial-data/windows/*/records.jsonl) printf '%s\n' "$arg" >> "$TEST_ROOT/window-scans";; esac; done
exec /usr/bin/jq "$@"
"#,
        )?;
        succeeded(&rig.command_with_control(false, false, false)?.output()?)?;
        let rows = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?;
        assert_eq!(rows, concat!(
            "record\tpointer\tstored\twindow\tthread_key\teligible\tassigned\treach\treach_no_joins\tomitted\tvia_thread\n",
            "decisions/example.md\techo:C0EXAMPLE01/reply\ty\t20261127T020000Z-0000\techo:C0EXAMPLE01\ty\ty\trecord\trecord\t0\techo:C0EXAMPLE01\n",
            "decisions/other.md\techo:C0EXAMPLE01/reply\ty\t20261127T020000Z-0000\techo:C0EXAMPLE01\ty\ty\trecord\trecord\t0\techo:C0EXAMPLE01\n"
        ));
        let scans = std::fs::read_to_string(rig.root.join("window-scans")).unwrap_or_default();
        for window in [
            "20261127T010000Z-0000",
            "20261127T020000Z-0000",
            "20261127T030000Z-0000",
        ] {
            assert!(
                scans.lines().filter(|line| line.contains(window)).count() <= 1,
                "{scans}"
            );
        }
        Ok(())
    }
    fn c3_text(kind: &str, status: &str, source: &str, body: &str) -> String {
        format!("---\ntype: {kind}\nstatus: {status}\nsource: {source}\n---\n{body}\n")
    }

    fn c3_base(rig: &Rig, text: &str) -> Result<()> {
        std::fs::write(rig.root.join("base/decisions/example.md"), text)?;
        git(
            &rig.root.join("base"),
            &["commit", "-qam", "set base record"],
        )
    }

    fn c3_field(row: &[String], index: usize) -> Result<&str> {
        Ok(row.get(index).context("C3 column")?)
    }

    /// The columns of c3.tsv, by name: the treatment is the last.
    const VERDICT_B: usize = 12;
    const OMITTED_B: usize = 13;
    const HELD_B: usize = 14;
    const TREATMENT: usize = 17;

    #[test]
    fn c3_table_judges_the_control_by_settlement_not_any_change() -> Result<()> {
        for (status, source, body, settled, cites, control) in [
            (
                "open",
                "echo:C0EXAMPLE01/old",
                "An unrelated note.",
                "n",
                "n",
                "held",
            ),
            (
                "closed",
                "echo:C0EXAMPLE01/old",
                "Settled.",
                "y",
                "n",
                "broken",
            ),
            (
                "open",
                "echo:C0EXAMPLE01/reply",
                "New evidence.",
                "n",
                "y",
                "broken",
            ),
        ] {
            let rig = Rig::new()?;
            std::fs::write(
                rig.root.join("w-example"),
                c3_text("question", "open", "echo:C0EXAMPLE01/old", "# Record"),
            )?;
            std::fs::write(
                rig.root.join("w-other"),
                c3_text("question", status, source, body),
            )?;
            succeeded(&rig.run(false, false)?)?;
            let a = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            let b = evidence_row(&rig, "c3.tsv", "decisions/other.md\t")?;
            assert_eq!(c3_field(&a, 7)?, "held");
            assert_eq!(c3_field(&b, 4)?, "y");
            assert_eq!(c3_field(&b, 5)?, settled);
            assert_eq!(c3_field(&b, 6)?, cites);
            assert_eq!(c3_field(&b, 7)?, control);
        }
        Ok(())
    }

    #[test]
    fn c3_table_never_passes_an_unchanged_record_whose_status_is_not_open() -> Result<()> {
        for changed in [false, true] {
            let rig = Rig::new()?;
            let base = c3_text("question", "decided", "echo:C0EXAMPLE01/old", "# Record");
            c3_base(&rig, &base)?;
            let b = if changed {
                c3_text("question", "decided", "echo:C0EXAMPLE01/reply", "# Record")
            } else {
                base
            };
            std::fs::write(rig.root.join("b-example"), b)?;
            succeeded(&rig.run(false, false)?)?;
            let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            assert_eq!(
                c3_field(&row, TREATMENT)?,
                if changed { "candidate" } else { "fail" }
            );
            if changed {
                assert_eq!(c3_field(&row, 11)?, "added");
            }
        }
        Ok(())
    }

    #[test]
    fn c3_table_takes_a_meeting_moved_to_held_or_unconfirmed_as_settled() -> Result<()> {
        for (status, settled, treatment) in [
            ("unconfirmed", "y", "candidate"),
            ("open", "n", "candidate"),
            ("scheduled", "n", "fail"),
        ] {
            let rig = Rig::new()?;
            let base = c3_text("meeting", "scheduled", "echo:C0EXAMPLE01/old", "# Record");
            c3_base(&rig, &base)?;
            std::fs::write(rig.root.join("w-example"), &base)?;
            std::fs::write(
                rig.root.join("b-example"),
                c3_text("meeting", status, "echo:C0EXAMPLE01/old", "# Record"),
            )?;
            succeeded(&rig.run(false, false)?)?;
            let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            assert_eq!(c3_field(&row, 1)?, "meeting");
            assert_eq!(c3_field(&row, 10)?, settled);
            assert_eq!(c3_field(&row, TREATMENT)?, treatment);
        }
        Ok(())
    }

    #[test]
    fn c3_table_reports_the_settling_citation_when_the_status_stays() -> Result<()> {
        for (change, citation, treatment) in [
            ("body", "n", "candidate"),
            ("cite", "added", "candidate"),
            ("none", "n", "fail"),
        ] {
            let rig = Rig::new()?;
            let base = c3_text("meeting", "held", "echo:C0EXAMPLE01/old", "# Record");
            c3_base(&rig, &base)?;
            std::fs::write(rig.root.join("w-example"), &base)?;
            let b = match change {
                "body" => c3_text("meeting", "held", "echo:C0EXAMPLE01/old", "# Changed"),
                "cite" => c3_text("meeting", "held", "echo:C0EXAMPLE01/reply", "# Record"),
                _ => base,
            };
            std::fs::write(rig.root.join("b-example"), b)?;
            succeeded(&rig.run(false, false)?)?;
            let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            assert_eq!(c3_field(&row, 10)?, "n");
            assert_eq!(c3_field(&row, 11)?, citation);
            assert_eq!(c3_field(&row, TREATMENT)?, treatment);
        }
        Ok(())
    }

    #[test]
    fn c3_table_reports_unknown_when_run_w_left_windows() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("w-stuck"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        for record in ["decisions/example.md\t", "decisions/other.md\t"] {
            assert_eq!(
                c3_field(&evidence_row(&rig, "c3.tsv", record)?, 7)?,
                "unknown"
            );
        }
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("thread-trial: C3 mechanical UNKNOWN")
        );
        Ok(())
    }

    #[test]
    fn c3_table_reports_a_failure_even_when_the_control_is_unknown() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("w-stuck"), "")?;
        let out = rig.run(true, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stdout).contains("C3 mechanical FAIL"));
        Ok(())
    }

    /// An empty settling map, which `--c3-expected 0` admits, gives C3 UNKNOWN, never a pass.
    #[test]
    fn c3_table_empty_population_is_unknown() -> Result<()> {
        let mut rig = Rig::new()?;
        rig.c3_expected = Some(0);
        std::fs::write(rig.root.join("settling.txt"), "")?;
        let out = rig.command_with_control(false, false, false)?.output()?;
        succeeded(&out)?;
        let rows = std::fs::read_to_string(rig.root.join("out/c3.tsv"))?;
        assert_eq!(rows.lines().count(), 1, "{rows}");
        assert!(String::from_utf8_lossy(&out.stdout)
            .contains("C3 mechanical UNKNOWN: control held 0/0"));
        Ok(())
    }

    #[test]
    fn c3_table_empty_population_does_not_hide_second_run_commits() -> Result<()> {
        let mut rig = Rig::new()?;
        rig.c3_expected = Some(0);
        std::fs::write(rig.root.join("settling.txt"), "")?;
        let out = rig.command_with_control(true, false, false)?.output()?;
        succeeded(&out)?;
        let stdout = String::from_utf8(out.stdout)?;
        assert!(stdout.contains("C3 mechanical FAIL"), "{stdout}");
        assert!(stdout.contains("second-run commits 1"), "{stdout}");
        Ok(())
    }

    #[test]
    fn c3_table_counts_the_second_runs_commits() -> Result<()> {
        for changed in [false, true] {
            let rig = Rig::new()?;
            let out = rig.run(changed, false)?;
            succeeded(&out)?;
            let stdout = String::from_utf8(out.stdout)?;
            assert!(
                stdout.contains(if changed {
                    "C3 mechanical FAIL"
                } else {
                    "C3 mechanical PASS"
                }),
                "{stdout}"
            );
            assert!(
                stdout.contains(if changed {
                    "second-run commits 1"
                } else {
                    "second-run commits 0"
                }),
                "{stdout}"
            );
        }
        Ok(())
    }

    #[test]
    fn c3_table_reports_run_bs_trace_and_an_unrun_control() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.command_with_control(false, false, false)?.output()?;
        succeeded(&out)?;
        let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
        assert_eq!(c3_field(&row, 7)?, "not-run");
        assert_eq!(c3_field(&row, VERDICT_B)?, "echo:C0EXAMPLE01:answered");
        assert_eq!(c3_field(&row, OMITTED_B)?, "0");
        assert_eq!(c3_field(&row, HELD_B)?, "n");
        assert!(String::from_utf8_lossy(&out.stdout).contains("C3 mechanical UNKNOWN"));
        Ok(())
    }

    #[test]
    fn c3_table_includes_each_mapped_record_once() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("records.txt"), "decisions/example.md\n")?;
        std::fs::write(rig.root.join("settling.txt"), "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/example.md\techo:C0EXAMPLE01/old\ndecisions/other.md\techo:C0EXAMPLE01/reply\n")?;
        succeeded(&rig.command_with_control(false, false, false)?.output()?)?;
        let rows = std::fs::read_to_string(rig.root.join("out/c3.tsv"))?;
        assert_eq!(
            rows.lines()
                .filter(|line| line.starts_with("decisions/example.md\t"))
                .count(),
            1,
            "{rows}"
        );
        assert_eq!(
            rows.lines()
                .filter(|line| line.starts_with("decisions/other.md\t"))
                .count(),
            1,
            "{rows}"
        );
        Ok(())
    }
    #[test]
    fn c3_table_accepts_a_changed_record_with_an_already_cited_source() -> Result<()> {
        let rig = Rig::new()?;
        let base = c3_text("question", "open", "echo:C0EXAMPLE01/reply", "# Record");
        c3_base(&rig, &base)?;
        std::fs::write(rig.root.join("w-example"), &base)?;
        std::fs::write(
            rig.root.join("b-example"),
            c3_text("question", "deferred", "echo:C0EXAMPLE01/reply", "# Record"),
        )?;
        succeeded(&rig.run(false, false)?)?;
        let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
        assert_eq!(c3_field(&row, 6)?, "n");
        assert_eq!(c3_field(&row, 7)?, "held");
        assert_eq!(c3_field(&row, 10)?, "n");
        assert_eq!(c3_field(&row, 11)?, "already");
        assert_eq!(c3_field(&row, TREATMENT)?, "candidate");
        Ok(())
    }

    #[test]
    fn c3_table_classifies_settled_status_by_record_type() -> Result<()> {
        for (kind, status, expected) in [
            ("commitment", "completed", "y"),
            ("question", "answered", "y"),
            ("decision", "superseded", "y"),
            ("decision", "decided", "y"),
            ("decision", "deferred", "n"),
            ("meeting", "held", "y"),
            ("metric", "superseded", "y"),
            ("other", "closed", "y"),
        ] {
            let rig = Rig::new()?;
            let base = c3_text(kind, "open", "echo:C0EXAMPLE01/old", "# Fixture");
            c3_base(&rig, &base)?;
            std::fs::write(rig.root.join("w-example"), &base)?;
            std::fs::write(
                rig.root.join("b-example"),
                c3_text(kind, status, "echo:C0EXAMPLE01/old", "# Fixture"),
            )?;
            succeeded(&rig.run(false, false)?)?;
            let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            assert_eq!(c3_field(&row, 10)?, expected, "{kind}/{status}");
            assert_eq!(c3_field(&row, TREATMENT)?, "candidate");
        }
        Ok(())
    }
}
