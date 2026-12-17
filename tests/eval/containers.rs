//! The container path (`scripts/eval run --image --server-image`) through the stand-in docker: a
//! run's two containers, what each is given and can reach, and the removal of each container and
//! volume on a stop or a signal.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::rig::{kill_all, Rig, CASE, GATEWAY, GATEWAY_ADDRESS, IMAGE, SERVER_IMAGE, TINY_IMAGE};
use super::{
    eval, figures_after, free_ports, job_lines, printed_line_holds, real_command, refusal_holds,
    repo, run_line_holds, support, text,
};

/// Whether `printed` names a container or a volume as one that may remain.
fn names_a_remainder(printed: &str) -> bool {
    printed.lines().any(|line| {
        line.starts_with("eval: container ")
            || line.starts_with("eval: containers ")
            || line.starts_with("eval: volume ")
    })
}

/// The names scripts/eval gave run `n` of case [`CASE`]: its server container, its runner
/// container and its data volume (`ctx-eval-<suffix>-<case>-<n>-server`, `-runner` and `-data`),
/// read from the containers the stand-in docker created.
fn pair_of(rig: &Rig, n: u32) -> Result<(String, String, String)> {
    let created = rig.docker_names("created")?;
    let server = created
        .iter()
        .find(|name| name.ends_with(&format!("-{CASE}-{n}-server")))
        .with_context(|| format!("no server container of run {n}: {created:?}"))?;
    let stem = server.strip_suffix("-server").unwrap_or(server);
    let runner = format!("{stem}-runner");
    anyhow::ensure!(
        created.contains(&runner),
        "no runner container of run {n}: {created:?}"
    );
    Ok((server.clone(), runner, format!("{stem}-data")))
}

/// The value of each `--mount` among the create arguments of container `name`.
fn mounts(rig: &Rig, name: &str) -> Result<Vec<String>> {
    Ok(rig
        .create_args(name)?
        .windows(2)
        .filter_map(|pair| match pair {
            [flag, value] if flag == "--mount" => Some(value.clone()),
            _ => None,
        })
        .collect())
}

/// The place of line `line` in log `log`.
fn line_at(log: &str, line: &str) -> Result<usize> {
    log.lines()
        .position(|logged| logged == line)
        .with_context(|| format!("the log has no line {line:?}:\n{log}"))
}

/// The container path: `--image` runs each run in two containers of images it leaves as they are,
/// building nothing. The server image's commits a copy of the case's tree, serves it and reads the
/// end state, on docker's bridge given the model gateway's address; the image under test's, whose
/// PATH finds no git, runs the runner in the server container's network namespace. Both mount the
/// case read-only and the run's data volume; the server writes to a directory of its own and the
/// runner to the run's; each setting reaches the runner by name, so no value is on docker's
/// command line, and the server is given none. The run is scored, and both containers and the
/// volume are removed.
#[test]
fn an_image_run_pairs_a_server_container_with_a_runner_container_without_git() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-pair")?;
    let port = free_ports(1)?;
    let output = rig
        .command("out", "1", "1", port)
        .args([
            "--image",
            IMAGE,
            "--server-image",
            SERVER_IMAGE,
            "--max-cost",
            "5",
            "--model",
            "provider/model-x",
            "--env",
            "CTX_CYCLE_MAX_WINDOWS=7",
            "--env",
            "STUB_WRITE=1",
        ])
        .output()?;
    let left = rig.containers()?;
    let volumes = rig.volumes()?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(left.is_empty(), "a container outlived its run: {left:?}");
    assert!(volumes.is_empty(), "a volume outlived its run: {volumes:?}");
    for (what, image) in [("image", IMAGE), ("server image", SERVER_IMAGE)] {
        assert!(
            printed.contains(&format!(
                "eval: {what} {image} (registry.example/ingest@sha256:0123abcd)\n"
            )),
            "{printed}"
        );
    }
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: pass 2 of 2 expectations met\n"
        )),
        "{printed}"
    );
    // C-eval's line whole, last: its figures are the point, and the README gives its text.
    assert_eq!(
        printed.lines().last().unwrap_or_default(),
        "eval: 1 cases, k=1: pass^k 1.000 (95% interval 0.025–1.000), per-run pass rate 1.000"
    );
    let (server, runner, volume) = pair_of(&rig, 1)?;
    // Each argument, a space apart: no scratch path holds a space.
    let case = format!(
        "type=bind,\"source={}\",target=/case,readonly",
        rig.cases.join(CASE).display()
    );
    let data = format!("type=volume,source={volume},target=/data");
    let script = format!(
        "type=bind,\"source={}\",target=/eval/run-case.sh,readonly",
        repo().join("evals/run-case.sh").display()
    );
    let tail = format!(
        "--case /case --out /out --data /data --engine replay --run eval-{CASE}-1 --port {port}"
    );
    // The server mounts nothing the runner lacks: its /out is its own filesystem's.
    let server_want = format!(
        "--init --name {server} --user 0 --cap-drop NET_RAW --add-host {GATEWAY}:{GATEWAY_ADDRESS} --mount {case} \
         --mount {data} --mount {script} \
         --entrypoint /bin/sh {SERVER_IMAGE} /eval/run-case.sh --role server {tail}"
    );
    assert_eq!(
        rig.create_args(&server)?,
        server_want.split(' ').collect::<Vec<_>>()
    );
    let runner_args = rig.create_args(&runner)?;
    // The provider file is in the eval's own temporary directory, whose name is its own.
    let models = runner_args
        .iter()
        .find(|arg| arg.ends_with("/models.yml\",target=/eval/models.yml,readonly"))
        .with_context(|| format!("no provider file mounted: {runner_args:?}"))?;
    let runner_want = format!(
        "--init --name {runner} --user 0 --cap-drop NET_RAW --network container:{server} -e CTX_MODEL_BASE_URL \
         -e ANTHROPIC_API_KEY -e CTX_CYCLE_MAX_WINDOWS -e STUB_WRITE -e CTX_MODEL --mount {case} \
         --mount {data} --mount {script} --mount type=bind,\"source={}\",target=/out \
         --mount {models} --entrypoint /bin/sh {IMAGE} /eval/run-case.sh --role runner {tail} \
         --models-file /eval/models.yml",
        rig.root.join("out/runs").join(CASE).join("1").display(),
    );
    assert_eq!(runner_args, runner_want.split(' ').collect::<Vec<_>>());
    // The values reach the runner from docker's own environment: the stand-in's container has no
    // other beside PATH, HOME and TMPDIR.
    assert_eq!(
        fs::read_to_string(rig.root.join("settings.log"))?,
        format!("CTX_MODEL=provider/model-x CTX_MODEL_BASE_URL=http://{GATEWAY}:9 ANTHROPIC_API_KEY=test-key CTX_CYCLE_MAX_WINDOWS=7\n")
    );
    // The runner's container found no git, and the server's found one.
    let log = rig.docker_log();
    line_at(&log, &format!("start {runner} git none"))?;
    let server_git = log
        .lines()
        .find_map(|line| line.strip_prefix(&format!("start {server} git ")))
        .with_context(|| format!("the server container never started:\n{log}"))?;
    assert_ne!(server_git, "none", "{log}");
    assert!(!log.lines().any(|line| line.starts_with("build")), "{log}");
    line_at(&log, &format!("volume-rm {volume} removed"))?;
    Ok(())
}

