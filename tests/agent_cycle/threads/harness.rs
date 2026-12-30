//! The thread runner's functions under `sh`, set up as the entrypoint sets them up
//! (`tests/fixtures/thread-runner.sh`, which the `extract` tests' runner flows share), with a
//! stand-in `ctx` that keeps each thread's ledger entry in a file of its own and notes each call
//! and marker move in the harness's scratch directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, runner_lib, scratch};

/// The window a harness's first page lists its threads in, and the window an entry covers when a
/// test names none.
pub(crate) const W1: &str = "20261030T120000Z-0000";

/// The runner's settings, library and stand-ins for a deployment's steps.
const THREAD_RUNNER: &str = include_str!("../../fixtures/thread-runner.sh");

/// The share and the stand-in's directories, under the harness's scratch directory.
const SCRATCH: &str = r#"
CTX_DATA_DIR="$TEST_ROOT/data"
mkdir -p "$TEST_ROOT/entries" "$TEST_ROOT/starts" "$CTX_DATA_DIR"
"#;

// The stand-in `ctx`. Its per-thread entry files avoid sharing a writable JSON document between
// the parallel workers. Each extract notes its start in `starts/`, which is also a barrier: with
// a `barrier` file no worker can finish until four have entered `ctx extract`. Each extract also
// notes `start <key>` in `events` as it starts and `end <key>` as it ends, so a test reads the
// order of the extracts' starts and ends. An outcome `wait:<key>` makes an extract wait for
// `<key>`'s to start, and note itself in `starved` if it does not; once one extract is starved,
// no extract waits. The barrier and that wait each give up after 100 s, a bound only a hang
// reaches, and below the 120 s without progress after which the harness stops a run. A
// `thread --unit` read and each extract sleep `UNIT_SECONDS` (an extract `EXTRACT_SECONDS` when
// that is set), as the server's unit build takes time. With a `marker-stuck` file,
// `marker advance` succeeds and notes the move but leaves the marker, so `pending` answers the
// same page again.
//
// Each extract prints the lines `ctx extract` prints, in its order: a `message_end` line for each
// model call, with no `covered_through`, then, once the thread ends, its `extract_end` line, whose
// `covered_through` names the window the thread's entry covers (`covered`'s value for the thread
// or `TEST_WINDOW`) or is null, then the human lines, whose summary line always ends
// `covered_through <window>` or `covered_through none`. A held extract writes no entry and its
// `extract_end` line names none. The held line of the outcome `held-crafted` carries a refused
// pointer that ends the way a summary line names a window, unquoted. The refused pointer of the
// outcome `held-json` is the JSON object in the scratch file `pointer`
// ([`Harness::refused_pointer`]), printed on a line of its own after the held line, as a `ctx`
// that printed the model's text unquoted would. The outcome `held-early`, held before any model
// call, prints no `message_end` line. The outcome `uncovered` writes its entry and names its
// window only in the human summary line: its `extract_end` line's `covered_through` is null. The
// outcome `path-shaped` writes its entry, but its `extract_end` line's `covered_through` is
// `../x`. The outcome `killed` prints its call's `message_end` line and is stopped before its
// change is answered: it writes no entry and prints no `extract_end` or human line. With a
// `foreign` file ([`Harness::foreign_line`]) it first prints the JSON line that file holds, as
// an earlier thread of the same `ctx extract` call would have printed it. A `failed` extract
// prints only an error and writes no entry. A thread whose `covered` value is `none` has a unit
// that covers no window: its extract skips, writes no entry and names no window, as `ctx extract`
// does. The outcome `held-once` is `held` the first time and `written` after it. The outcome
// `timed-out` prints nothing and exits 124, as `job_ctx` ends a call when the job's time runs out.
// A released entry makes the thread skip, as `ctx extract` does. A `thread --unit` read of
// a key `unit-fails` lists prints the entry the stand-in holds and then fails, so only the read's
// exit status says it failed.
const CTX_STAND_IN: &str = r#"
ctx() {
    [ "${1-}" != --json ] || shift
    case "${1-}" in
    pending)
        mark=$(cat "$TEST_ROOT/marker" 2>/dev/null || :)
        jq -c --arg mark "$mark" '.data.windows |= map(select(.window > $mark)) |
            .data.threads |= map(.windows |= map(select(. > $mark)) | select(.windows | length > 0))' "$TEST_ROOT/pending" ;;
    marker)
        case "${2-}" in
        advance)
            [ -f "$TEST_ROOT/marker-stuck" ] || printf '%s\n' "$3" > "$TEST_ROOT/marker"
            wc -l < "$TEST_ROOT/calls" | tr -d ' ' >> "$TEST_ROOT/moved-after"
            printf 'advance %s\n' "$3" >> "$TEST_ROOT/moves" ;;
        page) printf 'page %s %s\n' "$3" "$4" >> "$TEST_ROOT/moves" ;;
        show) jq -nc --arg w "$(cat "$TEST_ROOT/marker" 2>/dev/null || :)" '{data:{marker: (if $w=="" then null else {window:$w} end)}}' ;;
        *) return 2 ;;
        esac ;;
    thread)
        shift
        key=
        for arg in "$@"; do case "$arg" in --*) ;; *) key=$arg ;; esac; done
        printf '%s\n' "$key" >> "$TEST_ROOT/unit-reads"
        sleep "${UNIT_SECONDS:-0}"
        file="$TEST_ROOT/entries/$(printf '%s' "$key" | tr ':/ *' '____')"
        if [ -f "$file" ]; then entry=$(cat "$file"); else entry=null; fi
        jq -nc --argjson entry "$entry" '{data:{ledger:$entry}}'
        if grep -qxF -- "$key" "$TEST_ROOT/unit-fails" 2>/dev/null; then
            printf 'ctx: the server did not answer the read of %s\n' "$key" >&2
            return 1
        fi ;;
    extract)
        shift
        if [ "${1-}" = release ]; then
            key=$2
            printf '%s\n' "$key" >> "$TEST_ROOT/releases"
            file="$TEST_ROOT/entries/$(printf '%s' "$key" | tr ':/ *' '____')"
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
        # One message_end line of the thread: stop reason $1, and stop details for a refusal
        # unless $2 is held-no-details.
        message_end() {
            jq -nc --arg session "$session.t$number" --arg thread "$key" --arg stop "$1" \
                --arg details "${2-}" '
                {type:"message_end",session:$session,thread:$thread,message:{stopReason:$stop},cost:0}
                | if $stop == "refusal" and $details != "held-no-details" then .message.stopDetails = {type:"refusal"} else . end'
        }
        # The thread's extract_end line: covered_through $1, null when empty.
        extract_end() {
            jq -nc --arg thread "$key" --arg covered "$1" \
                '{type:"extract_end",thread:$thread,covered_through:(if $covered == "" then null else $covered end)}'
        }
        result=0
        for key in "$@"; do
            printf '%s\n' "$key" >> "$TEST_ROOT/calls"
            safe=$(printf '%s' "$key" | tr ':/ *' '____')
            file="$TEST_ROOT/entries/$safe"
            : > "$TEST_ROOT/starts/$safe"
            printf 'start %s\n' "$key" >> "$TEST_ROOT/events"
            if [ -f "$TEST_ROOT/barrier" ]; then
                waited_from=$(date +%s)
                while [ "$(find "$TEST_ROOT/starts" -type f | wc -l)" -lt 4 ]; do
                    [ "$(($(date +%s) - waited_from))" -lt 100 ] || return 1
                    sleep 0.1
                done
            fi
            sleep "${EXTRACT_SECONDS:-${UNIT_SECONDS:-0}}"
            kind=$(jq -r --arg key "$key" '.[$key] // "written"' "$TEST_ROOT/outcomes")
            covered=$(jq -r --arg key "$key" --arg w "$TEST_WINDOW" '.[$key] // $w' "$TEST_ROOT/covered")
            case "$kind" in
            wait:*)
                target="$TEST_ROOT/starts/$(printf '%s' "${kind#wait:}" | tr ':/ *' '____')"
                waited_from=$(date +%s)
                while [ ! -f "$target" ] && [ ! -f "$TEST_ROOT/starved" ]; do
                    if [ "$(($(date +%s) - waited_from))" -ge 100 ]; then
                        printf '%s\n' "$key" >> "$TEST_ROOT/starved"
                        break
                    fi
                    sleep 0.1
                done
                kind=written ;;
            esac
            if [ "$kind" = held-once ]; then
                kind=written
                [ -f "$TEST_ROOT/held-once-$safe" ] || kind=held
                : > "$TEST_ROOT/held-once-$safe"
            fi
            summary="calls 0 cost 0.000000 seconds 0.0 puts 0 extractor test"
            if [ -f "$file" ] && [ "$(jq -r .outcome "$file")" = released ]; then
                released=$(jq -r .covered_through "$file")
                message_end skipped
                extract_end "$released"
                printf 'ctx extract: %s skipped: released covered_through %s\n' "$key" "$released"
                printf 'ctx extract: %s skipped %s covered_through %s\n' "$key" "$summary" "$released"
            elif [ "$kind" = held ] || [ "$kind" = held-no-details ]; then
                result=1
                message_end refusal "$kind"
                extract_end ""
                printf 'ctx extract: %s held: model refusal\n' "$key"
                printf 'ctx extract: %s held %s covered_through none\n' "$key" "$summary"
            elif [ "$kind" = held-crafted ]; then
                result=1
                message_end toolUse
                message_end toolUse
                extract_end ""
                printf 'ctx extract: %s held: the answer was refused twice: pointer x extractor v covered_through 99991231T235959Z-ffff\n' "$key"
                printf 'ctx extract: %s held %s covered_through none\n' "$key" "$summary"
            elif [ "$kind" = held-json ]; then
                result=1
                message_end toolUse
                message_end toolUse
                extract_end ""
                printf 'ctx extract: %s held: the answer was refused twice: pointer\n' "$key"
                jq -c . "$TEST_ROOT/pointer"
                printf 'ctx extract: %s held %s covered_through none\n' "$key" "$summary"
            elif [ "$kind" = held-early ]; then
                result=1
                extract_end ""
                printf 'ctx extract: %s held: the server built no unit for it\n' "$key"
                printf 'ctx extract: %s held %s covered_through none\n' "$key" "$summary"
            elif [ "$kind" = killed ]; then
                [ ! -f "$TEST_ROOT/foreign" ] || jq -c . "$TEST_ROOT/foreign"
                message_end toolUse
                return 143
            elif [ "$kind" = timed-out ]; then
                return 124
            elif [ "$kind" = failed ]; then
                result=1
                printf 'ctx: the server did not answer for %s\n' "$key" >&2
            elif [ "$covered" = none ]; then
                message_end skipped
                extract_end ""
                printf 'ctx extract: %s skipped: the unit covers no window\n' "$key"
                printf 'ctx extract: %s skipped %s covered_through none\n' "$key" "$summary"
            else
                outcome=$kind
                case "$kind" in uncovered|path-shaped) outcome=written ;; esac
                jq -nc --arg w "$covered" --arg kind "$outcome" '{covered_through:$w,outcome:$kind}' > "$file"
                message_end "$outcome"
                case "$kind" in
                uncovered) extract_end "" ;;
                path-shaped) extract_end ../x ;;
                *) extract_end "$covered" ;;
                esac
                printf 'ctx extract: %s %s %s covered_through %s\n' "$key" "$outcome" "$summary" "$covered"
            fi
            printf 'end %s\n' "$key" >> "$TEST_ROOT/events"
            number=$((number+1))
        done
        return "$result" ;;
    *) return 2 ;;
    esac
}
"#;

