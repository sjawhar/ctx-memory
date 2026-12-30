//! Repository paths and scratch directories that more than one agent cycle check uses.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{ensure, Context as _, Result};

static NEXT_SCRATCH: AtomicUsize = AtomicUsize::new(0);

pub(super) fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// The text of `runner/<name>`, the ingest runner this repository ships.
pub(super) fn runner(name: &str) -> Result<String> {
    let path = repo().join("runner").join(name);
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

/// The runner's library in this checkout, `runner/lib`, which `run-cycle.sh` sources and includes
/// from the directory `lib` beside it; the functions a test runs read their jq programs from it.
pub(super) fn runner_lib() -> PathBuf {
    repo().join("runner/lib")
}

/// The files of the runner's library, as `run-cycle.sh`'s `RUNNER_LIBRARY` names them.
pub(super) fn runner_library() -> Result<Vec<String>> {
    let script = runner("run-cycle.sh")?;
    let line = script
        .lines()
        .find_map(|line| line.strip_prefix("RUNNER_LIBRARY="))
        .context("run-cycle.sh names no RUNNER_LIBRARY")?;
    Ok(line
        .trim_matches('"')
        .split_whitespace()
        .map(str::to_owned)
        .collect())
}

/// Installs `script` as `dir/run-cycle.sh`, executable, with this checkout's runner library beside
/// it in `dir/lib`, closed to writes as the image keeps it. A library already there stays.
pub(super) fn install_runner(dir: &Path, script: &str) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    write_executable(&dir.join("run-cycle.sh"), script)?;
    let lib = dir.join("lib");
    if lib.exists() {
        return Ok(());
    }
    std::fs::create_dir(&lib)?;
    for entry in std::fs::read_dir(runner_lib())? {
        let entry = entry?;
        let copy = lib.join(entry.file_name());
        std::fs::copy(entry.path(), &copy)?;
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o444))?;
    }
    std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o555))?;
    Ok(())
}

/// The runner's shell code, each file as `(name, text)`: `run-cycle.sh`, then each shell file of
/// its library (`lib/<name>.sh`) in the order `RUNNER_LIBRARY` names them.
pub(super) fn runner_scripts() -> Result<Vec<(String, String)>> {
    let mut scripts = vec![("run-cycle.sh".to_owned(), runner("run-cycle.sh")?)];
    for name in runner_library()? {
        if Path::new(&name).extension().is_some_and(|e| e == "sh") {
            let text = runner(&format!("lib/{name}"))?;
            scripts.push((format!("lib/{name}"), text));
        }
    }
    Ok(scripts)
}