/// An `--image` run needs the server image it pairs the image under test with, and an
/// `--installed` run, which serves on this machine, takes none: each is refused with one line
/// why, before anything runs.
#[test]
fn an_image_run_needs_a_server_image_and_a_local_run_takes_none() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-server-image")?;
    let output = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--max-cost", "5"])
        .output()?;
    refusal_holds(&output, 2, "eval: ", &["--image", "--server-image"], &[])?;
    let output = rig
        .command("out", "1", "1", free_ports(1)?)
        .args([
            "--installed",
            "--server-image",
            SERVER_IMAGE,
            "--max-cost",
            "5",
        ])
        .output()?;
    refusal_holds(
        &output,
        2,
        "eval: ",
        &["--server-image", "--image", "--installed"],
        &[],
    )?;
    assert_eq!(rig.docker_log(), "", "nothing ran");
    assert!(!rig.root.join("out").exists(), "nothing was written");
    Ok(())
}

/// The runner reaches the server only at `http://127.0.0.1:<port>`, the loopback of the server
/// container's network namespace it runs in, and with no token: every ctx call in the runner's
/// container, the cycle's own among them, names that server and no audience. The server's
/// container publishes no port. The end state is read in the server's container, from a checkout
/// of its own.
#[test]
fn the_runner_reaches_the_server_on_its_loopback_with_no_token() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-loopback")?;
    let calls = rig.root.join("ctx.log");
    let port = free_ports(1)?;
    let output = rig
        .command("out", "1", "1", port)
        .args([
            "--image",
            IMAGE,
            "--server-image",
            SERVER_IMAGE,
            "--max-cost",
            "5",
            "--env",
            "STUB_WRITE=1",
        ])
        .env("STUB_CTX_LOG", &calls)
        .output()?;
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
    let logged = fs::read_to_string(&calls)?;
    let rows = logged
        .lines()
        .map(|line| {
            let row: Vec<&str> = line.splitn(4, '\t').collect();
            <[&str; 4]>::try_from(row).map_err(|row| anyhow::anyhow!("a bad log line: {row:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let loopback = format!("http://127.0.0.1:{port}");
    let runner_calls: Vec<&str> = rows
        .iter()
        .filter(|row| row[0] == runner)
        .map(|row| row[3])
        .collect();
    for row in rows.iter().filter(|row| row[0] == runner) {
        assert_eq!(
            (row[1], row[2]),
            (loopback.as_str(), "(unset)"),
            "a runner call named another server or an audience:\n{logged}"
        );
    }
    // It reached the server: the reach check, the case's threads, and the stand-in runner's read
    // and write of the record.
    for call in [
        "protocol",
        "thread --json ",
        "record show -- ",
        "record put -- ",
    ] {
        assert!(
            runner_calls.iter().any(|args| args.starts_with(call)),
            "the runner made no `ctx {call}` call:\n{logged}"
        );
    }
    let reads: Vec<&[&str; 4]> = rows
        .iter()
        .filter(|row| row[3].contains(" record show --json "))
        .collect();
    assert!(!reads.is_empty(), "no read of the end state:\n{logged}");
    for row in reads {
        assert!(
            row[0] == server && row[3].starts_with("--memory "),
            "an end-state read outside the server's checkout: {row:?}"
        );
    }
    let server_args = rig.create_args(&server)?;
    assert!(
        !server_args
            .iter()
            .any(|arg| arg == "-p" || arg.starts_with("--publish") || arg.starts_with("--network")),
        "{server_args:?}"
    );
    let runner_args = rig.create_args(&runner)?;
    assert!(
        runner_args.windows(2).any(|pair| matches!(
            pair,
            [flag, value] if flag == "--network" && *value == format!("container:{server}")
        )),
        "{runner_args:?}"
    );
    Ok(())
}

/// The runner reaches no file of the server's: the server writes its log and its reads of the end
/// state to a directory of its own, which the runner's container does not mount. The run's
/// directory is the runner's too, so the eval makes each file it writes there apart and renames it
/// into place: a link the runner leaves at one of those names is replaced, not written through.
/// Here the runner points a link at a file outside the run at each of them; the file is left as it
/// was, and the run is scored from the server's reads.
#[test]
fn the_runner_reaches_no_file_of_the_server_and_none_through_the_run_directory() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-reach")?;
    let outside = rig.root.join("outside.txt");
    fs::write(&outside, "kept\n")?;
    let plant = format!(
        "STUB_PLANT={}",
        outside.to_str().context("a UTF-8 scratch path")?
    );
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1", "--env", &plant],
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
    assert_eq!(
        fs::read_to_string(&outside)?,
        "kept\n",
        "the eval wrote through a link the runner left"
    );
    let run = rig.root.join("out/runs").join(CASE).join("1");
    for name in ["diff.tsv", "end.jsonl", "server.log", "run.json"] {
        assert!(
            !fs::symlink_metadata(run.join(name))?.is_symlink(),
            "{name} is still the runner's link"
        );
    }
    let (server, runner, _) = pair_of(&rig, 1)?;
    // The server's reads were copied out of its own filesystem, which nothing mounts: its mounts
    // are all the runner's too, and none of the runner's names the server's copy.
    let own = rig.root.join("out/servers").join(CASE).join("1");
    assert!(own.join("end/paths.tsv").is_file(), "no reads in {own:?}");
    line_at(&rig.docker_log(), &format!("cp {server}:/out/."))?;
    let own = own.display().to_string();
    let runner_mounts = mounts(&rig, &runner)?;
    let server_mounts = mounts(&rig, &server)?;
    assert!(
        server_mounts
            .iter()
            .all(|mount| runner_mounts.contains(mount)),
        "the server mounts what the runner lacks: {server_mounts:?} beside {runner_mounts:?}"
    );
    assert!(
        runner_mounts.iter().all(|mount| !mount.contains(&own)),
        "the runner mounts the server's directory: {runner_mounts:?}"
    );
    Ok(())
}

/// What container `name` was created with: the names its `-e` flags pass, its mounts, and each
/// other flag, which none of the two containers should have.
fn created_with(rig: &Rig, name: &str) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
    let (mut env, mut mounted, mut other) = (Vec::new(), Vec::new(), Vec::new());
    let mut args = rig.create_args(name)?.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--init" => {}
            "--name" | "--user" | "--network" | "--add-host" | "--entrypoint" => {
                args.next();
            }
            // NET_RAW dropped is the one capability flag either takes.
            "--cap-drop" => {
                let dropped = args.next().unwrap_or_default();
                if dropped != "NET_RAW" {
                    other.push(format!("--cap-drop {dropped}"));
                }
            }
            "-e" => env.extend(args.next()),
            "--mount" => mounted.extend(args.next()),
            flag if flag.starts_with('-') => other.push(arg),
            // The image: what follows is the container's command.
            _ => break,
        }
    }
    Ok((env, mounted, other))
}

