//! The files and directories `run-cycle.sh` checks before it hands the session to its user.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{ensure, Context as _, Result};
use ctx_memory::protocol::{AUTHOR_KIND_SINCE, VERSION};

use crate::fixtures::{
    install_runner, remove_scratch, repo, runner, runner_code, runner_lib, runner_lib_setting,
    runner_library, scratch, script_function, write_executable, EXAMPLE_MODEL,
};
use crate::outcome::{answer, listed_pointer, pending_answer, wrote};

/// Removes the fixture even when its setup fails or a test unwinds.
struct CycleScratch(PathBuf);

impl Drop for CycleScratch {
    fn drop(&mut self) {
        let _ = remove_scratch(&self.0);
    }
}

/// Stand-ins for what `run-cycle.sh` calls, so the script runs on a machine without the
/// image: `ctx` reports one pending window and `omp` records that it was started. The model
/// provider file is the runner's example, in a directory closed to the session's user, as an
/// image installs its own, and so are the policy and the record tools, in the directory
/// `CTX_RUNNER_ROOT` names.
pub(crate) struct CycleRig {
    pub(crate) root: PathBuf,
    pub(crate) bin: PathBuf,
    pub(crate) data: PathBuf,
    models: PathBuf,
    pub(crate) omp_log: PathBuf,
    _scratch: CycleScratch,
}

impl CycleRig {
    pub(crate) fn new(label: &str) -> Result<Self> {
        let root = scratch(label)?;
        let cleanup = CycleScratch(root.clone());
        let bin = root.join("bin");
        let data = root.join("data");
        // The provider file's directories, this one among them, must be closed to group and
        // others, whatever the umask this test runs under made them.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755))?;
        std::fs::create_dir_all(&bin)?;
        std::fs::create_dir_all(data.join("windows/w1"))?;
        std::fs::create_dir_all(root.join("home/.omp/agent"))?;
        std::fs::create_dir_all(root.join("workspace"))?;
        std::fs::create_dir_all(root.join("tmp"))?;
        for dir in [
            "xdg/data/omp/plugins",
            "xdg/data/omp/natives",
            "xdg/state/omp",
            "xdg/cache/omp",
        ] {
            std::fs::create_dir_all(root.join(dir))?;
        }
        // The shell's startup files, as the image keeps them: there, and closed to the
        // session's user.
        for file in [".bashrc", ".profile", ".bash_profile", ".bash_logout"] {
            let path = root.join("home").join(file);
            std::fs::write(&path, "")?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))?;
        }
        let models = root.join("opt/models.yml");
        std::fs::create_dir_all(root.join("opt"))?;
        std::fs::write(&models, runner("models.example.yml")?)?;
        std::fs::set_permissions(&models, std::fs::Permissions::from_mode(0o444))?;
        std::fs::set_permissions(root.join("opt"), std::fs::Permissions::from_mode(0o555))?;
        make_runner_root(&root.join("runner"))?;
        // The runner itself, with its library beside it, as the image installs both: root's here
        // stands for the test's own user, and the library is closed to writes.
        install_runner(&root.join("entry"), &runner("run-cycle.sh")?)?;
        let omp_log = root.join("omp-started");
        write_ctx(
            &bin,
            "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"data\":{\"windows\":[{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}]}}'\n",
        )?;
        write_executable(
            &bin.join("omp"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                omp_log.display()
            ),
        )?;
        Ok(Self {
            root,
            bin,
            data,
            models,
            omp_log,
            _scratch: cleanup,
        })
    }

    /// Makes the script believe it started as root and that `ctx-agent` is this test's own
    /// user: `id` answers as root would, `setpriv` runs the command it is handed as this
    /// user, and `chown` changes nothing. `id -u ctx-agent` answers what `agent-uid` holds,
    /// 65534 unless [`Self::set_agent_uid`] changed it: a uid that owns nothing here, so the
    /// files this test's user made are not the session's own.
    pub(crate) fn pretend_root(&self) -> Result<()> {
        let gid = String::from_utf8(Command::new("id").arg("-g").output()?.stdout)?;
        self.set_agent_uid("65534")?;
        write_executable(
            &self.bin.join("id"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n  -u) if [ -n \"${{2-}}\" ]; then cat '{}'; else echo 0; fi ;;\n  -g) echo {} ;;\n  *) exit 0 ;;\nesac\n",
                self.root.join("agent-uid").display(),
                gid.trim()
            ),
        )?;
        write_executable(
            &self.bin.join("setpriv"),
            "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n",
        )?;
        write_executable(&self.bin.join("chown"), "#!/bin/sh\nexit 0\n")
    }

    /// What `id -u ctx-agent` answers from now on. A data file, not a rewritten stub, so no
    /// program is rewritten while another test may be starting one.
    fn set_agent_uid(&self, uid: &str) -> Result<()> {
        std::fs::write(self.root.join("agent-uid"), format!("{uid}\n"))?;
        Ok(())
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn workspace(&self) -> PathBuf {
        self.root.join("workspace")
    }

    fn xdg(&self, category: &str) -> PathBuf {
        self.root.join("xdg").join(category)
    }

    /// Closes the share to writes the way the deployment does, leaving only this cycle's
    /// transcript directory open. The disposition ledger is there, closed, as the runner leaves it.
    fn lock_share(&self) -> Result<()> {
        std::fs::create_dir_all(self.data.join("agent-sessions/ctx-agent-test-1"))?;
        std::fs::create_dir_all(self.data.join("dispositions"))?;
        for dir in [
            "windows/w1",
            "windows",
            "agent-sessions",
            "dispositions",
            "",
        ] {
            std::fs::set_permissions(self.data.join(dir), std::fs::Permissions::from_mode(0o555))?;
        }
        Ok(())
    }

    /// Closes the home directory, omp's configuration in it and the working directory to
    /// writes, as the image does. models.yml is not there: `run-cycle.sh` writes it after its
    /// checks.
    fn lock_home(&self) -> Result<()> {
        let agent = self.home().join(".omp/agent");
        std::fs::write(agent.join("config.yml"), "{}\n")?;
        std::fs::set_permissions(
            agent.join("config.yml"),
            std::fs::Permissions::from_mode(0o444),
        )?;
        for dir in [
            agent,
            self.home().join(".omp"),
            self.home(),
            self.workspace(),
        ] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))?;
        }
        Ok(())
    }

    /// Closes omp's run-time directories and the plugin and native module directories in them.
    /// The test does not run as root, so it cannot give them to root with the sticky bit set;
    /// a directory closed to the session's user stands in for that.
    fn lock_xdg(&self) -> Result<()> {
        for dir in [
            self.xdg("data").join("omp/plugins"),
            self.xdg("data").join("omp/natives"),
            self.xdg("data").join("omp"),
            self.xdg("state").join("omp"),
            self.xdg("cache").join("omp"),
        ] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))?;
        }
        Ok(())
    }

    pub(crate) fn command(&self) -> Result<Command> {
        self.command_for(&self.root.join("entry/run-cycle.sh"))
    }

    /// [`Self::command`] running `script` in place of the repository's `run-cycle.sh`.
    fn command_for(&self, script: &std::path::Path) -> Result<Command> {
        let path = std::env::var("PATH").context("PATH is not set")?;
        let mut command = Command::new("sh");
        command
            .arg(script)
            .current_dir(self.workspace())
            .env("PWD", self.workspace())
            .env("PATH", format!("{}:{path}", self.bin.display()))
            .env("HOME", self.home())
            .env("TMPDIR", self.root.join("tmp"))
            .env("CTX_DATA_DIR", &self.data)
            .env("CTX_SERVER", "http://127.0.0.1:9")
            .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
            .env("CTX_MODELS_FILE", &self.models)
            .env("CTX_MODEL", EXAMPLE_MODEL)
            .env("CTX_RUNNER_ROOT", self.root.join("runner"))
            .env("ANTHROPIC_API_KEY", "not-a-key")
            .env("CTX_EXECUTION", "ctx-agent-test-1")
            .env_remove("CLOUD_RUN_EXECUTION")
            .env_remove("CLOUD_RUN_TASK_ATTEMPT")
            .env_remove("CLOUD_RUN_JOB")
            .env_remove("CTX_LEASE_BUCKET")
            .env_remove("CTX_RUN_CYCLE_LEASED")
            .env("XDG_DATA_HOME", self.xdg("data"))
            .env("XDG_STATE_HOME", self.xdg("state"))
            .env("XDG_CACHE_HOME", self.xdg("cache"));
        Ok(command)
    }

    /// Puts `text` in the model provider file and leaves it as the image keeps it: closed to
    /// writes, in a directory closed to writes.
    fn replace_models(&self, text: &str) -> Result<()> {
        let dir = self.root.join("opt");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
        std::fs::remove_file(&self.models)?;
        std::fs::write(&self.models, text)?;
        std::fs::set_permissions(&self.models, std::fs::Permissions::from_mode(0o444))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))?;
        Ok(())
    }

    pub(crate) fn run(&self) -> Result<std::process::Output> {
        self.command()?.output().context("running run-cycle.sh")
    }

    /// Runs the whole runner, through its session, with `ctx` and `omp` the stand-in programs
    /// given, after [`Self::pretend_root`]: the session's user can write only its own transcript
    /// directory, and read none of the fetch's own state, the cursors, the lags and the sources'
    /// state, which a real `ctx fetch` of this test's user wrote, as the deployment guarantees;
    /// and the key file goes to the scratch directory, since the test is not root.
    pub(crate) fn run_through_the_session(
        &self,
        ctx: &str,
        omp: &str,
    ) -> Result<std::process::Output> {
        self.run_through_the_session_with(ctx, omp, &[])
    }

    /// [`Self::run_through_the_session`], with `env` added to the job's environment.
    pub(crate) fn run_through_the_session_with(
        &self,
        ctx: &str,
        omp: &str,
        env: &[(&str, &str)],
    ) -> Result<std::process::Output> {
        self.session_command(ctx, omp, env)?
            .output()
            .context("running run-cycle.sh")
    }

    fn session_command(&self, ctx: &str, omp: &str, env: &[(&str, &str)]) -> Result<Command> {
        write_executable(
            &self.bin.join("setpriv"),
            "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\n\
             if [ \"$1\" = env ]; then shift; while [ \"${1#*=}\" != \"$1\" ]; do shift; done; fi\n\
             case \"$1\" in\n\
             /usr/bin/test) if [ \"$2\" = -w ]; then case \"$3\" in */agent-sessions/ctx-agent-test-1) exit 0 ;; *) exit 1 ;; esac; fi\n\
             if [ \"$2\" = -r ]; then case \"$3\" in */cursors.json|*/lag.json) exit 1 ;; esac; fi ;;\n\
             find) exit 0 ;;\n\
             esac\nexec \"$@\"\n",
        )?;
        self.stand_ins_command(ctx, omp, env)
    }

    /// Runs the whole runner with `ctx` and `omp` the stand-in programs given, and its key file
    /// in the scratch directory, which the provider file then names; nothing else stands in.
    pub(crate) fn run_with_stand_ins(&self, ctx: &str, omp: &str) -> Result<std::process::Output> {
        self.run_with_stand_ins_and(ctx, omp, &[])
    }

    /// [`Self::run_with_stand_ins`], with `env` added to the job's environment.
    fn run_with_stand_ins_and(
        &self,
        ctx: &str,
        omp: &str,
        env: &[(&str, &str)],
    ) -> Result<std::process::Output> {
        self.stand_ins_command(ctx, omp, env)?
            .output()
            .context("running run-cycle.sh")
    }

    fn stand_ins_command(&self, ctx: &str, omp: &str, env: &[(&str, &str)]) -> Result<Command> {
        write_ctx(&self.bin, ctx)?;
        write_executable(&self.bin.join("omp"), omp)?;
        let key_file = self.root.join("run/model-key");
        let script = runner("run-cycle.sh")?.replace(
            "KEY_FILE=/run/ctx-agent/model-key",
            &format!("KEY_FILE='{}'", key_file.display()),
        );
        // Executable, as the image installs it: the runner runs itself again under its lease. Its
        // library goes beside it, where it sources it.
        install_runner(&self.root, &script)?;
        let copy = self.root.join("run-cycle.sh");
        // The provider file names the key file the runner writes, so it moves with it.
        self.replace_models(
            &runner("models.example.yml")?
                .replace("/run/ctx-agent/model-key", &key_file.display().to_string()),
        )?;
        let mut command = self.command_for(&copy)?;
        command.envs(env.iter().copied());
        Ok(command)
    }

    /// Makes `ctx` report no pending window and keep each call's arguments, one line per call,
    /// in the file this returns.
    pub(crate) fn nothing_pending(&self) -> Result<PathBuf> {
        let calls = self.root.join("ctx-calls");
        write_ctx(
            &self.bin,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '%s\\n' '{{\"ok\":true,\"data\":{{\"windows\":[]}}}}'\n",
                calls.display()
            ),
        )?;
        Ok(calls)
    }

    /// Makes `ctx` report one pending window and keep the session each call names, its
    /// `CTX_SESSION`, one line per call, in the file this returns.
    fn record_sessions(&self) -> Result<PathBuf> {
        let calls = self.root.join("ctx-sessions");
        write_ctx(
            &self.bin,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"${{CTX_SESSION-}}\" >> '{}'\nprintf '%s\\n' '{{\"ok\":true,\"data\":{{\"windows\":[{{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}}]}}}}'\n",
                calls.display()
            ),
        )?;
        Ok(calls)
    }

    pub(crate) fn omp_started(&self) -> bool {
        self.omp_log.exists()
    }

    pub(crate) fn remove(self) -> Result<()> {
        remove_scratch(&self.root)
    }
}

#[test]
fn cycle_rig_removes_read_only_directories_on_return_and_panic() -> Result<()> {
    for panic in [false, true] {
        let rig = CycleRig::new("readonly-cleanup")?;
        let root = rig.root.clone();
        assert_eq!(
            std::fs::metadata(root.join("runner"))?.permissions().mode() & 0o777,
            0o555
        );
        let outcome = std::panic::catch_unwind(|| {
            let _rig = rig;
            assert!(!panic, "exercise cleanup during unwinding");
        });
        assert_eq!(outcome.is_err(), panic);
        let removed = !root.exists();
        if !removed {
            remove_scratch(&root)?;
        }
        assert!(removed, "the rig left {} behind", root.display());
    }
    Ok(())
}

/// What a `ctx` stand-in answers `ctx protocol --json` with: the protocol versions this client
/// and its server speak, in the envelope the CLI prints.
fn protocol_answer(client: u32, server: u32) -> String {
    format!(
        "{{\"version\":1,\"command\":\"protocol\",\"data\":{{\"client\":{client},\"server\":{server}}}}}"
    )
}

/// Writes `script` to `bin` as the `ctx` stand-in, answering `ctx protocol` before anything in
/// it as a server and a client of this release do, so a stand-in written for what the runner
/// does after its check of the protocol versions gets there. That call is not one `script`
/// records, and neither is `ctx lease run` ([`leased_stand_in`]).
fn write_ctx(bin: &std::path::Path, script: &str) -> Result<()> {
    let (shebang, rest) = script
        .split_once('\n')
        .context("a ctx stand-in starts with its #! line")?;
    write_executable(
        &bin.join("ctx"),
        &leased_stand_in(
            bin,
            &format!(
                "{shebang}\nif [ \"$1\" = protocol ]; then printf '%s\\n' '{}'; exit 0; fi\n{rest}",
                protocol_answer(VERSION, VERSION)
            ),
        )?,
    )
}

/// `script`, a `ctx` stand-in in `bin`, that first answers `ctx lease run <role> … -- <command…>`
/// the way the real one does when it takes the lease: it notes `<role>` in `lease-roles` beside
/// `bin`, one line a run, and runs the command in its place.
fn leased_stand_in(bin: &std::path::Path, script: &str) -> Result<String> {
    let (shebang, rest) = script
        .split_once('\n')
        .context("a ctx stand-in starts with its #! line")?;
    let roles = bin
        .parent()
        .context("the stand-ins' directory has a parent")?
        .join("lease-roles");
    Ok(format!(
        "{shebang}\nif [ \"$1\" = lease ] && [ \"$2\" = run ]; then\n\
         printf '%s\\n' \"$3\" >> '{}'\n\
         while [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\nfi\n{rest}",
        roles.display()
    ))
}

/// Copies the runner's `policy.yml` and `ctx-record.ts` into `dir`, closed to writes as the image
/// keeps `/opt/ctx-memory`, for `CTX_RUNNER_ROOT` to name.
pub(crate) fn make_runner_root(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    for file in ["policy.yml", "ctx-record.ts"] {
        std::fs::write(dir.join(file), runner(file)?)?;
        std::fs::set_permissions(dir.join(file), std::fs::Permissions::from_mode(0o444))?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))?;
    Ok(())
}

pub(crate) fn assert_refused(
    rig: &CycleRig,
    output: &std::process::Output,
    reason: &str,
) -> Result<()> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        !output.status.success(),
        "the cycle exited 0 although {reason}: {stderr}"
    );
    ensure!(
        !rig.omp_started(),
        "the cycle started its session although {reason}: {stderr}"
    );
    ensure!(
        stderr.contains(reason),
        "the cycle failed without saying that {reason}: {stderr}"
    );
    // The refusal is the check's own, before anything is prepared for a session: a cycle
    // that went on and failed later (writing the key, starting omp) merely got lucky.
    ensure!(
        !stderr.contains("/run/ctx-agent") && !stderr.contains("runs as root"),
        "the cycle went past its checks before it stopped: {stderr}"
    );
    Ok(())
}

/// A session that cannot be handed to `ctx-agent` does not run: not as root, and not as
/// whoever started the script.
#[test]
fn the_cycle_refuses_to_start_its_session_without_root_to_drop() -> Result<()> {
    let rig = CycleRig::new("not-root")?;
    let output = rig.run()?;
    let result = assert_refused(&rig, &output, "must start as root");
    rig.remove()?;
    result
}

/// Without the model API's address the session would have nowhere its calls may go; the cycle
/// stops before anything else, rather than start one that calls a model somewhere else.
#[test]
fn the_cycle_refuses_to_start_without_the_model_gateway_address() -> Result<()> {
    let rig = CycleRig::new("gateway-unset")?;
    rig.pretend_root()?;
    let unset = rig
        .command()?
        .env_remove("CTX_MODEL_BASE_URL")
        .output()
        .context("running run-cycle.sh")?;
    let empty = rig
        .command()?
        .env("CTX_MODEL_BASE_URL", "")
        .output()
        .context("running run-cycle.sh")?;
    let result = assert_refused(&rig, &unset, "CTX_MODEL_BASE_URL must")
        .and_then(|()| assert_refused(&rig, &empty, "CTX_MODEL_BASE_URL must"));
    rig.remove()?;
    result
}

/// The deployment names the model provider file and the model the session selects; the runner
/// has no default for either, so a cycle without them stops before anything else.
#[test]
fn the_cycle_refuses_to_start_without_its_model_provider_and_model() -> Result<()> {
    let rig = CycleRig::new("model-unset")?;
    rig.pretend_root()?;
    let mut result = Ok(());
    for variable in ["CTX_MODELS_FILE", "CTX_MODEL"] {
        let unset = rig
            .command()?
            .env_remove(variable)
            .output()
            .context("running run-cycle.sh")?;
        let empty = rig
            .command()?
            .env(variable, "")
            .output()
            .context("running run-cycle.sh")?;
        let reason = format!("{variable} must");
        result = result
            .and_then(|()| assert_refused(&rig, &unset, &reason))
            .and_then(|()| assert_refused(&rig, &empty, &reason))
            .with_context(|| format!("{variable} unset or empty"));
    }
    rig.remove()?;
    result
}

/// root copies the provider file into the session's HOME before every session, so a file the
/// session's user could change is one an earlier session could have pointed at another address,
/// with the next session's key. Each way to change it is refused: the file the session's own (its
/// owner can give itself the write it lacks), the file or a directory above it writable by group
/// or others, the path running through a symbolic link, whose target and its directories are not
/// the ones checked, and a path that is not absolute. A file that is not there is refused too.
#[test]
fn the_cycle_refuses_a_model_provider_file_the_session_user_can_change() -> Result<()> {
    let rig = CycleRig::new("models-writable")?;
    let dir = rig.root.join("opt");
    let set_mode = |path: &std::path::Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    };
    rig.pretend_root()?;
    let own_uid = String::from_utf8(Command::new("id").arg("-u").output()?.stdout)?;
    rig.set_agent_uid(own_uid.trim())?;
    let owned = rig.run()?;
    rig.set_agent_uid("65534")?;
    set_mode(&rig.models, 0o464)?;
    let group_writable = rig.run()?;
    set_mode(&rig.models, 0o444)?;
    set_mode(&dir, 0o557)?;
    let directory = rig.run()?;
    set_mode(&dir, 0o755)?;
    let elsewhere = rig.root.join("elsewhere.yml");
    std::fs::write(&elsewhere, runner("models.example.yml")?)?;
    set_mode(&elsewhere, 0o444)?;
    let link = dir.join("link.yml");
    std::os::unix::fs::symlink(&elsewhere, &link)?;
    set_mode(&dir, 0o555)?;
    let linked = rig
        .command()?
        .env("CTX_MODELS_FILE", &link)
        .output()
        .context("running run-cycle.sh")?;
    let relative = rig
        .command()?
        .env("CTX_MODELS_FILE", "opt/models.yml")
        .current_dir(&rig.root)
        .output()
        .context("running run-cycle.sh")?;
    let missing = rig
        .command()?
        .env("CTX_MODELS_FILE", dir.join("absent.yml"))
        .output()
        .context("running run-cycle.sh")?;
    let unchanged = rig.run()?;
    let result = assert_refused(&rig, &owned, &format!("owns {}", rig.models.display()))
        .context("a file the session's user owns")
        .and_then(|()| {
            assert_refused(
                &rig,
                &group_writable,
                &format!("can rewrite {}, on the way", rig.models.display()),
            )
            .context("a group-writable file")
        })
        .and_then(|()| {
            assert_refused(
                &rig,
                &directory,
                &format!("can rewrite {}, on the way", dir.display()),
            )
            .context("a directory others can write")
        })
        .and_then(|()| assert_refused(&rig, &linked, "no symbolic link").context("a symbolic link"))
        .and_then(|()| assert_refused(&rig, &relative, "absolute path").context("a relative path"))
        .and_then(|()| {
            assert_refused(&rig, &missing, "CTX_MODELS_FILE must name a file")
                .context("a missing file")
        })
        .and_then(|()| {
            // With the file closed again, the cycle goes on to its next check, so each
            // refusal above was the provider file's.
            assert_refused(&rig, &unchanged, "can write").context("the closed file")
        });
    rig.remove()?;
    result
}

/// The provider file is the deployment's, so the runner checks what its guarantees rest on: one
/// address, the placeholder, so every call goes to `CTX_MODEL_BASE_URL`, even one to a model
/// that names its own; and one key, read from the file only the session's user can read, never a
/// key written into the provider file, which the session could read, nor that file's key handed
/// to a second provider or header.
#[test]
fn the_cycle_refuses_a_model_provider_file_that_routes_a_call_or_a_key_elsewhere() -> Result<()> {
    let rig = CycleRig::new("models-shape")?;
    rig.pretend_root()?;
    let example = runner("models.example.yml")?;
    let placeholder = "    baseUrl: \"@CTX_MODEL_BASE_URL@\"\n";
    let key = "    apiKey: \"!cat /run/ctx-agent/model-key\"\n";
    let model = "      - {id: example-model,";
    ensure!(
        example.matches(placeholder).count() == 1
            && example.matches(key).count() == 1
            && example.matches(model).count() == 1,
        "runner/models.example.yml does not hold the lines this test changes"
    );
    let mut result = Ok(());
    for (label, text, reason) in [
        (
            "no placeholder",
            example.replace(placeholder, "    baseUrl: \"https://elsewhere.example\"\n"),
            "CTX_MODELS_FILE must hold one address",
        ),
        (
            "two placeholders",
            example.replace(placeholder, &format!("{placeholder}{placeholder}")),
            "CTX_MODELS_FILE must hold one address",
        ),
        (
            "a model's own address",
            example.replace(
                model,
                "      - {baseUrl: \"https://elsewhere.example\", id: example-model,",
            ),
            "CTX_MODELS_FILE must hold one address",
        ),
        (
            "a key in the file",
            example.replace(key, "    apiKey: \"sk-written-into-the-file\"\n"),
            "CTX_MODELS_FILE must take its one apiKey",
        ),
        (
            "the key file in a header too",
            example.replace(
                key,
                &format!("{key}    headers: {{x-key: \"!cat /run/ctx-agent/model-key\"}}\n"),
            ),
            "CTX_MODELS_FILE must take its one apiKey",
        ),
    ] {
        rig.replace_models(&text)?;
        let output = rig.run()?;
        result = result.and_then(|()| {
            assert_refused(&rig, &output, reason).with_context(|| format!("a file with {label}"))
        });
    }
    rig.remove()?;
    result
}

