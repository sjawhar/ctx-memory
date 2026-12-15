//! Per-server process supervision for integration tests on Linux.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};

const CONTROL_ENV: &str = "CTX_TEST_SUPERVISOR_FD";

/// The stream the real server receives; the helper's own test-harness output is separate.
pub enum Output {
    Inherit,
    Piped,
    File(File),
}

#[derive(Serialize, Deserialize)]
struct Launch {
    program: Vec<u8>,
    args: Vec<Vec<u8>>,
    environment: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    directory: Option<Vec<u8>>,
    stdin: RawFd,
    stdout: RawFd,
    stderr: RawFd,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Launch(Launch),
    Status,
    Probe,
    Terminate,
    Force,
    Close,
}

#[derive(Serialize, Deserialize)]
enum Response {
    Started(u32),
    Status(Option<i32>),
    Ack,
    Error(String),
}

fn send<T: Serialize>(stream: &mut UnixStream, message: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *stream, message).map_err(io::Error::other)?;
    stream.write_all(b"\n")
}

fn receive<T: for<'de> Deserialize<'de>>(
    reader: &mut BufReader<UnixStream>,
) -> io::Result<Option<T>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(io::Error::other)
}

fn duplicate(fd: RawFd) -> io::Result<File> {
    let duplicated = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if duplicated < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(duplicated) })
}

