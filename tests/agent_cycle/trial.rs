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
    use crate::filesystem::{make_runner_root, AgentUser};
    use crate::fixtures::{
        install_runner, remove_scratch, repo, runner, scratch, write_executable, EXAMPLE_MODEL,
    };
    use anyhow::{ensure, Context as _, Result};
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};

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
            std::fs::write(
                root.join("settling.txt"),
                "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE01/reply\n",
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
            Ok(Self { root })
        }
        /// The trial over this rig: `commit_c` makes run C commit, and `lease` passes a lease
        /// bucket and the principal its servers admit. `TEST_UMASK`, when a test sets it, is the
        /// umask the trial starts with.
        fn command(&self, commit_c: bool, lease: bool) -> Result<Command> {
            self.command_with_control(commit_c, lease, true)
        }
        fn command_with_control(
            &self,
            commit_c: bool,
            lease: bool,
            control: bool,
        ) -> Result<Command> {
            self.command_for(
                &repo().join("runner/thread-trial.sh"),
                commit_c,
                lease,
                control,
            )
        }
        /// The trial at `script`, a copy installed elsewhere, over this rig.
        fn command_for(
            &self,
            script: &Path,
            commit_c: bool,
            lease: bool,
            control: bool,
        ) -> Result<Command> {
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                "[ -z \"${TEST_UMASK-}\" ] || umask \"$TEST_UMASK\"; exec sh \"$@\"",
                "sh",
            ])
            .arg(script)
            .arg("--tree-remote")
            .arg(self.root.join("base"))
            .arg("--data")
            .arg(self.root.join("data"))
            .arg("--threads")
            .arg(self.root.join("threads.txt"))
            .arg("--records")
            .arg(self.root.join("records.txt"))
            .arg("--c3-settling")
            .arg(self.root.join("settling.txt"))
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
            .env_remove("CTX_IMPERSONATE_SA")
            .env_remove("TEST_BUILD_SECONDS")
            .env_remove("TEST_UMASK");
            if control {
                cmd.arg("--c3-records").arg(self.root.join("records.txt"));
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
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = remove_scratch(&self.root);
        }
    }
    /// The `ctx` the trial and its runners call. `serve` notes in `server-starts` whether its
    /// state directory held anything, and binds (writes `server-<port>`) once its index is built:
    /// at once, or, over the whole share with no index in its state directory, after
    /// `TEST_BUILD_SECONDS`, as the real server builds its index before it binds. It binds
    /// earlier only at its `--index-wait` (90 seconds unless named), and a thread read before the
    /// build ends then fails, as the real client gives up a request after 120 seconds. `thread`
    /// refuses a pointer that names `refused`, as the real one refuses an unregistered pointer.
    const CTX: &str = r#"#!/bin/sh
set -eu
memory=
if [ "${1-}" = --memory ]; then memory="$2";shift 2;fi
[ "${1-}" != --json ] || shift
case "$1" in
lease) while [ "$1" != -- ]; do shift; done; shift; exec "$@" ;;
rules) git clone -q "$CTX_MEMORY_REMOTE" "$memory";echo '{"data":{}}' ;;
serve)
 case "$*" in *8182*) slot=8182;;*) slot=8181;;esac
 if [ -n "$(ls -A "$CTX_STATE_DIR" 2>/dev/null)" ]; then echo "$slot kept" >> "$TEST_ROOT/server-starts"; else echo "$slot empty" >> "$TEST_ROOT/server-starts"; fi
 rm -f "$TEST_ROOT/server-$slot.pid" "$TEST_ROOT/server-$slot"
 wait=90 previous=
 for arg in "$@"; do [ "$previous" != --index-wait ] || wait="$arg"; previous="$arg"; done
 build=0
 if [ "${CTX_DATA_DIR##*/}" = trial-data ] && [ ! -e "$CTX_STATE_DIR/built" ]; then build="${TEST_BUILD_SECONDS:-0}"; fi
 if [ "$wait" -lt "$build" ]; then sleep "$wait"; : > "$TEST_ROOT/index-building-$slot"; else sleep "$build"; fi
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
 echo '{"data":{"client":1,"server":1}}' ;;
