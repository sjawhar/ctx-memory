use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use super::fixtures::{remove_scratch, repo, scratch};

fn report(dir: &Path) -> Result<Output> {
    Ok(Command::new("sh")
        .arg(repo().join("runner/thread-report.sh"))
        .arg(dir)
        .arg("trial-A")
        .output()?)
}

#[test]
fn thread_report_gives_each_thread_its_sessions_cost_and_wall_time() -> Result<()> {
    let dir = scratch("thread-report")?;
    for (name, threads, cost, ended) in [
        ("trial-A.r1w1", vec!["A"], 0.42, 160),
        ("trial-A.r1w2", vec!["B", "C"], 1.0, 200),
    ] {
        let done=threads.iter().map(|key|json!({"thread":key,"dispositions":[{"record":"decisions/x.md","pointers":[]}]})).collect::<Vec<_>>();
        std::fs::write(
            dir.join(format!("{name}.result.json")),
            serde_json::to_vec(
                &json!({"session":name,"threads":threads,"done":done,"cost":cost,"started":100,"ended":ended,"turns":2}),
            )?,
        )?;
    }
    let out = report(&dir)?;
    remove_scratch(&dir)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    let rows = text.lines().collect::<Vec<_>>();
    assert_eq!(
        rows,
        vec![
            "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
            "A\ttrial-A.r1w1\twritten\t0.42\t60\t2",
            "B\ttrial-A.r1w2\twritten\t0.5\t50\t1",
            "C\ttrial-A.r1w2\twritten\t0.5\t50\t1",
            "total\t\t\t1.42\t160\t4"
        ]
    );
    Ok(())
}

#[test]
fn thread_report_fails_when_a_thread_has_no_cost_line() -> Result<()> {
    let dir = scratch("thread-report-no-cost")?;
    std::fs::write(
        dir.join("trial-A.r1w1.result.json"),
        serde_json::to_vec(
            &json!({"session":"trial-A.r1w1","threads":["echo:C0EXAMPLE01/1"],"done":[],"cost":null,"started":100,"ended":160,"turns":0}),
        )?,
    )?;
    let out = report(&dir)?;
    remove_scratch(&dir)?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("echo:C0EXAMPLE01/1"));
    Ok(())
}

#[test]
fn thread_report_refuses_an_empty_population_instead_of_reporting_zero_cost() -> Result<()> {
    let dir = scratch("thread-report-empty")?;
    let out = report(&dir)?;
    remove_scratch(&dir)?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no session results"));
    Ok(())
}

mod driver {
    use crate::fixtures::{remove_scratch, repo, scratch, write_executable};
    use anyhow::{ensure, Context as _, Result};
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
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
    struct Rig {
        root: PathBuf,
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
            std::fs::write(
                root.join("threads.txt"),
                "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\n",
            )?;
            std::fs::write(
                root.join("records.txt"),
                "decisions/example.md\ndecisions/other.md\n",
            )?;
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
                std::fs::write(
                    root.join(format!(
                        "data/windows/20261127T{id}0000Z-0000/records.jsonl"
                    )),
                    format!("{}\n", json!({"pointer":pointer,"thread":key,"ts":ts})),
                )?;
            }
            write_resolve_tree(&root)?;
            write_executable(&root.join("bin/ctx"), CTX)?;
            write_executable(&root.join("bin/run-cycle.sh"), RUNNER)?;
            write_executable(&root.join("s1/bin/ctx"), CTX)?;
            write_executable(&root.join("s1/runner/run-cycle.sh"), RUNNER)?;
            Ok(Self { root })
        }
        fn run(&self, commit_c: bool, lease: bool) -> Result<Output> {
            let mut cmd = Command::new("sh");
            cmd.arg(repo().join("runner/thread-trial.sh"))
                .arg("--tree-remote")
                .arg(self.root.join("base"))
                .arg("--data")
                .arg(self.root.join("data"))
                .arg("--threads")
                .arg(self.root.join("threads.txt"))
                .arg("--records")
                .arg(self.root.join("records.txt"))
                .arg("--c3-records")
                .arg(self.root.join("records.txt"))
                .arg("--windows-root")
                .arg(self.root.join("s1"))
                .arg("--out")
                .arg(self.root.join("out"))
                .env("TEST_ROOT", &self.root)
                .env("TEST_CTX_BIN", env!("CARGO_BIN_EXE_ctx"))
                .env("TEST_COMMIT_C", if commit_c { "1" } else { "0" })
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
                .env_remove("CTX_IMPERSONATE_SA");
            if lease {
                cmd.args([
                    "--lease-bucket",
                    "example-trial-lease",
                    "--principal",
                    "example-person@example.org",
                ]);
            }
            Ok(cmd.output()?)
        }
        fn json(&self, name: &str) -> Result<Value> {
            Ok(serde_json::from_slice(&std::fs::read(
                self.root.join("out").join(name),
            )?)?)
        }
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = remove_scratch(&self.root);
        }
    }
    const CTX: &str = r#"#!/bin/sh
