//! Portable direct-child fallback; descendant supervision requires Linux.

use std::fs::File;
use std::io;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};

pub enum Output {
    Inherit,
    Piped,
    File(File),
}

impl Output {
    fn stdio(self) -> Stdio {
        match self {
            Self::Inherit => Stdio::inherit(),
            Self::Piped => Stdio::piped(),
            Self::File(file) => Stdio::from(file),
        }
    }
}

pub struct ServerChild {
    child: Child,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

impl ServerChild {
    pub fn spawn(command: &mut Command, stdout: Output, stderr: Output) -> Result<Self> {
        let mut child = command
            .stdout(stdout.stdio())
            .stderr(stderr.stdio())
            .spawn()
            .context("starting ctx serve")?;
        Ok(Self {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }
    pub fn terminate(&mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_none() {
            let pid = i32::try_from(self.child.id()).map_err(io::Error::other)?;
            if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    pub fn force_stop(&mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_none() {
            if let Err(error) = self.child.kill() {
                if self.child.try_wait()?.is_none() {
                    return Err(error);
                }
            }
            let _ = self.child.wait()?;
        }
        Ok(())
    }
    pub fn stop(&mut self) {
        self.stop_after(Duration::from_secs(360));
    }
    pub fn stop_after(&mut self, grace: Duration) {
        if let Err(error) = self.terminate() {
            eprintln!("cannot terminate test server: {error}");
        }
        let deadline = Instant::now() + grace;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for ServerChild {
    fn drop(&mut self) {
        if let Err(error) = self.force_stop() {
            eprintln!("cannot force test server to stop: {error}");
        }
    }
}