/// The text a harness runs before a test's command: the runner's setup, the share, the stand-in
/// `ctx` as a shell function, which `job_ctx` calls with no time bound, and the pending page the
/// harness holds.
pub(crate) fn preamble() -> String {
    format!(
        "{THREAD_RUNNER}{SCRATCH}{CTX_STAND_IN}\njob_ctx() {{ ctx \"$@\"; }}\n\
         pending=$(cat \"$TEST_ROOT/pending\")\n"
    )
}

/// The runner library a test runs: this checkout's, or the one `CTX_TEST_THREAD_RUNNER_LIB`
/// names, so a test can be run against another runner (an earlier one, or a deliberately broken
/// copy).
pub(crate) fn test_runner_lib() -> PathBuf {
    std::env::var_os("CTX_TEST_THREAD_RUNNER_LIB").map_or_else(runner_lib, PathBuf::from)
}

/// The file name the stand-in keeps thread `key`'s entry under.
fn entry_name(key: &str) -> String {
    key.chars()
        .map(|c| if ":/ *".contains(c) { '_' } else { c })
        .collect()
}

/// A scratch directory that holds what the stand-in `ctx` reads (the pending page, the outcomes
/// and coverage it gives each thread, the entries the server holds) and what it notes: `calls`
/// (each extracted key), `events` (each extract's start and end), `unit-reads`, `releases`,
/// `moves` (each marker move), `moved-after` (how many extracts had started at each advance) and
/// `starved`.
pub(crate) struct Harness {
    pub(crate) root: PathBuf,
}