/// Neither container gets more of the eval's environment, or of its machine, than its run needs.
/// With no --env and no --model, the runner's create passes only the model route's two variables
/// (`CTX_SERVER` it sets itself, inside), the server's passes none, and neither takes an env file or
/// any flag beyond the run's own. Their mounts are the case and evals/run-case.sh, read-only, the
/// run's data volume and the directory each writes to, and for the runner the provider file,
/// read-only: no docker socket, home directory, docker config or credential directory. A
/// credential path and a token in the eval's own environment reach neither.
#[test]
fn neither_container_gets_more_than_its_run_needs() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-least")?;
    let output = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args(["--max-cost", "5"])
        .env(
            "GOOGLE_APPLICATION_CREDENTIALS",
            rig.root.join("home/.config/gcloud/credentials.json"),
        )
        .env("GH_TOKEN", "a-token")
        .output()?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let (server, runner, volume) = pair_of(&rig, 1)?;
    let case = format!(
        "type=bind,\"source={}\",target=/case,readonly",
        rig.cases.join(CASE).display()
    );
    let data = format!("type=volume,source={volume},target=/data");
    let script = format!(
        "type=bind,\"source={}\",target=/eval/run-case.sh,readonly",
        repo().join("evals/run-case.sh").display()
    );
    let run_out = format!(
        "type=bind,\"source={}\",target=/out",
        rig.root.join("out/runs").join(CASE).join("1").display()
    );
    let (server_env, server_mounts, server_other) = created_with(&rig, &server)?;
    assert!(server_env.is_empty(), "the server is passed {server_env:?}");
    assert_eq!(server_mounts, [case.clone(), data.clone(), script.clone()]);
    let (runner_env, runner_mounts, runner_other) = created_with(&rig, &runner)?;
    assert_eq!(runner_env, ["CTX_MODEL_BASE_URL", "ANTHROPIC_API_KEY"]);
    let [rest @ .., models] = runner_mounts.as_slice() else {
        anyhow::bail!("the runner mounts nothing");
    };
    assert_eq!(rest, [case, data, script, run_out]);
    let home = rig.root.join("home").display().to_string();
    assert!(
        models.starts_with("type=bind,\"source=/")
            && models.ends_with("/models.yml\",target=/eval/models.yml,readonly")
            && !models.contains(&home),
        "the runner's provider file: {models}"
    );
    assert!(
        server_other.is_empty() && runner_other.is_empty(),
        "other flags: {server_other:?} {runner_other:?}"
    );
    Ok(())
}

