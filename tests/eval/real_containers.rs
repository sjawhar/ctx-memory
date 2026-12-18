//! The container path on a real docker (`scripts/eval run --image --server-image`), read from
//! `docker inspect` of what it made: each container's privileges, namespaces, mounts and
//! variables, and the give-back of what the containers wrote as root. The probe of the run's
//! network namespace is in `namespace_probe.rs`. Each test skips where no docker daemon answers,
//! except in CI, where it fails.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::namespace_probe::{clean_probe_holds, helper_script};
use super::rig::{Rig, CASE, TINY_IMAGE};
use super::{free_ports, real_command, repo, text};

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
pub(super) fn real_docker() -> Result<Option<PathBuf>> {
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

/// What [`real_run`] answers: the eval's output, and each container and volume the eval made that
/// still existed once it had ended, before the test removed it.
pub(super) struct RealRun {
    pub(super) printed: String,
    pub(super) left: Vec<String>,
}

/// One run of [`TINY_IMAGE`], tagged [`under_test`] `label`, beside itself through the real
/// `docker`, with a credential path in the eval's environment and `env` besides: once it ends, what
/// docker made that still exists is noted, then removed, and the tag, before the answer.
pub(super) fn real_run(
    rig: &Rig,
    docker: &Path,
    label: &str,
    env: &[(&str, &str)],
) -> Result<RealRun> {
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
    let mut left = Vec::new();
    // What a real docker made goes, before any assertion, once what remains of it is noted.
    for name in listed("created").lines() {
        let exists = Command::new(docker)
            .args(["container", "inspect", name])
            .output()?;
        if exists.status.success() {
            left.push(format!("container {name}"));
        }
        Command::new(docker).args(["rm", "-f", name]).output()?;
    }
    for volume in listed("volumes").lines() {
        let exists = Command::new(docker)
            .args(["volume", "inspect", volume])
            .output()?;
        if exists.status.success() {
            left.push(format!("volume {volume}"));
        }
        Command::new(docker)
            .args(["volume", "rm", "-f", volume])
            .output()?;
    }
    // Untagging leaves the image, which the pinned digest still names.
    Command::new(docker).args(["rmi", &tag]).output()?;
    Ok(RealRun {
        printed: text(&output?),
        left,
    })
}

/// The `docker inspect` entries [`inspect_a_real_run`] answers: each container's name and entry.
struct Inspected {
    holder: (String, Value),
    route: (String, Value),
    server: (String, Value),
    runner: (String, Value),
    helper: (String, Value),
    left: Vec<String>,
}

/// [`real_run`] labelled `label`, answering the `docker inspect` entries of the holder, the route
/// helper, the server, the runner and the give-back helper, as each was created, and what the eval
/// left.
fn inspect_a_real_run(rig: &Rig, docker: &Path, label: &str) -> Result<Inspected> {
    let RealRun { printed, left } = real_run(rig, docker, label, &[])?;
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
        holder: inspected(format!("{prefix}-{CASE}-1-net"))?,
        route: inspected(format!("{prefix}-{CASE}-1-route"))?,
        server: inspected(server.to_owned())?,
        runner: inspected(format!("{prefix}-{CASE}-1-runner"))?,
        helper: inspected(format!("{prefix}-give-back"))?,
        left,
    })
}

/// The `HostConfig` fields of container `info` that differ from `baseline`'s, a plain `docker
/// create` of the same image on the same daemon, but for those the eval sets: its network, mounts,
/// capabilities, init and sysctls ([`sysctls_hold`]). Each is named with both values. This reads
/// every field docker reports, the host namespaces (UTS, user, cgroup, PID, IPC), security options,
/// groups, masked paths and devices among them, whatever the daemon's defaults, such as cgroup v1's.
fn host_config_drift(info: &Value, baseline: &Value) -> Vec<String> {
    const SET_BY_THE_EVAL: [&str; 6] = [
        "NetworkMode",
        "Mounts",
        "CapAdd",
        "CapDrop",
        "Init",
        "Sysctls",
    ];
    let empty = serde_json::Map::new();
    let fields = |entry: &Value| {
        entry
            .pointer("/HostConfig")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| empty.clone())
    };
    let (own, plain) = (fields(info), fields(baseline));
    let mut keys: Vec<&String> = own.keys().chain(plain.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|key| !SET_BY_THE_EVAL.contains(&key.as_str()))
        .filter_map(|key| {
            let (mine, theirs) = (
                own.get(key).unwrap_or(&Value::Null),
                plain.get(key).unwrap_or(&Value::Null),
            );
            (mine != theirs).then(|| format!("{key}: {mine}, not {theirs}"))
        })
        .collect()
}

