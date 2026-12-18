//! The offline eval (evals/README.md): `scripts/eval`'s scorer, its summary, a whole run through
//! evals/run-case.sh with a stand-in runner, its cost stop, the search recall, and the public cases
//! converted from the replay probe. Each concern is a module under tests/eval/; the shell
//! stand-ins a run calls are under tests/fixtures/eval/.

mod support;

#[path = "eval/calibration.rs"]
mod calibration;
#[path = "eval/cases.rs"]
mod cases;
#[path = "eval/container_isolation.rs"]
mod container_isolation;
#[path = "eval/container_stops.rs"]
mod container_stops;
#[path = "eval/containers.rs"]
mod containers;
#[path = "eval/cost_stop.rs"]
mod cost_stop;
#[path = "eval/judge.rs"]
mod judge;
#[path = "eval/judge_output.rs"]
mod judge_output;
#[path = "eval/judge_process.rs"]
mod judge_process;
#[path = "eval/namespace_probe.rs"]
mod namespace_probe;
#[path = "eval/no_verdict.rs"]
mod no_verdict;
#[path = "eval/real_containers.rs"]
mod real_containers;
#[path = "eval/rig.rs"]
mod rig;
#[path = "eval/runs.rs"]
mod runs;
#[path = "eval/scoring.rs"]
mod scoring;
#[path = "eval/summary.rs"]
mod summary;
#[path = "eval/sweeps.rs"]
mod sweeps;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU16, Ordering};

use anyhow::{Context as _, Result};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The real `name` on PATH, past the test's own stand-ins.
fn real_command(name: &str) -> Result<PathBuf> {
    std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(|dir| Path::new(dir).join(name))
        .find(|candidate| candidate.is_file())
        .context(format!("{name} on PATH"))
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The first of `count` ports on 127.0.0.1 that bind now, below the kernel's ephemeral range: a
/// port the kernel hands out with bind(0) can be the local port of another test's connection a
/// moment later, which a server then fails to bind. Each call of this process, and each test
/// process, starts its search elsewhere.
fn free_ports(count: u16) -> Result<u16> {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let offset = (u16::try_from(std::process::id() % 400).unwrap_or(0)) * 16;
    for _ in 0..200 {
        let base = 20_000 + (offset + NEXT.fetch_add(count + 1, Ordering::Relaxed)) % 9_000;
        let held: Vec<_> = (0..count)
            .map_while(|n| TcpListener::bind(("127.0.0.1", base + n)).ok())
            .collect();
        if held.len() == usize::from(count) {
            return Ok(base);
        }
    }
    anyhow::bail!("no {count} free ports below the ephemeral range")
}

/// `scripts/eval` with a home and a path of the test's own, so no user config names a server.
fn eval(root: &Path, path_first: &Path) -> Command {
    eval_at(&repo().join("scripts/eval"), root, path_first)
}

/// [`eval`] of the copy of scripts/eval at `program`.
fn eval_at(program: &Path, root: &Path, path_first: &Path) -> Command {
    let ctx = Path::new(env!("CARGO_BIN_EXE_ctx"));
    let ctx_dir = ctx.parent().unwrap_or(ctx).to_path_buf();
    let path = format!(
        "{}:{}:{}",
        path_first.display(),
        ctx_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut command = Command::new(program);
    command
        .env("HOME", root.join("home"))
        .env("PATH", path)
        .env("TOKIO_WORKER_THREADS", "4")
        .env_remove("CTX_SERVER")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_MEMORY")
        .env_remove("CTX_MEMORY_REMOTE")
        .env_remove("CTX_MODEL")
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "test-key");
    command
}

/// The numbers `text` prints as words of their own, in order: `k=2`, `$0.5` and `95%` each hold
/// one, and `sha256`, `C1` and a hex digest none. A `-` or `+` just before a number is its sign
/// where no letter or digit stands before it, so `$-2.5` and `(-1)` hold `-2.5` and `-1`, while in
/// `Z-0000` and `2026-12-16` a `-` joins words: they hold `0000`, and `2026`, `12` and `16`.
fn numbers(text: &str) -> Vec<&str> {
    let in_word = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '_';
    let mut found = Vec::new();
    let mut from = None;
    for (at, c) in text.char_indices().chain([(text.len(), ' ')]) {
        match from {
            None if in_word(c) => from = Some(at),
            Some(start) if !in_word(c) => {
                from = None;
                let word = text.get(start..at).unwrap_or_default();
                let lead = start + (word.len() - word.trim_start_matches('.').len());
                let number = word.trim_matches('.');
                if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit() || c == '.') {
                    continue;
                }
                let mut before = text.get(..lead).unwrap_or_default().chars().rev();
                let signed = matches!(before.next(), Some('-' | '+'))
                    && !before.next().is_some_and(|c| c.is_ascii_alphanumeric());
                let first = if signed { lead - 1 } else { lead };
                found.push(text.get(first..lead + number.len()).unwrap_or_default());
            }
            _ => {}
        }
    }
    found
}

/// `text` split around the first place `name` stands as a word of its own, so `k` is found in
/// `k: 2` and not in `ask`: no letter or digit runs on into it.
fn split_word<'a>(text: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let runs_on = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    let (first, last) = (name.chars().next(), name.chars().next_back());
    text.match_indices(name).find_map(|(at, _)| {
        let (before, found) = text.split_at(at);
        let after = found.strip_prefix(name)?;
        let joined = (runs_on(first) && runs_on(before.chars().next_back()))
            || (runs_on(last) && runs_on(after.chars().next()));
        (!joined).then_some((before, after))
    })
}

