//! The offline eval (evals/README.md): `scripts/eval`'s scorer, its summary, a whole run through
//! evals/run-case.sh with a stand-in runner, its cost stop, the search recall, and the public cases
//! converted from the replay probe. Each concern is a module under tests/eval/; the shell
//! stand-ins a run calls are under tests/fixtures/eval/.

mod support;

#[path = "eval/calibration.rs"]
mod calibration;
#[path = "eval/cases.rs"]
mod cases;
#[path = "eval/containers.rs"]
mod containers;
#[path = "eval/cost_stop.rs"]
mod cost_stop;
#[path = "eval/judge.rs"]
mod judge;
#[path = "eval/judge_process.rs"]
mod judge_process;
#[path = "eval/no_verdict.rs"]
mod no_verdict;
#[path = "eval/rig.rs"]
mod rig;
#[path = "eval/runs.rs"]
mod runs;
#[path = "eval/scoring.rs"]
mod scoring;
#[path = "eval/summary.rs"]
mod summary;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU16, Ordering};

use anyhow::Result;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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