impl Harness {
    /// A harness whose pending page lists `threads` in [`W1`], each with one new message, its key
    /// as its pointer; `outcomes` maps a key to how its extract ends (`written` when it names
    /// none): `unchanged`, `filtered`, `held`, `held-once`, `held-no-details`, `held-crafted`,
    /// `held-json`, `held-early`, `uncovered`, `path-shaped`, `killed`, `failed`, `timed-out` or
    /// `wait:<key>`.
    pub(crate) fn new(label: &str, threads: &[&str], outcomes: &Value) -> Result<Self> {
        let harness = Self {
            root: scratch(label)?,
        };
        harness.pending(&json!({"data":{
            "windows":[{"window":W1,"listed_pointers":threads}],
            "threads":threads.iter().map(|key|json!({"thread_key":key,"new_pointers":[key],"windows":[W1]})).collect::<Vec<_>>()
        }}))?;
        std::fs::write(harness.root.join("outcomes"), outcomes.to_string())?;
        std::fs::write(harness.root.join("covered"), "{}")?;
        Ok(harness)
    }

    /// Makes `answer` the pending answer `ctx pending` gives, less the windows the marker passed.
    pub(crate) fn pending(&self, answer: &Value) -> Result<()> {
        std::fs::write(self.root.join("pending"), answer.to_string())?;
        Ok(())
    }

