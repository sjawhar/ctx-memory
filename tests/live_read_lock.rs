//! A read that asks a source live — `ctx resolve`, `ctx cite verify --live` — does so with the
//! server's tree given back, and one whose caller hung up asks no further source.
//!
//! A live read waits on its source for as long as the source takes, up to the source's timeout.
//! Here the echo source names each request it gets in a file and answers only once the test lets
//! it, so where a read is, and what the server does beside it, is read from what the source sees,
//! not from a clock. That the server read a hang-up is read from its request log, which logs the
//! request `unanswered` at that moment.

mod support;

use std::io::Write as _;
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread::ScopedJoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::{json, Value};

use support::{
    cited_record, fetch_window, fixture_clone, wait_for_path, FixtureTree, Reply, Server,
};

/// The longest a write beside a stalled live read may take. Alone it takes about a second.
const WRITE_BOUND: Duration = Duration::from_secs(30);

/// How long a test watches for the source to be asked again when it must not be.
const WATCH: Duration = Duration::from_secs(5);

/// The longest a test waits for the server to log that a caller hung up.
const HANG_UP_SEEN: Duration = Duration::from_secs(60);

/// A served clone whose echo source writes each request it gets to `asked` and answers only
/// once `go` exists. Dropped, it lets the source answer before it stops the server, so no source
/// is left waiting.
struct Stalled {
    asked: PathBuf,
    go: PathBuf,
    server: Option<Server>,
    _tree: FixtureTree,
}

impl Stalled {
    fn start(label: &str) -> Result<Self> {
        let tree = fixture_clone(label)?;
        fetch_window(&tree)?;
        let root = tree
            .parent()
            .context("the fixture has a root")?
            .to_path_buf();
        let asked = root.join("asked");
        let go = root.join("go");
        let path = format!(
            "{}:{}",
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .display(),
            std::env::var("PATH")?
        );
        let asked_text = asked.to_str().context("the path is not UTF-8")?;
        let go_text = go.to_str().context("the path is not UTF-8")?;
        let server = Server::start_with_env(
            &tree,
            &["--pull-interval", "3600"],
            &[
                ("PATH", &path),
                ("ECHO_REQUEST_OUT", asked_text),
                ("ECHO_WAIT_FOR", go_text),
            ],
        )?;
        Ok(Self {
            asked,
            go,
            server: Some(server),
            _tree: tree,
        })
    }

    fn server(&self) -> Result<&Server> {
        self.server
            .as_ref()
            .ok_or_else(|| anyhow!("the server has stopped"))
    }

    /// Lets the source answer every request, the one waiting now and any later one.
    fn release(&self) -> Result<()> {
        std::fs::write(&self.go, "").context("letting the echo source answer")
    }

    /// What the last request the source got names.
    fn last_request(&self) -> Result<String> {
        std::fs::read_to_string(&self.asked).context("reading the source's last request")
    }

    /// Whether, within [`WATCH`], the source is asked about `pointer`.
    fn asked_about_within(&self, pointer: &str) -> Result<bool> {
        let until = Instant::now() + WATCH;
        while Instant::now() < until {
            if self.last_request()?.contains(pointer) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(false)
    }
}

impl Drop for Stalled {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            eprintln!("{error:#}");
        }
        drop(self.server.take());
    }
}

/// A record that cites each of `pointers`, which the store does not hold, so checking it asks
/// the source.
fn citing(pointers: &[&str]) -> String {
    let lines: Vec<String> = pointers
        .iter()
        .map(|pointer| format!("See {pointer} for the cadence.\n"))
        .collect();
    format!(
        "---\ntype: decision\nstatus: open\ntitle: A citation the store lacks\n---\n{}",
        lines.concat()
    )
}

/// What a request thread answered.
fn answered<T>(handle: ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    handle
        .join()
        .map_err(|_| anyhow!("a request thread panicked"))?
}

