//! The disk the thread trial fills. Each `ctx` server over the whole share, and each local `ctx`
//! that reads threads over it, keeps its own index of the share's records, the store, in its
//! state directory: 5.04 GB on 2026-12-05, beside the trial job's 10 GiB disk. So the trial holds
//! one such store at a time. This runs the trial with the real `ctx` for every server and every
//! command, the reach stage's unit reads and the filter check among them, over a tree and a share
//! of three windows, and a stand-in for the runner and its `ctx extract` calls.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{
    remove_scratch, repo, scratch, write_executable, EXAMPLE_MODEL, EXTRACT_STAND_IN, REPLAYS,
};

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// The `ctx` the trial and the runner stand-in call: the real binary, which first notes the
/// state and data directories it is given in `ctx-env`, and, after every command but `serve`,
/// the store files under the scratch the trial makes in `store-samples`, one line a command.
/// `serve` notes the tree its server clones in `server-<the trial's port>` and becomes the
/// server, so the trial stops it by the process it started. Its local listener binds port 0;
/// a pipe reader records the address it announces for calls to the trial's fixed URLs.
const CTX: &str = r#"#!/bin/sh
set -eu
printf '%s\t%s\n' "${CTX_STATE_DIR-}" "${CTX_DATA_DIR-}" >> '@ROOT@/ctx-env'
moved() {
    main=0 windows=0
    for slot in 8181 8182; do
        if [ -f "@ROOT@/address-$slot" ]; then
            read -r pid port < "@ROOT@/address-$slot" || :
            if [ -n "${pid-}" ] && kill -0 "$pid" 2>/dev/null; then
                case "$slot" in 8181) main="$port" ;; 8182) windows="$port" ;; esac
            fi
        fi
    done
    printf '%s' "$1" | sed -e "s/127\\.0\\.0\\.1:8181/127.0.0.1:$main/g" -e "s/127\\.0\\.0\\.1:8182/127.0.0.1:$windows/g"
}
if [ "${1-}" = serve ]; then
    case "$*" in *8182*) slot=8182 ;; *) slot=8181 ;; esac
    printf '%s\n' "$CTX_MEMORY_REMOTE" > "@ROOT@/server-$slot"
    printf '%s\n' "$CTX_DATA_DIR" > "@ROOT@/server-data-$slot"
    rm -f "@ROOT@/address-$slot"
    pipe="@ROOT@/ready-$slot-$$"
    mkfifo "$pipe"
    (
        while IFS= read -r line; do
            case "$line" in
                'local-listen 127.0.0.1:'*)
                    printf '%s %s\n' "$$" "${line##*:}" > "@ROOT@/address-$slot-$$"
                    mv "@ROOT@/address-$slot-$$" "@ROOT@/address-$slot"
                    printf '%s %s\n' "$slot" "${line##*:}" >> '@ROOT@/bound-ports'
                    ;;
            esac
            printf '%s\n' "$line"
        done < "$pipe"
        rm -f "$pipe"
    ) &
    for arg do shift; set -- "$@" "$(printf '%s' "$arg" | sed -e 's/127\.0\.0\.1:818[12]/127.0.0.1:0/g')"; done
    exec '@CTX@' "$@" > "$pipe"
fi
if [ -n "${CTX_SERVER-}" ]; then CTX_SERVER="$(moved "$CTX_SERVER")"; fi
if [ -n "${CTX_SERVER_AUDIENCE-}" ]; then CTX_SERVER_AUDIENCE="$(moved "$CTX_SERVER_AUDIENCE")"; fi
for arg do shift; set -- "$@" "$(moved "$arg")"; done
status=0
'@CTX@' "$@" || status=$?
{ find '@ROOT@/tmp' -name store.sqlite3 -print 2>/dev/null | sort | tr '\n' ' '; echo; } >> '@ROOT@/store-samples'
exit "$status"
"#;

/// The runner the trial starts, standing in for run-cycle.sh. Run W commits a record to the
/// windows control's tree and moves its marker past the one window it was given. A replay notes
/// in `replayed` each thread it was given, one `<execution> <key>` a line, and runs the shared
/// stand-in for `ctx extract` on each ([`EXTRACT_STAND_IN`]), whose ledger reads and writes go
/// to the real server, with [`WRITE_RECORDS`] as its writer. With `record-probe`, run B first
/// reads `decisions/example.md`'s status through the server into `status-at-B`.
const RUNNER: &str = r#"#!/bin/sh
set -eu
if [ "$CTX_EXECUTION" = trial-W ]; then
    clone='@ROOT@/work-W'
    rm -rf "$clone"
    git clone -q "$(cat '@ROOT@/server-8182')" "$clone"
    git -C "$clone" config user.email example-person@example.org
    git -C "$clone" config user.name 'Example Person'
    printf '%s\n' --- 'type: question' 'status: deferred' 'source: echo:C0EXAMPLE01/old' --- '# Record' > "$clone/decisions/example.md"
    git -C "$clone" commit -qam W
    git -C "$clone" push -q origin main
    ctx marker advance 20261127T020000Z-0000 > /dev/null
    exit 0
fi
if [ -f '@ROOT@/window-probe' ]; then
    if [ "$CTX_EXECUTION" = trial-subset-B ]; then
        ctx thread --json echo:C0EXAMPLE01/old | jq -r '.data.threads[0].stored_messages' > '@ROOT@/count-before'
        cp -R '@ROOT@/staged-window' '@ROOT@/data/windows/20261127T040000Z-0000'
    fi
    ctx thread --json echo:C0EXAMPLE01/old | jq -r '.data.threads[0].stored_messages' > "@ROOT@/count-$CTX_EXECUTION"