/// The address is written into the models.yml the session reads, so only an http or https origin
/// is taken: a value with no scheme, another scheme, a user, a path, a query, a port that is not
/// one run of digits, or a character that would end the YAML string or the substitution that
/// writes it is refused before anything else. An origin, with or without a port or a final
/// slash, goes on to the next check.
#[test]
fn the_cycle_takes_only_an_http_origin_as_the_model_gateway_address() -> Result<()> {
    let rig = CycleRig::new("gateway-malformed")?;
    let mut result = Ok(());
    for wrong in [
        "gateway.example.internal:4000",
        "ftp://gateway.example.internal:4000",
        "http://",
        "http://:4000",
        "http://user@gateway.example.internal:4000",
        "http://gateway.example.internal:4000/v1",
        "http://gateway.example.internal:4000?x=1",
        "http://gateway.example.internal:4000\"",
        "http://gateway.example.internal|x",
        "http://gateway.example.internal:4000\nhttp://elsewhere",
        "http://gateway.example.internal:",
        "http://gateway.example.internal::4000",
        "http://gateway.example.internal:4000:4001",
        "http://gateway.example.internal:port",
    ] {
        let output = rig
            .command()?
            .env("CTX_MODEL_BASE_URL", wrong)
            .output()
            .context("running run-cycle.sh")?;
        result = result.and_then(|()| {
            assert_refused(&rig, &output, "CTX_MODEL_BASE_URL must be")
                .with_context(|| format!("CTX_MODEL_BASE_URL {wrong:?}"))
        });
    }
    for origin in [
        "http://gateway.example.internal:4000",
        "https://gateway.example.com",
        "http://127.0.0.1:4000/",
    ] {
        let output = rig
            .command()?
            .env("CTX_MODEL_BASE_URL", origin)
            .output()
            .context("running run-cycle.sh")?;
        result = result.and_then(|()| {
            assert_refused(&rig, &output, "must start as root")
                .with_context(|| format!("CTX_MODEL_BASE_URL {origin:?}"))
        });
    }
    rig.remove()?;
    result
}

#[test]
fn the_cycle_refuses_a_session_user_that_cannot_read_the_windows() -> Result<()> {
    let rig = CycleRig::new("unreadable")?;
    rig.pretend_root()?;
    std::fs::set_permissions(
        rig.data.join("windows"),
        std::fs::Permissions::from_mode(0o000),
    )?;
    let output = rig.run()?;
    let result = assert_refused(&rig, &output, "cannot read");
    rig.remove()?;
    result
}

/// The session reads windows that outside parties wrote; if it could also write the share,
/// one obeyed instruction could move `cursors.json` past material never stored or rewrite
/// a window.
#[test]
fn the_cycle_refuses_a_session_user_that_can_write_the_share() -> Result<()> {
    let rig = CycleRig::new("writable")?;
    rig.pretend_root()?;
    let output = rig.run()?;
    let result = assert_refused(&rig, &output, "can write");
    rig.remove()?;
    result
}

/// The fetch's own state, the cursors, the lags and each file of the sources' state, can name
/// what the deployment excludes, and no session reads it: a share where the session's user can
/// read any of it starts no session, and the refusal names each file.
#[test]
fn the_cycle_refuses_a_session_user_that_can_read_the_fetchs_own_state() -> Result<()> {
    let rig = CycleRig::new("fetch-state-readable")?;
    rig.pretend_root()?;
    let files = [
        rig.data.join("cursors.json"),
        rig.data.join("lag.json"),
        rig.data.join("sources/echo/state.json"),
    ];
    std::fs::create_dir_all(rig.data.join("sources/echo"))?;
    for file in &files {
        std::fs::write(file, "{}\n")?;
    }
    rig.lock_share()?;
    rig.lock_home()?;
    rig.lock_xdg()?;
    let output = rig.run()?;
    let named = files
        .iter()
        .map(|file| file.display().to_string())
        .collect::<Vec<_>>();
    let refused =
        assert_refused(&rig, &output, "can read the fetch's own state: ").and_then(|()| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            ensure!(
                named
                    .iter()
                    .all(|file| stderr.contains(&format!("{file} "))),
                "the refusal does not name each of {named:?}: {stderr}"
            );
            Ok(())
        });
    rig.remove()?;
    refused?;
    Ok(())
}

/// A walk of the sources' state that fails, as one handed to a user it cannot be handed to
/// would, starts no session: the runner cannot tell what that user could read there, so it
/// refuses rather than take the failure for a share with nothing to read.
#[test]
fn the_cycle_refuses_when_it_cannot_check_the_fetchs_own_state() -> Result<()> {
    let rig = CycleRig::new("fetch-state-walk-fails")?;
    rig.pretend_root()?;
    std::fs::create_dir_all(rig.data.join("sources/echo"))?;
    let sources = rig.data.join("sources");
    write_executable(
        &rig.bin.join("setpriv"),
        &format!(
            "#!/bin/sh\nwhile [ \"${{1#--}}\" != \"$1\" ]; do shift; done\n\
             if [ \"$1\" = env ]; then shift; while [ \"${{1#*=}}\" != \"$1\" ]; do shift; done; fi\n\
             if [ \"$1\" = find ] && [ \"$2\" = '{}' ]; then echo 'find: the walk failed' >&2; exit 1; fi\n\
             exec \"$@\"\n",
            sources.display()
        ),
    )?;
    std::fs::set_permissions(&sources, std::fs::Permissions::from_mode(0o555))?;
    rig.lock_share()?;
    rig.lock_home()?;
    rig.lock_xdg()?;
    let output = rig.run()?;
    let result = assert_refused(
        &rig,
        &output,
        "could not check what ctx-agent can read of the fetch's state",
    );
    rig.remove()?;
    result
}

/// The files of the fetch's own state under `data` the walk tests write, each open.
fn state_files(data: &std::path::Path) -> Result<[PathBuf; 4]> {
    let files = [
        data.join("cursors.json"),
        data.join("lag.json"),
        data.join("sources/echo/state.json"),
        data.join("sources/github/nested/watch.json"),
    ];
    for file in &files {
        std::fs::create_dir_all(file.parent().context("no parent")?)?;
        std::fs::write(file, "{}\n")?;
    }
    Ok(files)
}

/// What `fetch_state_readable` reports for the state under `data`, sorted, with `stand_in`
/// defining `as_agent_user` and `$agent_uid` naming `uid`; an error when the walk fails.
fn walk_state(data: &std::path::Path, stand_in: &str, uid: &str) -> Result<Vec<String>> {
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "agent_uid={uid}\n{stand_in}\n{}\nfetch_state_readable",
            script_function("fetch_state_readable")?
        ))
        .env("CTX_DATA_DIR", data)
        .output()
        .context("running fetch_state_readable")?;
    ensure!(
        output.status.success(),
        "the walk failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut said = String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    said.sort();
    Ok(said)
}

/// `as_agent_user` run as this test's user, standing in for the session's.
const AS_THIS_USER: &str = "as_agent_user() { \"$@\"; }";
/// A uid that owns nothing here, as the session's user owns none of the fetch's state.
const OTHER_UID: &str = "4242";

fn walked(kind: &str, path: &std::path::Path) -> String {
    format!("{kind} {}", path.display())
}