/// Whether `handle` finished within `bound`.
fn finishes_within<T>(handle: &ScopedJoinHandle<'_, T>, bound: Duration) -> bool {
    let until = Instant::now() + bound;
    while !handle.is_finished() {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// How a write sent beside a read stalled at its source went.
struct Beside {
    landed: bool,
    took: Duration,
    written: Reply,
    read: Reply,
}

/// Sends `read`, waits until the echo source has been asked, sends a write, and lets the source
/// answer once the write has landed or [`WRITE_BOUND`] has passed.
fn write_beside(stalled: &Stalled, read: &Value) -> Result<Beside> {
    let server = stalled.server()?;
    std::thread::scope(|scope| {
        let reading = scope.spawn(|| server.post_as("ada@example.com", "/v1/command", read));
        let asked = wait_for_path(&stalled.asked, "a live read of the echo source");
        let writing = asked.is_ok().then(|| {
            let started = Instant::now();
            let writing = scope.spawn(|| {
                server.post_as(
                    "ada@example.com",
                    "/v1/records/put",
                    &json!({"path": "decisions/cadence.md", "content": cited_record(),
                        "session": "beside-a-live-read"}),
                )
            });
            let landed = finishes_within(&writing, WRITE_BOUND);
            (writing, landed, started.elapsed())
        });
        // The source answers on every path, so no thread of this scope waits for ever.
        let released = stalled.release();
        let read = answered(reading);
        asked.map_err(|error| anyhow!("{error:#}, so this test proves nothing"))?;
        released?;
        let (writing, landed, took) =
            writing.ok_or_else(|| anyhow!("no write was sent beside the read"))?;
        Ok(Beside {
            landed,
            took,
            written: answered(writing)?,
            read: read?,
        })
    })
}

/// A `ctx resolve` of a pointer the store lacks asks its source live, and holds the tree for
/// none of that wait, so a write sent beside it lands as it would alone. Held behind the read,
/// it would wait until the test lets the source answer.
#[test]
fn a_resolve_stalled_at_its_source_does_not_hold_a_write_back() -> Result<()> {
    let stalled = Stalled::start("live-resolve-beside-a-write")?;
    let beside = write_beside(
        &stalled,
        &json!({"argv": ["--json", "resolve", "echo:C0EXAMPLE01/999"]}),
    )?;
    drop(stalled);

    assert!(
        beside.landed,
        "a write beside a stalled ctx resolve waited {:?}, past {WRITE_BOUND:?}: the read held \
         the tree while it asked its source",
        beside.took
    );
    assert_eq!(beside.written.status, 200, "{}", beside.written.body);
    assert_eq!(beside.read.status, 200, "{}", beside.read.body);
    assert_eq!(
        beside.read.field("exit_code")?,
        &json!(0),
        "{}",
        beside.read.body
    );
    assert!(
        beside
            .read
            .text("stdout")?
            .contains("echo echo:C0EXAMPLE01/999"),
        "the resolve did not answer with what the source read: {}",
        beside.read.body
    );
    Ok(())
}

/// A `ctx cite verify --live` of a record that cites a pointer the store lacks asks the source,
/// and holds the tree for none of that wait.
#[test]
fn a_live_cite_verify_stalled_at_its_source_does_not_hold_a_write_back() -> Result<()> {
    let stalled = Stalled::start("live-verify-beside-a-write")?;
    let beside = write_beside(
        &stalled,
        &json!({
            "argv": ["--json", "cite", "verify", "--live", "decisions/stalled.md"],
            "drafts": [{"path": "decisions/stalled.md",
                "content": citing(&["echo:C0EXAMPLE01/999"])}],
        }),
    )?;
    drop(stalled);

    assert!(
        beside.landed,
        "a write beside a stalled ctx cite verify --live waited {:?}, past {WRITE_BOUND:?}: the \
         check held the tree while it asked its source",
        beside.took
    );
    assert_eq!(beside.written.status, 200, "{}", beside.written.body);
    assert_eq!(beside.read.status, 200, "{}", beside.read.body);
    let checked: Value = serde_json::from_str(beside.read.text("stdout")?)?;
    assert_eq!(
        checked.pointer("/data/checked"),
        Some(&json!(1)),
        "the check did not count the pointer the source read: {}",
        beside.read.body
    );
    Ok(())
}

/// Sends `body` to `/v1/command` on a connection of its own, as the tailnet user, and returns
/// the connection, which the caller hangs up by dropping it.
fn hang_up_later(server: &Server, body: &Value) -> Result<TcpStream> {
    let address = server.tailnet_address()?;
    let body = serde_json::to_vec(body)?;
    let mut stream = TcpStream::connect(address)?;
    write!(
        stream,
        "POST /v1/command HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n\
         Tailscale-User-Login: ada@example.com\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    Ok(stream)
}

/// Sends `body`, which runs `command`, asking the source about `first` and then about `second`;
/// hangs up while the source is asked about `first`; waits for the server to log the request
/// `unanswered`, which it does as it reads the hang-up; lets the source answer; and answers
/// whether the source was then asked about `second`.
fn asks_again_after_its_caller_hung_up(
    label: &str,
    body: &Value,
    command: &str,
    first: &str,
    second: &str,
) -> Result<bool> {
    let stalled = Stalled::start(label)?;
    let connection = hang_up_later(stalled.server()?, body)?;
    wait_for_path(&stalled.asked, "a live read of the echo source")
        .map_err(|error| anyhow!("{error:#}, so this test proves nothing"))?;
    if !stalled.last_request()?.contains(first) {
        bail!(
            "the source was first asked about something other than {first}, so this test proves \
             nothing: {}",
            stalled.last_request()?
        );
    }
    drop(connection);
    stalled
        .server()?
        .wait_for_log(
            &json!({"command": command, "result": "unanswered"}),
            HANG_UP_SEEN,
        )?
        .with_context(|| {
            format!(
                "the server never logged the {command} that hung up, so this test proves nothing"
            )
        })?;
    stalled.release()?;
    stalled.asked_about_within(second)
}

/// A `ctx resolve` whose caller hangs up while its source answers one pointer asks the source
/// about no other.
#[test]
fn a_resolve_whose_caller_hung_up_asks_about_no_further_pointer() -> Result<()> {
    let asked_again = asks_again_after_its_caller_hung_up(
        "live-resolve-hung-up",
        &json!({"argv": ["--json", "resolve", "echo:C0EXAMPLE01/998", "echo:C0EXAMPLE01/999"]}),
        "resolve",
        "echo:C0EXAMPLE01/998",
        "echo:C0EXAMPLE01/999",
    )?;
    assert!(
        !asked_again,
        "ctx resolve asked its source about its next pointer after its caller hung up"
    );
    Ok(())
}

/// A `ctx cite verify --live` whose caller hangs up while the source answers for one record
/// checks no further record.
#[test]
fn a_live_cite_verify_whose_caller_hung_up_checks_no_further_record() -> Result<()> {
    let asked_again = asks_again_after_its_caller_hung_up(
        "live-verify-hung-up",
        &json!({
            "argv": ["--json", "cite", "verify", "--live", "decisions/a.md", "decisions/b.md"],
            "drafts": [
                {"path": "decisions/a.md", "content": citing(&["echo:C0EXAMPLE01/998"])},
                {"path": "decisions/b.md", "content": citing(&["echo:C0EXAMPLE01/999"])},
            ],
        }),
        "cite verify",
        "echo:C0EXAMPLE01/998",
        "echo:C0EXAMPLE01/999",
    )?;
    assert!(
        !asked_again,
        "ctx cite verify --live checked its next record after its caller hung up"
    );
    Ok(())
}