fi
if [ -f '@ROOT@/marker-probe' ]; then
    ctx marker show --json | jq -cS '.data' > "@ROOT@/observed-$CTX_EXECUTION"
fi
if [ "$CTX_EXECUTION" = trial-B ] && [ -f '@ROOT@/record-probe' ]; then
    ctx record show decisions/example.md --json | jq -r '.data.frontmatter.status' > '@ROOT@/status-at-B'
fi
if [ "$CTX_EXECUTION" = trial-subset-B ] && [ -f '@ROOT@/marker-probe' ]; then
    # Exercise the exact runner guard around the first replay's work.
    . '@LEDGER@'
    status=0 pass=
    read_marker_before
    case "$(cat '@ROOT@/marker-probe')" in
      share-marker) cp '@ROOT@/changed-marker' '@ROOT@/data/marker.json' ;;
      share-page) cp '@ROOT@/changed-page' '@ROOT@/data/marker-page.json' ;;
      session-marker) cp '@ROOT@/changed-marker' "$(cat '@ROOT@/server-data-8181')/marker.json" ;;
    esac
    check_session_marker 'after the session'
    printf '%s\n' "$status" > '@ROOT@/guard-status'
    [ "$status" -eq 0 ] || exit "$status"
fi
status=0 n=1
while IFS= read -r key; do
    [ -n "$key" ] || continue
    printf '%s %s\n' "$CTX_EXECUTION" "$key" >> '@ROOT@/replayed'
    TEST_ROOT='@ROOT@' CTX_MODEL='@MODEL@' '@ROOT@/extract-stand-in' "$CTX_EXECUTION" "$n" "$key" || status=1
    n=$((n + 1))
done < "$2"
exit "$status"
"#;

/// What a thread writes when the shared stand-in extracts it, as `write-records <run> <key>
/// <force>`: thread `echo:C0EXAMPLE01` answers every open record of the tree in one change it
/// sends to the server, as `ctx extract` does, stamped `written` with the thread and the unit's
/// version and coverage, so the server commits it with its `Ctx-Thread` trailer and its own clone
/// holds the commit. Every other thread writes nothing.
const WRITE_RECORDS: &str = r#"#!/bin/sh
set -eu
[ "$2" = echo:C0EXAMPLE01 ] || exit 0
clone="$(mktemp -d '@ROOT@/work.XXXXXX')"
git clone -q "$(cat '@ROOT@/server-8181')" "$clone"
puts='[]'
for record in "$clone"/decisions/*.md; do
    grep -qx 'status: open' "$record" || continue
    sed -i 's/^status: open$/status: answered/' "$record"
    puts="$(printf '%s' "$puts" | jq -c --arg path "decisions/${record##*/}" --rawfile content "$record" '. + [{path: $path, content: $content}]')"
done
[ "$puts" != '[]' ] || exit 0
body="$(ctx --json thread --unit "$2" --replay | jq -c --argjson puts "$puts" --arg key "$2" --arg session "trial-$1" \
    '{deletes: [], puts: $puts, session: $session, thread: {key: $key, version: .data.thread_version,
      extractor: "stand-in", covered_through: .data.covered_through, outcome: "written"}}')"
read -r _ port < '@ROOT@/address-8181'
curl -fsS -X POST -H 'Content-Type: application/json' -H 'X-Ctx-Protocol: 6' --data "$body" \
    "http://127.0.0.1:$port/v1/records/change" > /dev/null
"#;

