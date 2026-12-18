//! What the containers of an `--image` run (`scripts/eval run --image --server-image`) can read
//! and reach of the eval's, and what the eval reads of theirs, through the stand-in docker: the
//! case without its answer key, in a copy only the user can read, the settings in the runner's
//! create alone, the harness log and the out directories out of the runner's reach, the route the
//! holder's namespace must have and the probe of it, the thread keys the server names, and the
//! runner's files read only as files.

use std::fs;

use anyhow::Result;

use super::containers::{files_holding, line_at, pair_of, trusted_of};
use super::no_verdict::no_verdict_twice;
use super::rig::{Rig, CASE, IMAGE, SERVER_IMAGE};
use super::{free_ports, printed_line_holds, refusal_holds, run_line_holds, text};

/// The containers read the case's inputs and not its answer key: the case they mount at /case
/// holds its tree, data and threads.txt, and neither expect.txt nor labels.json, since the runner's
/// sessions are a model that could read them. The server half is given the paths expect.txt names
/// in its own filesystem, once it is ready, and the run is scored from its reads of them.
#[test]
fn the_containers_read_no_answer_key() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-answer-key")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1"],
        &[],
    )?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: pass "),
        &[],
        &["2", "2"],
    )?;
    let (server, runner, _) = pair_of(&rig, 1)?;
    for name in [&server, &runner] {
        let listed = fs::read_to_string(rig.root.join(format!("docker/{name}-case")))?;
        let top: Vec<&str> = listed.lines().filter(|path| !path.contains('/')).collect();
        assert_eq!(
            top,
            ["data", "threads.txt", "tree"],
            "{name} mounts {listed}"
        );
    }
    let wanted = fs::read_to_string(rig.root.join("out/servers").join(CASE).join("1/.wanted"))?;
    assert_eq!(wanted, format!("{}\n", super::rig::RECORD));
    line_at(&rig.docker_log(), &format!("cp-in {server}:/out/.wanted"))?;
    Ok(())
}

/// What the eval prints of a run that could not be set up comes from the run's harness log, which
/// is outside every directory a container mounts: a runner that leaves a link to
/// /proc/self/environ at harness.log in its run directory and ends early has the eval print
/// nothing of its own environment, and the run has no verdict, twice.
#[test]
fn a_runner_cannot_have_the_eval_print_its_environment() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-harness-environ")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_HARNESS_ENVIRON=1"],
        &[("OPERATOR_SECRET", "canary-operator-42")],
    )?;
    rig.remove_containers()?;
    let printed = text(&output);
    let summary = fs::read_to_string(rig.root.join("out/summary.txt")).unwrap_or_default();
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        !printed.contains("canary-operator-42") && !summary.contains("canary-operator-42"),
        "the eval printed its environment:\n{printed}"
    );
    // No verdict, twice, each naming the runner half's exit, 1 (the stand-in ends it early), and no
    // other figure: the canary's 42 among them.
    for prefix in ["could not be set up ", "error: "] {
        printed_line_holds(
            &printed,
            &format!("eval: case {CASE} run 1: {prefix}"),
            &[],
            &["1"],
        )?;
    }
    let log = rig
        .root
        .join("out/harness")
        .join(CASE)
        .join("1.failed-1.log");
    assert!(log.is_file(), "no harness log at {}", log.display());
    Ok(())
}

/// The --env settings and --model reach the runner's create alone, from the env file docker reads:
/// not the environment of the eval's own commands, the docker client among them. A `BASH_ENV` that
/// the eval's bash or the stand-in docker (a bash script) would source writes a line naming where
/// it ran; none is written outside a container. A setting or a model that spans lines, which would
/// add a line of its own to the env file, is refused before anything runs.
#[test]
fn env_settings_reach_only_the_runner() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-env-scope")?;
    let marker = rig.root.join("bash-env.log");
    let script = rig.root.join("bash-env.sh");
    fs::write(
        &script,
        format!(
            "printf '%s\\n' \"${{STUB_CONTAINER:-outside}}\" >>'{}'\n",
            marker.display()
        ),
    )?;
    let bash_env = format!("BASH_ENV={}", script.display());
    let output = rig.run_image(
        "out",
        "1",
        1,
        &[
            "--max-cost",
            "5",
            "--env",
            "STUB_WRITE=1",
            "--env",
            &bash_env,
            "--env",
            "DOCKER_HOST=unix:///nonexistent/docker.sock",
        ],
        &[],
    )?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let ran = fs::read_to_string(&marker).unwrap_or_default();
    assert!(
        !ran.lines().any(|line| line == "outside"),
        "BASH_ENV was sourced outside a container:\n{ran}"
    );
    let refused = rig
        .command("out-newline", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args(["--max-cost", "5", "--env", "STUB_WRITE=1\nCTX_MODEL=x"])
        .output()?;
    // The refused setting is printed quoted on the one line, so its `1` is the line's one figure.
    refusal_holds(&refused, 2, "eval: ", &["--env"], &["1"])?;
    let refused = rig
        .command("out-model-newline", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args([
            "--max-cost",
            "5",
            "--model",
            "provider/model\nSTUB_PLANTED=1",
        ])
        .output()?;
    refusal_holds(&refused, 2, "eval: ", &["--model"], &["1"])?;
    Ok(())
}

/// The eval's own directory, into which a case's inputs are copied for the containers to mount,
/// keeps mktemp's 0700: a private case's threads and windows are no other user's to read. The
/// containers read their mounts from it all the same, and the run is scored.
#[test]
fn the_case_copy_is_the_users_alone() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-copy-mode")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1"],
        &[],
    )?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: pass "),
        &[],
        &["2", "2"],
    )?;
    let (server, runner, _) = pair_of(&rig, 1)?;
    for name in [&server, &runner] {
        let mode = fs::read_to_string(rig.root.join(format!("docker/{name}-files-mode")))?;
        assert_eq!(mode.trim(), "700", "{name}: the eval's own directory");
    }
    Ok(())
}