/// Checks container `info`, one `docker inspect` entry, against docker's defaults: not
/// privileged, run as root, the capabilities `added` added and `dropped` dropped and no other, no
/// device, no host PID or IPC namespace, network mode `network`, no `-v` bind; its mounts
/// `mounts`, each `(type, source, target, read-only)` with a source ending in `/` matched by that
/// ending; and, past the image's own `image_env`, only the variables `env`.
#[allow(clippy::too_many_arguments)]
fn defaults_hold(
    info: &Value,
    network: &str,
    mounts: &[(&str, &str, &str, bool)],
    env: &[&str],
    image_env: &[Value],
    added: &[&str],
    dropped: &[&str],
) -> Result<()> {
    let at = |pointer: &str| info.pointer(pointer).cloned().unwrap_or(Value::Null);
    let none = |value: &Value| value.is_null() || value.as_array().is_some_and(Vec::is_empty);
    // Capability names as docker answers them, `CAP_` taken off, sorted.
    let caps = |value: &Value| -> Vec<String> {
        let mut caps: Vec<String> = value
            .as_array()
            .map(|caps| {
                caps.iter()
                    .filter_map(Value::as_str)
                    .map(|cap| cap.trim_start_matches("CAP_").to_owned())
                    .collect()
            })
            .unwrap_or_default();
        caps.sort();
        caps
    };
    anyhow::ensure!(at("/HostConfig/Privileged") == json!(false), "privileged");
    // Root, unprivileged: the runner must start as root, as run-cycle.sh hands its session to
    // ctx-agent and refuses to start as anyone else, and the server writes the data volume.
    anyhow::ensure!(
        at("/Config/User") == json!("0"),
        "user {}",
        at("/Config/User")
    );
    let (mut want_added, mut want_dropped) = (added.to_vec(), dropped.to_vec());
    want_added.sort_unstable();
    want_dropped.sort_unstable();
    let found_added = caps(&at("/HostConfig/CapAdd"));
    anyhow::ensure!(
        found_added == want_added,
        "capabilities added: {found_added:?}, not {want_added:?}"
    );
    let found_dropped = caps(&at("/HostConfig/CapDrop"));
    anyhow::ensure!(
        found_dropped == want_dropped,
        "capabilities dropped: {found_dropped:?}, not {want_dropped:?}"
    );
    anyhow::ensure!(
        none(&at("/HostConfig/Devices")),
        "devices: {}",
        at("/HostConfig/Devices")
    );
    anyhow::ensure!(
        at("/HostConfig/PidMode") == json!(""),
        "PID mode {}",
        at("/HostConfig/PidMode")
    );
    let ipc = at("/HostConfig/IpcMode");
    anyhow::ensure!(
        ["", "private", "shareable"]
            .iter()
            .any(|mode| ipc == json!(mode)),
        "IPC mode {ipc}"
    );
    anyhow::ensure!(
        at("/HostConfig/NetworkMode") == json!(network),
        "network mode {}",
        at("/HostConfig/NetworkMode")
    );
    anyhow::ensure!(
        none(&at("/HostConfig/Binds")),
        "-v binds: {}",
        at("/HostConfig/Binds")
    );
    mounts_hold(&at("/HostConfig/Mounts"), mounts)?;
    // Docker keeps no order of a container's variables, so they compare sorted.
    let mut passed: Vec<String> = at("/Config/Env")
        .as_array()
        .map(|all| {
            all.iter()
                .filter(|item| !image_env.contains(item))
                .filter_map(Value::as_str)
                .map(|item| item.split('=').next().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default();
    passed.sort();
    let mut wanted = env.to_vec();
    wanted.sort_unstable();
    anyhow::ensure!(
        passed == wanted,
        "variables passed: {passed:?}, not {wanted:?}"
    );
    Ok(())
}

/// Checks `docker inspect`'s `HostConfig.Mounts`, `found`, against `mounts`, each `(type, source,
/// target, read-only)`, a source that starts and ends with `/` matched by its ending.
fn mounts_hold(found: &Value, mounts: &[(&str, &str, &str, bool)]) -> Result<()> {
    let mounted = mount_list(found);
    anyhow::ensure!(
        mounted.len() == mounts.len(),
        "mounts {mounted:?}, not {mounts:?}"
    );
    for (kind, source, target, read_only) in mounts {
        anyhow::ensure!(
            mounted.iter().any(|(k, s, t, r)| k == kind
                && t == target
                && r == read_only
                && if source.starts_with('/') && source.ends_with('/') {
                    s.ends_with(source.trim_end_matches('/'))
                } else {
                    s == source
                }),
            "no {kind} mount of {source} at {target} (read-only {read_only}) among {mounted:?}"
        );
    }
    Ok(())
}

/// `docker inspect`'s `HostConfig.Mounts`, `found`, each as `(type, source, target, read-only)`.
fn mount_list(found: &Value) -> Vec<(String, String, String, bool)> {
    found
        .as_array()
        .map(|all| {
            all.iter()
                .map(|mount| {
                    let field = |name: &str| {
                        mount
                            .get(name)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    };
                    let read_only = mount
                        .get("ReadOnly")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    (field("Type"), field("Source"), field("Target"), read_only)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The real docker on PATH, when its daemon answers. Where none answers, a real-docker test skips,
/// saying so, except in CI (`CI` set, as GitHub sets it), where it fails: a test that skipped
/// there would pass without having looked.
fn real_docker() -> Result<Option<PathBuf>> {
    let docker = real_command("docker").ok();
    let answers = docker.as_ref().is_some_and(|docker| {
        Command::new(docker)
            .arg("info")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    });
    if answers {
        return Ok(docker);
    }
    anyhow::ensure!(
        std::env::var_os("CI").is_none(),
        "no docker daemon answers here, and CI is set: the real-docker tests run in CI, so they \
         fail rather than skip"
    );
    eprintln!("skipped: no docker daemon answers here");
    Ok(None)
}

/// The tag the real-docker test labelled `label` gives [`TINY_IMAGE`] as the image under test and
/// the server image: a name of its own, so a give-back helper that ran the image under test would
/// show it rather than the pinned digest.
fn under_test(label: &str) -> String {
    format!("ctx-eval-under-test:{label}-{}", std::process::id())
}

/// One run of [`TINY_IMAGE`], tagged [`under_test`] `label`, beside itself through the real
/// `docker`, with a credential path in the eval's environment and `env` besides: what docker made
/// is removed, and the tag, before the answer, the eval's output.
fn real_run(rig: &Rig, docker: &Path, label: &str, env: &[(&str, &str)]) -> Result<String> {
    let tag = under_test(label);
    let present = Command::new(docker)
        .args(["image", "inspect", TINY_IMAGE])
        .output()?
        .status
        .success();
    if !present {
        let pulled = Command::new(docker).args(["pull", TINY_IMAGE]).output()?;
        anyhow::ensure!(
            pulled.status.success(),
            "cannot pull {TINY_IMAGE}: {}",
            text(&pulled)
        );
    }
    let tagged = Command::new(docker)
        .args(["tag", TINY_IMAGE, &tag])
        .output()?;
    anyhow::ensure!(
        tagged.status.success(),
        "cannot tag {tag}: {}",
        text(&tagged)
    );
    let mut command = rig.command("out", "1", "1", free_ports(1)?);
    command
        .args(["--image", &tag, "--server-image", &tag])
        .args(["--max-cost", "5"])
        .env(
            "GOOGLE_APPLICATION_CREDENTIALS",
            rig.root.join("home/credentials.json"),
        );
    for (name, value) in env {
        command.env(name, value);
    }
    let output = command.output();
    let state = rig.root.join("docker");
    let listed = |file: &str| fs::read_to_string(state.join(file)).unwrap_or_default();
    // What a real docker made goes, before any assertion.
    for name in listed("created").lines() {
        Command::new(docker).args(["rm", "-f", name]).output()?;
    }
    for volume in listed("volumes").lines() {
        Command::new(docker)
            .args(["volume", "rm", "-f", volume])
            .output()?;
    }
    // Untagging leaves the image, which the pinned digest still names.
    Command::new(docker).args(["rmi", &tag]).output()?;
    Ok(text(&output?))
}

/// The `docker inspect` entries [`inspect_a_real_run`] answers: each container's name and entry.
struct Inspected {
    server: (String, Value),
    runner: (String, Value),
    helper: (String, Value),
}

/// [`real_run`] labelled `label`, answering the `docker inspect` entries of the server, the
/// runner and the give-back helper, as each was created.
fn inspect_a_real_run(rig: &Rig, docker: &Path, label: &str) -> Result<Inspected> {
    let printed = real_run(rig, docker, label, &[])?;
    let state = rig.root.join("docker");
    let created = fs::read_to_string(state.join("created")).unwrap_or_default();
    let server = created
        .lines()
        .find(|name| name.ends_with(&format!("-{CASE}-1-server")))
        .with_context(|| format!("no server container was created:\n{printed}"))?;
    let prefix = server
        .strip_suffix(&format!("-{CASE}-1-server"))
        .unwrap_or(server);
    let inspected = |name: String| -> Result<(String, Value)> {
        let read = fs::read(state.join(format!("{name}.json")))
            .with_context(|| format!("docker never created {name}:\n{printed}"))?;
        let all: Value = serde_json::from_slice(&read)
            .with_context(|| format!("{name}'s inspect:\n{printed}"))?;
        let entry = all.get(0).cloned().context("an empty inspect")?;
        Ok((name, entry))
    };
    Ok(Inspected {
        server: inspected(server.to_owned())?,
        runner: inspected(format!("{prefix}-{CASE}-1-runner"))?,
        helper: inspected(format!("{prefix}-give-back"))?,
    })
}

/// Every path under `dir`, `dir` itself among them, links not followed.
fn paths_under(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = vec![dir.to_path_buf()];
    let mut next = 0;
    while let Some(path) = found.get(next).cloned() {
        next += 1;
        if fs::symlink_metadata(&path)?.is_dir() {
            for entry in fs::read_dir(&path)? {
                found.push(entry?.path());
            }
        }
    }
    Ok(found)
}

/// What the containers write as root into the eval's out directory is given back to the user who
/// runs the eval, so that user can remove it. Each container runs as root, as the runner must
/// (run-cycle.sh hands its session to ctx-agent and refuses to start as anyone else) and as the
/// server writes the data volume. Here a real docker writes a file and a directory as root into
/// the run directory the runner's container mounts, once it is created; the server's copy comes
/// out by docker cp. After the eval, every path under the out directory is the user's.
#[test]
fn what_the_containers_write_as_root_is_given_back_to_the_user() -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-owner", &docker)?;
    let printed = real_run(&rig, &docker, "owner", &[("STUB_ROOT_WRITES", TINY_IMAGE)])?;
    // Each image is named by its own label, though the two are one image here.
    for label in ["eval: image ", "eval: server image "] {
        let line = format!("{label}{} ", under_test("owner"));
        assert!(
            printed.lines().any(|printed| printed.starts_with(&line)),
            "no line {line:?}:\n{printed}"
        );
    }
    let user = fs::metadata(&rig.root)?.uid();
    let paths = paths_under(&rig.root.join("out"))?;
    let planted = paths
        .iter()
        .filter(|path| path.file_name().is_some_and(|name| name == "root-written"))
        .count();
    // Two attempts, each with a run directory, the one a container mounts at /out, with two files.
    assert_eq!(planted, 4, "the root writes: {paths:#?}\n{printed}");
    let others: Vec<String> = paths
        .iter()
        .filter_map(|path| {
            let owner = fs::symlink_metadata(path).ok()?.uid();
            (owner != user).then(|| format!("{} ({owner})", path.display()))
        })
        .collect();
    assert!(
        others.is_empty(),
        "not the user's ({user}): {others:#?}\n{printed}"
    );
    eprintln!(
        "real docker give-back: {planted} files written as root, {} paths under out, every one uid {user}",
        paths.len()
    );
    Ok(())
}

/// Each container runs with docker's defaults, as a real docker made it, read from its `docker
/// inspect`: not privileged, no device, no host PID or IPC namespace, no variable of the eval's
/// own environment but those named here, a credential path among the ones that reach none.
/// - The server runs on docker's bridge with `NET_RAW` dropped, passed no variable, and mounts
///   nothing the runner lacks.
/// - The runner runs in the server's namespace with `NET_RAW` dropped, passed the model route's
///   two variables.
/// - The give-back helper runs the pinned [`TINY_IMAGE`], by its digest, not the image under
///   test, which here is a tag of its own; with no network, every capability dropped but `CHOWN`,
///   `DAC_OVERRIDE` and `FOWNER`; passed no variable; and `<out>/runs` as its one mount.
///
/// Where no docker daemon answers, the test skips, saying so, except in CI, where it fails.
#[test]
fn each_container_runs_with_dockers_defaults_and_no_raw_sockets() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-inspect", &docker)?;
    let Inspected {
        server: (server, server_info),
        runner: (runner, runner_info),
        helper: (helper, helper_info),
    } = inspect_a_real_run(&rig, &docker, "inspect")?;
    let volume = format!("{}-data", server.strip_suffix("-server").unwrap_or(&server));
    let image_env: Vec<Value> = serde_json::from_slice(
        &Command::new(&docker)
            .args([
                "image",
                "inspect",
                "--format",
                "{{json .Config.Env}}",
                TINY_IMAGE,
            ])
            .output()?
            .stdout,
    )?;
    let case = rig.cases.join(CASE).display().to_string();
    let script = repo().join("evals/run-case.sh").display().to_string();
    let runs = rig.root.join("out/runs");
    let run_out = runs.join(CASE).join("1").display().to_string();
    let runs = runs.display().to_string();
    let shared = [
        ("bind", case.as_str(), "/case", true),
        ("volume", volume.as_str(), "/data", false),
        ("bind", script.as_str(), "/eval/run-case.sh", true),
    ];
    // The server mounts nothing the runner lacks, as docker made them.
    let mounted =
        |info: &Value| mount_list(info.pointer("/HostConfig/Mounts").unwrap_or(&Value::Null));
    let (server_has, runner_has) = (mounted(&server_info), mounted(&runner_info));
    let lacking: Vec<_> = server_has
        .iter()
        .filter(|mount| !runner_has.contains(mount))
        .collect();
    anyhow::ensure!(
        lacking.is_empty(),
        "the server mounts what the runner lacks: {lacking:?}"
    );
    let net_raw = ["NET_RAW"];
    defaults_hold(
        &server_info,
        "bridge",
        &shared,
        &[],
        &image_env,
        &[],
        &net_raw,
    )
    .with_context(|| format!("the server container {server}"))?;
    let server_id = server_info
        .pointer("/Id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut runner_mounts = shared.to_vec();
    runner_mounts.extend([
        ("bind", run_out.as_str(), "/out", false),
        ("bind", "/models.yml/", "/eval/models.yml", true),
    ]);
    defaults_hold(
        &runner_info,
        &format!("container:{server_id}"),
        &runner_mounts,
        &["CTX_MODEL_BASE_URL", "ANTHROPIC_API_KEY"],
        &image_env,
        &[],
        &net_raw,
    )
    .with_context(|| format!("the runner container {runner}"))?;
    let helper_image = helper_info
        .pointer("/Config/Image")
        .cloned()
        .unwrap_or(Value::Null);
    anyhow::ensure!(
        helper_image == json!(TINY_IMAGE),
        "the give-back helper {helper} runs {helper_image}, not {TINY_IMAGE}"
    );
    defaults_hold(
        &helper_info,
        "none",
        &[("bind", runs.as_str(), "/give", false)],
        &[],
        &image_env,
        &["CHOWN", "DAC_OVERRIDE", "FOWNER"],
        &["ALL"],
    )
    .with_context(|| format!("the give-back helper {helper}"))?;
    for (role, info) in [
        ("server", &server_info),
        ("runner", &runner_info),
        ("give-back helper", &helper_info),
    ] {
        eprintln!("real docker inspect {role}: {}", inspect_summary(info));
    }
    Ok(())
}

/// What a `docker inspect` entry says of a container's image, user, privileges, namespaces,
/// mounts and variables, on one line.
fn inspect_summary(info: &Value) -> String {
    let at = |pointer: &str| info.pointer(pointer).cloned().unwrap_or(Value::Null);
    let targets: Vec<String> = mount_list(&at("/HostConfig/Mounts"))
        .into_iter()
        .map(|(kind, _, target, read_only)| {
            format!("{kind}:{target}{}", if read_only { ":ro" } else { "" })
        })
        .collect();
    let names: Vec<String> = at("/Config/Env")
        .as_array()
        .map(|all| {
            all.iter()
                .filter_map(Value::as_str)
                .map(|item| item.split('=').next().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default();
    json!({
        "Image": at("/Config/Image"),
        "User": at("/Config/User"),
        "Privileged": at("/HostConfig/Privileged"),
        "CapAdd": at("/HostConfig/CapAdd"),
        "CapDrop": at("/HostConfig/CapDrop"),
        "Devices": at("/HostConfig/Devices"),
        "PidMode": at("/HostConfig/PidMode"),
        "IpcMode": at("/HostConfig/IpcMode"),
        "NetworkMode": at("/HostConfig/NetworkMode"),
        "Binds": at("/HostConfig/Binds"),
        "Mounts": targets,
        "Env": names,
    })
    .to_string()
}

/// The give-back of what the runner wrote as root runs as the eval exits, once every verdict and
/// the summary are written, so nothing it touches is read after it. Its helper container is
/// created with exactly these arguments: a fixed image pinned by digest, the alpine the
/// real-docker tests run, never the image under test nor the server image, which an eval may be
/// run to judge; no variable; no network; every capability dropped but `CHOWN`, `DAC_OVERRIDE`
/// and `FOWNER`; and the run directories as its one mount. It is removed once it has run.
#[test]
fn the_give_back_runs_a_pinned_image_after_the_summary() -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let rig = Rig::with_docker("eval-docker-give-back")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1"],
        &[],
    )?;
    let left = rig.containers()?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(left.is_empty(), "left: {left:?}");
    let (server, _, _) = pair_of(&rig, 1)?;
    let helper = format!(
        "{}-give-back",
        server
            .strip_suffix(&format!("-{CASE}-1-server"))
            .unwrap_or(&server)
    );
    let created = rig.docker_names("created")?;
    let helpers: Vec<&String> = created
        .iter()
        .filter(|name| name.ends_with("-give-back"))
        .collect();
    assert_eq!(helpers, [&helper], "one give-back helper: {created:?}");
    let owner = fs::metadata(&rig.root)?;
    let want = format!(
        "--name {helper} --user 0 --network none --cap-drop ALL --cap-add CHOWN \
         --cap-add DAC_OVERRIDE --cap-add FOWNER --mount type=bind,\"source={}\",target=/give \
         --entrypoint chown {TINY_IMAGE} -R -h {}:{} /give",
        rig.root.join("out/runs").display(),
        owner.uid(),
        owner.gid(),
    );
    assert_eq!(
        rig.create_args(&helper)?,
        want.split(' ').collect::<Vec<_>>()
    );
    let log = rig.docker_log();
    line_at(&log, &format!("rm {helper} removed"))?;
    let summary = fs::read_to_string(rig.root.join("out/summary.txt"))?;
    assert_eq!(
        fs::read_to_string(rig.root.join(format!("docker/{helper}-saw-summary.txt")))?,
        summary,
        "the give-back ran before the summary was whole"
    );
    assert!(
        summary
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("eval: 1 cases, k=1: pass^k ")),
        "{summary}"
    );
    Ok(())
}

/// No container or volume outlives its run, however the run ends: each container is removed by
/// the id its create answered once the run has ended. A run whose runner writes nothing fails its
/// case; a run whose server's /out cannot be copied out of its container has no verdict, twice,
/// and the eval ends incomplete. (A pass, a stop, a signal and containers the stop cannot remove
/// have tests of their own.)
#[test]
fn no_container_or_volume_outlives_a_failed_run_or_a_refused_copy() -> Result<()> {
    for (label, env, want) in [
        ("eval-docker-fail", None, format!("eval: case {CASE} run 1: fail ")),
        (
            "eval-docker-cp-refused",
            Some(("STUB_DOCKER_CP_FAIL", "1")),
            format!("eval: case {CASE} run 1: error: could not be set up twice (exit 3: eval-run: cannot copy the server's /out out of its container)"),
        ),
    ] {
        let rig = Rig::with_docker(label)?;
        let output = rig.run_image("out", "1", 1, &["--max-cost", "5"], env.as_slice())?;
        let (left, volumes, log) = (rig.containers()?, rig.volumes()?, rig.docker_log());
        rig.remove_containers()?;
        let printed = text(&output);
        assert!(
            printed.lines().any(|line| line.starts_with(&want)),
            "{label}: no line {want:?}:\n{printed}"
        );
        assert!(
            left.is_empty() && volumes.is_empty(),
            "{label}: left {left:?} {volumes:?}\n{log}"
        );
        assert!(!names_a_remainder(&printed), "{label}: {printed}");
        let (server, runner, _) = pair_of(&rig, 1)?;
        for name in [&server, &runner] {
            line_at(&log, &format!("rm {name} removed"))?;
        }
    }
    Ok(())
}

/// A case directory and an out directory whose paths hold a `:` and a `,` are mounted whole:
/// docker splits a `-v` value at each `:`, so the eval gives each bind mount as `--mount`, its
/// source quoted as the CSV field docker reads. The run is scored as any other.
#[test]
fn a_case_path_holding_a_colon_is_mounted_whole() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-colon")?;
    let cases = rig.root.join("ca:ses,1");
    fs::rename(&rig.cases, &cases)?;
    let out = rig.root.join("out:1");
    let output = eval(&rig.root, &rig.bin)
        .env("CTX_MODEL_BASE_URL", format!("http://{GATEWAY}:9"))
        .args(["run", "--cases"])
        .arg(&cases)
        .arg("--out")
        .arg(&out)
        .args(["--k", "1", "--jobs", "1", "--port-base"])
        .arg(free_ports(1)?.to_string())
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args(["--max-cost", "5", "--env", "STUB_WRITE=1"])
        .output()?;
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
    let case_mount = format!(
        "type=bind,\"source={}\",target=/case,readonly",
        cases.join(CASE).display()
    );
    for name in [&server, &runner] {
        let mounted = mounts(&rig, name)?;
        assert!(mounted.contains(&case_mount), "{name}: {mounted:?}");
    }
    Ok(())
}

/// An `--image` run's containers cannot reach the host's own loopback from docker's bridge, so a
/// gateway there is refused before anything runs, as is one the host cannot resolve; the eval
/// prints one line why and starts nothing.
#[test]
fn an_image_run_refuses_a_gateway_its_containers_cannot_reach() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-gateway")?;
    for (url, names) in [
        ("http://127.0.0.1:9", &["127.0.0.1", "127.0.0.1"][..]),
        ("http://localhost:9/v1", &["localhost", "127.0.0.1"][..]),
        ("http://[::1]:9", &["[::1]", "[::1]"][..]),
        ("http://nowhere.invalid:9", &["nowhere.invalid"][..]),
    ] {
        let output = rig
            .command("out", "1", "1", free_ports(1)?)
            .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
            .args(["--max-cost", "5"])
            .env("CTX_MODEL_BASE_URL", url)
            .output()?;
        refusal_holds(&output, 2, "eval: ", names, &[]).context(url)?;
        assert_eq!(rig.docker_log(), "", "{url}: nothing ran");
    }
    Ok(())
}

/// A stop at --max-cost removes each run's containers, those docker was still creating when the
/// cost passed the cap among them: the eval creates a run's containers before it starts them, so
/// it acts on the stop once that create ends and finds them by name. Run 1's turn passes the cap
/// and then lets the create of run 2's runner container go on, which the stand-in holds up to 10 s
/// more for an rm of the container that is not there yet, as a stop that does not wait for the
/// create would send.
#[test]
fn a_cost_stop_removes_each_container_one_still_being_created_among_them() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-stop")?;
    let release = rig.root.join("release");
    let release_path = release.to_str().context("a UTF-8 scratch path")?;
    let touch = format!("STUB_TOUCH={release_path}");
    let output = rig.run_image(
        "out",
        "2",
        2,
        &[
            "--max-cost",
            "1",
            "--env",
            "STUB_COST=1.5",
            "--env",
            "STUB_SLEEP=600",
            "--env",
            &touch,
        ],
        &[
            ("STUB_DOCKER_HOLD", "-2-runner"),
            ("STUB_DOCKER_RELEASE", release_path),
            ("STUB_DOCKER_LINGER", "1"),
        ],
    )?;
    let log = rig.docker_log();
    let left = rig.containers()?;
    let volumes = rig.volumes()?;
    rig.remove_containers()?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The stop names the cap, $1, last.
    let stop = figures_after(&printed, "eval: stopping: ")?;
    assert_eq!(stop.last(), Some(&"1"), "{printed}");
    assert!(!printed.contains("pass^k"), "{printed}");
    assert!(!names_a_remainder(&printed), "{printed}");
    assert!(
        left.is_empty(),
        "a container outlived the stop: {left:?}\n{log}"
    );
    assert!(
        volumes.is_empty(),
        "a volume outlived the stop: {volumes:?}\n{log}"
    );
    assert!(survivors.is_empty(), "{survivors:#?}");
    assert!(release.exists(), "run 1's turn released run 2's create");
    let (first_server, first_runner, _) = pair_of(&rig, 1)?;
    let (second_server, held, _) = pair_of(&rig, 2)?;
    let released = line_at(&log, &format!("create-released {held}"))?;
    let ended = line_at(&log, &format!("create-end {held}"))?;
    let removed = line_at(&log, &format!("rm {held} removed"))?;
    assert!(released < ended && ended < removed, "{log}");
    for name in [first_server, first_runner, second_server] {
        line_at(&log, &format!("rm {name} removed"))?;
    }
    Ok(())
}

/// A reader of one of an eval's output streams, answering what it read once the stream closes.
type Reader = std::thread::JoinHandle<std::io::Result<String>>;

/// Waits for an eval `child`, its output read while it runs, and answers its exit status,
/// whether its output closed within 60 s of its exit, as it does when nothing it left holds it
/// open, and the readers of its standard output and error, which [`joined`] reads once they end.
fn read_eval(
    child: &mut std::process::Child,
) -> Result<(std::process::ExitStatus, bool, Reader, Reader)> {
    let read_all = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut read = String::new();
            pipe.read_to_string(&mut read).map(|_| read)
        })
    };
    let stdout = read_all(Box::new(child.stdout.take().context("the eval's output")?));
    let stderr = read_all(Box::new(child.stderr.take().context("the eval's errors")?));
    let status = child.wait()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !(stdout.is_finished() && stderr.is_finished()) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let closed = stdout.is_finished() && stderr.is_finished();
    Ok((status, closed, stdout, stderr))
}

/// What `reader` read, once it ends.
fn joined(reader: Reader) -> Result<String> {
    reader
        .join()
        .map_err(|_| anyhow::anyhow!("a reader of the eval panicked"))?
        .map_err(anyhow::Error::from)
}

/// The processes the rig's runs left, once each `docker start -a` the stand-in ran has ended,
/// which, after the test removes the containers the eval could not, takes seconds on a loaded
/// machine; each still running after 60 s is ended with `KILL` and answered.
fn survivors_after_removal(rig: &Rig) -> Result<Vec<String>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut survivors = rig.survivors()?;
    while !survivors.is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
        survivors = rig.survivors()?;
    }
    kill_all(&survivors);
    Ok(survivors)
}

