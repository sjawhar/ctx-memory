//! The rig a `scripts/eval run` test runs in: a copy of a public case, stand-ins for
//! run-cycle.sh, ctx and docker on its PATH (tests/fixtures/eval/), and what the run left.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{eval, free_ports, real_command, repo, support, text};

/// A case of the replay probe's, copied, with [`RUNNER`] as run-cycle.sh and [`CTX`] as ctx on
/// the run's PATH: the runner logs its call, prints one model turn's cost and, when `STUB_WRITE`
/// is 1, answers the case's question through the run's server, as a session would.
pub(super) struct Rig {
    pub(super) root: support::ScratchDir,
    pub(super) cases: PathBuf,
    pub(super) bin: PathBuf,
}

pub(super) const CASE: &str = "probe-answered-proofs";
pub(super) const RECORD: &str = "questions/which-proofs-team-b-takes.md";
/// The image under test the container runs name: the stand-in docker gives its containers a PATH
/// with no git, as an ingest image without git is.
pub(super) const IMAGE: &str = "registry.example/ingest:test";
/// The server image the container runs name, with git and the ctx the run serves by.
pub(super) const SERVER_IMAGE: &str = "registry.example/server:test";
/// The image scripts/eval's own containers run (`TRUSTED_IMAGE`: the holder, the route helper and
/// the give-back helper), pinned by digest, and the tiny image the real-docker tests run under a
/// tag of their own.
pub(super) const TINY_IMAGE: &str =
    "alpine@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc";
/// The model gateway a container run is given: a name the stand-in `getent` of a docker rig
/// resolves to [`GATEWAY_ADDRESS`], as the host resolves a tailnet name its containers' DNS cannot.
pub(super) const GATEWAY: &str = "gateway.test";
pub(super) const GATEWAY_ADDRESS: &str = "192.0.2.7";

/// A stand-in for run-cycle.sh, `@ROOT@` the rig's directory and `@RECORD@` the case's record.
/// Each call logs its run and arguments to calls.log and the model settings it was given to
/// settings.log, and prints one model turn's cost; each `STUB_` variable is what a test asks of it.
const RUNNER: &str = include_str!("../fixtures/eval/run-cycle.sh");

/// ctx as the run finds it on PATH, `@CTX@` the real one: `ctx pending` fails when
/// `STUB_PENDING_FAIL` is 1, as a server that cannot list windows would, and lists the windows
/// the runner's last `STUB_WINDOWS_SEQ` call left, when it left any.
const CTX: &str = include_str!("../fixtures/eval/ctx.sh");

/// A stand-in for docker as scripts/eval calls it, `@STATE@` where it keeps its images, volumes and
/// containers. An image is a file under images/, which a test writes (`no git` in it gives its
/// containers a PATH with no git); image inspect answers a digest; volume create and rm keep a
/// volume as a directory under volumes/, and rm refuses one a container mounts; create keeps a
/// container's arguments under its name (and in created/), with the value each `-e NAME` takes
/// from this process's environment, and refuses to join the network of a container it does not
/// hold; start -a runs the container's entrypoint and command, in a session of its own, with each
/// mount's target, and each path under it, mapped to its host path, and that environment beside
/// only PATH, HOME, a TMPDIR of the container's own, `TOKIO_WORKER_THREADS`, each `STUB_` variable
/// it was given and `STUB_CONTAINER`, the container's name; it starts a container in another's
/// network namespace only while that one runs, and logs the git its PATH finds; rm -f ends the
/// session and forgets the container. Each call leaves lines in its log.
///
/// `STUB_DOCKER_HOLD` names the end of a container name whose create waits for the file
/// `STUB_DOCKER_RELEASE`, and then, when `STUB_DOCKER_LINGER` is 1, up to 10 s for an rm of that
/// name. `STUB_DOCKER_RM_FAIL` makes rm -f fail, and `STUB_DOCKER_RM_DELAY` makes each rm -f take
/// that many seconds, between its `rm-start` line and its end.
const DOCKER: &str = include_str!("../fixtures/eval/docker.sh");