/// The graph tree at `base`: two records that cite the first message of echo thread
/// `C0EXAMPLE01` in their frontmatter, and one that cites it only in its body, as a meeting
/// record cites its calendar event; committed on `main`.
fn write_tree(base: &Path) -> Result<()> {
    std::fs::create_dir_all(base.join("decisions"))?;
    std::fs::write(
        base.join("ctx.toml"),
        "version = 1\nid = \"trial\"\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\n\
         scheme = \"echo\"\nstreams = [\"C0EXAMPLE01\", \"C0EXAMPLE02\"]\n",
    )?;
    std::fs::write(base.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    for name in ["example", "other"] {
        std::fs::write(
            base.join(format!("decisions/{name}.md")),
            "---\ntype: question\nstatus: open\nsource: echo:C0EXAMPLE01/old\n---\n# Record\n",
        )?;
    }
    std::fs::write(
        base.join("decisions/body.md"),
        "---\ntype: question\nstatus: open\n---\n# Record\n\nAsked in echo:C0EXAMPLE01/old and not \
         yet settled\n",
    )?;
    git(base, &["init", "-q", "-b", "main"])?;
    git(
        base,
        &["config", "user.email", "example-person@example.org"],
    )?;
    git(base, &["config", "user.name", "Example Person"])?;
    git(base, &["add", "."])?;
    git(base, &["commit", "-qm", "base"])
}

/// The other repository the trial overlays on its base, as a clone of the tree at `base` in
/// `overlay` whose branch `pr-5`, not `main`, holds the files the overlay names: a schema,
/// extract.toml with a filter rule, the rule's samples, the ingest notes and rules.md, and the
/// private C3 rows the trial merges, here none. Returns that branch's commit.
fn write_overlay(base: &Path, overlay: &Path) -> Result<String> {
    let cloned = Command::new("git")
        .args(["clone", "-q"])
        .arg(base)
        .arg(overlay)
        .status()?;
    ensure!(cloned.success(), "could not clone the tree for the overlay");
    git(
        overlay,
        &["config", "user.email", "example-person@example.org"],
    )?;
    git(overlay, &["config", "user.name", "Example Person"])?;
    git(overlay, &["checkout", "-q", "-b", "pr-5"])?;
    std::fs::create_dir_all(overlay.join("schemas"))?;
    std::fs::create_dir_all(overlay.join("samples"))?;
    std::fs::create_dir_all(overlay.join("trial"))?;
    for (path, text) in [
        ("schemas/meeting.yaml", "type: object\n"),
        (
            "extract.toml",
            "[meetings]\ntranscript_streams = [\"meet\"]\n\n[[filter]]\nname = \"build requests\"\n\
             channel = \"C0EXAMPLE01\"\npattern = \"^Build request:\"\n",
        ),
        (
            "samples/filter.jsonl",
            "{\"pointer\":\"echo:C0EXAMPLE01/build\",\"stream\":\"C0EXAMPLE01\",\"text\":\"Build request: the farm\",\"expect\":\"drop\"}\n\
             {\"pointer\":\"echo:C0EXAMPLE01/reply\",\"stream\":\"C0EXAMPLE01\",\"text\":\"Source message\",\"expect\":\"keep\"}\n",
        ),
        (
            "ingest-notes.md",
            "---\ntype: note\ntitle: Ingest notes\n---\nRead every thread whole.\n",
        ),
        ("rules.md", "---\ntype: rules\n---\n# Rules\n\nThe overlay's rules.\n"),
        ("trial/c3-private.txt", "# No private C3 row.\n"),
    ] {
        std::fs::write(overlay.join(path), text)?;
    }
    git(overlay, &["add", "."])?;
    git(overlay, &["commit", "-qm", "the extraction's files"])?;
    let commit = Command::new("git")
        .arg("-C")
        .arg(overlay)
        .args(["rev-parse", "HEAD"])
        .output()?;
    ensure!(commit.status.success(), "no overlay commit");
    git(overlay, &["checkout", "-q", "main"])?;
    Ok(String::from_utf8(commit.stdout)?.trim().to_owned())
}

/// The share at `data` for the tree at `base`, as the fetch writes it: three windows (the cited
/// message, a reply in its thread, a message of another thread), each with its delta, which
/// `ctx delta --write` computes in state directory `state`; the source declarations and the
/// marker, past the first window.
fn write_share(data: &Path, base: &Path, state: &Path) -> Result<()> {
    for (hour, pointer, stream, ts) in [
        (
            "01",
            "echo:C0EXAMPLE01/old",
            "C0EXAMPLE01",
            "2026-11-27T00:00:00.1Z",
        ),
        (
            "02",
            "echo:C0EXAMPLE01/reply",
            "C0EXAMPLE01",
            "2026-11-27T00:00:00.2Z",
        ),
        (
            "03",
            "echo:C0EXAMPLE02/reply",
            "C0EXAMPLE02",
            "2026-11-27T00:00:00.3Z",
        ),
    ] {
        let id = format!("20261127T{hour}0000Z-0000");
        let at = format!("2026-11-27T{hour}:00:00Z");
        let window = data.join("windows").join(&id);
        std::fs::create_dir_all(&window)?;
        std::fs::write(
            window.join("manifest.json"),
            json!({"version":1,"window":id,"generated_at":at,"window_end":at,"sources":{},
                "warnings":[],"exit_status":"ok"})
            .to_string(),
        )?;
        std::fs::write(window.join("rendered.md"), "# Trial sources\n")?;
        std::fs::write(
            window.join("records.jsonl"),
            format!(
                "{}\n",
                json!({"source":"echo","record":{"pointer":pointer,"stream":stream,
                    "thread":format!("echo:{stream}"),"ts":ts,"text":"Source message"}})
            ),
        )?;
        let delta = Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(base)
            .args(["delta", "--window", &id, "--write"])
            .env("CTX_DATA_DIR", data)
            .env("CTX_STATE_DIR", state)
            .env_remove("CTX_SERVER")
            .env_remove("CTX_LEASE_BUCKET")
            .output()?;
        ensure!(
            delta.status.success(),
            "{}",
            String::from_utf8_lossy(&delta.stderr)
        );
    }
    std::fs::write(data.join("sources.json"), r#"{"version":1,"sources":{}}"#)?;
    std::fs::write(
        data.join("marker.json"),
        json!({"version":1,"window":"20261127T010000Z-0000",
            "advanced_at":"2026-11-27T01:30:00Z","by":"example-person"})
        .to_string(),
    )?;
    Ok(())
}

/// The tree and the share of [`write_tree`] and [`write_share`], the overlay of
/// [`write_overlay`], the trial's inputs, and the stand-ins.
struct Trial {
    root: PathBuf,
    overlay_commit: String,
}

impl Trial {
    fn new() -> Result<Self> {
        let root = scratch("thread-trial-stores")?;
        for dir in ["bin", "tmp", "image-state", "s1/bin", "s1/runner"] {
            std::fs::create_dir_all(root.join(dir))?;
        }
        write_tree(&root.join("base"))?;
        let overlay_commit = write_overlay(&root.join("base"), &root.join("overlay"))?;
        let trial = Self {
            root,
            overlay_commit,
        };
        let root = &trial.root;
        // The deltas are computed outside the trial's scratch, so no store is counted for them.
        write_share(
            &root.join("data"),
            &root.join("base"),
            &root.join("fixture-state"),
        )?;
        std::fs::write(
            root.join("threads.txt"),
            "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\n",
        )?;
        std::fs::write(
            root.join("records.txt"),
            "decisions/example.md\ndecisions/other.md\ndecisions/body.md\n",
        )?;
        let ctx = CTX
            .replace("@ROOT@", &root.display().to_string())
            .replace("@CTX@", env!("CARGO_BIN_EXE_ctx"));
        let runner = RUNNER
            .replace("@ROOT@", &root.display().to_string())
            .replace("@MODEL@", EXAMPLE_MODEL)
            .replace(
                "@LEDGER@",
                &repo().join("runner/lib/ledger.sh").display().to_string(),
            );
        std::fs::copy(
            repo().join("runner/models.example.yml"),
            root.join("s1/models.yml"),
        )?;
        write_executable(&root.join("bin/ctx"), &ctx)?;
        write_executable(&root.join("s1/bin/ctx"), &ctx)?;
        write_executable(&root.join("bin/run-cycle.sh"), &runner)?;
        write_executable(&root.join("s1/runner/run-cycle.sh"), &runner)?;
        write_executable(&root.join("extract-stand-in"), EXTRACT_STAND_IN)?;
        write_executable(
            &root.join("write-records"),
            &WRITE_RECORDS.replace("@ROOT@", &root.display().to_string()),
        )?;
        Ok(trial)
    }

    fn run(&self) -> Result<Output> {
        self.run_with_settling(None)
    }

    fn run_with_settling(&self, override_map: Option<&str>) -> Result<Output> {
        let root = &self.root;
        let mut map = String::new();
        let mut c3_expected = 0_usize;
        for line in std::fs::read_to_string(root.join("records.txt"))?.lines() {
            if !line.is_empty() {
                map.push_str(line);
                map.push_str("\techo:C0EXAMPLE01/reply\n");
                c3_expected += 1;
            }
        }
        std::fs::write(root.join("settling.txt"), override_map.unwrap_or(&map))?;
        std::fs::write(root.join("joined.txt"), "")?;
        Command::new("sh")
            .arg(repo().join("runner/thread-trial.sh"))
            .arg("--tree-remote")
            .arg(root.join("base"))
            .arg("--data")
            .arg(root.join("data"))
            .arg("--threads")
            .arg(root.join("threads.txt"))
            .arg("--records")
            .arg(root.join("records.txt"))
            .arg("--c3-records")
            .arg(root.join("records.txt"))
            .arg("--c3-settling")
            .arg(root.join("settling.txt"))
            .arg("--joined-records")
            .arg(root.join("joined.txt"))
            // The C3 records are the records list, which `--c3-records` names too.
            .args(["--c3-expected", &c3_expected.to_string()])
            .arg("--overlay-remote")
            .arg(root.join("overlay"))
            .args(["--overlay-commit", &self.overlay_commit])
            .args(["--filter-samples", "samples/filter.jsonl"])
            .arg("--windows-root")
            .arg(root.join("s1"))
            .arg("--out")
            .arg(root.join("out"))
            .env(
                "PATH",
                format!("{}:{}", root.join("bin").display(), std::env::var("PATH")?),
            )
            .env("TMPDIR", root.join("tmp"))
            // The image's own state directory, as its CTX_STATE_DIR names one.
            .env("CTX_STATE_DIR", root.join("image-state"))
            .env_remove("CTX_SERVER")
            .env_remove("CTX_MEMORY")
            .env_remove("CTX_SERVER_AUDIENCE")
            .env_remove("CTX_IMPERSONATE_SA")
            .env_remove("CTX_LEASE_BUCKET")
            .env_remove("CTX_DATA_DIR")
            .output()
            .context("running thread-trial.sh")
    }

    /// Adds to the tree a GitHub source with the eligibility rule on, as the graph's is, and a
    /// record citing [`COMMIT`]; to the share, a window before the marker holding that commit,
    /// which the rule drops, as it drops every commit; and the commit to the trial's threads and
    /// the record to its records.
    fn cite_a_commit(&self) -> Result<()> {
        let (base, data) = (self.root.join("base"), self.root.join("data"));
        std::fs::write(
            base.join("ctx.toml"),
            "version = 1\nid = \"trial\"\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\n\
             scheme = \"echo\"\nstreams = [\"C0EXAMPLE01\", \"C0EXAMPLE02\"]\n[[sources]]\n\
             id = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n\
             agent_logins = [\"*-agent\"]\n",
        )?;
        // The record cites the commit and, in its body, the echo thread's first message, so the
        // echo thread's unit holds it.
        std::fs::write(
            base.join("decisions/commit.md"),
            format!(
                "---\ntype: question\nstatus: open\nsource: {COMMIT}\n---\n# Record\n\nAlso echo:C0EXAMPLE01/old\n"
            ),
        )?;
        git(&base, &["add", "."])?;
        git(&base, &["commit", "-qm", "cite a commit"])?;
        let id = "20261126T000000Z-0000";
        let window = data.join("windows").join(id);
        std::fs::create_dir_all(&window)?;
        std::fs::write(
            window.join("manifest.json"),
            json!({"version":1,"window":id,"generated_at":"2026-11-26T00:00:00Z",
                "window_end":"2026-11-26T00:00:00Z","sources":{},"warnings":[],"exit_status":"ok"})
            .to_string(),
        )?;
        std::fs::write(window.join("rendered.md"), "# Trial sources\n")?;
        std::fs::write(
            window.join("records.jsonl"),
            format!(
                "{}\n",
                json!({"source":"github","record":{"pointer":COMMIT,"stream":"example-org/tasks",
                    "ts":"2026-11-25T00:00:00Z","label":"commit","author":"example-agent",
                    "text":"docs: the model targets one configuration"}})
            ),
        )?;
        let delta = Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(&base)
            .args(["delta", "--window", id, "--write"])
            .env("CTX_DATA_DIR", &data)
            .env("CTX_STATE_DIR", self.root.join("fixture-state-commit"))
            .env_remove("CTX_SERVER")
            .env_remove("CTX_LEASE_BUCKET")
            .output()?;
        ensure!(
            delta.status.success(),
            "{}",
            String::from_utf8_lossy(&delta.stderr)
        );
        std::fs::write(
            self.root.join("threads.txt"),
            format!("echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\n{COMMIT}\n"),
        )?;
        std::fs::write(
            self.root.join("records.txt"),
            "decisions/example.md\ndecisions/other.md\ndecisions/body.md\ndecisions/commit.md\n",
        )?;
        Ok(())
    }

    /// Makes `decisions/example.md` also cite `echo:C0EXAMPLE01/older`, a message of its thread
    /// the share does not hold, and puts the echo source on the trial's PATH, so the windows
    /// control's inputs resolve that message live through server A, which keeps what it fetched.
    fn cite_a_message_the_share_lacks(&self) -> Result<()> {
        let base = self.root.join("base");
        std::fs::write(
            base.join("decisions/example.md"),
            "---\ntype: question\nstatus: open\nsource: echo:C0EXAMPLE01/old\n---\n# Record\n\n\
             Also asked in echo:C0EXAMPLE01/older\n",
        )?;
        git(&base, &["commit", "-qam", "cite an older message"])?;
        write_executable(
            &self.root.join("bin/ctx-source-echo"),
            &std::fs::read_to_string(repo().join("tests/fixtures/ctx-source-echo"))?,
        )
    }

    /// Commits `text` as the overlay's extract.toml on its branch `pr-5`, over the files of
    /// [`write_overlay`], and makes that commit the one the trial overlays.
    fn overlay_extract(&mut self, text: &str) -> Result<()> {
        let overlay = self.root.join("overlay");
        git(&overlay, &["checkout", "-q", "pr-5"])?;
        std::fs::write(overlay.join("extract.toml"), text)?;
        git(&overlay, &["commit", "-qam", "another extract.toml"])?;
        let commit = Command::new("git")
            .arg("-C")
            .arg(&overlay)
            .args(["rev-parse", "HEAD"])
            .output()?;
        ensure!(commit.status.success(), "no overlay commit");
        git(&overlay, &["checkout", "-q", "main"])?;
        String::from_utf8(commit.stdout)?
            .trim()
            .clone_into(&mut self.overlay_commit);
        Ok(())
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        let _ = remove_scratch(&self.root);
    }
}

/// A commit of example-org/tasks, which the eligibility rule drops.
const COMMIT: &str = "github:example-org/tasks@d56570d1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7";

/// An overlay whose extract.toml is the thread ingest's settings and holds no `[[filter]]` rule
/// has nothing for the filter check to judge, and its must-drop sample alone would fail the check:
/// the trial logs `no filter rule`, runs no check on the samples, and goes on to its runs.
#[test]
fn an_overlay_with_no_filter_rule_skips_the_filter_check_and_says_so() -> Result<()> {
    let mut trial = Trial::new()?;
    trial.overlay_extract("[meetings]\ntranscript_streams = [\"meet\"]\n")?;
    let out = trial.run()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    ensure!(
        out.status.success(),
        "{}\n{stdout}",
        String::from_utf8_lossy(&out.stderr)
    );
    ensure!(
        stdout.contains("thread-trial: no filter rule\n"),
        "the trial did not log that the overlay has no filter rule: {stdout}"
    );
    ensure!(
        !stdout.contains("ctx extract filter:"),
        "the trial ran the filter check: {stdout}"
    );
    ensure!(
        trial.root.join("out/summary.json").exists(),
        "the trial stopped before its runs"
    );
    Ok(())
}

/// An overlay whose extract.toml holds a `[[filter]]` rule still has it checked against the
/// samples: the trial names the count of rules, and the check's own line follows.
#[test]
fn an_overlay_with_a_filter_rule_still_runs_the_filter_check() -> Result<()> {
    let trial = Trial::new()?;
    let out = trial.run()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    ensure!(
        out.status.success(),
        "{}\n{stdout}",
        String::from_utf8_lossy(&out.stderr)
    );
    ensure!(
        stdout.contains("thread-trial: filter check: 1 rule(s)\n"),
        "the trial did not name the rules it checks: {stdout}"
    );
    ensure!(
        stdout.contains("ctx extract filter: 1 must-drop, 1 must-keep, 0 wrong"),
        "the trial did not run the filter check: {stdout}"
    );
    ensure!(
        !stdout.contains("no filter rule"),
        "the trial says the overlay has no rule: {stdout}"
    );
    Ok(())
}

/// An overlay whose extract.toml does not parse stops the trial before any server starts or any
/// run spends, naming the parse error, as `ctx rules` gives it.
#[test]
fn an_overlay_extract_toml_that_does_not_parse_stops_the_trial() -> Result<()> {
    let mut trial = Trial::new()?;
    trial.overlay_extract("[[filter]\nname = \"broken\"\n")?;
    let out = trial.run()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(
        out.status.code() == Some(1),
        "exit {:?}: {stderr}",
        out.status
    );
    ensure!(
        stderr.contains("thread-trial: the overlay's extract.toml does not parse: "),
        "the trial did not name the parse error: {stderr}"
    );
    ensure!(
        !trial.root.join("server-8181").exists(),
        "the trial started a server"
    );
    Ok(())
}

/// An overlay whose extract.toml parses as TOML but is not the thread ingest's settings, which
/// thread --unit refuses (a zone that is no IANA name, a key the settings type does not know),
/// stops the trial before any server starts, naming ctx's own reason. Control: the overlay with no
/// filter rule, whose settings are valid, goes on
/// ([`an_overlay_with_no_filter_rule_skips_the_filter_check_and_says_so`]).
#[test]
fn an_overlay_extract_toml_that_is_not_the_settings_stops_the_trial() -> Result<()> {
    for (text, reason) in [
        (
            "[meetings]\ntranscript_streams = [\"meet\"]\nzone = \"America/Los Angeles\"\n",
            "America/Los Angeles is no IANA time zone name",
        ),
        ("[tierz]\nemail_domains = [\"example.org\"]\n", "tierz"),
    ] {
        let mut trial = Trial::new()?;
        trial.overlay_extract(text)?;
        let out = trial.run()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(
            out.status.code() == Some(1),
            "{text:?}: exit {:?}: {stderr}",
            out.status
        );
        ensure!(
            stderr.contains(
                "thread-trial: the overlay's extract.toml is not the thread ingest's settings: "
            ) && stderr.contains(reason),
            "{text:?}: the trial did not name the settings error: {stderr}"
        );
        ensure!(
            !trial.root.join("server-8181").exists(),
            "{text:?}: the trial started a server"
        );
    }
    Ok(())
}

/// Each of the trial's servers binds port 0 and announces the port it got, which the trial's
/// calls then use: server A, server B for the C3 subset, the windows control's W, and server B
/// again, restarted onto the base tree, for run B.
#[test]
fn each_trial_server_announces_the_port_it_bound() -> Result<()> {
    let trial = Trial::new()?;
    let out = trial.run()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bound = std::fs::read_to_string(trial.root.join("bound-ports"))?;
    let slots: Vec<&str> = bound
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(slot, _)| slot))
        .collect();
    ensure!(
        slots == ["8181", "8181", "8182", "8181"],
        "expected A, B, W and B again: {bound}"
    );
    Ok(())
}

