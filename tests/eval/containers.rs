//! The container path (`scripts/eval run --image`) through the stand-in docker: the run's
//! container and settings, and the removal of each container and image on a stop or a signal.

use std::fs;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};

use super::rig::{kill_all, Rig, CASE, GATEWAY, GATEWAY_ADDRESS, IMAGE};
use super::{
    eval, figures_after, free_ports, printed_line_holds, refusal_holds, repo, run_line_holds,
    support, text,
};

/// Whether `printed` names a container or an image the eval built as one that may remain.
fn names_a_remainder(printed: &str) -> bool {
    printed.lines().any(|line| {
        line.starts_with("eval: container ") || line.starts_with("eval: image ctx-eval:")
    })
}

/// The suffix scripts/eval gave its image and containers, read from container `name`, the one of
/// case [`CASE`] run `n`: `ctx-eval-<suffix>-<case>-<n>`.
fn suffix_of(name: &str, n: u32) -> Result<String> {
    name.strip_prefix("ctx-eval-")
        .and_then(|rest| rest.strip_suffix(&format!("-{CASE}-{n}")))
        .map(str::to_owned)
        .with_context(|| format!("{name} is not ctx-eval-<suffix>-{CASE}-{n}"))
}

/// The place of line `line` in log `log`.
fn line_at(log: &str, line: &str) -> Result<usize> {
    log.lines()
        .position(|logged| logged == line)
        .with_context(|| format!("the log has no line {line:?}:\n{log}"))
}

/// The container path: `--image` builds evals/Dockerfile on the image and runs each run in a
/// container of what it built, on docker's default bridge (no `--network host`) given the model
/// gateway's address as the host resolves it, with the case mounted read-only and each setting
/// passed by name, so no value is on docker's command line. The run is scored, and the container
/// and the image the eval built are removed.
#[test]
fn the_container_path_mounts_the_case_read_only_and_passes_settings_by_name() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-run")?;
    let port = free_ports(1)?;
    let output = rig
        .command("out", "1", "1", port)
        .args([
            "--image",
            IMAGE,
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
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(left.is_empty(), "a container outlived its run: {left:?}");
    assert!(
        printed.contains(&format!(
            "eval: image {IMAGE} (registry.example/ingest@sha256:0123abcd)\n"
        )),
        "{printed}"
    );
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
    let created = rig.docker_names("created")?;
    let [name] = created.as_slice() else {
        anyhow::bail!("one container: {created:?}");
    };
    let built = format!("ctx-eval:{}", suffix_of(name, 1)?);
    // Each argument, a space apart: no scratch path holds a space.
    let want = format!(
        "--rm --init --name {name} --user 0 --add-host {GATEWAY}:{GATEWAY_ADDRESS} -e CTX_MODEL_BASE_URL \
         -e ANTHROPIC_API_KEY -e CTX_CYCLE_MAX_WINDOWS -e STUB_WRITE -e CTX_MODEL \
         --mount type=bind,\"source={}\",target=/case,readonly --mount type=bind,\"source={}\",target=/out \
         {built} ctx-eval-run-case --case /case --out /out \
         --engine replay --run eval-{CASE}-1 --port {port}",
        rig.cases.join(CASE).display(),
        rig.root.join("out/runs").join(CASE).join("1").display(),
    );
    assert_eq!(rig.create_args(name)?, want.split(' ').collect::<Vec<_>>());
    // The values reach the runner from docker's own environment: the stand-in's container has no
    // other beside PATH, HOME and TMPDIR.
    assert_eq!(
        fs::read_to_string(rig.root.join("settings.log"))?,
        format!("CTX_MODEL=provider/model-x CTX_MODEL_BASE_URL=http://{GATEWAY}:9 ANTHROPIC_API_KEY=test-key CTX_CYCLE_MAX_WINDOWS=7\n")
    );
    let log = rig.docker_log();
    assert!(
        log.starts_with(&format!(
            "build -q --build-arg BASE={IMAGE} -t {built} {}\n",
            repo().join("evals").display()
        )),
        "{log}"
    );
    assert!(
        log.contains(&format!("image-rm {built} removed\n")),
        "{log}"
    );
    assert_eq!(rig.docker_names("images")?, Vec::<String>::new(), "{log}");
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
        .args(["--image", IMAGE, "--max-cost", "5", "--env", "STUB_WRITE=1"])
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
    let created = rig.docker_names("created")?;
    let [name] = created.as_slice() else {
        anyhow::bail!("one container: {created:?}");
    };
    let args = rig.create_args(name)?;
    let case_mount = format!(
        "type=bind,\"source={}\",target=/case,readonly",
        cases.join(CASE).display()
    );
    assert!(args.contains(&case_mount), "{args:?}");
    Ok(())
}

/// An `--image` run's container cannot reach the host's own loopback from docker's bridge, so a
/// gateway there is refused before anything is built, as is one the host cannot resolve; the
/// eval prints one line why and starts nothing.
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
            .args(["--image", IMAGE, "--max-cost", "5"])
            .env("CTX_MODEL_BASE_URL", url)
            .output()?;
        refusal_holds(&output, 2, "eval: ", names, &[]).context(url)?;
        assert_eq!(rig.docker_log(), "", "{url}: nothing built or run");
    }
    Ok(())
}