/// The real docker, `@DOCKER@`, wrapped so that after each create that succeeds it keeps `docker
/// inspect` of the container as `@STATE@/<name>.json`, and the name in `@STATE@/created`, and the
/// name of each volume it creates in `@STATE@/volumes`.
const DOCKER_INSPECTING: &str = include_str!("../fixtures/eval/docker-inspecting.sh");

impl Rig {
    pub(super) fn new(label: &str) -> Result<Self> {
        let root = support::scratch(label)?;
        let cases = root.join("cases");
        fs::create_dir_all(&cases)?;
        let copied = Command::new("cp")
            .arg("-R")
            .arg(repo().join("evals/cases").join(CASE))
            .arg(cases.join(CASE))
            .status()?;
        assert!(copied.success());
        let bin = root.join("bin");
        fs::create_dir_all(&bin)?;
        fs::create_dir_all(root.join("home"))?;
        support::write_executable(
            &bin.join("run-cycle.sh"),
            &RUNNER
                .replace("@ROOT@", &root.to_string_lossy())
                .replace("@RECORD@", RECORD),
        )?;
        support::write_executable(
            &bin.join("ctx"),
            &CTX.replace("@CTX@", env!("CARGO_BIN_EXE_ctx")),
        )?;
        Ok(Self { root, cases, bin })
    }

    /// A rig whose PATH holds [`DOCKER`], the stand-in for docker that `--image` runs call, with
    /// [`IMAGE`], whose containers find no git, and [`SERVER_IMAGE`]; and a `getent` that resolves
    /// [`GATEWAY`]; its runs name that gateway (see [`Rig::command`]).
    pub(super) fn with_docker(label: &str) -> Result<Self> {
        let rig = Self::new(label)?;
        let state = rig.root.join("docker");
        support::write_executable(
            &rig.bin.join("docker"),
            &DOCKER.replace("@STATE@", &state.to_string_lossy()),
        )?;
        fs::create_dir_all(state.join("images"))?;
        for (image, text) in [
            (IMAGE, "no git\n"),
            (SERVER_IMAGE, "git\n"),
            (TINY_IMAGE, "give-back\n"),
        ] {
            fs::write(
                state.join("images").join(image.replace(['/', ':'], "_")),
                text,
            )?;
        }
        rig.resolve_gateway()?;
        Ok(rig)
    }

    /// A rig whose PATH holds [`DOCKER_INSPECTING`] over the real docker at `docker`, its state
    /// under docker/, and a `getent` that resolves [`GATEWAY`].
    pub(super) fn with_real_docker(label: &str, docker: &Path) -> Result<Self> {
        let rig = Self::new(label)?;
        let state = rig.root.join("docker");
        fs::create_dir_all(&state)?;
        support::write_executable(
            &rig.bin.join("docker"),
            &DOCKER_INSPECTING
                .replace("@STATE@", &state.to_string_lossy())
                .replace("@DOCKER@", &docker.to_string_lossy()),
        )?;
        rig.resolve_gateway()?;
        Ok(rig)
    }

    /// Puts on the rig's PATH a `getent` that resolves [`GATEWAY`] to [`GATEWAY_ADDRESS`], as the
    /// host resolves a name its containers' DNS cannot, and runs the real one for every other call.
    fn resolve_gateway(&self) -> Result<()> {
        self.resolve_gateway_to(GATEWAY_ADDRESS)
    }

    /// Puts on the rig's PATH a `getent` that resolves [`GATEWAY`] to `address`, and runs the real
    /// one for every other call.
    pub(super) fn resolve_gateway_to(&self, address: &str) -> Result<()> {
        support::write_executable(
            &self.bin.join("getent"),
            &format!(
                "#!/bin/sh\n[ \"$1 $2\" = 'ahostsv4 {GATEWAY}' ] || exec '{}' \"$@\"\nprintf '%s STREAM {GATEWAY}\\n%s DGRAM\\n' {address} {address}\n",
                real_command("getent")?.display()
            ),
        )
    }

    pub(super) fn run(
        &self,
        out: &str,
        k: &str,
        extra: &[&str],
        env: &[(&str, &str)],
    ) -> Result<Output> {
        let port = free_ports(1)?;
        self.run_on(out, k, "1", port, extra, env)
    }