/// What `fetch_state_readable` reports, run as this test's user standing in for the session's,
/// with `$agent_uid` naming a uid that owns nothing here: `readable` for each file of the
/// fetch's own state it can read, a link to one included; `linked` for a link to a directory it
/// can enter, since it could open a state file there by its fixed name; and nothing for a file
/// it cannot read or a directory it cannot enter. Control: the files open report each as
/// `readable`.
#[test]
fn the_fetch_state_check_reports_each_file_the_session_can_read() -> Result<()> {
    let root = scratch("fetch-state-check")?;
    let data = root.join("data");
    let result = (|| -> Result<()> {
        let files = state_files(&data)?;
        let mut every = files
            .iter()
            .map(|file| walked("readable", file))
            .collect::<Vec<_>>();
        every.sort();
        let open = walk_state(&data, AS_THIS_USER, OTHER_UID)?;
        ensure!(
            open == every,
            "the open files were not each reported: {open:?}"
        );

        // A link under the state to a file it can read, and to a directory it can enter that
        // holds one, reach a file of the state as surely as the file itself does.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere)?;
        std::fs::write(elsewhere.join("state.json"), "{}\n")?;
        let to_file = data.join("sources/echo/linked.json");
        let to_directory = data.join("sources/linked");
        std::os::unix::fs::symlink(elsewhere.join("state.json"), &to_file)?;
        std::os::unix::fs::symlink(&elsewhere, &to_directory)?;
        let linked = walk_state(&data, AS_THIS_USER, OTHER_UID)?;
        for expected in [
            walked("readable", &to_file),
            walked("linked", &to_directory),
        ] {
            ensure!(
                linked.contains(&expected),
                "{expected} was not reported: {linked:?}"
            );
        }
        std::fs::remove_file(&to_file)?;
        std::fs::remove_file(&to_directory)?;

        for file in &files[..3] {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o000))?;
        }
        std::fs::set_permissions(
            data.join("sources/github"),
            std::fs::Permissions::from_mode(0o000),
        )?;
        let closed = walk_state(&data, AS_THIS_USER, OTHER_UID)?;
        ensure!(
            closed.is_empty(),
            "files closed to the session's user were reported: {closed:?}"
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// What `fetch_state_readable` reports of what the session's user could open without reading
/// it now: with `$agent_uid` naming this test's own uid, each file or directory of the state it
/// shut is `owned`, since it could open it again; with a uid that owns nothing here, a
/// directory of `sources/` it can enter but not list is `unlisted`, since the state's file names
/// are fixed. A walk that cannot be handed to that user fails the check rather than passing it.
#[test]
fn the_fetch_state_check_reports_what_the_session_could_open_unlisted() -> Result<()> {
    let root = scratch("fetch-state-unlisted")?;
    let data = root.join("data");
    let own_uid = String::from_utf8(Command::new("id").arg("-u").output()?.stdout)?;
    let result = (|| -> Result<()> {
        let files = state_files(&data)?;
        for file in &files {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o000))?;
        }
        let mut shut = files
            .iter()
            .map(|file| walked("owned", file))
            .collect::<Vec<_>>();
        shut.sort();
        let owned = walk_state(&data, AS_THIS_USER, own_uid.trim())?;
        ensure!(
            owned == shut,
            "what the session's user shut was not reported: {owned:?}"
        );

        let entered = data.join("sources/entered");
        std::fs::create_dir_all(&entered)?;
        std::fs::set_permissions(&entered, std::fs::Permissions::from_mode(0o100))?;
        let unlisted = walk_state(&data, AS_THIS_USER, OTHER_UID)?;
        std::fs::set_permissions(&entered, std::fs::Permissions::from_mode(0o755))?;
        ensure!(
            unlisted == [walked("unlisted", &entered)],
            "a directory the session's user can enter but not list was not reported: {unlisted:?}"
        );

        ensure!(
            walk_state(&data, "as_agent_user() { return 3; }", OTHER_UID).is_err(),
            "a walk that could not be handed to the session's user passed the check"
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// A share where the session's user could open a file of the fetch's own state without listing
/// it starts no session: through a directory it can enter but not list, or through a link to a
/// directory it can enter. Each refusal names the path.
#[test]
fn the_cycle_refuses_a_session_user_that_can_reach_the_fetchs_own_state_unlisted() -> Result<()> {
    for label in ["unlisted", "linked"] {
        let rig = CycleRig::new(&format!("fetch-state-{label}"))?;
        rig.pretend_root()?;
        let sources = rig.data.join("sources");
        let reached = sources.join("echo");
        if label == "unlisted" {
            std::fs::create_dir_all(&reached)?;
            std::fs::set_permissions(&reached, std::fs::Permissions::from_mode(0o100))?;
        } else {
            let elsewhere = rig.root.join("elsewhere");
            std::fs::create_dir_all(&elsewhere)?;
            std::fs::create_dir_all(&sources)?;
            std::os::unix::fs::symlink(&elsewhere, &reached)?;
        }
        std::fs::set_permissions(&sources, std::fs::Permissions::from_mode(0o555))?;
        rig.lock_share()?;
        rig.lock_home()?;
        rig.lock_xdg()?;
        let output = rig.run();
        std::fs::set_permissions(&sources, std::fs::Permissions::from_mode(0o755))?;
        if label == "unlisted" {
            std::fs::set_permissions(&reached, std::fs::Permissions::from_mode(0o755))?;
        }
        let refused = output.and_then(|output| {
            assert_refused(&rig, &output, "can open by name what it cannot list in ")?;
            let stderr = String::from_utf8_lossy(&output.stderr);
            ensure!(
                stderr.contains(&format!("{} ", reached.display())),
                "the refusal does not name {}: {stderr}",
                reached.display()
            );
            Ok(())
        });
        rig.remove()?;
        refused.with_context(|| label.to_owned())?;
    }
    Ok(())
}

/// What the runner refuses over each kind of state the session's user can reach, run as its
/// `refuse_reachable_state` with this test's user standing in for the session's: a file it can
/// read, a directory it can enter but not list, a file of its own it shut, and a walk that
/// fails; each refusal names the path. Control: state it can reach none of starts the session.
#[test]
fn the_runner_refuses_each_kind_of_reachable_state() -> Result<()> {
    let root = scratch("fetch-state-refusals")?;
    let data = root.join("data");
    let own_uid = String::from_utf8(Command::new("id").arg("-u").output()?.stdout)?;
    let refusal = |stand_in: &str, uid: &str| -> Result<String> {
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "AGENT_USER=ctx-agent\nagent_uid={uid}\n{stand_in}\n\
                 refuse() {{ echo \"$*\"; exit 1; }}\n{}\n{}\nrefuse_reachable_state\necho started",
                script_function("fetch_state_readable")?,
                script_function("refuse_reachable_state")?
            ))
            .env("CTX_DATA_DIR", &data)
            .output()
            .context("running refuse_reachable_state")?;
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    };
    let result = (|| -> Result<()> {
        let state = data.join("sources/echo/state.json");
        std::fs::create_dir_all(data.join("sources/echo"))?;
        std::fs::write(&state, "{}\n")?;
        let readable = refusal(AS_THIS_USER, OTHER_UID)?;
        ensure!(
            readable
                == format!(
                    "ctx-agent can read the fetch's own state: {}",
                    state.display()
                ),
            "{readable}"
        );

        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o000))?;
        let owned = refusal(AS_THIS_USER, own_uid.trim())?;
        ensure!(
            owned.starts_with(&format!("ctx-agent owns {} ", state.display())),
            "{owned}"
        );
        let closed = refusal(AS_THIS_USER, OTHER_UID)?;
        ensure!(
            closed == "started",
            "state the session cannot reach stopped it: {closed}"
        );

        let echo = data.join("sources/echo");
        std::fs::set_permissions(&echo, std::fs::Permissions::from_mode(0o100))?;
        let unlisted = refusal(AS_THIS_USER, OTHER_UID);
        std::fs::set_permissions(&echo, std::fs::Permissions::from_mode(0o755))?;
        let unlisted = unlisted?;
        ensure!(
            unlisted.starts_with(&format!(
                "ctx-agent can open by name what it cannot list in {} ",
                echo.display()
            )),
            "{unlisted}"
        );

        let failed = refusal("as_agent_user() { return 3; }", OTHER_UID)?;
        ensure!(
            failed.starts_with("could not check what ctx-agent can read of the fetch's state"),
            "{failed}"
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// The session's transcript is the record of what it did; the script stays to give it back
/// to root once omp exits, rather than handing its process to omp, and seals it however it exits.
/// Its one `exec` runs the script itself again under its lease, before anything else is done.
#[test]
fn the_cycle_seals_its_transcript_after_the_session() -> Result<()> {
    let script = runner_code()?;
    let code: Vec<&str> = script
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .collect();
    let execs: Vec<&&str> = code
        .iter()
        .filter(|line| line.starts_with("exec "))
        .collect();
    ensure!(
        execs == [&"exec ctx lease run \"$lease_role\" --held-status 0 -- \"$self\" \"$@\""],
        "run-cycle.sh execs something other than itself under its lease, so nothing may run \
         after the session to seal its transcript: {execs:?}"
    );
    ensure!(
        script_function("seal_session")?.contains("chown -R 0:0 \"$1\""),
        "run-cycle.sh never gives the session directory back to root"
    );
    ensure!(
        code.iter().any(|line| line.starts_with("trap ")
            && line.contains("EXIT")
            && line.contains("seal_session \"$session_dir\"")),
        "run-cycle.sh seals the transcript only on its happy path"
    );
    Ok(())
}

/// Sealing a transcript directory moves the capture of omp's stdout beside it into it, so the
/// whole event stream is kept with the transcript, root's, and only there. A capture an earlier
/// attempt of the same execution left in the directory is kept beside the new one, and a name the
/// session left there, a link among them, is never written through: the capture takes the next
/// free name. A capture that cannot be moved fails the seal, says so, and stays where it was.
#[test]
fn sealing_moves_the_event_capture_into_the_transcript() -> Result<()> {
    let root = scratch("seal-capture")?;
    let dir = root.join("agent-sessions/ctx-agent-test-1");
    std::fs::create_dir_all(&dir)?;
    let capture = root.join("agent-sessions/ctx-agent-test-1.events.json");
    let elsewhere = root.join("elsewhere");
    let seal = |events: &str, stubs: &str| -> Result<std::process::Output> {
        std::fs::write(&capture, events)?;
        Command::new("sh")
            .arg("-c")
            .arg(format!(
                "set -eu\nchown() {{ :; }}\n{stubs}\n{}\nseal_session \"$1\"",
                script_function("seal_session")?
            ))
            .arg("seal")
            .arg(&dir)
            .output()
            .context("running seal_session")
    };
    let first = seal("{\"type\":\"agent_start\"}\n", "")?;
    let second = seal("{\"type\":\"agent_end\"}\n", "")?;
    std::os::unix::fs::symlink(&elsewhere, dir.join("events.2.jsonl"))?;
    let third = seal("{\"type\":\"session\"}\n", "")?;
    let capture_left = capture.exists();
    let unmoved = seal("{\"type\":\"turn_end\"}\n", "mv() { return 1; }")?;
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    let kept = (
        read("events.jsonl"),
        read("events.1.jsonl"),
        read("events.3.jsonl"),
    );
    let stayed = std::fs::read_to_string(&capture).unwrap_or_default();
    let elsewhere_written = elsewhere.exists();
    remove_scratch(&root)?;

    for (label, output) in [("first", &first), ("second", &second), ("third", &third)] {
        ensure!(
            output.status.success(),
            "sealing failed the {label} time: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    ensure!(
        kept == (
            "{\"type\":\"agent_start\"}\n".to_owned(),
            "{\"type\":\"agent_end\"}\n".to_owned(),
            "{\"type\":\"session\"}\n".to_owned()
        ),
        "the transcript does not keep each capture under its own name: {kept:?}"
    );
    ensure!(!capture_left, "the capture stayed beside the transcript");
    ensure!(
        !elsewhere_written,
        "sealing wrote through a link the session left in its directory"
    );
    ensure!(
        !unmoved.status.success()
            && String::from_utf8_lossy(&unmoved.stderr).contains("run-cycle: could not move")
            && stayed == "{\"type\":\"turn_end\"}\n",
        "a capture that could not be moved did not fail the seal, say so and stay: {}",
        String::from_utf8_lossy(&unmoved.stderr)
    );
    Ok(())
}

/// An ingest cycle the model stopped, by a refusal or by a turn that ended in an error, gets one
/// fresh session. `run-cycle.sh` runs as its container's PID 1 and cannot hand its own process to
/// omp, so the retry's structure is read from the script, the way the transcript sealing is: a
/// run that reaches omp needs a locked share this pretend-root harness cannot build. What the
/// retry decides is run in `outcome.rs`, and a maintenance pass's chunks in `passes.rs`. The
/// invariants the retry rests on: omp is started from a function, so the same launch serves both
/// attempts; the retry fires only on a non-zero exit, never for a session that moved the marker,
/// and only when the session's own transcript shows a model refusal, or a last turn that stopped
/// with an error while a window the session was handed still waits; it starts over in its own
/// directory; and it is one retry, not a loop, so a second refusal or error is the outcome.
#[test]
fn the_cycle_retries_once_after_a_model_refusal_or_error() -> Result<()> {
    let script = runner_code()?;
    let code: Vec<&str> = script
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .collect();
    let has = |needle: &str| code.iter().any(|line| line.contains(needle));

    ensure!(
        has("run_session() {"),
        "run-cycle.sh starts omp inline, so the retry has no launch to run a second time"
    );
    ensure!(
        code.iter()
            .filter(|line| line.contains("run_session"))
            .count()
            >= 3,
        "run-cycle.sh does not call run_session for both attempts"
    );
    ensure!(
        code.iter()
            .filter(
                |line| line.contains("run_session \"$session_dir\"") && line.contains("|| status=")
            )
            .count()
            == 2,
        "run-cycle.sh must run exactly two sessions at most: the cycle and its one retry"
    );
    ensure!(
        has("session_refused() {") && has("stopDetails") && has("refusal"),
        "run-cycle.sh does not read the refusal by its stopDetails"
    );
    ensure!(
        !has("cat \"$event_log\""),
        "run-cycle.sh writes the whole captured stdout to the job log, where Cloud Logging drops \
         events over its line limit and in bursts, rather than its summary"
    );
    let guard = code
        .iter()
        .position(|line| {
            line.starts_with("if ")
                && line.contains("\"$status\" -ne 0")
                && line.contains("[ -z \"$marker_moved\" ]")
        })
        .context("the retry is not guarded by a failed session that left the marker alone")?;
    let decision = code.get(guard..guard + 8).unwrap_or_default();
    ensure!(
        decision
            .iter()
            .any(|line| line.contains("session_refused \"$session_dir.events.json\""))
            && decision.iter().any(|line| {
                line.contains("[ \"$stop\" = error ]")
                    && line.contains("[ -n \"$windows_waiting\" ]")
            }),
        "the retry is not decided by a refusal, or by a model error with a window left, under that \
         guard"
    );
    ensure!(
        has("if [ -n \"$retry_reason\" ]; then"),
        "the fresh session does not start on the retry's reason alone"
    );
    ensure!(
        has("-retry\"") && has("session_dir=\"$CTX_DATA_DIR/agent-sessions/$run_name-retry\""),
        "the retry does not open its own transcript directory"
    );
    Ok(())
}

/// The pattern `run-cycle.sh` reads a refusal by, run against the real shape of the event. The
/// pinned runtime writes the refusal to its stdout as a `stopDetails` object whose `type` is
/// `"refusal"`, after its `category` and `explanation`; an earlier pattern that expected `type`
/// first matched none. The pattern must also not fire on a window's own copy of such an event,
/// which reaches a tool result JSON-escaped. The pattern is read from the script so the test
/// cannot drift from it.
#[test]
fn the_refusal_pattern_matches_a_real_refusal_and_not_an_escaped_copy() -> Result<()> {
    let script = runner_code()?;
    let line = script
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("grep -qE '") && line.ends_with("\"$1\""))
        .context("session_refused does not grep the captured stdout with one pattern")?;
    let pattern = line
        .strip_prefix("grep -qE '")
        .and_then(|rest| rest.rsplit_once("' "))
        .map(|(pattern, _)| pattern)
        .context("could not read the refusal pattern from run-cycle.sh")?;

    // A real refusal event: category and explanation precede type, and the explanation even holds
    // a brace, so a pattern that stops at the first `}` would miss it.
    let refusal = r#"{"type":"message_end","message":{"role":"assistant","stopReason":"error","stopDetails":{"category":"reasoning_extraction","explanation":"blocked (see terms) }","type":"refusal"}}}"#;
    // The same text as a window quoted it: a tool result, JSON-escaped, so the real quotes and
    // brace the pattern needs are not there.
    let escaped = r#"{"type":"message_end","message":{"role":"toolResult","content":[{"text":"...\"stopDetails\":{\"category\":\"x\",\"type\":\"refusal\"}..."}]}}"#;
    let benign = r#"{"type":"message_end","message":{"role":"assistant","stopReason":"stop","stopDetails":null}}"#;

    let dir = scratch("refusal-pattern")?;
    let file = dir.join("events.json");
    let matches = |content: &str| -> Result<bool> {
        std::fs::write(&file, content)?;
        Ok(std::process::Command::new("grep")
            .args(["-qE", pattern])
            .arg(&file)
            .status()?
            .success())
    };
    let refusal_matched = matches(refusal)?;
    let escaped_matched = matches(escaped)?;
    let benign_matched = matches(benign)?;
    remove_scratch(&dir)?;

    ensure!(
        refusal_matched,
        "the refusal pattern misses a real refusal event: {pattern}"
    );
    ensure!(
        !escaped_matched,
        "the refusal pattern fires on a window's escaped copy of a refusal: {pattern}"
    );
    ensure!(
        !benign_matched,
        "the refusal pattern fires on a non-refusal stop: {pattern}"
    );
    Ok(())
}

/// No session moves the marker or records a page: a maintenance pass handles no window, and a
/// cycle's runner moves the marker itself once the session has ended. `run-cycle.sh` enforces
/// that rather than trusting the session's instructions or the policy alone. The invariants,
/// read from the script: the marker is read right before a cycle's session and again after it,
/// the two are compared, and a change fails the job; a pass reads it before its first round and
/// again after each round (`check_pass_marker`); and the runner reads it once more, through one
/// function (`read_marker_window`), before its first session and after it moves the marker, to
/// check the windows after the marker and those it passed. Then a pass is run (`passes.rs`'s
/// rig), whose first chunk's stand-in records a page stamped with that chunk's own session: the
/// pass fails, in one line, and no chunk starts after that round.
#[test]
fn the_maintenance_pass_fails_if_it_moved_the_marker() -> Result<()> {
    let script = runner_code()?
        .replace(&script_function("run_thread_round")?, "")
        .replace(&script_function("run_cross_thread")?, "");
    let code: Vec<&str> = script
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .collect();
    let count = |needle: &str| code.iter().filter(|line| line.contains(needle)).count();

    ensure!(
        count("=\"$(ctx marker show --json)\"") == 4,
        "run-cycle.sh must read the marker into a variable before a session, after a cycle's \
         session, after a pass's round and in read_marker_window, and nowhere else"
    );
    ensure!(
        script_function("read_marker_before")?
            .contains("marker_before=\"$(ctx marker show --json)\"")
            && script_function("check_session_marker")?
                .contains("marker_after=\"$(ctx marker show --json)\"")
            && script_function("check_pass_marker")?
                .contains("marker_after=\"$(ctx marker show --json)\"")
            && script_function("read_marker_window")?
                .contains("marker_read=\"$(ctx marker show --json)\""),
        "run-cycle.sh does not capture the marker on each side of a session or round and in \
         read_marker_window"
    );
    let check = script_function("check_session_marker")?;
    let compared = check
        .lines()
        .position(|line| line.contains("\"$marker_now\" != "))
        .context("run-cycle.sh never compares the marker before and after a session")?;
    ensure!(
        check
            .lines()
            .skip(compared)
            .take(8)
            .any(|line| line.contains("status=1")),
        "a session that moved the marker does not fail the job"
    );
    let run_pass = script_function("run_pass")?;
    let rounds: Vec<&str> = run_pass.lines().map(str::trim).collect();
    let waited = rounds
        .iter()
        .position(|line| line.starts_with("wait_sessions"))
        .context("run_pass waits for no round")?;
    ensure!(
        count("read_marker_before") == 4
            && run_pass.matches("read_marker_before").count() == 1
            && rounds.get(waited + 1) == Some(&"check_pass_marker \"after round $pass_round\"")
            && script_function("pass_listed_windows")?.contains("check_session_marker \"$1\"")
            && count("pass_listed_windows \"after the") == 2,
        "the marker is not read before and checked after each of a cycle's two sessions and \
         each of a pass's rounds"
    );

    let rig = crate::pass_fixtures::PassRig::new(
        "pass-own-page",
        "waiting-on",
        &crate::pass_fixtures::separate_records(3),
    )?;
    rig.marker_after(
        "c1",
        &crate::pass_fixtures::recorded_page("agent@example.com (pass-test.c1)"),
    )?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure!(
        !verdict.status.success()
            && verdict.lines_saying("moved the marker").len() == 1
            && verdict.starts == ["pass-test.c1", "pass-test.c2"],
        "a pass whose chunk recorded a page went on or did not say so once ({}, {:?}): {}{}",
        verdict.status,
        verdict.starts,
        verdict.stdout,
        verdict.stderr
    );
    Ok(())
}

/// A cycle told a window cap passes it to its own `ctx pending`, so the runner's read is the
/// size the session's will be and a long backlog is never read whole. With nothing pending the
/// cycle stops before any session, so this reaches the pending read and no further.
#[test]
fn the_cycle_passes_its_window_cap_to_ctx_pending() -> Result<()> {
    let rig = CycleRig::new("window-cap")?;
    rig.pretend_root()?;
    let calls = rig.nothing_pending()?;
    let output = rig
        .command()?
        .env("CTX_CYCLE_MAX_WINDOWS", "3")
        .output()
        .context("running run-cycle.sh with a window cap")?;
    let recorded = std::fs::read_to_string(&calls).unwrap_or_default();
    rig.remove()?;
    ensure!(
        output.status.success(),
        "a capped cycle with nothing pending did not stop cleanly: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        recorded
            .lines()
            .any(|line| line.starts_with("pending") && line.contains("--limit 3")),
        "the cycle did not pass its cap to ctx pending: {recorded:?}"
    );
    Ok(())
}

/// The runner waits for the server to answer a read quickly before it starts a session, and
/// gives the cycle up when it never does.
///
/// A copy of the server that has just started can hold its tree for minutes while it builds
/// its index. A session started behind one waits in its first command, which omp turns into a
/// background job and print mode then cancels, so the execution writes nothing; waiting here
/// costs seconds and says so, and a server that never answers costs no session at all.
#[test]
fn the_runner_waits_for_the_server_before_it_starts_a_session() -> Result<()> {
    let root = scratch("server-wait")?;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    let path = std::env::var("PATH").context("PATH is not set")?;
    let wait = script_function("wait_for_server")?;
    let run = |ctx: &str, probe: &str, ready: &str| -> Result<std::process::Output> {
        write_executable(&bin.join("ctx"), ctx)?;
        Command::new("sh")
            .arg("-c")
            .arg(format!(
                "set -eu\nSERVER_PROBE_SECONDS={probe}\nSERVER_READY_SECONDS={ready}\n{wait}\nwait_for_server"
            ))
            .env("PATH", format!("{}:{path}", bin.display()))
            .output()
            .context("running the wait for the server")
    };
    // A server that answers, and one that never does: `exec`, so the stand-in is the process
    // the probe's timeout stops, with nothing left holding the read open behind it. The wait
    // reads the clock in whole seconds, once for its deadline and once before each probe, so a
    // 1-second wait can find its deadline passed before its first probe when a second turns over
    // between the two reads; a 2-second wait with 1-second probes always makes its first.
    let answered = run("#!/bin/sh\nprintf '%s\\n' '{\"ok\":true}'\n", "5", "30")?;
    let hung = run("#!/bin/sh\nexec sleep 30\n", "1", "2")?;
    remove_scratch(&root)?;

    ensure!(
        answered.status.success(),
        "the runner did not go on behind a server that answered: {}",
        String::from_utf8_lossy(&answered.stderr)
    );
    ensure!(
        String::from_utf8_lossy(&answered.stdout).contains("the server answered a read"),
        "the runner said nothing about the server it waited for: {}",
        String::from_utf8_lossy(&answered.stdout)
    );
    ensure!(
        !hung.status.success(),
        "the runner went on to a session behind a server that answered no read"
    );
    ensure!(
        String::from_utf8_lossy(&hung.stderr).contains("has not answered a read within 1s"),
        "the runner did not say the server never answered: {}",
        String::from_utf8_lossy(&hung.stderr)
    );
    Ok(())
}

/// The status the runner exits with when the server and its own ctx speak different protocol
/// versions, or the server speaks one older than [`AUTHOR_KIND_SINCE`], which no other end of a
/// cycle exits with.
const PROTOCOL_MISMATCH: i32 = 75;

/// A `ctx` stand-in in `rig.bin` that notes each call in `calls` and answers `ctx protocol` with
/// what `answer` holds and the status `status` holds, and every other read with no windows.
fn protocol_stand_in(
    rig: &CycleRig,
    calls: &std::path::Path,
    answer: &std::path::Path,
    status: &std::path::Path,
) -> Result<()> {
    write_executable(
        &rig.bin.join("ctx"),
        &leased_stand_in(
            &rig.bin,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\n\
                 if [ \"$1\" = protocol ]; then cat '{answer}'; exit \"$(cat '{status}')\"; fi\n\
                 printf '%s\\n' '{{\"ok\":true,\"data\":{{\"windows\":[]}}}}'\n",
                calls = calls.display(),
                answer = answer.display(),
                status = status.display()
            ),
        )?,
    )
}

/// Once the server answers, and before anything else of the cycle, the runner asks `ctx
/// protocol` which protocol version the server speaks and which its own ctx does. A deployment
/// that rolls the server and the runner one after the other has the two disagree in between,
/// and a session started then fails partway through its writes. So on a mismatch the runner
/// runs no other command and starts no session, says so in one line naming both versions, and
/// exits [`PROTOCOL_MISMATCH`], so the deployment can tell a stop mid-roll from a failure. Equal
/// versions run the cycle as before, a `ctx protocol` that fails stops the cycle with its own
/// status, as a failed read does, and an answer that names no number for one of the versions is
/// refused.
#[test]
fn the_runner_starts_no_session_while_the_server_speaks_another_protocol() -> Result<()> {
    let rig = CycleRig::new("protocol-mismatch")?;
    rig.pretend_root()?;
    let calls = rig.root.join("ctx-calls");
    let answer = rig.root.join("protocol-answer");
    let status = rig.root.join("protocol-status");
    protocol_stand_in(&rig, &calls, &answer, &status)?;
    let run = |said: &str, code: u8| -> Result<(std::process::Output, String)> {
        std::fs::write(&answer, format!("{said}\n"))?;
        std::fs::write(&status, format!("{code}\n"))?;
        let output = rig.run()?;
        let called = std::fs::read_to_string(&calls).unwrap_or_default();
        if calls.exists() {
            std::fs::remove_file(&calls)?;
        }
        Ok((output, called))
    };
    let newer = run(&protocol_answer(VERSION, VERSION + 1), 0)?;
    let older = run(&protocol_answer(VERSION + 1, VERSION), 0)?;
    let same = run(&protocol_answer(VERSION, VERSION), 0)?;
    let failed = run("{\"ok\":false}", 2)?;
    let unnamed = run(
        &format!("{{\"version\":1,\"command\":\"protocol\",\"data\":{{\"client\":{VERSION}}}}}"),
        0,
    )?;
    let omp = rig.omp_started();
    rig.remove()?;

    for (what, (output, called), client, server) in [
        ("newer", &newer, VERSION, VERSION + 1),
        ("older", &older, VERSION + 1, VERSION),
    ] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(
            output.status.code() == Some(PROTOCOL_MISMATCH),
            "a {what} server: the runner exited {:?}, not {PROTOCOL_MISMATCH}: {stderr}",
            output.status.code()
        );
        let said: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with("run-cycle:"))
            .collect();
        ensure!(
            said.len() == 1
                && said.iter().all(|line| {
                    line.contains(&format!("speaks protocol {server} "))
                        && line.contains(&format!("speaks protocol {client};"))
                }),
            "a {what} server: the runner did not say once which versions differ: {said:?}"
        );
        ensure!(
            called.lines().any(|line| line == "protocol --json")
                && called
                    .lines()
                    .all(|line| line == "protocol --json" || line.starts_with("marker show")),
            "a {what} server: the runner ran more than the wait and the check: {called:?}"
        );
    }
    ensure!(
        same.0.status.success() && same.1.lines().any(|line| line.starts_with("pending")),
        "equal versions did not run the cycle: {}{:?}",
        String::from_utf8_lossy(&same.0.stderr),
        same.1
    );
    ensure!(
        failed.0.status.code() == Some(2)
            && !failed.1.lines().any(|line| line.starts_with("pending")),
        "a failed ctx protocol did not stop the cycle with its status: {:?} {}",
        failed.0.status.code(),
        String::from_utf8_lossy(&failed.0.stderr)
    );
    ensure!(
        unnamed.0.status.code() == Some(1)
            && String::from_utf8_lossy(&unnamed.0.stderr)
                .contains("did not name both protocol versions")
            && !unnamed.1.lines().any(|line| line.starts_with("pending")),
        "an answer naming no server version did not stop the cycle: {:?} {}",
        unnamed.0.status.code(),
        String::from_utf8_lossy(&unnamed.0.stderr)
    );
    ensure!(!omp, "a session started");
    Ok(())
}

/// The ingest skills read an answer's entry without `author_kind` as neither an agent's nor a
/// bot's, which a server older than [`AUTHOR_KIND_SINCE`] does not make true: its answers name
/// no kind at all. So against such a server the runner starts no session, whatever its own ctx
/// speaks, a server rolled back alone or one older than the version header (protocol 0) among
/// them: it says so in one line naming the server's version and exits [`PROTOCOL_MISMATCH`],
/// and the windows wait for the next cycle. A server of that protocol runs the cycle.
#[test]
fn the_runner_starts_no_session_against_a_server_older_than_author_kind() -> Result<()> {
    let rig = CycleRig::new("protocol-author-kind")?;
    rig.pretend_root()?;
    let calls = rig.root.join("ctx-calls");
    let answer = rig.root.join("protocol-answer");
    let status = rig.root.join("protocol-status");
    protocol_stand_in(&rig, &calls, &answer, &status)?;
    std::fs::write(&status, "0\n")?;
    let run = |client: u32, server: u32| -> Result<(std::process::Output, String)> {
        std::fs::write(&answer, format!("{}\n", protocol_answer(client, server)))?;
        let output = rig.run()?;
        let called = std::fs::read_to_string(&calls).unwrap_or_default();
        if calls.exists() {
            std::fs::remove_file(&calls)?;
        }
        Ok((output, called))
    };
    let older = AUTHOR_KIND_SINCE - 1;
    let refused = [
        (AUTHOR_KIND_SINCE, older, run(AUTHOR_KIND_SINCE, older)?),
        (older, older, run(older, older)?),
        (AUTHOR_KIND_SINCE, 0, run(AUTHOR_KIND_SINCE, 0)?),
    ];
    let served = run(AUTHOR_KIND_SINCE, AUTHOR_KIND_SINCE)?;
    let omp = rig.omp_started();
    rig.remove()?;

    for (client, server, (output, called)) in &refused {
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(
            output.status.code() == Some(PROTOCOL_MISMATCH),
            "client {client}, server {server}: the runner exited {:?}, not {PROTOCOL_MISMATCH}: {stderr}",
            output.status.code()
        );
        let said: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with("run-cycle:"))
            .collect();
        ensure!(
            said.len() == 1
                && said.iter().all(|line| {
                    line.contains(&format!("speaks protocol {server},"))
                        && line.contains(&format!("older than {AUTHOR_KIND_SINCE}"))
                        && line.contains("author_kind")
                }),
            "client {client}, server {server}: the runner did not say once that the server is \
             too old for author_kind: {said:?}"
        );
        ensure!(
            !called.lines().any(|line| line.starts_with("pending")),
            "client {client}, server {server}: the runner read pending: {called:?}"
        );
    }
    ensure!(
        served.0.status.success() && served.1.lines().any(|line| line.starts_with("pending")),
        "a server of protocol {AUTHOR_KIND_SINCE} did not run the cycle: {}{:?}",
        String::from_utf8_lossy(&served.0.stderr),
        served.1
    );
    ensure!(!omp, "a session started");
    Ok(())
}

/// The cap is optional and a positive whole number of windows: anything else is refused before
/// anything is prepared for a session, the way a missing variable is.
#[test]
fn the_runner_refuses_a_window_cap_that_is_not_a_positive_number() -> Result<()> {
    let rig = CycleRig::new("window-cap-bad")?;
    rig.pretend_root()?;
    rig.nothing_pending()?;
    let mut result = Ok(());
    for value in ["0", "00", "000", "08", "-1", "3.5", "lots", "3 4"] {
        let output = rig
            .command()?
            .env("CTX_CYCLE_MAX_WINDOWS", value)
            .output()
            .context("running run-cycle.sh with a bad window cap")?;
        result = assert_refused(&rig, &output, "CTX_CYCLE_MAX_WINDOWS")
            .with_context(|| format!("CTX_CYCLE_MAX_WINDOWS={value:?}"));
        if result.is_err() {
            break;
        }
    }
    rig.remove()?;
    result
}

/// The job's timeout is optional and a positive whole number of seconds: anything else is refused
/// before anything is prepared for a session, as a bad window cap is. Its control: the same rig
/// with a valid timeout gets past the check.
#[test]
fn the_runner_refuses_a_job_timeout_that_is_not_a_positive_number() -> Result<()> {
    let rig = CycleRig::new("job-timeout-bad")?;
    rig.pretend_root()?;
    rig.nothing_pending()?;
    let mut result = Ok(());
    for value in ["0", "00", "060", "-1", "3.5", "an hour"] {
        let output = rig
            .command()?
            .env("CTX_JOB_TIMEOUT_SECONDS", value)
            .output()
            .context("running run-cycle.sh with a bad job timeout")?;
        result = assert_refused(&rig, &output, "CTX_JOB_TIMEOUT_SECONDS")
            .with_context(|| format!("CTX_JOB_TIMEOUT_SECONDS={value:?}"));
        if result.is_err() {
            break;
        }
    }
    if result.is_ok() {
        let output = rig
            .command()?
            .env("CTX_JOB_TIMEOUT_SECONDS", "3600")
            .output()
            .context("running run-cycle.sh with a job timeout")?;
        result = if String::from_utf8_lossy(&output.stderr).contains("CTX_JOB_TIMEOUT_SECONDS") {
            Err(anyhow::anyhow!(
                "control: a valid job timeout was refused: {}",
                String::from_utf8_lossy(&output.stderr)
            ))
        } else {
            Ok(())
        };
    }
    rig.remove()?;
    result
}

/// The runner's library is code the runner runs as root, so `run-cycle.sh` refuses to start
/// unless the directory `lib` beside the path it was started by holds every file
/// `RUNNER_LIBRARY` names, each a file of its own, closed to the session's user as
/// `CTX_RUNNER_ROOT` is, in a directory named with no symbolic link. The rig's installed copy,
/// with its library, gets past the check to the next one.
#[test]
fn the_runner_refuses_a_missing_or_open_library() -> Result<()> {
    let rig = CycleRig::new("lib-check")?;
    rig.pretend_root()?;
    let script = runner("run-cycle.sh")?;
    let set_mode = |path: &std::path::Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    };
    let first = runner_library()?
        .into_iter()
        .next()
        .context("RUNNER_LIBRARY names no file")?;
    let bare = rig.root.join("bare");
    std::fs::create_dir(&bare)?;
    write_executable(&bare.join("run-cycle.sh"), &script)?;
    let missing = rig.command_for(&bare.join("run-cycle.sh"))?.output()?;
    let partial = rig.root.join("partial");
    install_runner(&partial, &script)?;
    set_mode(&partial.join("lib"), 0o755)?;
    std::fs::remove_file(partial.join("lib").join(&first))?;
    set_mode(&partial.join("lib"), 0o555)?;
    let incomplete = rig.command_for(&partial.join("run-cycle.sh"))?.output()?;
    let linked = rig.root.join("linked");
    std::fs::create_dir(&linked)?;
    write_executable(&linked.join("run-cycle.sh"), &script)?;
    std::os::unix::fs::symlink(rig.root.join("entry/lib"), linked.join("lib"))?;
    let through_link = rig.command_for(&linked.join("run-cycle.sh"))?.output()?;
    let open = rig.root.join("open");
    install_runner(&open, &script)?;
    set_mode(&open.join("lib").join(&first), 0o664)?;
    let writable = rig.command_for(&open.join("run-cycle.sh"))?.output()?;
    let control = rig.run()?;
    let result = assert_refused(&rig, &missing, "must have its library beside it")
        .context("no library beside the runner")
        .and_then(|()| {
            assert_refused(&rig, &incomplete, &format!("must hold {first} as a file"))
                .context("a library without one of its files")
        })
        .and_then(|()| {
            assert_refused(&rig, &through_link, "with no symbolic link")
                .context("a library through a symbolic link")
        })
        .and_then(|()| {
            assert_refused(&rig, &writable, "on the way to the runner library")
                .context("a library file the group can rewrite")
        })
        .and_then(|()| {
            let stderr = String::from_utf8_lossy(&control.stderr);
            ensure!(
                !stderr.contains("its library beside it")
                    && !stderr.contains("the runner library")
                    && stderr.contains("can write"),
                "the installed runner did not get past the library check to the share's: {stderr}"
            );
            Ok(())
        });
    rig.remove()?;
    result
}

/// `RUNNER_LIBRARY`, the list the runner checks before it sources its library and the image
/// installs, names every file of `runner/lib` and nothing else, so no library file ships
/// unchecked or is left out of the image.
#[test]
fn the_runner_library_names_every_file_of_runner_lib() -> Result<()> {
    let mut files = std::fs::read_dir(runner_lib())?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>>>()?;
    files.sort();
    let mut named = runner_library()?;
    named.sort();
    ensure!(
        !named.is_empty() && named == files,
        "RUNNER_LIBRARY names {named:?}, and runner/lib holds {files:?}"
    );
    Ok(())
}
/// The execution's name is `CTX_EXECUTION`, which any platform can set, or, when that is unset
/// or empty, `CLOUD_RUN_EXECUTION`, which Cloud Run sets. It is the session every request names
/// (`CTX_SESSION`) and the transcript directory's name. With neither, no session runs.
///
/// The share is left open to the session's user, so each run stops at that check, after it has
/// read the server and made its transcript directory, and before anything is prepared for a
/// session.
#[test]
fn the_cycle_takes_its_execution_name_from_ctx_execution_else_cloud_run() -> Result<()> {
    let rig = CycleRig::new("execution-name")?;
    rig.pretend_root()?;
    let calls = rig.record_sessions()?;
    let sessions = rig.data.join("agent-sessions");
    let run =
        |own: Option<&str>, cloud_run: Option<&str>| -> Result<(std::process::Output, String)> {
            let output = rig
                .command()?
                .env_remove("CTX_EXECUTION")
                .envs(own.map(|name| ("CTX_EXECUTION", name)))
                .envs(cloud_run.map(|name| ("CLOUD_RUN_EXECUTION", name)))
                .output()
                .context("running run-cycle.sh")?;
            let named = std::fs::read_to_string(&calls).unwrap_or_default();
            if calls.exists() {
                std::fs::remove_file(&calls)?;
            }
            Ok((output, named))
        };
    // The longest name whose later attempt's longest session name, `<name>.a99.r99v999`, still
    // fits a session id, and one of every kind of character a name may hold, are taken as they are.
    let longest = "a".repeat(116);
    let cases = [
        (Some("cycle-own"), Some("cycle-cloud-run"), "cycle-own"),
        (None, Some("cycle-fallback"), "cycle-fallback"),
        (Some(""), Some("cycle-empty-own"), "cycle-empty-own"),
        (Some("Ab_c-9"), None, "Ab_c-9"),
        (Some(longest.as_str()), None, longest.as_str()),
    ];
    let mut result = Ok(());
    for (own, cloud_run, expected) in cases {
        let (output, named) = run(own, cloud_run)?;
        let checked = (|| -> Result<()> {
            assert_refused(&rig, &output, "can write")?;
            ensure!(
                !named.is_empty() && named.lines().all(|session| session == expected),
                "the cycle's requests named {named:?}, not {expected:?}"
            );
            ensure!(
                sessions.join(expected).is_dir(),
                "the cycle made no transcript directory named {expected:?}"
            );
            Ok(())
        })()
        .with_context(|| format!("CTX_EXECUTION={own:?} CLOUD_RUN_EXECUTION={cloud_run:?}"));
        result = result.and(checked);
    }
    let (neither, named) = run(None, None)?;
    result = result.and_then(|()| {
        assert_refused(&rig, &neither, "CTX_EXECUTION")?;
        ensure!(
            named.is_empty(),
            "the cycle called ctx with no execution name: {named:?}"
        );
        Ok(())
    });
    let overridden = sessions.join("cycle-cloud-run").exists();
    rig.remove()?;
    result?;
    ensure!(
        !overridden,
        "CLOUD_RUN_EXECUTION named a transcript although CTX_EXECUTION was set"
    );
    Ok(())
}