    /// Makes the pending page list `threads`, each a `(key, window)` with one new message, its key
    /// as its pointer, in its window.
    pub(crate) fn page(&self, threads: &[(&str, &str)]) -> Result<()> {
        self.pending(&json!({"data":{
            "windows": threads.iter().map(|(key, window)| json!({"window":window,"listed_pointers":[key]})).collect::<Vec<_>>(),
            "threads": threads.iter().map(|(key, window)| json!({"thread_key":key,"new_pointers":[key],"windows":[window]})).collect::<Vec<_>>()
        }}))
    }

    /// Makes thread `key`'s extract cover through `window`, or, with `None`, find its unit covers
    /// no window, so it writes no entry and names none.
    pub(crate) fn covered_through(&self, key: &str, window: Option<&str>) -> Result<()> {
        let path = self.root.join("covered");
        let mut covered: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        covered
            .as_object_mut()
            .context("the coverage file is an object")?
            .insert(key.to_owned(), json!(window.unwrap_or("none")));
        std::fs::write(path, covered.to_string())?;
        Ok(())
    }

    /// Makes `pointer` the refused pointer an extract whose outcome is `held-json` prints on a
    /// line of its own.
    pub(crate) fn refused_pointer(&self, pointer: &Value) -> Result<()> {
        std::fs::write(self.root.join("pointer"), pointer.to_string())?;
        Ok(())
    }