    /// `scripts/eval run` of the rig's cases into `out`, before its --installed or --image. A
    /// docker rig's runs name [`GATEWAY`] as the model gateway: a container on docker's bridge
    /// cannot reach the host's loopback, where the other rigs' runs name one.
    pub(super) fn command(&self, out: &str, k: &str, jobs: &str, port_base: u16) -> Command {
        let mut command = eval(&self.root, &self.bin);
        if self.bin.join("docker").is_file() {
            command.env("CTX_MODEL_BASE_URL", format!("http://{GATEWAY}:9"));
        }
        command
            .args(["run", "--cases"])
            .arg(&self.cases)
            .arg("--out")
            .arg(self.root.join(out))
            .args([
                "--k",
                k,
                "--jobs",
                jobs,
                "--port-base",
                &port_base.to_string(),
            ]);
        command
    }

    pub(super) fn run_on(
        &self,
        out: &str,
        k: &str,
        jobs: &str,
        port_base: u16,
        extra: &[&str],
        env: &[(&str, &str)],
    ) -> Result<Output> {
        let mut command = self.command(out, k, jobs, port_base);
        command.arg("--installed").args(extra);
        for (name, value) in env {
            command.env(name, value);
        }
        Ok(command.output()?)
    }

    /// A run of [`IMAGE`] beside [`SERVER_IMAGE`] through the stand-in docker, `jobs` at a time on
    /// free ports.
    pub(super) fn run_image(
        &self,
        out: &str,
        k: &str,
        jobs: u16,
        extra: &[&str],
        env: &[(&str, &str)],
    ) -> Result<Output> {
        let mut command = self.command(out, k, &jobs.to_string(), free_ports(jobs)?);
        command
            .args(["--image", IMAGE, "--server-image", SERVER_IMAGE])
            .args(extra);
        for (name, value) in env {
            command.env(name, value);
        }
        Ok(command.output()?)
    }

    pub(super) fn calls(&self) -> String {
        fs::read_to_string(self.root.join("calls.log")).unwrap_or_default()
    }

    /// Run 1's run.json in out directory `out`.
    pub(super) fn run_json(&self, out: &str) -> Result<Value> {
        let path = self
            .root
            .join(out)
            .join("runs")
            .join(CASE)
            .join("1/run.json");
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }

    /// What the stand-in docker logged, a line a call or step.
    pub(super) fn docker_log(&self) -> String {
        fs::read_to_string(self.root.join("docker/log")).unwrap_or_default()
    }