/// Checks `line` by the parts that carry its contract, not the words that join them: it starts
/// with `prefix`, names each of `names` in order, each as a word of its own, and prints `figures`
/// in order once `prefix` and `names` are cut out (see [`numbers`]). A changed word between them
/// passes; a changed outcome, path, value, count or figure fails.
fn line_holds(line: &str, prefix: &str, names: &[&str], figures: &[&str]) -> Result<()> {
    let mut rest = line
        .strip_prefix(prefix)
        .with_context(|| format!("{line:?} does not start with {prefix:?}"))?;
    let mut left = String::new();
    for name in names {
        let (before, after) = split_word(rest, name)
            .with_context(|| format!("{line:?} does not name {name:?} where {names:?} puts it"))?;
        left.push_str(before);
        left.push(' ');
        rest = after;
    }
    left.push_str(rest);
    let printed = numbers(&left);
    anyhow::ensure!(
        printed == figures,
        "{line:?} prints the figures {printed:?}, not {figures:?}"
    );
    Ok(())
}

/// Checks a summary's cost line by its figures, in order: the runs' cost, the runs, the cost a
/// run, the turns, those with no cost and the runs with no cost line; the judge's cost, its calls
/// and its cost a run; the calibration's cost, its calls and, summed across shards, the shards;
/// the retried attempts' cost, their number and those with no cost line; and the total.
fn cost_holds(line: &str, figures: &[&str]) -> Result<()> {
    line_holds(line, "eval: cost ", &[], figures)
}

/// The first line of `printed` that starts with `prefix`.
fn line_of<'a>(printed: &'a str, prefix: &str) -> Result<&'a str> {
    printed
        .lines()
        .find(|line| line.starts_with(prefix))
        .with_context(|| format!("no line starts with {prefix:?}:\n{printed}"))
}

/// Checks the first line of `printed` that starts with `prefix`, as [`line_holds`] does.
fn printed_line_holds(printed: &str, prefix: &str, names: &[&str], figures: &[&str]) -> Result<()> {
    line_holds(line_of(printed, prefix)?, prefix, names, figures)
}

/// The figures of the first line of `printed` that starts with `prefix`, after it (see
/// [`numbers`]).
fn figures_after<'a>(printed: &'a str, prefix: &str) -> Result<Vec<&'a str>> {
    let line = line_of(printed, prefix)?;
    Ok(numbers(line.get(prefix.len()..).unwrap_or_default()))
}

/// The one line of `printed`, which ends with its line break.
fn only_line(printed: &str) -> Result<&str> {
    printed
        .strip_suffix('\n')
        .filter(|line| !line.contains('\n'))
        .with_context(|| format!("{printed:?} is not one line"))
}

/// The lines of `printed` in which bash reports a job a signal ended, `<script>: line <n>: <pid>
/// Killed <command>` or `Terminated`: the shell's notice, which no stop of the eval should print.
fn job_lines(printed: &str) -> Vec<&str> {
    printed
        .lines()
        .filter(|line| line.contains(" Killed ") || line.contains(" Terminated"))
        .collect()
}

/// Checks the line of `printed` for a run that ended, the first that starts with `prefix`
/// (`eval: case <id> run <n>: pass ` or `fail `), as [`line_holds`] does. It ends with
/// `expectations met`, so the last two of `figures` are the expectations met and their number.
fn run_line_holds(printed: &str, prefix: &str, names: &[&str], figures: &[&str]) -> Result<()> {
    let line = line_of(printed, prefix)?;
    anyhow::ensure!(
        line.ends_with(" expectations met"),
        "{line:?} does not end with the expectations it met"
    );
    line_holds(line, prefix, names, figures)
}

/// Checks the scorer's verdict `printed`, whole: one line that starts with `outcome` and a tab and
/// holds as [`line_holds`] does. It ends with `expectations met`, so the last two of `figures` are
/// the expectations met and their number.
fn verdict_holds(printed: &str, outcome: &str, names: &[&str], figures: &[&str]) -> Result<()> {
    let line = only_line(printed)?;
    anyhow::ensure!(
        line.ends_with(" expectations met"),
        "{line:?} does not end with the expectations it met"
    );
    line_holds(line, &format!("{outcome}\t"), names, figures)
}

/// Checks a refusal: exit `code`, nothing on standard output, and on standard error one line that
/// holds as [`line_holds`] does.
fn refusal_holds(
    output: &Output,
    code: i32,
    prefix: &str,
    names: &[&str],
    figures: &[&str],
) -> Result<()> {
    let printed = text(output);
    anyhow::ensure!(
        output.status.code() == Some(code),
        "the refusal exits {:?}, not {code}: {printed}",
        output.status.code()
    );
    anyhow::ensure!(
        output.stdout.is_empty(),
        "a line before the refusal: {printed}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    line_holds(only_line(&stderr)?, prefix, names, figures)
}

/// Checks that a line of `printed` names each of `names` in order, each as a word of its own.
fn some_line_names(printed: &str, names: &[&str]) -> Result<()> {
    let names_all = |line: &str| {
        let mut rest = line;
        names.iter().all(|name| match split_word(rest, name) {
            Some((_, after)) => {
                rest = after;
                true
            }
            None => false,
        })
    };
    anyhow::ensure!(
        printed.lines().any(names_all),
        "no line names {names:?} in that order:\n{printed}"
    );
    Ok(())
}
