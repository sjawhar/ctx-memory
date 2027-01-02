//! The routes and JSON bodies the ctx server and its remote client share.
//!
//! Most of these bodies were built as `serde_json::Value` maps, which `serde_json` writes with
//! their keys sorted. Their fields are declared in that order, so each type writes the bytes the
//! route has always carried; `tests/protocol.rs` pins every one.

use std::time::Duration;

use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

use crate::{ledger, marker};

/// The version of the protocol below: these routes, their bodies and answers, and what each
/// means. The server names it on every answer and the client on every request, both in
/// [`VERSION_HEADER`], and [`PROTOCOL_ROUTE`] and `/healthz` say it as `protocol`.
/// `ctx protocol` prints the client's and its server's, which the ingest runner compares before
/// it starts a session.
///
/// Bump it by one, by hand, in the release that adds or removes a route or changes what a
/// route takes, answers or means in a way a client of the version before would misread; never
/// for a release that changes none of that. It is not the crate's version: most releases change
/// no route, and the two would only drift. A bump also sets the `*_SINCE` constant of each
/// route whose meaning it changed, so the server refuses that route to an older client, and
/// says so in `docs/deployment.md`.
///
/// - 0: a client or a server from before this number existed, which names none.
/// - 1: the v0.3 protocol. A window larger than one page is worked a page at a time:
///   [`PAGE_ROUTE`] records a page, and [`MARKER_ROUTE`] refuses to pass a window whose last
///   page no answer has listed.
/// - 2: a record put may name the hash of the record its writer read ([`PutRequest`]'s and
///   [`RecordFile`]'s `expect_sha256`), and a put whose record changed since is answered `409`
///   with a [`Stale`] body.
/// - 3: [`CHANGE_ROUTE`] deletes records and puts records in one commit ([`ChangeRequest`]), so
///   a record a page links goes together with the page's put that takes the link out.
/// - 4: `ctx dossier --named` lists only the records whose `name` or one of whose `aliases` is
///   the entity, and `ctx open --kind meeting` lists the meetings still `open` or `scheduled`,
///   both through [`COMMAND_ROUTE`]; a client sends them only from [`NAMED_SINCE`] and
///   [`OPEN_KIND_SINCE`].
/// - 5: the answers of `ctx pending`, `ctx delta` and `ctx open` name `author_kind` on each
///   message an agent or a bot wrote, so an entry without it is neither, and every author line
///   their text and `ctx resolve` print writes the author's kind in a slot before the name; the
///   ingest runner, whose `ctx` speaks the protocol of its own release, starts no session
///   against a server of another protocol, an older one among them.
/// - 6: the thread ledger. A change may carry the stamp of the thread whose extraction made it
///   ([`ThreadStamp`]), and the server writes that thread's ledger entry ([`crate::ledger`]),
///   puts its `Ctx-Thread` and `Ctx-Extractor` trailers on the commit, and answers with the
///   entry ([`StampedChange`]); a stamped change may have no puts. `thread --unit` reads one
///   thread's unit ([`crate::unit`]), including list-relayed Gmail's original sender for tiering.
///   Both are additions: what a client of protocol 5 sends means what it meant.
/// - 7: `ctx open --kind standing` lists the decided decisions and the live metrics through
///   [`COMMAND_ROUTE`], and [`SCOPED_CONTEXT_ROUTE`] takes `since`, an RFC 3339 time, and
///   `later`, which ask the context source for each item's `activity` after that time and a
///   merged change's `later_changes`. An older server refuses the kind and ignores both fields,
///   answering items with neither, which a client would read as no activity; a client sends
///   them only from [`REVISIT_SINCE`]. What a client of protocol 6 sends means what it meant.
/// - 8: [`SCOPED_CONTEXT_ROUTE`] takes `scopes`, a record's path, and answers its tracked, record
///   and raised reads from one run of the context source
///   ([`crate::context_source::record::RecordContext`]). An older server refuses it as a read of
///   no scope, so a client sends it only from [`SCOPES_SINCE`] and asks an older server for each
///   read. What a client of protocol 7 sends means what it meant.
pub const VERSION: u32 = 8;

