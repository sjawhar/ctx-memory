//! The lease the runner runs under, one run of each role at a time, and the runner root its
//! session's policy and record tools come from.

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context as _, Result};

use crate::filesystem::{assert_refused, make_runner_root, CycleRig};
use crate::fixtures::{remove_scratch, scratch, script_function, write_executable};

/// One run of each role at a time: the runner runs itself again under `ctx lease run`, a cycle
/// under the `ingest` lease and a maintenance pass under `maintain-<pass>`, so a pass never waits
/// on a cycle and two copies of either never run at once.
#[test]
fn the_runner_runs_under_the_ingest_lease_and_a_pass_under_its_own() -> Result<()> {
    let rig = CycleRig::new("lease-roles")?;
    rig.pretend_root()?;
    rig.nothing_pending()?;
    let cycle = rig.run()?;
    let pass = rig
        .command()?
        .args(["maintain", "waiting-on"])
        .output()
        .context("running run-cycle.sh maintain waiting-on")?;
    let roles = std::fs::read_to_string(rig.root.join("lease-roles")).unwrap_or_default();
    rig.remove()?;
    ensure!(
        roles == "ingest\nmaintain-waiting-on\n",
        "the cycle and the pass did not each take their own lease: {roles:?}; cycle: {}; pass: {}",
        String::from_utf8_lossy(&cycle.stderr),
        String::from_utf8_lossy(&pass.stderr)
    );
    ensure!(
        cycle.status.success(),
        "the leased cycle with nothing pending did not stop cleanly: {}",
        String::from_utf8_lossy(&cycle.stderr)
    );
    Ok(())
}

#[test]
fn a_parent_lease_must_match_the_role_and_is_named_before_the_cycle_runs() -> Result<()> {
    for (value, args, role) in [
        ("unexpected", Vec::new(), "ingest"),
        ("maintain-waiting-on", Vec::new(), "ingest"),
        (
            "ingest",
            vec!["maintain", "waiting-on"],
            "maintain-waiting-on",
        ),
    ] {
        let rig = CycleRig::new("parent-lease-mismatch")?;
        rig.pretend_root()?;
        rig.nothing_pending()?;
        let output = rig
            .command()?
            .env("CTX_RUN_CYCLE_LEASED", value)
            .args(args)
            .output()?;
        let result = assert_refused(
            &rig,
            &output,
            &format!("CTX_RUN_CYCLE_LEASED must equal {role}"),
        );
        rig.remove()?;
        result?;
    }

    let rig = CycleRig::new("parent-lease-match")?;
    rig.pretend_root()?;
    rig.nothing_pending()?;
    let output = rig
        .command()?
        .env("CTX_RUN_CYCLE_LEASED", "ingest")
        .output()?;
    let took_lease = rig.root.join("lease-roles").exists();
    let started_session = rig.omp_started();
    rig.remove()?;
    ensure!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout)
                .contains("run-cycle: parent holds the ingest lease")
            && !took_lease
            && !started_session,
        "the matching parent lease was not named and used: status {}; stdout {}; stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// The session's policy and record tools are the ones in the directory `CTX_RUNNER_ROOT` names,