/// The C3 subset runs on server B, so it reads the unit run B reads. `decisions/example.md` cites
/// `echo:C0EXAMPLE01/older`, which the share lacks, so the windows control's inputs resolve that
/// message live through server A, which keeps what it fetched; yet the unit subset-B reads for
/// the record's thread cites nothing outside the thread, as run B's does.
#[test]
fn the_c3_subset_reads_the_unit_run_b_reads() -> Result<()> {
    let trial = Trial::new()?;
    trial.cite_a_message_the_share_lacks()?;
    std::fs::write(trial.root.join("keep-units"), "")?;
    let out = trial.run()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for run in ["subset-B", "B"] {
        let path = trial.root.join(format!("unit-{run}-echo:C0EXAMPLE01.json"));
        let unit: Value = serde_json::from_slice(
            &std::fs::read(&path).with_context(|| path.display().to_string())?,
        )?;
        ensure!(
            unit.pointer("/data/thread_key") == Some(&json!("echo:C0EXAMPLE01")),
            "run {run} read no unit of the thread: {unit}"
        );
        ensure!(
            unit.pointer("/data/cited") == Some(&json!([])),
            "run {run}'s unit cites a message server A fetched live: {unit}"
        );
    }
    Ok(())
}

/// Run B starts from the base tree. Run subset-B changes `decisions/example.md` through server B,
/// and server B, restarted onto the base before run B, serves it as the base has it, `open`, when
/// run B starts.
#[test]
fn run_b_reads_the_base_tree_after_the_subset_wrote() -> Result<()> {
    let trial = Trial::new()?;
    std::fs::write(trial.root.join("record-probe"), "")?;
    let out = trial.run()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let subset = std::fs::read_to_string(trial.root.join("out/subset.tsv"))?;
    ensure!(
        subset
            .lines()
            .any(|line| line == "decisions/example.md\topen\tanswered\ty\tsettled\ty"),
        "run subset-B did not change the record: {subset}"
    );
    let status = std::fs::read_to_string(trial.root.join("status-at-B"))?;
    ensure!(
        status.trim() == "open",
        "server B served the record as {status:?} when run B started"
    );
    Ok(())
}