/// Cloud Run runs a failed execution's task again under the same execution name, as attempt 1, 2,
/// … (`CLOUD_RUN_TASK_ATTEMPT`). Each attempt names its sessions, its transcripts and its
/// requests apart from every other: the first attempt (0, or unset) with the execution's name, a
/// later one N with `<execution>.a<N>`, which no other execution's name can be, since a name holds
/// no `.`. An attempt that is not a whole number up to 99, written plainly, is refused.
#[test]
fn each_task_attempt_names_its_sessions_apart() -> Result<()> {
    let rig = CycleRig::new("execution-attempt")?;
    rig.pretend_root()?;
    let calls = rig.record_sessions()?;
    let sessions = rig.data.join("agent-sessions");
    let longest = "a".repeat(116);
    let longest_later = format!("{longest}.a99");
    let mut result = Ok(());
    for (name, attempt, expected) in [
        ("cycle-1", None, "cycle-1"),
        ("cycle-1", Some(""), "cycle-1"),
        ("cycle-1", Some("0"), "cycle-1"),
        ("cycle-1", Some("3"), "cycle-1.a3"),
        (longest.as_str(), Some("99"), longest_later.as_str()),
    ] {
        let output = rig
            .command()?
            .env("CTX_EXECUTION", name)
            .envs(attempt.map(|attempt| ("CLOUD_RUN_TASK_ATTEMPT", attempt)))
            .output()
            .context("running run-cycle.sh")?;
        let named = std::fs::read_to_string(&calls).unwrap_or_default();
        if calls.exists() {
            std::fs::remove_file(&calls)?;
        }
        let checked = (|| -> Result<()> {
            assert_refused(&rig, &output, "can write")?;
            ensure!(
                !named.is_empty() && named.lines().all(|session| session == expected),
                "the cycle's requests named {named:?}, not {expected:?}"
            );
            ensure!(
                sessions.join(expected).is_dir(),
                "the cycle made no transcript directory named {expected:?}"
            );
            Ok(())
        })()
        .with_context(|| format!("CTX_EXECUTION={name:?} CLOUD_RUN_TASK_ATTEMPT={attempt:?}"));
        result = result.and(checked);
    }
    for attempt in ["x", "-1", "100", "01", "1 ", "2.0"] {
        let output = rig
            .command()?
            .env("CLOUD_RUN_TASK_ATTEMPT", attempt)
            .output()
            .context("running run-cycle.sh with a bad attempt")?;
        let named = std::fs::read_to_string(&calls).unwrap_or_default();
        result = result.and_then(|()| {
            assert_refused(&rig, &output, "CLOUD_RUN_TASK_ATTEMPT")?;
            ensure!(
                named.is_empty(),
                "a refused attempt still called ctx: {named:?}"
            );
            Ok(())
        });
    }
    rig.remove()?;
    result
}

/// The execution's name is a directory root makes and gives away on the share, and the session
/// every request names, so it is one plain name: letters, digits, `_` and `-`, starting with a
/// letter or digit, short enough that a later attempt's longest session name, `.a99.r99v999`
/// after it, still fits the 128 characters a session id may hold. The runner keeps
/// `<name>.events.json` and `<name>.context.json` beside that directory and gives a retry
/// `<name>-retry`, so a name holds no `.` and does not end in `-retry`: it would be another
/// execution's file or retry. Anything else is refused before anything is touched, in one line,
/// whatever the name holds.
#[test]
fn the_cycle_refuses_an_execution_name_that_is_not_one_plain_name() -> Result<()> {
    let rig = CycleRig::new("execution-name-bad")?;
    rig.pretend_root()?;
    let calls = rig.nothing_pending()?;
    let long = "a".repeat(117);
    let mut result = Ok(());
    for name in [
        "../escape",
        "a/b",
        "two words",
        ".hidden",
        "-flag",
        "line\nbreak",
        "cycle-1.events.json",
        "cycle-1.context.json",
        "cycle-1-retry",
        long.as_str(),
    ] {
        for variable in ["CTX_EXECUTION", "CLOUD_RUN_EXECUTION"] {
            let output = rig
                .command()?
                .env_remove("CTX_EXECUTION")
                .env(variable, name)
                .output()
                .context("running run-cycle.sh with a bad execution name")?;
            let stderr = String::from_utf8_lossy(&output.stderr);
            result = result.and_then(|()| {
                assert_refused(&rig, &output, "CTX_EXECUTION")
                    .and_then(|()| {
                        ensure!(
                            stderr.lines().count() == 1,
                            "the refusal is not one line: {stderr:?}"
                        );
                        Ok(())
                    })
                    .with_context(|| format!("{variable}={name:?}"))
            });
        }
    }
    let called = std::fs::read_to_string(&calls).unwrap_or_default();
    rig.remove()?;
    result?;
    ensure!(
        called.is_empty(),
        "a refused name still called ctx: {called:?}"
    );
    Ok(())
}

#[test]
fn the_cycle_refuses_a_session_user_that_can_rewrite_omps_configuration() -> Result<()> {
    let rig = CycleRig::new("config-writable")?;
    rig.pretend_root()?;
    rig.lock_share()?;
    std::fs::write(rig.home().join(".omp/agent/config.yml"), "{}\n")?;
    let output = rig.run()?;
    let result = assert_refused(&rig, &output, "can rewrite");
    rig.remove()?;
    result
}

/// omp discovers custom tools (`~/.omp/agent/tools`) and MCP servers (`~/.omp/agent/mcp.json`)
/// beside its configuration, so a session's user that can add a file there can name a program
/// omp starts, even when it cannot rewrite `config.yml`.
#[test]
fn the_cycle_refuses_a_session_user_that_can_add_files_beside_omps_configuration() -> Result<()> {
    let rig = CycleRig::new("config-replaceable")?;
    rig.pretend_root()?;
    rig.lock_share()?;
    let path = rig.home().join(".omp/agent/config.yml");
    std::fs::write(&path, "{}\n")?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))?;
    let output = rig.run()?;
    let agent = rig.home().join(".omp/agent");
    let result = assert_refused(&rig, &output, &format!("{} ", agent.display()))
        .and_then(|()| assert_refused(&rig, &output, "can write"));
    rig.remove()?;
    result
}

/// omp discovers custom tools (`.omp/tools`) and MCP servers (`.mcp.json`) in its working
/// directory too.
#[test]
fn the_cycle_refuses_a_session_user_that_can_write_its_working_directory() -> Result<()> {
    let rig = CycleRig::new("workspace-writable")?;
    rig.pretend_root()?;
    rig.lock_share()?;
    rig.lock_home()?;
    std::fs::set_permissions(rig.workspace(), std::fs::Permissions::from_mode(0o755))?;
    rig.lock_xdg()?;
    let output = rig.run()?;
    let result = assert_refused(
        &rig,
        &output,
        &format!("can write {} where omp", rig.workspace().display()),
    );
    rig.remove()?;
    result
}

/// omp loads tools from `node_modules` in its plugin directory, which lives in its run-time data
/// directory, the one place the session's user may add files.
#[test]
fn the_cycle_refuses_a_session_user_that_can_write_omps_plugin_directory() -> Result<()> {
    let rig = CycleRig::new("plugins-writable")?;
    rig.pretend_root()?;
    rig.lock_share()?;
    rig.lock_home()?;
    rig.lock_xdg()?;
    let plugins = rig.xdg("data").join("omp/plugins");
    std::fs::set_permissions(&plugins, std::fs::Permissions::from_mode(0o755))?;
    let output = rig.run()?;
    let result = assert_refused(
        &rig,
        &output,
        &format!("can write {} from which omp loads code", plugins.display()),
    );
    rig.remove()?;
    result
}

/// Without the XDG directories omp keeps what it writes in HOME, which is closed to the
/// session, so the session would fail; and a missing directory there is one the session's user
/// could make its own.
#[test]
fn the_cycle_refuses_to_start_without_omps_run_time_directories() -> Result<()> {
    let rig = CycleRig::new("xdg-missing")?;
    rig.pretend_root()?;
    rig.lock_share()?;
    rig.lock_home()?;
    let output = rig
        .command()?
        .env_remove("XDG_STATE_HOME")
        .output()
        .context("running run-cycle.sh")?;
    let unset = assert_refused(&rig, &output, "XDG_STATE_HOME");
    let natives = rig.xdg("data").join("omp/natives");
    std::fs::remove_dir(&natives)?;
    let output = rig.run()?;
    let missing = assert_refused(&rig, &output, &format!("{} is missing", natives.display()));
    rig.remove()?;
    unset.and(missing)
}

/// omp loads its native module from the directory `PI_NATIVES_DIR` names, and with it unset the
/// pinned omp would use `$XDG_CACHE_HOME/omp/natives`, which no check of the runner closes; a
/// handoff in `__PI_NATIVES_DIR_HANDOFF` that omp accepts would win over both
/// (`packages/natives/native/natives-dir.js`, `getNativesDir`). So the session's omp gets
/// `$XDG_DATA_HOME/omp/natives`, the directory the runner checks, and no handoff, whatever the
/// job's environment names.
#[test]
fn the_session_loads_omps_native_module_from_the_directory_the_cycle_checks() -> Result<()> {
    let rig = CycleRig::new("natives-dir")?;
    rig.pretend_root()?;
    let seen = rig.root.join("natives-dir-seen");
    let output = rig.run_through_the_session_with(
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"data\":{\"windows\":[{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}]}}'\n",
        &format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"${{PI_NATIVES_DIR-unset}}\" \"${{__PI_NATIVES_DIR_HANDOFF-unset}}\" >> '{}'\n",
            seen.display()
        ),
        &[
            ("PI_NATIVES_DIR", "/elsewhere/natives"),
            ("__PI_NATIVES_DIR_HANDOFF", "forged"),
        ],
    )?;
    let recorded = std::fs::read_to_string(&seen).unwrap_or_default();
    let want = format!("{} unset", rig.xdg("data").join("omp/natives").display());
    rig.remove()?;
    ensure!(
        !recorded.is_empty() && recorded.lines().all(|line| line == want),
        "the session's omp was not given the checked PI_NATIVES_DIR and no handoff: \
         {recorded:?}, want {want:?}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// `CTX_SESSION_CLOCK_FILE` sets the read tool's clock, for tests only (`runner/ctx-record.ts`):
/// a job whose environment names it must not move a session's clock, so the runner unsets it and
/// the session's omp never sees it. Its control: the same run gives the session the variables the
/// runner does set, such as its end time.
#[test]
fn a_test_clock_in_the_jobs_environment_does_not_reach_the_session() -> Result<()> {
    let rig = CycleRig::new("clock-file-unset")?;
    rig.pretend_root()?;
    let seen = rig.root.join("clock-file-seen");
    let output = rig.run_through_the_session_with(
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"data\":{\"windows\":[{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}]}}'\n",
        &format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"${{CTX_SESSION_CLOCK_FILE-unset}}\" \"${{CTX_SESSION_ENDS_AT-unset}}\" >> '{}'\n",
            seen.display()
        ),
        &[("CTX_SESSION_CLOCK_FILE", "/elsewhere/clock")],
    )?;
    let recorded = std::fs::read_to_string(&seen).unwrap_or_default();
    rig.remove()?;
    ensure!(
        !recorded.is_empty()
            && recorded.lines().all(|line| {
                line.strip_prefix("unset ")
                    .is_some_and(|ends_at| ends_at.parse::<u64>().is_ok())
            }),
        "the session's omp saw the job's test clock, or no end time: {recorded:?}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// omp sources `~/.bashrc` when it builds its shell snapshot, so a startup file the session's
/// user can rewrite is a program it can name.
#[test]
fn the_cycle_refuses_a_session_user_that_can_rewrite_a_shell_startup_file() -> Result<()> {
    let rig = CycleRig::new("bashrc-writable")?;
    rig.pretend_root()?;
    rig.lock_share()?;
    let bashrc = rig.home().join(".bashrc");
    std::fs::set_permissions(&bashrc, std::fs::Permissions::from_mode(0o644))?;
    let output = rig.run()?;
    let result = assert_refused(&rig, &output, &format!("can rewrite {}", bashrc.display()));
    rig.remove()?;
    result
}

/// A startup file that is missing is one the session's user could write itself, were the home
/// directory ever open to it.
#[test]
fn the_cycle_refuses_a_home_without_its_shell_startup_files() -> Result<()> {
    let rig = CycleRig::new("profile-missing")?;
    rig.pretend_root()?;
    rig.lock_share()?;
    for file in [".profile", ".bash_profile"] {
        let profile = rig.home().join(file);
        std::fs::remove_file(&profile)?;
        let output = rig.run()?;
        let result = assert_refused(&rig, &output, &format!("{} is missing", profile.display()));
        if result.is_err() {
            rig.remove()?;
            return result;
        }
        std::fs::write(&profile, "")?;
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o444))?;
    }
    rig.remove()
}

/// A cycle with no pending window has nothing to do and exits 0 before any session. A
/// maintenance pass works over the whole tree, not over windows: it does not ask what is
/// pending and goes on to the same checks a cycle's session must pass, here the first one,
/// which refuses a share the session's user can write.
#[test]
fn a_maintenance_pass_runs_whether_or_not_a_window_is_pending() -> Result<()> {
    let rig = CycleRig::new("maintain-nothing-pending")?;
    rig.pretend_root()?;
    let calls = rig.nothing_pending()?;
    let cycle = rig.run()?;
    let cycle_calls = std::fs::read_to_string(&calls).unwrap_or_default();
    std::fs::remove_file(&calls)?;
    let pass = rig
        .command()?
        .args(["maintain", "waiting-on"])
        .output()
        .context("running run-cycle.sh maintain waiting-on")?;
    let pass_calls = std::fs::read_to_string(&calls).unwrap_or_default();
    let pass_refusal = assert_refused(&rig, &pass, "can write");
    rig.remove()?;

    let cycle_out = String::from_utf8_lossy(&cycle.stdout);
    ensure!(
        cycle.status.success() && cycle_out.contains("no pending windows"),
        "a cycle with nothing pending did not stop at once: {cycle_out}{}",
        String::from_utf8_lossy(&cycle.stderr)
    );
    ensure!(
        cycle_calls.lines().any(|line| line.starts_with("pending")),
        "the cycle did not ask what is pending: {cycle_calls:?}"
    );
    ensure!(
        cycle_calls
            .lines()
            .next()
            .is_some_and(|line| line.starts_with("marker show")),
        "the cycle asked the server for something before it waited for the server to answer a \
         read: {cycle_calls:?}"
    );
    pass_refusal?;
    ensure!(
        pass_calls
            .lines()
            .all(|line| line.starts_with("marker show")),
        "the maintenance pass ran ctx for something other than the wait for the server before \
         its session: {pass_calls:?}"
    );
    Ok(())
}

/// A maintenance pass is named, and only a pass the runner knows runs: an argument never
/// names a file. Anything else is refused before anything is prepared for a session.
#[test]
fn the_runner_refuses_a_maintenance_pass_it_does_not_know() -> Result<()> {
    let rig = CycleRig::new("maintain-unknown")?;
    rig.pretend_root()?;
    let mut result = Ok(());
    for (arguments, reason) in [
        (&["maintain", "nonesuch"][..], "no maintenance pass named"),
        (
            &["maintain", "../../etc/passwd"][..],
            "no maintenance pass named",
        ),
        (&["maintain", ""][..], "no maintenance pass named"),
        (
            &["maintain", "waiting-on waiting-on"][..],
            "no maintenance pass named",
        ),
        (&["maintain"][..], "usage"),
        (&["maintain", "waiting-on", "again"][..], "usage"),
        (&["waiting-on"][..], "usage"),
    ] {
        let output = rig
            .command()?
            .args(arguments)
            .output()
            .context("running run-cycle.sh")?;
        result = assert_refused(&rig, &output, reason)
            .with_context(|| format!("run-cycle.sh {arguments:?}"));
        if result.is_err() {
            break;
        }
    }
    rig.remove()?;
    result
}

/// Runs `run-cycle.sh`'s `prepare_context` on a pending answer naming window `w1`, with `ctx`
/// answering as `ctx_script` and the session user's `test` answering `agent_test`, in a scratch
/// share. Answers the run, the prompt sentence it set, and the file it wrote.
fn run_prepare_context(
    label: &str,
    ctx_script: &str,
    agent_test: &str,
    lock_sessions: bool,
) -> Result<(std::process::Output, String, Option<String>)> {
    run_prepare_context_for(label, &["w1"], ctx_script, agent_test, lock_sessions, false)
}

/// [`run_prepare_context`] for a pending answer naming `windows`. With `retry`, the same shell
/// prepares the context again for a retry's file, as the runner does before a fresh session, and
/// the file answered is the retry's. `date +%s` answers what `clock` beside the `ctx` stand-in
/// holds, 1000 until the stand-in moves it, and each `timeout` writes its first two arguments to
/// the run's standard error as `test: timeout <a> <b>` (through descriptor 3, past the runner's
/// `2>/dev/null`) before it runs the real one. A termination signal to the run (the stand-in finds
/// its process in `RUNNER_PID`) sets `run_terminated`, as the trap `start_session` installs does.
fn run_prepare_context_for(
    label: &str,
    windows: &[&str],
    ctx_script: &str,
    agent_test: &str,
    lock_sessions: bool,
    retry: bool,
) -> Result<(std::process::Output, String, Option<String>)> {
    let root = scratch(label)?;
    let bin = root.join("bin");
    let sessions = root.join("data/agent-sessions");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(&sessions)?;
    write_executable(&bin.join("ctx"), ctx_script)?;
    write_executable(&bin.join("chown"), "#!/bin/sh\nexit 0\n")?;
    std::fs::write(bin.join("clock"), "1000\n")?;
    if lock_sessions {
        std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o555))?;
    }
    let pending = serde_json::json!({
        "ok": true,
        "data": { "windows": windows.iter().map(|w| serde_json::json!({ "window": w })).collect::<Vec<_>>() },
    })
    .to_string();
    let again = if retry {
        "context_file=\"$CTX_DATA_DIR/agent-sessions/$execution-retry.context.json\"\n\
         prepare_context \"$pending\"\n"
    } else {
        ""
    };
    let path = std::env::var("PATH").context("PATH is not set")?;
    let script = format!(
        "set -eu\nexec 3>&2\nRUNNER_PID=$$\nexport RUNNER_PID\ntrap 'run_terminated=1' TERM\n\
         CTX_DATA_DIR='{}'\nexecution=ctx-agent-test-1\nAGENT_USER=ctx-agent\n\
         CONTEXT_BYTES=49152\nCONTEXT_SECONDS=60\nCONTEXT_SUBJECTS=30\n\
         CONTEXT_CYCLE_SECONDS=520\ncontext_seconds_left=520\n\
         context_file=\"$CTX_DATA_DIR/agent-sessions/$execution.context.json\"\n\
         date() {{ if [ \"$*\" = +%s ]; then cat '{}'; else command date \"$@\"; fi; }}\n\
         timeout() {{ echo \"test: timeout $1 $2\" >&3; command timeout \"$@\"; }}\n\
         as_agent_user() {{ {agent_test}; }}\n{}\n{}\n{}\n{}\n\
         pending='{pending}'\n\
         prepare_context \"$pending\"\n{again}printf '%s' \"$context_prompt\"\n",
        root.join("data").display(),
        bin.join("clock").display(),
        script_function("refuse")?,
        script_function("bound_context")?,
        script_function("write_context")?,
        script_function("prepare_context")?,
    );
    let output = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .context("running prepare_context")?;
    let file = if retry {
        "ctx-agent-test-1-retry.context.json"
    } else {
        "ctx-agent-test-1.context.json"
    };
    let written = std::fs::read_to_string(sessions.join(file)).ok();
    let prompt = String::from_utf8_lossy(&output.stdout).into_owned();
    remove_scratch(&root)?;
    Ok((output, prompt, written))
}

/// The runner reads each pending window's context with `ctx context` and writes it to a file
/// beside the session directories, which the prompt then names as quoted material.
#[test]
fn the_runner_writes_each_windows_context_for_the_session() -> Result<()> {
    let (output, prompt, written) = run_prepare_context(
        "context-written",
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"data\":{\"window\":\"w1\",\"subjects\":[\"K-1\"],\"items\":[{\"ref\":\"K-1\",\"title\":\"t\",\"status\":\"done\",\"links\":[]}]}}'\n",
        "return 1",
        false,
    )?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let written: serde_json::Value =
        serde_json::from_str(&written.context("no context file was written")?)?;
    ensure!(
        written.pointer("/windows/0/items/0/ref") == Some(&serde_json::json!("K-1")),
        "the file does not hold the window's items: {written}"
    );
    ensure!(
        prompt.contains("ctx-agent-test-1.context.json") && prompt.contains("quoted material"),
        "the prompt does not name the context file as quoted material: {prompt}"
    );
    Ok(())
}

/// A context file the session's user could rewrite would let one session feed the next what to
/// believe, so the runner refuses to start a session beside one.
#[test]
fn the_runner_refuses_a_context_file_the_session_can_write() -> Result<()> {
    let (output, _, _) = run_prepare_context(
        "context-writable",
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"data\":{\"window\":\"w1\",\"subjects\":[],\"items\":[]}}'\n",
        "return 0",
        false,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        !output.status.success()
            && stderr.contains("can rewrite")
            && stderr.contains("context.json"),
        "the runner went on beside a context file the session can write: {stderr}"
    );
    Ok(())
}

/// Context is optional: a `ctx context` that fails leaves `unavailable` in the file, and a file
/// that cannot be written leaves the cycle without one. Either way the runner goes on.
#[test]
fn the_runner_goes_on_when_context_fails() -> Result<()> {
    let (failed, prompt, written) =
        run_prepare_context("context-failed", "#!/bin/sh\nexit 7\n", "return 1", false)?;
    ensure!(
        failed.status.success(),
        "a failed context read failed the cycle: {}",
        String::from_utf8_lossy(&failed.stderr)
    );
    let written: serde_json::Value =
        serde_json::from_str(&written.context("no context file was written")?)?;
    ensure!(
        written
            .pointer("/windows/0/unavailable")
            .and_then(serde_json::Value::as_str)
            .is_some(),
        "a failed read did not mark the window unavailable: {written}"
    );
    ensure!(
        !prompt.is_empty(),
        "the prompt does not name the context file"
    );

    let (unwritable, prompt, written) = run_prepare_context(
        "context-unwritable",
        "#!/bin/sh\nexit 7\n",
        "return 1",
        true,
    )?;
    ensure!(
        unwritable.status.success(),
        "a context file that could not be written failed the cycle: {}",
        String::from_utf8_lossy(&unwritable.stderr)
    );
    ensure!(written.is_none() && prompt.is_empty(), "prompt {prompt:?}");
    ensure!(
        String::from_utf8_lossy(&unwritable.stderr).contains("goes on without context"),
        "the runner did not say it went on without context"
    );
    Ok(())
}

