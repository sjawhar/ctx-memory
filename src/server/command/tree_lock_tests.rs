//! A command that reads the share reads it without the tree, and a command whose caller gave up
//! stops.
//!
//! `ctx eligible --from … --until …` reads every window of its range. On 2026-12-19 three of
//! them, over a share of 4,696 windows, held the tree for about eight minutes, and every write
//! and every other command waited behind them; the server ran each to its end although each
//! caller had given up. Here a window's `delta.json` can be a FIFO, a [`Gate`]: a command that
//! reads it waits there, inside that window, until the test opens it. Where a command is, and
//! whether it holds the tree there, is read from what it does, not from a clock.
//!
//! Two waits are sleeps, because the server gives a test in its own process no signal for them:
//! [`REACHED`], for requests to reach the tree the test holds, and [`HANG_UP_SEEN`], for the
//! server to read that a caller hung up. The request log line that records a hang-up goes to the
//! process's standard output, which a test cannot read back. `tests/live_read_lock.rs` runs a
//! server of its own and waits for that line instead.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::{json, Value};

use super::run_captured;
use crate::context::Context;
use crate::protocol;
use crate::server::tests::{git, joined, send, served_clone, serving};
use crate::server::{dirs_of, index_windows, Shared};
use crate::store::Keep;
use crate::unit::ContextAccess;

/// How many windows the share of the write test holds.
const WINDOWS: usize = 500;

/// The end of the first window of a share, in seconds since the epoch: 2026-01-02T00:00:00Z.
/// Each later window ends a minute after the one before it.
const FIRST_WINDOW_END: i64 = 1_767_312_000;

/// How long a test waits for a command to reach a gate it must reach. A command that does not
/// fails the test as one that proves nothing.
const REACH: Duration = Duration::from_secs(60);

/// How long a test watches for a command to reach a gate it must not reach.
const WATCH: Duration = Duration::from_secs(5);

/// The deadline, in milliseconds, of a command whose deadline passes while it runs.
const DEADLINE_MS: u64 = 3_000;

/// The longest a write beside a running `ctx eligible` may take. Alone it takes about a second,
/// its git and the record index's writes on a loaded disk included.
const WRITE_BOUND: Duration = Duration::from_secs(30);

/// How long a test gives the requests it sent to reach the tree it holds, and wait for it.
const REACHED: Duration = Duration::from_secs(2);

/// How long a test gives the server to read that a caller hung up.
const HANG_UP_SEEN: Duration = Duration::from_secs(1);

/// The caller every request at the local door is ([`serving`]), whom the context source of
/// [`Share::with_context_source`] admits.
const CALLER: &str = "ada@example.com";

/// A window's `delta.json` made a FIFO. A command that reads it waits there, inside its window,
/// until the test opens the gate, and then reads the delta the window would hold.
struct Gate {
    fifo: PathBuf,
    delta: Vec<u8>,
    opened: Cell<bool>,
}

impl Gate {
    /// Makes `fifo` a FIFO that stands for `delta`.
    fn new(fifo: PathBuf, delta: Vec<u8>) -> Result<Self> {
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes())?;
        // `path` is a NUL-terminated string that outlives the call.
        anyhow::ensure!(
            unsafe { libc::mkfifo(path.as_ptr(), 0o644) } == 0,
            "making a FIFO: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self {
            fifo,
            delta,
            opened: Cell::new(false),
        })
    }

    /// Waits up to `within` for a command to read the gate. Once one does, the gate is held open
    /// for writing, so the command waits on, inside its window, until [`Gate::open`] is given
    /// what this answers. `None` when no command came.
    fn reader(&self, within: Duration) -> Result<Option<File>> {
        let until = Instant::now() + within;
        loop {
            // Opening a FIFO to write without waiting fails with ENXIO while nobody reads it.
            match OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&self.fifo)
            {
                Ok(writer) => return Ok(Some(writer)),
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {}
                Err(error) => return Err(error).context("looking for a reader of the gate"),
            }
            if Instant::now() >= until {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Lets every reader through: one the gate holds now reads the delta, and so does any that
    /// comes later, from a regular file put in the FIFO's place. `writer` is what
    /// [`Gate::reader`] answered for the reader it found, if it found one.
    fn open(&self, writer: Option<File>) -> Result<()> {
        if self.opened.replace(true) {
            return Ok(());
        }
        // Opened to read and write, a FIFO waits for nobody, and a reader waiting on it goes on.
        let writer = match writer {
            Some(writer) => writer,
            None => OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.fifo)
                .context("opening the gate")?,
        };
        let staged = self.fifo.with_extension("json.staged");
        std::fs::write(&staged, &self.delta)?;
        std::fs::rename(&staged, &self.fifo)?;
        (&writer).write_all(&self.delta)?;
        Ok(())
    }
}