/// A window published after startup contains another message in an existing thread. All three
/// servers must see the two original messages, not the new one; the first count is the control
/// proving that the window present at startup is visible.
#[test]
fn trial_freezes_the_window_set_for_all_replays() -> Result<()> {
    let trial = Trial::new()?;
    stage_later_window(&trial)?;
    std::fs::write(trial.root.join("window-probe"), "")?;
    let out = trial.run()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let before = std::fs::read_to_string(trial.root.join("count-before"))?;
    ensure!(
        before.trim() == "2",
        "the original windows were not visible: {before}"
    );
    for run in REPLAYS {
        let count = std::fs::read_to_string(trial.root.join(format!("count-trial-{run}")))?;
        ensure!(
            count == before,
            "run {run} saw the later window: before {before:?}, after {count:?}"
        );
    }
    let projection: serde_json::Value =
        serde_json::from_slice(&std::fs::read(trial.root.join("out/projection.json"))?)?;
    ensure!(
        projection.pointer("/per_day/2026-11-27/new_messages") == Some(&json!(3)),
        "the projection counted the later window: {projection}"
    );
    Ok(())
}

/// A production marker advance in a run must not change the backlog projection, and the
/// projection identifies the time at which the snapshot was taken.
#[test]
fn trial_projects_the_backlog_from_its_start_snapshot() -> Result<()> {
    let trial = Trial::new()?;
    std::fs::write(trial.root.join("marker-probe"), "share-marker")?;
    std::fs::write(
        trial.root.join("changed-marker"),
        json!({
            "version":1,"window":"20261127T030000Z-0000",
            "advanced_at":"2026-11-27T03:30:00Z","by":"example-person"
        })
        .to_string(),
    )?;
    let before = chrono::Utc::now() - chrono::Duration::seconds(1);
    let out = trial.run()?;
    let after = chrono::Utc::now();
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let projection: serde_json::Value =
        serde_json::from_slice(&std::fs::read(trial.root.join("out/projection.json"))?)?;
    ensure!(
        projection.get("backlog_pairs") == Some(&json!(2)),
        "the backlog changed with the share marker: {projection}"
    );
    let timestamp = projection
        .get("snapshot_at")
        .and_then(serde_json::Value::as_str)
        .context("no snapshot_at in projection")?;
    let timestamp = chrono::DateTime::parse_from_rfc3339(timestamp)?;
    ensure!(
        timestamp >= before && timestamp <= after,
        "snapshot_at is not from this trial: {timestamp}"
    );
    Ok(())
}