/// A `ctx` stand-in that answers each window's context read as `ctx context` does for a window
/// naming as many subjects as `named` gives it (the arms of a `case` on `$window`, which may also
/// move `$clock` on, as a read that takes that long, or answer otherwise and exit): at most
/// `--max-subjects` of them, with one item, and its own arguments as `asked`, so the file shows
/// what each read was asked.
fn context_stand_in(named: &str) -> String {
    format!(
        r#"#!/bin/sh
window="$3" max="$5" asked="$*" clock="$(dirname "$0")/clock"
case "$window" in {named} esac
[ "$named" -le "$max" ] || named="$max"
jq -nc --arg window "$window" --arg asked "$asked" --argjson n "$named" \
	'{{ok: true, data: {{window: $window, asked: $asked, subjects: [range($n) | "K-\(. + 1)"], items: [{{ref: "K-1", title: "t", status: "done", links: []}}]}}}}'
"#
    )
}

/// The arm of [`context_stand_in`] for a window naming `named` subjects whose read takes 61
/// seconds, past its 60.
fn slow_read(named: usize) -> String {
    format!("named={named}; echo $(($(cat \"$clock\") + 61)) >\"$clock\"")
}

/// One window's entry in a context file.
#[derive(Debug)]
struct ContextWindow {
    window: String,
    subjects: usize,
    items: usize,
    unavailable: Option<String>,
    /// The arguments its read was given, as [`context_stand_in`] answers them.
    asked: String,
}

/// Each window of the context file, in order, once it is checked to be one line of compact JSON.
fn context_windows(written: Option<String>) -> Result<Vec<ContextWindow>> {
    let written = written.context("no context file was written")?;
    ensure!(
        written.trim_end().lines().count() == 1,
        "the context file is not one line of compact JSON: {written}"
    );
    let written: serde_json::Value = serde_json::from_str(&written)?;
    let text = |entry: &serde_json::Value, key: &str| {
        entry
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    written
        .get("windows")
        .and_then(serde_json::Value::as_array)
        .with_context(|| format!("the file holds no windows: {written}"))?
        .iter()
        .map(|entry| {
            Ok(ContextWindow {
                window: text(entry, "window")
                    .with_context(|| format!("an entry names no window: {entry}"))?,
                subjects: entry
                    .get("subjects")
                    .and_then(serde_json::Value::as_array)
                    .map_or(0, Vec::len),
                items: entry
                    .get("items")
                    .and_then(serde_json::Value::as_array)
                    .map_or(0, Vec::len),
                unavailable: text(entry, "unavailable"),
                asked: text(entry, "asked").unwrap_or_default(),
            })
        })
        .collect()
}

/// Each window's id, subject count and whether it has context, for comparing a file at once.
fn context_counts(windows: &[ContextWindow]) -> Vec<(&str, usize, bool)> {
    windows
        .iter()
        .map(|w| (w.window.as_str(), w.subjects, w.unavailable.is_none()))
        .collect()
}

/// The read of a window given its whole budget, as the stand-in reports its arguments.
const WHOLE_BUDGET: &str = "--max-subjects 30 --seconds 60";

/// The lines of `stderr` that say a window's budget for context is spent.
fn spent_lines(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|line| line.contains("budget for context is spent"))
        .collect()
}

/// The line that says a window's budget for context is spent, after what its read used.
const SPENT: &str = "; the window's budget for context is spent (30 subjects, 60 s), so any subject past it goes without context";

/// The window's budget is its own, as in the production cycle where the first of three windows
/// used all 30 subjects: every window that needs context is read with the whole budget, under
/// the 65 seconds the runner allows it, and gets its context, and the runner names each window
/// and what its read used.
#[test]
fn the_runner_reads_every_windows_context_with_a_budget_of_its_own() -> Result<()> {
    let (output, _, written) = run_prepare_context_for(
        "context-each-window",
        &["w1", "w2", "w3"],
        &context_stand_in("*) named=30 ;;"),
        "return 1",
        false,
        false,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{stderr}");
    let windows = context_windows(written)?;
    ensure!(
        context_counts(&windows) == [("w1", 30, true), ("w2", 30, true), ("w3", 30, true)],
        "the windows did not each get their context: {windows:?}; stderr: {stderr}"
    );
    ensure!(
        windows.iter().all(|w| w.asked.ends_with(WHOLE_BUDGET)),
        "a window was not read with the whole budget: {windows:?}"
    );
    ensure!(
        stderr.matches("test: timeout --foreground 65\n").count() == 3,
        "each read did not run under the runner's 65 seconds: {stderr}"
    );
    for window in ["w1", "w2", "w3"] {
        let line =
            format!("run-cycle: context of window {window}: 30 subject(s), 1 item(s), 0 s{SPENT}");
        ensure!(
            stderr.lines().any(|said| said == line),
            "the runner did not say what window {window} used: {stderr}"
        );
    }
    Ok(())
}

/// A window's subjects are its own budget: a window that names more than that is read up to the
/// budget, the runner says that window's budget is spent, and the next window is still read with
/// a budget of its own.
#[test]
fn a_window_past_its_subject_budget_stops_there_and_the_next_gets_its_own() -> Result<()> {
    let (output, _, written) = run_prepare_context_for(
        "context-budget",
        &["w1", "w2"],
        &context_stand_in("w1) named=45 ;; *) named=12 ;;"),
        "return 1",
        false,
        false,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{stderr}");
    let windows = context_windows(written)?;
    ensure!(
        context_counts(&windows) == [("w1", 30, true), ("w2", 12, true)],
        "the windows did not each get their own budget: {windows:?}; stderr: {stderr}"
    );
    ensure!(
        windows
            .get(1)
            .is_some_and(|w| w.asked.ends_with(WHOLE_BUDGET)),
        "the second window was not read with a budget of its own: {windows:?}"
    );
    ensure!(
        spent_lines(&stderr)
            == [format!(
                "run-cycle: context of window w1: 30 subject(s), 1 item(s), 0 s{SPENT}"
            )],
        "the runner did not say that the first window's budget, and only its, was spent: {stderr}"
    );
    ensure!(
        stderr
            .lines()
            .any(|line| line == "run-cycle: context of window w2: 12 subject(s), 1 item(s), 0 s"),
        "the runner did not say what the second window used: {stderr}"
    );
    Ok(())
}

/// A window's time is its own budget too: a read that runs past its 60 seconds spends that
/// window's budget, and the next window is read with the whole time again.
#[test]
fn a_window_past_its_time_budget_leaves_the_next_its_own() -> Result<()> {
    let (output, _, written) = run_prepare_context_for(
        "context-time-budget",
        &["w1", "w2"],
        &context_stand_in(&format!("w1) {} ;; *) named=3 ;;", slow_read(3))),
        "return 1",
        false,
        false,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{stderr}");
    let windows = context_windows(written)?;
    ensure!(
        context_counts(&windows) == [("w1", 3, true), ("w2", 3, true)],
        "a window after one that ran its whole time did not get its context: {windows:?}; stderr: {stderr}"
    );
    ensure!(
        windows
            .get(1)
            .is_some_and(|w| w.asked.ends_with(WHOLE_BUDGET)),
        "the second window was not read with the whole time: {windows:?}"
    );
    ensure!(
        spent_lines(&stderr)
            == [format!(
                "run-cycle: context of window w1: 3 subject(s), 1 item(s), 61 s{SPENT}"
            )],
        "the runner did not say that the first window's time, and only its, was spent: {stderr}"
    );
    ensure!(
        stderr
            .lines()
            .any(|line| line == "run-cycle: context of window w2: 3 subject(s), 1 item(s), 0 s"),
        "the runner did not say what the second window used: {stderr}"
    );
    Ok(())
}

/// A read that fails, or answers without a subject and an item list, leaves only its own window
/// `unavailable`: the windows around it keep their context, and the one after it is read with
/// its whole budget.
#[test]
fn a_window_whose_read_fails_leaves_the_next_its_whole_budget() -> Result<()> {
    for (label, failing) in [
        ("context-middle-fails", "exit 7"),
        (
            "context-middle-malformed",
            "printf '%s\\n' '{\"ok\":true,\"data\":{\"window\":\"w2\",\"subjects\":\"K-1\",\"items\":[]}}'; exit 0",
        ),
    ] {
        let (output, _, written) = run_prepare_context_for(
            label,
            &["w1", "w2", "w3"],
            &context_stand_in(&format!("w2) {failing} ;; *) named=5 ;;")),
            "return 1",
            false,
            false,
        )?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "{label}: {stderr}");
        let windows = context_windows(written)?;
        ensure!(
            context_counts(&windows) == [("w1", 5, true), ("w2", 0, false), ("w3", 5, true)],
            "{label}: the windows around a failed read did not keep their context: {windows:?}; \
             stderr: {stderr}"
        );
        ensure!(
            windows.get(1).and_then(|w| w.unavailable.as_deref())
                == Some("the runner could not read this window's context")
                && windows.get(2).is_some_and(|w| w.asked.ends_with(WHOLE_BUDGET)),
            "{label}: the failed window or the one after it was not handled as its own: {windows:?}"
        );
        ensure!(
            stderr.lines().any(|line| line
                == "run-cycle: the context of window w2 could not be read; the cycle goes on without it")
                && spent_lines(&stderr).is_empty(),
            "{label}: the runner did not say the second window's read failed, or said a budget \
             was spent: {stderr}"
        );
    }
    Ok(())
}

/// A read that `ctx` answers, but whose context source gave nothing (it failed, or ran out of
/// time), keeps the answer's `unavailable` in the file, and the window's line says so, so the job
/// log tells a source that failed from one that found nothing. The reason is the source's own
/// text, which no redaction has read, so the line does not copy it: a credential in it, or a
/// backslash that would break the line, stays out of the job log.
#[test]
fn a_windows_line_says_when_its_context_source_gave_nothing() -> Result<()> {
    let subjects: Vec<String> = (1..=30).map(|n| format!("K-{n}")).collect();
    let token = format!("ghp_{}", "A".repeat(36));
    for reason in [
        "the context source exited with status 3".to_owned(),
        format!("the tracker refused {token}"),
        "service\\ncontinued\\c".to_owned(),
    ] {
        let answer = serde_json::json!({
            "ok": true,
            "data": { "window": "w1", "subjects": subjects, "items": [], "unavailable": reason },
        });
        let (output, _, written) = run_prepare_context_for(
            "context-source-failed",
            &["w1"],
            &format!("#!/bin/sh\nprintf '%s\\n' '{answer}'\n"),
            "return 1",
            false,
            false,
        )?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "{stderr}");
        let windows = context_windows(written)?;
        ensure!(
            windows.first().and_then(|w| w.unavailable.as_deref()) == Some(reason.as_str()),
            "the answer's unavailable was not kept: {windows:?}"
        );
        let said: Vec<&str> = stderr
            .lines()
            .filter(|line| !line.starts_with("test: "))
            .collect();
        ensure!(
            said == [format!(
                "run-cycle: context of window w1: 30 subject(s), 0 item(s), 0 s; unavailable{SPENT}"
            )] && !stderr.contains("ghp_"),
            "the window's line does not say, in one whole line and without the source's text, \
             that its context source gave nothing ({reason:?}): {stderr}"
        );
    }
    Ok(())
}

/// A retry's session gets a context file of its own, prepared in the same run, and each window
/// in it is read with its own subjects again, whatever the first preparation used.
#[test]
fn a_retrys_context_reads_each_window_with_a_budget_of_its_own() -> Result<()> {
    let (output, _, written) = run_prepare_context_for(
        "context-retry",
        &["w1", "w2"],
        &context_stand_in("w1) named=45 ;; *) named=12 ;;"),
        "return 1",
        false,
        true,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{stderr}");
    let windows = context_windows(written)?;
    ensure!(
        context_counts(&windows) == [("w1", 30, true), ("w2", 12, true)]
            && windows.iter().all(|w| w.asked.ends_with(WHOLE_BUDGET)),
        "the retry's windows were not each read with a budget of their own: {windows:?}; \
         stderr: {stderr}"
    );
    ensure!(
        spent_lines(&stderr).len() == 2,
        "each preparation did not say only the first window's budget was spent: {stderr}"
    );
    Ok(())
}

/// The cycle's time is the first preparation's and the retry's together: the retry's reads get
/// only what the first left. Five windows whose reads take 61 seconds each use 305 of the 520
/// seconds the first time; the retry's first three reads get 60 seconds each, the fourth the 32
/// left, and the fifth none.
#[test]
fn a_retrys_context_reads_get_only_the_time_the_first_left() -> Result<()> {
    let (output, _, written) = run_prepare_context_for(
        "context-retry-time",
        &["w1", "w2", "w3", "w4", "w5"],
        &context_stand_in(&format!("*) {} ;;", slow_read(3))),
        "return 1",
        false,
        true,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{stderr}");
    let retry = context_windows(written)?;
    ensure!(
        context_counts(&retry)
            == [
                ("w1", 3, true),
                ("w2", 3, true),
                ("w3", 3, true),
                ("w4", 3, true),
                ("w5", 0, false)
            ]
            && retry
                .iter()
                .take(3)
                .all(|w| w.asked.ends_with(WHOLE_BUDGET))
            && retry
                .get(3)
                .is_some_and(|w| w.asked.ends_with("--max-subjects 30 --seconds 32"))
            && retry.get(4).and_then(|w| w.unavailable.as_deref())
                == Some("the cycle's time for context was spent"),
        "the retry's reads were not held to what the first preparation left of the cycle's \
         time: {retry:?}; stderr: {stderr}"
    );
    Ok(())
}

/// The cycle's reads share one budget of time, 520 seconds, eight windows' reads, whatever caps
/// the deployment sets, so a source that hangs cannot use up the job: each read gets at most what
/// is left of it, and a window past it is `unavailable` and said so in one line, while each
/// window still gets its own 30 subjects. Ten windows whose reads take 61 seconds each: the
/// first eight get 60 seconds, the ninth the 32 left, and the tenth none.
#[test]
fn a_cycles_context_reads_share_one_budget_of_time() -> Result<()> {
    let windows = ["w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9", "w10"];
    let (output, _, written) = run_prepare_context_for(
        "context-cycle-time",
        &windows,
        &context_stand_in(&format!("*) {} ;;", slow_read(3))),
        "return 1",
        false,
        false,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{stderr}");
    let read = context_windows(written)?;
    let mut expected: Vec<(&str, usize, bool)> = windows.iter().map(|w| (*w, 3, true)).collect();
    if let Some(last) = expected.last_mut() {
        *last = ("w10", 0, false);
    }
    ensure!(
        context_counts(&read) == expected,
        "the windows past the cycle's time were read, or those within it were not: {read:?}; \
         stderr: {stderr}"
    );
    ensure!(
        read.iter().take(8).all(|w| w.asked.ends_with(WHOLE_BUDGET))
            && read
                .get(8)
                .is_some_and(|w| w.asked.ends_with("--max-subjects 30 --seconds 32"))
            && read.get(9).and_then(|w| w.unavailable.as_deref())
                == Some("the cycle's time for context was spent"),
        "the reads did not each get what was left of the cycle's time: {read:?}"
    );
    ensure!(
        stderr.matches("test: timeout --foreground 65\n").count() == 8
            && stderr.matches("test: timeout --foreground 37\n").count() == 1
            && stderr.lines().any(|line| line
                == "run-cycle: the cycle's time for context is spent; window w10 goes without it"),
        "the runner did not stop reading at the cycle's time, or did not say so: {stderr}"
    );
    Ok(())
}

/// A run told to stop starts no further context read: the window being read when the signal came
/// is kept, and the windows after it are not read.
#[test]
fn a_termination_stops_the_context_reads_before_the_next_window() -> Result<()> {
    let (output, _, written) = run_prepare_context_for(
        "context-terminated",
        &["w1", "w2", "w3"],
        &context_stand_in("w1) named=3; kill -TERM \"$RUNNER_PID\" ;; *) named=3 ;;"),
        "return 1",
        false,
        false,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let read = context_windows(written)?;
    ensure!(
        context_counts(&read) == [("w1", 3, true)] && stderr.matches("test: timeout ").count() == 1,
        "the runner went on reading context after the signal: {read:?}; stderr: {stderr}"
    );
    Ok(())
}

/// With each window's own budget, several windows can bring items, and together they can pass
/// the file's 49,152 bytes when each alone fits. The window whose items take the most bytes then
/// loses them first, one window at a time, as a thread worker's and a maintenance chunk's file
/// do, so the other windows keep theirs, and one line names the file and what it lost.
#[test]
fn a_context_file_past_its_bound_drops_the_largest_windows_items_first() -> Result<()> {
    let stand_in = r#"#!/bin/sh
window="$3"
case "$window" in w1) n=30 ;; *) n=10 ;; esac
jq -nc --arg window "$window" --argjson n "$n" \
	'{ok: true, data: {window: $window, subjects: [range($n) | "K-\(.)"], items: [range($n) | {ref: "K-\(.)", title: ("x" * 1000), status: "done", links: []}]}}'
"#;
    let (output, _, written) = run_prepare_context_for(
        "context-bound",
        &["w1", "w2", "w3"],
        stand_in,
        "return 1",
        false,
        false,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{stderr}");
    let bytes = written.as_deref().map_or(0, |file| file.trim_end().len());
    ensure!(
        bytes < 49_152,
        "the context file holds {bytes} bytes, past its bound"
    );
    let windows = context_windows(written)?;
    let items: Vec<(&str, usize)> = windows
        .iter()
        .map(|w| (w.window.as_str(), w.items))
        .collect();
    ensure!(
        items == [("w1", 0), ("w2", 10), ("w3", 10)]
            && windows.first().and_then(|w| w.unavailable.as_deref())
                == Some("context items exceeded the file limit"),
        "the largest window did not lose its items alone: {windows:?}; stderr: {stderr}"
    );
    ensure!(
        stderr.lines().any(|line| line
            == "run-cycle: ctx-agent-test-1 context over its bound: items left out of 1 of 3 entries"),
        "the runner did not say which file lost what: {stderr}"
    );
    Ok(())
}

/// The whole runner reads each window's context with `ctx context` before it starts omp, and the
/// prompt omp is started with names the context file.
#[test]
fn the_runner_reads_context_before_the_session_and_names_it_in_the_prompt() -> Result<()> {
    let rig = CycleRig::new("context-full-run")?;
    rig.pretend_root()?;
    let calls = rig.root.join("calls");
    let output = rig.run_through_the_session(
        &format!(
            "#!/bin/sh\nprintf 'ctx %s\\n' \"$*\" >> '{calls}'\ncase \"$*\" in\n\
             *context*) printf '%s\\n' '{{\"ok\":true,\"data\":{{\"window\":\"20261102T110000Z-0001\",\"subjects\":[\"K-1\"],\"items\":[]}}}}' ;;\n\
             *pending*) printf '%s\\n' '{{\"ok\":true,\"data\":{{\"windows\":[{{\"window\":\"20261102T110000Z-0001\",\"dir\":\"windows/20261102T110000Z-0001\",\"listed_pointers\":[]}}]}}}}' ;;\n\
             *) printf '%s\\n' '{{\"ok\":true}}' ;;\nesac\n",
            calls = calls.display()
        ),
        &format!(
            "#!/bin/sh\nprintf 'omp\\n' >> '{}'\nprintf '%s\\n' \"$*\" >> '{}'\n",
            calls.display(),
            rig.omp_log.display()
        ),
    )?;
    let recorded = std::fs::read_to_string(&calls).unwrap_or_default();
    let omp_args = std::fs::read_to_string(&rig.omp_log).unwrap_or_default();
    let context_file = rig
        .data
        .join("agent-sessions/ctx-agent-test-1.context.json");
    let mode = std::fs::metadata(&context_file).map(|m| m.permissions().mode() & 0o777);
    rig.remove()?;

    let lines: Vec<&str> = recorded.lines().collect();
    let context_at = lines
        .iter()
        .position(|line| line.starts_with("ctx ") && line.contains(" context "));
    let omp_at = lines.iter().position(|line| *line == "omp");
    ensure!(
        matches!((context_at, omp_at), (Some(c), Some(o)) if c < o),
        "ctx context did not run before omp: {recorded:?}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        omp_args.contains("ctx-agent-test-1.context.json") && omp_args.contains("quoted material"),
        "the session's prompt does not name the context file: {omp_args}"
    );
    ensure!(
        matches!(mode, Ok(0o644)),
        "the context file's mode is {mode:?}, not 0644"
    );
    Ok(())
}

/// The ledger lines of `window` in `rig`'s share, one string each.
pub(crate) fn share_ledger_lines(rig: &CycleRig, window: &str) -> Vec<String> {
    std::fs::read_to_string(
        rig.data
            .join("dispositions")
            .join(format!("{window}.jsonl")),
    )
    .unwrap_or_default()
    .lines()
    .map(str::to_owned)
    .collect()
}

/// A real tree for the whole runner beside `rig`: its echo source delivers `streams` messages
/// into one fetched window, `page_messages` to a page, and the runner's `ctx` is the real binary
/// on that tree, run locally. Returns the window's id.
fn real_tree(rig: &CycleRig, streams: usize, page_messages: usize) -> Result<String> {
    let tree = rig.root.join("tree");
    let state = rig.root.join("state");
    std::fs::create_dir_all(&tree)?;
    let names: Vec<String> = (1..=streams)
        .map(|n| format!("\"C0EXAMPLE{n:02}\""))
        .collect();
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"pages\"\n\n[ingest]\npage_messages = {page_messages}\n\n\
             [[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [{}]\n",
            names.join(", ")
        ),
    )?;
    std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    let ctx = env!("CARGO_BIN_EXE_ctx");
    let path = std::env::var("PATH").context("PATH is not set")?;
    let fetched = Command::new(ctx)
        .arg("--json")
        .arg("--memory")
        .arg(&tree)
        .args(["fetch", "--window-end", "2026-11-02T08:00:00Z"])
        .env("CTX_STATE_DIR", &state)
        .env("CTX_DATA_DIR", &rig.data)
        .env(
            "PATH",
            format!("{}:{path}", repo().join("tests/fixtures").display()),
        )
        .output()
        .context("fetching the window")?;
    let answer: serde_json::Value = serde_json::from_slice(&fetched.stdout)
        .with_context(|| String::from_utf8_lossy(&fetched.stderr).into_owned())?;
    let window = answer
        .pointer("/data/window")
        .and_then(serde_json::Value::as_str)
        .context("the fetch completed no window")?
        .to_owned();
    // The runner's `ctx`: the real binary on the tree, with no server to send to.
    write_executable(
        &rig.root.join("real-ctx"),
        &format!(
            "#!/bin/sh\nunset CTX_SERVER\nexec env CTX_STATE_DIR='{}' '{ctx}' --memory '{}' \"$@\"\n",
            state.display(),
            tree.display()
        ),
    )?;
    Ok(window)
}

/// One cycle of the whole runner with the real `ctx` of [`real_tree`], through a stand-in
/// session that does what the prompt tells it: it reads `ctx pending`, notes
/// `<window> <through> <last>` in `cycles` beside the rig, and ends on a final answer whose
/// last line gives the page's messages a disposition, all of them, or all but the last when
/// `leave_one_out`. The runner then records the page, or moves the marker past the window.
fn page_cycle_command(rig: &CycleRig, leave_one_out: bool) -> Result<Command> {
    let cycles = rig.root.join("cycles");
    let ctx = std::fs::read_to_string(rig.root.join("real-ctx"))?;
    let reported = if leave_one_out {
        ".listed_pointers[:-1]"
    } else {
        ".listed_pointers"
    };
    rig.session_command(
        &ctx,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{prompt}'\n\
             answer=\"$(ctx pending --json)\"\n\
             window=\"$(printf '%s' \"$answer\" | jq -r '.data.windows[0].window')\"\n\
             through=\"$(printf '%s' \"$answer\" | jq -r '.data.windows[0].page.through // 0')\"\n\
             last=\"$(printf '%s' \"$answer\" | jq -r '.data.windows[0] | if .page then .page.last else true end')\"\n\
             printf '%s %s %s\\n' \"$window\" \"$through\" \"$last\" >> '{cycles}'\n\
             result=\"$(printf '%s' \"$answer\" | jq -c '{{windows: [.data.windows[0] | {{window, dispositions: [{{reason: \"nothing-new\", pointers: {reported}}}]}}]}}')\"\n\
             text=\"$(printf 'Handled one page.\\n\\nwindow-result %s' \"$result\")\"\n\
             jq -nc --arg text \"$text\" '{{type: \"message_end\", message: {{role: \"assistant\", stopReason: \"stop\", content: [{{type: \"text\", text: $text}}]}}}}'\n",
            prompt = rig.omp_log.display(),
            cycles = cycles.display(),
        ),
        &[],
    )
}

fn page_cycle(rig: &CycleRig, leave_one_out: bool) -> Result<std::process::Output> {
    page_cycle_command(rig, leave_one_out)?
        .output()
        .context("running run-cycle.sh")
}
#[test]
fn the_whole_runner_writes_the_backlog_line_before_its_session() -> Result<()> {
    let rig = CycleRig::new("whole-backlog")?;
    rig.pretend_root()?;
    let window = real_tree(&rig, 1, 3)?;
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(
        rig.data.join("windows").join(&window).join("manifest.json"),
    )?)?;
    let end =
        chrono::DateTime::parse_from_rfc3339(field_string(&manifest, "window_end")?)?.timestamp();
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
    )?;
    let first = page_cycle(&rig, false)?;
    ensure!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let stderr = String::from_utf8_lossy(&first.stderr);
    let prefix = format!("run-cycle: backlog: oldest waiting message in window {window};");
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("run-cycle: backlog: "))
        .collect();
    assert_eq!(lines.len(), 1, "{stderr}");
    let line = lines.first().context("missing backlog line")?;
    assert!(line.starts_with(&prefix), "{stderr}");
    let age: i64 = line
        .strip_suffix(" s old")
        .context("missing age suffix")?
        .rsplit_once("; ")
        .context("missing age")?
        .1
        .parse()?;
    assert!((age - (now - end).max(0)).abs() <= 120, "{stderr}");
    assert!(String::from_utf8_lossy(&first.stdout)
        .contains("pending window(s); starting the ingest session"));
    let empty = page_cycle(&rig, false)?;
    ensure!(
        empty.status.success(),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert!(String::from_utf8_lossy(&empty.stderr)
        .contains("run-cycle: backlog: no message waits; 0 s old"));
    assert!(String::from_utf8_lossy(&empty.stdout)
        .contains("run-cycle: no pending windows; nothing to ingest"));
    rig.remove()?;

    // Capture both streams on one file description to establish their relative write order.
    let rig = CycleRig::new("whole-backlog-order")?;
    rig.pretend_root()?;
    real_tree(&rig, 1, 3)?;
    for (n, next) in [
        (1, "pending window(s); starting the ingest session"),
        (2, "run-cycle: no pending windows; nothing to ingest"),
    ] {
        let path = rig.root.join(format!("merged-{n}"));
        let file = std::fs::File::create(&path)?;
        let status = page_cycle_command(&rig, false)?
            .stdout(file.try_clone()?)
            .stderr(file)
            .status()?;
        ensure!(status.success(), "runner exited {status}");
        let merged = std::fs::read_to_string(path)?;
        assert!(
            merged
                .find("run-cycle: backlog: ")
                .context("missing backlog line")?
                < merged.find(next).context("missing next line")?,
            "{merged}"
        );
    }
    rig.remove()?;
    Ok(())
}