/// A stop at --max-cost removes each run's container, the one docker was still creating when the
/// cost passed the cap among them: the eval creates a container before it attaches, so it acts on
/// the stop once that create ends and finds the container by its name. Run 1's turn passes the cap
/// and then lets run 2's create go on, which the stand-in holds up to 10 s more for an rm of the
/// container that is not there yet, as a stop that does not wait for the create would send.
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
            ("STUB_DOCKER_HOLD", "-2"),
            ("STUB_DOCKER_RELEASE", release_path),
            ("STUB_DOCKER_LINGER", "1"),
        ],
    )?;
    let log = rig.docker_log();
    let left = rig.containers()?;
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
    assert!(survivors.is_empty(), "{survivors:#?}");
    assert!(release.exists(), "run 1's turn released run 2's create");
    let created = rig.docker_names("created")?;
    let [first, held] = created.as_slice() else {
        anyhow::bail!("two containers: {created:?}");
    };
    let released = line_at(&log, &format!("create-released {held}"))?;
    let ended = line_at(&log, &format!("create-end {held}"))?;
    let removed = line_at(&log, &format!("rm {held} removed"))?;
    assert!(released < ended && ended < removed, "{log}");
    line_at(&log, &format!("rm {first} removed"))?;
    Ok(())
}

/// A container the stop cannot remove is named with the command that removes it, and so is an
/// image the eval cannot remove: the eval does not claim a clean stop it did not make.
#[test]
fn a_container_and_an_image_the_eval_cannot_remove_are_named() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-remains")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &[
            "--max-cost",
            "1",
            "--env",
            "STUB_COST=1.5",
            "--env",
            "STUB_SLEEP=600",
        ],
        &[
            ("STUB_DOCKER_RM_FAIL", "1"),
            ("STUB_DOCKER_IMAGE_RM_FAIL", "1"),
        ],
    )?;
    let left = rig.containers()?;
    let images = rig.docker_names("images")?;
    rig.remove_containers()?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    let created = rig.docker_names("created")?;
    let [name] = created.as_slice() else {
        anyhow::bail!("one container: {created:?}");
    };
    let built = format!("ctx-eval:{}", suffix_of(name, 1)?);
    assert_eq!(left, [name.as_str()], "the container named is the one left");
    assert_eq!(images.len(), 1, "{images:?}");
    let summary = fs::read_to_string(rig.root.join("out/summary.txt"))?;
    // Each is named with the command that removes it, in the output and in summary.txt.
    for said in [&printed, &summary] {
        printed_line_holds(
            said,
            &format!("eval: container {name} "),
            &[&format!("docker rm -f {name}")],
            &[],
        )?;
        printed_line_holds(
            said,
            &format!("eval: image {built} "),
            &[&format!("docker image rm {built}")],
            &[],
        )?;
    }
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A signal that lands while docker creates a run's container removes that container once the
/// create ends: the eval names the container it is creating, and its cleanup removes it before
/// any attach.
#[test]
fn a_signal_during_a_create_removes_the_container_once_it_exists() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-signal")?;
    let release = rig.root.join("release");
    let eval = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--max-cost", "5"])
        .env("STUB_DOCKER_HOLD", format!("-{CASE}-1"))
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
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(printed.contains("eval: stopped by a signal\n"), "{printed}");
    assert!(!names_a_remainder(&printed), "{printed}");
    assert!(
        left.is_empty(),
        "the container the create made after the signal remains: {left:?}\n{log}"
    );
    let created = rig.docker_names("created")?;
    let [name] = created.as_slice() else {
        anyhow::bail!("one container: {created:?}");
    };
    assert!(
        line_at(&log, &format!("create-end {name}"))?
            < line_at(&log, &format!("rm {name} removed"))?,
        "{log}"
    );
    let attach = format!("start {name}");
    assert!(!log.lines().any(|line| line == attach), "{log}");
    Ok(())
}

/// A container create the daemon holds does not hold the cost watch: run 1 spends past the cap
/// while run 2's create is still held, and the eval stops then, ends the held create after waiting
/// 30 s for it, and names its container, which the daemon may still make. The create is never let
/// go while the eval runs, so an eval that waited on it could not stop before the test lets it go.
#[test]
fn the_cost_watch_goes_on_while_a_create_is_held() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-create-watch")?;
    let release = rig.root.join("release");
    let mut eval = rig
        .command("out", "2", "2", free_ports(2)?)
        .args([
            "--image",
            IMAGE,
            "--max-cost",
            "1",
            "--env",
            "STUB_COST=1.5",
            "--env",
            "STUB_SLEEP=600",
        ])
        .env("STUB_DOCKER_HOLD", format!("-{CASE}-2"))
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
                .filter(|name| name.ends_with(&format!("-{CASE}-2")))
        })
        .context(format!("run 2's create: {log}"))?
        .to_owned();
    assert!(
        !log.lines()
            .any(|line| line == format!("create-released {held}")),
        "{log}"
    );
    // The held create's container is named with the command that removes it.
    printed_line_holds(
        &printed,
        &format!("eval: container {held} "),
        &[&format!("docker rm -f {held}")],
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
    let created = rig.docker_names("created")?;
    let [first, other] = created.as_slice() else {
        anyhow::bail!("two containers: {created:?}");
    };
    let ended = line_at(&log, &format!("rm {first} removed"))?
        .min(line_at(&log, &format!("rm {other} removed"))?);
    for name in [first, other] {
        assert!(line_at(&log, &format!("rm-start {name}"))? < ended, "{log}");
    }
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}
