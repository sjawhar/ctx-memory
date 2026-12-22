//! The fake Cloud Storage, its bucket and the frozen clock that more than one lease check uses,
//! and the waits and process readings the `ctx lease run` tests share.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration as Wait, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Utc};
use ctx_memory::lease::Clock;
use serde_json::{json, Value};

use crate::support::fake_gcs::FakeGcs;
use crate::support::fake_http::FakeHttp;

/// The bucket every test leases from.
pub(super) const BUCKET: &str = "ctx-leases";

/// A fake metadata server and a fake Cloud Storage, with this process pointed at both.
///
/// `CTX_LEASE_BUCKET` is deliberately not set in this process: a test hands it to the child
/// that should take a lease, so a child started for another reason takes none.
pub(super) struct Cloud {
    metadata: FakeHttp,
    pub(super) storage: Arc<FakeGcs>,
}

impl Cloud {
    pub(super) fn start() -> Result<Self> {
        let metadata = FakeHttp::start()?;
        metadata.json(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            200,
            &json!({ "access_token": "ya29.lease", "expires_in": 3599 }).to_string(),
        )?;
        let storage = Arc::new(FakeGcs::start()?);
        std::env::set_var("GCE_METADATA_HOST", metadata.address().to_string());
        std::env::set_var("CTX_STORAGE_URL", storage.url());
        Ok(Self { metadata, storage })
    }

    /// The environment a container running `ctx` would carry, lease bucket included.
    pub(super) fn environment(&self) -> Vec<(String, String)> {
        vec![
            (
                "GCE_METADATA_HOST".to_owned(),
                self.metadata.address().to_string(),
            ),
            ("CTX_STORAGE_URL".to_owned(), self.storage.url()),
            ("CTX_LEASE_BUCKET".to_owned(), BUCKET.to_owned()),
        ]
    }

    /// The holder and renewal time the lease object carries.
    pub(super) fn held_by(&self, name: &str) -> Result<(i64, Value)> {
        self.storage
            .object(name)?
            .ok_or_else(|| anyhow!("the lease object {name} does not exist"))
    }
}

impl Drop for Cloud {
    fn drop(&mut self) {
        std::env::remove_var("GCE_METADATA_HOST");
        std::env::remove_var("CTX_STORAGE_URL");
    }
}

/// A clock stopped at one moment, which is what a holder of a lease sees.
pub(super) fn frozen(moment: DateTime<Utc>) -> Clock {
    Clock::from_fn(move || moment)
}

/// How many reads of an object Cloud Storage has answered.
pub(super) fn reads(storage: &FakeGcs) -> Result<usize> {
    Ok(storage
        .requests()?
        .iter()
        .filter(|request| request.method == "GET")
        .count())
}

/// The text of `/proc/<pid>/<file>`, or none once the process is gone. A process that goes
/// between the open and the read fails the read with ESRCH, not ENOENT. A `pid` that is not a
/// number is refused: an empty one would read `/proc//<file>`, which is the system's own file.
pub(super) fn proc_file(pid: &str, file: &str) -> Result<Option<String>> {
    if !is_pid(pid) {
        bail!("{pid:?} is not a process id");
    }
    match std::fs::read_to_string(format!("/proc/{pid}/{file}")) {
        Ok(text) => Ok(Some(text)),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("reading /proc/{pid}/{file}")),
    }
}

/// The one-letter state `/proc/<pid>/stat` gives the process `pid`, or none once it is gone.
pub(super) fn process_state(pid: &str) -> Result<Option<char>> {
    let Some(stat) = proc_file(pid.trim(), "stat")? else {
        return Ok(None);
    };
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|field| field.chars().next())
        .context("the test process stat has no state")?;
    Ok(Some(state))
}

/// Whether the process `pid` is there and not a zombie.
pub(super) fn running(pid: &str) -> Result<bool> {
    Ok(process_state(pid)?.is_some_and(|state| !matches!(state, 'Z' | 'X')))
}

/// Waits until `done` answers true, for at most `seconds`; `failure` says what did not happen.
pub(super) fn wait_until(
    seconds: u64,
    failure: &str,
    mut done: impl FnMut() -> Result<bool>,
) -> Result<()> {
    let deadline = Instant::now() + Wait::from_secs(seconds);
    while !done()? {
        if Instant::now() > deadline {
            bail!("{failure} within {seconds} s");
        }
        std::thread::sleep(Wait::from_millis(50));
    }
    Ok(())
}

/// Waits until `path` exists, for at most `seconds`.
pub(super) fn wait_for(path: &Path, seconds: u64) -> Result<()> {
    wait_until(
        seconds,
        &format!("{} did not appear", path.display()),
        || Ok(path.exists()),
    )
}

/// Waits until the file at `path` holds a whole pid line, as `echo $$ > pid` writes it, for at
/// most `seconds`. The shell creates the file before it writes the pid, so a file that exists
/// may still be empty, and a program killed in between leaves it empty for good.
pub(super) fn wait_for_pid(path: &Path, seconds: u64) -> Result<()> {
    wait_until(seconds, &format!("{} holds no pid", path.display()), || {
        Ok(std::fs::read_to_string(path)
            .is_ok_and(|text| text.strip_suffix('\n').is_some_and(is_pid)))
    })
}

/// Whether `text` is a process id: one digit or more, and nothing else.
fn is_pid(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

pub(super) fn remove(dir: &Path) -> Result<()> {
    std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))
}