/// The whole of the runner's shell code, `run-cycle.sh` and its library's shell files one after
/// the other, for a test that reads what the runner does from its text.
pub(super) fn runner_code() -> Result<String> {
    Ok(runner_scripts()?
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n"))
}

/// The shell function `name` of `script`, from its `name() {` line to the first line that is `}`,
/// or none when `script` does not define it.
pub(super) fn function_in(script: &str, name: &str) -> Result<Option<String>> {
    let opening = format!("{name}() {{");
    let mut function = Vec::new();
    for line in script
        .lines()
        .skip_while(|line| !line.starts_with(&opening))
    {
        function.push(line);
        if line == "}" {
            break;
        }
    }
    if function.is_empty() {
        return Ok(None);
    }
    ensure!(
        function.last() == Some(&"}"),
        "the {name} function does not end"
    );
    Ok(Some(function.join("\n")))
}

/// The shell function `name` of the runner (`run-cycle.sh` or a shell file of its library)
/// ([`function_in`]), so a test can run the script's own code with `sh`. A name the runner
/// defines in more than one place is an error.
pub(super) fn script_function(name: &str) -> Result<String> {
    let mut found = Vec::new();
    for (file, script) in runner_scripts()? {
        if let Some(function) = function_in(&script, name).with_context(|| file.clone())? {
            found.push((file, function));
        }
    }
    ensure!(
        found.len() <= 1,
        "the runner defines {name} in {:?}",
        found.iter().map(|(file, _)| file).collect::<Vec<_>>()
    );
    found
        .pop()
        .map(|(_, function)| function)
        .with_context(|| format!("the runner has no {name} function"))
}

/// The shell line that sets `runner_lib` to this checkout's runner library, as `run-cycle.sh` sets
/// it before it sources the library: a test that runs one of the runner's functions on its own
/// puts it first, since the function's jq programs include `contract.jq` from there.
pub(super) fn runner_lib_setting() -> String {
    format!("runner_lib='{}'", runner_lib().display())
}

/// What jq expression `expression` answers, as compact JSON, with the runner's `contract.jq`
/// included: the disposition vocabulary the ledger, the session's result lines, the job log and
/// the prompts share, such as `worker_reasons`.
pub(super) fn contract_value(expression: &str) -> Result<String> {
    let output = Command::new("jq")
        .args(["-nc", "-L"])
        .arg(runner_lib())
        .arg(format!("include \"contract\"; {expression}"))
        .output()
        .context("running jq over contract.jq")?;
    ensure!(
        output.status.success(),
        "contract.jq does not answer {expression}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// The maintenance passes `runner/run-cycle.sh` runs, as its `MAINTENANCE_PASSES` names them.
pub(super) fn maintenance_passes() -> Result<Vec<String>> {
    let script = runner("run-cycle.sh")?;
    let line = script
        .lines()
        .find_map(|line| line.strip_prefix("MAINTENANCE_PASSES="))
        .context("run-cycle.sh names no MAINTENANCE_PASSES")?;
    Ok(line
        .trim_matches('"')
        .split_whitespace()
        .map(str::to_owned)
        .collect())
}

/// What the scheduled session is told to follow, as `(name, text)`: both skills, the references
/// the ingest skill sends a cycle to (such as how to work a window a page at a time), and the
/// instructions of every maintenance pass the ingest skill keeps.
pub(super) fn session_instructions() -> Result<Vec<(String, String)>> {
    let skills = repo().join("skills");
    let mut paths = vec![
        skills.join("ctx-memory-ingest/SKILL.md"),
        skills.join("ctx-memory/SKILL.md"),
    ];
    for dir in ["references", "maintenance"] {
        let dir = skills.join("ctx-memory-ingest").join(dir);
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<_>>()?;
        files.sort();
        paths.extend(files);
    }
    paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            let name = path
                .strip_prefix(&skills)
                .unwrap_or(&path)
                .display()
                .to_string();
            Ok((name, text))
        })
        .collect()
}

/// The model the tests tell `run-cycle.sh` to select: the built-in Anthropic provider of
/// `runner/models.example.yml` and its one custom model, which omp sends as the request's model.
pub(super) const EXAMPLE_MODEL: &str = "anthropic/example-model";
pub(super) const EXAMPLE_MODEL_ID: &str = "example-model";

/// The thread trial's runs that replay threads, by the name each gives its execution after
/// `trial-`: the C3 subset's two, then B, C and Cprime.
pub(super) const REPLAYS: [&str; 5] = ["subset-B", "subset-C", "B", "C", "Cprime"];

/// The thread trial's stand-in for one thread's
/// `ctx extract --replay --session <execution> --first <K> <key>`, run as
/// `extract-stand-in <execution> <K> <key>`, with the `ctx` on PATH as the server and the test's
/// root in `TEST_ROOT`. It reads the thread's ledger entry through the server
/// (`ctx --json thread --unit`). A thread with an entry prints a cost-0 `skipped` line and its
/// `extract_end`, and makes no request, unless `force-<run>` exists. Any other notes
/// `<execution> <key>` in `requests` and prints one call's line, cost 0.5 (null for
/// `echo:C0EXAMPLE01` with `no-cost`); a thread that `held` names as `<run> <key>` then prints
/// an `extract_end` with no window and exits 1, and so does one `held-once` names, the first time.
/// Otherwise `write-records <run> <key> <force>`
/// writes the thread's records, when the root holds that program, and `ctx extract release`
/// writes the thread's entry through the server, whose window its `extract_end` names. With
/// `lines-<run>`, the thread's lines in that file take the place of the ones it prints. With
/// `keep-units`, the unit it first reads is kept as `unit-<run>-<key>.json`.
pub(super) const EXTRACT_STAND_IN: &str = r#"#!/bin/sh
set -eu
session="$1" first="$2" key="$3"
run="${session#trial-}"; run="${run%%.a*}"
turn="$session.t$first"
fixture="$TEST_ROOT/lines-$run"
line() {
    jq -nc --arg session "$turn" --arg key "$key" --arg stop "$1" --argjson cost "$2" --argjson input "$3" \
        '{type:"message_end",severity:"INFO",session:$session,thread:$key,cost:$cost,usage:{input:$input,cacheRead:0,cacheWrite:0,output:0},message:{role:"assistant",stopReason:$stop},tool_calls:0,duration_ms:30000}'
}
end() {
    if [ -f "$fixture" ]; then return 0; fi
    jq -nc --arg key "$key" --arg covered "$1" '{type:"extract_end",thread:$key,covered_through:(if $covered == "" then null else $covered end)}'
}
covered() { ctx --json thread --unit "$key" --replay | jq -r '.data.ledger.covered_through // ""'; }
lines() { jq -c --arg key "$key" 'select(.thread == $key)' "$fixture"; }
force=false; [ ! -e "$TEST_ROOT/force-$run" ] || force=true
[ ! -e "$TEST_ROOT/keep-units" ] || ctx --json thread --unit "$key" --replay > "$TEST_ROOT/unit-$run-$key.json"
entry="$(covered)"
if [ -n "$entry" ] && [ "$force" = false ]; then
    if [ -f "$fixture" ]; then lines; else line skipped 0 0; fi
    end "$entry"
    exit 0
fi
printf '%s %s\n' "$session" "$key" >> "$TEST_ROOT/requests"
if [ -f "$fixture" ]; then lines
else
    cost=0.5; [ ! -f "$TEST_ROOT/no-cost" ] || [ "$key" != echo:C0EXAMPLE01 ] || cost=null
    line toolUse "$cost" 1000
fi
if grep -qxF "$run $key" "$TEST_ROOT/held" 2>/dev/null; then end ''; exit 1; fi
if grep -qxF "$run $key" "$TEST_ROOT/held-once" 2>/dev/null; then rm "$TEST_ROOT/held-once"; end ''; exit 1; fi
[ ! -x "$TEST_ROOT/write-records" ] || "$TEST_ROOT/write-records" "$run" "$key" "$force"
ctx extract release "$key" --reason 'the stand-in extracted it' > /dev/null
end "$(covered)"
"#;

pub(super) fn scratch(label: &str) -> Result<PathBuf> {
    let suffix = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "ctx-agent-cycle-{label}-{}-{suffix}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

pub(super) fn remove_scratch(path: &Path) -> Result<()> {
    reopen_directories(path);
    std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

/// A test may have closed a directory; open every one again so the tree can be removed.
fn reopen_directories(path: &Path) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                reopen_directories(&entry.path());
            }
        }
    }
}