/// The run directories, the servers' copies and the harness logs are the user's alone (0700): a
/// runner runs as root, and could leave there a set-id file or a device node any other user who
/// can reach them could use.
#[test]
fn the_out_directories_are_the_users_alone() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let rig = Rig::with_docker("eval-docker-modes")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1"],
        &[],
    )?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    for dir in ["runs", "servers", "harness"] {
        let mode = fs::metadata(rig.root.join("out").join(dir))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "out/{dir} is {mode:o}");
    }
    Ok(())
}

/// The route helper blackholes the link-local range before either image runs: a route it cannot
/// add leaves the run with no verdict, twice, before the server starts, and every container and
/// the volume are removed.
#[test]
fn a_route_that_cannot_be_added_leaves_the_run_with_no_verdict() -> Result<()> {
    helper_refusal_holds("1", "route-refused", &["route", "link-local"], &[])
}

/// The route helper then probes the metadata addresses in the namespace: a probe that finds one
/// answering (the helper's exit 4) leaves the run with no verdict, twice, naming a metadata address
/// and the probe, before the server starts, and every container and the volume are removed.
#[test]
fn a_probe_that_finds_the_metadata_address_answering_leaves_the_run_with_no_verdict() -> Result<()>
{
    helper_refusal_holds("probe", "probe-refused", &["metadata", "probe"], &[])
}

/// A route helper that ends any other way, killed (exit 137) say, after its routes were in, is
/// named as a helper that failed with its exit, not as one whose route could not be added; the run
/// has no verdict, twice, before the server starts, and every container and the volume are removed.
#[test]
fn a_route_helper_that_is_killed_is_named_with_its_exit() -> Result<()> {
    helper_refusal_holds(
        "killed",
        "helper-killed",
        &["route helper", "failed"],
        &["137"],
    )
}

/// Runs the case with the stand-in's route helper failing as `STUB_DOCKER_ROUTE_FAIL=<fail>` says,
/// and checks that the stand-in logged `<logged> <route helper>`, that the run had no verdict,
/// twice, each line naming `names` and then printing `figures`, that the server never started, and
/// that every container and the volume were removed.
fn helper_refusal_holds(fail: &str, logged: &str, names: &[&str], figures: &[&str]) -> Result<()> {
    let rig = Rig::with_docker(&format!("eval-docker-helper-{fail}"))?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1"],
        &[("STUB_DOCKER_ROUTE_FAIL", fail)],
    )?;
    let (left, volumes, log) = (rig.containers()?, rig.volumes()?, rig.docker_log());
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    no_verdict_twice(&printed, names, figures)?;
    let (server, runner, volume) = pair_of(&rig, 1)?;
    let (holder, route) = trusted_of(&rig, 1)?;
    line_at(&log, &format!("{logged} {route}"))?;
    for name in [&server, &runner] {
        assert!(
            !log.lines().any(|line| line == format!("start {name}")),
            "{name} started:\n{log}"
        );
    }
    assert!(
        left.is_empty() && volumes.is_empty(),
        "left {left:?} {volumes:?}\n{log}"
    );
    for name in [&holder, &route, &server, &runner] {
        line_at(&log, &format!("rm {name} removed"))?;
    }
    line_at(&log, &format!("volume-rm {volume} removed"))?;
    Ok(())
}

/// The case's thread keys, by which the summary joins the cases of one thread, are the server's:
/// read by the server's own ctx before the runner starts. A runner whose ctx names every thread
/// echo:C0LIE/1 changes nothing of what run.json carries.
#[test]
fn the_thread_keys_are_the_servers() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-thread-keys")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1"],
        &[("STUB_CTX_RUNNER_KEYS", "1")],
    )?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let run: serde_json::Value = serde_json::from_slice(&fs::read(
        rig.root.join("out/runs").join(CASE).join("1/run.json"),
    )?)?;
    let keys = run.get("thread_keys").cloned().unwrap_or_default();
    let keys: Vec<&str> = keys
        .as_array()
        .map(|keys| keys.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default();
    assert!(
        !keys.is_empty() && keys.iter().all(|key| key.starts_with("echo:C0EXAMPLE")),
        "run.json's thread keys: {keys:?}"
    );
    assert_eq!(
        run.get("requested").cloned().unwrap_or_default(),
        serde_json::json!(keys)
    );
    Ok(())
}

/// The image under test runs every tool `evals/run-case.sh` runs in the runner's container, so it
/// can leave a link where run-case.sh wrote results.jsonl, which the assembly reads: one to
/// /proc/self/environ would have it read the eval's environment. A runner file that is not a
/// regular file leaves the run with no verdict, twice, naming it, and the canary in the eval's
/// environment reaches no file.
#[test]
fn a_runner_file_left_as_a_link_leaves_the_run_with_no_verdict() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-runner-link")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1"],
        &[
            ("STUB_DOCKER_RUNNER_LINK", "/proc/self/environ"),
            ("OPERATOR_SECRET", "canary-operator-42"),
        ],
    )?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    no_verdict_twice(&printed, &["results.jsonl"], &[])?;
    let leaked = files_holding(&rig.root.join("out"), "canary-operator-42")?;
    assert!(leaked.is_empty(), "the eval's environment in {leaked:?}");
    Ok(())
}