/// The header in which a request names its deadline: the milliseconds its client will still
/// wait for the answer, its request timeout, which the server counts from when the request
/// reached it, so no clock of the client's goes into it. A server drops a request whose time ran
/// out before it started it, answering `504` and doing nothing; a server older than the header
/// reads none, so it changes no protocol version.
pub const DEADLINE_HEADER: &str = "X-Ctx-Deadline-Ms";

/// How long a client waits for one answer: what it names in [`DEADLINE_HEADER`]. A server holds
/// a command whose request names no deadline to this much from its arrival: a client older than
/// the header waited this long too, and gave up then.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// What a server answers, with `504`, a request whose deadline passed before it started it.
pub const DEADLINE_PASSED: &str = "deadline passed before the server started this request";

/// What a server answers, with `504`, a command it stopped part-way because its deadline passed
/// while it ran.
pub const DEADLINE_PASSED_RUNNING: &str =
    "deadline passed while the server ran this request, so it stopped it";

/// The header that carries the protocol version, in a request the client's and in an answer
/// the server's. A request without it is from a client of protocol 0.
pub const VERSION_HEADER: &str = "X-Ctx-Protocol";

/// An optional email claim on a write. It must match the independently authenticated caller.
pub const ACTOR_HEADER: &str = "Ctx-Actor";

/// The oldest client protocol that works a window a page at a time. An older client is answered
/// `409` on [`PAGE_ROUTE`], and on a move of the marker ([`MARKER_ROUTE`]) that would pass a
/// window with pages left: by that move it means to pass the whole window.
pub const PAGED_SINCE: u32 = 1;

/// The oldest server protocol that checks a put's `expect_sha256`. An older server reads the
/// field as one it does not know and writes the record unchecked, so a client sends a guarded
/// put only to a server of this protocol or later.
pub const GUARDED_SINCE: u32 = 2;

/// The oldest server protocol that takes [`CHANGE_ROUTE`]. An older server has no such route,
/// so a client sends a change only to a server of this protocol or later.
pub const CHANGED_SINCE: u32 = 3;

/// The oldest server protocol that takes `ctx dossier --named`. An older server refuses the flag
/// as an argument it does not know, which reads as if the client lacked it, so a client sends
/// `dossier --named` only to a server of this protocol or later.
pub const NAMED_SINCE: u32 = 4;

/// The oldest server protocol that takes `ctx open --kind`. An older server refuses the flag as
/// an argument it does not know, as it refuses `--named`, so a client sends `open --kind` only to
/// a server of this protocol or later.
pub const OPEN_KIND_SINCE: u32 = 4;

/// The oldest server protocol that takes a [`ThreadStamp`] on [`CHANGE_ROUTE`] and answers
/// `thread --unit`. An older server reads the stamp as a field it does not know and writes the
/// change with no ledger entry, and refuses `--unit` as an argument it does not know, so a
/// client sends either only to a server of this protocol or later.
pub const LEDGER_SINCE: u32 = 6;

/// The oldest server protocol that takes `ctx open --kind standing` and a scoped context read's
/// `since` and `later`. An older server refuses the kind as a value it does not know, and reads
/// the two fields as ones it does not know, answering items with no `activity` and no
/// `later_changes` as if there were none, so a client sends them only to a server of this
/// protocol or later.
pub const REVISIT_SINCE: u32 = 7;

/// The oldest server protocol that takes a scoped context read's `scopes`. An older server
/// answers `400`, so a client asks it for each of a record's reads.
pub const SCOPES_SINCE: u32 = 8;

/// The `expect_sha256` of a writer that found no record at the path: the put creates it, and is
/// stale if a record is there.
pub const ABSENT: &str = "absent";

/// The `code` of a [`Stale`] answer, by which a client tells it apart from any other `409`.
pub const STALE_RECORD: &str = "stale_record";