fn stage_later_window(trial: &Trial) -> Result<()> {
    let root = trial.root.join("staged-data");
    let window = root.join("windows/20261127T040000Z-0000");
    std::fs::create_dir_all(&window)?;
    std::fs::write(
        window.join("manifest.json"),
        json!({
            "version":1,"window":"20261127T040000Z-0000","generated_at":"2026-11-27T04:00:00Z",
            "window_end":"2026-11-27T04:00:00Z","sources":{},"warnings":[],"exit_status":"ok"
        })
        .to_string(),
    )?;
    std::fs::write(window.join("rendered.md"), "# Later source\n")?;
    std::fs::write(
        window.join("records.jsonl"),
        format!(
            "{}\n",
            json!({
                "source":"echo","record":{"pointer":"echo:C0EXAMPLE01/new","stream":"C0EXAMPLE01",
                    "thread":"echo:C0EXAMPLE01","ts":"2026-11-27T03:00:00Z","text":"A later message"}
            })
        ),
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .arg("--memory")
        .arg(trial.root.join("base"))
        .args(["delta", "--window", "20261127T040000Z-0000", "--write"])
        .env("CTX_DATA_DIR", &root)
        .env("CTX_STATE_DIR", trial.root.join("staged-state"))
        .env_remove("CTX_SERVER")
        .env_remove("CTX_LEASE_BUCKET")
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::rename(window, trial.root.join("staged-window"))?;
    Ok(())
}
/// The real marker guard surrounds the first replay's work, in run subset-B. A production
/// marker/page change must not affect its answer, while a change of the server's own marker must
/// still fail.
#[test]
fn trial_freezes_share_marker_and_page_but_guard_catches_session_changes() -> Result<()> {
    for mode in ["session-marker", "share-page", "share-marker"] {
        let trial = Trial::new()?;
        std::fs::write(trial.root.join("marker-probe"), mode)?;
        std::fs::write(
            trial.root.join("data/marker-page.json"),
            json!({
                "version":1,"window":"20261127T020000Z-0000","worked":1,
                "last":{"ts":"2026-11-27T00:00:00.1Z","pointer":"echo:C0EXAMPLE01/old"},
                "recorded_at":"2026-11-27T01:30:00Z","by":"example-person"
            })
            .to_string(),
        )?;
        std::fs::write(
            trial.root.join("changed-marker"),
            json!({
                "version":1,"window":"20261127T020000Z-0000",
                "advanced_at":"2026-11-27T02:30:00Z","by":"example-person"
            })
            .to_string(),
        )?;
        std::fs::write(
            trial.root.join("changed-page"),
            json!({
                "version":1,"window":"20261127T020000Z-0000","worked":1,
                "last":{"ts":"2026-11-27T00:00:00.2Z","pointer":"echo:C0EXAMPLE01/reply"},
                "recorded_at":"2026-11-27T02:30:00Z","by":"example-person"
            })
            .to_string(),
        )?;
        let out = trial.run()?;
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let status = std::fs::read_to_string(trial.root.join("guard-status"))?;
        if mode == "session-marker" {
            ensure!(
                status.trim() == "1"
                    && said.contains("the session moved the marker, which only the runner moves"),
                "the session's own marker change escaped the guard: {said}"
            );
        } else {
            ensure!(
                status.trim() == "0",
                "a share {mode} change failed the call: {said}"
            );
            let first = std::fs::read(trial.root.join("observed-trial-subset-B"))?;
            let initial: serde_json::Value = serde_json::from_slice(&first)?;
            ensure!(
                initial.pointer("/marker/window") == Some(&json!("20261127T010000Z-0000"))
                    && initial.pointer("/page/last/pointer")
                        == Some(&json!("echo:C0EXAMPLE01/old")),
                "the trial did not capture the original marker and page: {initial}"
            );
            for run in ["subset-C", "B", "C", "Cprime"] {
                ensure!(
                    std::fs::read(trial.root.join(format!("observed-trial-{run}")))? == first,
                    "run {run} did not read the marker and page frozen for run subset-B: {said}"
                );
            }
        }
    }
    Ok(())
}

/// A thread with no message the eligibility rule keeps is replayed by no run: the ingest never
/// sees it, so it would cost a call in each run and count in run B's cost per thread and
/// throughput for nothing. The trial names it once, `thread-trial: thread <key> has no eligible
/// messages; not replayed`, and still replays every other thread, of the record that cites it
/// too.
#[test]
fn thread_trial_replays_no_thread_without_an_eligible_message() -> Result<()> {
    let trial = Trial::new()?;
    trial.cite_a_commit()?;
    let out = trial.run()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "the trial failed: {stdout}{stderr}");
    let replayed = std::fs::read_to_string(trial.root.join("replayed"))?;
    // The control: the replays ran, and gave the threads that have eligible messages.
    for run in ["trial-B", "trial-C", "trial-Cprime"] {
        ensure!(
            replayed.contains(&format!("{run} echo:C0EXAMPLE01\n")),
            "{run} did not replay echo:C0EXAMPLE01: {replayed}"
        );
    }
    ensure!(
        !replayed.contains(COMMIT),
        "a thread with no eligible message reached a replay:\n{replayed}"
    );
    let line = format!("thread-trial: thread {COMMIT} has no eligible messages; not replayed\n");
    ensure!(
        stdout.matches(&line).count() == 1,
        "not one line {line:?}: {stdout}"
    );
    Ok(())
}