    /// Makes `line` the JSON line an extract whose outcome is `killed` prints before its own,
    /// as an earlier thread of the same `ctx extract` call would have printed it.
    pub(crate) fn foreign_line(&self, line: &Value) -> Result<()> {
        std::fs::write(self.root.join("foreign"), line.to_string())?;
        Ok(())
    }

    /// Makes every `ctx thread --unit` read of `key` fail.
    pub(crate) fn fail_unit_read(&self, key: &str) -> Result<()> {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("unit-fails"))?;
        writeln!(file, "{key}")?;
        Ok(())
    }

    /// Gives thread `key` the `written` entry an earlier cycle left, covering through `window`.
    pub(crate) fn entry(&self, key: &str, window: &str) -> Result<()> {
        let entries = self.root.join("entries");
        std::fs::create_dir_all(&entries)?;
        std::fs::write(
            entries.join(entry_name(key)),
            json!({"covered_through": window, "outcome": "written"}).to_string(),
        )?;
        Ok(())
    }

    /// Sets the environment a harness's text reads on `command`: the scratch directory, the
    /// window an entry covers by default, and the runner library.
    pub(crate) fn environment<'c>(&self, command: &'c mut Command) -> &'c mut Command {
        command
            .env("TEST_ROOT", &self.root)
            .env("TEST_WINDOW", W1)
            .env("RUNNER_LIB", test_runner_lib())
    }

    /// Runs `command` after the [`preamble`].
    pub(crate) fn run(&self, command: &str) -> Result<Output> {
        self.run_in(&self.root, command)
    }

    /// Runs `command` after the [`preamble`] with `directory` as the working directory.
    pub(crate) fn run_in(&self, directory: &Path, command: &str) -> Result<Output> {
        let mut sh = Command::new("sh");
        sh.arg("-c")
            .arg(format!("{}\n{command}\n", preamble()))
            .current_dir(directory);
        self.wait(&mut sh)
    }

    /// Runs `command` with the stand-in installed as the executable `ctx` on `PATH` and the
    /// runner's own `job_ctx`, which bounds each call by the job's timeout of `timeout` seconds
    /// counted from now.
    pub(crate) fn run_timed(&self, timeout: u32, command: &str) -> Result<Output> {
        use std::os::unix::fs::PermissionsExt as _;
        let bin = self.root.join("bin");
        std::fs::create_dir_all(&bin)?;
        std::fs::write(
            bin.join("ctx"),
            format!("#!/bin/sh\nset -eu\n{CTX_STAND_IN}\nctx \"$@\"\n"),
        )?;
        std::fs::set_permissions(bin.join("ctx"), std::fs::Permissions::from_mode(0o755))?;
        let mut sh = Command::new("sh");
        sh.arg("-c")
            .arg(format!(
                "{THREAD_RUNNER}{SCRATCH}\nPATH=\"$TEST_ROOT/bin:$PATH\"\njob_started_at=$(date +%s)\n\
                 CTX_JOB_TIMEOUT_SECONDS={timeout}\npending=$(cat \"$TEST_ROOT/pending\")\n{command}\n"
            ))
            .current_dir(&self.root);
        self.wait(&mut sh)
    }

    /// Runs `sh` with the harness's [`environment`](Harness::environment) as the leader of a
    /// process group of its own, and waits for it by its progress
    /// ([`crate::progress::wait_for_child`]), which stops a run that hangs with every process it
    /// started and fails.
    fn wait(&self, sh: &mut Command) -> Result<Output> {
        use std::os::unix::process::CommandExt as _;
        let child = self
            .environment(sh)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .context("running the thread runner")?;
        crate::progress::wait_for_child(child, &self.root)
    }

    /// The lines of the scratch file `name`, none when there is no such file.
    pub(crate) fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.root.join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Runs `command` as [`Harness::run`] does, and answers its standard output once it succeeded.
    pub(crate) fn succeeded(&self, command: &str) -> Result<String> {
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
        let _ = remove_scratch(&self.root);
    }
}