/// The hash a guarded put names, `record show` and `open` print, and the server checks: the
/// SHA-256 of the record's bytes, in lowercase hexadecimal.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Whether `expect` is what an `expect_sha256` may be: a [`sha256_hex`] or [`ABSENT`]. The
/// client checks it before it sends a guarded put and the server before it reads the record, so
/// the two take the same values.
#[must_use]
pub fn names_a_record_state(expect: &str) -> bool {
    expect == ABSENT
        || (expect.len() == 64
            && expect
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
}

/// The route that answers how the server is and which protocol version it speaks.
pub const HEALTH_ROUTE: &str = "/healthz";

/// The route that answers which protocol version the server speaks, and nothing else, to any
/// caller. `ctx protocol` asks it before [`HEALTH_ROUTE`]: on a `run.app` URL Cloud Run's own
/// front end answers `/healthz` with a `404` of its own, since it reserves paths that end in
/// `z`, so no answer from the server reaches the caller there. A server older than this route
/// answers it `404`, and from v0.3.2 on that `404` names the server's version in
/// [`VERSION_HEADER`], as every answer does; the client asks `/healthz` only after a `404` that
/// names none.
pub const PROTOCOL_ROUTE: &str = "/v1/protocol";

/// The route that answers whether this copy is ready: `200` once the record index build it
/// starts as it comes up is over, done or failed, which is what every request waits for, and
/// `503` until then, to any caller. A deployment's startup probe reads it, so no caller reaches
/// a copy whose every request would still wait for that build. No client asks it, so adding it
/// changed no protocol version.
pub const READY_ROUTE: &str = "/v1/ready";

/// The route that runs one allowlisted read command.
pub const COMMAND_ROUTE: &str = "/v1/command";
/// The route that writes one record.
pub const PUT_ROUTE: &str = "/v1/records/put";
/// The route that writes several records in one commit.
pub const PUT_BATCH_ROUTE: &str = "/v1/records/put-batch";
/// The route that removes one record.
pub const DELETE_ROUTE: &str = "/v1/records/delete";
/// The route that deletes records and puts records in one commit.
pub const CHANGE_ROUTE: &str = "/v1/records/change";
/// The route that moves the agent marker.
pub const MARKER_ROUTE: &str = "/v1/marker/advance";
/// The route that records a page of the window after the marker.
pub const PAGE_ROUTE: &str = "/v1/marker/page";
/// The route that answers what the tree's context source says about one window, with the
/// window id in place of `{id}`.
pub const CONTEXT_ROUTE: &str = "/v1/windows/{id}/context";
/// The route that answers context for a thread key or record path, or for a record's three reads
/// at once.
pub const SCOPED_CONTEXT_ROUTE: &str = "/v1/context";

/// [`CONTEXT_ROUTE`] for one window.
#[must_use]
pub fn context_path(window: &str) -> String {
    CONTEXT_ROUTE.replace("{id}", window)
}

/// The body of [`COMMAND_ROUTE`].
#[derive(Debug, Deserialize, Serialize)]
pub struct CommandRequest {
    pub argv: Vec<String>,
    /// Files on the caller's machine that `cite verify` names, sent as text, so a draft the
    /// server's tree does not hold is checked rather than matched against nothing.
    #[serde(default)]
    pub drafts: Vec<Draft>,
}

/// One file a remote caller's `cite verify` names, as the caller has it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Draft {
    pub content: String,
    /// The path exactly as the caller named it on the command line.
    pub path: String,
}

/// What one captured command run produced, as [`COMMAND_ROUTE`] answers it.
#[derive(Debug, Deserialize, Serialize)]
pub struct Captured {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: u8,
}

/// The body of [`PUT_ROUTE`].
#[derive(Debug, Deserialize, Serialize)]
pub struct PutRequest {
    pub content: String,
    /// The [`sha256_hex`] of the record the writer read, or [`ABSENT`] when it found none; the
    /// server refuses the put as [`Stale`] when the record no longer is that. A put without it
    /// is written whatever the record holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_sha256: Option<String>,
    pub path: String,
    #[serde(default)]
    pub session: Option<String>,
}

/// The body of [`PUT_BATCH_ROUTE`]: records written together, each checked against the tree
/// with every one of them in it, and committed in one commit or not at all.
#[derive(Debug, Deserialize, Serialize)]
pub struct PutBatchRequest {
    pub records: Vec<RecordFile>,
    #[serde(default)]
    pub session: Option<String>,
}

/// One record a batch writes: its tree path and its whole text, frontmatter and body, and the
/// hash of the record its writer read, as [`PutRequest`] carries it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RecordFile {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_sha256: Option<String>,
    pub path: String,
}

/// The body of [`DELETE_ROUTE`].
#[derive(Debug, Deserialize, Serialize)]
pub struct DeleteRequest {
    pub path: String,
    #[serde(default)]
    pub session: Option<String>,
}