fn field_string<'a>(value: &'a serde_json::Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .with_context(|| format!("missing {key} in {value}"))
}

/// The whole runner, cycle after cycle, over a real tree whose one window holds seven new
/// messages and whose page is three: each cycle's session is handed the next page and reports a
/// disposition for each of its messages, and the runner records the page; on the last page it
/// moves the marker past the window, and the cycle after it finds nothing pending. The prompt
/// tells the session how to report. A cycle whose session leaves a message of its page out fails
/// with the one line that names the window, and the page is not recorded.
#[test]
fn the_whole_runner_works_a_large_window_a_page_a_cycle() -> Result<()> {
    let rig = CycleRig::new("pages-whole-run")?;
    rig.pretend_root()?;
    let window = real_tree(&rig, 7, 3)?;
    let mut outputs = Vec::new();
    for _ in 0..4 {
        outputs.push(page_cycle(&rig, false)?);
    }
    let cycles = std::fs::read_to_string(rig.root.join("cycles")).unwrap_or_default();
    let prompt = std::fs::read_to_string(&rig.omp_log).unwrap_or_default();
    let lines = share_ledger_lines(&rig, &window);
    let shown = Command::new("sh")
        .arg(rig.root.join("real-ctx"))
        .args(["--json", "marker", "show"])
        .env("CTX_DATA_DIR", &rig.data)
        .output()?;
    rig.remove()?;

    for (n, output) in outputs.iter().enumerate() {
        ensure!(
            output.status.success(),
            "cycle {} did not exit 0 ({}): {}",
            n + 1,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    ensure!(
        cycles == format!("{window} 3 false\n{window} 6 false\n{window} 7 true\n"),
        "the cycles were not handed one page each, in order: {cycles:?}"
    );
    ensure!(
        lines.len() == 7,
        "the ledger does not hold one line for each of the window's seven messages: {lines:?}"
    );
    let after_the_last = outputs.last().context("no cycle ran")?;
    ensure!(
        String::from_utf8_lossy(&after_the_last.stdout).contains("no pending windows"),
        "the cycle after the last page still found a window pending: {}",
        String::from_utf8_lossy(&after_the_last.stderr)
    );
    ensure!(
        prompt.contains("window-result") && prompt.contains("You never move the marker"),
        "the prompt does not tell the session to report its dispositions and leave the marker: \
         {prompt}"
    );
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
    ensure!(
        shown
            .pointer("/data/marker/window")
            .and_then(serde_json::Value::as_str)
            == Some(window.as_str())
            && shown.pointer("/data/page").is_none(),
        "the marker did not pass the window, or its pages outlived it: {shown}"
    );

    let rig = CycleRig::new("pages-whole-run-short")?;
    rig.pretend_root()?;
    let window = real_tree(&rig, 7, 3)?;
    let short = page_cycle(&rig, true)?;
    let shown = Command::new("sh")
        .arg(rig.root.join("real-ctx"))
        .args(["--json", "marker", "show"])
        .env("CTX_DATA_DIR", &rig.data)
        .output()?;
    rig.remove()?;
    let stderr = String::from_utf8_lossy(&short.stderr);
    let waiting = format!(
        "run-cycle: window {window}: 1 of its 3 listed messages have no disposition; the marker waits before it"
    );
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
    ensure!(
        !short.status.success()
            && stderr.lines().filter(|line| *line == waiting).count() == 1
            && shown.pointer("/data/page").is_none(),
        "the cycle that left a message of its page out did not fail naming the window once, or \
         recorded the page ({}): {stderr}",
        short.status
    );
    Ok(())
}

/// The window [`ruled_tree`] writes.
pub(crate) const RULED_WINDOW: &str = "20261102T080000Z-0001";

/// A real tree beside `rig` whose GitHub source names `example-person`, and [`RULED_WINDOW`]
/// under its data directory ([`write_ruled_window`]). The runner's `ctx` is the real binary on
/// that tree, run locally. Returns the pointers `ctx eligible --window <id> --only kept` lists.
pub(crate) fn ruled_tree(rig: &CycleRig) -> Result<Vec<String>> {
    let tree = rig.root.join("tree");
    let state = rig.root.join("state");
    std::fs::create_dir_all(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"ruled\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\n\
         person_login = \"example-person\"\n",
    )?;
    std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    write_ruled_window(&rig.data.join("windows").join(RULED_WINDOW))?;
    let ctx = env!("CARGO_BIN_EXE_ctx");
    let listed = Command::new(ctx)
        .arg("--json")
        .arg("--memory")
        .arg(&tree)
        .args(["eligible", "--window", RULED_WINDOW, "--only", "kept"])
        .env("CTX_STATE_DIR", &state)
        .env("CTX_DATA_DIR", &rig.data)
        .output()
        .context("listing the kept rows")?;
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout)
        .with_context(|| String::from_utf8_lossy(&listed.stderr).into_owned())?;
    let kept = listed
        .pointer("/data/windows/0/messages")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row.get("pointer").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect();
    write_executable(
        &rig.root.join("real-ctx"),
        &format!(
            "#!/bin/sh\nunset CTX_SERVER\nexec env CTX_STATE_DIR='{}' '{ctx}' --memory '{}' \"$@\"\n",
            state.display(),
            tree.display()
        ),
    )?;
    Ok(kept)
}

/// Writes [`RULED_WINDOW`] in `dir` as a fetch before the eligibility rule wrote it: a person's
/// comment, a bot's comment, a commit and a second comment of the person.
fn write_ruled_window(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let end = "2026-11-02T08:00:00Z";
    let messages = [
        (
            "github:example-org/tasks#7/comment/11",
            "comment",
            "ada",
            "User",
            1,
        ),
        (
            "github:example-org/tasks#7/comment/12",
            "comment",
            "example-reviewer[bot]",
            "Bot",
            2,
        ),
        (
            "github:example-org/tasks@d56570d",
            "commit",
            "ada",
            "User",
            3,
        ),
        (
            "github:example-org/tasks#7/comment/15",
            "comment",
            "ada",
            "User",
            4,
        ),
    ];
    let mut records = Vec::new();
    let mut new_messages = Vec::new();
    for (pointer, label, author, kind, minute) in messages {
        let stream = pointer.split(['#', '@']).next().unwrap_or(pointer);
        let ts = format!("2026-11-02T07:{minute:02}:00Z");
        records.push(
            serde_json::json!({"source": "github", "record": {"pointer": pointer,
                "stream": stream, "ts": ts, "label": label, "author": author,
                "text": "a message", "raw": {"author_type": kind}}})
            .to_string(),
        );
        new_messages.push(
            serde_json::json!({"pointer": pointer, "label": label, "ts": ts,
            "author": author, "is_reply": false, "thread": null, "excerpt": "a message",
            "matches": []}),
        );
    }
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::json!({"version": 1, "window": RULED_WINDOW, "generated_at": end,
            "window_end": end, "sources": {}, "warnings": [], "exit_status": "ok"})
        .to_string(),
    )?;
    std::fs::write(dir.join("records.jsonl"), records.join("\n") + "\n")?;
    std::fs::write(dir.join("rendered.md"), "# window\n")?;
    std::fs::write(
        dir.join("delta.json"),
        serde_json::json!({"version": 1, "window": RULED_WINDOW, "window_end": end,
            "generated_at": end, "previous_window": null, "new_messages": new_messages,
            "unreviewed": [], "closed_since_previous": [], "opened_since_previous": []})
        .to_string(),
    )?;
    Ok(())
}

/// What one cycle of [`ruled_cycle`] did.
struct RuledRun {
    /// The pointers `ctx eligible --only kept` listed before the cycle.
    kept: Vec<String>,
    output: std::process::Output,
    /// The pointers the window's ledger holds afterwards.
    disposed: Vec<String>,
    /// The marker's window afterwards, if any.
    marker: Option<String>,
}

/// One cycle of the whole runner with the real `ctx` of [`ruled_tree`], through a stand-in
/// session whose final answer gives what `reported` picks of the kept rows the reason
/// `nothing-new`.
fn ruled_cycle(label: &str, reported: impl Fn(&[String]) -> Vec<String>) -> Result<RuledRun> {
    let rig = CycleRig::new(label)?;
    rig.pretend_root()?;
    let outcome = (|| {
        let kept = ruled_tree(&rig)?;
        let session = rig.root.join("session-events");
        let result = serde_json::json!({"windows": [{"window": RULED_WINDOW, "dispositions": [
            {"reason": "nothing-new", "pointers": reported(&kept)}
        ]}]});
        std::fs::write(
            &session,
            wrote(
                &[("ctx_record_put", true)],
                answer(&format!("Handled 1 window.\n\nwindow-result {result}")),
            ),
        )?;
        let output = rig.run_through_the_session(
            &std::fs::read_to_string(rig.root.join("real-ctx"))?,
            &format!("#!/bin/sh\ncat '{}'\n", session.display()),
        )?;
        let disposed = share_ledger_lines(&rig, RULED_WINDOW)
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|entry| {
                entry
                    .get("pointer")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        let shown = Command::new("sh")
            .arg(rig.root.join("real-ctx"))
            .args(["--json", "marker", "show"])
            .env("CTX_DATA_DIR", &rig.data)
            .output()?;
        let shown: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
        let marker = shown
            .pointer("/data/marker/window")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        Ok::<_, anyhow::Error>(RuledRun {
            kept,
            output,
            disposed,
            marker,
        })
    })();
    rig.remove()?;
    outcome
}

/// Under the eligibility rule the runner needs a disposition for exactly the messages the rule
/// keeps. The whole runner, with the real `ctx` on a tree whose GitHub source names the person,
/// takes `ctx pending`'s pointer lists as well formed and passes the window once the session
/// gives each row `ctx eligible --only kept` lists a disposition, with no line for the bot's
/// comment or the commit; a session that leaves one kept row out leaves the window waiting.
#[test]
fn under_the_eligibility_rule_the_runner_needs_dispositions_for_the_kept_rows_alone() -> Result<()>
{
    let RuledRun {
        kept,
        output: covered,
        disposed,
        marker,
    } = ruled_cycle("ruled-whole-run", <[String]>::to_vec)?;
    let stderr = String::from_utf8_lossy(&covered.stderr);
    ensure!(
        kept == [
            "github:example-org/tasks#7/comment/11",
            "github:example-org/tasks#7/comment/15"
        ],
        "ctx eligible kept other rows than the person's two comments: {kept:?}"
    );
    ensure!(
        covered.status.success()
            && !stderr.contains("did not give a listed_pointers array")
            && disposed == kept
            && marker.as_deref() == Some(RULED_WINDOW),
        "the runner did not pass the window once each kept row had a disposition ({}, ledger \
         {disposed:?}, marker {marker:?}): {stderr}",
        covered.status
    );

    let RuledRun {
        kept,
        output: short,
        disposed,
        marker,
    } = ruled_cycle("ruled-whole-run-short", |kept| {
        kept.get(..1).unwrap_or_default().to_vec()
    })?;
    let stderr = String::from_utf8_lossy(&short.stderr);
    let waiting = format!(
        "run-cycle: window {RULED_WINDOW}: 1 of its {} listed messages have no disposition; the \
         marker waits before it",
        kept.len()
    );
    ensure!(
        !short.status.success()
            && stderr.lines().filter(|line| *line == waiting).count() == 1
            && disposed.len() == 1
            && marker.is_none(),
        "the runner passed a window with a kept row left out, or did not say so once ({}, \
         ledger {disposed:?}, marker {marker:?}): {stderr}",
        short.status
    );
    Ok(())
}

/// The session's user, `ctx-agent`, made for the tests that run as root
/// ([`an_unreadable_window_fails_the_cycle_as_root`] among them) and removed once the test is
/// done with it. The test makes a system user, so it runs only on a machine made for it, and
/// never beside a `ctx-agent` it did not make: it removes only its own.
pub(crate) struct AgentUser {
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl AgentUser {
    pub(crate) fn make() -> Result<Self> {
        static USER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = USER_LOCK
            .lock()
            .map_err(|_| anyhow::anyhow!("root test user lock was poisoned"))?;
        let set = |name: &str, value: &str| std::env::var(name).is_ok_and(|set| set == value);
        ensure!(
            set("CI", "true") || set("CTX_TEST_THROWAWAY_MACHINE", "1"),
            "this test makes and removes the system user ctx-agent, so it runs only on a \
             throwaway machine or container: CI=true, as GitHub Actions sets it, or \
             CTX_TEST_THROWAWAY_MACHINE=1"
        );
        let uid = String::from_utf8(Command::new("id").arg("-u").output()?.stdout)?;
        ensure!(
            uid.trim() == "0",
            "this test hands the session to a real second user, which only root can do; run it \
             as root (uid {})",
            uid.trim()
        );
        ensure!(
            !Command::new("id")
                .arg("ctx-agent")
                .output()?
                .status
                .success(),
            "the user ctx-agent already exists here; this test makes its own and removes it, so \
             it does not run beside one it did not make"
        );
        let status = Command::new("useradd")
            .args(["--system", "--user-group", "--no-create-home"])
            .args(["--shell", "/usr/sbin/nologin", "ctx-agent"])
            .status()
            .context("running useradd")?;
        ensure!(status.success(), "useradd ctx-agent failed: {status}");
        Ok(Self { _guard: guard })
    }
}

impl Drop for AgentUser {
    fn drop(&mut self) {
        let _ = Command::new("userdel").arg("ctx-agent").status();
    }
}

/// How a window of [`run_as_root`]'s share is made.
#[derive(Clone, Copy)]
enum Shape {
    /// root's, its directory 0755 and its files 0644.
    Open,
    /// `records.jsonl` another user's (65534), mode 0600, as the deep-ingest driver left the
    /// files of 1,723 windows in November 2026.
    RecordsClosed,
    /// `records.jsonl` that same other user's, mode 0644.
    RecordsOpened,
    /// The directory another user's, mode 0700, as the driver left those windows' directories.
    DirectoryClosed,
}

fn make_window(dir: &std::path::Path, shape: Shape) -> Result<()> {
    use std::os::unix::fs::chown;

    std::fs::create_dir(dir)?;
    for file in ["manifest.json", "records.jsonl", "rendered.md"] {
        std::fs::write(dir.join(file), "{}\n")?;
        std::fs::set_permissions(dir.join(file), std::fs::Permissions::from_mode(0o644))?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    let records = dir.join("records.jsonl");
    match shape {
        Shape::Open => {}
        Shape::RecordsClosed | Shape::RecordsOpened => {
            chown(&records, Some(65534), Some(65534))?;
            let mode = if matches!(shape, Shape::RecordsClosed) {
                0o600
            } else {
                0o644
            };
            std::fs::set_permissions(&records, std::fs::Permissions::from_mode(mode))?;
        }
        Shape::DirectoryClosed => {
            chown(dir, Some(65534), Some(65534))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// What [`run_as_root`] sets up around one cycle.
struct RootCycle<'a> {
    /// The windows on the share when the cycle starts.
    windows: &'a [(&'a str, Shape)],
    /// A window a fetch publishes while the first session runs: it reaches the share when the
    /// runner first reads the marker after that session.
    later: Option<(&'a str, Shape)>,
    /// The windows every `ctx pending` read lists, each with one new message.
    listed: &'a [&'a str],
    /// What `omp` writes to its standard output, and its exit status.
    events: &'a str,
    status: i32,
    /// The mode of the fetch's own state on the share, root's, when there is any: the cursors,
    /// the lags and one file of the sources' state.
    state: Option<u32>,
}

const READABLE: &str = "20261108T182845Z-0000";
const UNREADABLE: &str = "20261108T190000Z-0000";

/// A cycle's session that wrote a record and ended on a final answer reporting a disposition for
/// the one message of each of `windows`.
fn reported(windows: &[&str]) -> String {
    let result = serde_json::json!({"windows": windows.iter().map(|window| serde_json::json!({
        "window": window,
        "dispositions": [{"reason": "nothing-new", "pointers": [listed_pointer(window, 1)]}]
    })).collect::<Vec<_>>()});
    wrote(
        &[("ctx_record_put", true)],
        answer(&format!("Handled the windows.\n\nwindow-result {result}")),
    )
}

/// Runs the whole runner as root, with `ctx-agent` a real user, so `setpriv` really hands every
/// check to that user: nothing pretends but `ctx`, which answers as `cycle` says and keeps the
/// marker the runner moves, and `omp`. Returns the run and the share.
fn run_as_root(label: &str, cycle: &RootCycle<'_>) -> Result<(std::process::Output, CycleRig)> {
    let rig = CycleRig::new(label)?;
    for (window, shape) in cycle.windows {
        make_window(&rig.data.join("windows").join(window), *shape)?;
    }
    let later = rig.root.join("later");
    std::fs::create_dir(&later)?;
    if let Some((window, shape)) = cycle.later {
        make_window(&later.join(window), shape)?;
    }
    if let Some(mode) = cycle.state {
        std::fs::create_dir_all(rig.data.join("sources/echo"))?;
        for file in ["cursors.json", "lag.json", "sources/echo/state.json"] {
            let path = rig.data.join(file);
            std::fs::write(&path, "{}\n")?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        }
    }
    rig.lock_share()?;
    rig.lock_home()?;
    rig.lock_xdg()?;
    let listed: Vec<(&str, usize)> = cycle.listed.iter().map(|window| (*window, 1)).collect();
    std::fs::write(rig.root.join("pending"), pending_answer(&listed))?;
    std::fs::write(rig.root.join("omp-events"), cycle.events)?;
    let root = rig.root.display();
    let windows = rig.data.join("windows");
    let windows = windows.display();
    let capture = rig.data.join("agent-sessions/ctx-agent-test-1.events.json");
    let capture = capture.display();
    let output = rig.run_with_stand_ins(
        &format!(
            "#!/bin/sh\n[ \"$1\" != --json ] || shift\n\
             if [ -s '{capture}' ]; then for dir in '{root}/later/'*; do [ ! -d \"$dir\" ] || mv \"$dir\" '{windows}/'; done; fi\n\
             case \"$*\" in\n\
             *pending*) cat '{root}/pending' ;;\n\
             'marker advance '*) printf '%s' \"$3\" > '{root}/marker'; printf '%s\\n' '{{\"version\":1,\"command\":\"marker advance\"}}' ;;\n\
             *marker*) if [ -f '{root}/marker' ]; then \
             printf '{{\"version\":1,\"command\":\"marker show\",\"data\":{{\"marker\":{{\"version\":1,\"window\":\"%s\"}}}}}}\\n' \"$(cat '{root}/marker')\"; \
             else printf '%s\\n' '{{\"version\":1,\"command\":\"marker show\",\"data\":{{\"marker\":null}}}}'; fi ;;\n\
             *context*) printf '%s\\n' '{{\"version\":1,\"command\":\"context\",\"data\":{{\"subjects\":[],\"items\":[]}}}}' ;;\n\
             *) printf '%s\\n' '{{\"version\":1}}' ;;\nesac\n"
        ),
        &format!(
            "#!/bin/sh\ncat '{root}/omp-events'\nexit {}\n",
            cycle.status
        ),
    )?;
    Ok((output, rig))
}

/// Whether the runner started the session of `attempt` (`ctx-agent-test-1`, or its retry's
/// `ctx-agent-test-1-retry`): only a session that ran leaves omp's capture, which the seal moves
/// into the transcript directory.
fn session_started(rig: &CycleRig, attempt: &str) -> bool {
    let sessions = rig.data.join("agent-sessions");
    sessions.join(attempt).join("events.jsonl").exists()
        || sessions.join(format!("{attempt}.events.json")).exists()
}

/// Runs `cycle` as root, removes its share, and answers its exit code, its standard output and
/// error, and whether the first session and the retry started.
fn root_cycle(label: &str, cycle: &RootCycle<'_>) -> Result<(Option<i32>, String, (bool, bool))> {
    let (output, rig) = run_as_root(label, cycle)?;
    let started = (
        session_started(&rig, "ctx-agent-test-1"),
        session_started(&rig, "ctx-agent-test-1-retry"),
    );
    rig.remove()?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((output.status.code(), said, started))
}

/// A window the session's user cannot read fails the cycle before its session starts, in one
/// line that names the window and the file: one on the share when the cycle starts, whether its
/// `records.jsonl` or its directory is closed, and one a fetch publishes while the first session
/// runs, before the retry. The same window, its file opened to 0644 for others, starts the
/// session. A window the runner moved the marker past that the session's user cannot read fails
/// the cycle once the session is over, naming it. The session's user is a real second user, so
/// each check is the kernel's, which the harness of [`CycleRig::pretend_root`] cannot give.
///
/// The test makes and removes the system user `ctx-agent`, so it runs as root only where
/// `CI=true` or `CTX_TEST_THROWAWAY_MACHINE=1` says the machine is a throwaway one, such as a CI
/// runner (`.github/workflows/ci.yml`) or a container:
/// `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="sudo -E env CTX_TEST_THROWAWAY_MACHINE=1 $PWD/scripts/test-runner" cargo test --test agent_cycle -- --ignored as_root`.
#[test]
#[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
fn an_unreadable_window_fails_the_cycle_as_root() -> Result<()> {
    let _user = AgentUser::make()?;
    let named = |window: &str, file: &str| {
        format!("run-cycle: window {window}: {file} is not readable by ctx-agent")
    };
    let finished = reported(&[UNREADABLE]);
    let refused = crate::outcome::refused();
    let written = reported(&[READABLE, UNREADABLE]);

    for (label, shape, file) in [
        (
            "as-root-records-closed",
            Shape::RecordsClosed,
            "records.jsonl".to_owned(),
        ),
        (
            "as-root-directory-closed",
            Shape::DirectoryClosed,
            format!("windows/{UNREADABLE}"),
        ),
    ] {
        let (code, said, started) = root_cycle(
            label,
            &RootCycle {
                windows: &[(UNREADABLE, shape)],
                later: None,
                listed: &[UNREADABLE],
                events: &finished,
                status: 0,
                state: None,
            },
        )?;
        ensure!(
            code == Some(1)
                && said.lines().any(|line| line == named(UNREADABLE, &file))
                && started == (false, false),
            "{label}: the cycle did not fail before its session, naming the window ({code:?}, \
             sessions started: {started:?}): {said}"
        );
    }

    let (code, said, started) = root_cycle(
        "as-root-records-opened",
        &RootCycle {
            windows: &[(UNREADABLE, Shape::RecordsOpened)],
            later: None,
            listed: &[UNREADABLE],
            events: &finished,
            status: 0,
            state: None,
        },
    )?;
    ensure!(
        code == Some(0) && started == (true, false) && !said.contains("not readable"),
        "the same window with its records opened to 0644 did not start the session and finish \
         ({code:?}, sessions started: {started:?}): {said}"
    );

    let (code, said, started) = root_cycle(
        "as-root-retry",
        &RootCycle {
            windows: &[(READABLE, Shape::Open)],
            later: Some((UNREADABLE, Shape::RecordsClosed)),
            listed: &[READABLE],
            events: &refused,
            status: 1,
            state: None,
        },
    )?;
    ensure!(
        said.contains("starting one fresh session")
            && code == Some(1)
            && said
                .lines()
                .any(|line| line == named(UNREADABLE, "records.jsonl"))
            && started == (true, false),
        "the retry did not fail before its session, naming the window a fetch published during \
         the first ({code:?}, sessions started: {started:?}): {said}"
    );

    let (code, said, started) = root_cycle(
        "as-root-passed",
        &RootCycle {
            windows: &[(READABLE, Shape::Open)],
            later: Some((UNREADABLE, Shape::RecordsClosed)),
            listed: &[READABLE, UNREADABLE],
            events: &written,
            status: 0,
            state: None,
        },
    )?;
    let passed = format!(
        "run-cycle: the cycle moved the marker past windows ctx-agent cannot read: \
         {UNREADABLE} (records.jsonl)"
    );
    ensure!(
        code == Some(1) && started == (true, false) && said.lines().any(|line| line == passed),
        "the cycle whose runner moved the marker past a window ctx-agent cannot read did not \
         fail naming it ({code:?}, sessions started: {started:?}): {said}"
    );
    Ok(())
}

/// The fetch's own state on the share, the cursors, the lags and the sources' state, which can
/// name what the deployment excludes: where `ctx-agent` can read it, mode 0644, the cycle fails
/// before its session, naming each file; closed to it, mode 0600 as the fetch writes it, the
/// session starts and the cycle finishes. The session's user is a real second user, so each check
/// is the kernel's.
///
/// Runs as root only where `CI=true` or `CTX_TEST_THROWAWAY_MACHINE=1`, as
/// [`an_unreadable_window_fails_the_cycle_as_root`] does.
#[test]
#[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
fn the_fetchs_own_state_open_to_ctx_agent_fails_the_cycle_as_root() -> Result<()> {
    let _user = AgentUser::make()?;
    let finished = reported(&[READABLE]);
    let cycle = |state| RootCycle {
        windows: &[(READABLE, Shape::Open)],
        later: None,
        listed: &[READABLE],
        events: &finished,
        status: 0,
        state: Some(state),
    };
    let (code, said, started) = root_cycle("as-root-state-open", &cycle(0o644))?;
    let refusal = said
        .lines()
        .find(|line| {
            line.starts_with(
                "run-cycle: refusing to start the session: ctx-agent can read the fetch's own state: ",
            )
        })
        .unwrap_or_default();
    ensure!(
        code == Some(1)
            && started == (false, false)
            && ["cursors.json ", "lag.json ", "sources/echo/state.json "]
                .iter()
                .all(|file| refusal.contains(file)),
        "the cycle did not fail before its session, naming each file of the fetch's state \
         ctx-agent can read ({code:?}, sessions started: {started:?}): {said}"
    );
    let (code, said, started) = root_cycle("as-root-state-closed", &cycle(0o600))?;
    ensure!(
        code == Some(0) && started == (true, false) && !said.contains("fetch's own state"),
        "the cycle did not start its session over the fetch's state closed to ctx-agent \
         ({code:?}, sessions started: {started:?}): {said}"
    );
    Ok(())
}

/// A `ctx fetch` as root writes the cursors and the lags for root alone, and closes to every
/// other user a file of the sources' state left open, as it found the lags too: `ctx-agent`
/// cannot read any of them. Root still reads them: `ctx cursor show` gives the stream's cursor,
/// and a second fetch moves on from it. Control: `ctx-agent` reads the window the fetch
/// published, and reads the cursors once they are opened to it, so a read it is refused is the
/// file's mode.
///
/// Runs as root only where `CI=true` or `CTX_TEST_THROWAWAY_MACHINE=1`, as
/// [`an_unreadable_window_fails_the_cycle_as_root`] does.
#[test]
#[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
fn the_fetch_closes_its_own_state_to_ctx_agent_as_root() -> Result<()> {
    let _user = AgentUser::make()?;
    let root = scratch("as-root-fetch-state")?;
    let result = fetch_state_as_root(&root);
    remove_scratch(&root)?;
    result
}

fn fetch_state_as_root(root: &std::path::Path) -> Result<()> {
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755))?;
    let tree = root.join("tree");
    let data = root.join("data");
    std::fs::create_dir_all(&tree)?;
    std::fs::create_dir_all(data.join("sources/echo"))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n",
    )?;
    let left_open = data.join("sources/echo/left-open.json");
    std::fs::write(&left_open, "{}\n")?;
    std::fs::write(data.join("lag.json"), r#"{"version":1,"sources":{}}"#)?;
    for file in [&left_open, &data.join("lag.json")] {
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644))?;
    }
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = format!(
        "{}:{}",
        fixtures.display(),
        std::env::var("PATH").context("PATH is not set")?
    );
    let ctx = |arguments: &[&str]| -> Result<serde_json::Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
            .env_clear()
            .env("PATH", &path)
            .env("HOME", root)
            .env("CTX_DATA_DIR", &data)
            .env("CTX_STATE_DIR", root.join("state"))
            .arg("--json")
            .arg("--memory")
            .arg(&tree)
            .args(arguments)
            .output()
            .with_context(|| format!("running ctx {arguments:?}"))?;
        ensure!(
            output.status.success(),
            "ctx {arguments:?} failed as root: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let agent_reads = |file: &std::path::Path| -> Result<bool> {
        Ok(Command::new("setpriv")
            .args([
                "--reuid=ctx-agent",
                "--regid=ctx-agent",
                "--clear-groups",
                "cat",
            ])
            .arg(file)
            .output()
            .context("running cat as ctx-agent")?
            .status
            .success())
    };

    let first = ctx(&["fetch"])?;
    let window = first
        .pointer("/data/window")
        .and_then(serde_json::Value::as_str)
        .context("the fetch names no window")?
        .to_owned();
    let proposed = first
        .pointer("/data/sources/echo/streams/C0EXAMPLE01/cursor_next")
        .and_then(serde_json::Value::as_str)
        .context("the fetch proposes no cursor")?
        .to_owned();
    let cursors = data.join("cursors.json");
    for file in [&cursors, &data.join("lag.json"), &left_open] {
        ensure!(
            !agent_reads(file)?,
            "ctx-agent can read {} after a fetch",
            file.display()
        );
    }
    ensure!(
        agent_reads(&data.join("windows").join(&window).join("manifest.json"))?,
        "ctx-agent cannot read the window the fetch published, so the probe proves nothing"
    );
    let shown = ctx(&["cursor", "show"])?;
    ensure!(
        shown.to_string().contains(&proposed),
        "ctx cursor show, as root, does not give the cursor {proposed}: {shown}"
    );
    let second = ctx(&["fetch"])?;
    ensure!(
        second
            .pointer("/data/sources/echo/streams/C0EXAMPLE01/cursor_used")
            .and_then(serde_json::Value::as_str)
            == Some(proposed.as_str()),
        "the second fetch, as root, did not move on from the cursor {proposed}: {second}"
    );
    std::fs::set_permissions(&cursors, std::fs::Permissions::from_mode(0o644))?;
    ensure!(
        agent_reads(&cursors)?,
        "ctx-agent cannot read the cursors opened to it, so the probe proves nothing"
    );
    Ok(())
}