/// so one image can hold two releases' runners, each loading its own.
#[test]
fn the_runner_takes_its_policy_and_record_tools_from_ctx_runner_root() -> Result<()> {
    let rig = CycleRig::new("runner-root")?;
    rig.pretend_root()?;
    let other = rig.root.join("opt2");
    make_runner_root(&other)?;
    let other_text = other.to_str().context("the scratch path is not UTF-8")?;
    let output = rig.run_through_the_session_with(
        "#!/bin/sh\ncase \"$*\" in\n\
         *pending*) printf '%s\\n' '{\"ok\":true,\"data\":{\"windows\":[{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}]}}' ;;\n\
         *) printf '%s\\n' '{\"ok\":true}' ;;\nesac\n",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            rig.omp_log.display()
        ),
        &[("CTX_RUNNER_ROOT", other_text)],
    )?;
    let omp_args = std::fs::read_to_string(&rig.omp_log).unwrap_or_default();
    rig.remove()?;
    ensure!(
        omp_args.contains(&format!("--config {other_text}/policy.yml "))
            && omp_args.contains(&format!("--trusted-extension {other_text}/ctx-record.ts ")),
        "omp was not started with the policy and record tools of {other_text}: {omp_args:?}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// `CTX_RUNNER_ROOT` names what the session loads before it runs, so the session must not be
/// able to change it for the next one: like the provider file, the directory, the two files in
/// it and every directory above them are closed to the session's user, and the path is absolute
/// and holds no symbolic link, so the files checked are the files loaded.
#[test]
fn the_runner_refuses_a_runner_root_the_session_user_can_change() -> Result<()> {
    let rig = CycleRig::new("runner-root-writable")?;
    rig.pretend_root()?;
    let runner_root = rig.root.join("runner");
    let set_mode = |path: &std::path::Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    };
    set_mode(&runner_root, 0o775)?;
    let group_writable = rig.run()?;
    set_mode(&runner_root, 0o555)?;
    set_mode(&runner_root.join("policy.yml"), 0o664)?;
    let policy_writable = rig.run()?;
    set_mode(&runner_root.join("policy.yml"), 0o444)?;
    let relative = rig.command()?.env("CTX_RUNNER_ROOT", "runner").output()?;
    let link = rig.root.join("runner-link");
    std::os::unix::fs::symlink(&runner_root, &link)?;
    let linked = rig.command()?.env("CTX_RUNNER_ROOT", &link).output()?;
    let result = assert_refused(&rig, &group_writable, "on the way to CTX_RUNNER_ROOT")
        .context("a group-writable CTX_RUNNER_ROOT")
        .and_then(|()| {
            assert_refused(&rig, &policy_writable, "on the way to CTX_RUNNER_ROOT")
                .context("a group-writable policy.yml")
        })
        .and_then(|()| {
            assert_refused(&rig, &relative, "CTX_RUNNER_ROOT must be an absolute path")
                .context("a relative CTX_RUNNER_ROOT")
        })
        .and_then(|()| {
            assert_refused(&rig, &linked, "with no symbolic link")
                .context("a CTX_RUNNER_ROOT through a symbolic link")
        });
    rig.remove()?;
    result
}

/// Cloud Run can start two executions of one job at once, and only the lease keeps one of them
/// the only run, so on Cloud Run the runner does not start without a lease bucket. With one it
/// takes its lease.
#[test]
fn the_runner_refuses_cloud_run_without_a_lease_bucket() -> Result<()> {
    let rig = CycleRig::new("lease-cloud-run")?;
    rig.pretend_root()?;
    rig.nothing_pending()?;
    let output = rig
        .command()?
        .env("CLOUD_RUN_JOB", "ctx-agent")
        .output()
        .context("running run-cycle.sh on Cloud Run with no lease bucket")?;
    let roles_unleased = rig.root.join("lease-roles").exists();
    let leased = rig
        .command()?
        .env("CLOUD_RUN_JOB", "ctx-agent")
        .env("CTX_LEASE_BUCKET", "example-leases")
        .output()
        .context("running run-cycle.sh on Cloud Run with a lease bucket")?;
    let roles = std::fs::read_to_string(rig.root.join("lease-roles")).unwrap_or_default();
    let result = assert_refused(&rig, &output, "CTX_LEASE_BUCKET");
    rig.remove()?;
    result?;
    ensure!(
        !roles_unleased,
        "the runner took a lease with no lease bucket"
    );
    ensure!(
        leased.status.success() && roles == "ingest\n",
        "the runner with a lease bucket did not take the ingest lease: {roles:?}; {}",
        String::from_utf8_lossy(&leased.stderr)
    );
    Ok(())
}

/// Whether process `pid` runs, and is not a zombie its parent has yet to reap.
fn running(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next().map(|state| state != "Z"))
        })
        .unwrap_or(false)
}

