//! The lease the runner runs under, one run of each role at a time, and the runner root its
//! session's policy and record tools come from.

use std::os::unix::fs::PermissionsExt as _;

use anyhow::{ensure, Context as _, Result};

use crate::filesystem::{assert_refused, make_runner_root, CycleRig};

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
