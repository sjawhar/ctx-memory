//! The container path (`scripts/eval run --image --server-image`) through the stand-in docker: a
//! run's four containers, what each is given, the server's /out copied out, the give-back helper,
//! and the removal of each container and volume as a run ends. What the containers can read of the
//! eval's, and the eval of theirs, is in `container_isolation.rs`; their stops and signals in
//! `container_stops.rs`; and their checks on a real docker in `real_containers.rs`.

use std::fs;

use anyhow::{Context as _, Result};

use super::namespace_probe::helper_script;
use super::no_verdict::no_verdict_twice;
use super::rig::{Rig, CASE, GATEWAY, GATEWAY_ADDRESS, IMAGE, SERVER_IMAGE, TINY_IMAGE};
use super::{eval, free_ports, printed_line_holds, refusal_holds, repo, run_line_holds, text};

/// Whether `printed` names a container or a volume as one that may remain.
pub(super) fn names_a_remainder(printed: &str) -> bool {
    printed.lines().any(|line| {
        line.starts_with("eval: container ")
            || line.starts_with("eval: containers ")
            || line.starts_with("eval: volume ")
    })
}

/// The names scripts/eval gave run `n` of case [`CASE`]: its server container, its runner
/// container and its data volume (`ctx-eval-<suffix>-<case>-<n>-server`, `-runner` and `-data`),
/// read from the containers the stand-in docker created.
pub(super) fn pair_of(rig: &Rig, n: u32) -> Result<(String, String, String)> {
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

/// The names of run `n` of case [`CASE`]'s two trusted containers: the holder of its network
/// namespace and the route helper (`ctx-eval-<suffix>-<case>-<n>-net` and `-route`), both of which
/// the stand-in docker created.
pub(super) fn trusted_of(rig: &Rig, n: u32) -> Result<(String, String)> {
    let (server, _, _) = pair_of(rig, n)?;
    let stem = server.strip_suffix("-server").unwrap_or(&server);
    let (holder, route) = (format!("{stem}-net"), format!("{stem}-route"));
    let created = rig.docker_names("created")?;
    anyhow::ensure!(
        created.contains(&holder) && created.contains(&route),
        "no holder or route helper of run {n}: {created:?}"
    );
    Ok((holder, route))
}

/// The eval's own temporary directory, read from the provider file the runner `name` mounts there.
fn eval_files_of(rig: &Rig, name: &str) -> Result<String> {
    let mounted = mounts(rig, name)?;
    mounted
        .iter()
        .find_map(|mount| {
            mount
                .strip_prefix("type=bind,\"source=")?
                .strip_suffix("/models.yml\",target=/eval/models.yml,readonly")
                .map(str::to_owned)
        })
        .with_context(|| format!("no provider file mounted: {mounted:?}"))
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
pub(super) fn line_at(log: &str, line: &str) -> Result<usize> {
    log.lines()
        .position(|logged| logged == line)
        .with_context(|| format!("the log has no line {line:?}:\n{log}"))
}

/// The container path: `--image` runs each run in containers of images it leaves as they are,
/// building nothing. A holder of the pinned trusted image holds the run's network namespace on
/// docker's bridge, with no capability, variable or mount, for 6 hours at most; a route helper of
/// the same image blackholes the metadata addresses in it and probes that 169.254.169.254 answers
/// there neither by route nor on the link, with `NET_ADMIN` alone; then the server image's
/// container commits a copy of the case's tree, serves it and reads the end state, and the image
/// under test's, whose PATH finds no git, runs the runner, both in that namespace. Both mount
/// the case's inputs, without its answer key, read-only, the run's data volume, and the eval's
/// hosts file and resolv.conf read-only at /etc/hosts and /etc/resolv.conf, which hold the
/// gateway's address and a nameserver nothing answers; the runner writes to the run's directory;
/// the settings reach the runner from an env file, so no value is on docker's command line, and the
/// server is given none. The run is scored, and every container and the volume are removed.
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
    create_args_hold(&rig, port)?;
    let (server, runner, volume) = pair_of(&rig, 1)?;
    let (holder, route) = trusted_of(&rig, 1)?;
    // The values reach the runner from the env file: the stand-in's container has no other
    // beside PATH, HOME and TMPDIR.
    assert_eq!(
        fs::read_to_string(rig.root.join("settings.log"))?,
        format!("CTX_MODEL=provider/model-x CTX_MODEL_BASE_URL=http://{GATEWAY}:9 ANTHROPIC_API_KEY=test-key CTX_CYCLE_MAX_WINDOWS=7\n")
    );
    // Both mount the eval's hosts file, which names the gateway at the host's address for it, and
    // its resolv.conf, whose one nameserver is in the blackholed range.
    for name in [&server, &runner] {
        let hosts = fs::read_to_string(rig.root.join(format!("docker/{name}-hosts")))?;
        assert!(
            hosts
                .lines()
                .any(|line| line == format!("{GATEWAY_ADDRESS} {GATEWAY}")),
            "{name}: {hosts}"
        );
        assert_eq!(
            fs::read_to_string(rig.root.join(format!("docker/{name}-resolv")))?,
            "nameserver 169.254.0.53\n",
            "{name}"
        );
    }
    // The runner's container found no git, and the server's found one; the route helper, whose
    // script create_args_hold checks, ran before the server started.
    let log = rig.docker_log();
    line_at(&log, &format!("start {runner} git none"))?;
    let server_git = log
        .lines()
        .find_map(|line| line.strip_prefix(&format!("start {server} git ")))
        .with_context(|| format!("the server container never started:\n{log}"))?;
    assert_ne!(server_git, "none", "{log}");
    assert!(
        line_at(&log, &format!("route {route}"))? < line_at(&log, &format!("start {server}"))?,
        "{log}"
    );
    assert!(!log.lines().any(|line| line.starts_with("build")), "{log}");
    for name in [&holder, &route, &server, &runner] {
        line_at(&log, &format!("rm {name} removed"))?;
    }
    line_at(&log, &format!("volume-rm {volume} removed"))?;
    Ok(())
}

/// Checks the create arguments of run 1's four containers, as
/// [`an_image_run_pairs_a_server_container_with_a_runner_container_without_git`] runs it on `port`,
/// each argument a space apart (no scratch path holds a space) but the route helper's script, which
/// is scripts/eval's own `HELPER_SCRIPT` ([`helper_script`]).
fn create_args_hold(rig: &Rig, port: u16) -> Result<()> {
    let (server, runner, volume) = pair_of(rig, 1)?;
    let (holder, route) = trusted_of(rig, 1)?;
    let files = eval_files_of(rig, &runner)?;
    let want = |args: String| -> Vec<String> { args.split(' ').map(str::to_owned).collect() };
    // The holder's eth0 has IPv6 off (an endpoint sysctl) and strict reverse-path filtering.
    assert_eq!(
        rig.create_args(&holder)?,
        want(format!(
            "--name {holder} --user 0 --network \
             name=bridge,driver-opt=com.docker.network.endpoint.sysctls=net.ipv6.conf.IFNAME.disable_ipv6=1 \
             --sysctl net.ipv4.conf.all.rp_filter=1 --cap-drop ALL --entrypoint sleep {TINY_IMAGE} 21600"
        ))
    );
    let mut route_args = want(format!(
        "--name {route} --user 0 --network container:{holder} --cap-drop ALL --cap-add NET_ADMIN \
         --entrypoint /bin/sh {TINY_IMAGE} -c"
    ));
    route_args.push(helper_script()?);
    assert_eq!(rig.create_args(&route)?, route_args);
    let shared = format!(
        "--network container:{holder} --mount type=bind,\"source={files}/inputs/{CASE}\",target=/case,readonly \
         --mount type=volume,source={volume},target=/data \
         --mount type=bind,\"source={}\",target=/eval/run-case.sh,readonly \
         --mount type=bind,\"source={files}/hosts\",target=/etc/hosts,readonly \
         --mount type=bind,\"source={files}/resolv.conf\",target=/etc/resolv.conf,readonly",
        repo().join("evals/run-case.sh").display()
    );
    let tail = format!(
        "--case /case --out /out --data /data --engine replay --run eval-{CASE}-1 --port {port}"
    );
    // The server mounts nothing the runner lacks: its /out is its own filesystem's.
    assert_eq!(
        rig.create_args(&server)?,
        want(format!(
            "--init --name {server} --user 0 --cap-drop NET_RAW {shared} \
             --entrypoint /bin/sh {SERVER_IMAGE} /eval/run-case.sh --role server {tail}"
        ))
    );
    assert_eq!(
        rig.create_args(&runner)?,
        want(format!(
            "--init --name {runner} --user 0 --cap-drop NET_RAW {shared} -e CTX_MODEL_BASE_URL \
             -e ANTHROPIC_API_KEY --env-file {files}/runner.env --mount type=bind,\"source={}\",target=/out \
             --mount type=bind,\"source={files}/models.yml\",target=/eval/models.yml,readonly \
             --entrypoint /bin/sh {IMAGE} /eval/run-case.sh --role runner {tail} \
             --models-file /eval/models.yml",
            rig.root.join("out/runs").join(CASE).join("1").display(),
        ))
    );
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

/// The runner reaches the server only at `http://127.0.0.1:<port>`, the loopback of the network
/// namespace they share, the trusted holder's, and with no token: every ctx call in the runner's
/// container, the cycle's own among them, names that server and no audience. No container of the
/// run publishes a port. The end state is read in the server's container, from a checkout of its
/// own.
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
    let (holder, _) = trusted_of(&rig, 1)?;
    for name in [&holder, &server, &runner] {
        let args = rig.create_args(name)?;
        assert!(
            !args
                .iter()
                .any(|arg| arg == "-p" || arg == "-P" || arg.starts_with("--publish")),
            "{name}: {args:?}"
        );
    }
    for name in [&server, &runner] {
        let args = rig.create_args(name)?;
        assert!(
            args.windows(2).any(|pair| matches!(
                pair,
                [flag, value] if flag == "--network" && *value == format!("container:{holder}")
            )),
            "{name}: {args:?}"
        );
    }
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
            "--name" | "--user" | "--network" | "--entrypoint" => {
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
/// any flag beyond the run's own. Their mounts are the case's inputs (without its answer key),
/// evals/run-case.sh and the eval's hosts file, read-only, and the run's data volume, and for the
/// runner the directory it writes to and the provider file, read-only: no docker socket, home
/// directory, docker config or credential directory. A credential path and a token in the eval's
/// own environment reach neither.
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
    let files = eval_files_of(&rig, &runner)?;
    let case = format!("type=bind,\"source={files}/inputs/{CASE}\",target=/case,readonly");
    let hosts = format!("type=bind,\"source={files}/hosts\",target=/etc/hosts,readonly");
    let resolv =
        format!("type=bind,\"source={files}/resolv.conf\",target=/etc/resolv.conf,readonly");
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
    assert_eq!(
        server_mounts,
        [
            case.clone(),
            data.clone(),
            script.clone(),
            hosts.clone(),
            resolv.clone()
        ]
    );
    let (runner_env, runner_mounts, runner_other) = created_with(&rig, &runner)?;
    assert_eq!(runner_env, ["CTX_MODEL_BASE_URL", "ANTHROPIC_API_KEY"]);
    let [rest @ .., models] = runner_mounts.as_slice() else {
        anyhow::bail!("the runner mounts nothing");
    };
    assert_eq!(rest, [case, data, script, hosts, resolv, run_out]);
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

/// A give-back that cannot run is named, with a command that does the same as the helper would:
/// the pinned image, no network, every capability dropped but `CHOWN`, `DAC_OVERRIDE` and
/// `FOWNER`, and `<out>/runs` as its one mount, quoted for the shell and as the CSV field docker
/// reads, so an out directory whose path holds a `,` or a `'` is read whole. The run is scored.
#[test]
fn a_give_back_that_cannot_run_names_a_command_with_its_limits() -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let rig = Rig::with_docker("eval-docker-give-back-fails")?;
    let out = rig.root.join("ou,t'1");
    let output = eval(&rig.root, &rig.bin)
        .env("CTX_MODEL_BASE_URL", format!("http://{GATEWAY}:9"))
        .env("STUB_DOCKER_START_FAIL", "-give-back")
        .args(["run", "--cases"])
        .arg(&rig.cases)
        .arg("--out")
        .arg(&out)
        .args(["--k", "1", "--jobs", "1", "--port-base"])
        .arg(free_ports(1)?.to_string())
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args(["--max-cost", "5", "--env", "STUB_WRITE=1"])
        .output()?;
    rig.remove_containers()?;
    let printed = text(&output);
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: pass "),
        &[],
        &["2", "2"],
    )?;
    let owner = fs::metadata(&rig.root)?;
    let runs = out.join("runs").display().to_string();
    let want = format!(
        "docker run --rm --user 0 --network none --cap-drop ALL --cap-add CHOWN \
         --cap-add DAC_OVERRIDE --cap-add FOWNER --mount 'type=bind,\"source={}\",target=/give' \
         --entrypoint chown {TINY_IMAGE} -R -h {}:{} /give",
        runs.replace('\'', "'\\''"),
        owner.uid(),
        owner.gid()
    );
    let line = printed
        .lines()
        .find(|line| line.starts_with("eval: what the runner wrote under "))
        .with_context(|| format!("no give-back line:\n{printed}"))?;
    assert_eq!(
        line.split_once("give it back with ")
            .map(|(_, command)| command),
        Some(want.as_str()),
        "{line}"
    );
    Ok(())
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
/// the id its create answered once the run has ended, and then the run's data volume. A run whose
/// runner writes nothing fails its case. A run whose server's /out cannot be copied out of its
/// container has no verdict, twice, naming /out, and the eval ends incomplete, exit 1, with no run
/// scored and no summary. (A pass, a stop, a signal and containers the stop cannot remove have
/// tests of their own.)
#[test]
fn no_container_or_volume_outlives_a_failed_run_or_a_refused_copy() -> Result<()> {
    for (label, refuse_copy) in [
        ("eval-docker-fail", false),
        ("eval-docker-cp-refused", true),
    ] {
        let rig = Rig::with_docker(label)?;
        let env: &[(&str, &str)] = if refuse_copy {
            &[("STUB_DOCKER_CP_FAIL", "1")]
        } else {
            &[]
        };
        let output = rig.run_image("out", "1", 1, &["--max-cost", "5"], env)?;
        let (left, volumes, log) = (rig.containers()?, rig.volumes()?, rig.docker_log());
        rig.remove_containers()?;
        let printed = text(&output);
        if refuse_copy {
            assert_eq!(output.status.code(), Some(1), "{label}: {printed}");
            no_verdict_twice(&printed, &["/out"], &[]).context(label)?;
            // The incomplete eval: 1 run could not be run or scored; $0.02 spent, the stand-in
            // runner's one $0.01 turn in each attempt; 0 of 1 scored.
            printed_line_holds(
                &printed,
                "eval: incomplete: ",
                &[],
                &["1", "0.020000", "0", "1"],
            )
            .context(label)?;
            for scored in ["pass ", "fail "] {
                let line = format!("eval: case {CASE} run 1: {scored}");
                assert!(
                    !printed.lines().any(|printed| printed.starts_with(&line)),
                    "{label}: a scored verdict:\n{printed}"
                );
            }
            assert!(
                !printed.contains("pass^k"),
                "{label}: a summary:\n{printed}"
            );
        } else {
            let line = format!("eval: case {CASE} run 1: fail ");
            assert!(
                printed.lines().any(|printed| printed.starts_with(&line)),
                "{label}: no line {line:?}:\n{printed}"
            );
        }
        assert!(
            left.is_empty() && volumes.is_empty(),
            "{label}: left {left:?} {volumes:?}\n{log}"
        );
        assert!(!names_a_remainder(&printed), "{label}: {printed}");
        let (server, runner, volume) = pair_of(&rig, 1)?;
        let (holder, route) = trusted_of(&rig, 1)?;
        for name in [&holder, &route, &server, &runner] {
            line_at(&log, &format!("rm {name} removed")).context(label)?;
        }
        line_at(&log, &format!("volume-rm {volume} removed")).context(label)?;
    }
    Ok(())
}

/// The server half waits for the runner-done mark with no time limit, so a mark the eval cannot
/// make (`docker exec` fails) must not leave it waiting: the eval tries 3 times, then kills the
/// server, and the run has no verdict, twice, and leaves no container or volume. An eval that
/// waited would never end; it is given [`HANG_SECONDS`].
#[test]
fn a_runner_done_mark_that_cannot_be_made_ends_the_run_with_no_verdict() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-done-refused")?;
    let eval = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args(["--max-cost", "5", "--env", "STUB_WRITE=1"])
        .env("STUB_DOCKER_EXEC_FAIL", "touch")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let (ended, output) = wait_or_end(&rig, eval, HANG_SECONDS)?;
    let (left, volumes, log) = (rig.containers()?, rig.volumes()?, rig.docker_log());
    rig.remove_containers()?;
    let survivors = rig.survivors()?;
    super::rig::kill_all(&survivors);
    let printed = text(&output);
    assert!(
        ended,
        "the eval did not end within {HANG_SECONDS} s:\n{printed}\n{log}"
    );
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // No verdict, twice, after the 3 tries.
    no_verdict_twice(&printed, &[], &["3"])?;
    let (server, runner, volume) = pair_of(&rig, 1)?;
    let (holder, route) = trusted_of(&rig, 1)?;
    let refused = log
        .lines()
        .filter(|line| line.starts_with(&format!("exec-refused {server} touch ")))
        .count();
    assert_eq!(refused, 6, "3 tries in each attempt:\n{log}");
    let killed = log
        .lines()
        .filter(|line| *line == format!("kill {server}"))
        .count();
    assert_eq!(killed, 2, "the server killed in each attempt:\n{log}");
    assert!(
        left.is_empty() && volumes.is_empty(),
        "left {left:?} {volumes:?}\n{log}"
    );
    for name in [&holder, &route, &server, &runner] {
        line_at(&log, &format!("rm {name} removed"))?;
    }
    line_at(&log, &format!("volume-rm {volume} removed"))?;
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A run of [`IMAGE`] beside [`SERVER_IMAGE`] whose server leaves `plant` in its /out, as a hostile
/// server image could (`STUB_DOCKER_CP_PLANT`), with a canary in the eval's own environment; given
/// [`HANG_SECONDS`], since a FIFO read would wait forever. The answer is whether it ended, and its
/// output.
fn run_with_planted(rig: &Rig, plant: &str) -> Result<(bool, std::process::Output)> {
    let eval = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args(["--max-cost", "5", "--env", "STUB_WRITE=1"])
        .env("STUB_DOCKER_CP_PLANT", plant)
        .env("OPERATOR_SECRET", "canary-operator-42")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let (ended, output) = wait_or_end(rig, eval, HANG_SECONDS)?;
    rig.remove_containers()?;
    super::rig::kill_all(&rig.survivors()?);
    Ok((ended, output))
}

/// How long a test gives an eval that would never end without the guard it tests: many times what
/// its runs take, two attempts of one run, even on a machine whose load is several times its CPUs
/// (a load average of 2,000 on 288 here, where 120 s was not enough), so only a hang reaches it.
const HANG_SECONDS: u64 = 600;

/// Waits up to `seconds` for `eval` to end, and answers whether it did and its output. One that does
/// not end is ended with `KILL`, and so is what it left, which holds its output open and would hold
/// the read of it forever.
fn wait_or_end(
    rig: &Rig,
    mut eval: std::process::Child,
    seconds: u64,
) -> Result<(bool, std::process::Output)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    while eval.try_wait()?.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let ended = eval.try_wait()?.is_some();
    if !ended {
        eval.kill()?;
        super::rig::kill_all(&rig.survivors()?);
    }
    Ok((ended, eval.wait_with_output()?))
}

/// The regular files under `dir` that hold `needle`, links not followed.
pub(super) fn files_holding(dir: &std::path::Path, needle: &str) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(path) = todo.pop() {
        let kind = fs::symlink_metadata(&path)?.file_type();
        if kind.is_dir() {
            for entry in fs::read_dir(&path)? {
                todo.push(entry?.path());
            }
        } else if kind.is_file() && String::from_utf8_lossy(&fs::read(&path)?).contains(needle) {
            found.push(path.display().to_string());
        }
    }
    Ok(found)
}