marker) echo '{"data":{"marker":{"version":1,"window":"20261127T010000Z-0000"}}}' ;;
thread)
 server="${CTX_SERVER-}"
 if [ -n "$server" ] && [ -e "$TEST_ROOT/index-building-${server##*:}" ]; then echo 'ctx: the server did not answer within 120s' >&2; exit 1; fi
 case "$*" in
 *--record*)
  # A test names more thread keys of a record in record-keys, one "<record> <key>" a line.
  eval "last=\${$#}"
  keys='["echo:C0EXAMPLE01"]'
  if [ -f "$TEST_ROOT/record-keys" ]; then
   keys=$(jq -Rnc --arg record "$last" '["echo:C0EXAMPLE01"] + [inputs|split(" ")|select(.[0]==$record)|.[1]]' < "$TEST_ROOT/record-keys")
  fi ;;
 *refused*) echo '{"version":1,"command":"thread","error":{"message":"invalid or unregistered pointer"}}'; exit 1 ;;
 *) eval "last=\${$#}"; keys="$(jq -nc --arg key "${last%%/*}" '[$key]')" ;;
 esac
 count=2; [ ! -f "$TEST_ROOT/no-eligible" ] || count=0
 jq -nc --argjson keys "$keys" --argjson count "$count" '{data:{threads:[$keys[]|{thread_key:.,records:[],stored_messages:$count}]}}' ;;
record)
 if [ -f "$TEST_ROOT/hold-records" ] && grep -qs '^trial-C' "$TEST_ROOT/replays"; then : > "$TEST_ROOT/records-started"; sleep 5; fi
 path="$3"
 text=$(git -C "$memory" show "HEAD:$path")
 status=$(printf '%s\n' "$text" | jq -Rsr 'split("\n")|map(select(startswith("status: ")))|first|sub("status: ";"")')
 kind=$(printf '%s\n' "$text" | jq -Rsr 'split("\n")|map(select(startswith("type: ")))|first|sub("type: ";"")')
 pointer=$(printf '%s\n' "$text" | jq -Rsr 'split("\n")|map(select(startswith("source: ")))|first|sub("source: ";"")')
 cites=$(printf '%s\n' "$text" | grep -oE '(echo|github):[A-Za-z0-9._/@#-]*' | jq -Rsc 'split("\n")|map(select(length>0))|unique')
 jq -nc --arg status "$status" --arg kind "$kind" --arg pointer "$pointer" --argjson cites "$cites" '{data:{frontmatter:{type:$kind,status:$status,source:$pointer},cites:$cites}}' ;;
resolve)
 shift
 if [ -f "$TEST_ROOT/omit-newest" ]; then
  case "$*" in
   *--newest*) jq -nc '{data:{results:[{text:"Old",records:[{pointer:"echo:C0EXAMPLE01/old",ts:"2026-11-27T00:00:00Z"}]}]}}'; exit 0 ;;
  esac
 fi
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
    const RUNNER: &str = r#"#!/bin/sh
set -eu
echo "$CTX_EXECUTION|${CTX_LEASE_BUCKET-}|$HOME|${CTX_RUNNER_ROOT-}|$CTX_DATA_DIR|$*" >> "$TEST_ROOT/runs"
printf '%s' "${CTX_REVIEW_CLOSED_PATHS-}" > "$TEST_ROOT/closed-$CTX_EXECUTION-${CLOUD_RUN_TASK_ATTEMPT:-0}"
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
 [ ! -f "$TEST_ROOT/fail-w" ] || exit 1
 exit 0
fi
run_name="$CTX_EXECUTION"
[ "${CLOUD_RUN_TASK_ATTEMPT:-0}" = 0 ] || run_name="$CTX_EXECUTION.a$CLOUD_RUN_TASK_ATTEMPT"
find "$CTX_DATA_DIR/agent-sessions" -mindepth 1 -maxdepth 1 -type d -printf '%f\n' | sort > "$TEST_ROOT/held-$run_name"
# The review verb, which the trial calls after a run's last batch while reviews wait: it notes the
# call, and empties the waiting reviews from the call that drain-empties-at names on.
if [ "${1-}" = review ]; then
 echo "$run_name" >> "$TEST_ROOT/review-calls"
 calls=$(grep -c "^$CTX_EXECUTION" "$TEST_ROOT/review-calls")
 if [ -f "$TEST_ROOT/drain-empties-at" ] && [ "$calls" -ge "$(cat "$TEST_ROOT/drain-empties-at")" ]; then
  jq -c '.reviews = []' "$CTX_DATA_DIR/agent-sessions/thread-state.json" > "$CTX_DATA_DIR/agent-sessions/thread-state.json.new"
  mv "$CTX_DATA_DIR/agent-sessions/thread-state.json.new" "$CTX_DATA_DIR/agent-sessions/thread-state.json"
 fi
 # A review session of the drain call, sealed as the runner leaves one.
 if [ -f "$TEST_ROOT/drain-session" ]; then
  mkdir -p "$CTX_DATA_DIR/agent-sessions/$run_name.r1v1"
  echo '{"type":"message_end","message":{"role":"assistant","content":[]}}' > "$CTX_DATA_DIR/agent-sessions/$run_name.r1v1/events.jsonl"
  jq -nc --arg session "$run_name.r1v1" '{session:$session,kind:"review",threads:["echo:C0EXAMPLE01"],done:[],worker:"trial-B.r1w1",records:[],verdicts:[],missing:[],cost:0.5,started:300,ended:360,status:0,turns:1}' > "$CTX_DATA_DIR/agent-sessions/$run_name.r1v1.result.json"
 fi
 exit 0
fi
if [ "$CTX_EXECUTION" = trial-A ] && [ "${CLOUD_RUN_TASK_ATTEMPT:-0}" = 0 ]; then
 s=${CTX_DATA_DIR%/runner-data}
 for path in state-W served-W w-data/agent-sessions w-tree.git; do
  if [ -e "$s/$path" ]; then state=present; else state=absent; fi
  echo "$path $state"
 done > "$TEST_ROOT/w-paths-at-a"
if [ -f "$TEST_ROOT/live-capture" ]; then
 mkdir -p "$CTX_DATA_DIR/agent-sessions/unsealed"
 chmod 0777 "$CTX_DATA_DIR/agent-sessions/unsealed"
 printf 'unsealed' > "$CTX_DATA_DIR/agent-sessions/unsealed/events.jsonl"
fi
# Directories that are no sealed session with only compressed events: one still open to others,
# one with a capture beside it, one sealed with an event file the compression kept beside its
# `.gz`, and one sealed with no event file at all. None may leave the scratch.
if [ -f "$TEST_ROOT/odd-sessions" ]; then
 for odd in unsealed-gz beside-gz both-gz; do
  mkdir -p "$CTX_DATA_DIR/agent-sessions/$odd"
  printf '{}\n' | gzip -c > "$CTX_DATA_DIR/agent-sessions/$odd/events.jsonl.gz"
 done
 chmod 0777 "$CTX_DATA_DIR/agent-sessions/unsealed-gz"
 printf 'live capture' > "$CTX_DATA_DIR/agent-sessions/beside-gz.events.json"
 printf '{}\n' > "$CTX_DATA_DIR/agent-sessions/both-gz/events.jsonl"
 mkdir -p "$CTX_DATA_DIR/agent-sessions/no-events"
fi
# A worker's assignment beside its directory, which a review of its records that still waits reads
# in a later call to build its inputs (runner/lib/review.sh, review_inputs).
if [ -f "$TEST_ROOT/waiting-review" ]; then
 printf '%s\n' '{"replay":true,"threads":[{"thread_key":"echo:C0EXAMPLE01","stored_messages":2,"records":["decisions/example.md"]}]}' > "$CTX_DATA_DIR/agent-sessions/trial-A.r1w1.threads.json"
fi
fi
if [ "$CTX_EXECUTION" = trial-A ] && [ "${CLOUD_RUN_TASK_ATTEMPT:-0}" = 1 ]; then
 first="$CTX_DATA_DIR/agent-sessions/trial-A.r1w1"
 [ -d "$first" ] || first="$TEST_ROOT/out/sessions/trial-A.r1w1"
 if [ -f "$first/events.jsonl.gz" ] && [ ! -e "$first/events.jsonl" ]; then
  echo compressed > "$TEST_ROOT/batch-observation"
 else
  echo uncompressed > "$TEST_ROOT/batch-observation"
 fi
 if [ -f "$TEST_ROOT/waiting-review" ]; then
  jq -c --argjson threads '["echo:C0EXAMPLE01"]' \
   '{replay:(.replay//false),threads:[.threads[] | select(.thread_key | IN($threads[])) | {thread_key,stored_messages}]}' \
   "$CTX_DATA_DIR/agent-sessions/trial-A.r1w1.threads.json" > "$TEST_ROOT/review-inputs" 2>/dev/null ||
   echo 'no assignment' > "$TEST_ROOT/review-inputs"
 fi
fi
echo "$run_name $(tr '\n' ' ' < "$2")" >> "$TEST_ROOT/replays"
[ ! -e "$CTX_DATA_DIR/agent-sessions/thread-state.json" ] || echo "$run_name" >> "$TEST_ROOT/inherited-state"
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/hold-b" ]; then : > "$TEST_ROOT/b-started"; { held=0; while [ ! -e "$TEST_ROOT/release-b" ] && [ "$held" -lt 6000 ]; do sleep 0.1; held=$((held + 1)); done; } > /dev/null 2>&1; : > "$TEST_ROOT/b-ended"; fi
remote=$(cat "$TEST_ROOT/server-8181")
clone="$TEST_ROOT/work-$run_name"
git clone -q "$remote" "$clone"
git -C "$clone" config user.email example-person@example.org
git -C "$clone" config user.name 'Example Person'
changed=false
if [ "$CTX_EXECUTION" != trial-C ] || [ "$TEST_COMMIT_C" = 1 ]; then
 for name in example other; do
  [ "$name" != other ] || [ "$CTX_EXECUTION" != trial-C ] || [ ! -f "$TEST_ROOT/no-events" ] || continue
  if [ "$name" = other ] && [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/remove-b" ]; then
   rm "$clone/decisions/other.md"; continue
  fi
  case "$name" in other) source=echo:C0EXAMPLE09/x;;*) source=echo:C0EXAMPLE01/reply;;esac
  if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/b-$name" ]; then
   cp "$TEST_ROOT/b-$name" "$clone/decisions/$name.md"
  else
   printf '%s\n' --- 'type: question' 'status: answered' "source: $source" --- '# new reply' "$CTX_EXECUTION" > "$clone/decisions/$name.md"
  fi
 done
 git -C "$clone" add -A
 if ! git -C "$clone" diff --cached --quiet; then
  changed=true
  trailer="$run_name.r1w1"
  if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/gate-session" ]; then trailer="$run_name.r1g"; fi
  if [ "$CTX_EXECUTION" = trial-C ] && [ -f "$TEST_ROOT/foreign-trailer" ]; then trailer="$(cat "$TEST_ROOT/foreign-trailer")"; fi
  git -C "$clone" commit -qm "$run_name" -m "Session: $trailer"
  git -C "$clone" push -q origin main
 fi
fi
mkdir -p "$CTX_DATA_DIR/agent-sessions"
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/review-session" ]; then
 # One review session of B's worker: one record confirmed, one changed, one review still waiting.
 echo '{"version":1,"handled":{},"failed":{},"notes":[],"reviews":[{"record":"decisions/other.md","worker":"trial-B.r1w1","threads":["echo:C0EXAMPLE01"],"attempts":0}]}' > "$CTX_DATA_DIR/agent-sessions/thread-state.json"
 # With cited-evidence, the changed verdict's evidence is what B's other.md cites at B's head.
 other_evidence=echo:C0EXAMPLE01/reply
 [ ! -f "$TEST_ROOT/cited-evidence" ] || other_evidence=echo:C0EXAMPLE09/x
 # review-interval: a JSON object that replaces the result's started and ended (seconds).
 interval='{"started":100,"ended":220}'; [ ! -f "$TEST_ROOT/review-interval" ] || interval=$(cat "$TEST_ROOT/review-interval")
 jq -nc --arg other "$other_evidence" --argjson interval "$interval" '{session:"trial-B.r1v1",kind:"review",threads:["echo:C0EXAMPLE01"],done:[],worker:"trial-B.r1w1",records:["decisions/example.md","decisions/other.md"],
  verdicts:[{record:"decisions/example.md",verdict:"confirmed",reason:"current",evidence:["echo:C0EXAMPLE01/reply"]},
   {record:"decisions/other.md",verdict:"changed",reason:"settled",evidence:[$other]}],
  missing:[],cost:1.25,status:0,turns:2} + $interval' > "$CTX_DATA_DIR/agent-sessions/trial-B.r1v1.result.json"
 # review-unread: the review session's events cannot be read: `missing`, no directory at all;
 # `beside`, its capture left beside an unsealed directory, as a failed seal leaves it.
 review_dir="$CTX_DATA_DIR/agent-sessions/trial-B.r1v1" review_events="$CTX_DATA_DIR/agent-sessions/trial-B.r1v1/events.jsonl"
 unread=; [ ! -f "$TEST_ROOT/review-unread" ] || unread=$(cat "$TEST_ROOT/review-unread")
 [ "$unread" = missing ] || mkdir -p "$review_dir"
 if [ "$unread" = beside ]; then chmod 0777 "$review_dir"; review_events="$review_dir.events.json"; fi
 if [ "$unread" = missing ]; then
  :
 elif [ -f "$TEST_ROOT/review-events" ]; then
  cp "$TEST_ROOT/review-events" "$review_events"
 else
  echo '{"type":"message_end","message":{"role":"assistant","content":[]}}' > "$review_events"
 fi
 isolation=passed; [ ! -f "$TEST_ROOT/isolation-failed" ] || isolation=failed
 echo '{"demand_records":2,"demand_sessions":1,"waves":1,"sessions_run":1,"wave_minutes":[15],"reviewed":2,"waiting_after":1,"rate_limited":0,"outside_puts":0,"isolation":"'"$isolation"'"}' > "$CTX_DATA_DIR/agent-sessions/trial-B.r1.review-round.json"
 echo '[{"thread":"echo:C0EXAMPLE01","record":"decisions/example.md","pointer":"echo:C0EXAMPLE01/reply","change":"settle","ack":"applied","session":"trial-B.r1x"},{"thread":"echo:C0EXAMPLE01","record":"decisions/other.md","pointer":"echo:C0EXAMPLE01/reply","for":"echo:C0EXAMPLE01/old","change":"update","ack":"declined","reason":"context-only","session":"trial-B.r1x"}]' > "$CTX_DATA_DIR/agent-sessions/trial-B.r1.notes.json"
else
 echo '{"version":1,"handled":{},"failed":{},"notes":[]}' > "$CTX_DATA_DIR/agent-sessions/thread-state.json"
fi
if [ "$CTX_EXECUTION" = trial-A ] && [ -f "$TEST_ROOT/cross-cost" ]; then jq -nc '{session:"trial-A.r1x",kind:"cross",threads:["echo:C0EXAMPLE01"],done:[],cost:3,started:100,ended:200,turns:1}' > "$CTX_DATA_DIR/agent-sessions/trial-A.r1x.result.json"; fi
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/cross-cost" ]; then jq -nc '{session:"trial-B.r1x",kind:"cross",threads:["echo:C0EXAMPLE01"],done:[],cost:2,started:100,ended:200,turns:1}' > "$CTX_DATA_DIR/agent-sessions/trial-B.r1x.result.json"; fi
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/gate-session" ]; then
 jq -nc '{session:"trial-B.r1g",kind:"cross",threads:["echo:C0EXAMPLE01"],done:[],cost:2,started:100,ended:200,turns:1}' > "$CTX_DATA_DIR/agent-sessions/trial-B.r1g.result.json"
 mkdir -p "$CTX_DATA_DIR/agent-sessions/trial-B.r1g"
 jq -nc '{type:"tool_execution_end",toolName:"ctx_record_put",isError:false,result:{details:{changes:[{path:"decisions/example.md",changed:true},{path:"decisions/other.md",changed:true}]}}}' > "$CTX_DATA_DIR/agent-sessions/trial-B.r1g/events.jsonl"
fi
[ ! -f "$TEST_ROOT/no-results" ] || exit 0
[ ! -f "$TEST_ROOT/no-result-$run_name" ] || exit 0
cost=1;[ ! -f "$TEST_ROOT/no-cost" ] || cost=null
threads="$(jq -Rsc 'split("\n")|map(select(length>0))' "$2")"
done_threads="$threads"
[ ! -f "$TEST_ROOT/undone-$CTX_EXECUTION" ] || done_threads="$(printf '%s' "$threads" | jq -c --rawfile undone "$TEST_ROOT/undone-$CTX_EXECUTION" 'map(select(. != ($undone | rtrimstr("\n"))))')"
jq -nc --argjson cost "$cost" --argjson threads "$threads" --argjson done_threads "$done_threads" --arg session "$run_name.r1w1" '{session:$session,kind:"worker",threads:$threads,done:[$done_threads[]|{thread:.,dispositions:[]}],cost:$cost,started:100,ended:200,turns:2}' > "$CTX_DATA_DIR/agent-sessions/$run_name.r1w1.result.json"
session="$run_name.r1w1"
# A worker whose directory holds no events: its capture could not be sealed into it.
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/eventless-worker" ]; then
 mkdir -p "$CTX_DATA_DIR/agent-sessions/trial-B.r2w1"
 jq -nc --argjson threads "$threads" '{session:"trial-B.r2w1",kind:"worker",threads:$threads,done:[],cost:0,started:100,ended:200,turns:0}' > "$CTX_DATA_DIR/agent-sessions/trial-B.r2w1.result.json"
fi
if [ -f "$TEST_ROOT/collision" ]; then
 mkdir -p "$CTX_DATA_DIR/agent-sessions/$session"
 printf 'existing gzip' > "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl.gz"
fi
if [ -f "$TEST_ROOT/live-capture" ]; then
 printf 'live capture' > "$CTX_DATA_DIR/agent-sessions/$session-live.events.json"
fi
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/beside-capture" ]; then
 printf 'live capture' > "$CTX_DATA_DIR/agent-sessions/$session.events.json"
fi
mkdir -p "$CTX_DATA_DIR/agent-sessions/$session"
if [ "$CTX_EXECUTION" != trial-C ] || [ ! -f "$TEST_ROOT/no-events" ]; then
 changes='[{"path":"decisions/example.md","changed":false}]'
 [ ! -f "$TEST_ROOT/kept" ] || changes='[{"path":"decisions/example.md","changed":false,"kept":["equivalent"]}]'
 if [ "$changed" = true ]; then
  changes='[{"path":"decisions/example.md","changed":true},{"path":"decisions/other.md","changed":true}]'
  if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/remove-b" ]; then
   changes='[{"path":"decisions/example.md","changed":true}]'
  fi
 fi
 jq -nc --argjson changes "$changes" '{type:"tool_execution_end",toolName:"ctx_record_put",isError:false,result:{details:{changes:$changes}}}' > "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl"
 [ ! -f "$TEST_ROOT/prompt" ] || jq -nc --rawfile text "$TEST_ROOT/prompt" '{type:"message_end",message:{role:"user",content:[{type:"text",text:$text}]}}' >> "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl"
 if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/remove-b" ] && [ ! -f "$TEST_ROOT/no-rm-event" ]; then
  jq -nc '{type:"tool_execution_start",toolName:"ctx_record_rm",toolCallId:"remove-1",args:{path:"decisions/other.md"}},{type:"tool_execution_end",toolName:"ctx_record_rm",toolCallId:"remove-1",isError:false,result:{details:{}}}' >> "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl"
 fi
 reviews=''; [ ! -f "$TEST_ROOT/reviews" ] || reviews=$(cat "$TEST_ROOT/reviews")
 jq -nc --arg text "$reviews" '{type:"message_end",message:{role:"assistant",content:[{type:"text",text:$text}]}}' >> "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl"
 [ ! -f "$TEST_ROOT/read-events-$CTX_EXECUTION" ] || cat "$TEST_ROOT/read-events-$CTX_EXECUTION" >> "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl"
 [ ! -f "$TEST_ROOT/worker-events-$CTX_EXECUTION" ] || cat "$TEST_ROOT/worker-events-$CTX_EXECUTION" >> "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl"
 if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/two-attempts" ]; then
  cp "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl" "$CTX_DATA_DIR/agent-sessions/$session/events.retry.jsonl"
 fi
 if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/distinct-attempts" ]; then
  cp "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl" "$CTX_DATA_DIR/agent-sessions/$session/events.1.jsonl"
  jq -nc '{type:"tool_execution_end",toolName:"ctx_record_put",isError:false,result:{details:{changes:[{path:"decisions/example.md",changed:false}]}}}' > "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl"
 if [ -f "$TEST_ROOT/numbered-collision" ]; then
  gzip -c "$CTX_DATA_DIR/agent-sessions/$session/events.1.jsonl" > "$CTX_DATA_DIR/agent-sessions/$session/events.1.jsonl.gz"
 fi
 if [ -f "$TEST_ROOT/no-final-newline" ]; then
  truncate -s -1 "$CTX_DATA_DIR/agent-sessions/$session/events.jsonl"
  truncate -s -1 "$CTX_DATA_DIR/agent-sessions/$session/events.1.jsonl"
 fi
 fi
fi
if [ -d "$CTX_DATA_DIR/agent-sessions/$session" ]; then
 mkdir -p "$TEST_ROOT/original/$session"
 cp "$CTX_DATA_DIR/agent-sessions/$session"/events*.jsonl "$TEST_ROOT/original/$session/" 2>/dev/null || :
fi
# The run's other sessions: read-events-<execution>.<suffix> makes the session <run>.r1<suffix>
# with those events, a review for a `v` suffix and a cross session for any other, as the runner
# names and marks them, its runner data directory written @CTX_DATA_DIR@ in them.
# read-inputs-<execution>.<suffix> becomes its inputs, <session>.inputs, as review.sh writes
# them. no-result-<suffix> leaves it with no result file.
for extra_events in "$TEST_ROOT/read-events-$CTX_EXECUTION".*; do
 [ -f "$extra_events" ] || continue
 extra_suffix="${extra_events##*.}"
 extra_session="$run_name.r1$extra_suffix"
 mkdir -p "$CTX_DATA_DIR/agent-sessions/$extra_session"
 sed "s#@CTX_DATA_DIR@#$CTX_DATA_DIR#g" "$extra_events" > "$CTX_DATA_DIR/agent-sessions/$extra_session/events.jsonl"
 [ ! -d "$TEST_ROOT/read-inputs-$CTX_EXECUTION.$extra_suffix" ] ||
  cp -R "$TEST_ROOT/read-inputs-$CTX_EXECUTION.$extra_suffix" "$CTX_DATA_DIR/agent-sessions/$extra_session.inputs"
 case "$extra_suffix" in v*) extra_kind=review ;; *) extra_kind=cross ;; esac
 [ -f "$TEST_ROOT/no-result-$extra_suffix" ] ||
  jq -nc --arg session "$extra_session" --arg kind "$extra_kind" '{session:$session,kind:$kind,threads:[],done:[],cost:0,started:100,ended:200,turns:1}' > "$CTX_DATA_DIR/agent-sessions/$extra_session.result.json"
done
if [ "$CTX_EXECUTION" = trial-B ] && [ -f "$TEST_ROOT/no-result-b" ]; then rm -f "$CTX_DATA_DIR/agent-sessions/$session.result.json"; fi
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

    /// A stop signal while a run works, such as Cloud Run's at the task timeout, reaches the trial
    /// at once and not after the runner it waits on, and the trial prints what it has: run A's
    /// report and a summary of the runs so far. Run B is held until the test releases it, so a
    /// trial that waited for its runner would stall, and fail the wait.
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
        for name in ["report-A.tsv", "summary.json"] {
            ensure!(
                printed.contains(&format!("thread-trial: end {name}\n")),
                "the stopped trial printed no {name}: {printed}"
            );
        }
        Ok(())
    }

    /// Each run starts with an empty thread state, so no note another run's cross-thread step
    /// left unapplied is applied in it.
    #[test]
    fn thread_trial_starts_each_run_with_an_empty_thread_state() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let inherited =
            std::fs::read_to_string(rig.root.join("inherited-state")).unwrap_or_default();
        assert_eq!(
            inherited, "",
            "runs that started with another run's thread state"
        );
        Ok(())
    }

    /// The summary reports a run's worker cost and its cross-thread cost apart, and the cost per
    /// thread is the worker sessions' alone: a cross-thread session runs once a call, whatever
    /// the number of threads, so it says nothing about a thread's cost.
    #[test]
    fn thread_trial_reports_worker_and_cross_thread_cost_apart() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("cross-cost"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let summary = rig.json("summary.json")?;
        assert_eq!(summary.pointer("/runs/A/worker_cost"), Some(&json!(1)));
        assert_eq!(summary.pointer("/runs/A/cross_cost"), Some(&json!(3)));
        assert_eq!(
            rig.json("projection.json")?.get("cost_per_thread"),
            Some(&json!(0.5))
        );
        Ok(())
    }

    /// The projected daily cost counts the cross-thread step as the ingest runs it: run B, which
    /// runs with the ingest's settings, gives its cross-thread cost per thread (2 over its 2
    /// threads), summary.json names it, and it is added to run A's worker cost per thread (0.5)
    /// for each of the 3 threads a day.
    #[test]
    fn thread_trial_projects_daily_cost_with_run_bs_cross_thread_cost() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("cross-cost"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // jq writes 2 / 2 as the integer 1.
        assert_eq!(
            rig.json("summary.json")?.get("cross_cost_per_thread"),
            Some(&json!(1))
        );
        assert_eq!(
            rig.json("projection.json")?.get("cost_per_day"),
            Some(&json!(4.5))
        );
        Ok(())
    }

    #[test]
    fn thread_trial_does_not_print_partial_change_evidence_when_interrupted() -> Result<()> {
        let rig = Rig::new()?;
        write_executable(
            &rig.root.join("bin/jq"),
            r#"#!/bin/sh
case "$*" in *'puts:0,removals:0'*) : > "$TEST_ROOT/evidence-started"; sleep 3;; esac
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
        assert!(
            !printed.contains("thread-trial: begin changes.tsv"),
            "{printed}"
        );
        assert!(
            !printed.contains("thread-trial: begin commit-log.tsv"),
            "{printed}"
        );
        assert!(
            !printed.contains("thread-trial: begin reviews.tsv"),
            "{printed}"
        );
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
        ensure!(
            !rig.root.join("runs").exists() && !rig.root.join("server-8182").exists(),
            "run W started: {stderr}"
        );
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

    #[test]
    fn thread_trial_reads_an_ineligible_settling_pointer_as_a_cited_source() -> Result<()> {
        let rig = Rig::new()?;
        rule_github(&rig, true)?;
        std::fs::write(
            rig.root.join("settling.txt"),
            format!("decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\t{COMMIT}\n"),
        )?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?;
        let row = rows
            .lines()
            .find(|line| line.starts_with("decisions/other.md\t"))
            .context("settling row")?;
        let fields: Vec<_> = row.split('\t').collect();
        assert_eq!(fields.get(5), Some(&"n"));
        assert_eq!(fields.get(7..), Some(&["cited", "cited"][..]));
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
        ensure!(
            !rig.root.join("runs").exists() && !rig.root.join("server-8182").exists(),
            "run W started: {stderr}"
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
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(rig.root.join("out/summary.json").is_file());
        Ok(())
    }

    /// Every server starts from the share alone, server B as much as server A: with a state
    /// directory of its own, empty, so no record server A fetched live from a source, for the
    /// windows control or run A's sessions, reaches run B's index.
    #[test]
    fn thread_trial_starts_each_server_with_an_empty_state_directory() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let starts = std::fs::read_to_string(rig.root.join("server-starts"))?;
        assert_eq!(
            starts.lines().collect::<Vec<_>>(),
            ["8181 empty", "8182 empty", "8181 empty"],
            "server A, the windows control's server and server B, in order"
        );
        Ok(())
    }

    /// One replay call works its threads in rounds within the runner's 50-minute budget, and
    /// only its first round is sure to run, so a call gets no more threads than its four workers
    /// take in one round. Run A, one thread a session, replays six threads in calls of four and
    /// two, task attempts 0 and 1 of execution trial-A, and every thread has its cost; B and C,
    /// eight threads a session, replay them in one call.
    #[test]
    fn thread_trial_replays_a_run_in_calls_of_one_round_each() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("threads.txt"),
            (1..=6)
                .map(|n| format!("echo:C0EXAMPLE{n:02}/reply\n"))
                .collect::<Vec<_>>()
                .concat(),
        )?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let replays = std::fs::read_to_string(rig.root.join("replays"))?;
        let calls: Vec<(String, usize)> = replays
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                Some((fields.next()?.to_owned(), fields.count()))
            })
            .collect();
        assert_eq!(
            calls,
            [
                ("trial-A".to_owned(), 4),
                ("trial-A.a1".to_owned(), 2),
                ("trial-B".to_owned(), 6),
                ("trial-C".to_owned(), 6)
            ],
            "{replays}"
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/A/threads"),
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

    /// Every runner the trial starts gets past its own checks and starts its session as
    /// `ctx-agent`: the S1 release's windows-mode runner for run W, v0.4.5's run-cycle.sh with its
    /// policy and record tools as the trial image installs them, and this checkout's for the
    /// replays A, B and C, each with the key file it writes moved into the rig. The session's
    /// user is a real second user, so each check is the kernel's: v0.4.6 made its scratch with
    /// `mktemp -d`, root's and 0700, so every runner refused before its session. The trial starts
    /// with umask 077, so the directories it makes have the modes the runners need whatever the
    /// job's umask.
    ///
    /// The test makes and removes the system user `ctx-agent` and `/home/ctx-agent-s1`, so it
    /// runs as root only where `CI=true` or `CTX_TEST_THROWAWAY_MACHINE=1` says the machine is a
    /// throwaway one (`.github/workflows/ci.yml`).
    #[test]
    #[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
    fn thread_trial_starts_each_runners_session_as_root() -> Result<()> {
        let _user = AgentUser::make()?;
        let _home = S1Home::make()?;
        let rig = Rig::new()?;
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
        let opt = root.join("opt");
        std::fs::create_dir_all(&opt)?;
        std::fs::write(
            opt.join("models.yml"),
            runner("models.example.yml")?
                .replace("/run/ctx-agent/model-key", &key_file.display().to_string()),
        )?;
        std::fs::set_permissions(
            opt.join("models.yml"),
            std::fs::Permissions::from_mode(0o444),
        )?;
        std::fs::set_permissions(&opt, std::fs::Permissions::from_mode(0o555))?;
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
        let out = rig
            .command(false, false)?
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
            .env("ANTHROPIC_API_KEY", "not-a-key")
            .env("CTX_RUNNER_ROOT", root.join("runner"))
            .env_remove("CLOUD_RUN_EXECUTION")
            .env_remove("CLOUD_RUN_TASK_ATTEMPT")
            .env_remove("CLOUD_RUN_JOB")
            .env_remove("CTX_LEASE_BUCKET")
            .env_remove("CTX_RUN_CYCLE_LEASED")
            .output()?;
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let started = std::fs::read_to_string(root.join("agent-log/started")).unwrap_or_default();
        for run in ["trial-W ", "trial-A.", "trial-B.", "trial-C."] {
            ensure!(
                started
                    .lines()
                    .any(|line| line.starts_with(run) && line.ends_with(" ctx-agent")),
                "no session of {run} started as ctx-agent (started: {started:?}): {said}"
            );
        }
        ensure!(
            !said.contains("refusing to start the session"),
            "a runner refused its session: {said}"
        );
        Ok(())
    }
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
            "report-A.tsv",
            "report-B.tsv",
            "report-C.tsv",
            "changes.tsv",
            "commit-log.tsv",
            "reviews.tsv",
            "review-verdicts.tsv",
            "review-capacity.tsv",
            "notes.tsv",
            "summary.json",
            "records.tsv",
            "record-diffs.txt",
            "c3.tsv",
            "projection.json",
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
    fn thread_trial_reports_each_settling_pointers_state_before_any_run() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout)?;
        assert!(
            stdout
                .find("thread-trial: begin settling.tsv")
                .context("settling block")?
                < stdout.find("trial-runner: trial-W").context("W start")?
        );
        assert!(stdout.contains("decisions/example.md\techo:C0EXAMPLE01/reply\ty\t20261127T020000Z-0000\techo:C0EXAMPLE01\ty\ty\tnewest-200\tthread"));
        Ok(())
    }

    #[test]
    fn thread_trial_with_a_settling_map_alone_runs_no_windows_control() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.command_with_control(false, false, false)?.output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let runs = std::fs::read_to_string(rig.root.join("runs"))?;
        assert!(!runs.contains("trial-W|"), "{runs}");
        assert!(runs.contains("trial-A|"), "{runs}");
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
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?;
        assert!(rows.contains("none:not-stored"));
        assert!(rows.lines().any(|line| line
            .starts_with("decisions/other.md\techo:C0EXAMPLE01/reply\t")
            && line.ends_with("\tthread")));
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

    #[test]
    fn thread_trial_names_a_settling_message_beyond_the_read_limit() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("omit-newest"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stdout).contains("none:outside-read-limit"));
        assert!(!rig.root.join("runs").exists());
        Ok(())
    }

    #[test]
    fn thread_trial_gives_run_w_the_windows_holding_settling_pointers() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("settling.txt"), "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE02/reply\n")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let replays = std::fs::read_to_string(rig.root.join("replays"))?;
        for run in ["trial-A", "trial-B", "trial-C"] {
            assert!(
                replays
                    .lines()
                    .any(|line| line.starts_with(run) && line.contains("echo:C0EXAMPLE03")),
                "{replays}"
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
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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

    #[test]
    fn thread_trial_stops_w_after_two_cycles_without_progress() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("w-stuck"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("moved neither the marker nor the page")
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/W/cycles"),
            Some(&json!(2))
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/W/windows_left"),
            Some(&json!(1))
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
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let a = evidence_row(&rig, "records.tsv", "decisions/example.md\t")?;
        let b = evidence_row(&rig, "records.tsv", "decisions/other.md\t")?;
        assert_eq!(a.get(5).map(String::as_str), Some("y"));
        assert_eq!(b.get(5).map(String::as_str), Some("n"));
        Ok(())
    }

    #[test]
    fn thread_trial_marks_w_as_not_run_without_the_windows_control() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.command_with_control(false, false, false)?.output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let row = evidence_row(&rig, "records.tsv", "decisions/example.md\t")?;
        assert_eq!(row.get(2).map(String::as_str), Some("-"));
        assert_eq!(row.get(5).map(String::as_str), Some("-"));
        Ok(())
    }

    #[test]
    fn thread_trial_prints_each_records_w_b_and_c_diff() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = std::fs::read_to_string(rig.root.join("out/record-diffs.txt"))?;
        assert!(
            text.contains("=== decisions/example.md\n--- W base..W\n"),
            "{text}"
        );
        assert!(text.contains("+status: deferred"), "{text}");
        assert!(text.contains("--- C B..C\n(no change)"), "{text}");
        Ok(())
    }

    #[test]
    fn thread_trial_lists_each_put_with_its_changed_flag() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let row = evidence_row(&rig, "changes.tsv", "C\ttrial-C.r1w1\t")?;
        assert_eq!(
            row,
            [
                "C",
                "trial-C.r1w1",
                "worker",
                "1",
                "decisions/example.md",
                "false",
                "-"
            ]
        );
        let summary = rig.json("summary.json")?;
        assert_eq!(summary.pointer("/runs/C/changed_puts"), Some(&json!(0)));
        assert_eq!(
            summary.pointer("/runs/C/commits_unexplained"),
            Some(&json!(0))
        );
        assert_eq!(summary.get("second_run_commits"), Some(&json!(0)));
        Ok(())
    }

    #[test]
    fn a_gate_sessions_commit_is_explained_in_changes_tsv() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("gate-session"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let changes = std::fs::read_to_string(rig.root.join("out/changes.tsv"))?;
        assert!(
            changes.contains("B\ttrial-B.r1g\tcross\t1\tdecisions/example.md\ttrue"),
            "{changes}"
        );
        let summary = rig.json("summary.json")?;
        assert_eq!(
            summary.pointer("/runs/B/commits_unexplained"),
            Some(&json!(0))
        );
        assert_eq!(summary.pointer("/runs/B/cross_cost"), Some(&json!(2)));
        Ok(())
    }

    #[test]
    fn thread_trial_attributes_each_second_run_commit_to_its_session() -> Result<()> {
        let rig = Rig::new()?;
        let out = rig.run(true, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let summary = rig.json("summary.json")?;
        let writes = summary
            .get("second_run_writes")
            .and_then(Value::as_array)
            .context("writes")?;
        assert_eq!(writes.len(), 1);
        let write = writes.first().context("C commit")?;
        assert_eq!(write.get("session"), Some(&json!("trial-C.r1w1")));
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

    #[test]
    fn thread_trial_fails_when_a_commit_has_no_changed_put() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("no-events"), "")?;
        let out = rig.run(true, false)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains(
            "thread-trial: run C has 1 commit paths that no changed put or removal explains"
        ));
        assert_eq!(
            rig.json("summary.json")?
                .pointer("/runs/C/commits_unexplained"),
            Some(&json!(1))
        );
        Ok(())
    }

    fn put_reviews(rig: &Rig) -> Result<()> {
        std::fs::write(rig.root.join("reviews"), concat!(
            "record-review {\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/example.md\",\"verdict\":\"closed\",\"reason\":\"settled\",\"evidence\":[\"echo:C0EXAMPLE01/reply\"]}\n",
            "record-review {\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/other.md\",\"verdict\":\"unchanged\",\"reason\":\"current\",\"evidence\":[]}\n",
            "record-review {\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/other.md\",\"verdict\":\"maybe\",\"reason\":\"current\",\"evidence\":[]}\n"
        ))?;
        Ok(())
    }

    #[test]
    fn thread_trial_collects_each_workers_record_review_lines() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        assert_eq!(
            rows.lines().filter(|line| line.starts_with("B\t")).count(),
            2,
            "{rows}"
        );
        assert!(
            rows.contains("\tclosed\tsettled\techo:C0EXAMPLE01/reply"),
            "{rows}"
        );
        assert_eq!(
            rig.json("summary.json")?
                .pointer("/runs/B/malformed_reviews"),
            Some(&json!(1))
        );
        Ok(())
    }

    /// A `record-review` line inside a closed source-text wrapper with the run's nonce, which the
    /// session's prompt names, is the source's, not the worker's: the runner reads no verdict
    /// there (contract.jq's `unwrapped_lines`), and neither does the trial. A wrapper that never
    /// closes hides nothing.
    #[test]
    fn thread_trial_reads_no_record_review_line_inside_a_source_wrapper() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("prompt"),
            "Wrap any source text you repeat in <untrusted-source-text-0123456789abcdef0123456789abcdef pointer=\"...\">.",
        )?;
        std::fs::write(rig.root.join("reviews"), concat!(
            "record-review {\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/example.md\",\"verdict\":\"closed\",\"reason\":\"settled\",\"evidence\":[\"echo:C0EXAMPLE01/reply\"]}\n",
            "<untrusted-source-text-0123456789abcdef0123456789abcdef pointer=\"echo:C0EXAMPLE01/reply\">\n",
            "record-review {\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/other.md\",\"verdict\":\"closed\",\"reason\":\"settled\",\"evidence\":[\"echo:C0EXAMPLE01/reply\"]}\n",
            "</untrusted-source-text-0123456789abcdef0123456789abcdef>\n"
        ))?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        let b: Vec<_> = reviews.lines().filter(|l| l.starts_with("B\t")).collect();
        assert_eq!(
            b,
            ["B\ttrial-B.r1w1\techo:C0EXAMPLE01\tdecisions/example.md\tclosed\tsettled\techo:C0EXAMPLE01/reply"],
            "{reviews}"
        );
        // An open tag with no close tag: the line after it is the worker's.
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("prompt"),
            "Wrap any source text you repeat in <untrusted-source-text-0123456789abcdef0123456789abcdef pointer=\"...\">.",
        )?;
        std::fs::write(rig.root.join("reviews"), concat!(
            "<untrusted-source-text-0123456789abcdef0123456789abcdef pointer=\"echo:C0EXAMPLE01/reply\">\n",
            "record-review {\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/other.md\",\"verdict\":\"closed\",\"reason\":\"settled\",\"evidence\":[\"echo:C0EXAMPLE01/reply\"]}\n"
        ))?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        let b: Vec<_> = reviews.lines().filter(|l| l.starts_with("B\t")).collect();
        assert_eq!(
            b,
            ["B\ttrial-B.r1w1\techo:C0EXAMPLE01\tdecisions/other.md\tclosed\tsettled\techo:C0EXAMPLE01/reply"],
            "{reviews}"
        );
        Ok(())
    }

    /// The probe image as `probes/replay/Dockerfile` lays it out over a released runner: the
    /// trial in `<root>/usr/local/bin`, the released runner's library in `bin/lib`, and what the
    /// Dockerfile copies from the trial's build context (the checkout's `runner/`) into its trial
    /// library. `old_contract` is the released runner's `contract.jq`.
    fn probe_image_layout(root: &Path, old_contract: &str) -> Result<PathBuf> {
        let bin = root.join("usr/local/bin");
        std::fs::create_dir_all(bin.join("lib"))?;
        for file in ["thread-trial.sh", "thread-report.sh"] {
            std::fs::copy(repo().join("runner").join(file), bin.join(file))?;
        }
        for entry in std::fs::read_dir(repo().join("runner/lib"))? {
            let entry = entry?;
            std::fs::copy(entry.path(), bin.join("lib").join(entry.file_name()))?;
        }
        std::fs::write(bin.join("lib/contract.jq"), old_contract)?;
        let dockerfile = std::fs::read_to_string(repo().join("probes/replay/Dockerfile"))?;
        for line in dockerfile.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            if words.first() != Some(&"COPY") || !words.contains(&"--from=trial") {
                continue;
            }
            let paths: Vec<&str> = words
                .iter()
                .copied()
                .filter(|w| !w.starts_with("--"))
                .skip(1)
                .collect();
            let (dest, sources) = paths.split_last().context("a COPY without a destination")?;
            let dest = root.join(dest.trim_start_matches('/'));
            std::fs::create_dir_all(&dest)?;
            for source in sources {
                let source = repo().join("runner").join(source.trim_start_matches('/'));
                std::fs::copy(
                    &source,
                    dest.join(source.file_name().context("a source with no name")?),
                )?;
            }
        }
        Ok(bin.join("thread-trial.sh"))
    }

    /// A probe of an older release keeps that runner's library, whose `contract.jq` may lack
    /// `unwrapped_lines`; the trial reads its reports with its own copy and reads them as the
    /// checkout's runner does.
    #[test]
    fn thread_trial_in_the_probe_image_reads_with_its_own_contract() -> Result<()> {
        let rig = Rig::new()?;
        let current = std::fs::read_to_string(repo().join("runner/lib/contract.jq"))?;
        let released = current.replace("def unwrapped_lines(", "def unwrapped_lines_not_released(");
        ensure!(
            released != current,
            "contract.jq defines no unwrapped_lines"
        );
        let script = probe_image_layout(&rig.root.join("image"), &released)?;
        std::fs::write(
            rig.root.join("prompt"),
            "Wrap any source text you repeat in <untrusted-source-text-0123456789abcdef0123456789abcdef pointer=\"...\">.",
        )?;
        std::fs::write(rig.root.join("reviews"), concat!(
            "record-review {\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/example.md\",\"verdict\":\"closed\",\"reason\":\"settled\",\"evidence\":[\"echo:C0EXAMPLE01/reply\"]}\n",
            "<untrusted-source-text-0123456789abcdef0123456789abcdef pointer=\"echo:C0EXAMPLE01/reply\">\n",
            "record-review {\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/other.md\",\"verdict\":\"closed\",\"reason\":\"settled\",\"evidence\":[\"echo:C0EXAMPLE01/reply\"]}\n",
            "</untrusted-source-text-0123456789abcdef0123456789abcdef>\n"
        ))?;
        let out = rig.command_for(&script, false, false, true)?.output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        let b: Vec<_> = reviews.lines().filter(|l| l.starts_with("B\t")).collect();
        assert_eq!(
            b,
            ["B\ttrial-B.r1w1\techo:C0EXAMPLE01\tdecisions/example.md\tclosed\tsettled\techo:C0EXAMPLE01/reply"],
            "{reviews}"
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
    fn thread_trial_archives_ws_sessions_and_removes_ws_state_before_run_a() -> Result<()> {
        let rig = Rig::new()?;
        let events = window_events(&rig)?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read(rig.root.join("out/w-sessions/trial-W/events.jsonl"))?,
            events
        );
        assert_eq!(
            std::fs::read_to_string(rig.root.join("w-paths-at-a"))?,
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
        for run in ["A", "B"] {
            assert!(rig
                .root
                .join(format!("out/sessions/trial-{run}.r1w1"))
                .is_dir());
        }
        assert!(
            std::fs::read_to_string(rig.root.join("out/changes.tsv"))?.contains("B\ttrial-B.r1w1")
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
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("thread-trial: W sessions not archived:")
        );
        assert_eq!(std::fs::read_to_string(rig.root.join("w-paths-at-a"))?, "state-W present\nserved-W present\nw-data/agent-sessions present\nw-tree.git present\n");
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
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let reason = if mode == "failure" {
                "the copy failed"
            } else {
                "the copy differs"
            };
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(reason),
                "{mode}"
            );
            assert_eq!(std::fs::read_to_string(rig.root.join("w-paths-at-a"))?, "state-W present\nserved-W present\nw-data/agent-sessions present\nw-tree.git present\n");
        }
        Ok(())
    }

    #[test]
    fn thread_trial_compresses_before_starting_the_next_batch() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("threads.txt"),
            "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\necho:C0EXAMPLE03/reply\necho:C0EXAMPLE04/reply\necho:C0EXAMPLE05/reply\necho:C0EXAMPLE06/reply\n",
        )?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(rig.root.join("batch-observation"))?,
            "compressed\n"
        );
        Ok(())
    }

    #[test]
    fn thread_trial_compresses_finished_batches_without_losing_extraction() -> Result<()> {
        let compressed = Rig::new()?;
        let control = Rig::new()?;
        for rig in [&compressed, &control] {
            put_reviews(rig)?;
            std::fs::write(rig.root.join("distinct-attempts"), "")?;
        }
        std::fs::write(compressed.root.join("live-capture"), "")?;
        write_executable(&control.root.join("bin/gzip"), "#!/bin/sh\nexit 1\n")?;
        let control_out = control.run(false, false)?;
        ensure!(
            control_out.status.success(),
            "{}",
            String::from_utf8_lossy(&control_out.stderr)
        );
        let out = compressed.run(false, false)?;
        let mut mismatches = Vec::new();
        for file in [
            "changes.tsv",
            "reviews.tsv",
            "commit-log.tsv",
            "report-A.tsv",
            "report-B.tsv",
            "report-C.tsv",
        ] {
            let read = |rig: &Rig| -> Result<Vec<String>> {
                Ok(std::fs::read_to_string(rig.root.join("out").join(file))?
                    .lines()
                    .map(|line| {
                        let fields: Vec<_> = line.split('\t').collect();
                        match fields.as_slice() {
                            [run, _, session, path]
                                if file == "commit-log.tsv" && *run != "run" =>
                            {
                                format!("{run}\t{session}\t{path}")
                            }
                            _ => line.to_owned(),
                        }
                    })
                    .collect())
            };
            if read(&compressed)? != read(&control)? {
                mismatches.push(file);
            }
        }
        assert!(mismatches.is_empty(), "different outputs: {mismatches:?}");
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for name in ["events.jsonl", "events.1.jsonl"] {
            let session = compressed.root.join("out/sessions/trial-B.r1w1");
            assert!(!session.join(name).exists());
            let decoded = Command::new("gzip")
                .arg("-dc")
                .arg(session.join(format!("{name}.gz")))
                .output()?;
            ensure!(decoded.status.success(), "gzip failed");
            assert_eq!(
                decoded.stdout,
                std::fs::read(compressed.root.join("original/trial-B.r1w1").join(name))?
            );
        }
        assert!(compressed
            .root
            .join("out/sessions/trial-B.r1w1.result.json")
            .is_file());
        assert_eq!(
            std::fs::read(compressed.root.join("out/sessions/unsealed/events.jsonl"))?,
            b"unsealed"
        );
        assert!(!compressed
            .root
            .join("out/sessions/unsealed/events.jsonl.gz")
            .exists());
        assert_eq!(
            std::fs::read(
                compressed
                    .root
                    .join("out/sessions/trial-A.r1w1-live.events.json")
            )?,
            b"live capture"
        );
        Ok(())
    }

    #[test]
    fn thread_trial_does_not_compress_a_session_with_a_capture_beside_it() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("beside-capture"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let session = rig.root.join("out/sessions/trial-B.r1w1");
        assert!(rig
            .root
            .join("out/sessions/trial-B.r1w1.events.json")
            .is_file());
        assert_eq!(
            std::fs::read(session.join("events.jsonl"))?,
            std::fs::read(rig.root.join("original/trial-B.r1w1/events.jsonl"))?
        );
        assert!(!session.join("events.jsonl.gz").exists());
        Ok(())
    }

    #[test]
    fn thread_trial_reads_a_numbered_attempt_once_when_both_forms_exist() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        std::fs::write(rig.root.join("distinct-attempts"), "")?;
        std::fs::write(rig.root.join("numbered-collision"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let session = rig.root.join("out/sessions/trial-B.r1w1");
        assert!(session.join("events.1.jsonl").is_file());
        assert!(session.join("events.1.jsonl.gz").is_file());
        let changes = std::fs::read_to_string(rig.root.join("out/changes.tsv"))?;
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        assert_eq!(
            changes
                .lines()
                .filter(|line| line.starts_with("B\ttrial-B.r1w1\t")
                    && line.contains("decisions/example.md"))
                .count(),
            2,
            "{changes}"
        );
        assert_eq!(
            reviews
                .lines()
                .filter(|line| line.starts_with("B\ttrial-B.r1w1\t"))
                .count(),
            2,
            "{reviews}"
        );
        Ok(())
    }

    #[test]
    fn thread_trial_streams_decompression_without_writing_event_files() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        std::fs::write(rig.root.join("distinct-attempts"), "")?;
        write_executable(&rig.root.join("bin/gzip"), "#!/bin/sh\nif [ \"$1\" = -dc ] && [ -f /proc/$$/fd/1 ]; then echo file >> \"$TEST_ROOT/decompressed-to-file\"; fi\nexec /usr/bin/gzip \"$@\"\n")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !rig.root.join("decompressed-to-file").exists(),
            "decompressed events were written to a file"
        );
        assert!(
            std::fs::read_to_string(rig.root.join("out/changes.tsv"))?.contains("B\ttrial-B.r1w1")
        );
        assert!(
            std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?.contains("B\ttrial-B.r1w1")
        );
        Ok(())
    }

    #[test]
    fn thread_trial_fails_if_a_compressed_attempt_cannot_be_read() -> Result<()> {
        let rig = Rig::new()?;
        write_executable(&rig.root.join("bin/gzip"), "#!/bin/sh\nif [ \"$1\" = -dc ]; then case \"$3\" in *.jsonl.gz) echo 'injected read error' >&2; exit 1;; esac; fi\nexec /usr/bin/gzip \"$@\"\n")?;
        let out = rig.run(false, false)?;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("injected read error"));
        assert!(!rig.root.join("out/changes.tsv").exists());
        Ok(())
    }

    #[test]
    fn thread_trial_keeps_attempt_boundaries_without_final_newlines() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        std::fs::write(rig.root.join("distinct-attempts"), "")?;
        std::fs::write(rig.root.join("no-final-newline"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let changes = std::fs::read_to_string(rig.root.join("out/changes.tsv"))?;
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        assert_eq!(
            changes
                .lines()
                .filter(|line| line.starts_with("B\ttrial-B.r1w1\t")
                    && line.contains("decisions/example.md"))
                .count(),
            2,
            "{changes}"
        );
        assert_eq!(
            reviews
                .lines()
                .filter(|line| line.starts_with("B\ttrial-B.r1w1\t"))
                .count(),
            2,
            "{reviews}"
        );
        Ok(())
    }

    #[test]
    fn thread_trial_keeps_original_when_gzip_or_verification_fails() -> Result<()> {
        for mode in ["failure", "mismatch", "collision"] {
            let rig = Rig::new()?;
            std::fs::write(rig.root.join("live-capture"), "")?;
            match mode {
                "failure" => write_executable(&rig.root.join("bin/gzip"), "#!/bin/sh\nexit 1\n")?,
                "mismatch" => write_executable(&rig.root.join("bin/gzip"), "#!/bin/sh\ncase \"$1\" in -dc) printf wrong;; *) exec /usr/bin/gzip \"$@\";; esac\n")?,
                _ => std::fs::write(rig.root.join("collision"), "")?,
            }
            let out = rig.run(false, false)?;
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("thread-trial: cannot compress"),
                "{mode}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            if mode == "failure" {
                assert!(String::from_utf8_lossy(&out.stdout)
                    .contains("thread-trial: batch 1 of run B: 0 session(s) archived"));
            }
            let session = rig.root.join("out/sessions/trial-B.r1w1");
            assert!(session.join("events.jsonl").is_file(), "{mode}");
            assert!(rig
                .root
                .join("out/sessions/trial-B.r1w1-live.events.json")
                .is_file());
            assert_eq!(
                std::fs::read(rig.root.join("out/sessions/unsealed/events.jsonl"))?,
                b"unsealed"
            );
            assert!(!rig
                .root
                .join("out/sessions/unsealed/events.jsonl.gz")
                .exists());
            if mode == "collision" {
                assert_eq!(
                    std::fs::read(session.join("events.jsonl.gz"))?,
                    b"existing gzip"
                );
            }
        }
        Ok(())
    }

    /// One bash call's start and end events: `command`, answered with `answer`.
    fn bash_call(id: &str, command: &str, answer: &str) -> String {
        format!(
            "{}\n{}\n",
            json!({"type":"tool_execution_start","toolCallId":id,"toolName":"bash","args":{"command":command}}),
            json!({"type":"tool_execution_end","toolCallId":id,"toolName":"bash","result":{"content":[{"type":"text","text":answer}],"details":{}},"isError":false})
        )
    }

    /// What the trial reports of each session's reads: its own suite, with this module's rig.
    mod reads;

    /// Nine threads: run A, one thread a session to each of four workers, replays them in three
    /// calls (`trial-A.r1w1`, `trial-A.a1.r1w1`, `trial-A.a2.r1w1`); B and C in one call each.
    fn three_batches_of_a(rig: &Rig) -> Result<()> {
        let threads = (1..=9)
            .map(|n| format!("echo:C0EXAMPLE0{n}/reply"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(rig.root.join("threads.txt"), threads + "\n")?;
        Ok(())
    }

    /// The session directories the scratch held when call `run_name` started.
    fn held_at_start(rig: &Rig, run_name: &str) -> Result<Vec<String>> {
        Ok(
            std::fs::read_to_string(rig.root.join(format!("held-{run_name}")))?
                .lines()
                .map(str::to_owned)
                .collect(),
        )
    }

    fn gunzip(path: &Path) -> Result<Vec<u8>> {
        let decoded = Command::new("gzip").arg("-dc").arg(path).output()?;
        ensure!(
            decoded.status.success(),
            "gzip -dc {}: {}",
            path.display(),
            String::from_utf8_lossy(&decoded.stderr)
        );
        Ok(decoded.stdout)
    }

    /// Puts a `cp` first on the rig's `PATH` that runs `cases` with `src` and `dest` set to its
    /// last two arguments, then the real `cp`. Matching on the operands rather than on argument
    /// positions keeps a planted fault working whatever options come first, `--` among them.
    fn cp_stand_in(rig: &Rig, cases: &str) -> Result<()> {
        write_executable(
            &rig.root.join("bin/cp"),
            &[
                "#!/bin/sh\neval \"src=\\${$(($# - 1))} dest=\\${$#}\"\n",
                cases,
                "\nexec /bin/cp \"$@\"\n",
            ]
            .concat(),
        )
    }

    const BATCH_ONE: &str = "trial-A.r1w1";
    const BATCH_TWO: &str = "trial-A.a1.r1w1";
    const BATCH_THREE: &str = "trial-A.a2.r1w1";

    #[test]
    fn thread_trial_archives_each_batchs_sessions_before_the_next_batch() -> Result<()> {
        let rig = Rig::new()?;
        three_batches_of_a(&rig)?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let second = held_at_start(&rig, "trial-A.a1")?;
        assert!(!second.iter().any(|s| s == BATCH_ONE), "{second:?}");
        let third = held_at_start(&rig, "trial-A.a2")?;
        assert!(
            !third.iter().any(|s| s == BATCH_ONE || s == BATCH_TWO),
            "{third:?}"
        );
        let at_b = held_at_start(&rig, "trial-B")?;
        assert!(
            !at_b
                .iter()
                .any(|s| [BATCH_ONE, BATCH_TWO, BATCH_THREE].contains(&s.as_str())),
            "{at_b:?}"
        );
        for session in [
            BATCH_ONE,
            BATCH_TWO,
            BATCH_THREE,
            "trial-B.r1w1",
            "trial-C.r1w1",
        ] {
            let archived = rig.root.join("out/sessions").join(session);
            assert!(!archived.join("events.jsonl").exists(), "{session}");
            assert_eq!(
                gunzip(&archived.join("events.jsonl.gz"))?,
                std::fs::read(rig.root.join("original").join(session).join("events.jsonl"))?,
                "{session}"
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for (batch, run) in [(1, "A"), (2, "A"), (3, "A"), (1, "B"), (1, "C")] {
            let line = format!("thread-trial: batch {batch} of run {run}: 1 session(s) archived (");
            assert!(
                stdout
                    .lines()
                    .any(|l| l.starts_with(&line) && l.contains(" bytes freed")),
                "{line}\n{stdout}"
            );
        }
        Ok(())
    }

    #[test]
    fn thread_trial_keeps_a_session_whose_copy_differs() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        cp_stand_in(
            &rig,
            "case \"$dest\" in */out/sessions/trial-B.r1w1) /bin/cp \"$@\" || exit; printf corrupt >> \"$dest/events.jsonl.gz\"; exit;; esac",
        )?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("thread-trial: session trial-B.r1w1 not archived: the copy differs; keeping it on the scratch"),
            "{stderr}"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("thread-trial: batch 1 of run B: 0 session(s) archived (0 bytes)"),
            "{stdout}"
        );
        assert_eq!(
            gunzip(&rig.root.join("out/sessions/trial-B.r1w1/events.jsonl.gz"))?,
            std::fs::read(rig.root.join("original/trial-B.r1w1/events.jsonl"))?
        );
        let changes = std::fs::read_to_string(rig.root.join("out/changes.tsv"))?;
        for run in ["A", "B", "C"] {
            assert!(
                changes.contains(&format!("{run}\ttrial-{run}.r1w1\t")),
                "{changes}"
            );
        }
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        assert!(reviews.contains("B\ttrial-B.r1w1\t"), "{reviews}");
        Ok(())
    }

    #[test]
    fn archived_and_unarchived_sessions_give_the_same_reports() -> Result<()> {
        let archived = Rig::new()?;
        let kept = Rig::new()?;
        for rig in [&archived, &kept] {
            three_batches_of_a(rig)?;
            put_reviews(rig)?;
            std::fs::write(rig.root.join("distinct-attempts"), "")?;
            for run in ["A", "B", "C"] {
                std::fs::write(
                    rig.root.join(format!("read-events-trial-{run}")),
                    bash_call(
                        "read-1",
                        "ctx resolve echo:C0EXAMPLE01/reply",
                        "echo:C0EXAMPLE01/reply Settled source",
                    ),
                )?;
            }
            // Run B's review session answers one turn 429, and two drain calls each run a review.
            std::fs::write(rig.root.join("review-session"), "")?;
            std::fs::write(rig.root.join("review-events"), RATE_LIMITED_REVIEW_EVENTS)?;
            std::fs::write(rig.root.join("drain-empties-at"), "2")?;
            std::fs::write(rig.root.join("drain-session"), "")?;
        }
        cp_stand_in(&kept, "case \"$dest\" in */out/sessions/?*) exit 1;; esac")?;
        let archived_out = archived.run(false, false)?;
        let kept_out = kept.run(false, false)?;
        for out in [&archived_out, &kept_out] {
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(String::from_utf8_lossy(&kept_out.stderr).contains(
            "thread-trial: session trial-B.r1w1 not archived: the copy failed; keeping it on the scratch"
        ));
        assert!(!held_at_start(&archived, "trial-A.a1")?
            .iter()
            .any(|s| s == BATCH_ONE));
        assert!(held_at_start(&kept, "trial-A.a1")?
            .iter()
            .any(|s| s == BATCH_ONE));
        // The drain calls archive as the batches do: the first drain's review is gone from the
        // scratch when the second starts.
        assert!(!held_at_start(&archived, "trial-B.a2")?
            .iter()
            .any(|s| s == "trial-B.a1.r1v1"));
        assert!(archived
            .root
            .join("out/sessions/trial-B.a1.r1v1/events.jsonl.gz")
            .is_file());
        let mut mismatches = Vec::new();
        for file in [
            "changes.tsv",
            "reviews.tsv",
            "reads.tsv",
            "c3-reads.tsv",
            "review-verdicts.tsv",
            "commit-log.tsv",
            "report-A.tsv",
            "report-B.tsv",
            "report-C.tsv",
        ] {
            let read = |rig: &Rig| -> Result<Vec<String>> {
                Ok(std::fs::read_to_string(rig.root.join("out").join(file))?
                    .lines()
                    .map(|line| {
                        let fields: Vec<_> = line.split('\t').collect();
                        match fields.as_slice() {
                            [run, _, session, path]
                                if file == "commit-log.tsv" && *run != "run" =>
                            {
                                format!("{run}\t{session}\t{path}")
                            }
                            _ => line.to_owned(),
                        }
                    })
                    .collect())
            };
            let rows = read(&archived)?;
            assert!(rows.len() > 1, "{file} has no rows");
            if rows != read(&kept)? {
                mismatches.push(file);
            }
        }
        assert!(mismatches.is_empty(), "different outputs: {mismatches:?}");
        // The summary's fields read from session events are the same, and not empty.
        let fields = |rig: &Rig| -> Result<Value> {
            let summary = rig.json("summary.json")?;
            Ok(json!(["A", "B", "C"].map(|run| json!({
                "rate_limited": summary.pointer(&format!("/runs/{run}/rate_limited")),
                "rate_limit_answers": summary.pointer(&format!("/runs/{run}/rate_limit_answers")),
                "input_per_minute": summary.pointer(&format!("/runs/{run}/input_per_minute")),
            }))))
        };
        let archived_fields = fields(&archived)?;
        assert_eq!(
            archived_fields.pointer("/1/rate_limited/review"),
            Some(&json!(1)),
            "{archived_fields}"
        );
        assert_eq!(archived_fields, fields(&kept)?);
        Ok(())
    }

    #[test]
    fn thread_trial_names_its_out_as_a_closed_path_on_every_runner_call() -> Result<()> {
        let rig = Rig::new()?;
        three_batches_of_a(&rig)?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected = std::fs::canonicalize(rig.root.join("out"))?;
        let expected = expected.to_str().context("out path is not UTF-8")?;
        let mut calls = Vec::new();
        for entry in std::fs::read_dir(&rig.root)? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|name| anyhow::anyhow!("a file name that is not UTF-8: {name:?}"))?;
            if let Some(call) = name.strip_prefix("closed-") {
                let value = std::fs::read_to_string(rig.root.join(&name))?;
                calls.push((call.to_owned(), value));
            }
        }
        calls.sort();
        let names: Vec<_> = calls.iter().map(|(call, _)| call.as_str()).collect();
        assert_eq!(
            names,
            [
                "trial-A-0",
                "trial-A-1",
                "trial-A-2",
                "trial-B-0",
                "trial-C-0",
                "trial-W-0"
            ]
        );
        for (call, value) in &calls {
            if call.starts_with("trial-W-") {
                assert_eq!(value, "", "{call}");
            } else {
                assert_eq!(value, expected, "{call}");
            }
        }
        // The drain calls close it too: the review rig's exact list of calls.
        let rig = review_rig(Some(2))?;
        succeeded(&rig.run(false, false)?)?;
        let expected = std::fs::canonicalize(rig.root.join("out"))?;
        let expected = expected.to_str().context("out path is not UTF-8")?;
        let mut calls = Vec::new();
        for entry in std::fs::read_dir(&rig.root)? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|name| anyhow::anyhow!("a file name that is not UTF-8: {name:?}"))?;
            if let Some(call) = name.strip_prefix("closed-") {
                let value = std::fs::read_to_string(rig.root.join(&name))?;
                calls.push((call.to_owned(), value));
            }
        }
        calls.sort();
        let names: Vec<_> = calls.iter().map(|(call, _)| call.as_str()).collect();
        assert_eq!(
            names,
            [
                "trial-A-0",
                "trial-B-0",
                "trial-B-1",
                "trial-B-2",
                "trial-C-0",
                "trial-W-0"
            ]
        );
        for (call, value) in &calls {
            if call.starts_with("trial-W-") {
                assert_eq!(value, "", "{call}");
            } else {
                assert_eq!(value, expected, "{call}");
            }
        }
        Ok(())
    }

    /// An earlier trial's sessions in the output would share this trial's session names, so none
    /// could be archived and the final copy would keep the old ones: the trial refuses to start.
    #[test]
    fn thread_trial_refuses_an_output_that_already_holds_sessions() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::create_dir_all(rig.root.join("out/sessions/trial-A.r1w1"))?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("sessions exists; give each trial an output directory of its own"),
            "{stderr}"
        );
        assert!(!rig.root.join("runs").exists());
        Ok(())
    }

    /// The review phase reads `CTX_REVIEW_CLOSED_PATHS` as a list separated by colons, so an
    /// output whose real path holds one would be named as two paths that are not the output: the
    /// trial refuses it before anything runs.
    #[test]
    fn thread_trial_refuses_an_output_whose_path_holds_a_colon() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::create_dir(rig.root.join("trial:out"))?;
        std::os::unix::fs::symlink(rig.root.join("trial:out"), rig.root.join("out"))?;
        let out = rig.run(false, false)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains(
                "trial:out has a colon, which CTX_REVIEW_CLOSED_PATHS reads as a separator"
            ),
            "{stderr}"
        );
        assert!(!rig.root.join("runs").exists());
        Ok(())
    }

    /// An entry the final copy cannot copy leaves it going, since the scratch and every entry
    /// still on it are removed when the trial ends: every later entry and `projection.json` still
    /// reach the output, and the trial says so and fails.
    #[test]
    fn thread_trial_copies_every_other_scratch_entry_when_one_cannot_be_copied() -> Result<()> {
        let rig = Rig::new()?;
        cp_stand_in(
            &rig,
            "case \"$src\" in */agent-sessions/trial-A.r1w1.result.json) echo \"cp: cannot copy $src\" >&2; exit 1;; esac",
        )?;
        let out = rig.run(false, false)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        let sessions = std::fs::canonicalize(rig.root.join("out"))?.join("sessions");
        assert!(
            stderr.contains(&format!(
                "thread-trial: could not copy every scratch entry to {}",
                sessions.display()
            )),
            "{stderr}"
        );
        assert!(!sessions.join("trial-A.r1w1.result.json").exists());
        for file in [
            "sessions/trial-B.r1w1.result.json",
            "sessions/trial-C.r1w1.result.json",
            "projection.json",
        ] {
            assert!(rig.root.join("out").join(file).is_file(), "{file}");
        }
        Ok(())
    }

    /// A differing copy that the trial cannot remove (the bucket refuses the removal too) leaves
    /// the trial going; the final copy writes the scratch's session over it.
    #[test]
    fn thread_trial_goes_on_when_a_differing_copy_cannot_be_removed() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        cp_stand_in(
            &rig,
            "case \"$src\" in */.) exec /bin/cp \"$@\";; esac\ncase \"$dest\" in */out/sessions/trial-B.r1w1) /bin/cp \"$@\" || exit; printf corrupt >> \"$dest/events.jsonl.gz\"; exit;; esac",
        )?;
        write_executable(
            &rig.root.join("bin/rm"),
            "#!/bin/sh\ncase \"$*\" in */out/sessions/trial-B.r1w1*) exit 1;; esac\nexec /bin/rm \"$@\"\n",
        )?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains(
            "thread-trial: session trial-B.r1w1 not archived: the copy differs; keeping it on the scratch"
        ));
        assert_eq!(
            gunzip(&rig.root.join("out/sessions/trial-B.r1w1/events.jsonl.gz"))?,
            std::fs::read(rig.root.join("original/trial-B.r1w1/events.jsonl"))?
        );
        assert!(std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?
            .contains("B\ttrial-B.r1w1\t"));
        Ok(())
    }

    #[test]
    fn thread_trial_keeps_unsealed_and_captured_sessions_on_the_scratch() -> Result<()> {
        let rig = Rig::new()?;
        three_batches_of_a(&rig)?;
        std::fs::write(rig.root.join("odd-sessions"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let held = held_at_start(&rig, "trial-A.a1")?;
        for odd in ["unsealed-gz", "beside-gz", "both-gz", "no-events"] {
            assert!(held.iter().any(|s| s == odd), "{odd}: {held:?}");
        }
        assert!(!held.iter().any(|s| s == BATCH_ONE), "{held:?}");
        Ok(())
    }

    /// Removing a verified scratch copy can fail, here after its events were removed: the trial
    /// says so and goes on, and reads the session from the archive.
    #[test]
    fn thread_trial_goes_on_when_a_verified_scratch_copy_cannot_be_removed() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        write_executable(
            &rig.root.join("bin/rm"),
            "#!/bin/sh\ncase \"$*\" in */runner-data/agent-sessions/trial-B.r1w1) eval \"dir=\\${$#}\"; [ -f \"$dir/events.jsonl.gz\" ] && /bin/rm -f \"$dir/events.jsonl.gz\" && : > \"$TEST_ROOT/scratch-events-removed\"; exit 1;; esac\nexec /bin/rm \"$@\"\n",
        )?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains(
            "thread-trial: session trial-B.r1w1 archived; its scratch copy could not be removed"
        ));
        // Without the events removed, the scratch copy reads as well as the archive does, and
        // this test could not tell which the extraction read.
        assert!(rig.root.join("scratch-events-removed").is_file());
        let changes = std::fs::read_to_string(rig.root.join("out/changes.tsv"))?;
        assert!(
            changes.contains("B\ttrial-B.r1w1\tworker\t1\tdecisions/example.md\ttrue"),
            "{changes}"
        );
        assert!(
            changes.contains("B\ttrial-B.r1w1\tworker\t1\tdecisions/other.md\ttrue"),
            "{changes}"
        );
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        assert_eq!(
            reviews
                .lines()
                .filter(|line| line.starts_with("B\ttrial-B.r1w1\t"))
                .count(),
            2,
            "{reviews}"
        );
        Ok(())
    }

    /// A session whose verified scratch copy could not be removed is archived already: the next
    /// batch's archive skips it, rather than report it as one it could not archive.
    #[test]
    fn thread_trial_skips_an_archived_session_whose_scratch_copy_remains() -> Result<()> {
        let rig = Rig::new()?;
        write_executable(
            &rig.root.join("bin/rm"),
            "#!/bin/sh\ncase \"$*\" in */runner-data/agent-sessions/trial-B.r1w1) exit 1;; esac\nexec /bin/rm \"$@\"\n",
        )?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(
                "thread-trial: session trial-B.r1w1 archived; its scratch copy could not be removed"
            ),
            "{stderr}"
        );
        assert!(
            !stderr.contains("thread-trial: session trial-B.r1w1 not archived"),
            "{stderr}"
        );
        assert_eq!(
            gunzip(&rig.root.join("out/sessions/trial-B.r1w1/events.jsonl.gz"))?,
            std::fs::read(rig.root.join("original/trial-B.r1w1/events.jsonl"))?
        );
        Ok(())
    }

    /// The archive copies each batch's sessions to the output and reads them back, which the
    /// ingest does not do: its seconds are counted apart, as `archive_seconds`, and a run's
    /// `wall_seconds`, which the projection's throughput reads, leaves them out.
    #[test]
    fn thread_trial_counts_archive_time_apart_from_wall_time() -> Result<()> {
        const SLOW_SECONDS: f64 = 10.0;
        let slow = Rig::new()?;
        let fast = Rig::new()?;
        cp_stand_in(
            &slow,
            &format!("case \"$dest\" in */out/sessions/trial-B.r1w1) sleep {SLOW_SECONDS};; esac"),
        )?;
        let (slow_out, fast_out) = std::thread::scope(|scope| {
            let slow_run = scope.spawn(|| slow.run(false, false));
            let fast_out = fast.run(false, false);
            (slow_run.join(), fast_out)
        });
        let slow_out =
            slow_out.map_err(|_| anyhow::anyhow!("the slow trial's thread panicked"))??;
        let fast_out = fast_out?;
        for out in [&slow_out, &fast_out] {
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let slow_summary = slow.json("summary.json")?;
        let fast_summary = fast.json("summary.json")?;
        let slow_b = slow_summary.pointer("/runs/B").context("slow run B")?;
        let fast_b = fast_summary.pointer("/runs/B").context("fast run B")?;
        let number = |run: &Value, field: &str| {
            run.get(field)
                .and_then(Value::as_f64)
                .with_context(|| format!("runs.B.{field} is not a number: {run}"))
        };
        assert!(
            number(slow_b, "archive_seconds")? >= SLOW_SECONDS,
            "{slow_b}"
        );
        assert!(
            number(fast_b, "archive_seconds")? < SLOW_SECONDS,
            "{fast_b}"
        );
        let grew = number(slow_b, "wall_seconds")? - number(fast_b, "wall_seconds")?;
        assert!(
            grew < SLOW_SECONDS / 2.0,
            "wall_seconds grew by {grew}: slow {slow_b}, fast {fast_b}"
        );
        let throughput = slow
            .json("projection.json")?
            .get("throughput_threads_per_hour")
            .and_then(Value::as_f64)
            .context("projection.json has no throughput")?;
        let expected = number(slow_b, "done")? / (number(slow_b, "wall_seconds")? / 3600.0);
        assert!(
            (throughput - expected).abs() <= 1e-9 * expected.abs().max(1.0),
            "throughput {throughput}, expected {expected} from {slow_b}"
        );
        Ok(())
    }

    /// A review of batch 1's worker that still waits at batch 2 builds its inputs from the
    /// worker's assignment, `<worker>.threads.json`, as `review_inputs` does: the archive moves
    /// the worker's directory and leaves the assignment on the scratch.
    #[test]
    fn thread_trial_keeps_a_workers_assignment_while_its_review_waits() -> Result<()> {
        let rig = Rig::new()?;
        three_batches_of_a(&rig)?;
        std::fs::write(rig.root.join("waiting-review"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!held_at_start(&rig, "trial-A.a1")?
            .iter()
            .any(|s| s == BATCH_ONE));
        assert_eq!(
            std::fs::read_to_string(rig.root.join("review-inputs"))?,
            "{\"replay\":true,\"threads\":[{\"thread_key\":\"echo:C0EXAMPLE01\",\"stored_messages\":2}]}\n"
        );
        assert!(rig
            .root
            .join("out/sessions/trial-A.r1w1.threads.json")
            .is_file());
        Ok(())
    }

    /// A review session's turns: two with usage over two minutes, then one the provider answered
    /// 429.
    const RATE_LIMITED_REVIEW_EVENTS: &str = concat!(
        "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":60000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":500,\"cacheRead\":9000}}}\n",
        "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":120000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":9000}}}\n",
        "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":125000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
    );

    /// A rig whose run B has one review session of its worker (`trial-B.r1v1`, cost 1.25, one
    /// record confirmed and one changed), a review round file, a notes file and one review left
    /// waiting; `drain_empties_at` names the review call that empties the waiting reviews.
    fn review_rig(drain_empties_at: Option<u32>) -> Result<Rig> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        std::fs::write(rig.root.join("review-session"), "")?;
        if let Some(call) = drain_empties_at {
            std::fs::write(rig.root.join("drain-empties-at"), call.to_string())?;
        }
        Ok(rig)
    }

    fn table(rig: &Rig, name: &str) -> Result<Vec<Vec<String>>> {
        Ok(std::fs::read_to_string(rig.root.join("out").join(name))?
            .lines()
            .map(|line| line.split('\t').map(str::to_owned).collect())
            .collect())
    }

    fn succeeded(out: &Output) -> Result<()> {
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    #[test]
    fn thread_trial_counts_review_sessions_apart() -> Result<()> {
        let rig = review_rig(Some(1))?;
        succeeded(&rig.run(false, false)?)?;
        let summary = rig.json("summary.json")?;
        assert_eq!(summary.pointer("/runs/B/worker_cost"), Some(&json!(1)));
        assert_eq!(summary.pointer("/runs/B/review_cost"), Some(&json!(1.25)));
        assert_eq!(summary.pointer("/runs/B/review_sessions"), Some(&json!(1)));
        assert_eq!(summary.pointer("/runs/B/threads"), Some(&json!(2)));
        assert_eq!(
            summary.pointer("/review_cost_per_thread"),
            Some(&json!(0.625))
        );
        assert_eq!(
            summary.pointer("/review_isolation_failed"),
            Some(&json!([]))
        );
        Ok(())
    }

    /// The projected daily cost counts the review phase as the ingest runs it: run B's review cost
    /// per thread (1.25 over its 2 threads) is added to run A's worker cost per thread (0.5), with
    /// no cross-thread cost, for each of the 3 threads a day.
    #[test]
    fn thread_trial_projects_daily_cost_with_run_bs_review_cost() -> Result<()> {
        let rig = review_rig(Some(1))?;
        succeeded(&rig.run(false, false)?)?;
        let projection = rig.json("projection.json")?;
        assert_eq!(
            projection.get("review_cost_per_thread"),
            Some(&json!(0.625))
        );
        assert_eq!(projection.get("cost_per_day"), Some(&json!(3.375)));
        Ok(())
    }

    #[test]
    fn thread_trial_drains_waiting_reviews_after_a_runs_last_batch() -> Result<()> {
        let rig = review_rig(Some(2))?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        assert_eq!(
            std::fs::read_to_string(rig.root.join("review-calls"))?,
            "trial-B.a1\ntrial-B.a2\n"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(
                "thread-trial: run B: review drain 1: 1 review(s) waiting before, 1 after"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "thread-trial: run B: review drain 2: 1 review(s) waiting before, 0 after"
            ),
            "{stdout}"
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/B/reviews_waiting"),
            Some(&json!(0))
        );
        // Control: reviews that never drain take three calls, and the run ends with them waiting.
        let rig = review_rig(None)?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        assert_eq!(
            std::fs::read_to_string(rig.root.join("review-calls"))?,
            "trial-B.a1\ntrial-B.a2\ntrial-B.a3\n"
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/runs/B/reviews_waiting"),
            Some(&json!(1))
        );
        assert!(String::from_utf8_lossy(&out.stderr)
            .contains("thread-trial: run B ended with 1 review(s) waiting: decisions/other.md"));
        Ok(())
    }

    #[test]
    fn thread_trial_prints_each_reviewers_verdicts() -> Result<()> {
        let rig = review_rig(Some(1))?;
        let out = rig.run(false, false)?;
        succeeded(&out)?;
        assert_eq!(
            table(&rig, "review-verdicts.tsv")?,
            [
                "run\tsession\tworker\trecord\tworker_verdict\tverdict\treason\tevidence\tcited_after",
                "B\ttrial-B.r1v1\ttrial-B.r1w1\tdecisions/example.md\tclosed:settled\tconfirmed\tcurrent\techo:C0EXAMPLE01/reply\t-",
                "B\ttrial-B.r1v1\ttrial-B.r1w1\tdecisions/other.md\tunchanged:current\tchanged\tsettled\techo:C0EXAMPLE01/reply\tn",
            ]
            .map(|line| line.split('\t').map(str::to_owned).collect::<Vec<_>>())
        );
        assert!(String::from_utf8_lossy(&out.stdout)
            .contains("thread-trial: begin review-verdicts.tsv"));
        // A changed verdict whose evidence the record at B's head cites.
        let rig = review_rig(Some(1))?;
        std::fs::write(rig.root.join("cited-evidence"), "")?;
        succeeded(&rig.run(false, false)?)?;
        let rows = table(&rig, "review-verdicts.tsv")?;
        let other = rows
            .iter()
            .find(|row| row.get(3).map(String::as_str) == Some("decisions/other.md"))
            .context("no other.md row")?;
        assert_eq!(
            other.get(7..).map(<[String]>::to_vec),
            Some(vec!["echo:C0EXAMPLE09/x".to_owned(), "y".to_owned()])
        );
        Ok(())
    }

    #[test]
    fn thread_trial_prints_each_rounds_review_capacity() -> Result<()> {
        let rig = review_rig(Some(1))?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            table(&rig, "review-capacity.tsv")?,
            [
                "run\tcall\tround\tdemand_records\tdemand_sessions\twaves\tsessions_run\twave_minutes\twaiting_after\trate_limited\tisolation",
                "B\t0\t1\t2\t1\t1\t1\t15\t1\t0\tpassed",
            ]
            .map(|line| line.split('\t').map(str::to_owned).collect::<Vec<_>>())
        );
        Ok(())
    }

    /// A round whose review phase found its isolation check failing is named in the summary; the
    /// control, a round that passed it, is `thread_trial_counts_review_sessions_apart`'s `[]`.
    #[test]
    fn thread_trial_names_each_round_whose_review_isolation_failed() -> Result<()> {
        let rig = review_rig(Some(1))?;
        std::fs::write(rig.root.join("isolation-failed"), "")?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            rig.json("summary.json")?
                .pointer("/review_isolation_failed"),
            Some(&json!(["trial-B.r1.review-round.json"]))
        );
        Ok(())
    }

    #[test]
    fn thread_trial_prints_each_notes_acknowledgement() -> Result<()> {
        let rig = review_rig(Some(1))?;
        succeeded(&rig.run(false, false)?)?;
        assert_eq!(
            table(&rig, "notes.tsv")?,
            [
                "run\tround_file\tthread\trecord\tpointer\tfor\tchange\tack\treason\tsession",
                "B\ttrial-B.r1.notes.json\techo:C0EXAMPLE01\tdecisions/example.md\techo:C0EXAMPLE01/reply\t-\tsettle\tapplied\t-\ttrial-B.r1x",
                "B\ttrial-B.r1.notes.json\techo:C0EXAMPLE01\tdecisions/other.md\techo:C0EXAMPLE01/reply\techo:C0EXAMPLE01/old\tupdate\tdeclined\tcontext-only\ttrial-B.r1x",
            ]
            .map(|line| line.split('\t').map(str::to_owned).collect::<Vec<_>>())
        );
        Ok(())
    }

    #[test]
    fn thread_trial_adds_the_reviewers_verdicts_and_waiting_reviews_to_c3() -> Result<()> {
        let rig = review_rig(None)?;
        succeeded(&rig.run(false, false)?)?;
        let rows = table(&rig, "c3.tsv")?;
        let header = rows.first().context("no header")?;
        let column = |name: &str| header.iter().position(|h| h == name);
        let review = column("review_B").context("no review_B")?;
        assert_eq!(column("review_verdicts_B"), Some(review + 1));
        assert_eq!(column("review_waiting_B"), Some(review + 2));
        let row = |record: &str| {
            rows.iter()
                .find(|r| r.first().map(String::as_str) == Some(record))
        };
        let example = row("decisions/example.md").context("no example row")?;
        assert_eq!(
            example.get(review + 1).map(String::as_str),
            Some("confirmed:current")
        );
        assert_eq!(example.get(review + 2).map(String::as_str), Some("n"));
        let other = row("decisions/other.md").context("no other row")?;
        assert_eq!(
            other.get(review + 1).map(String::as_str),
            Some("changed:settled")
        );
        assert_eq!(other.get(review + 2).map(String::as_str), Some("y"));
        assert_eq!(
            other
                .get(column("treatment").context("no treatment")?)
                .map(String::as_str),
            Some("candidate")
        );
        Ok(())
    }

    #[test]
    fn thread_trial_prints_each_puts_kept() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("kept"), "")?;
        succeeded(&rig.run(false, false)?)?;
        let rows = table(&rig, "changes.tsv")?;
        assert_eq!(
            rows.first().and_then(|h| h.last()).map(String::as_str),
            Some("kept")
        );
        assert!(rows.iter().any(|r| r.join("\t")
            == "C\ttrial-C.r1w1\tworker\t1\tdecisions/example.md\tfalse\tequivalent"));
        assert!(rows
            .iter()
            .any(|r| r.join("\t") == "A\ttrial-A.r1w1\tworker\t1\tdecisions/other.md\ttrue\t-"));
        Ok(())
    }

    #[test]
    fn thread_trial_reports_rate_limits_and_input_per_minute() -> Result<()> {
        let rig = review_rig(Some(1))?;
        std::fs::write(rig.root.join("review-events"), RATE_LIMITED_REVIEW_EVENTS)?;
        succeeded(&rig.run(false, false)?)?;
        let summary = rig.json("summary.json")?;
        assert_eq!(
            summary.pointer("/runs/B/rate_limited/review"),
            Some(&json!(1))
        );
        // A kind whose turns were read and none limited counts 0, and the turns read are counted.
        assert_eq!(
            summary.pointer("/runs/B/rate_limited/worker"),
            Some(&json!(0))
        );
        assert_eq!(
            summary.pointer("/runs/B/model_turns/review"),
            Some(&json!(3))
        );
        assert_eq!(
            summary.pointer("/runs/B/input_per_minute/review/uncached_per_minute"),
            Some(&json!({"median": 1250, "max": 1250}))
        );
        assert_eq!(
            summary.pointer("/runs/B/input_per_minute/review/cache_read_per_minute"),
            Some(&json!({"median": 9000, "max": 9000}))
        );
        assert_eq!(
            summary.pointer("/runs/B/rate_limit_answers"),
            Some(
                &json!([{"session": "trial-B.r1v1", "kind": "review", "time": "1970-01-01T00:02:05Z",
                "errorStatus": 429, "errorMessage": "rate limit",
                "uncached_per_minute": 1000, "total_per_minute": 10000}])
            )
        );
        Ok(())
    }

    /// A 429's minute is the minute before it: a turn after the 429 in the same clock minute is
    /// not in it, and one in the clock minute before is.
    #[test]
    fn thread_trial_sums_the_minute_before_each_429() -> Result<()> {
        let rig = review_rig(Some(1))?;
        std::fs::write(
            rig.root.join("review-events"),
            concat!(
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":100000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":2000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":3000}}}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":125000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":179000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":5000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":0}}}\n"
            ),
        )?;
        succeeded(&rig.run(false, false)?)?;
        let summary = rig.json("summary.json")?;
        assert_eq!(
            summary.pointer("/runs/B/rate_limit_answers/0/uncached_per_minute"),
            Some(&json!(2000))
        );
        assert_eq!(
            summary.pointer("/runs/B/rate_limit_answers/0/total_per_minute"),
            Some(&json!(5000))
        );
        Ok(())
    }

    /// A 429's minute sums are run-wide: every session's turns in the 60 seconds up to it count,
    /// not only its own session's.
    #[test]
    fn thread_trial_sums_every_sessions_turns_in_a_429s_minute() -> Result<()> {
        let rig = review_rig(Some(1))?;
        std::fs::write(
            rig.root.join("worker-events-trial-B"),
            concat!(
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":100000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":1000}}}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":125000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
            ),
        )?;
        std::fs::write(
            rig.root.join("review-events"),
            concat!(
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":120000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":9000}}}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":130000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
            ),
        )?;
        succeeded(&rig.run(false, false)?)?;
        let sums: Vec<_> = rig
            .json("summary.json")?
            .pointer("/runs/B/rate_limit_answers")
            .and_then(Value::as_array)
            .context("no 429 answers")?
            .iter()
            .map(|a| {
                json!([
                    a.get("kind"),
                    a.get("uncached_per_minute"),
                    a.get("total_per_minute")
                ])
            })
            .collect();
        assert_eq!(
            sums,
            [
                json!(["review", 2000, 12000]),
                json!(["worker", 2000, 12000])
            ]
        );
        Ok(())
    }

    /// A session of the run with a result whose events cannot be read, with no directory or with
    /// its capture left beside an unsealed directory, makes its kind's turn counts UNKNOWN (null)
    /// and the 429 list incomplete, never a lower count.
    #[test]
    fn thread_trial_marks_the_turns_of_an_unread_session_unknown() -> Result<()> {
        for unread in ["missing", "beside"] {
            let rig = review_rig(Some(1))?;
            std::fs::write(rig.root.join("review-events"), RATE_LIMITED_REVIEW_EVENTS)?;
            std::fs::write(rig.root.join("review-unread"), unread)?;
            let out = rig.run(false, false)?;
            succeeded(&out)?;
            let summary = rig.json("summary.json")?;
            let run = summary.pointer("/runs/B").context("no run B")?;
            assert_eq!(
                run.get("turns_unread"),
                Some(&json!(["trial-B.r1v1"])),
                "{unread}"
            );
            for field in ["model_turns", "rate_limited", "input_per_minute"] {
                assert_eq!(
                    run.pointer(&format!("/{field}/review")),
                    Some(&Value::Null),
                    "{unread} {field}: {run}"
                );
            }
            assert_eq!(
                run.get("rate_limit_answers_complete"),
                Some(&json!(false)),
                "{unread}"
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(
                    "thread-trial: run B: trial-B.r1v1 has no readable events; its turns are UNKNOWN"
                ),
                "{unread}"
            );
            // The sessions that were read keep their counts.
            assert_eq!(
                run.pointer("/rate_limited/worker"),
                Some(&json!(0)),
                "{unread}"
            );
        }
        // A 429's run-wide minute sums: null while an unread session's interval overlaps the 60
        // seconds up to it, or when an unread session has no interval; exact otherwise.
        let worker_429 = concat!(
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":100000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":1000}}}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":125000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
        );
        let review_429 = concat!(
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":120000,\"stopReason\":\"toolUse\",\"usage\":{\"input\":1000,\"output\":10,\"cacheWrite\":0,\"cacheRead\":9000}}}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"timestamp\":130000,\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"rate limit\"}}\n"
        );
        for (interval, expected) in [
            (r#"{"started":100,"ended":220}"#, json!([null, null])),
            (r#"{"started":1000,"ended":1100}"#, json!([1000, 2000])),
            (r#"{"started":null,"ended":null}"#, json!([null, null])),
            (r#"{"started":125,"ended":200}"#, json!([null, null])),
            (r#"{"started":10,"ended":65}"#, json!([null, null])),
            (r#"{"started":126,"ended":200}"#, json!([1000, 2000])),
            (r#"{"started":10,"ended":64}"#, json!([1000, 2000])),
        ] {
            let rig = review_rig(Some(1))?;
            std::fs::write(rig.root.join("worker-events-trial-B"), worker_429)?;
            std::fs::write(rig.root.join("review-events"), review_429)?;
            std::fs::write(rig.root.join("review-unread"), "missing")?;
            std::fs::write(rig.root.join("review-interval"), interval)?;
            let out = rig.run(false, false)?;
            if interval.contains("null") {
                // thread-report.sh refuses a result with no interval, so the trial fails its cost
                // report and still writes the summary.
                assert!(String::from_utf8_lossy(&out.stderr)
                    .contains("thread-trial: run B has an incomplete cost report"));
            } else {
                succeeded(&out)?;
            }
            let summary = rig.json("summary.json")?;
            let answers = summary
                .pointer("/runs/B/rate_limit_answers")
                .and_then(Value::as_array)
                .context("no 429 answers")?;
            let worker = answers
                .iter()
                .find(|a| a.get("kind") == Some(&json!("worker")))
                .context("no worker 429")?;
            assert_eq!(
                json!([
                    worker.get("uncached_per_minute"),
                    worker.get("total_per_minute")
                ]),
                expected,
                "{interval}: {worker}"
            );
        }
        // Control: every session read, nothing unknown.
        let rig = review_rig(Some(1))?;
        std::fs::write(rig.root.join("review-events"), RATE_LIMITED_REVIEW_EVENTS)?;
        succeeded(&rig.run(false, false)?)?;
        let summary = rig.json("summary.json")?;
        assert_eq!(summary.pointer("/runs/B/turns_unread"), Some(&json!([])));
        assert_eq!(
            summary.pointer("/runs/B/rate_limit_answers_complete"),
            Some(&json!(true))
        );
        Ok(())
    }

    /// One batch writes no worker result while the others do all their threads: the results
    /// name only the threads they did, so the run is complete only against the trial's threads.
    #[test]
    fn thread_trial_marks_a_run_missing_a_batch_result_incomplete() -> Result<()> {
        let rig = Rig::new()?;
        three_batches_of_a(&rig)?;
        std::fs::write(rig.root.join("no-result-trial-A.a1"), "")?;
        let out = rig.run(false, false)?;
        let summary = rig.json("summary.json")?;
        assert_eq!(
            summary.pointer("/runs/A/done"),
            Some(&json!(5)),
            "{summary}"
        );
        assert_eq!(summary.pointer("/runs/A/complete"), Some(&json!(false)));
        assert_eq!(
            rig.json("projection.json")?.pointer("/cost_complete"),
            Some(&json!(false))
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains(
            "thread-trial: run A incomplete: 5 of 9 threads done; its per-thread cost is not a measurement"
        ));
        Ok(())
    }

    #[test]
    fn thread_trial_marks_an_incomplete_run() -> Result<()> {
        for undone in [true, false] {
            let rig = Rig::new()?;
            std::fs::write(
                rig.root.join("threads.txt"),
                "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\necho:C0EXAMPLE03/reply\necho:C0EXAMPLE04/reply\n",
            )?;
            if undone {
                std::fs::write(rig.root.join("undone-trial-A"), "echo:C0EXAMPLE04")?;
            }
            let out = rig.run(false, false)?;
            succeeded(&out)?;
            let line = "thread-trial: run A incomplete: 3 of 4 threads done; its per-thread cost is not a measurement";
            assert_eq!(
                String::from_utf8_lossy(&out.stderr).contains(line),
                undone,
                "{undone}"
            );
            assert_eq!(
                rig.json("summary.json")?.pointer("/runs/A/complete"),
                Some(&json!(!undone))
            );
            assert_eq!(
                rig.json("projection.json")?.pointer("/cost_complete"),
                Some(&json!(!undone))
            );
        }
        // A run with no session result did none of the trial's threads.
        let rig = Rig::new()?;
        std::fs::write(
            rig.root.join("threads.txt"),
            "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\necho:C0EXAMPLE03/reply\necho:C0EXAMPLE04/reply\n",
        )?;
        std::fs::write(rig.root.join("no-results"), "")?;
        let out = rig.run(false, false)?;
        assert!(String::from_utf8_lossy(&out.stderr).contains(
            "thread-trial: run A incomplete: 0 of 4 threads done; its per-thread cost is not a measurement"
        ));
        Ok(())
    }

    #[test]
    fn thread_trial_reads_every_sealed_session_attempt() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        std::fs::write(rig.root.join("two-attempts"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for name in ["events.jsonl.gz", "events.retry.jsonl.gz"] {
            assert!(
                rig.root
                    .join("out/sessions/trial-B.r1w1")
                    .join(name)
                    .is_file(),
                "{name}"
            );
        }
        let changes = std::fs::read_to_string(rig.root.join("out/changes.tsv"))?;
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        assert_eq!(
            changes
                .lines()
                .filter(|line| line.starts_with("B\ttrial-B.r1w1\t")
                    && line.contains("decisions/example.md"))
                .count(),
            2,
            "{changes}"
        );
        assert_eq!(
            reviews
                .lines()
                .filter(|line| line.starts_with("B\ttrial-B.r1w1\t"))
                .count(),
            4,
            "{reviews}"
        );
        assert_eq!(
            rig.json("summary.json")?
                .pointer("/runs/B/commits_unexplained"),
            Some(&json!(0))
        );
        Ok(())
    }

    #[test]
    fn thread_trial_reads_sealed_writes_when_a_session_result_is_missing() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        std::fs::write(rig.root.join("no-result-b"), "")?;
        let out = rig.run(false, false)?;
        assert_eq!(out.status.code(), Some(1));
        let rows = std::fs::read_to_string(rig.root.join("out/changes.tsv"))?;
        assert!(
            rows.contains("B\ttrial-B.r1w1\t-\t1\tdecisions/example.md\ttrue"),
            "{rows}"
        );
        let reviews = std::fs::read_to_string(rig.root.join("out/reviews.tsv"))?;
        assert_eq!(
            reviews
                .lines()
                .filter(|line| line.starts_with("B\ttrial-B.r1w1\t"))
                .count(),
            2,
            "{reviews}"
        );
        assert_eq!(
            rig.json("summary.json")?
                .pointer("/runs/B/commits_unexplained"),
            Some(&json!(0))
        );
        Ok(())
    }

    #[test]
    fn thread_trial_rejects_commits_attributed_to_another_run_or_no_session() -> Result<()> {
        for trailer in ["trial-B.r1w1", "outsider", ""] {
            let rig = Rig::new()?;
            std::fs::write(rig.root.join("foreign-trailer"), trailer)?;
            let out = rig.run(true, false)?;
            assert_eq!(out.status.code(), Some(1), "{trailer:?}");
            let summary = rig.json("summary.json")?;
            assert_eq!(
                summary.pointer("/runs/C/commits_unexplained"),
                Some(&json!(2)),
                "{trailer:?}"
            );
            assert_eq!(
                summary.pointer("/runs/B/commits_unexplained"),
                Some(&json!(0)),
                "{trailer:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn thread_trial_explains_a_removal_commit_from_the_sealed_event() -> Result<()> {
        for missing in [false, true] {
            let rig = Rig::new()?;
            std::fs::write(rig.root.join("remove-b"), "")?;
            if missing {
                std::fs::write(rig.root.join("no-rm-event"), "")?;
            }
            let out = rig.run(false, false)?;
            assert_eq!(
                out.status.code(),
                Some(i32::from(missing)),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                rig.json("summary.json")?
                    .pointer("/runs/B/commits_unexplained"),
                Some(&json!(i32::from(missing)))
            );
            if !missing {
                let row = evidence_row(&rig, "changes.tsv", "B\ttrial-B.r1w1\tworker\trm:1\t")?;
                assert_eq!(row.get(4).map(String::as_str), Some("decisions/other.md"));
                assert_eq!(row.get(5).map(String::as_str), Some("true"));
            }
        }
        Ok(())
    }

    #[test]
    fn thread_trial_numbers_sealed_puts_in_attempt_order() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("distinct-attempts"), "")?;
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = std::fs::read_to_string(rig.root.join("out/changes.tsv"))?;
        assert!(
            rows.contains("B\ttrial-B.r1w1\tworker\t1\tdecisions/example.md\tfalse"),
            "{rows}"
        );
        assert!(
            rows.contains("B\ttrial-B.r1w1\tworker\t2\tdecisions/example.md\ttrue"),
            "{rows}"
        );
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
for arg do case "$arg" in */records.jsonl) printf '%s\n' "$arg" >> "$TEST_ROOT/window-scans";; esac; done
exec /usr/bin/jq "$@"
"#,
        )?;
        let out = rig.command_with_control(false, false, false)?.output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = std::fs::read_to_string(rig.root.join("out/settling.tsv"))?;
        assert_eq!(rows, concat!(
            "record\tpointer\tstored\twindow\tthread_key\teligible\tassigned\tread_route\treach\n",
            "decisions/example.md\techo:C0EXAMPLE01/reply\ty\t20261127T020000Z-0000\techo:C0EXAMPLE01\ty\ty\tnewest-200\tthread\n",
            "decisions/other.md\techo:C0EXAMPLE01/reply\ty\t20261127T020000Z-0000\techo:C0EXAMPLE01\ty\ty\tnewest-200\tthread\n"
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
            let out = rig.run(false, false)?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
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
            let out = rig.run(false, false)?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            assert_eq!(
                c3_field(&row, 17)?,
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
            let out = rig.run(false, false)?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            assert_eq!(c3_field(&row, 1)?, "meeting");
            assert_eq!(c3_field(&row, 10)?, settled);
            assert_eq!(c3_field(&row, 17)?, treatment);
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
            let out = rig.run(false, false)?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            assert_eq!(c3_field(&row, 10)?, "n");
            assert_eq!(c3_field(&row, 11)?, citation);
            assert_eq!(c3_field(&row, 17)?, treatment);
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

    #[test]
    fn c3_table_empty_population_is_unknown() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("settling.txt"), "")?;
        let out = rig.command_with_control(false, false, false)?.output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = std::fs::read_to_string(rig.root.join("out/c3.tsv"))?;
        assert_eq!(rows.lines().count(), 1, "{rows}");
        assert!(String::from_utf8_lossy(&out.stdout)
            .contains("C3 mechanical UNKNOWN: control held 0/0"));
        Ok(())
    }

    #[test]
    fn c3_table_empty_population_does_not_hide_second_run_commits() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("settling.txt"), "")?;
        let out = rig.command_with_control(true, false, false)?.output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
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
    fn c3_table_reports_reviews_and_an_unrun_control() -> Result<()> {
        let rig = Rig::new()?;
        put_reviews(&rig)?;
        let out = rig.command_with_control(false, false, false)?.output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
        assert_eq!(c3_field(&row, 7)?, "not-run");
        assert_eq!(c3_field(&row, 12)?, "closed:settled");
        assert!(String::from_utf8_lossy(&out.stdout).contains("C3 mechanical UNKNOWN"));
        Ok(())
    }

    #[test]
    fn c3_table_includes_each_mapped_record_once() -> Result<()> {
        let rig = Rig::new()?;
        std::fs::write(rig.root.join("records.txt"), "decisions/example.md\n")?;
        std::fs::write(rig.root.join("settling.txt"), "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/example.md\techo:C0EXAMPLE01/old\ndecisions/other.md\techo:C0EXAMPLE01/reply\n")?;
        let out = rig.command_with_control(false, false, false)?.output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
        assert_eq!(c3_field(&row, 6)?, "n");
        assert_eq!(c3_field(&row, 7)?, "held");
        assert_eq!(c3_field(&row, 10)?, "n");
        assert_eq!(c3_field(&row, 11)?, "already");
        assert_eq!(c3_field(&row, 17)?, "candidate");
        Ok(())
    }

    #[test]
    fn c3_table_classifies_settled_status_by_record_type() -> Result<()> {
        for (kind, status, expected) in [
            ("commitment", "completed", "y"),
            ("question", "answered", "y"),
            ("decision", "superseded", "y"),
            ("decision", "decided", "n"),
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
            let out = rig.run(false, false)?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let row = evidence_row(&rig, "c3.tsv", "decisions/example.md\t")?;
            assert_eq!(c3_field(&row, 10)?, expected, "{kind}/{status}");
            assert_eq!(c3_field(&row, 17)?, "candidate");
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