/// A container the stop cannot remove is named with the command that removes it, and so is the
/// data volume it holds in use: the eval does not claim a clean stop it did not make. The eval's
/// output closes as the eval exits, though those containers still run: nothing of theirs holds it
/// open, so a reader of the eval does not wait for them (here they would run on for minutes).
#[test]
fn a_container_and_a_volume_the_eval_cannot_remove_are_named() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-remains")?;
    let mut eval = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args([
            "--max-cost",
            "1",
            "--env",
            "STUB_COST=1.5",
            "--env",
            "STUB_SLEEP=600",
        ])
        .env("STUB_DOCKER_RM_FAIL", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (status, closed, stdout, stderr) = read_eval(&mut eval)?;
    let left = rig.containers()?;
    let running: Vec<&String> = left
        .iter()
        .filter(|name| {
            rig.root
                .join("docker/containers")
                .join(name)
                .join("pid")
                .is_file()
        })
        .collect();
    let volumes = rig.volumes()?;
    rig.remove_containers()?;
    let survivors = survivors_after_removal(&rig)?;
    let printed = format!("{}{}", joined(stdout)?, joined(stderr)?);
    assert!(
        closed,
        "the eval's output stayed open 60 s after it exited, held by what it left:\n{printed}"
    );
    assert_eq!(status.code(), Some(1), "{printed}");
    // The stop prints no shell notice of a job it ended; the errors below still print.
    let jobs = job_lines(&printed);
    assert!(jobs.is_empty(), "the shell's job lines: {jobs:#?}");
    let (server, runner, volume) = pair_of(&rig, 1)?;
    // The give-back helper runs after the stop, and the removal that fails for the run's two
    // containers fails for it too.
    let helper = format!(
        "{}-give-back",
        server
            .strip_suffix(&format!("-{CASE}-1-server"))
            .unwrap_or(&server)
    );
    assert_eq!(
        left,
        [helper.as_str(), runner.as_str(), server.as_str()],
        "the containers named are the ones left"
    );
    printed_line_holds(
        &printed,
        &format!("eval: container {helper} "),
        &[&format!("docker rm -f {helper}")],
        &[],
    )?;
    assert_eq!(
        volumes,
        [volume.as_str()],
        "the volume named is the one left"
    );
    assert_eq!(
        running,
        [&runner, &server],
        "the eval returned only once the containers it could not remove had ended"
    );
    let summary = fs::read_to_string(rig.root.join("out/summary.txt"))?;
    // Each is named with the command that removes it, in the output and in summary.txt.
    for said in [&printed, &summary] {
        for name in [&server, &runner] {
            printed_line_holds(
                said,
                &format!("eval: container {name} "),
                &[&format!("docker rm -f {name}")],
                &[],
            )?;
        }
        printed_line_holds(
            said,
            &format!("eval: volume {volume} "),
            &[&format!("docker volume rm {volume}")],
            &[],
        )?;
    }
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A signal that lands while docker creates a run's containers removes them once the create ends:
/// the eval names the containers it is creating, and its cleanup removes them before any start.
#[test]
fn a_signal_during_a_create_removes_the_containers_once_they_exist() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-signal")?;
    let release = rig.root.join("release");
    let eval = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args(["--max-cost", "5"])
        .env("STUB_DOCKER_HOLD", format!("-{CASE}-1-runner"))
        .env("STUB_DOCKER_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let signalled =
        support::wait_for_path(&rig.root.join("docker/held"), "the create").and_then(|()| {
            let killed = Command::new("kill")
                .args(["-TERM", &eval.id().to_string()])
                .status()?;
            anyhow::ensure!(killed.success(), "kill -TERM {} failed", eval.id());
            std::thread::sleep(std::time::Duration::from_millis(500));
            Ok(())
        });
    fs::write(&release, "")?;
    let output = eval.wait_with_output()?;
    signalled?;
    let log = rig.docker_log();
    let left = rig.containers()?;
    let volumes = rig.volumes()?;
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(printed.contains("eval: stopped by a signal\n"), "{printed}");
    assert!(!names_a_remainder(&printed), "{printed}");
    assert!(
        left.is_empty() && volumes.is_empty(),
        "what the create made after the signal remains: {left:?} {volumes:?}\n{log}"
    );
    let (server, runner, _) = pair_of(&rig, 1)?;
    let ended = line_at(&log, &format!("create-end {runner}"))?;
    for name in [&server, &runner] {
        assert!(
            ended < line_at(&log, &format!("rm {name} removed"))?,
            "{log}"
        );
        let start = format!("start {name}");
        assert!(!log.lines().any(|line| line == start), "{log}");
    }
    Ok(())
}

/// A container create the daemon holds does not hold the cost watch: run 1 spends past the cap
/// while the create of run 2's runner container is still held, and the eval stops then, ends the
/// held create after waiting 30 s for it, and names its containers and volume, which the daemon may
/// still make. The create is never let go while the eval runs, so an eval that waited on it could
/// not stop before the test lets it go.
#[test]
fn the_cost_watch_goes_on_while_a_create_is_held() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-create-watch")?;
    let release = rig.root.join("release");
    let mut eval = rig
        .command("out", "2", "2", free_ports(2)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args([
            "--max-cost",
            "1",
            "--env",
            "STUB_COST=1.5",
            "--env",
            "STUB_SLEEP=600",
        ])
        .env("STUB_DOCKER_HOLD", format!("-{CASE}-2-runner"))
        .env("STUB_DOCKER_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // The stand-in holds the create up to 300 s: well past the stop and its 30 s wait.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(200);
    while eval.try_wait()?.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let stopped_while_held = eval.try_wait()?.is_some();
    fs::write(&release, "")?;
    let output = eval.wait_with_output()?;
    let log = rig.docker_log();
    rig.remove_containers()?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert!(
        stopped_while_held,
        "the eval did not stop while the create was held:\n{printed}\n{log}"
    );
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The reading the stop was decided on, run 1's $1.50, and the cap, $1.
    printed_line_holds(&printed, "eval: stopping: ", &[], &["1.500000", "1"])?;
    let held = log
        .lines()
        .find_map(|line| {
            line.strip_prefix("create-start ")
                .filter(|name| name.ends_with(&format!("-{CASE}-2-runner")))
        })
        .context(format!("run 2's runner create: {log}"))?
        .to_owned();
    assert!(
        !log.lines()
            .any(|line| line == format!("create-released {held}")),
        "{log}"
    );
    let stem = held.strip_suffix("-runner").unwrap_or(&held);
    let server = format!("{stem}-server");
    let volume = format!("{stem}-data");
    // The held create's containers and volume are named with the commands that remove them.
    printed_line_holds(
        &printed,
        "eval: containers ",
        &[
            &server,
            &held,
            &format!("docker rm -f {server} {held}"),
            &format!("docker volume rm {volume}"),
        ],
        &[],
    )?;
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A stop starts every container's removal at once, so no run spends while another is removed:
/// each `docker rm -f` starts before any of them ends, though each takes 2 s.
#[test]
fn a_stop_removes_every_container_at_once() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-parallel-stop")?;
    let output = rig.run_image(
        "out",
        "2",
        2,
        &[
            "--max-cost",
            "2",
            "--env",
            "STUB_COST=1.5",
            "--env",
            "STUB_SLEEP=600",
        ],
        &[("STUB_DOCKER_RM_DELAY", "2")],
    )?;
    let log = rig.docker_log();
    rig.remove_containers()?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The reading the stop was decided on, both runs' $1.50, and the cap, $2.
    printed_line_holds(&printed, "eval: stopping: ", &[], &["3.000000", "2"])?;
    // The run's containers, not the give-back helper the eval runs as it exits.
    let created: Vec<String> = rig
        .docker_names("created")?
        .into_iter()
        .filter(|name| !name.ends_with("-give-back"))
        .collect();
    anyhow::ensure!(created.len() == 4, "two pairs of containers: {created:?}");
    let ended = created
        .iter()
        .map(|name| line_at(&log, &format!("rm {name} removed")))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .min()
        .unwrap_or_default();
    for name in &created {
        assert!(line_at(&log, &format!("rm-start {name}"))? < ended, "{log}");
    }
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}