/// Checks a run whose server left `plant` in /out, something that is neither a file nor a
/// directory: no verdict, twice, naming `named`, and the canary in the eval's environment in no file
/// of the out directory.
fn planted_has_no_verdict(plant: &str, named: &str) -> Result<()> {
    let label = format!("eval-docker-plant-{plant}");
    let rig = Rig::with_docker(&label)?;
    let (ended, output) = run_with_planted(&rig, plant)?;
    let printed = text(&output);
    assert!(
        ended,
        "the eval did not end within {HANG_SECONDS} s:\n{printed}"
    );
    assert_eq!(output.status.code(), Some(1), "{printed}");
    no_verdict_twice(&printed, &[named], &[])?;
    let leaked = files_holding(&rig.root.join("out"), "canary-operator-42")?;
    assert!(leaked.is_empty(), "the eval's environment in {leaked:?}");
    Ok(())
}

/// The server's /out is copied out of its container as docker cp keeps it, links among it: a
/// server.log that is a link to /proc/self/environ would have the assembly copy the eval's whole
/// environment into the run directory. Anything that is neither a file nor a directory leaves the
/// run with no verdict, naming it, and the eval's environment reaches no file.
#[test]
fn a_link_the_server_leaves_in_out_leaves_the_run_with_no_verdict() -> Result<()> {
    planted_has_no_verdict("link", "server.log")
}