/// A thread the share holds no message of is no thread whose messages the rule drops: no run
/// replays it, and the trial names it as such, `thread-trial: thread <key> has no stored message in
/// the share; not replayed`, not as one with no eligible messages. Control: the cited commit's
/// thread, whose stored message the rule drops, is still named as one with no eligible messages.
#[test]
fn thread_trial_names_a_thread_the_share_does_not_hold_apart_from_one_the_rule_drops() -> Result<()>
{
    let trial = Trial::new()?;
    trial.cite_a_commit()?;
    let unheld = "echo:C0EXAMPLE02/unheld";
    std::fs::write(
        trial.root.join("threads.txt"),
        format!("echo:C0EXAMPLE01/reply\necho:C0EXAMPLE02/reply\n{COMMIT}\n{unheld}\n"),
    )?;
    let out = trial.run()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "the trial failed: {stdout}{stderr}");
    let replayed = std::fs::read_to_string(trial.root.join("replayed"))?;
    ensure!(!replayed.contains(unheld), "{replayed}");
    for line in [
        format!("thread-trial: thread {unheld} has no stored message in the share; not replayed\n"),
        format!("thread-trial: thread {COMMIT} has no eligible messages; not replayed\n"),
    ] {
        ensure!(
            stdout.matches(&line).count() == 1,
            "not one line {line:?}: {stdout}"
        );
    }
    ensure!(
        !stdout.contains(&format!("thread {unheld} has no eligible messages")),
        "{stdout}"
    );
    Ok(())
}