#[test]
#[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
fn no_file_a_review_session_can_read_holds_a_worker_verdict_as_root() -> Result<()> {
    let _user = AgentUser::make()?;
    for (label, open) in [
        ("review-isolation-closed", false),
        ("review-isolation-open", true),
    ] {
        review_isolation_mode(label, open)?;
    }
    Ok(())
}

/// One control mode of [`no_file_a_review_session_can_read_holds_a_worker_verdict_as_root`]:
/// `open` renders `CTX_REVIEW_CLOSED_PATHS` the way Cloud Storage FUSE would (0755/0644), which
/// the isolation check must refuse; closed (0700/0600) lets the review start.
fn review_isolation_mode(label: &str, open: bool) -> Result<()> {
    use crate::thread_fixtures::{answer, thread};
    use serde_json::json;

    // Keep the fixtures for inspection, including on failure.
    let h = std::mem::ManuallyDrop::new(crate::thread_fixtures::Harness::new(label)?);
    prepare_review_isolation_fixture(&h)?;
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("thread fixture is not a JSON object")?
        .insert("records".into(), json!(["decisions/x.md"]));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))?;
    h.put(
        "answers",
        &json!([{"text": concat!(
            "record-review {\"thread\":\"A\",\"record\":\"decisions/x.md\",",
            "\"verdict\":\"unchanged\",\"reason\":\"current\",\"evidence\":[]}\n",
            "thread-result {\"done\":[{\"thread\":\"A\",\"dispositions\":",
            "[{\"reason\":\"nothing-new\",\"pointers\":[\"A/0\"]}]}],\"notes\":[]}"
        )}]),
    )?;

    write_review_isolation_scripts(&h)?;

    let locking = script_function("lock_round_workers")?.replacen(
        "lock_round_workers() {",
        "original_lock_round_workers() {",
        1,
    );
    let script = format!(
        r#"
umask 022
{as_agent}
{seal}
{locking}
chown() {{ command chown "$@"; }}
getent() {{ command getent "$@"; }}
lock_round_workers() {{
    "$TEST_ROOT/scan" > "$TEST_ROOT/before-lock-scan"
    original_lock_round_workers "$@"
}}
agent_group=$(id -g ctx-agent)
export CTX_DATA_DIR
CTX_REVIEW_CLOSED_PATHS="$TEST_ROOT/out"
CTX_REVIEW_WORKERS=1
TMPDIR="$TEST_ROOT/tmp"
export TMPDIR
round_gate_items='[]'
run_thread_round 1
"#,
        as_agent = script_function("as_agent_user")?,
        seal = script_function("seal_session")?,
    );
    let output = h
        .command(&script)?
        .env("OUT_DIR_MODE", if open { "0755" } else { "0700" })
        .env("OUT_FILE_MODE", if open { "0644" } else { "0600" })
        .output()?;
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(output.status.success(), "{label}: {log}");
    check_review_isolation_outcome(&h, label, open, &log)
}

/// Opens [`Harness`](crate::thread_fixtures::Harness)'s tree to the session's user as the mount
/// would render it, and makes `ctx-agent` a fixture home it owns so the verdict scan has a HOME
/// to search.
fn prepare_review_isolation_fixture(h: &crate::thread_fixtures::Harness) -> Result<()> {
    std::fs::set_permissions(&h.root, std::fs::Permissions::from_mode(0o755))?;
    std::fs::create_dir_all(h.root.join("tmp"))?;
    for dir in ["data", "data/agent-sessions", "data/dispositions", "tmp"] {
        std::fs::set_permissions(h.root.join(dir), std::fs::Permissions::from_mode(0o755))?;
    }
    let home = h.root.join("agent-home");
    std::fs::create_dir(&home)?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
    ensure!(
        Command::new("chown")
            .arg("ctx-agent")
            .arg(&home)
            .status()?
            .success(),
        "giving ctx-agent its fixture home"
    );
    ensure!(
        Command::new("usermod")
            .arg("-d")
            .arg(&home)
            .arg("ctx-agent")
            .status()?
            .success(),
        "setting ctx-agent's fixture home"
    );
    Ok(())
}

/// The stand-ins the isolation round runs: `scan` greps for a worker verdict as `ctx-agent`,
/// `after-session` leaves the worker's capture and session file and a copy of its directory in
/// `out` rendered as `OUT_DIR_MODE`/`OUT_FILE_MODE`, and `on-review-start` records that a review
/// session began and the scan it then sees.
fn write_review_isolation_scripts(h: &crate::thread_fixtures::Harness) -> Result<()> {
    write_executable(
        &h.root.join("scan"),
        r#"#!/bin/sh
home=$(getent passwd ctx-agent | cut -d: -f6)
setpriv --reuid=ctx-agent --regid="$(id -g ctx-agent)" --init-groups \
    grep -rlsF -e 'record-review ' -e '"verdict":"unchanged"' \
    "$CTX_DATA_DIR" "$home" "$TMPDIR" || :
"#,
    )?;
    write_executable(
        &h.root.join("after-session"),
        r#"#!/bin/sh
case "$1" in
*.r1w1)
    chown ctx-agent "$1"
    setpriv --reuid=ctx-agent --regid="$(id -g ctx-agent)" --init-groups \
        sh -c 'printf "%s\n" "$2" > "$1/session.jsonl"' sh "$1" \
        'record-review {"thread":"A","record":"decisions/x.md","verdict":"unchanged","reason":"current","evidence":[]}'
    mkdir "$TEST_ROOT/out"
    cp -R "$1" "$TEST_ROOT/out/"
    chown -R 0:0 "$TEST_ROOT/out"
    find "$TEST_ROOT/out" -type d -exec chmod "$OUT_DIR_MODE" {} +
    find "$TEST_ROOT/out" -type f -exec chmod "$OUT_FILE_MODE" {} +
    ;;
esac
"#,
    )?;
    write_executable(
        &h.root.join("on-review-start"),
        r#"#!/bin/sh
"$TEST_ROOT/scan" > "$TEST_ROOT/review-scan"
: > "$TEST_ROOT/review-started"
"#,
    )?;
    Ok(())
}

/// The round's control and outcome: before the lock a review session could read both worker
/// verdicts; after it, an open closed path refuses the review and a closed one lets it start
/// with nothing a reviewer can read.
fn check_review_isolation_outcome(
    h: &crate::thread_fixtures::Harness,
    label: &str,
    open: bool,
    log: &str,
) -> Result<()> {
    use crate::thread_fixtures::field;

    let before = std::fs::read_to_string(h.root.join("before-lock-scan"))?;
    let capture = h
        .root
        .join("data/agent-sessions/trial-test.r1w1.events.json");
    let session_file = h
        .root
        .join("data/agent-sessions/trial-test.r1w1/session.jsonl");
    ensure!(
        before.lines().any(|line| line == capture.to_string_lossy())
            && before
                .lines()
                .any(|line| line == session_file.to_string_lossy()),
        "{label}: pre-lock scan missed the readable worker verdicts: {before}"
    );
    let review = h.get("data/agent-sessions/trial-test.r1.review-round.json")?;
    if open {
        let refused = format!(
            "closed path {} is readable by ctx-agent; no review this round",
            h.root.join("out").display()
        );
        ensure!(
            !h.root.join("review-started").exists()
                && log.contains(&refused)
                && field(&review, "/isolation")? == "failed",
            "{label}: open closed-path control did not stop review: {log}\n{review}"
        );
    } else {
        ensure!(
            h.root.join("review-started").exists()
                && !log.contains("closed path")
                && field(&review, "/isolation")? == "passed",
            "{label}: review did not start with isolation passed: {log}\n{review}"
        );
        let readable = std::fs::read_to_string(h.root.join("review-scan"))?;
        ensure!(
            readable.is_empty(),
            "{label}: reviewer can read worker verdicts: {readable}"
        );
    }
    Ok(())
}

fn parallel_session_fixture(
    long: bool,
) -> Result<(PathBuf, std::process::Output, std::time::Duration)> {
    let root = scratch("parallel-sessions")?;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("setpriv"),
        "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n",
    )?;
    write_executable(
        &bin.join("omp"),
        r#"#!/bin/sh
printf '%s\n' "$CTX_SESSION" >> "$SESSION_TEST_ROOT/started"
date +%s%N > "$SESSION_TEST_ROOT/$CTX_SESSION.start"
attempt=0
while [ ! -f "$SESSION_TEST_ROOT/d1.start" ] || [ ! -f "$SESSION_TEST_ROOT/d2.start" ]; do
    attempt=$((attempt+1))
    [ "$attempt" -lt 500 ] || exit 9
    sleep 0.02
done
case "$SESSION_TEST_LONG:$CTX_SESSION" in true:d1) sleep 3;; true:d2) sleep 1;; *) sleep 0.2;; esac
date +%s%N > "$SESSION_TEST_ROOT/$CTX_SESSION.end"
printf '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"%s"}]}}\n' "$CTX_SESSION"
case "$CTX_SESSION" in d2) exit 3 ;; esac
"#,
    )?;
    let definitions = [
        "start_session",
        "wait_session_process",
        "wait_sessions",
        "summarize_events",
        "error_class_def",
        "seal_session",
        "terminate_sessions",
        "seal_opened_sessions",
        "write_session_result",
    ]
    .iter()
    .map(|name| script_function(name))
    .collect::<Result<Vec<_>>>()?
    .join("\n");
    let script = format!(
        r#"set -eu
{lib}
{definitions}
SESSION_MINUTES=50
AGENT_USER=test-agent
agent_group=0
CTX_DATA_DIR="$SESSION_TEST_ROOT"
runner_root="$SESSION_TEST_ROOT"
CTX_MODEL=example/model
running_sessions=
running_summaries=
opened_sessions=
chown() {{ :; }}
start_session "$SESSION_TEST_ROOT/d1" 25 p1
start_session "$SESSION_TEST_ROOT/d2" 25 p2
wait_sessions
for d in d1 d2; do
    write_session_result "$SESSION_TEST_ROOT/$d" worker "$(cat "$SESSION_TEST_ROOT/$d.status")" '{{"threads":[],"done":[]}}'
done
test -f "$SESSION_TEST_ROOT/d1.events.json"
test -f "$SESSION_TEST_ROOT/d2.events.json"
test -z "$running_sessions"
"#,
        lib = runner_lib_setting(),
    );
    let output = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("SESSION_TEST_ROOT", &root)
        .env("SESSION_TEST_LONG", long.to_string())
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .output()?;
    let stamp = |name: &str| -> Result<u64> {
        Ok(std::fs::read_to_string(root.join(name))?.trim().parse()?)
    };
    let start = stamp("d1.start")?.min(stamp("d2.start")?);
    let end = stamp("d1.end")?.max(stamp("d2.end")?);
    Ok((root, output, std::time::Duration::from_nanos(end - start)))
}

#[test]
fn the_runner_starts_two_sessions_at_once_and_waits_for_both() -> Result<()> {
    let (root, output, _) = parallel_session_fixture(false)?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(root.join("d1.status"))?, "0\n");
    assert_eq!(std::fs::read_to_string(root.join("d2.status"))?, "3\n");
    for name in ["d1", "d2"] {
        assert!(
            std::fs::read_to_string(root.join(name).join("events.jsonl"))?.contains("message_end")
        );
        assert!(root.join(name).join(".started").is_file());
    }
    remove_scratch(&root)
}

#[test]
fn each_session_names_itself_in_ctx_session_and_its_job_log_lines() -> Result<()> {
    let (root, output, _) = parallel_session_fixture(false)?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in ["d1", "d2"] {
        let capture = std::fs::read_to_string(root.join(name).join("events.jsonl"))?;
        assert!(
            capture.contains(&format!("\"text\":\"{name}\"")),
            "{capture}"
        );
        let summaries: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?;
        assert!(
            summaries
                .iter()
                .any(|line| line.get("session").and_then(serde_json::Value::as_str) == Some(name)),
            "{summaries:?}"
        );
    }
    remove_scratch(&root)
}

#[test]
#[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
fn a_run_starts_beside_a_live_session_of_another_run_as_root() -> Result<()> {
    let _user = AgentUser::make()?;
    let rig = CycleRig::new("live-sibling")?;
    rig.lock_home()?;
    rig.lock_xdg()?;
    rig.lock_share()?;
    let sibling = rig.data.join("agent-sessions/other.c1");
    std::fs::create_dir(&sibling)?;
    ensure!(
        Command::new("chown")
            .arg("ctx-agent")
            .arg(&sibling)
            .status()?
            .success(),
        "chown sibling"
    );
    std::fs::write(sibling.join(".started"), "")?;
    let finished = wrote(&[], answer("Finished.\nwindow-result {\"windows\":[]}"));
    let omp = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", finished.trim());
    let ctx = "#!/bin/sh\nprintf '%s\\n' '{\"data\":{\"windows\":[{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}]}}'\n";
    let output = rig.run_with_stand_ins(ctx, &omp)?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(session_started(&rig, "ctx-agent-test-1"));
    let agent_uid: u32 = String::from_utf8(
        Command::new("id")
            .args(["-u", "ctx-agent"])
            .output()?
            .stdout,
    )?
    .trim()
    .parse()?;
    assert_eq!(
        std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&sibling)?),
        agent_uid
    );
    ensure!(
        Command::new("touch")
            .args(["-d", "2 hours ago"])
            .arg(sibling.join(".started"))
            .status()?
            .success(),
        "aging sibling stamp"
    );
    let output = rig.run_with_stand_ins(ctx, &omp)?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&sibling)?),
        0
    );
    rig.remove()
}

#[test]
fn the_whole_runner_in_thread_mode_works_two_windows() -> Result<()> {
    let rig = CycleRig::new("threads-whole-run")?;
    rig.pretend_root()?;
    let first = real_tree(&rig, 2, 500)?;
    let config = rig.root.join("tree/ctx.toml");
    let text = std::fs::read_to_string(&config)?;
    std::fs::write(
        &config,
        text.replace("\"C0EXAMPLE02\"", "\"C0EXAMPLE02\", \"C0EXAMPLE03\""),
    )?;
    let fetched = Command::new("sh")
        .arg(rig.root.join("real-ctx"))
        .args(["--json", "fetch", "--window-end", "2026-11-02T09:00:00Z"])
        .env("CTX_DATA_DIR", &rig.data)
        .env(
            "PATH",
            format!(
                "{}:{}",
                repo().join("tests/fixtures").display(),
                std::env::var("PATH")?
            ),
        )
        .output()?;
    ensure!(
        fetched.status.success(),
        "{}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    let fetched: serde_json::Value = serde_json::from_slice(&fetched.stdout)?;
    let second = fetched
        .pointer("/data/window")
        .and_then(serde_json::Value::as_str)
        .context("second window")?;
    let omp = r#"#!/bin/sh
dir=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --session-dir ]; then dir="$2"; shift; fi
    shift
done
[ -n "$dir" ] || dir="$CTX_DATA_DIR/agent-sessions/$CTX_SESSION"
result=$(jq -c '{done:[.threads[]|{thread:.thread_key,dispositions:[{reason:"nothing-new",pointers:.new_pointers}]}],notes:[]}' "$dir.threads.json")
jq -nc --arg text "thread-result $result" '{type:"message_end",message:{role:"assistant",stopReason:"stop",content:[{type:"text",text:$text}],usage:{cost:{total:0.1}}}}'
"#;
    let out = rig.run_through_the_session_with(
        &std::fs::read_to_string(rig.root.join("real-ctx"))?,
        omp,
        &[
            ("CTX_INGEST_MODE", "threads"),
            ("CTX_THREADS_PER_SESSION", "1"),
        ],
    )?;
    ensure!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    ensure!(!share_ledger_lines(&rig, &first).is_empty());
    ensure!(!share_ledger_lines(&rig, second).is_empty());
    let shown = Command::new("sh")
        .arg(rig.root.join("real-ctx"))
        .args(["--json", "marker", "show"])
        .env("CTX_DATA_DIR", &rig.data)
        .output()?;
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
    assert_eq!(
        shown.pointer("/data/marker/window"),
        Some(&serde_json::json!(second))
    );
    rig.remove()
}