/// A FIFO the server leaves in /out, at end/base, which the assembly reads: a read of it would wait
/// forever. It leaves the run with no verdict, naming it, and the eval ends.
#[test]
fn a_fifo_the_server_leaves_in_out_leaves_the_run_with_no_verdict() -> Result<()> {
    planted_has_no_verdict("fifo", "end/base")
}

/// A file with set-id bits the server leaves in /out, which docker cp copies with them: any user who
/// can reach the out directory could run it as the user who ran the eval. It is copied without
/// them, and the run is scored.
#[test]
fn a_set_id_file_the_server_leaves_in_out_loses_its_set_id_bits() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let rig = Rig::with_docker("eval-docker-plant-setuid")?;
    let (ended, output) = run_with_planted(&rig, "setuid")?;
    let printed = text(&output);
    assert!(
        ended,
        "the eval did not end within {HANG_SECONDS} s:\n{printed}"
    );
    assert_eq!(output.status.code(), Some(0), "{printed}");
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: pass "),
        &[],
        &["2", "2"],
    )?;
    let extra = rig.root.join("out/servers").join(CASE).join("1/extra");
    let mode = fs::symlink_metadata(&extra)?.permissions().mode();
    assert_eq!(
        mode & 0o6000,
        0,
        "{} keeps set-id bits: {mode:o}",
        extra.display()
    );
    Ok(())
}

/// A case directory and an out directory whose paths hold a `:` and a `,` are read and mounted
/// whole: docker splits a `-v` value at each `:`, so the eval gives each bind mount as `--mount`,
/// its source quoted as the CSV field docker reads. The case's inputs are copied from the path
/// holding them, and the runner mounts its run directory under the other. The run is scored as
/// any other.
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
    let (_, runner, _) = pair_of(&rig, 1)?;
    let out_mount = format!(
        "type=bind,\"source={}\",target=/out",
        out.join("runs").join(CASE).join("1").display()
    );
    let mounted = mounts(&rig, &runner)?;
    assert!(mounted.contains(&out_mount), "{runner}: {mounted:?}");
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