    /// The names under `dir` of the stand-in docker's state, sorted: none before it ran.
    pub(super) fn docker_names(&self, dir: &str) -> Result<Vec<String>> {
        let dir = self.root.join("docker").join(dir);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut names = fs::read_dir(dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    /// The containers the stand-in docker still holds.
    pub(super) fn containers(&self) -> Result<Vec<String>> {
        self.docker_names("containers")
    }

    /// The volumes the stand-in docker still holds.
    pub(super) fn volumes(&self) -> Result<Vec<String>> {
        self.docker_names("volumes")
    }

    /// The arguments the stand-in docker's create of container `name` was given, one an element:
    /// it keeps each followed by a NUL, so an argument of more than one line stays one.
    pub(super) fn create_args(&self, name: &str) -> Result<Vec<String>> {
        Ok(
            fs::read_to_string(self.root.join("docker/created").join(name))?
                .split_terminator('\0')
                .map(str::to_owned)
                .collect(),
        )
    }

    /// Removes each container and volume the stand-in docker still holds, as `docker rm -f` and
    /// `docker volume rm` do, so no run of a test outlives it, even one that fails.
    pub(super) fn remove_containers(&self) -> Result<()> {
        for name in self.containers()? {
            let removed = Command::new(self.bin.join("docker"))
                .args(["rm", "-f", &name])
                .status()?;
            anyhow::ensure!(removed.success(), "cannot remove container {name}");
        }
        for name in self.volumes()? {
            let removed = Command::new(self.bin.join("docker"))
                .args(["volume", "rm", "-f", &name])
                .status()?;
            anyhow::ensure!(removed.success(), "cannot remove volume {name}");
        }
        Ok(())
    }

    /// The processes still running from this rig: each whose command line names its directory.
    /// A listing of /proc that does not show this test's own process cannot show a survivor
    /// either, so it is an error rather than none.
    pub(super) fn survivors(&self) -> Result<Vec<String>> {
        let needle = self.root.to_string_lossy().to_string();
        let own = std::process::id().to_string();
        let mut listed_own = false;
        let mut found = Vec::new();
        for entry in fs::read_dir("/proc").context("listing /proc")? {
            let entry = entry?;
            listed_own |= entry.file_name().to_str() == Some(own.as_str());
            let Ok(line) = fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let line = String::from_utf8_lossy(&line).replace('\0', " ");
            if line.contains(&needle) {
                found.push(format!("{}: {line}", entry.file_name().to_string_lossy()));
            }
        }
        anyhow::ensure!(listed_own, "/proc does not list this test's process");
        Ok(found)
    }
}

/// KILLs each process [`Rig::survivors`] listed, so a test that fails leaves none running.
pub(super) fn kill_all(survivors: &[String]) {
    for line in survivors {
        if let Some((pid, _)) = line.split_once(':') {
            let _ = Command::new("kill").args(["-KILL", pid]).status();
        }
    }
}

/// A case whose record links to a record the fixture leaves out: `questions/held-elsewhere` is in
/// the case's own record and in no file of its tree, as a case cut from one thread has. The
/// server the harness pins (0.4.18) refuses a write only for a finding the case's starting tree
/// did not already hold, so the engine's correct write to that record lands.
pub(super) fn gap_case(label: &str) -> Result<Rig> {
    let rig = Rig::new(label)?;
    let record = rig.cases.join(CASE).join("tree").join(RECORD);
    let mut text = fs::read_to_string(&record)?;
    text.push_str("\nThe rest of the thread is in [[questions/held-elsewhere]].\n");
    fs::write(&record, text)?;
    Ok(rig)
}

/// The sha256 of every file under `dir`, path by path, so a test can show it unchanged.
pub(super) fn tree_hash(dir: &Path) -> Result<String> {
    let output = Command::new("sh")
        .arg("-c")
        .arg("find . -type f | sort | xargs -r sha256sum")
        .current_dir(dir)
        .output()?;
    anyhow::ensure!(output.status.success(), "{}", text(&output));
    Ok(String::from_utf8(output.stdout)?)
}

/// Every file under `dir`, relative, sorted.
pub(super) fn files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path.strip_prefix(dir)?.to_path_buf());
            }
        }
    }
    found.sort();
    Ok(found)
}

/// A rig whose cases are copies of the probe case, the probe case itself left out: each
/// `(id, expect.txt, text, unit)` with `text` added at the end of the case's record and, when
/// given, the unit in its labels.json. Each copy reads the probe case's thread, so `run` joins
/// them all into one unit; a case given another thread, and naming no unit, is a unit of its own.
pub(super) fn judge_rig(label: &str, cases: &[(&str, &str, &str, Option<&str>)]) -> Result<Rig> {
    let rig = Rig::new(label)?;
    for (id, expect, added, unit) in cases {
        let dir = rig.cases.join(id);
        let copied = Command::new("cp")
            .arg("-R")
            .arg(rig.cases.join(CASE))
            .arg(&dir)
            .status()?;
        anyhow::ensure!(copied.success(), "copying the probe case to {id}");
        fs::write(dir.join("expect.txt"), expect)?;
        let record = dir.join("tree").join(RECORD);
        let mut text = fs::read_to_string(&record)?;
        writeln!(text, "\n{added}")?;
        fs::write(&record, text)?;
        let mut labels: Value = serde_json::from_slice(&fs::read(dir.join("labels.json"))?)?;
        let fields = labels.as_object_mut().context("labels.json is an object")?;
        match unit {
            Some(unit) => fields.insert("unit".to_owned(), json!(unit)),
            None => fields.remove("unit"),
        };
        fs::write(dir.join("labels.json"), labels.to_string())?;
    }
    fs::remove_dir_all(rig.cases.join(CASE))?;
    Ok(rig)
}
