//! The container path's stops (`scripts/eval run --image --server-image`) through the stand-in
//! docker: the removal of each container and volume on a stop at --max-cost or a signal, those a
//! create still held among them, the naming of each the eval cannot remove, and a server that
//! stops on its own while the runner runs.

use std::fs;
use std::io::Read;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};

use super::containers::{line_at, names_a_remainder, pair_of, trusted_of};
use super::rig::{kill_all, Rig, CASE, IMAGE, SERVER_IMAGE};
use super::{figures_after, free_ports, job_lines, printed_line_holds, support, text};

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
    let (holder, route) = trusted_of(&rig, 1)?;
    // The give-back helper runs after the stop, and the removal that fails for the run's
    // containers fails for it too.
    let helper = format!(
        "{}-give-back",
        server
            .strip_suffix(&format!("-{CASE}-1-server"))
            .unwrap_or(&server)
    );
    assert_eq!(
        left,
        [
            helper.as_str(),
            holder.as_str(),
            route.as_str(),
            runner.as_str(),
            server.as_str()
        ],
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
        [&holder, &runner, &server],
        "the eval returned only once the containers it could not remove had ended"
    );
    let summary = fs::read_to_string(rig.root.join("out/summary.txt"))?;
    // Each is named with the command that removes it, in the output and in summary.txt.
    for said in [&printed, &summary] {
        for name in [&holder, &route, &server, &runner] {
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
    let (holder, route) = trusted_of(&rig, 1)?;
    let ended = line_at(&log, &format!("create-end {runner}"))?;
    for name in [&holder, &route, &server, &runner] {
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
    let (holder, route, server) = (
        format!("{stem}-net"),
        format!("{stem}-route"),
        format!("{stem}-server"),
    );
    let volume = format!("{stem}-data");
    // The held create's containers and volume are named with the commands that remove them.
    printed_line_holds(
        &printed,
        "eval: containers ",
        &[
            &holder,
            &route,
            &server,
            &held,
            &format!("docker rm -f {holder} {route} {server} {held}"),
            &format!("docker volume rm {volume}"),
        ],
        &[],
    )?;
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A stop starts every container's removal at once, so no run spends while another is removed:
/// each `docker rm -f` starts before any of them ends, though each takes 10 s (at 2 s, starting
/// two runs' eight removals outlasted the first on a machine at a load average of 1,700).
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
        &[("STUB_DOCKER_RM_DELAY", "10")],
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
    anyhow::ensure!(created.len() == 8, "two runs' four containers: {created:?}");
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

/// A run's end removes its containers and data volume at once, in two steps, so a daemon that never
/// answers holds the run for two removal bounds, not five: first the runner, the server and the
/// route helper, the containers in the holder's network namespace, each `docker rm -f` started
/// before any of them ends; then, once all three are gone, the holder and the volume together, the
/// volume removed while the holder's removal still runs. Each container's removal takes 5 s here.
#[test]
fn a_runs_end_removes_its_containers_and_volume_at_once() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-parallel-end")?;
    let output = rig.run_image(
        "out",
        "1",
        1,
        &["--max-cost", "5", "--env", "STUB_WRITE=1"],
        &[("STUB_DOCKER_RM_DELAY", "5")],
    )?;
    let log = rig.docker_log();
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let (server, runner, volume) = pair_of(&rig, 1)?;
    let (holder, route) = trusted_of(&rig, 1)?;
    let ends = [&runner, &server, &route]
        .iter()
        .map(|name| line_at(&log, &format!("rm {name} removed")))
        .collect::<Result<Vec<_>>>()?;
    let (first, last) = (
        ends.iter().min().copied().unwrap_or_default(),
        ends.iter().max().copied().unwrap_or_default(),
    );
    for name in [&runner, &server, &route] {
        assert!(
            line_at(&log, &format!("rm-start {name}"))? < first,
            "{name}'s removal started after another ended:\n{log}"
        );
    }
    assert!(
        last < line_at(&log, &format!("rm-start {holder}"))?,
        "the holder's removal started before the containers in its namespace were gone:\n{log}"
    );
    assert!(
        line_at(&log, &format!("volume-rm {volume} removed"))?
            < line_at(&log, &format!("rm {holder} removed"))?,
        "the volume's removal waited for the holder's:\n{log}"
    );
    Ok(())
}

/// A server half that ends on its own while the runner runs (its `ctx serve` crashed) cannot be
/// told that the runner has ended, and need not be: the eval sees it has ended, keeps its exit, and
/// copies its /out out as for any other ending, so its server.log, which says why, is kept. The run
/// has no verdict, twice, each naming the server's exit, not the failed `docker exec`; and every
/// container and the volume are removed. `docker exec` fails here (`STUB_DOCKER_EXEC_FAIL`), as it
/// does for a container that has ended, so the server half never reads the runner-done mark.
#[test]
fn a_server_that_ends_while_the_runner_runs_is_named_and_its_log_kept() -> Result<()> {
    let rig = Rig::with_docker("eval-docker-server-dies")?;
    let marker = rig.root.join("serve-die");
    let output = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
        .args(["--max-cost", "5", "--env", "STUB_WRITE=1"])
        .env("STUB_CTX_SERVE_DIE", &marker)
        .env("STUB_DOCKER_EXEC_FAIL", "touch")
        .output()?;
    let (left, volumes, log) = (rig.containers()?, rig.volumes()?, rig.docker_log());
    rig.remove_containers()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    for prefix in ["could not be set up ", "error: "] {
        printed_line_holds(
            &printed,
            &format!("eval: case {CASE} run 1: {prefix}"),
            &["the server half ended while the runner ran"],
            &["3", "3"],
        )?;
    }
    for dir in ["1.failed-1", "1"] {
        let server_log = rig
            .root
            .join("out/servers")
            .join(CASE)
            .join(dir)
            .join("server.log");
        let held = fs::read_to_string(&server_log)
            .with_context(|| format!("no server.log at {}", server_log.display()))?;
        anyhow::ensure!(
            held.contains("ctx serve: stopped by the test"),
            "{}: {held}",
            server_log.display()
        );
    }
    let (server, runner, volume) = pair_of(&rig, 1)?;
    let (holder, route) = trusted_of(&rig, 1)?;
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