set -eu
memory=
if [ "${1-}" = --memory ]; then memory="$2";shift 2;fi
[ "${1-}" != --json ] || shift
case "$1" in
rules) git clone -q "$CTX_MEMORY_REMOTE" "$memory";echo '{"data":{}}' ;;
serve) case "$*" in *8182*) slot=8182;;*) slot=8181;;esac; echo "$CTX_MEMORY_REMOTE" > "$TEST_ROOT/server-$slot";exec sleep 600 ;;
protocol) test -f "$TEST_ROOT/server-${CTX_SERVER##*:}";echo '{"data":{}}' ;;
thread)
 case "$*" in *--record*) keys='["echo:C0EXAMPLE01"]';;*echo:C0EXAMPLE09/*) keys='["echo:C0EXAMPLE09"]';;*echo:C0EXAMPLE02*) keys='["echo:C0EXAMPLE02"]';;*) keys='["echo:C0EXAMPLE01"]';;esac
 jq -nc --argjson keys "$keys" '{data:{threads:[$keys[]|{thread_key:.,records:[],stored_messages:2}]}}' ;;
record)
 path="$3"
 status=$(git -C "$memory" show "HEAD:$path" | jq -Rsr 'split("\n")|map(select(startswith("status: ")))|first|sub("status: ";"")')
 pointer=$(git -C "$memory" show "HEAD:$path" | jq -Rsr 'split("\n")|map(select(startswith("source: ")))|first|sub("source: ";"")')
 jq -nc --arg status "$status" --arg pointer "$pointer" '{data:{frontmatter:{status:$status,source:$pointer}}}' ;;
resolve)
 shift
 exec env -u CTX_SERVER -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE \
  CTX_DATA_DIR="$TEST_ROOT/resolve-data" CTX_STATE_DIR="$TEST_ROOT/resolve-state" \
  "$TEST_CTX_BIN" --memory "$TEST_ROOT/resolve-tree" resolve "$@" ;;
pending)
 if [ -f "$TEST_ROOT/w-finished" ];then echo '{"data":{"windows":[]}}';else echo '{"data":{"windows":[{"window":"20261127T020000Z-0000"}]}}';fi ;;
delta)
 case "$*" in *T03*) if [ -f "$TEST_ROOT/delta-override.json" ];then cat "$TEST_ROOT/delta-override.json";exit 0;fi;;esac
 case "$*" in *T01*) key=echo:C0EXAMPLE01;p=echo:C0EXAMPLE01/old;;*T02*) key=echo:C0EXAMPLE01;p=echo:C0EXAMPLE01/reply;;*) key=echo:C0EXAMPLE02;p=echo:C0EXAMPLE02/reply;;esac
 jq -nc --arg key "$key" --arg p "$p" '{data:{new_messages:[{pointer:$p}],threads:[{thread_key:$key,new_pointers:[$p]}]}}' ;;
*) echo "unknown ctx $*" >&2;exit 1;;
esac
"#;
    const RUNNER: &str = r#"#!/bin/sh
set -eu
echo "$CTX_EXECUTION|${CTX_LEASE_BUCKET-}|$HOME|${CTX_RUNNER_ROOT-}|$CTX_DATA_DIR|$*" >> "$TEST_ROOT/runs"
printf 'trial-runner: %s\n' "$CTX_EXECUTION"
if [ "$CTX_EXECUTION" = trial-W ]; then
 test -d "$CTX_DATA_DIR/windows/20261127T020000Z-0000"
 test ! -L "$CTX_DATA_DIR/windows/20261127T020000Z-0000"
 test -L "$CTX_DATA_DIR/windows/20261127T020000Z-0000/records.jsonl"
 test ! -d "$CTX_DATA_DIR/windows/20261127T010000Z-0000"
 test ! -d "$CTX_DATA_DIR/windows/20261127T030000Z-0000"
 remote=$(cat "$TEST_ROOT/server-8182")
 git clone -q "$remote" "$TEST_ROOT/work-W"
 git -C "$TEST_ROOT/work-W" config user.email example-person@example.org
 git -C "$TEST_ROOT/work-W" config user.name 'Example Person'
 printf '%s\n' --- 'type: question' 'status: deferred' 'source: echo:C0EXAMPLE01/old' --- > "$TEST_ROOT/work-W/decisions/example.md"
 git -C "$TEST_ROOT/work-W" add .;git -C "$TEST_ROOT/work-W" commit -qm W;git -C "$TEST_ROOT/work-W" push -q origin main
 : > "$TEST_ROOT/w-finished"
 if [ -f "$TEST_ROOT/window-events" ]; then
  mkdir -p "$CTX_DATA_DIR/agent-sessions/trial-W"
  cp "$TEST_ROOT/window-events" "$CTX_DATA_DIR/agent-sessions/trial-W/events.jsonl"
 fi
 [ ! -f "$TEST_ROOT/fail-w" ] || exit 1
 exit 0
fi
remote=$(cat "$TEST_ROOT/server-8181")
clone="$TEST_ROOT/work-$CTX_EXECUTION"
git clone -q "$remote" "$clone"
git -C "$clone" config user.email example-person@example.org
git -C "$clone" config user.name 'Example Person'
if [ "$CTX_EXECUTION" != trial-C ] || [ "$TEST_COMMIT_C" = 1 ]; then
 for name in example other; do
  case "$name" in other) source=echo:C0EXAMPLE09/x;;*) source=echo:C0EXAMPLE01/reply;;esac
  printf '%s\n' --- 'type: question' 'status: answered' "source: $source" --- '# new reply' "$CTX_EXECUTION" > "$clone/decisions/$name.md"
 done
 git -C "$clone" add .;git -C "$clone" commit -qm "$CTX_EXECUTION";git -C "$clone" push -q origin main
fi
mkdir -p "$CTX_DATA_DIR/agent-sessions"
[ ! -f "$TEST_ROOT/no-results" ] || exit 0
cost=1;[ ! -f "$TEST_ROOT/no-cost" ] || cost=null
jq -nc --argjson cost "$cost" --arg session "$CTX_EXECUTION.r1w1" '{session:$session,kind:"worker",threads:["echo:C0EXAMPLE01","echo:C0EXAMPLE02"],done:[{thread:"echo:C0EXAMPLE01",dispositions:[]},{thread:"echo:C0EXAMPLE02",dispositions:[]}],cost:$cost,started:100,ended:200,turns:2}' > "$CTX_DATA_DIR/agent-sessions/$CTX_EXECUTION.r1w1.result.json"
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/note" ];then printf '%s\n' '{"notes":[{"thread":"echo:C0EXAMPLE01","record":"decisions/other.md","pointer":"echo:C0EXAMPLE09/x","change":"update"}]}' > "$CTX_DATA_DIR/agent-sessions/trial-B.r1x.round.json";fi
"#;
    #[test]
    fn thread_trial_reads_real_resolve_results_without_parsing_source_text() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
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
    fn thread_trial_runs_three_replays_and_counts_the_last_runs_commits() -> Result<()> {
        for (changed, n) in [(false, 0), (true, 1)] {
            let rig = Rig::new()?;
            let out = rig.run(changed, false)?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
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
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout)?;
        let mut cursor = 0;
        for name in [
            "summary.json",
            "projection.json",
            "records.tsv",
            "report-A.tsv",
            "report-B.tsv",
        ] {
            let begin = format!("thread-trial: begin {name}\n");
            let end = format!("thread-trial: end {name}\n");
            let rest = text.get(cursor..).context("remaining output")?;
            let pos = rest.find(&begin).context("begin")? + cursor + begin.len();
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
    fn thread_trial_marks_whether_a_change_cites_its_own_thread() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let records = std::fs::read_to_string(rig.root.join("out/records.tsv"))?;
        assert!(
            records
                .lines()
                .any(|l| l.starts_with("decisions/example.md\t") && l.ends_with("\ty")),
            "{records}"
        );
        assert!(
            records
                .lines()
                .any(|l| l.starts_with("decisions/other.md\t") && l.ends_with("\tn")),
            "{records}"
        );
        Ok(())
    }
    #[test]
    fn thread_trial_runs_the_s1_windows_ingest_first_over_the_settling_windows() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let runs = std::fs::read_to_string(rig.root.join("runs"))?;
        let first = runs.lines().next().context("W run")?;
        assert!(first.starts_with("trial-W|"), "{runs}");
        assert!(first.contains("|/home/ctx-agent-s1|"));
        assert!(first.contains(&rig.root.join("s1/runner").to_string_lossy().to_string()));
        assert!(
            std::fs::read_to_string(rig.root.join("out/records.tsv"))?.contains("status_after_W")
        );
        let rows = std::fs::read_to_string(rig.root.join("out/records.tsv"))?;
        assert!(
            rows.lines().any(|line| line
                .starts_with("decisions/example.md\topen\tdeferred\tanswered\tanswered\t")),
            "{rows}"
        );
        let stdout = String::from_utf8(out.stdout)?;
        assert!(
            stdout.find("thread-trial: W ").context("W summary")?
                < stdout.find("trial-runner: trial-A").context("A start")?
        );
        Ok(())
    }
    #[test]
    fn thread_trial_gives_the_replays_its_lease_bucket() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, true)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let runs = std::fs::read_to_string(rig.root.join("runs"))?;
        for run in ["A", "B", "C"] {
            assert!(
                runs.contains(&format!("trial-{run}|example-trial-lease|")),
                "{runs}"
            );
        }
        Ok(())
    }
    #[test]
    fn thread_trial_projects_cost_per_day_and_drain_from_the_windows() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let p = rig.json("projection.json")?;
        assert_eq!(p.get("cost_per_thread"), Some(&json!(0.5)));
        assert_eq!(p.get("cost_per_day"), Some(&json!(1.5)));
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
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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
    /// no model run; with valid ids the windows control is the first run to start.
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
                assert!(runs.starts_with("trial-W|"), "{runs}");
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
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            rig.json("projection.json")?.get("backlog_pairs"),
            Some(&json!(4))
        );
        Ok(())
    }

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
        assert!(String::from_utf8_lossy(&out.stderr).contains("echo:C0EXAMPLE01"));
        assert!(rig
            .json("summary.json")?
            .pointer("/runs/A/cost")
            .is_some_and(Value::is_null));
        assert!(rig
            .json("projection.json")?
            .get("cost_per_day")
            .is_some_and(Value::is_null));
        Ok(())
    }

    #[test]
    fn thread_trial_recognizes_a_citation_added_by_a_cross_thread_note() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("note"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = std::fs::read_to_string(rig.root.join("out/records.tsv"))?;
        assert!(
            rows.lines()
                .find(|line| line.starts_with("decisions/other.md\t"))
                .is_some_and(|line| line.ends_with("\ty")),
            "{rows}"
        );
        Ok(())
    }
    #[test]
    fn thread_trial_still_attempts_b_and_c_when_a_has_no_session_result() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("no-results"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        let runs = std::fs::read_to_string(rig.root.join("runs"))?;
        for run in ["trial-A", "trial-B", "trial-C"] {
            assert!(runs.contains(run), "{runs}");
        }
        assert!(rig
            .json("summary.json")?
            .pointer("/runs/A/cost")
            .is_some_and(Value::is_null));
        Ok(())
    }
    #[test]
    fn thread_trial_does_not_report_success_when_the_windows_control_failed() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("fail-w"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/W/exit"),
            Some(&json!(1))
        );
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
            let out = rig.run(false, false)?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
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
}

#[test]
fn thread_report_does_not_read_another_execution_with_a_shared_prefix() -> Result<()> {
    let dir = scratch("thread-report-prefix")?;
    std::fs::write(
        dir.join("trial-A.r1w1.result.json"),
        serde_json::to_vec(
            &json!({"session":"trial-A.r1w1","threads":["A"],"cost":1,"started":100,"ended":101,"turns":1}),
        )?,
    )?;
    std::fs::write(
        dir.join("trial-AB.r1w1.result.json"),
        serde_json::to_vec(
            &json!({"session":"trial-AB.r1w1","threads":["wrong"],"cost":null,"started":100,"ended":101,"turns":1}),
        )?,
    )?;
    let out = report(&dir)?;
    remove_scratch(&dir)?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8(out.stdout)?.contains("wrong"));
    Ok(())
}

#[test]
fn thread_report_accepts_a_real_zero_cost_without_treating_missing_cost_as_zero() -> Result<()> {
    let dir = scratch("thread-report-zero-cost")?;
    std::fs::write(
        dir.join("trial-A.r1w1.result.json"),
        serde_json::to_vec(
            &json!({"session":"trial-A.r1w1","threads":["A"],"cost":0,"started":100,"ended":101,"turns":1}),
        )?,
    )?;
    let out = report(&dir)?;
    remove_scratch(&dir)?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    assert_eq!(
        text.lines()
            .nth(1)
            .context("A row")?
            .split('\t')
            .nth(3)
            .context("A cost")?
            .parse::<f64>()?,
        0.0
    );
    Ok(())
}

#[test]
fn thread_report_reads_large_runner_results_with_each_childs_end_time_and_complete_cost_only(
) -> Result<()> {
    use super::thread_fixtures::Harness;
    for missing in [true, false] {
        let h = Harness::new("thread-report-runner-results")?;
        for (worker, threads, costs, ended) in [
            (
                "w1",
                vec!["A"],
                vec![Some(0.125), if missing { None } else { Some(0.375) }],
                160,
            ),
            ("w2", vec!["B", "C"], vec![Some(0.25), Some(0.75)], 200),
        ] {
            let session = format!("trial-A.r1{worker}");
            std::fs::create_dir(h.root.join(&session))?;
            h.put(&format!("{session}/.started"), &json!(true))?;
            let touched = Command::new("touch")
                .args(["-d", "@100"])
                .arg(h.root.join(format!("{session}/.started")))
                .status()?;
            ensure!(touched.success(), "could not set fixture start time");
            h.put(&format!("{session}.ended"), &json!(ended))?;
            h.put("assignment",&json!({"threads":threads.iter().map(|key|json!({"thread_key":key})).collect::<Vec<_>>()}))?;
            let proofs = (0..5000)
                .map(|n| format!("echo:C0EXAMPLE01/{n:020}"))
                .collect::<Vec<_>>();
            h.put("result",&json!({"done":threads.iter().map(|key|json!({"thread":key,"dispositions":[{"record":"decisions/x.md","pointers":proofs}]})).collect::<Vec<_>>(),"notes":[]}))?;
            assert!(std::fs::metadata(h.root.join("result"))?.len() > 128 * 1024);
            let events=costs.into_iter().map(|cost|json!({"type":"message_end","message":{"role":"assistant","content":[],"usage":cost.map(|n|json!({"cost":{"total":n}}))}}).to_string()).collect::<Vec<_>>().join("\n");
            std::fs::write(
                h.root.join(format!("{session}.events.json")),
                format!("{events}\n"),
            )?;
            let out=h.run(&format!("ctx_session={session}; write_session_result \"$TEST_ROOT/{session}\" worker 0 \"$(thread_session_fields \"$TEST_ROOT/assignment\" \"$(cat \"$TEST_ROOT/result\")\")\""))?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let out = report(&h.root)?;
        if missing {
            assert_eq!(out.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&out.stderr).contains("no cost for thread A"));
        } else {
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let rows = String::from_utf8(out.stdout)?;
            assert!(
                rows.contains("A\ttrial-A.r1w1\twritten\t0.5\t60\t2\n"),
                "{rows}"
            );
            assert!(
                rows.contains("B\ttrial-A.r1w2\twritten\t0.5\t50\t1\n"),
                "{rows}"
            );
            assert!(
                rows.contains("C\ttrial-A.r1w2\twritten\t0.5\t50\t1\n"),
                "{rows}"
            );
            assert!(rows.contains("total\t\t\t1.5\t160\t4\n"), "{rows}");
        }
    }
    Ok(())
}