/// The `setpriv` stand-in a test puts first on `PATH`: it drops the options the runner gives the
/// real one (`--reuid`, `--regid`, `--init-groups`, `--no-new-privs`) and runs the command after
/// them as the test's own user.
pub(super) const SETPRIV: &str =
    "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n";

/// Writes `text` to `path` as an executable, from a child process.
///
/// Tests run on many threads, and each child another thread forks holds a copy of every file
/// this process has open until that child execs. A stand-in this process wrote itself could be
/// held open for writing by such a child at the moment a test runs it, and running it then
/// fails with "Text file busy": `run-cycle.sh` read that as an `id` that answered nothing and
/// refused to start as if it were not root. Here only the short-lived `sh` below holds the file
/// open, and it starts nothing else.
pub(super) fn write_executable(path: &Path, text: &str) -> Result<()> {
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting the writer of {}", path.display()))?;
    writer
        .stdin
        .take()
        .context("the writer has no standard input")?
        .write_all(text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    let status = writer.wait()?;
    ensure!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
    Ok(())
}

/// One call a session makes for a part of a long answer.
#[derive(Clone)]
pub(super) struct PartCall {
    /// The call's arguments.
    pub(super) args: serde_json::Value,
    /// The text of its end: the part's JSON.
    pub(super) text: String,
    /// The details of its end.
    pub(super) details: serde_json::Value,
}

/// The `ctx_resolve` calls that read `answer`, ctx's JSON answer to a resolve of `pointer` alone
/// less its final newline, in at most `count` parts (fewer when equal cuts of its characters need
/// fewer), in the shape `runner/ctx-record.ts` returns an answer over its read limit: each part's
/// text is `{pointer, sha256, part, parts, minutes_left, stop_at_minutes, text}`, the two minute
/// fields null as for a session given no time, the texts joining into `answer`, and its
/// details `{exitCode, bytes, part, parts, sha256}`. The first part is asked for with the pointer
/// alone, and each later one with its index and the sha256 of `answer`, part 1 first. The tool
/// cuts by bytes; any cut joins the same, so this cuts by characters.
pub(super) fn resolve_parts(pointer: &str, answer: &str, count: usize) -> Vec<PartCall> {
    use serde_json::json;
    use sha2::Digest as _;

    let sha256 = format!("{:x}", sha2::Sha256::digest(answer.as_bytes()));
    let characters: Vec<char> = answer.chars().collect();
    let chunks: Vec<&[char]> = characters
        .chunks(characters.len().div_ceil(count.max(1)).max(1))
        .collect();
    let parts = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(index, chunk)| {
            let part = index + 1;
            let args = if part == 1 {
                json!({"pointers": [pointer]})
            } else {
                json!({"pointers": [pointer], "part": part, "sha256": sha256})
            };
            let text = json!({"pointer": pointer, "sha256": sha256, "part": part, "parts": parts,
                "minutes_left": null, "stop_at_minutes": null, "text": chunk.iter().collect::<String>()})
            .to_string();
            let details = json!({"exitCode": 0, "bytes": answer.len() + 1, "part": part,
                "parts": parts, "sha256": sha256});
            PartCall {
                args,
                text,
                details,
            }
        })
        .collect()
}