/// Runs `code`, `run-cycle.sh` code that runs `ctx` under `timeout`, as the leader of a process
/// group of its own, as `ctx lease run` starts the runner, with `ctx` a stand-in that notes its
/// pid and waits. Once that `ctx` runs, the group is killed, as `ctx lease run` kills it. Answers
/// whether the `ctx` ran before the kill, and whether it still runs after it.
fn ctx_after_its_group_is_killed(label: &str, code: &str) -> Result<(bool, bool)> {
    let root = scratch(label)?;
    let outcome = (|| {
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin)?;
        let pid_file = root.join("ctx-pid");
        write_executable(
            &bin.join("ctx"),
            &format!(
                "#!/bin/sh\necho $$ > '{}.part'\nmv '{0}.part' '{0}'\nexec sleep 300\n",
                pid_file.display()
            ),
        )?;
        let path = std::env::var("PATH").context("PATH is not set")?;
        let mut runner = Command::new("sh")
            .arg("-c")
            .arg(code)
            .env("PATH", format!("{}:{path}", bin.display()))
            .env("ROOT", &root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let group = format!("-{}", runner.id());
        let kill_group = || {
            Command::new("kill")
                .args(["-KILL", "--", &group])
                .stderr(Stdio::null())
                .status()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pid_file.exists() {
            if Instant::now() > deadline {
                kill_group()?;
                let _ = runner.wait();
                bail!("{label}: the ctx stand-in never started");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid = std::fs::read_to_string(&pid_file)?;
        let before = running(&pid);
        kill_group()?;
        runner.wait()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let after = loop {
            let alive = running(&pid);
            if !alive || Instant::now() > deadline {
                break alive;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if after {
            Command::new("kill")
                .args(["-KILL", pid.trim()])
                .stderr(Stdio::null())
                .status()?;
        }
        Ok((before, after))
    })();
    remove_scratch(&root)?;
    outcome
}

/// `timeout` moves itself and the command it runs into a process group of their own unless it is
/// given `--foreground`, and `ctx lease run` stops the runner by killing the runner's process
/// group. So each `ctx` the runner runs under `timeout`, the wait for the server's read, each
/// window's context read and each thread's context read, must stay in that group and die with it.
#[test]
fn a_ctx_the_runner_runs_under_timeout_dies_with_the_runners_process_group() -> Result<()> {
    let probe = format!(
        "set -eu\nSERVER_PROBE_SECONDS=15\nSERVER_READY_SECONDS=300\n{}\nwait_for_server\n",
        script_function("wait_for_server")?
    );
    let context = format!(
        "set -eu\nCTX_DATA_DIR=\"$ROOT\"\nexecution=ctx-agent-test-1\nCONTEXT_BYTES=49152\n\
         CONTEXT_SECONDS=60\nCONTEXT_SUBJECTS=30\ncontext_seconds_left=520\n\
         context_file=\"$ROOT/$execution.context.json\"\n{}\n{}\n\
         write_context '{{\"data\":{{\"windows\":[{{\"window\":\"w1\"}}]}}}}'\n",
        script_function("bound_context")?,
        script_function("write_context")?
    );
    let thread_context = format!(
        "set -eu\nround_context_seconds_left=60\n{}\n\
         printf '%s\\n' '{{\"threads\":[{{\"thread_key\":\"t1\"}}]}}' >\"$ROOT/assignment.json\"\n\
         write_thread_context \"$ROOT/assignment.json\" \"$ROOT/context.json\"\n",
        script_function("write_thread_context")?
    );
    for (label, code) in [
        ("timeout-server-read", probe),
        ("timeout-context-read", context),
        ("timeout-thread-context-read", thread_context),
    ] {
        let (before, after) = ctx_after_its_group_is_killed(label, &code)?;
        ensure!(before, "control: {label}: the ctx under timeout never ran");
        ensure!(
            !after,
            "{label}: the ctx under timeout outlived the runner's process group"
        );
    }
    Ok(())
}