/// A served clone whose share holds windows of one echo message each, served at the local door
/// once [`Share::serve`] is called. Dropped, it opens every gate before it stops serving, so no
/// command is left waiting on one, and removes its directories.
struct Share {
    root: PathBuf,
    /// The state directory of the tree as a write reopens it, which holds its record index.
    reopened: PathBuf,
    shared: Arc<Shared>,
    ids: Vec<String>,
    gates: Vec<(usize, Gate)>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Share {
    /// `count` windows, oldest first; the delta of the window at each place `gated` names is a
    /// [`Gate`]. The tree's `ctx.toml` names the share, so a tree a write reopens reads it too.
    ///
    /// A write checks its records against the record index of the tree as it reopens it, which
    /// keeps its state in the user's state directory, not in this test's, and builds an index
    /// there from the whole share when it finds none. That index is built here, before anything
    /// is timed, as a server builds its own when it starts, and it goes with the share.
    fn new(label: &str, count: usize, gated: &[usize]) -> Result<Self> {
        Self::build(label, count, gated, false)
    }

    /// [`Share::new`], ungated, whose tree configures the echo source and a context source: a
    /// program that writes one line to [`Share::context_runs`]'s file each time it runs, and
    /// answers one item. It admits [`CALLER`], and finds the subject `message <n>` in the
    /// message of window `n`.
    fn with_context_source(label: &str, count: usize) -> Result<Self> {
        Self::build(label, count, &[], true)
    }

    fn build(label: &str, count: usize, gated: &[usize], context_source: bool) -> Result<Self> {
        let id = format!("ctx-{label}-{}", std::process::id());
        let root = std::env::temp_dir().join(&id);
        if root.exists() {
            std::fs::remove_dir_all(&root)?;
        }
        let tree = served_clone(&root)?;
        let data = root.join("data");
        let mut config = format!(
            "version = 1\nid = \"{id}\"\ndata_dir = \"{}\"\n",
            data.display()
        );
        if context_source {
            let program = root.join("context-source");
            std::fs::write(
                &program,
                format!(
                    "#!/bin/sh\ncat > /dev/null\necho ran >> '{}'\nprintf '%s' \
                     '{{\"items\":[{{\"ref\":\"message 0\",\"title\":\"A message\",\
                     \"status\":\"open\"}}]}}'\n",
                    root.join("context-runs").display()
                ),
            )?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
            write!(
                config,
                "\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\n\
                 streams = [\"C0EXAMPLE01\"]\n\n[context_source]\ncommand = ['{}']\n\
                 callers = ['{CALLER}']\nkey_pattern = 'message [0-9]+'\n",
                program.display()
            )?;
        }
        std::fs::write(tree.join("ctx.toml"), config)?;
        git(
            &tree,
            &["commit", "--quiet", "--all", "-m", "name the share"],
        )?;
        git(&tree, &["push", "--quiet"])?;
        let (read, index) = dirs_of(&Context::open(&tree)?)?;
        anyhow::ensure!(
            read.root() == data,
            "the tree reads its windows from {}, not from this test's {}",
            read.root().display(),
            data.display()
        );
        let reopened = index.root().to_path_buf();
        anyhow::ensure!(
            reopened.ends_with(&id),
            "the reopened tree keeps its state in {}, which is not this test's own",
            reopened.display()
        );
        let shared = Arc::new(Shared::new(Context::open_isolated(
            &tree,
            &root.join("state"),
        )?)?);
        shared.index_done();
        let mut share = Self {
            root,
            reopened,
            shared,
            ids: Vec::new(),
            gates: Vec::new(),
            runtime: None,
        };
        if share.reopened.exists() {
            std::fs::remove_dir_all(&share.reopened)?;
        }
        for place in 0..count {
            let (id, delta) = window(&data, place)?;
            let path = data.join("windows").join(&id).join("delta.json");
            if gated.contains(&place) {
                share.gates.push((place, Gate::new(path, delta)?));
            } else {
                std::fs::write(path, delta)?;
            }
            share.ids.push(id);
        }
        let keep = Keep::read_now(&*share.shared.tree()?)?;
        index_windows(&read, &index, &keep)?;
        Ok(share)
    }

    /// Serves the tree at the local door, and answers where.
    fn serve(&mut self) -> Result<SocketAddr> {
        let (address, runtime) = serving(Arc::clone(&self.shared))?;
        self.runtime = Some(runtime);
        Ok(address)
    }

    /// `ctx --json eligible` from the window at `from` through the one at `until`.
    fn argv(&self, from: usize, until: usize) -> Result<Vec<String>> {
        let id = |place: usize| {
            self.ids
                .get(place)
                .cloned()
                .ok_or_else(|| anyhow!("the share has no window at {place}"))
        };
        Ok(vec![
            "--json".to_owned(),
            "eligible".to_owned(),
            "--from".to_owned(),
            id(from)?,
            "--until".to_owned(),
            id(until)?,
        ])
    }

    /// `ctx --json thread --unit` of the message of window `place`.
    fn unit_argv(place: usize) -> Vec<String> {
        [
            "--json",
            "thread",
            "--unit",
            &format!("echo:C0EXAMPLE01/{place}"),
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// How many times the context source of [`Share::with_context_source`] has run.
    fn context_runs(&self) -> Result<usize> {
        match std::fs::read_to_string(self.root.join("context-runs")) {
            Ok(text) => Ok(text.lines().count()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error.into()),
        }
    }

    /// The gate of the window at `place`.
    fn gate(&self, place: usize) -> Result<&Gate> {
        self.gates
            .iter()
            .find(|(gated, _)| *gated == place)
            .map(|(_, gate)| gate)
            .ok_or_else(|| anyhow!("the window at {place} has no gate"))
    }

    /// The places of the gates a command reads within `within`, each opened as it is read, so
    /// the command that read it goes on.
    fn watch(&self, within: Duration) -> Result<BTreeSet<usize>> {
        let until = Instant::now() + within;
        let mut read = BTreeSet::new();
        while Instant::now() < until {
            for (place, gate) in &self.gates {
                if gate.opened.get() {
                    continue;
                }
                if let Some(writer) = gate.reader(Duration::ZERO)? {
                    gate.open(Some(writer))?;
                    read.insert(*place);
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(read)
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        for (_, gate) in &self.gates {
            if let Err(error) = gate.open(None) {
                eprintln!("opening a gate: {error:#}");
            }
        }
        drop(self.runtime.take());
        for directory in [&self.root, &self.reopened] {
            if let Err(error) = std::fs::remove_dir_all(directory) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("removing {}: {error}", directory.display());
                }
            }
        }
    }
}

/// Writes the window at `place` on the share `data`, as the fetch leaves one: one record of the
/// echo source, and a delta that lists it as new. Answers the window's id and its delta, which
/// the caller writes.
fn window(data: &Path, place: usize) -> Result<(String, Vec<u8>)> {
    let end = chrono::DateTime::from_timestamp(FIRST_WINDOW_END + i64::try_from(place)? * 60, 0)
        .context("a window end past the clock's range")?;
    let id = format!("{}-0000", end.format("%Y%m%dT%H%M%SZ"));
    let end = end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let dir = data.join("windows").join(&id);
    std::fs::create_dir_all(&dir)?;
    let pointer = format!("echo:C0EXAMPLE01/{place}");
    let text = format!("message {place}");
    std::fs::write(
        dir.join("manifest.json"),
        json!({"version": 1, "window": id, "generated_at": end, "window_end": end,
            "sources": {}, "warnings": [], "exit_status": "ok"})
        .to_string(),
    )?;
    std::fs::write(
        dir.join("records.jsonl"),
        format!(
            "{}\n",
            json!({"source": "echo", "record": {"pointer": pointer, "stream": "C0EXAMPLE01",
                "ts": end, "text": text}})
        ),
    )?;
    std::fs::write(dir.join("rendered.md"), "# window\n")?;
    let delta = json!({"version": 1, "window": id, "window_end": end, "generated_at": end,
        "previous_window": null, "new_messages": [{"pointer": pointer, "label": null, "ts": end,
            "author": null, "is_reply": false, "thread": null, "excerpt": text, "matches": []}],
        "unreviewed": [], "closed_since_previous": [], "opened_since_previous": []});
    Ok((id, delta.to_string().into_bytes()))
}

/// Sends `argv` to `/v1/command` at `address` on a thread of its own, as a client of this
/// release does, naming `deadline` milliseconds when it is given; the handle answers the status
/// and the body.
fn command(
    address: SocketAddr,
    argv: Vec<String>,
    deadline: Option<u64>,
) -> std::thread::JoinHandle<Result<(u16, Value)>> {
    std::thread::spawn(move || {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()?;
        let mut request = client
            .post(format!("http://{address}/v1/command"))
            .header(protocol::VERSION_HEADER, protocol::VERSION.to_string())
            .json(&json!({ "argv": argv }));
        if let Some(milliseconds) = deadline {
            request = request.header("X-Ctx-Deadline-Ms", milliseconds.to_string());
        }
        let response = request.send()?;
        let status = response.status().as_u16();
        Ok((status, response.json()?))
    })
}

/// Sends `argv` to `/v1/command` at `address` with no deadline, as a client older than the
/// deadline header does, over a connection its caller hangs up by dropping it, as such a client
/// does when its own timeout runs out.
fn hang_up_later(address: SocketAddr, argv: &[String]) -> Result<TcpStream> {
    let body = serde_json::to_vec(&json!({ "argv": argv }))?;
    let mut stream = TcpStream::connect(address)?;
    write!(
        stream,
        "POST /v1/command HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    Ok(stream)
}

/// Whether `handle` finished within `bound`.
fn finishes_within<T>(handle: &std::thread::JoinHandle<T>, bound: Duration) -> bool {
    let until = Instant::now() + bound;
    while !handle.is_finished() {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// A `ctx eligible` over a share of many windows holds the tree while it reads none of them, so
/// a write sent beside it lands as it would alone. The command is caught at the gate of the last
/// window, so it has listed the share and read every other window by then. The write must land
/// within [`WRITE_BOUND`]; held behind the command, it would wait until the test opens the gate.
/// The command's answer is what a local run prints.
///
/// The write is the test's only one: a write reloads the tree, and a tree reloaded outside a
/// test's own state directory would build a record index of its own from the whole share.
#[test]
fn a_long_eligible_beside_a_write_does_not_hold_the_write_back() -> Result<()> {
    let mut share = Share::new("eligible-beside-a-write", WINDOWS, &[WINDOWS - 1])?;
    let address = share.serve()?;
    let argv = share.argv(0, WINDOWS - 1)?;
    let eligible = command(address, argv.clone(), None);
    let gate = share.gate(WINDOWS - 1)?;
    let Some(writer) = gate.reader(REACH)? else {
        bail!("ctx eligible never reached the last window, so this test proves nothing");
    };
    let started = Instant::now();
    let write = send(
        address,
        "/v1/records/put",
        Some(json!({
            "content": "---\ntype: index\n---\n# Index, written beside ctx eligible\n",
            "path": "index.md",
            "session": "eligible-beside-a-write",
        })),
        None,
    );
    let landed = finishes_within(&write, WRITE_BOUND);
    let took = started.elapsed();
    gate.open(Some(writer))?;
    let written = joined(write)?;
    let (status, answer) = joined(eligible)?;
    let local = run_captured(&argv, &[], &*share.shared.tree()?, ContextAccess::Withheld);
    drop(share);

    assert!(
        landed,
        "a write beside ctx eligible waited {took:?}, past {WRITE_BOUND:?}: the command held \
         the tree while it read the share"
    );
    assert_eq!(written, 200, "the write beside ctx eligible failed");
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        answer.get("stdout").and_then(Value::as_str),
        Some(local.stdout.as_str()),
        "the remote answer is not what a local run prints"
    );
    assert_eq!(
        answer.get("stderr").and_then(Value::as_str),
        Some(local.stderr.as_str())
    );
    assert_eq!(answer.get("exit_code"), Some(&json!(local.exit_code)));
    let counted = serde_json::from_str::<Value>(&local.stdout)?
        .pointer("/data/windows")
        .and_then(Value::as_array)
        .map(Vec::len);
    assert_eq!(
        counted,
        Some(WINDOWS),
        "the answer does not count every window"
    );
    Ok(())
}

/// A command whose caller hung up while it waited for the tree never starts once the tree is
/// free. Control: a command beside it whose caller still waits does start, and reads its own
/// window's gate.
#[test]
fn a_command_whose_caller_hung_up_while_it_waited_never_starts() -> Result<()> {
    let mut share = Share::new("hung-up-while-waiting", 2, &[0, 1])?;
    let address = share.serve()?;
    let holder = share.shared.tree()?;
    let hung_up = hang_up_later(address, &share.argv(0, 0)?)?;
    let waiting = command(address, share.argv(1, 1)?, None);
    // Both requests reach the tree, which this test holds, and wait for it.
    std::thread::sleep(REACHED);
    drop(hung_up);
    // The server reads the hang-up before the tree is free.
    std::thread::sleep(HANG_UP_SEEN);
    drop(holder);
    let read = share.watch(WATCH)?;
    let (status, answer) = joined(waiting)?;
    drop(share);

    assert!(
        read.contains(&1),
        "the command whose caller still waited never started, so this test proves nothing"
    );
    assert_eq!(status, 200, "{answer}");
    assert!(
        !read.contains(&0),
        "the command of a caller that hung up ran once the tree was free"
    );
    Ok(())
}

/// A `thread --unit` whose caller hung up while it waited for the tree never runs the context
/// source once the tree is free: it would run for nobody. Control: one beside it whose caller
/// still waits runs it. The source must then have run once, and stay at once for [`WATCH`].
#[test]
fn a_thread_unit_whose_caller_hung_up_while_it_waited_never_runs_the_context_source() -> Result<()>
{
    let mut share = Share::with_context_source("unit-hung-up-while-waiting", 1)?;
    let address = share.serve()?;
    let unit = Share::unit_argv(0);
    let holder = share.shared.tree()?;
    let hung_up = hang_up_later(address, &unit)?;
    let waiting = command(address, unit, None);
    // Both requests reach the tree, which this test holds, and wait for it.
    std::thread::sleep(REACHED);
    drop(hung_up);
    // The server reads the hang-up before the tree is free.
    std::thread::sleep(HANG_UP_SEEN);
    drop(holder);
    let (status, answer) = joined(waiting)?;
    let answered_runs = share.context_runs()?;
    let until = Instant::now() + WATCH;
    let mut runs = answered_runs;
    while runs == answered_runs && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
        runs = share.context_runs()?;
    }
    drop(share);

    assert_eq!(status, 200, "{answer}");
    assert!(
        answered_runs >= 1,
        "the context source never ran for the caller that still waited, so this test proves \
         nothing: {answer}"
    );
    assert_eq!(
        runs, 1,
        "the context source ran for the caller that hung up as well"
    );
    Ok(())
}

/// How the caller of a running command stops waiting for it.
enum GivesUp {
    /// The caller hangs up, as a client whose timeout ran out does.
    HangsUp,
    /// The deadline the caller named passes.
    DeadlinePasses,
}

/// Starts `ctx eligible` over three windows, the first two gated, catches it at the first gate,
/// has its caller give up, and opens that gate. Answers whether the command went on to the
/// second window, and the status its caller was answered, when the caller still waits.
fn goes_on_after_its_caller_gives_up(
    label: &str,
    gives_up: &GivesUp,
) -> Result<(bool, Option<u16>)> {
    let mut share = Share::new(label, 3, &[0, 1])?;
    let address = share.serve()?;
    let argv = share.argv(0, 2)?;
    let sent = Instant::now();
    let (hung_up, waiting) = match gives_up {
        GivesUp::HangsUp => (Some(hang_up_later(address, &argv)?), None),
        GivesUp::DeadlinePasses => (None, Some(command(address, argv, Some(DEADLINE_MS)))),
    };
    let first = share.gate(0)?;
    let Some(writer) = first.reader(REACH)? else {
        bail!("ctx eligible never reached its first window, so this test proves nothing");
    };
    match gives_up {
        GivesUp::HangsUp => {
            drop(hung_up);
            // The server reads the hang-up before the command leaves the first window.
            std::thread::sleep(HANG_UP_SEEN);
        }
        GivesUp::DeadlinePasses => {
            let passed = Duration::from_millis(DEADLINE_MS + 500);
            std::thread::sleep(passed.saturating_sub(sent.elapsed()));
        }
    }
    first.open(Some(writer))?;
    let second = share.gate(1)?;
    let went_on = match second.reader(WATCH)? {
        Some(writer) => {
            second.open(Some(writer))?;
            true
        }
        None => false,
    };
    let status = match waiting {
        Some(waiting) => Some(joined(waiting)?.0),
        None => None,
    };
    drop(share);
    Ok((went_on, status))
}

/// A command whose caller hangs up while it runs stops before it reads its next window.
#[test]
fn a_command_whose_caller_hung_up_stops_before_its_next_window() -> Result<()> {
    let (went_on, _) =
        goes_on_after_its_caller_gives_up("hung-up-while-running", &GivesUp::HangsUp)?;
    assert!(
        !went_on,
        "ctx eligible read its next window after its caller hung up"
    );
    Ok(())
}

/// A command whose deadline passes while it runs stops before it reads its next window, and is
/// answered `504`.
#[test]
fn a_command_whose_deadline_passes_while_it_runs_stops_and_is_answered_504() -> Result<()> {
    let (went_on, status) =
        goes_on_after_its_caller_gives_up("deadline-while-running", &GivesUp::DeadlinePasses)?;
    assert!(
        !went_on,
        "ctx eligible read its next window after its deadline passed"
    );
    assert_eq!(status, Some(504));
    Ok(())
}

/// A `ctx resolve` or a `ctx cite verify --live` sent after a write reads no record's citations
/// while it holds the tree. A write loads the tree anew, so its citations are read again only
/// when something asks for them, and on a large tree that read took seconds. Each take, what the
/// server does under the lock, runs on the tree a write just left, as the server runs it.
/// Control: right after the last take, the same tree's citations are read, and the probe must
/// count every record once between that take and the read.
#[test]
fn a_live_read_after_a_write_reads_no_records_citations_while_it_holds_the_tree() -> Result<()> {
    use crate::context::citation_probe;
    let mut share = Share::new("take-after-a-write", 1, &[])?;
    let address = share.serve()?;
    let write = |words: &str| {
        joined(send(
            address,
            "/v1/records/put",
            Some(json!({
                "content": format!("---\ntype: index\n---\n# Index, {words}\n"),
                "path": "index.md",
                "session": "take-after-a-write",
            })),
            None,
        ))
    };
    let draft = crate::tree::Doc::from_text(
        PathBuf::from("decisions/cadence.md"),
        "---\ntype: decision\nstatus: open\n---\nSee echo:C0EXAMPLE01/0 for the cadence.\n"
            .to_owned(),
    );
    let read_by_take = |argv: &[&str], drafts: &[crate::tree::Doc]| -> Result<usize> {
        let argv: Vec<String> = argv.iter().map(|&word| word.to_owned()).collect();
        let parsed = crate::cli::parse_argv(&argv)?;
        let tree = share.shared.tree()?;
        citation_probe::reset();
        let taken = crate::cli::take(&parsed, &tree, drafts)
            .with_context(|| format!("{argv:?} took nothing of the tree"))?;
        let read = citation_probe::read();
        taken.with_context(|| format!("taking {argv:?}"))?;
        Ok(read)
    };
    let written_before_resolve = write("written before ctx resolve")?;
    let resolve = read_by_take(&["--json", "resolve", "echo:C0EXAMPLE01/0"], &[]);
    let written_before_verify = write("written before ctx cite verify")?;
    let verify = read_by_take(
        &["--json", "cite", "verify", "--live", "decisions/cadence.md"],
        std::slice::from_ref(&draft),
    );
    let (records, read_after) = {
        let tree = share.shared.tree()?;
        citation_probe::reset();
        Keep::read_now(&tree)?;
        (tree.tree.docs.len(), citation_probe::read())
    };
    drop(share);
    let (resolve, verify) = (resolve?, verify?);

    assert_eq!(
        (written_before_resolve, written_before_verify),
        (200, 200),
        "a write failed, so this test proves nothing"
    );
    assert!(
        records >= 2 && verify + read_after == records,
        "control: the tree holds {records} records, the take read {verify} records' citations and \
         the read after it {read_after}, so the probe proves nothing"
    );
    assert_eq!(
        resolve, 0,
        "ctx resolve read records' citations while it held the tree"
    );
    assert_eq!(
        verify, 0,
        "ctx cite verify --live read records' citations while it held the tree"
    );
    Ok(())
}