fn stream(output: Output, inherited: RawFd) -> io::Result<(Option<File>, File)> {
    match output {
        Output::Inherit => Ok((None, duplicate(inherited)?)),
        Output::File(file) => Ok((None, file)),
        Output::Piped => {
            let mut fds = [0; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((Some(unsafe { File::from_raw_fd(fds[0]) }), unsafe {
                File::from_raw_fd(fds[1])
            }))
        }
    }
}

fn command_launch(command: &Command, stdin: RawFd, stdout: RawFd, stderr: RawFd) -> Launch {
    let bytes = |value: &OsStr| value.as_bytes().to_vec();
    let mut environment: Vec<_> = command
        .get_envs()
        .map(|(name, value)| (bytes(name), value.map(bytes)))
        .collect();
    if !environment
        .iter()
        .any(|(name, _)| name == CONTROL_ENV.as_bytes())
    {
        environment.push((
            CONTROL_ENV.as_bytes().to_vec(),
            std::env::var_os(CONTROL_ENV).map(|value| bytes(&value)),
        ));
    }
    Launch {
        program: bytes(command.get_program()),
        args: command.get_args().map(bytes).collect(),
        environment,
        directory: command
            .get_current_dir()
            .map(|path| bytes(path.as_os_str())),
        stdin,
        stdout,
        stderr,
    }
}

/// The server PID and streams, backed by a private helper which owns its process tree.
pub struct ServerChild {
    pub stdout: Option<File>,
    pub stderr: Option<File>,
    pid: u32,
    status: Option<ExitStatus>,
    input: UnixStream,
    replies: BufReader<UnixStream>,
    helper: Option<Child>,
    started: bool,
}

impl ServerChild {
    pub fn spawn(command: &mut Command, stdout: Output, stderr: Output) -> Result<Self> {
        Self::spawn_with_group(command, stdout, stderr, true)
    }

    /// Negative control for the runner-process-group regression.
    #[cfg(test)]
    pub fn spawn_without_group(
        command: &mut Command,
        stdout: Output,
        stderr: Output,
    ) -> Result<Self> {
        Self::spawn_with_group(command, stdout, stderr, false)
    }

    fn spawn_with_group(
        command: &mut Command,
        stdout: Output,
        stderr: Output,
        separate_group: bool,
    ) -> Result<Self> {
        let stdin = duplicate(libc::STDIN_FILENO).context("duplicating server stdin")?;
        let (stdout, stdout_write) = stream(stdout, libc::STDOUT_FILENO)?;
        let (stderr, stderr_write) = stream(stderr, libc::STDERR_FILENO)?;
        let (control, helper_control) =
            UnixStream::pair().context("creating supervisor channel")?;
        let replies = BufReader::new(control.try_clone()?);
        control.set_read_timeout(Some(Duration::from_secs(360)))?;
        let descriptor = helper_control.as_raw_fd();
        let inherited = [
            descriptor,
            stdin.as_raw_fd(),
            stdout_write.as_raw_fd(),
            stderr_write.as_raw_fd(),
        ];
        let launch = command_launch(command, inherited[1], inherited[2], inherited[3]);
        let name = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        let mut helper = Command::new(std::env::current_exe()?);
        helper
            .args([
                "--ignored",
                "--exact",
                &format!("{name}::supervisor_entry"),
                "--nocapture",
            ])
            .env(CONTROL_ENV, descriptor.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if separate_group {
            helper.process_group(0);
        }
        // Only fcntl runs after fork and before exec. The descriptors are private to this launch.
        unsafe {
            helper.pre_exec(move || {
                for fd in inherited {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let process = helper.spawn().context("starting server supervisor")?;
        drop(helper_control);
        drop((stdin, stdout_write, stderr_write));
        let mut child = Self {
            stdout,
            stderr,
            pid: 0,
            status: None,
            input: control,
            replies,
            helper: Some(process),
            started: false,
        };
        match child.exchange(&Request::Launch(launch))? {
            Response::Started(pid) => {
                child.pid = pid;
                child.started = true;
                Ok(child)
            }
            Response::Error(error) => Err(anyhow!(error)),
            _ => bail!("the server supervisor sent an invalid startup reply"),
        }
    }

    #[cfg(test)]
    pub fn supervisor_id(&self) -> Option<u32> {
        self.helper.as_ref().map(Child::id)
    }

    fn exchange(&mut self, request: &Request) -> io::Result<Response> {
        send(&mut self.input, request)?;
        receive(&mut self.replies)?
            .ok_or_else(|| io::Error::other("server supervisor disconnected"))
    }

    pub fn id(&self) -> u32 {
        self.pid
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        match self.exchange(&Request::Status)? {
            Response::Status(status) => {
                self.status = status.map(ExitStatus::from_raw);
                Ok(self.status)
            }
            Response::Error(error) => Err(io::Error::other(error)),
            _ => Err(io::Error::other("invalid server status reply")),
        }
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn terminate(&mut self) -> io::Result<()> {
        match self.exchange(&Request::Terminate)? {
            Response::Ack => Ok(()),
            Response::Error(error) => Err(io::Error::other(error)),
            _ => Err(io::Error::other("invalid termination reply")),
        }
    }

    /// Kills the server without graceful shutdown, then reaps its descendants.
    pub fn force_stop(&mut self) -> io::Result<()> {
        match self.exchange(&Request::Force)? {
            Response::Ack => {
                if self.try_wait()?.is_none() {
                    return Err(io::Error::other("forced server did not exit"));
                }
                Ok(())
            }
            Response::Error(error) => Err(io::Error::other(error)),
            _ => Err(io::Error::other("invalid forced-stop reply")),
        }
    }

    /// Test-only observation: see server exit before asking the supervisor to clean its orphans.
    pub fn probe(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.exchange(&Request::Probe)? {
            Response::Status(status) => Ok(status.map(ExitStatus::from_raw)),
            Response::Error(error) => Err(io::Error::other(error)),
            _ => Err(io::Error::other("invalid server probe reply")),
        }
    }

    pub fn stop(&mut self) {
        self.stop_after(Duration::from_secs(360));
    }

    pub fn stop_after(&mut self, grace: Duration) {
        if !self.started || self.helper.is_none() {
            return;
        }
        if let Err(error) = self.terminate() {
            eprintln!("cannot terminate test server {}: {error}", self.pid);
        }
        let deadline = Instant::now() + grace;
        loop {
            match self.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) => break,
                Err(error) => {
                    eprintln!("cannot wait for test server {}: {error}", self.pid);
                    break;
                }
            }
        }
        match self.exchange(&Request::Force) {
            Ok(Response::Ack) => {}
            Ok(Response::Error(error)) => {
                eprintln!("cannot force test server {} to stop: {error}", self.pid);
            }
            Ok(_) => eprintln!("invalid forced-stop reply for test server {}", self.pid),
            Err(error) => eprintln!("cannot force test server {} to stop: {error}", self.pid),
        }
        if let Err(error) = self.try_wait() {
            eprintln!("cannot collect test server {}: {error}", self.pid);
        }
    }
}

impl Drop for ServerChild {
    fn drop(&mut self) {
        if self.started {
            if let Err(error) = self.force_stop() {
                eprintln!("cannot force test server {} to stop: {error}", self.pid);
            }
            match self.exchange(&Request::Close) {
                Ok(Response::Ack) => {}
                Ok(Response::Error(error)) => {
                    eprintln!("cannot close test server supervisor: {error}");
                }
                Ok(_) => eprintln!("invalid close reply from test server supervisor"),
                Err(error) => eprintln!("cannot close test server supervisor: {error}"),
            }
        }
        let _ = self.input.shutdown(std::net::Shutdown::Both);
        if let Some(mut helper) = self.helper.take() {
            match helper.wait() {
                Ok(status) if !status.success() => {
                    eprintln!("test server supervisor stopped with {status}");
                }
                Ok(_) => {}
                Err(error) => eprintln!("cannot reap test server supervisor: {error}"),
            }
        }
    }
}

fn raw_file(fd: RawFd) -> Result<File> {
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error()).context("securing inherited server descriptor");
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn make_command(launch: Launch) -> Result<Command> {
    let mut command = Command::new(OsString::from_vec(launch.program));
    command.args(launch.args.into_iter().map(OsString::from_vec));
    for (name, value) in launch.environment {
        let name = OsString::from_vec(name);
        if let Some(value) = value {
            command.env(name, OsString::from_vec(value));
        } else {
            command.env_remove(name);
        }
    }
    if let Some(directory) = launch.directory {
        command.current_dir(PathBuf::from(OsString::from_vec(directory)));
    }
    command
        .stdin(Stdio::from(raw_file(launch.stdin)?))
        .stdout(Stdio::from(raw_file(launch.stdout)?))
        .stderr(Stdio::from(raw_file(launch.stderr)?));
    Ok(command)
}

fn children() -> Result<Vec<u32>> {
    let mut pids = Vec::new();
    let mut inspected = 0;
    for task in std::fs::read_dir("/proc/self/task").context("enumerating supervisor threads")? {
        let task = task.context("reading supervisor thread")?;
        let path = task.path().join("children");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        inspected += 1;
        for pid in text.split_whitespace() {
            pids.push(pid.parse().context("reading a supervisor child PID")?);
        }
    }
    anyhow::ensure!(
        inspected > 0,
        "could not inspect any supervisor thread's children"
    );
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

fn kill_and_reap(pid: u32, deadline: Instant) -> Result<()> {
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error()).with_context(|| format!("opening pidfd for {pid}"));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(i32::try_from(raw)?) };
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGKILL,
            0,
            0,
        )
    };
    if sent != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
        return Err(io::Error::last_os_error()).with_context(|| format!("stopping child {pid}"));
    }
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let id = u32::try_from(fd.as_raw_fd())?;
        let waited = unsafe { libc::waitid(3, id, &raw mut info, libc::WEXITED | libc::WNOHANG) };
        if waited == 0 && unsafe { info.si_pid() } != 0 {
            return Ok(());
        }
        if waited != 0 {
            return Err(io::Error::last_os_error()).with_context(|| format!("reaping child {pid}"));
        }
        if Instant::now() >= deadline {
            bail!("child {pid} did not exit after SIGKILL");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn cleanup() -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let pids = children()?;
        if pids.is_empty() {
            return Ok(());
        }
        for pid in pids {
            kill_and_reap(pid, deadline)?;
        }
        if Instant::now() >= deadline {
            bail!("server descendants did not stop before the cleanup deadline");
        }
    }
}

struct Running {
    child: Child,
    status: Option<ExitStatus>,
    cleaned: bool,
}

impl Running {
    fn probe(&mut self) -> Result<Option<ExitStatus>> {
        if self.status.is_none() {
            self.status = self.child.try_wait().context("waiting for server")?;
        }
        Ok(self.status)
    }

    fn status(&mut self) -> Result<Option<ExitStatus>> {
        let status = self.probe()?;
        if status.is_some() && !self.cleaned {
            cleanup()?;
            self.cleaned = true;
        }
        Ok(status)
    }

    fn terminate(&mut self) -> Result<()> {
        if self.probe()?.is_none() {
            let pid = i32::try_from(self.child.id()).context("server PID is too large")?;
            if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
                let error = io::Error::last_os_error();
                if self.probe()?.is_none() {
                    return Err(error).context("sending SIGTERM to server");
                }
            }
        }
        Ok(())
    }

    fn force(&mut self) -> Result<()> {
        if self.probe()?.is_none() {
            match self.child.kill() {
                Ok(()) => {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while self.probe()?.is_none() {
                        if Instant::now() >= deadline {
                            bail!("server did not exit after SIGKILL");
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                Err(error) => {
                    if self.probe()?.is_none() {
                        return Err(error).context("killing server");
                    }
                }
            }
        }
        self.status()?;
        Ok(())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Err(error) = self.force() {
            eprintln!("cannot clean up supervised server: {error:#}");
        }
    }
}

fn supervise(mut control: UnixStream) -> Result<()> {
    if unsafe { libc::fcntl(control.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error()).context("securing supervisor channel");
    }
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        let error = io::Error::last_os_error();
        send(
            &mut control,
            &Response::Error(format!("enabling supervisor subreaper: {error}")),
        )?;
        return Ok(());
    }
    let mut input = BufReader::new(control.try_clone()?);
    let Some(Request::Launch(launch)) = receive(&mut input)? else {
        bail!("the supervisor did not receive a launch request");
    };
    let child = match make_command(launch)
        .and_then(|mut command| command.spawn().context("starting server"))
    {
        Ok(child) => child,
        Err(error) => {
            send(&mut control, &Response::Error(format!("{error:#}")))?;
            return Ok(());
        }
    };
    let mut running = Running {
        child,
        status: None,
        cleaned: false,
    };
    send(&mut control, &Response::Started(running.child.id()))?;
    loop {
        let Some(request) = receive(&mut input)? else {
            return running.force();
        };
        let (answer, close) = match request {
            Request::Status => (
                running
                    .status()
                    .map(|status| Response::Status(status.map(ExitStatusExt::into_raw))),
                false,
            ),
            Request::Probe => (
                running
                    .probe()
                    .map(|status| Response::Status(status.map(ExitStatusExt::into_raw))),
                false,
            ),
            Request::Terminate => (running.terminate().map(|()| Response::Ack), false),
            Request::Force => (running.force().map(|()| Response::Ack), false),
            Request::Close => (running.force().map(|()| Response::Ack), true),
            Request::Launch(_) => (Err(anyhow!("server was already launched")), false),
        };
        let answer = answer.unwrap_or_else(|error| Response::Error(format!("{error:#}")));
        if send(&mut control, &answer).is_err() {
            return running.force();
        }
        if close {
            return Ok(());
        }
    }
}

extern "C" fn keep_supervisor_alive(_: libc::c_int) {}

fn protect_supervisor_signals() -> Result<()> {
    // These handlers reset to default on exec; the server must still receive shutdown signals.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = keep_supervisor_alive as extern "C" fn(libc::c_int) as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    unsafe { libc::sigemptyset(&raw mut action.sa_mask) };
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        if unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error()).context("protecting supervisor signals");
        }
    }
    // The helper is in a background process group. With TOSTOP, inherited terminal stderr
    // would otherwise stop it before it can clean up. The server inherits this disposition.
    action.sa_sigaction = libc::SIG_IGN;
    action.sa_flags = 0;
    if unsafe { libc::sigaction(libc::SIGTTOU, &raw const action, std::ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error()).context("protecting supervisor terminal output");
    }
    Ok(())
}

/// Invoked only by `ServerChild::spawn`; ordinary test runs do not launch a supervisor.
#[test]
#[ignore = "entry point for the per-server supervisor subprocess"]
fn supervisor_entry() -> Result<()> {
    let Some(fd) = std::env::var_os(CONTROL_ENV) else {
        return Ok(());
    };
    let fd: RawFd = fd
        .to_string_lossy()
        .parse()
        .context("reading supervisor descriptor")?;
    let control = unsafe { UnixStream::from_raw_fd(fd) };
    protect_supervisor_signals()?;
    supervise(control)
}