/// At no moment does the trial hold two stores of the whole share: the servers before and after
/// the reset to the base commit index the share once between them, and the record threads the
/// last step compares come from a server, not from a third index. The count is read after every
/// `ctx` command the trial and its runner run. A store is of the whole share when the `ctx` that
/// made its state directory was given the share as its data directory; the store's directory is
/// `<state directory>/<tree id>`.
#[test]
fn thread_trial_keeps_one_store_of_the_whole_share_at_a_time() -> Result<()> {
    let trial = Trial::new()?;
    let out = trial.run()?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    ensure!(out.status.success(), "the trial failed: {said}");
    // Server A and B index the same full-share view, not W's smaller windows control.
    let share = PathBuf::from(std::fs::read_to_string(trial.root.join("server-data-8181"))?.trim());
    let env = std::fs::read_to_string(trial.root.join("ctx-env"))?;
    let whole: HashSet<PathBuf> = env
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(state, data)| !state.is_empty() && Path::new(data) == share)
        .map(|(state, _)| PathBuf::from(state))
        .collect();
    let samples = std::fs::read_to_string(trial.root.join("store-samples"))?;
    let counts: Vec<usize> = samples
        .lines()
        .map(|line| {
            line.split_whitespace()
                .filter(|store| {
                    Path::new(store)
                        .parent()
                        .and_then(Path::parent)
                        .is_some_and(|state| whole.contains(state))
                })
                .count()
        })
        .collect();
    // The control: a count that never saw one store of the share could not have seen two.
    ensure!(
        counts.iter().any(|&count| count > 0),
        "no command saw a store of the whole share, so this count could not fail \
         (state directories over the share: {whole:?}): {samples}"
    );
    let peak = counts.iter().copied().max().unwrap_or_default();
    ensure!(
        peak == 1,
        "the trial held {peak} stores of the whole share at once (state directories over the \
         share: {whole:?}):\n{samples}"
    );
    Ok(())
}

/// A settling commit, which has no eligible message and so no unit of its own, reaches the
/// record that cites it through the unit of the record's echo thread, which holds the record and
/// the commit as an excerpt the record cites, as the real server builds the unit.
#[test]
fn trial_reports_a_stored_ineligible_commit_through_a_citing_record() -> Result<()> {
    let trial = Trial::new()?;
    trial.cite_a_commit()?;
    let map = format!("decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/other.md\techo:C0EXAMPLE01/reply\ndecisions/body.md\techo:C0EXAMPLE01/reply\ndecisions/commit.md\t{COMMIT}\n");
    let out = trial.run_with_settling(Some(&map))?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = std::fs::read_to_string(trial.root.join("out/settling.tsv"))?;
    assert!(
        rows.lines().any(|line| line
            == format!(
            "decisions/commit.md\t{COMMIT}\ty\t20261126T000000Z-0000\t{COMMIT}\tn\tn\tcited\tcited\t-\techo:C0EXAMPLE01"
        )),
        "{rows}"
    );
    Ok(())
}

/// The same commit does not reach a record that does not cite it, though the echo thread's unit
/// holds the record and the commit as another record's excerpt: the trial stops before any run.
#[test]
fn trial_refuses_a_stored_ineligible_commit_not_cited_by_the_record() -> Result<()> {
    let trial = Trial::new()?;
    trial.cite_a_commit()?;
    let map = format!("decisions/example.md\t{COMMIT}\ndecisions/other.md\techo:C0EXAMPLE01/reply\ndecisions/body.md\techo:C0EXAMPLE01/reply\ndecisions/commit.md\techo:C0EXAMPLE01/reply\n");
    let out = trial.run_with_settling(Some(&map))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains(&format!("decisions/example.md\t{COMMIT}\ty\t20261126T000000Z-0000\t{COMMIT}\tn\tn\tnone:ineligible\tnone\t-\t-")), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains(&format!("C3 record decisions/example.md has no settling message its extraction reads ({COMMIT} ineligible)")), "stdout:\n{stdout}\nstderr:\n{stderr}");
    Ok(())
}
