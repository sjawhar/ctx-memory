//! The container path on a real docker (`scripts/eval run --image --server-image`), read from
//! `docker inspect` of what it made: each container's privileges, namespaces, mounts and
//! variables, and the give-back of what the containers wrote as root. Each test skips where no
//! docker daemon answers, except in CI, where it fails.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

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