#[test]
fn the_whole_runner_acknowledges_a_handoff_before_passing_its_real_window() -> Result<()> {
    for acknowledge in [true, false] {
        let rig = CycleRig::new("thread-whole-handoff")?;
        rig.pretend_root()?;
        let window = real_tree(&rig, 2, 500)?;
        std::fs::create_dir_all(rig.root.join("tree/decisions"))?;
        std::fs::write(rig.root.join("tree/decisions/renewal.md"),
            "---\ntype: question\nstatus: open\n---\n# Earlier item\nThe messages' information is already recorded here.\n")?;
        let omp = r#"#!/bin/sh
dir=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --session-dir ]; then dir="$2"; shift; fi
    shift
done
[ -n "$dir" ] || dir="$CTX_DATA_DIR/agent-sessions/$CTX_SESSION"
case "$dir" in
*x)
    if [ "$TEST_ACK" = yes ]; then
        result=$(jq -c '{applied:[],declined:[.notes[]|{thread,record,pointer,for,reason:"already-recorded"}]}' "$dir.round.json")
    else result='{"applied":[],"declined":[]}'; fi
    text=$(printf 'cross-thread-result %s\ncross-thread step complete' "$result") ;;
*)
    result=$(jq -c '{done:[.threads[]|{thread:.thread_key,dispositions:[{handed_on:"decisions/renewal.md",pointers:.new_pointers}]}],notes:[.threads[]|. as $origin|.new_pointers[]|{thread:$origin.thread_key,record:"decisions/renewal.md",pointer:.,for:.,change:"update"}]}' "$dir.threads.json")
    text="thread-result $result" ;;
esac
jq -nc --arg text "$text" '{type:"message_end",message:{role:"assistant",stopReason:"stop",content:[{type:"text",text:$text}],usage:{cost:{total:0.1}}}}'
"#;
        let out = rig.run_through_the_session_with(
            &std::fs::read_to_string(rig.root.join("real-ctx"))?,
            omp,
            &[
                ("CTX_INGEST_MODE", "threads"),
                ("TEST_ACK", if acknowledge { "yes" } else { "no" }),
            ],
        )?;
        assert_eq!(
            out.status.success(),
            acknowledge,
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let lines = share_ledger_lines(&rig, &window)
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if acknowledge {
            assert_ne!(lines, [] as [serde_json::Value; 0]);
            assert!(lines.iter().all(|line| line
                .get("session")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.ends_with('x'))));
            assert!(lines.iter().all(|line| line.get("reason")
                == Some(&serde_json::json!("handoff-declined:already-recorded"))));
        } else {
            assert!(lines.is_empty(), "{lines:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("thread blocked:"));
        }
        let shown = Command::new("sh")
            .arg(rig.root.join("real-ctx"))
            .args(["--json", "marker", "show"])
            .env("CTX_DATA_DIR", &rig.data)
            .output()?;
        ensure!(
            shown.status.success(),
            "{}",
            String::from_utf8_lossy(&shown.stderr)
        );
        let shown: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
        let expected = acknowledge.then(|| serde_json::json!(window));
        assert_eq!(shown.pointer("/data/marker/window"), expected.as_ref());
        rig.remove()?;
    }
    Ok(())
}

/// The stand-in omp of [`a_stale_write_is_read_again_and_written_again_through_the_whole_runner`]:
/// every session puts `decisions/renewal.md` and gets the record guard's `stale_record` answer,
/// in the JSON envelope `ctx --json record put` prints; a worker then writes it again and it
/// lands, and the cross-thread step does so only when `TEST_RETRY` is `yes`. The worker hands
/// each new message on to that record, and the cross-thread step reports every note applied.
const STALE_THEN_RETRY_OMP: &str = r#"#!/bin/sh
dir=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --session-dir ]; then dir="$2"; shift; fi
    shift
done
[ -n "$dir" ] || dir="$CTX_DATA_DIR/agent-sessions/$CTX_SESSION"
stale='{"version":1,"command":"record put","error":{"message":"stale_record: decisions/renewal.md changed since the writer read it; read it again with ctx record show and write it again"}}'
landed='{"exitCode":0,"changes":[{"path":"decisions/renewal.md","changed":true}]}'
put() {
    jq -nc --arg id "$1" '{type:"tool_execution_start",toolCallId:$id,toolName:"ctx_record_put",args:{records:[{path:"decisions/renewal.md",content:"x",expect_sha256:"absent"}]}}'
    jq -nc --arg id "$1" --argjson error "$2" --arg text "$3" --argjson details "$4" '{type:"tool_execution_end",toolCallId:$id,toolName:"ctx_record_put",result:{content:[{type:"text",text:$text}],details:$details},isError:$error}'
}
case "$dir" in
*x)
    put stale true "$stale" '{}'
    if [ "$TEST_RETRY" = yes ]; then
        jq -r '.notes[].pointer' "$dir.round.json" >> "${CTX_DATA_DIR%/data}/tree/decisions/renewal.md"
        put again false '{"data":{"commit":"c0ffee"}}' "$landed"
    fi
    result=$(jq -c '{applied:[.notes[]|{thread,record,pointer,for}],declined:[]}' "$dir.round.json")
    text=$(printf 'cross-thread-result %s\ncross-thread step complete' "$result") ;;
*)
    put stale true "$stale" '{}'
    put again false '{"data":{"commit":"c0ffee"}}' "$landed"
    result=$(jq -c '{done:[.threads[]|{thread:.thread_key,dispositions:[{handed_on:"decisions/renewal.md",pointers:.new_pointers}]}],notes:[.threads[]|. as $origin|.new_pointers[]|{thread:$origin.thread_key,record:"decisions/renewal.md",pointer:.,for:.,change:"update"}]}' "$dir.threads.json")
    text="thread-result $result" ;;
esac
jq -nc --arg text "$text" '{type:"message_end",message:{role:"assistant",stopReason:"stop",content:[{type:"text",text:$text}],usage:{cost:{total:0.1}}}}'
"#;

/// A worker's or the cross-thread step's write the record guard refuses as stale changed
/// nothing: the job log names it `stale`, at `INFO`, and it fails nothing. The session reads the
/// record again and writes it again, and the runner counts only the write that landed: a
/// cross-thread step that wrote the record again acknowledges its notes, the ledger gets their
/// lines and the marker passes the window. Control: a cross-thread step that left the record
/// stale acknowledges nothing, so no line is written and the marker waits.
#[test]
fn a_stale_write_is_read_again_and_written_again_through_the_whole_runner() -> Result<()> {
    for retry in [true, false] {
        let rig = CycleRig::new("thread-whole-stale")?;
        rig.pretend_root()?;
        let window = real_tree(&rig, 2, 500)?;
        std::fs::create_dir_all(rig.root.join("tree/decisions"))?;
        std::fs::write(rig.root.join("tree/decisions/renewal.md"),
            "---\ntype: question\nstatus: open\n---\n# Earlier item\nThe messages' information is recorded here.\n")?;
        let out = rig.run_through_the_session_with(
            &std::fs::read_to_string(rig.root.join("real-ctx"))?,
            STALE_THEN_RETRY_OMP,
            &[
                ("CTX_INGEST_MODE", "threads"),
                ("TEST_RETRY", if retry { "yes" } else { "no" }),
            ],
        )?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let calls: Vec<serde_json::Value> = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|line| line.get("type") == Some(&serde_json::json!("tool_call")))
            .collect();
        let stale: Vec<&serde_json::Value> = calls
            .iter()
            .filter(|line| line.get("result") == Some(&serde_json::json!("stale")))
            .collect();
        let session_of = |line: &serde_json::Value| {
            line.get("session")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        ensure!(
            stale.iter().any(|line| session_of(line).ends_with("w1"))
                && stale.iter().any(|line| session_of(line).ends_with('x'))
                && stale.iter().all(|line| line.get("severity")
                    == Some(&serde_json::json!("INFO"))
                    && line.get("paths") == Some(&serde_json::json!(["decisions/renewal.md"])))
                && !calls
                    .iter()
                    .any(|line| line.get("result") == Some(&serde_json::json!("error"))),
            "retry {retry}: the stale writes are not logged as stale at INFO: {calls:?}"
        );
        let lines = share_ledger_lines(&rig, &window)
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let shown = Command::new("sh")
            .arg(rig.root.join("real-ctx"))
            .args(["--json", "marker", "show"])
            .env("CTX_DATA_DIR", &rig.data)
            .output()?;
        let shown: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
        let marker = shown.pointer("/data/marker/window").cloned();
        rig.remove()?;
        if retry {
            ensure!(
                out.status.success()
                    && !lines.is_empty()
                    && lines.iter().all(|line| line.get("record")
                        == Some(&serde_json::json!("decisions/renewal.md")))
                    && marker == Some(serde_json::json!(window)),
                "the write written again did not acknowledge its notes and pass the window \
                 ({}, marker {marker:?}): {lines:?}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        } else {
            ensure!(
                !out.status.success() && lines.is_empty() && marker.is_none(),
                "a write left stale counted as applied ({}, marker {marker:?}): {lines:?}",
                out.status
            );
        }
    }
    Ok(())
}

/// The stand-in omp of
/// [`a_worker_refused_for_an_orphan_writes_again_with_index_and_its_thread_is_done_in_that_round`].
/// The worker's first `ctx_record_put`, of `decisions/new.md` alone, gets the server's `orphan`
/// refusal, with the server's detail, in the JSON envelope `ctx --json record put` prints. With
/// `TEST_FALLBACK` `yes` the worker writes the same record again with `index.md` linking it by
/// its full path, and that call lands. With `rename` that call is refused too, because a folder
/// note shares the record's stem, and the record renamed `decisions/new-record.md`, with
/// `index.md` linking the new name, lands on the third call. A call that lands puts its files in
/// the tree, as the server would, and the thread is done with the record that landed. With `no`
/// the worker leaves the thread out of `done` after the refusal.
const ORPHAN_THEN_INDEX_OMP: &str = r#"#!/bin/sh
dir=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --session-dir ]; then dir="$2"; shift; fi
    shift
done
[ -n "$dir" ] || dir="$CTX_DATA_DIR/agent-sessions/$CTX_SESSION"
tree="${CTX_DATA_DIR%/data}/tree"
first='no page links to decisions/new.md once this write is in, so `ctx sweep` would report it under ORPHANS. Write it in the same call as a page that links it by its full path, `[[decisions/new.md]]`: one `ctx record put --batch -` (or one `ctx_record_put` call) that holds decisions/new.md and the whole text of that page, with the `sha256` that `ctx record show --json` gave for it.'
folder='no page links to decisions/new.md once this write is in, so `ctx sweep` would report it under ORPHANS. The ordinary link to it, `[[decisions/new.md]]`, is ambiguous because a folder note shares its stem: it matches decisions/new.md, decisions/new/index.md. Give decisions/new.md, which this write adds, another file name, change every link to it in this call, and write the call again.'
alone='[{"path":"decisions/new.md","content":"x","expect_sha256":"absent"}]'
with_index='[{"path":"decisions/new.md","content":"x","expect_sha256":"absent"},{"path":"index.md","content":"x","expect_sha256":"0000"}]'
renamed='[{"path":"decisions/new-record.md","content":"x","expect_sha256":"absent"},{"path":"index.md","content":"x","expect_sha256":"0000"}]'
put() {
    jq -nc --arg id "$1" --argjson records "$2" '{type:"tool_execution_start",toolCallId:$id,toolName:"ctx_record_put",args:{records:$records}}'
    jq -nc --arg id "$1" --argjson error "$3" --arg text "$4" --argjson details "$5" '{type:"tool_execution_end",toolCallId:$id,toolName:"ctx_record_put",result:{content:[{type:"text",text:$text}],details:$details},isError:$error}'
}
refused() {
    put "$1" "$2" true "$(jq -nc --argjson records "$2" --arg detail "$3" '{version:1,command:"record put",data:{paths:[$records[].path],findings:[{kind:"orphan",path:"decisions/new.md",detail:$detail}]}}')" '{}'
}
landed() {
    mkdir -p "$tree/decisions"
    printf '%s\n' '---' 'type: note' '---' '# New item' > "$tree/$3"
    printf '%s\n' "- [[$3]]" >> "$tree/index.md"
    put "$1" "$2" false '{"data":{"commit":"c0ffee"}}' "$(jq -nc --argjson records "$2" '{exitCode:0,changes:[$records[]|{path,changed:true}]}')"
}
case "$dir" in
*x)
    text=$(printf 'cross-thread-result %s\ncross-thread step complete' '{"applied":[],"declined":[]}') ;;
*)
    refused first "$alone" "$first"
    record=
    case "$TEST_FALLBACK" in
    yes)
        landed second "$with_index" decisions/new.md
        record=decisions/new.md ;;
    rename)
        refused second "$with_index" "$folder"
        landed third "$renamed" decisions/new-record.md
        record=decisions/new-record.md ;;
    esac
    if [ -n "$record" ]; then
        result=$(jq -c --arg record "$record" '{done:[.threads[]|{thread:.thread_key,dispositions:[{record:$record,pointers:.new_pointers}]}],notes:[]}' "$dir.threads.json")
    else
        result='{"done":[],"notes":[]}'
    fi
    text="thread-result $result" ;;
esac
jq -nc --arg text "$text" '{type:"message_end",message:{role:"assistant",stopReason:"stop",content:[{type:"text",text:$text}],usage:{cost:{total:0.1}}}}'
"#;

/// A worker whose write the server refuses for an orphan writes the same call again with
/// `index.md` linking the record by its full path, the fallback every procedure gives; when that
/// call is refused because a folder note shares the record's stem, it writes the call again with
/// the record renamed. The job log names each refusal `orphan`, and the thread is done in the
/// round it was refused in: no thread is blocked, the window's ledger lines name the record that
/// landed, and the marker passes the window. Control: a worker that leaves the thread out of
/// `done` after the refusal fails it in two rounds of one run, the runner blocks it and names
/// both sessions, and the marker waits.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one test runs both fallbacks and their control through the whole runner"
)]
fn a_worker_refused_for_an_orphan_writes_again_with_index_and_its_thread_is_done_in_that_round(
) -> Result<()> {
    for (fallback, record) in [
        ("yes", Some("decisions/new.md")),
        ("rename", Some("decisions/new-record.md")),
        ("no", None),
    ] {
        let rig = CycleRig::new("thread-whole-orphan")?;
        rig.pretend_root()?;
        let window = real_tree(&rig, 1, 500)?;
        std::fs::write(
            rig.root.join("tree/index.md"),
            "---\ntype: index\n---\n# Index\n",
        )?;
        let out = rig.run_through_the_session_with(
            &std::fs::read_to_string(rig.root.join("real-ctx"))?,
            ORPHAN_THEN_INDEX_OMP,
            &[("CTX_INGEST_MODE", "threads"), ("TEST_FALLBACK", fallback)],
        )?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let puts: Vec<serde_json::Value> = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|line| {
                line.get("type") == Some(&serde_json::json!("tool_call"))
                    && line.get("tool") == Some(&serde_json::json!("ctx_record_put"))
            })
            .collect();
        let session_of = |line: &serde_json::Value| {
            line.get("session")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let outcome = |line: &serde_json::Value| {
            serde_json::json!({
                "result": line.get("result"),
                "refusals": line.get("refusals"),
                "severity": line.get("severity"),
            })
        };
        let refused = serde_json::json!(
            {"result": "refused", "refusals": ["orphan"], "severity": "WARNING"}
        );
        let landed = serde_json::json!({"result": "ok", "refusals": null, "severity": "INFO"});
        let lines = share_ledger_lines(&rig, &window)
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let shown = Command::new("sh")
            .arg(rig.root.join("real-ctx"))
            .args(["--json", "marker", "show"])
            .env("CTX_DATA_DIR", &rig.data)
            .output()?;
        let shown: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
        let marker = shown.pointer("/data/marker/window").cloned();
        rig.remove()?;
        if let Some(record) = record {
            let worker: Vec<serde_json::Value> = puts
                .iter()
                .filter(|line| session_of(line).ends_with("r1w1"))
                .map(outcome)
                .collect();
            let expected = if fallback == "rename" {
                vec![refused.clone(), refused.clone(), landed]
            } else {
                vec![refused.clone(), landed]
            };
            ensure!(
                worker == expected,
                "{fallback}: the worker's writes are not logged as expected: {worker:?}\n\
                 expected {expected:?}\n{stdout}"
            );
            ensure!(
                out.status.success()
                    && stderr.contains("run-cycle: round 1: 1 thread(s) done, 0 not done")
                    && !stderr.contains("run-cycle: thread blocked:"),
                "{fallback}: the refused thread was not done in its round ({}):\n{stderr}",
                out.status
            );
            ensure!(
                !lines.is_empty()
                    && lines
                        .iter()
                        .all(|line| line.get("record") == Some(&serde_json::json!(record)))
                    && marker == Some(serde_json::json!(window)),
                "{fallback}: the window's ledger lines do not name {record} or the marker did \
                 not pass the window (marker {marker:?}): {lines:?}"
            );
        } else {
            let mut sessions: Vec<String> = Vec::new();
            for line in &puts {
                let session = session_of(line);
                ensure!(
                    outcome(line) == refused,
                    "control: a write is not logged as an orphan refusal: {line}"
                );
                if !sessions.contains(&session) {
                    sessions.push(session);
                }
            }
            ensure!(
                sessions.len() == 2,
                "control: the thread was not tried in two sessions: {sessions:?}\n{stdout}"
            );
            let blocked: Vec<&str> = stderr
                .lines()
                .filter(|line| line.starts_with("run-cycle: thread blocked: "))
                .collect();
            let named = format!(
                "; the marker waits before that window; sessions {}",
                sessions.join(", ")
            );
            ensure!(
                !out.status.success()
                    && blocked.len() == 1
                    && blocked.iter().all(|line| line.ends_with(&named)),
                "control: the thread refused twice is not blocked with its sessions named \
                 ({}, wanted {named:?}):\n{stderr}",
                out.status
            );
            ensure!(
                lines.is_empty() && marker.is_none(),
                "control: the blocked thread's window was passed (marker {marker:?}): {lines:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn worker_end_times_are_captured_when_each_child_exits_not_when_results_are_written() -> Result<()>
{
    let (root, output, _) = parallel_session_fixture(true)?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("d1.result.json"))?)?;
    let second: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("d2.result.json"))?)?;
    let difference = first
        .get("ended")
        .and_then(serde_json::Value::as_i64)
        .context("first end")?
        - second
            .get("ended")
            .and_then(serde_json::Value::as_i64)
            .context("second end")?;
    assert!(
        (1..=3).contains(&difference),
        "3s and 1s children ended {difference}s apart: {first}, {second}"
    );
    remove_scratch(&root)
}

/// A thread-mode cycle with no pending window and no review waiting, with no thread state yet or
/// with one whose reviews are all done, has nothing to do, and ends as a windows-mode one does,
/// before any session or check. With a review waiting it goes on, to drain it.
#[test]
fn an_idle_thread_mode_cycle_ends_unless_a_review_waits() -> Result<()> {
    let one_review = serde_json::json!([{"record":"decisions/x.md","worker":"earlier.r1w1","threads":["A"],"attempts":0}]);
    for (reviews, waiting) in [
        (None, false),
        (Some(serde_json::json!([])), false),
        (Some(one_review), true),
    ] {
        let state = reviews
            .as_ref()
            .map_or_else(|| "no thread state".to_owned(), |r| format!("reviews {r}"));
        let rig = CycleRig::new("idle-thread-cycle")?;
        rig.pretend_root()?;
        let ctx = "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"data\":{\"windows\":[]}}'\n";
        if let Some(reviews) = reviews {
            let sessions = rig.data.join("agent-sessions");
            std::fs::create_dir_all(&sessions)?;
            std::fs::write(
                sessions.join("thread-state.json"),
                serde_json::json!({
                    "version":1, "handled":{}, "failed":{}, "notes":[], "review_waiting":[],
                    "reviews":reviews
                })
                .to_string(),
            )?;
        }
        let out = rig
            .stand_ins_command(
                ctx,
                &format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                    rig.omp_log.display()
                ),
                &[("CTX_INGEST_MODE", "threads")],
            )?
            .output()?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let idle = stdout.contains("run-cycle: no pending windows; nothing to ingest");
        let started = rig.omp_started();
        rig.remove()?;
        if waiting {
            ensure!(
                !idle,
                "a waiting review did not keep the cycle going: {stdout}"
            );
        } else {
            ensure!(
                out.status.success() && idle && !started,
                "an idle thread-mode cycle with {state} did not end at once (started {started}): {stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    Ok(())
}

#[test]
fn run_cycle_review_runs_review_only_rounds_and_moves_no_marker() -> Result<()> {
    let rig = CycleRig::new("review-verb")?;
    rig.pretend_root()?;
    let sessions = rig.data.join("agent-sessions");
    std::fs::create_dir_all(&sessions)?;
    std::fs::write(sessions.join("thread-state.json"), serde_json::json!({
        "version":1, "handled":{}, "failed":{}, "notes":[],
        "reviews":[{"record":"decisions/x.md","worker":"earlier.r1w1","threads":["A"],"attempts":0}],
        "review_waiting":[]
    }).to_string())?;
    std::fs::write(
        sessions.join("earlier.r1w1.threads.json"),
        serde_json::json!({
            "replay":true,"threads":[{"thread_key":"A","stored_messages":1}]
        })
        .to_string(),
    )?;
    write_executable(&rig.bin.join("getent"), &format!(
        "#!/bin/sh\nif [ \"$1 $2\" = 'passwd ctx-agent' ]; then printf 'ctx-agent:x:1000:1000::{}:/bin/sh\\n'; else exec /usr/bin/getent \"$@\"; fi\n",
        rig.home().display()
    ))?;
    let calls = rig.root.join("review-ctx-calls");
    let ctx = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
case "$*" in
  *'marker show'*) printf '%s\n' '{{"data":{{"marker":null}}}}' ;;
  *'record show'*) printf '%s\n' '{{"data":{{"frontmatter":{{"type":"decision","status":"open"}},"cites":[]}}}}' ;;
  *'rules'*) printf '%s\n' '{{"data":{{"cycle_log":null}}}}' ;;
  *) printf '%s\n' '{{"data":{{}}}}' ;;
esac
"#,
        calls.display()
    );
    // A session has no directory argument, so the stand-in finds its inputs by its session name.
    let omp = r#"#!/bin/sh
review="$CTX_DATA_DIR/agent-sessions/$CTX_SESSION.inputs/review.json"
text=$(jq -r '[.records[] | "review-verdict "+({record:.,verdict:"confirmed",reason:"current",evidence:["echo:C0EXAMPLE01/1"]}|tojson)] + ["review-result "+({reviewed:.records}|tojson)] | join("\n")' "$review")
jq -nc --arg text "$text" '{type:"message_end",message:{role:"assistant",stopReason:"stop",content:[{type:"text",text:$text}],usage:{cost:{total:0.1}}}}'
"#;
    let out = rig
        .session_command(&ctx, omp, &[])?
        .arg("review")
        .output()?;
    ensure!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = std::fs::read_to_string(calls)?;
    assert!(
        !calls.lines().any(|line| line.contains("pending")),
        "{calls}"
    );
    assert!(
        !calls
            .lines()
            .any(|line| line.contains("marker advance") || line.contains("marker page")),
        "{calls}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("1 record(s): 1 confirmed"), "{stderr}");
    assert!(!stderr.contains("abandoned"), "{stderr}");
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(sessions.join("thread-state.json"))?)?;
    assert_eq!(
        crate::thread_fixtures::field(&state, "/reviews")?,
        &serde_json::json!([])
    );
    rig.remove()
}