/// `docker inspect` of a plain `docker create` of [`TINY_IMAGE`] on `docker`'s daemon, removed
/// once read.
fn baseline_of(docker: &Path) -> Result<Value> {
    let created = Command::new(docker)
        .args(["create", "--entrypoint", "true", TINY_IMAGE])
        .output()?;
    anyhow::ensure!(
        created.status.success(),
        "cannot create the baseline: {}",
        text(&created)
    );
    let id = String::from_utf8_lossy(&created.stdout).trim().to_owned();
    let inspected = Command::new(docker).args(["inspect", &id]).output();
    Command::new(docker).args(["rm", "-f", &id]).output()?;
    let all: Value = serde_json::from_slice(&inspected?.stdout)?;
    all.get(0)
        .cloned()
        .context("an empty inspect of the baseline")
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
/// out by docker cp. After the eval, every path under the out directory is the user's, and no
/// container or volume the eval made, the give-back helper among them, remains.
#[test]
fn what_the_containers_write_as_root_is_given_back_to_the_user() -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-owner", &docker)?;
    let RealRun { printed, left } =
        real_run(&rig, &docker, "owner", &[("STUB_ROOT_WRITES", TINY_IMAGE)])?;
    assert!(left.is_empty(), "the eval left {left:?}:\n{printed}");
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
/// inspect`: run as root, not privileged, no device, no host PID or IPC namespace, no variable of
/// the eval's own environment but those named here, a credential path among the ones that reach
/// none; and every other `HostConfig` field, the UTS, user and cgroup namespaces, security
/// options, groups and masked paths among them, as a plain `docker create` of the same image on the
/// same daemon has it.
/// - The holder runs the pinned [`TINY_IMAGE`], by its digest, on docker's bridge, with every
///   capability dropped and none added, passed no variable, and mounts nothing; its endpoint turns
///   IPv6 off on its eth0, and it filters reverse paths strictly (`net.ipv4.conf.all.rp_filter=1`).
///   No other container sets a sysctl.
/// - The route helper runs the pinned image in the holder's namespace, with every capability
///   dropped but `NET_ADMIN`, passed no variable, and mounts nothing.
/// - The server runs in the holder's namespace with `NET_RAW` dropped, passed no variable, and
///   mounts nothing the runner lacks: the case's inputs, the data volume, evals/run-case.sh and
///   the eval's hosts file.
/// - The runner runs in the holder's namespace with `NET_RAW` dropped, passed the model route's
///   two variables, and mounts those and its run directory and the provider file.
/// - The give-back helper runs the pinned image, not the image under test, which here is a tag
///   of its own; with no network, every capability dropped but `CHOWN`, `DAC_OVERRIDE` and
///   `FOWNER`; passed no variable; and `<out>/runs` as its one mount.
///
/// No container or volume the eval made remains once it ends. Where no docker daemon answers, the
/// test skips, saying so, except in CI, where it fails.
#[test]
fn each_container_runs_with_dockers_defaults_and_no_raw_sockets() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-inspect", &docker)?;
    let Inspected {
        holder: (holder, holder_info),
        route: (route, route_info),
        server: (server, server_info),
        runner: (runner, runner_info),
        helper: (helper, helper_info),
        left,
    } = inspect_a_real_run(&rig, &docker, "inspect")?;
    anyhow::ensure!(left.is_empty(), "the eval left {left:?}");
    let volume = format!("{}-data", server.strip_suffix("-server").unwrap_or(&server));
    let image_env = image_env_of(&docker)?;
    let all = [
        ("holder", &holder, &holder_info),
        ("route helper", &route, &route_info),
        ("server", &server, &server_info),
        ("runner", &runner, &runner_info),
        ("give-back helper", &helper, &helper_info),
    ];
    drift_and_images_hold(&docker, &all)?;
    sysctls_hold(&all)?;
    let script = repo().join("evals/run-case.sh").display().to_string();
    let runs = rig.root.join("out/runs");
    let run_out = runs.join(CASE).join("1").display().to_string();
    let runs = runs.display().to_string();
    let inputs = format!("/inputs/{CASE}/");
    let shared = [
        ("bind", inputs.as_str(), "/case", true),
        ("volume", volume.as_str(), "/data", false),
        ("bind", script.as_str(), "/eval/run-case.sh", true),
        ("bind", "/hosts/", "/etc/hosts", true),
        ("bind", "/resolv.conf/", "/etc/resolv.conf", true),
    ];
    server_mounts_are_the_runners(&server_info, &runner_info)?;
    defaults_hold(&holder_info, "bridge", &[], &[], &image_env, &[], &["ALL"])
        .with_context(|| format!("the holder {holder}"))?;
    let in_holder = format!(
        "container:{}",
        holder_info
            .pointer("/Id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    );
    defaults_hold(
        &route_info,
        &in_holder,
        &[],
        &[],
        &image_env,
        &["NET_ADMIN"],
        &["ALL"],
    )
    .with_context(|| format!("the route helper {route}"))?;
    trusted_commands_hold(&holder_info, &route_info)?;
    let net_raw = ["NET_RAW"];
    defaults_hold(
        &server_info,
        &in_holder,
        &shared,
        &[],
        &image_env,
        &[],
        &net_raw,
    )
    .with_context(|| format!("the server container {server}"))?;
    let mut runner_mounts = shared.to_vec();
    runner_mounts.extend([
        ("bind", run_out.as_str(), "/out", false),
        ("bind", "/models.yml/", "/eval/models.yml", true),
    ]);
    defaults_hold(
        &runner_info,
        &in_holder,
        &runner_mounts,
        &["CTX_MODEL_BASE_URL", "ANTHROPIC_API_KEY"],
        &image_env,
        &[],
        &net_raw,
    )
    .with_context(|| format!("the runner container {runner}"))?;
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
    for (role, _, info) in all {
        eprintln!("real docker inspect {role}: {}", inspect_summary(info));
    }
    Ok(())
}

/// Checks each of `all`, `(role, name, docker inspect entry)`, against a plain `docker create` of
/// [`TINY_IMAGE`] on `docker`'s daemon ([`host_config_drift`]), and that the eval's own containers,
/// the holder, the route helper and the give-back helper, run that image by its digest.
fn drift_and_images_hold(docker: &Path, all: &[(&str, &String, &Value)]) -> Result<()> {
    let baseline = baseline_of(docker)?;
    for (role, name, info) in all {
        let drift = host_config_drift(info, &baseline);
        anyhow::ensure!(
            drift.is_empty(),
            "the {role} {name} differs from docker's defaults: {drift:?}"
        );
        if role.ends_with("helper") || *role == "holder" {
            let image = info.pointer("/Config/Image").cloned().unwrap_or_default();
            anyhow::ensure!(
                image == json!(TINY_IMAGE),
                "the {role} {name} runs {image}, not {TINY_IMAGE}"
            );
        }
    }
    Ok(())
}

/// Checks each of `all`'s sysctls, `(role, name, docker inspect entry)`, as docker made them: the
/// holder filters reverse paths strictly (`net.ipv4.conf.all.rp_filter=1`), and its endpoint on
/// docker's bridge carries the sysctl that turns IPv6 off on its eth0; no other container sets one.
fn sysctls_hold(all: &[(&str, &String, &Value)]) -> Result<()> {
    for (role, name, info) in all {
        let sysctls = info
            .pointer("/HostConfig/Sysctls")
            .cloned()
            .unwrap_or(Value::Null);
        let holds = if *role == "holder" {
            sysctls == json!({"net.ipv4.conf.all.rp_filter": "1"})
        } else {
            sysctls.is_null() || sysctls.as_object().is_some_and(serde_json::Map::is_empty)
        };
        anyhow::ensure!(holds, "the {role} {name}'s sysctls: {sysctls}");
        if *role == "holder" {
            let endpoint = info
                .pointer("/NetworkSettings/Networks/bridge/DriverOpts/com.docker.network.endpoint.sysctls")
                .and_then(Value::as_str)
                .unwrap_or_default();
            anyhow::ensure!(
                endpoint.eq_ignore_ascii_case("net.ipv6.conf.IFNAME.disable_ipv6=1"),
                "the holder {name}'s endpoint sysctls: {endpoint:?}"
            );
        }
    }
    Ok(())
}

/// Checks that the server, `server`'s `docker inspect` entry, mounts nothing the runner,
/// `runner`'s, lacks, as docker made them.
fn server_mounts_are_the_runners(server: &Value, runner: &Value) -> Result<()> {
    let mounted =
        |info: &Value| mount_list(info.pointer("/HostConfig/Mounts").unwrap_or(&Value::Null));
    let (server_has, runner_has) = (mounted(server), mounted(runner));
    let lacking: Vec<_> = server_has
        .iter()
        .filter(|mount| !runner_has.contains(mount))
        .collect();
    anyhow::ensure!(
        lacking.is_empty(),
        "the server mounts what the runner lacks: {lacking:?}"
    );
    Ok(())
}

/// The variables [`TINY_IMAGE`] sets itself, as `docker`'s daemon reports them.
fn image_env_of(docker: &Path) -> Result<Vec<Value>> {
    let inspected = Command::new(docker)
        .args([
            "image",
            "inspect",
            "--format",
            "{{json .Config.Env}}",
            TINY_IMAGE,
        ])
        .output()?;
    Ok(serde_json::from_slice(&inspected.stdout)?)
}

/// From inside the run's network namespace, as a real docker made it: the runner reaches the model
/// gateway, at the address the eval's hosts file gives its name, and not the cloud metadata
/// server, whose link-local range the route helper blackholed before either image ran, with the
/// clouds' IPv6 metadata addresses on a kernel that has IPv6; the runner, with docker's
/// capabilities but `NET_RAW`, cannot delete that route; its resolv.conf is the eval's, naming a
/// nameserver in the blackholed range, so a name its hosts file does not hold resolves to nothing;
/// and the server can change neither the hosts file nor the resolv.conf the two share. Each
/// container keeps every flag the eval gave it and runs a probe in place of evals/run-case.sh. The
/// gateway is a container of the pinned image on docker's bridge, answering `ok`. Before either
/// image ran, the route helper's probe found 169.254.169.254 answering neither by route nor on the
/// link ([`clean_probe_holds`]).
#[test]
fn the_runner_reaches_the_gateway_and_not_the_metadata_server() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-probe", &docker)?;
    let gateway = format!("ctx-eval-probe-gateway-{}", std::process::id());
    let started = Command::new(&docker)
        .args(["run", "-d", "--rm", "--name", &gateway, "--cap-drop", "ALL"])
        .args(["--entrypoint", "/bin/sh", TINY_IMAGE, "-c"])
        .arg("while :; do printf 'HTTP/1.0 200 OK\\r\\nContent-Length: 2\\r\\n\\r\\nok' | nc -l -p 9 >/dev/null; done")
        .output()?;
    anyhow::ensure!(
        started.status.success(),
        "cannot start the gateway: {}",
        text(&started)
    );
    let address = Command::new(&docker)
        .args([
            "inspect",
            "--format",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
        ])
        .arg(&gateway)
        .output();
    let probed = address.map_err(anyhow::Error::from).and_then(|address| {
        rig.resolve_gateway_to(String::from_utf8_lossy(&address.stdout).trim())?;
        real_run(&rig, &docker, "probe", &[("STUB_PROBE", "1")])
    });
    Command::new(&docker)
        .args(["rm", "-f", &gateway])
        .output()?;
    let RealRun { printed, left } = probed?;
    anyhow::ensure!(left.is_empty(), "the eval left {left:?}");
    let runner = fs::read_to_string(
        rig.root
            .join("out/runs")
            .join(CASE)
            .join("1/runner-probe.txt"),
    )
    .with_context(|| format!("the runner probed nothing:\n{printed}"))?;
    let server = fs::read_to_string(
        rig.root
            .join("out/servers")
            .join(CASE)
            .join("1/server-probe.txt"),
    )
    .with_context(|| format!("the server probed nothing:\n{printed}"))?;
    let line = |probe: &str, start: &str| {
        probe
            .lines()
            .find(|line| line.starts_with(start))
            .map(str::to_owned)
    };
    anyhow::ensure!(
        line(&runner, "resolv ").as_deref() == Some("resolv nameserver 169.254.0.53 "),
        "the runner's resolv.conf: {runner}"
    );
    anyhow::ensure!(
        line(&runner, "metadata-").as_deref() == Some("metadata-blocked"),
        "the metadata server: {runner}"
    );
    anyhow::ensure!(
        line(&runner, "gateway-").as_deref() == Some("gateway-answered ok"),
        "the gateway: {runner}"
    );
    anyhow::ensure!(
        line(&runner, "dns-").as_deref() == Some("dns-failed"),
        "a name the hosts file does not hold: {runner}"
    );
    let deleted = line(&runner, "route-del-exit ").unwrap_or_default();
    anyhow::ensure!(
        !deleted.is_empty() && deleted != "route-del-exit 0",
        "the runner deleted the route: {runner}"
    );
    if line(&runner, "ipv6-kernel").is_some() {
        for address in ["fd00:ec2::254", "fd20:ce::254"] {
            anyhow::ensure!(
                line(&runner, &format!("ipv6-blackhole {address}")).is_some(),
                "no IPv6 blackhole route for {address}: {runner}"
            );
        }
    }
    anyhow::ensure!(
        server.lines().collect::<Vec<_>>() == ["hosts-write-refused", "resolv-write-refused"],
        "the server's writes to /etc/hosts and /etc/resolv.conf: {server}"
    );
    eprintln!("real docker probe runner: {}", runner.replace('\n', "; "));
    eprintln!("real docker probe server: {}", server.replace('\n', "; "));
    clean_probe_holds(&rig)?;
    Ok(())
}

/// Checks the commands the eval's own two containers of a run run, as docker made them: the
/// holder, `holder`'s `docker inspect` entry, sleeps 6 hours at most, and the route helper,
/// `route`'s, runs scripts/eval's own `HELPER_SCRIPT` ([`helper_script`]).
fn trusted_commands_hold(holder: &Value, route: &Value) -> Result<()> {
    for (role, info, want) in [
        ("holder", holder, json!([["sleep"], ["21600"]])),
        (
            "route helper",
            route,
            json!([["/bin/sh"], ["-c", helper_script()?]]),
        ),
    ] {
        let found = json!([
            info.pointer("/Config/Entrypoint")
                .cloned()
                .unwrap_or_default(),
            info.pointer("/Config/Cmd").cloned().unwrap_or_default()
        ]);
        anyhow::ensure!(found == want, "the {role} runs {found}, not {want}");
    }
    Ok(())
}

/// What a `docker inspect` entry says of a container's image, command, user, privileges,
/// namespaces, mounts and variables, on one line.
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
        "Entrypoint": at("/Config/Entrypoint"),
        "Cmd": at("/Config/Cmd"),
        "User": at("/Config/User"),
        "Privileged": at("/HostConfig/Privileged"),
        "CapAdd": at("/HostConfig/CapAdd"),
        "CapDrop": at("/HostConfig/CapDrop"),
        "Sysctls": at("/HostConfig/Sysctls"),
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