/// The body of [`CHANGE_ROUTE`]: records deleted and records put, checked together against the
/// tree they leave and committed in one commit or not at all. Each delete names the hash of the
/// record its writer read, so a change sent again after it landed finds each file as it leaves
/// it and is answered as written.
#[derive(Debug, Deserialize, Serialize)]
pub struct ChangeRequest {
    pub deletes: Vec<DeleteFile>,
    pub puts: Vec<RecordFile>,
    #[serde(default)]
    pub session: Option<String>,
    /// The thread whose extraction made the change, whose ledger entry the server writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadStamp>,
}

/// The stamp of the thread whose extraction made a change ([`ChangeRequest::thread`]): what the
/// server writes as the thread's ledger entry. A change stamped `written` puts or deletes at
/// least one record; one stamped `unchanged`, `filtered` or `released` names none. `reason` says
/// why a thread was `filtered` or `released`, and only those carry one. `covered_through` is the
/// newest window the thread's unit held, which every outcome but `released` names: a release's
/// is the newest window of the thread's stored messages, which the server reads.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadStamp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_through: Option<String>,
    pub extractor: String,
    pub key: String,
    pub outcome: ledger::Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub version: String,
}

/// The answer to a stamped change: the entry the server wrote, and the commit and its record
/// changes when the change committed. A change with no puts commits nothing and names neither.
#[derive(Debug, Deserialize, Serialize)]
pub struct StampedChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<RecordChange>,
    pub ledger: ledger::Entry,
}

/// One record a change deletes: its tree path and the [`sha256_hex`] of the record its writer
/// read, which the server refuses the change as [`Stale`] when the record no longer is.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DeleteFile {
    pub expect_sha256: String,
    pub path: String,
}

/// The body of [`MARKER_ROUTE`].
#[derive(Debug, Deserialize, Serialize)]
pub struct MarkerRequest {
    #[serde(default)]
    pub session: Option<String>,
    pub window: String,
}

/// The body of [`PAGE_ROUTE`]: the window after the marker, and the pointer of the message the
/// page the agent has worked ends with, the `page.ends_at` that `ctx pending` listed.
#[derive(Debug, Deserialize, Serialize)]
pub struct PageRequest {
    pub ends_at: String,
    #[serde(default)]
    pub session: Option<String>,
    pub window: String,
}

/// One reason a write was refused, in the shape [`PUT_ROUTE`] answers with.
#[derive(Debug, Deserialize, Serialize)]
pub struct Finding {
    pub detail: String,
    pub kind: String,
    pub path: String,
}

/// The answer to a write that was committed and published.
#[derive(Debug, Deserialize, Serialize)]
pub struct Committed {
    pub commit: String,
    /// Per-record content changes; older answers that name only a commit remain readable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<RecordChange>,
}

/// Whether one successfully written record changed its content. `kept` names why the server
/// kept the stored text rather than the text sent (`equivalent`, `unicode-spelling`), or
/// `sent-again` for a write sent again after it had landed: the record already held what it
/// writes, so nothing was committed, and it reads `changed` because this write changed it.
#[derive(Debug, Deserialize, Serialize)]
pub struct RecordChange {
    pub path: String,
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
}

/// The answer to a write a check refused.
#[derive(Debug, Deserialize, Serialize)]
pub struct Refused {
    pub findings: Vec<Finding>,
}

/// The answer to a guarded put whose records changed since the writer read them, `409`: nothing
/// was written, and each path in `paths` is to be read again and written again.
#[derive(Debug, Deserialize, Serialize)]
pub struct Stale {
    pub code: String,
    pub error: String,
    pub paths: Vec<String>,
}

/// The answer to a marker advance.
#[derive(Debug, Deserialize, Serialize)]
pub struct MarkerResponse {
    /// Written as a JSON value: the marker's own field order is the marker file's, and this
    /// route has always answered it with its keys sorted.
    #[serde(serialize_with = "as_json_value")]
    pub marker: marker::Marker,
}

/// The answer to a page record.
#[derive(Debug, Deserialize, Serialize)]
pub struct PageResponse {
    pub page: marker::Page,
}

/// Writes `value` as a `serde_json::Value` writes it, with every map's keys sorted.
fn as_json_value<T, S>(value: &T, serializer: S) -> Result<S::Ok, S::Error>
where
    T: Serialize,
    S: Serializer,
{
    serde_json::to_value(value)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}
