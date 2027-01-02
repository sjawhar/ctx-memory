//! Command-line parsing and dispatch for tree commands.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use anyhow::{anyhow, Context as _, Result};
use chrono::{DateTime, NaiveDate, Utc};
use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::api::{github, google};
use crate::context::Context;
use crate::context_source::Scope;
use crate::cursor::{self, AdvanceOutcome, Cursors};
use crate::db;
use crate::delta::{self, Served};
use crate::eligibility::check::{
    self as eligible_check, read_list, read_requests, Expectations, Outcome as CheckOutcome,
};
use crate::eligibility::report::{self as eligible, Range, Selection};
use crate::eligibility::{Decision, Eligibility};
use crate::exclude::Exclusion;
use crate::fetch::{self, FetchOptions, ReplayOptions};
use crate::git;
use crate::lease::{self, Lease};
use crate::marker::{self, Marker};
use crate::open::{
    self, apply_staleness, open_items_with_filters, parse_linked, LinkedFilter, OpenFilter,
    OpenItemView, OpenKind,
};
use crate::output::{self, Outcome, Sink};
use crate::plugin::{run_external, PluginEnv};
use crate::proc;
use crate::protocol::{names_a_record_state, ABSENT};
use crate::records_schema;
use crate::redact;
use crate::remote;
use crate::resolve::{self, Reach, Resolved};
use crate::schema::today_utc;
use crate::search;
use crate::server;
use crate::session_id;
use crate::slack_login;
use crate::source::{
    self, FetchRequest, Request as SourceRequest, ResolveRequest, Session, SourceRef,
};
use crate::store::Keep;
use crate::sweep;
use crate::thread::{self, Citing, ThreadInfo, ThreadView};
use crate::tree::Doc;
use crate::windows::{self, SourceManifest, Status, Window, WindowId};

#[derive(Parser)]
#[command(name = "ctx", version, arg_required_else_help = true)]
pub struct Cli {
    /// Path to the markdown tree.
    #[arg(long, env = "CTX_MEMORY", global = true)]
    pub memory: Option<PathBuf>,

    /// Emit JSON instead of prose.
    #[arg(long, global = true)]
    pub json: bool,

    /// Apply the exclusion settings of the built-in sources (`exclude_list_ids`,
    /// `exclude_repository_ids`, `exclude_keys`, `exclude_terms`, `exclude_repositories`,
    /// `exclude_emails` and their variables). Without
    /// it they are refused, and `fetch` and `serve` stop before they read anything; a ctx too
    /// old to apply them refuses this argument instead.
    #[arg(long, global = true)]
    pub content_net: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug)]
pub struct GlobalArgs {
    pub memory: Option<PathBuf>,
    pub json: bool,
}

impl From<&Cli> for GlobalArgs {
    fn from(cli: &Cli) -> Self {
        Self {
            memory: cli.memory.clone(),
            json: cli.json,
        }
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Print the tree rules page.
    Rules,
    /// Check built-in source settings and report missing links, stale items, and missing provenance.
    Sweep,
    /// Search the tree, ranking direct sources ahead of summaries.
    Search {
        query: String,
        /// Include only direct-source records.
        #[arg(long)]
        verbatim: bool,
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// Find documents that mention an entity.
    Dossier {
        entity: String,
        /// List only the records whose `name` or one of whose `aliases` is the entity, each
        /// with its path, type, name and aliases, and none of the records that mention it.
        #[arg(long)]
        named: bool,
    },
    /// List open decisions, commitments, and questions, or with --kind meeting the meetings
    /// still open or scheduled, or with --kind standing the decided decisions and live metrics.
    Open {
        /// List this kind of record in place of the open items: `meeting` lists the meetings
        /// whose status is `open` or `scheduled`, whatever their date, by date, each with its
        /// `date` and, in `sources`, the frontmatter's source strings as written, which may be
        /// free text: its top-level `source`, the `pointer` and `source` of each entry of its
        /// `sources` list and the `source` of each of its `quotes`. `--threads` is the list of
        /// the threads it cites. The other filters apply to them as to any item: `--overdue`
        /// still keeps the items past their `revisit_by` or `due`, not the meetings whose date
        /// passed. `standing` lists the records that stand until something newer changes them:
        /// the decisions whose status is `decided` and the metrics whose status is `current`,
        /// `active` or `open`, each with its days past `revisit_by` or `due`; it needs a server
        /// of protocol 7 or later.
        #[arg(long, value_enum)]
        kind: Option<OpenKind>,
        #[arg(
            long,
            value_name = "FIELD=VALUE[,VALUE…]",
            value_parser = parse_linked
        )]
        linked: Vec<LinkedFilter>,
        /// Keep the items one of these people owns: each is a whole name that is the owner, one
        /// of the names the owner joins with `and` or commas, or the name or an alias of a person
        /// record the owner links. One name that holds `and` or a comma is read as the names they
        /// join, so inside a shared owner it cannot be matched whole. Names compare word by word,
        /// each character lowercased, with no Unicode case folding or normalization beyond that.
        #[arg(long, value_name = "NAME", value_delimiter = ',')]
        owner: Vec<String>,
        /// Keep the items that wait on one of these people, matched as `--owner` matches.
        #[arg(long = "waiting-on", value_name = "NAME", value_delimiter = ',')]
        waiting_on: Vec<String>,
        /// Keep the items whose `revisit_by` or `due` date has passed.
        #[arg(long)]
        overdue: bool,
        #[arg(long)]
        threads: bool,
    },
    /// Fetch all configured sources into a durable window, or with --replay deliver a cohort's
    /// messages again.
    Fetch(FetchArgs),
    /// Inspect or write a window's record delta.
    Delta {
        #[arg(long)]
        window: Option<String>,
        #[arg(long)]
        write: bool,
        #[arg(long, conflicts_with = "write")]
        threads: bool,
    },

    /// Inspect durable source cursors.
    Cursor {
        #[command(subcommand)]
        command: CursorCommand,
    },
    /// List the completed windows the agent has not handled yet, at most one page of their
    /// new messages.
    Pending {
        /// Handle at most this many windows, oldest first, and leave the rest for the next
        /// cycle. Omitted, every pending window is listed.
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        threads: bool,
    },
    /// Describe the threads named by source pointers or record paths, or with --unit build one
    /// thread's unit: its eligible messages, the records that cite it, the records of other
    /// threads the joins find, and its ledger entry.
    Thread {
        #[arg(conflicts_with = "unit")]
        pointers: Vec<String>,
        #[arg(long = "record", value_name = "PATH", conflicts_with = "unit")]
        records: Vec<String>,
        /// Build the unit of the thread with this key.
        #[arg(long, value_name = "KEY")]
        unit: Option<String>,
        /// With --unit: a named replay, in which every message of the thread is new.
        #[arg(long, requires = "unit", conflicts_with_all = ["pointers", "records"])]
        replay: bool,
        /// With --unit: the unit's cap, in estimated tokens (150000 when omitted).
        #[arg(
            long,
            value_name = "N",
            requires = "unit",
            conflicts_with_all = ["pointers", "records"]
        )]
        max_tokens: Option<usize>,
    },
    /// List or count what the eligibility rule keeps and drops in stored windows.
    Eligible(EligibleArgs),
    /// Print context for exactly one window, thread or record.
    #[command(group(clap::ArgGroup::new("scope").required(true).args(["window", "thread", "record", "tracked", "raised"])))]
    Context {
        window: Option<String>,
        #[arg(long)]
        thread: Option<String>,
        #[arg(long)]
        record: Option<String>,
        /// A record read for what it tracks: only the subjects its own text names, its
        /// provenance (`source`, `sources`, `quote`, `quotes`) left out and no thread it cites
        /// read, as `ctx settle` judges it.
        #[arg(long, value_name = "PATH")]
        tracked: Option<String>,
        /// A record read for where it was raised: only the GitHub items its provenance cites, as
        /// `ctx settle` reads one that tracks nothing.
        #[arg(long, value_name = "PATH")]
        raised: Option<String>,
        /// Send at most this many subjects (at most 30).
        #[arg(long, value_name = "N")]
        max_subjects: Option<usize>,
        /// Let the context source run at most this many seconds (at most 60).
        #[arg(long, value_name = "SECONDS")]
        seconds: Option<u64>,
    },
    /// Inspect or advance the agent marker, or record a page of the window after it.
    Marker {
        #[command(subcommand)]
        command: MarkerCommand,
    },
    /// Resolve citation pointers from the local store. Exits 1 when a pointer is invalid,
    /// names no configured source, names no message without --thread, or its source fails to
    /// resolve it; a --thread of a thread the store holds whose messages the eligibility rule
    /// drops all exits 0 even then, and gives the source's failure as `live_error`.
    Resolve {
        #[arg(long)]
        thread: bool,
        #[arg(long, requires = "thread", value_name = "N")]
        newest: Option<NonZeroUsize>,
        pointers: Vec<String>,
    },
    /// Verify citations in tree documents.
    Cite {
        #[command(subcommand)]
        command: CiteCommand,
    },
    /// Run a configured source and print its protocol stream.
    Source {
        #[command(subcommand)]
        command: SourceCommand,
    },
    /// Print the active tree state paths.
    State {
        #[command(subcommand)]
        command: StateCommand,
    },
    /// Show a record, or write or remove one through the server.
    Record {
        #[command(subcommand)]
        command: RecordCommand,
    },
    /// Sign in to Slack for the fetch job, or print the manifest of the app it signs in with.
    Slack {
        #[command(subcommand)]
        command: SlackCommand,
    },
    /// Hold a role's lease while a program runs.
    Lease {
        #[command(subcommand)]
        command: LeaseCommand,
    },
    /// Migrate or inspect the Postgres database `CTX_DATABASE_URL` names.
    Db {
        #[command(subcommand)]
        command: DbCommand,
    },
    /// Close the open commitments and questions whose items are settled, and mark the meetings
    /// whose date passed with no notes stored, by the tree's `[settle]` table: through the
    /// server, with no model call.
    Settle(crate::settle::SettleArgs),
    /// Extract threads through the server: build each thread's unit, make one model call,
    /// check the answer, check the statuses it gives in a second call, and write the thread's
    /// records in one stamped change.
    Extract(ExtractArgs),
    /// Forward requests on loopback to a model gateway using the job's identity.
    ModelProxy {
        #[arg(long)]
        listen: std::net::SocketAddr,
        #[arg(long)]
        upstream: reqwest::Url,
    },
    /// Serve read commands and record writes over HTTP.
    Serve(server::ServeArgs),
    /// Sign in to a remote ctx server with a Google Desktop app.
    Login {
        /// Use this loopback port, for example when forwarding it over SSH.
        #[arg(long)]
        callback_port: Option<u16>,
        /// Paste the browser's full loopback redirect URL instead of listening for it.
        #[arg(long)]
        paste: bool,
    },
    /// Print the protocol version this ctx speaks to a server and, when a server is configured,
    /// the one that server speaks (0 for a server older than the version header).
    Protocol,
    /// Print the Google MCP requests each credential made on a Pacific date, the sources that
    /// made them, and any daily limit Google answered, from the usage files of the data
    /// directory and the state base.
    Status {
        /// The Pacific date (`America/Los_Angeles`); today's when omitted.
        #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_date)]
        date: Option<NaiveDate>,
    },
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

/// Arguments of `ctx extract`.
#[derive(clap::Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ExtractArgs {
    #[command(subcommand)]
    pub command: Option<ExtractCommand>,
    /// The threads to extract, by key, in order.
    #[arg(value_name = "KEY")]
    pub keys: Vec<String>,
    /// A named replay: every message of each thread is new.
    #[arg(long)]
    pub replay: bool,
    /// Each unit's cap, in estimated input tokens, which the extractor version holds.
    #[arg(long, value_name = "N", default_value_t = crate::unit::MAX_TOKENS)]
    pub max_tokens: usize,
    /// The run's name: the K-th thread's `message_end` line and commits name the session
    /// `<SESSION>.t<K>`.
    #[arg(long, default_value = "ctx-extract")]
    pub session: String,
    /// The number K of the first key in the run.
    #[arg(long, value_name = "K", default_value_t = 1)]
    pub first: usize,
    /// Print the extractor version and exit.
    #[arg(long = "version")]
    pub print_version: bool,
}

/// What `ctx extract` does besides extracting threads.
#[derive(Subcommand, Debug)]
pub enum ExtractCommand {
    /// Pass a held thread: the server writes its `released` ledger entry.
    Release {
        key: String,
        /// Why the thread is passed, which the entry keeps.
        #[arg(long)]
        reason: String,
    },
    /// Check `extract.toml`'s filter rules against samples, with no server.
    Filter {
        /// The `extract.toml` to check.
        #[arg(long, value_name = "TOML")]
        check: PathBuf,
        /// Samples, one JSON object a line: `expect` (`drop` or `keep`), `stream`, `text`, and
        /// optionally `pointer`.
        #[arg(long, value_name = "FILE")]
        samples: PathBuf,
    },
}

/// Arguments of `ctx fetch`.
#[derive(clap::Args, Debug)]
pub struct FetchArgs {
    #[arg(long, value_parser = parse_window_end, conflicts_with = "replay")]
    window_end: Option<DateTime<Utc>>,
    #[arg(
        long = "source",
        value_name = "ID",
        num_args = 1..,
        conflicts_with = "replay"
    )]
    source: Vec<String>,
    /// Before reading the sources, add each issue and pull request that a window after the
    /// marker names to the GitHub source's watch list, so this fetch and the next read their
    /// review requests and assignments.
    #[arg(long, conflicts_with = "replay")]
    watch_waiting: bool,
    /// Before reading the sources, add the issues and pull requests a file names, one
    /// `github:<owner>/<repo>#<number>` a line, to the GitHub source's watch list, so this
    /// fetch and the next read their review requests and assignments.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["replay", "watch_waiting"])]
    watch_items: Option<PathBuf>,
    /// Before reading the sources, add each open pull request of the repository OWNER/NAME
    /// whose pending review requests name the GitHub source's person to its watch list, so this
    /// fetch reads their review facts, however long ago they last changed. The source must read
    /// the repository: an installation lists it, or `public_repositories` names it.
    #[arg(long, value_name = "OWNER/NAME", conflicts_with = "replay")]
    seed_open_requests: Option<String>,
    /// Deliver again, as new messages in new windows, the messages a cohort file lists, one line
    /// each: the window that first delivered it, a tab, and its pointer, sorted by window, then
    /// pointer. Each run takes the next whole windows of the file, writes one window for each
    /// with every message as the store holds it now, leaves out what the deployment excludes,
    /// and notes them in replay/<cohort file name>.json in the data directory, which holds the
    /// cohort's SHA-256 and refuses another cohort of the same name. It reads no source and moves
    /// no cursor.
    #[arg(long, value_name = "COHORT")]
    replay: Option<PathBuf>,
    /// With --replay: the most messages one run keeps, excluded ones not counted. The first
    /// window not yet replayed is taken whole even when it keeps more.
    #[arg(long, value_name = "N", default_value = "350", requires = "replay")]
    max_messages: NonZeroUsize,
    /// With --replay: the most cohort windows that keep a message one run takes.
    #[arg(long, value_name = "M", default_value = "25", requires = "replay")]
    max_windows: NonZeroUsize,
}

/// Arguments of `ctx eligible`.
#[derive(clap::Args, Debug)]
pub struct EligibleArgs {
    /// List each new message of this window with its verdict.
    #[arg(long, conflicts_with_all = ["from", "until"], required_unless_present = "from")]
    window: Option<String>,
    /// Count verdicts in every window at or after this one; the id need not name a window.
    #[arg(long)]
    from: Option<String>,
    /// With --from: the last window to count, inclusive.
    #[arg(long, requires = "from")]
    until: Option<String>,
    /// With --window: list only kept or only dropped messages.
    #[arg(long, value_enum, requires = "window")]
    only: Option<Decision>,
    /// Judge the windows --from selects against the expectations and print the C1 report;
    /// exit 1 when a check fails or nothing could be judged.
    #[arg(long, requires = "from")]
    check: bool,
    /// With --check: pointers that must be kept, one a line.
    #[arg(long, value_name = "FILE", requires = "check")]
    expect_kept: Option<PathBuf>,
    /// With --check: items (`github:<owner>/<repo>#<n>`) that must have a kept ready
    /// review-request record, one a line.
    #[arg(long, value_name = "FILE", requires = "check")]
    expect_ready: Option<PathBuf>,
    /// With --check: the review-request lines the fill's fetches logged.
    #[arg(long, value_name = "FILE", requires = "check")]
    requests: Option<PathBuf>,
    /// With --check: write every row, with its window and author, as JSON Lines.
    #[arg(long, value_name = "FILE", requires = "check")]
    rows: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum SlackCommand {
    /// Sign in through the browser and save the Slack credential. It asks for the user scopes
    /// the tree's Slack sources read with: the five channel scopes, and the four direct-message
    /// scopes only when a Slack source sets `direct_messages = true`.
    Login,
    /// Print the manifest the ctx-memory Slack app must have for this tree: the user scopes
    /// `ctx slack login` asks for here. Paste it on the app's App Manifest page.
    Manifest,
}

#[derive(Subcommand)]
pub enum LeaseCommand {
    /// Run a program while this copy holds the lease of `role`, in the bucket
    /// `CTX_LEASE_BUCKET` names (with no bucket the program runs with no lease). Signals that
    /// stop a job are passed on to the program, and a program whose lease is lost is stopped.
    /// Exits with the program's status, 128 plus the signal that ended it, `--held-status` when
    /// another copy holds the lease, or 1 when the lease cannot be taken or is lost.
    Run {
        /// The role: a lowercase letter, then lowercase letters, digits and '-'.
        role: String,
        /// The status to exit with, starting nothing, when another copy holds the lease.
        #[arg(long, value_name = "N", default_value_t = 3)]
        held_status: u8,
        /// The program and its arguments, after `--`.
        #[arg(last = true, required = true, value_name = "PROGRAM")]
        program: Vec<OsString>,
    },
}

/// The Postgres database: `CTX_DATABASE_URL` names it, `CTX_DATABASE_PASSWORD` set to
/// `google-metadata` signs in with the metadata server's access token, and `CTX_DATABASE_CA`
/// holds the PEM text of the certificate authority its certificate must chain to.
#[derive(Subcommand)]
pub enum DbCommand {
    /// Apply the migrations this ctx holds that the database lacks, then grant and revoke
    /// memberships of the group roles. A migration applied with other text is refused.
    Migrate {
        /// Make USER a member of ROLE, one of `ctx_writer`, `ctx_fetcher`, `ctx_syncer`,
        /// `ctx_reader`, `ctx_replayer` and `ctx_restorer`.
        #[arg(long = "grant", value_name = "ROLE=USER", value_parser = db::migrate::parse_membership)]
        grants: Vec<(String, String)>,
        /// Take ROLE from USER; a user that is no member is no error.
        #[arg(long = "revoke", value_name = "ROLE=USER", value_parser = db::migrate::parse_membership)]
        revokes: Vec<(String, String)>,
    },
    /// Print the schema version, the graph's revision, the record counts, the fence, and the
    /// group roles each user holds.
    Status,
}

#[derive(Subcommand)]
pub enum RecordCommand {
    /// Print a record's whole text, frontmatter and body, as the tree holds it.
    Show {
        /// Tree-relative path of the record, such as `decisions/renewal.md`.
        path: String,
    },
    /// Write a record, reading it from standard input or from a file; with `--batch`, several
    /// records in one commit.
    Put {
        /// Tree-relative path of the record, such as `decisions/renewal.md`.
        #[arg(required_unless_present = "batch")]
        path: Option<String>,
        /// `-` reads the record from standard input; anything else names a file.
        #[arg(default_value = "-")]
        source: String,
        /// The `sha256` `ctx record show --json` gave for the record this write changes, or
        /// `absent` for a new one. The server refuses the write as `stale_record` when the
        /// record no longer is what was read; read it again and write it again.
        #[arg(
            long,
            value_name = "HEX|absent",
            value_parser = parse_expect_sha256,
            conflicts_with = "batch"
        )]
        expect_sha256: Option<String>,
        /// Write several records in one commit, each checked against the tree with all of them
        /// in it, so new records may link each other. `-` reads them from standard input,
        /// anything else names a file: a JSON list of `{"path": …, "content": …}` objects, each
        /// with an optional `"expect_sha256"`.
        #[arg(long, value_name = "SOURCE", conflicts_with_all = ["path", "source"])]
        batch: Option<String>,
    },
    /// Remove a record. With `--expect-sha256`, the removal is one change: the record goes, with
    /// each `--rm`, and each `--put` is written, in one commit checked as a whole, so a record a
    /// page links goes together with the page's put that takes the link out, and records that
    /// link only each other go together.
    Rm {
        /// Tree-relative path of the record.
        path: String,
        /// The `sha256` `ctx record show --json` gave for the record this removes. The server
        /// refuses the change as `stale_record` when the record no longer is what was read.
        #[arg(long, value_name = "HEX", value_parser = parse_removed_sha256)]
        expect_sha256: Option<String>,
        /// Another record removed in the same change: its path and the `sha256` `ctx record show
        /// --json` gave for it. Repeat it for each record.
        #[arg(
            long = "rm",
            num_args = 2,
            value_names = ["PATH", "HEX"],
            requires = "expect_sha256"
        )]
        also_rm: Vec<String>,
        /// A record written in the same commit as the removal, such as the page that linked the
        /// removed record: its path, the file that holds its whole text (`-` for standard input,
        /// once), and the `sha256` `ctx record show --json` gave for the text it replaces, or
        /// `absent` for a new record. Repeat it for each record.
        #[arg(
            long,
            num_args = 3,
            value_names = ["PATH", "FILE", "HEX|absent"],
            requires = "expect_sha256"
        )]
        put: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum CiteCommand {
    /// Verify pointer resolution and quoted text. Exits 1 when a quote is broken or nothing
    /// could check it.
    Verify {
        #[arg(long)]
        live: bool,
        files: Vec<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum SourceCommand {
    /// Run a configured source.
    Run {
        id: String,
        #[arg(long, value_enum, default_value_t = SourceOperation::Fetch)]
        op: SourceOperation,
    },
}

#[derive(Clone, Copy, Debug, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum SourceOperation {
    Fetch,
    Resolve,
}

#[derive(Subcommand)]
pub enum StateCommand {
    /// Print the state directory, SQLite store path, and data directory.
    Path,
}

#[derive(Subcommand)]
pub enum CursorCommand {
    /// Print every stored source-stream cursor.
    Show,
}

#[derive(Subcommand)]
pub enum MarkerCommand {
    /// Print the window the agent has handled up to, and the page of the window after it.
    Show,
    /// Move the marker to a completed window after the commit that handled it.
    Advance { window: String },
    /// Record that the agent has worked the window after the marker through the page `ctx
    /// pending` lists, after the commit that wrote its records: `ends_at` is the page's
    /// `page.ends_at`, the pointer of the message the page ends with.
    Page { window: String, ends_at: String },
}

impl Command {
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::Rules => "rules".to_owned(),
            Self::Sweep => "sweep".to_owned(),
            Self::Search { .. } => "search".to_owned(),
            Self::Dossier { .. } => "dossier".to_owned(),
            Self::Open { .. } => "open".to_owned(),
            Self::Fetch(_) => "fetch".to_owned(),
            Self::Delta { .. } => "delta".to_owned(),
            Self::Cursor {
                command: CursorCommand::Show,
            } => "cursor show".to_owned(),
            Self::Pending { .. } => "pending".to_owned(),
            Self::Thread { .. } => "thread".to_owned(),
            Self::Eligible(_) => "eligible".to_owned(),
            Self::Context { .. } => "context".to_owned(),
            Self::Marker {
                command: MarkerCommand::Show,
            } => "marker show".to_owned(),
            Self::Marker {
                command: MarkerCommand::Advance { .. },
            } => "marker advance".to_owned(),
            Self::Marker {
                command: MarkerCommand::Page { .. },
            } => "marker page".to_owned(),
            Self::Resolve { .. } => "resolve".to_owned(),
            Self::Cite {
                command: CiteCommand::Verify { .. },
            } => "cite verify".to_owned(),
            Self::Source {
                command: SourceCommand::Run { .. },
            } => "source run".to_owned(),
            Self::State {
                command: StateCommand::Path,
            } => "state path".to_owned(),
            Self::Record {
                command: RecordCommand::Show { .. },
            } => "record show".to_owned(),
            Self::Record {
                command: RecordCommand::Put { .. },
            } => "record put".to_owned(),
            Self::Record {
                command: RecordCommand::Rm { .. },
            } => "record rm".to_owned(),
            Self::Slack {
                command: SlackCommand::Login,
            } => "slack login".to_owned(),
            Self::Slack {
                command: SlackCommand::Manifest,
            } => "slack manifest".to_owned(),
            Self::Lease {
                command: LeaseCommand::Run { .. },
            } => "lease run".to_owned(),
            Self::Db {
                command: DbCommand::Migrate { .. },
            } => "db migrate".to_owned(),
            Self::Db {
                command: DbCommand::Status,
            } => "db status".to_owned(),
            Self::Extract(ExtractArgs {
                command: Some(ExtractCommand::Release { .. }),
                ..
            }) => "extract release".to_owned(),
            Self::Extract(ExtractArgs {
                command: Some(ExtractCommand::Filter { .. }),
                ..
            }) => "extract filter".to_owned(),
            Self::Extract(_) => "extract".to_owned(),
            Self::ModelProxy { .. } => "model-proxy".to_owned(),
            Self::Serve(_) => "serve".to_owned(),
            Self::Settle(_) => "settle".to_owned(),
            Self::Login { .. } => "login".to_owned(),
            Self::Protocol => "protocol".to_owned(),
            Self::Status { .. } => "status".to_owned(),
            Self::External(arguments) => arguments
                .first()
                .and_then(|argument| argument.to_str())
                .map_or_else(|| "external".to_owned(), str::to_owned),
        }
    }

    /// How this command reaches a configured server: the one place that decides it.
    ///
    /// The server's `/v1/command` runs reads on behalf of a caller that holds no write lease
    /// and owns none of the files a write touches, so it runs only what answers
    /// [`Remote::Forward`] here, and the client forwards only that. Each variant says so for
    /// itself, and a new one has to decide: there is no catch-all arm that would let the next
    /// writing flag through the read door the way `delta --write` did.
    #[must_use]
    pub fn remote(&self) -> Remote<'_> {
        match self {
            Self::Rules
            | Self::Sweep
            | Self::Search { .. }
            | Self::Dossier { .. }
            | Self::Open { .. }
            | Self::Pending { .. }
            | Self::Thread { .. }
            | Self::Eligible(EligibleArgs { check: false, .. })
            | Self::Resolve { .. }
            | Self::Marker {
                command: MarkerCommand::Show,
            }
            | Self::Cite {
                command: CiteCommand::Verify { .. },
            }
            | Self::Record {
                command: RecordCommand::Show { .. },
            }
            // Without `--write` the command prints the delta and writes nothing.
            | Self::Delta { write: false, .. } => Remote::Forward,
            Self::Record {
                command: RecordCommand::Put {
                    batch: Some(source),
                    ..
                },
            } => Remote::PutBatch { source },
            Self::Record {
                command:
                    RecordCommand::Put {
                        path,
                        source,
                        expect_sha256,
                        batch: None,
                    },
            } => Remote::Put {
                // clap requires a path whenever `--batch` is absent.
                path: path.as_deref().unwrap_or_default(),
                source,
                expect_sha256: expect_sha256.as_deref(),
            },
            // clap requires `--expect-sha256` for each `--rm` and `--put`, so a removal without
            // it names nothing else.
            Self::Record {
                command:
                    RecordCommand::Rm {
                        path,
                        expect_sha256: None,
                        ..
                    },
            } => Remote::Rm { path },
            Self::Record {
                command:
                    RecordCommand::Rm {
                        path,
                        expect_sha256: Some(expect_sha256),
                        also_rm,
                        put,
                    },
            } => Remote::Change {
                path,
                expect_sha256,
                also_rm,
                puts: put,
            },
            Self::Marker {
                command: MarkerCommand::Advance { window },
            } => Remote::MarkerAdvance { window },
            Self::Marker {
                command: MarkerCommand::Page { window, ends_at },
            } => Remote::MarkerPage { window, ends_at },
            Self::Context {
                max_subjects,
                seconds,
                ..
            } => self.context_scope().map_or(Remote::Local, |scope| Remote::Context {
                scope,
                limits: crate::context_source::Limits::capped(*max_subjects, *seconds),
            }),
            Self::Protocol => Remote::Protocol,
            Self::Settle(arguments) => Remote::Settle(arguments),
            // `--write` replaces the window's `delta.json`, `delta.md` and
            // `open-snapshot.json`, which the fetch job owns.
            Self::Delta { write: true, .. }
            // A fetch moves cursors and publishes a window, and a source run's scratch state,
            // the cursors and the state paths are this machine's own.
            | Self::Fetch(_)
            | Self::Source { .. }
            | Self::Cursor { .. }
            | Self::State { .. }
            // The usage files it reads are this machine's data directory and state base.
            | Self::Status { .. }
            | Self::Slack { .. }
            | Self::Login { .. }
            // `lease run` takes a lease and runs a program on this machine.
            | Self::Lease { .. }
            // The database is this machine's own connection, never a server's.
            | Self::Db { .. }
            | Self::Extract(_)
            | Self::ModelProxy { .. }
            | Self::Serve(_)
            // Its check flags name files on the caller's machine, which a server must never
            // read as its own.
            | Self::Eligible(EligibleArgs { check: true, .. })
            // What an external subcommand does is its own business.
            | Self::External(_) => Remote::Local,
        }
    }

    /// The scope `ctx context` names: its window, thread, record, tracked or raised record, the first
    /// given; `None` for any other command or a context command that names none.
    fn context_scope(&self) -> Option<Scope<&str>> {
        let Self::Context {
            window,
            thread,
            record,
            tracked,
            raised,
            ..
        } = self
        else {
            return None;
        };
        window
            .as_deref()
            .map(Scope::Window)
            .or_else(|| thread.as_deref().map(Scope::Thread))
            .or_else(|| record.as_deref().map(Scope::Record))
            .or_else(|| tracked.as_deref().map(Scope::Tracked))
            .or_else(|| raised.as_deref().map(Scope::Raised))
    }
}

/// Where one command runs when a server is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remote<'a> {
    /// This machine's own work, never sent to a server, and refused by one however it is
    /// spelled.
    Local,
    /// A read the server runs through `/v1/command`, answering with what it printed.
    Forward,
    /// `record put`: the record goes to `/v1/records/put`, read from `source` (`-` is
    /// standard input), with the hash of the record its writer read when it names one.
    Put {
        path: &'a str,
        source: &'a str,
        expect_sha256: Option<&'a str>,
    },
    /// `record put --batch`: the records go to `/v1/records/put-batch` together, read as a
    /// JSON list from `source` (`-` is standard input).
    PutBatch { source: &'a str },
    /// `record rm`: `/v1/records/delete`.
    Rm { path: &'a str },
    /// `record rm --expect-sha256`: one change to `/v1/records/change`, which removes `path`,
    /// whose record held the text of hash `expect_sha256`, removes `also_rm`, each `[path,
    /// hash]` in turn, and writes `puts`, each `[path, file, hash]` in turn.
    Change {
        path: &'a str,
        expect_sha256: &'a str,
        also_rm: &'a [String],
        puts: &'a [String],
    },
    /// `marker advance`: `/v1/marker/advance`, under the server's write lease.
    MarkerAdvance { window: &'a str },
    /// `marker page`: `/v1/marker/page`, under the server's write lease.
    MarkerPage { window: &'a str, ends_at: &'a str },
    /// Context scoped to a window, thread or record, restricted to the tree's callers.
    Context {
        scope: Scope<&'a str>,
        limits: crate::context_source::Limits,
    },
    /// `protocol`: the client's own protocol version, and `GET /v1/protocol` for the server's,
    /// or `GET /healthz` for a server older than that route and the version header.
    Protocol,
    /// `settle`: a pass this machine runs, which reads and writes through the server's own read
    /// and write routes ([`crate::settle`]).
    Settle(&'a crate::settle::SettleArgs),
}

#[derive(Serialize)]
struct RulesPayload<'a> {
    path: String,
    bytes: usize,
    text: &'a str,
    /// The record the rules page names in its `cycle_log` field as the tree's cycle log, where
    /// each ingest cycle writes its entry, so the runner can tell that entry from the records a
    /// cycle wrote for its windows; `null` when the page names none.
    cycle_log: Option<&'a str>,
    ingest_notes: Option<&'a str>,
    ingest_notes_status: Option<&'static str>,
    /// The tree's own record schemas, so a writer sees which fields its record type requires
    /// before it writes, rather than after the server refuses the write.
    schemas: Vec<records_schema::SchemaFile>,
    /// The tree's `[settle]` table, with, for its meeting rule, the transcript list of its
    /// `extract.toml`, which `ctx settle` reads; `null` when the tree sets none or the meeting
    /// rule cannot read that list ([`crate::settle::rules`]).
    settle: Option<crate::settle::Rules>,
    /// Why the meeting rule cannot read the transcript list, naming the file. Only `ctx settle`
    /// fails on it; the rules answer stands for every other reader.
    #[serde(skip_serializing_if = "Option::is_none")]
    settle_error: Option<String>,
    /// The tree's `extract.toml`, parsed: the settings only the thread ingest reads. `null`
    /// when the tree has none or it cannot be read.
    extract: serde_json::Value,
    /// Why `extract.toml` could not be read, when it could not. Only `thread --unit`, which the
    /// thread ingest reads, fails on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    extract_error: Option<String>,
}

#[derive(Serialize)]
struct RecordShowPayload<'a> {
    path: String,
    /// The hash a write of this record names as the text it read (`ctx record put
    /// --expect-sha256`).
    sha256: String,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    frontmatter: Option<serde_json::Value>,
    /// Every pointer the record cites, anywhere in its text, as every reader of citations in ctx
    /// finds them ([`crate::delta::cited_pointers`]); with `--json` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    cites: Option<Vec<String>>,
}

#[derive(Serialize)]
struct OpenPayload {
    items: Vec<OpenItemView>,
}

#[derive(Serialize)]
struct ThreadPayload {
    threads: Vec<ThreadInfo>,
}

#[derive(Serialize)]
struct DeltaThreadPayload<'a> {
    #[serde(flatten)]
    delta: &'a delta::Delta,
    threads: Vec<ThreadView>,
}

#[derive(Serialize)]
struct ResolvePayload {
    results: Vec<Resolved>,
}

#[derive(Serialize)]
struct StatePathPayload {
    state_dir: String,
    store: String,
    data_dir: String,
}

#[derive(Serialize)]
struct FetchPayload<'a> {
    window: &'a str,
    /// The window a `--replay` window delivers again; a fetch's own answer has no such field.
    #[serde(skip_serializing_if = "Option::is_none")]
    replay_of: Option<&'a str>,
    exit_status: Status,
    sources: &'a BTreeMap<String, SourceManifest>,
    /// The window's warnings, as its manifest holds them.
    warnings: &'a [String],
    delta: FetchDeltaPayload,
    cursors: &'a AdvanceOutcome,
}

impl<'a> FetchPayload<'a> {
    fn new(published: &'a fetch::Published, cursors: &'a AdvanceOutcome) -> Self {
        let manifest = &published.manifest;
        Self {
            window: published.window.id.as_str(),
            replay_of: manifest.replay_of.as_deref(),
            exit_status: manifest.exit_status,
            sources: &manifest.sources,
            warnings: &manifest.warnings,
            delta: FetchDeltaPayload {
                summary: delta::summary(&published.delta),
                new_messages: published.delta.new_messages.len(),
            },
            cursors,
        }
    }
}

#[derive(Serialize)]
struct FetchDeltaPayload {
    summary: String,
    new_messages: usize,
}

/// What `ctx fetch --replay` answers: each window it wrote, in the shape a fetch answers with
/// one, oldest first; the cohort's origin windows it took, those that kept no message among
/// them; how many cohort lines of those the deployment excludes; and how many origin windows no
/// run has replayed yet.
#[derive(Serialize)]
struct ReplayPayload<'a> {
    windows: Vec<FetchPayload<'a>>,
    replayed: &'a [String],
    excluded: usize,
    remaining: usize,
}

#[derive(Serialize)]
struct CursorShowPayload {
    cursors: Cursors,
}

#[derive(Serialize)]
struct MarkerShowPayload {
    marker: Option<Marker>,
    /// The page record of the window after the marker, when a page of it is recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<marker::Page>,
}

/// What `marker advance` answers: the marker it left, in the shape `marker show` carries it.
#[derive(Serialize)]
struct MarkerAdvancePayload {
    marker: Option<Marker>,
}

#[derive(Serialize)]
struct MarkerPagePayload {
    page: marker::Page,
}

#[derive(Serialize)]
struct SourceRunPayload<'a> {
    source: &'a str,
    op: SourceOperation,
    messages: Vec<source::Message>,
    outcome: source::SourceOutcome,
}

/// Runs the selected command, writing its output to `sink`.
///
/// # Errors
///
/// Returns an error when a variable that names an app key (`CTX_SECRET_GITHUB_APP`,
/// `CTX_CREDENTIAL_GITHUB_APP_FILE` or `CTX_CREDENTIAL_GITHUB_APP`) is set beside
/// `CTX_SECRET_GITHUB_TOKENS`, or
/// when tree discovery, loading, command execution, or external dispatch fails.
pub fn run(cli: &Cli, sink: &mut Sink<'_>) -> Result<Outcome> {
    // A token secret beside an app key leaves which of them GitHub is read with undecided, so
    // `ctx` stops here, before it reads anything.
    github::reads_a_token_secret()?;

    // Only a ctx that applies the exclusion settings takes `--content-net`, so a deployment
    // that sets them and passes it never runs one that would store what they exclude.
    if cli.content_net {
        crate::source::enable_content_net();
    }
    if matches!(cli.command, Command::Serve(_) | Command::Fetch(_)) {
        crate::source::refuse_exclusions_without_content_net()?;
    }

    if let Command::External(arguments) = &cli.command {
        let environment = PluginEnv::resolve(&GlobalArgs::from(cli))?;
        return run_external(arguments, &environment).map(|never| match never {});
    }

    if let Command::Login {
        callback_port,
        paste,
    } = &cli.command
    {
        return crate::member_login::run(sink, cli.json, *callback_port, *paste);
    }

    // `slack login` and `slack manifest` read the tree's `ctx.toml` for the scopes its Slack
    // sources read with, and no record; they reach no server.
    if let Command::Slack { command } = &cli.command {
        let config = slack_login::tree_config(cli.memory.as_deref())?;
        return match command {
            SlackCommand::Login => slack_login::run(sink, cli.json, &config),
            SlackCommand::Manifest => slack_login::manifest(sink, cli.json, &config),
        };
    }

    // `lease run` takes a lease and runs a program; it loads no tree and reaches no server.
    if let Command::Lease {
        command:
            LeaseCommand::Run {
                role,
                held_status,
                program,
            },
    } = &cli.command
    {
        return lease::run(role, *held_status, program).map(Outcome::Code);
    }

    // `db migrate` and `db status` reach the database `CTX_DATABASE_URL` names; they load no
    // tree and reach no server.
    if let Command::Db { command } = &cli.command {
        return run_db(command, cli.json, sink);
    }

    if let Command::Extract(arguments) = &cli.command {
        return crate::extract::run(arguments, sink);
    }
    if let Command::ModelProxy { listen, upstream } = &cli.command {
        return crate::model_proxy::run(*listen, upstream, sink.out);
    }

    if let Some(outcome) = remote::run(cli, sink)? {
        return Ok(outcome);
    }

    // `ctx serve` and `ctx fetch` can each put the clone they work in back the way the remote
    // has it as they start, which on a clone another copy is writing in would throw that
    // write away. So each takes the clone for itself before it touches anything, and holds it
    // for its whole run.
    //
    // A second `ctx serve` refuses, having changed nothing: it would serve a clone another
    // copy writes in. A `ctx fetch` goes on instead, leaving the clone exactly as it stands,
    // as a command that owns none does: it writes its windows to the share, and reads the
    // tree as the copy that owns it left it.
    //
    // The fetch takes the clone only with `CTX_MEMORY_REMOTE` set, which is where it changes
    // the tree at all: a clone `ctx` made it puts back the way the remote has it, and a tree
    // somebody keeps it fast-forwards. With the variable unset it takes none, since it then
    // touches no tree, and taking one would stop its owner starting a `ctx serve` while a
    // fetch runs, which is the usual way one tree is shared on a dev box. The server takes
    // the clone in either tree: a second copy serving one tree is two writers whatever made
    // it.
    //
    // Every other command owns nothing: a lock or a file in the clone may be a running git's.
    let owner = match cli.command {
        Command::Serve(_) => Some("serve"),
        Command::Fetch(_) => Some("fetch"),
        _ => None,
    };
    let mut held = None;
    let mut owns = owner.is_some();
    if let Some(root) = cli.memory.as_deref() {
        let touches_tree = std::env::var_os(git::REMOTE_ENV).is_some();
        let takes = owner.filter(|kind| *kind != "fetch" || touches_tree);
        if let Some(kind) = takes {
            match git::try_hold_clone(root, kind)? {
                git::Holding::Took(file) => held = file,
                git::Holding::Taken(holder) if kind == "fetch" => {
                    eprintln!(
                        "ctx fetch: another ctx {holder} owns {}, so this run leaves the clone as it stands",
                        root.display()
                    );
                    owns = false;
                }
                git::Holding::Taken(holder) => {
                    return Err(anyhow::Error::new(git::Held {
                        holder,
                        root: root.display().to_string(),
                    }))
                }
            }
        }
        git::clone_when_empty(root, owns)?;
        // A directory that held no clone holds one now: take it before anything else can.
        if let (true, None, Some(kind)) = (owns, held.as_ref(), takes) {
            if let git::Holding::Took(file) = git::try_hold_clone(root, kind)? {
                held = file;
            }
        }
    }
    let context = Context::load(&GlobalArgs::from(cli))?;
    if let Command::Serve(arguments) = &cli.command {
        return server::serve(context, arguments, sink, held);
    }
    run_loaded(cli, &context, sink)
}

/// Runs one parsed command against an already loaded tree.
///
/// # Errors
///
/// Returns an error when the command fails.
pub fn run_loaded(cli: &Cli, context: &Context, sink: &mut Sink<'_>) -> Result<Outcome> {
    run_loaded_with(cli, context, &[], crate::unit::ContextAccess::Read, sink)
}

/// Runs one parsed command against an already loaded tree, with drafts a remote caller sent
/// for `cite verify` to check as text: each stands for the file the caller named by its path,
/// and with what a `thread --unit` may say of the context source ([`crate::unit::ContextAccess`]).
///
/// # Errors
///
/// Returns an error when the command fails.
pub fn run_loaded_with(
    cli: &Cli,
    context: &Context,
    drafts: &[Doc],
    unit_context: crate::unit::ContextAccess,
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    dispatch(
        &cli.command,
        &mut Run {
            context,
            drafts,
            json: cli.json,
            unit_context,
            sink,
        },
    )
}

/// One command's execution environment: the loaded tree, the drafts a remote caller sent, what a
/// thread's unit may say of the context source, the output format, and where the output goes.
pub struct Run<'ctx, 'sink> {
    context: &'ctx Context,
    drafts: &'ctx [Doc],
    json: bool,
    /// What the one `thread --unit` of this run may say of the context source; taken once, and
    /// [`crate::unit::ContextAccess::Withheld`] after that, so no second read says more.
    unit_context: crate::unit::ContextAccess,
    sink: &'ctx mut Sink<'sink>,
}

impl Run<'_, '_> {
    fn emit<T: Serialize>(
        &mut self,
        command: &str,
        data: &T,
        human: impl FnOnce(&T, &mut dyn Write) -> std::io::Result<()>,
    ) -> Result<()> {
        output::emit(self.sink, self.json, command, data, human)
    }
}

/// Runs one built-in command against an already loaded tree.
///
/// # Errors
///
/// Returns an error when the command fails.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per command, each a call or a few lines"
)]
fn dispatch(command: &Command, run: &mut Run<'_, '_>) -> Result<Outcome> {
    match command {
        Command::Rules => run_rules(run),
        Command::Sweep => {
            for spec in &run.context.config.sources {
                source::validate_settings(spec)?;
            }
            Eligibility::configured(&run.context.config)?;
            let findings = sweep::run(&run.context.tree)?;
            run.emit("sweep", &findings, sweep::print)?;
            Ok(if findings.structural_clean() {
                Outcome::Pass
            } else {
                Outcome::StructuralDefects
            })
        }
        Command::Search {
            query,
            verbatim,
            limit,
        } => {
            let found = search::run(
                run.context.index()?,
                &run.context.tree,
                query,
                *verbatim,
                *limit,
            )?;
            run.emit("search", &found, search::print)?;
            Ok(Outcome::Pass)
        }
        Command::Dossier { entity, named } => run_dossier(run, entity, *named),
        Command::Open {
            kind,
            linked,
            owner,
            waiting_on,
            overdue,
            threads,
        } => run_open(
            run,
            &OpenFilter {
                kind: *kind,
                linked,
                owners: owner,
                waiting_on,
                overdue: *overdue,
            },
            *threads,
        ),
        Command::Fetch(arguments) => run_fetch_command(run, arguments),
        Command::Delta {
            window,
            write,
            threads,
        } => run_delta(run, window.as_deref(), *write, *threads),
        Command::Cursor { command } => run_cursor(run, command),
        Command::Pending { limit, threads } => run_pending(run, *limit, *threads),
        Command::Thread {
            unit: Some(key),
            replay,
            max_tokens,
            ..
        } => run_unit(run, key, *replay, *max_tokens),
        Command::Thread {
            pointers, records, ..
        } => run_thread(run, pointers, records),
        Command::Eligible(arguments) => run_eligible(run, arguments),
        Command::Context {
            max_subjects,
            seconds,
            ..
        } => run_context(
            run,
            command
                .context_scope()
                .context("context needs one window, thread or record")?,
            crate::context_source::Limits::capped(*max_subjects, *seconds),
        ),
        Command::Marker { command } => run_marker(run, command),
        Command::Resolve {
            thread,
            newest,
            pointers,
        } => run_resolve(run, pointers, resolve_reach(*thread, *newest)),
        Command::Cite {
            command: CiteCommand::Verify { live, files },
        } => run_verify(run, files, *live),
        Command::Source {
            command: SourceCommand::Run { id, op },
        } => run_source(run, id, *op),
        Command::State {
            command: StateCommand::Path,
        } => run_state_path(run),
        Command::Status { date } => run_status(run, *date),
        Command::Record {
            command: RecordCommand::Show { path },
        } => run_record_show(run, path),
        Command::Record { .. } | Command::Settle(_) => Err(anyhow!(
            "ctx record put, ctx record rm and ctx settle write through the server; set \
             CTX_SERVER or server in the user config"
        )),
        Command::Slack { .. } => Err(anyhow!(
            "slack commands are dispatched before the tree commands"
        )),
        Command::Lease { .. } => Err(anyhow!("lease run is dispatched before the tree commands")),
        Command::Db { .. } => Err(anyhow!(
            "db commands are dispatched before the tree commands"
        )),
        Command::Extract(_) => Err(anyhow!("extract is dispatched before the tree commands")),
        Command::ModelProxy { .. } => Err(anyhow!(
            "model-proxy is dispatched before the tree commands"
        )),
        Command::Serve(_) => Err(anyhow!("serve is dispatched before the tree commands")),
        Command::Login { .. } => Err(anyhow!("login is dispatched before the tree commands")),
        Command::Protocol => Err(anyhow!("protocol is dispatched before the tree commands")),
        Command::External(_) => Err(anyhow!("external command dispatch failed")),
    }
}

/// Parses a command line that does not carry the program name.
///
/// # Errors
///
/// Returns clap's error, which carries the message a local run would print.
pub fn parse_argv(argv: &[String]) -> std::result::Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once("ctx".to_owned()).chain(argv.iter().cloned()))
}

/// Parses a command line, program name first, runs it, and reports the result the one way
/// `ctx` reports anything; returns the exit code.
///
/// - Help and version text are clap's answer, not an error: stdout, exit 0.
/// - A command line clap refuses: with `--json`, an error envelope on stdout; otherwise
///   clap's message on stderr. Exit 2.
/// - A command that fails: the same two forms, with the error chain. Exit 2.
///
/// The binary and the server's `/v1/command` both report through this, so a remote caller
/// cannot be answered differently from a local one.
pub fn run_reported<I, T>(
    argv: I,
    sink: &mut Sink<'_>,
    run: impl FnOnce(&Cli, &mut Sink<'_>) -> Result<Outcome>,
) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let argv: Vec<OsString> = argv.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(error) => {
            let message = error.to_string();
            if !error.use_stderr() {
                let _ = write!(sink.out, "{message}");
                return u8::try_from(error.exit_code()).unwrap_or(2);
            }
            if argv.iter().any(|argument| argument == "--json") {
                report_error(sink, "ctx", message);
            } else {
                let _ = write!(sink.err, "{message}");
            }
            return 2;
        }
    };
    match run(&cli, sink) {
        Ok(outcome) => outcome.exit_code(),
        Err(error) => {
            let message = format!("{error:#}");
            if cli.json && matches!(cli.command, Command::Fetch(_)) {
                // A fetch's error carries the words of wherever it arose, a server's or a
                // source's among them, and its answer is read where the window is: the answer
                // says only that it failed, and the job log, standard error, says why.
                let _ = writeln!(sink.err, "{}", redact::flattened(&message));
                report_error(sink, &cli.command.name(), FETCH_FAILED.to_owned());
            } else if cli.json {
                report_error(sink, &cli.command.name(), message);
            } else if matches!(
                cli.command,
                Command::Serve(_) | Command::Fetch(_) | Command::Db { .. }
            ) {
                // The server, the fetch job and the migration job run on Cloud Run, where each
                // line of standard error is its own log entry, and every other line they write
                // there is one line: so is the error that stops them, though it carries git's
                // words, a list of a tree's files or Postgres's detail lines.
                let _ = writeln!(sink.err, "{}", redact::flattened(&message));
            } else {
                // An error can carry a server's or a source's own words.
                let _ = writeln!(sink.err, "{}", output::printable(&message));
            }
            2
        }
    }
}

/// What `ctx --json fetch` answers when it fails; standard error says why.
const FETCH_FAILED: &str = "the fetch failed; its standard error says why";

/// Writes an error envelope to stdout, or the reason it could not be written to stderr.
fn report_error(sink: &mut Sink<'_>, command: &str, message: String) {
    if let Err(error) = output::emit_error(&mut *sink.out, command, message) {
        let _ = writeln!(sink.err, "{error:#}");
    }
}

fn run_source(run: &mut Run<'_, '_>, id: &str, op: SourceOperation) -> Result<Outcome> {
    let context = run.context;
    let spec = context
        .config
        .sources
        .iter()
        .find(|source| source.id == id)
        .ok_or_else(|| anyhow!("source {id} is not configured"))?;
    if matches!(op, SourceOperation::Fetch) && spec.kind == "github" {
        let capture = source::github::capture::FILE_ENV;
        if std::env::var_os(capture).is_some() {
            return Err(anyhow!(
                "{capture} is only supported by ctx fetch, not ctx source run"
            ));
        }
    }
    if matches!(op, SourceOperation::Fetch) && spec.kind == "slack" {
        return Err(anyhow!(
            concat!(
                "ctx source run {id} --op fetch is refused: only ctx fetch may rotate the Slack ",
                "credential"
            ),
            id = id
        ));
    }
    // As in `ctx fetch`: the source is of no use once this command is gone.
    proc::stop_runs_with_this_process()?;
    let scheme = source::scheme(spec)?;
    let source = source::open(spec, &scheme)?;
    let source_ref = SourceRef {
        id: spec.id.clone(),
        kind: spec.kind.clone(),
        scheme: scheme.clone(),
    };
    let state_dir = context.state()?.source_state(id);
    std::fs::create_dir_all(&state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    let request = match op {
        SourceOperation::Fetch => SourceRequest::Fetch(FetchRequest {
            protocol: source::PROTOCOL_VERSION,
            source: source_ref,
            config: source::config_json(spec)?,
            window_end: Utc::now(),
            backfill_hours: context.config.ingest.backfill_hours,
            cursors: BTreeMap::new(),
            discovered: spec
                .discover_field
                .as_deref()
                .map_or_else(Vec::new, |field| {
                    source::discover_streams(&context.tree, field)
                }),
            state_dir,
            exclude: fetch::source_exclude(spec, &Exclusion::configured(&context.config)?),
        }),
        SourceOperation::Resolve => SourceRequest::Resolve(ResolveRequest {
            protocol: source::PROTOCOL_VERSION,
            source: source_ref,
            config: source::config_json(spec)?,
            pointers: Vec::new(),
            state_dir,
        }),
    };
    let schemes = source::configured_schemes(&context.config.sources)?;
    let mut session = Session::new(&request, &schemes);
    let mut messages = Vec::new();
    let json = run.json;
    let stream = &mut *run.sink.out;
    let outcome = source.run(&request, &mut |message| {
        if !json {
            output::write_json(&mut *stream, &message)?;
            writeln!(stream)?;
        }
        session.accept(message.clone()).map(|_| {
            messages.push(message);
        })
    });
    let payload = SourceRunPayload {
        source: id,
        op,
        messages,
        outcome: session.finish(outcome),
    };
    if let Some(error) = payload.outcome.error.as_deref() {
        writeln!(run.sink.err, "source {id}: {}", output::printable(error))?;
    }
    for (stream, result) in &payload.outcome.streams {
        if let Some(error) = result.error.as_deref() {
            writeln!(
                run.sink.err,
                "source {id} stream {}: {}",
                output::printable(stream),
                output::printable(error)
            )?;
        }
    }
    run.emit("source run", &payload, |_, _| Ok(()))?;
    Ok(if payload.outcome.has_errors() {
        Outcome::SourceErrors
    } else {
        Outcome::Pass
    })
}

/// `ctx fetch`: a fetch of the configured sources, or with `--replay`, the next windows of a
/// cohort delivered again.
fn run_fetch_command(run: &mut Run<'_, '_>, arguments: &FetchArgs) -> Result<Outcome> {
    match &arguments.replay {
        Some(cohort) => run_replay(
            run,
            &ReplayOptions {
                cohort: cohort.clone(),
                max_messages: arguments.max_messages.get(),
                max_windows: arguments.max_windows.get(),
            },
        ),
        None => run_fetch(
            run,
            &FetchOptions {
                window_end: arguments.window_end.unwrap_or_else(Utc::now),
                only: arguments.source.clone(),
                watch_waiting: arguments.watch_waiting,
                watch_items: arguments.watch_items.clone(),
                seed_open_requests: arguments.seed_open_requests.clone(),
            },
        ),
    }
}

fn run_fetch(run: &mut Run<'_, '_>, options: &FetchOptions) -> Result<Outcome> {
    // A source the fetch runs is of no use once the fetch is gone, so it stops with the fetch.
    proc::stop_runs_with_this_process()?;
    let outcome = fetch::fetch(run.context, options)?;
    let payload = FetchPayload::new(&outcome.published, &outcome.cursors);
    run.emit("fetch", &payload, print_fetch)?;
    Ok(if outcome.errored.is_empty() {
        Outcome::Pass
    } else {
        Outcome::SourceErrors
    })
}

/// `ctx fetch --replay`: the next windows of a cohort, delivered again ([`fetch::replay`]).
fn run_replay(run: &mut Run<'_, '_>, options: &ReplayOptions) -> Result<Outcome> {
    let outcome = fetch::replay(run.context, options)?;
    // A replay reads no source, so it moves no cursor.
    let unmoved = AdvanceOutcome::default();
    let payload = ReplayPayload {
        windows: outcome
            .windows
            .iter()
            .map(|published| FetchPayload::new(published, &unmoved))
            .collect(),
        replayed: &outcome.replayed,
        excluded: outcome.excluded,
        remaining: outcome.remaining,
    };
    run.emit("fetch", &payload, print_replay)?;
    Ok(Outcome::Pass)
}

/// `ctx delta` prints the delta the fetch wrote for a window, and `ctx delta --write` computes
/// it again against the current tree and replaces it.
///
/// A read never computes: computing matches every message of the window against every record
/// and embeds each one, which for a window of tens of thousands of messages holds a server for
/// many minutes, and a server answers this read to anyone who may read the tree. A window
/// without a delta is refused; `--write`, which only runs where the fetch lease can be taken,
/// is what computes one.
fn run_delta(
    run: &mut Run<'_, '_>,
    requested: Option<&str>,
    write: bool,
    threads: bool,
) -> Result<Outcome> {
    // `--write` replaces the window's `delta.json`, `delta.md` and `open-snapshot.json`, which
    // the fetch writes under its lease, on the share every machine reads. So a write takes the
    // fetch lease first, and computes nothing while another copy holds it.
    let lease = if write {
        lease::for_role("fetch").context(
            "ctx delta --write replaces files the fetch writes, so it takes the fetch lease",
        )?
    } else {
        None
    };
    let context = run.context;
    let data = context.data()?;
    let directory = windows::resolve_arg(requested.unwrap_or("newest"), &data.windows())?;
    let window = Window::open(directory)?;
    let exclusion = Exclusion::configured(&context.config)?;
    let eligibility = Eligibility::configured(&context.config)?;
    if write {
        let previous = windows::previous(&data.windows(), &window.id)?;
        let schemes = source::configured_schemes(&context.config.sources)?;
        let owners = delta::Owners::discover(&context.tree, &context.config.sources);
        let snapshot = delta::open_snapshot(&context.tree, Utc::now());
        let computed = delta::compute(
            &context.tree,
            &schemes,
            &owners,
            &exclusion,
            &window,
            previous.as_ref(),
            snapshot.generated_at,
            context.embedding()?.embedder(),
        )?;
        // The compute can wait on Vertex AI for longer than the lease survives unrenewed.
        lease
            .as_ref()
            .map_or(Ok(()), Lease::check)
            .context("before writing the delta")?;
        delta::write(
            &window,
            &snapshot,
            &computed,
            &eligibility,
            &window.records()?,
        )?;
        give_back(lease, run.sink.err);
    }
    let mut shown = delta::read_required(&window, &exclusion, &eligibility)?;
    let store = delta::answer_store(context, Some(&eligibility), threads)?;
    let served = store
        .as_ref()
        .map(|store| Served::new(store, &context.config.sources))
        .transpose()?;
    // A delta quotes each new message, which a Slack message serves with the people it
    // mentions named by the names the store holds, whatever the window's file says, and gives
    // each its author's kind.
    shown.serve(served.as_ref(), &eligibility, usize::MAX)?;
    // What is printed is also what a server answers with, so it is cut to one answer's size;
    // `omitted_messages` counts what the window's own delta.json lists beyond it.
    shown.fit(delta::ANSWER_DELTA_BYTES);
    if let Some(store) = store.as_ref().filter(|_| threads) {
        let schemes = source::configured_schemes(&context.config.sources)?;
        let citing = Citing::build(&context.tree, &schemes, store)?;
        let threads = thread::view(
            shown
                .new_messages
                .iter()
                .map(|message| (window.id.as_str(), message)),
            &citing,
            store,
            &eligibility,
        )?;
        let payload = DeltaThreadPayload {
            delta: &shown,
            threads,
        };
        run.emit("delta", &payload, |payload, out| {
            writeln!(out, "{}", output::printable(&delta::render(payload.delta)))?;
            thread::print_view(&payload.threads, out)
        })?;
        return Ok(Outcome::Pass);
    }
    // A delta quotes each new message, which is a source's text.
    run.emit("delta", &shown, |delta, out| {
        writeln!(out, "{}", output::printable(&delta::render(delta)))
    })?;
    Ok(Outcome::Pass)
}

/// Gives up a lease a local command took for its write, so the role's own copy can take it
/// at once. A failure costs that copy the takeover wait and nothing else.
fn give_back(lease: Option<Lease>, err: &mut dyn Write) {
    if let Some(lease) = lease {
        if let Err(error) = lease.release() {
            let _ = writeln!(
                err,
                "releasing the lease: {}",
                redact::one_line(&format!("{error:#}"))
            );
        }
    }
}

/// `ctx db migrate` and `ctx db status`, against the database `CTX_DATABASE_URL` names.
fn run_db(command: &DbCommand, json: bool, sink: &mut Sink<'_>) -> Result<Outcome> {
    match command {
        DbCommand::Migrate { grants, revokes } => {
            let schema = db::migrate::migrate(&db::Db::from_env()?, grants, revokes)?;
            output::emit(
                sink,
                json,
                "db migrate",
                &db::migrate::Migrated {
                    schema,
                    granted: grants,
                    revoked: revokes,
                },
                db::migrate::print_migrated,
            )?;
        }
        DbCommand::Status => {
            let status = db::status(&db::Db::from_env()?)?;
            output::emit(sink, json, "db status", &status, db::print_status)?;
        }
    }
    Ok(Outcome::Pass)
}

fn run_cursor(run: &mut Run<'_, '_>, command: &CursorCommand) -> Result<Outcome> {
    match command {
        CursorCommand::Show => {
            let payload = CursorShowPayload {
                cursors: cursor::show(run.context)?,
            };
            run.emit("cursor show", &payload, |payload, out| {
                cursor::print_cursors(&payload.cursors, out)
            })?;
        }
    }
    Ok(Outcome::Pass)
}

fn run_context(
    run: &mut Run<'_, '_>,
    scope: Scope<&str>,
    limits: crate::context_source::Limits,
) -> Result<Outcome> {
    let payload = crate::context_source::scope::prepare(run.context, scope, limits)?.map_or_else(
        || crate::context_source::WindowContext::empty(&scope.label()),
        crate::context_source::read,
    );
    run.emit("context", &payload, crate::context_source::print)?;
    Ok(Outcome::Pass)
}

/// `ctx eligible`: what the eligibility rule keeps and drops in one window or a range of them,
/// or with `--check`, C1's report on them.
fn run_eligible(run: &mut Run<'_, '_>, arguments: &EligibleArgs) -> Result<Outcome> {
    if !arguments.check {
        return run_taken(
            take_eligible(arguments, run.context)?,
            &|| false,
            run.json,
            run.sink,
        );
    }
    // clap requires --from with --check.
    let range = eligible_range(arguments)?.context("ctx eligible --check needs --from")?;
    let EligibleArgs {
        expect_kept,
        expect_ready,
        requests,
        rows,
        ..
    } = arguments;
    let expectations = Expectations {
        kept: expect_kept
            .as_deref()
            .map(read_list)
            .transpose()?
            .unwrap_or_default(),
        ready: expect_ready
            .as_deref()
            .map(read_list)
            .transpose()?
            .unwrap_or_default(),
        requests: requests.as_deref().map(read_requests).transpose()?,
    };
    let report = eligible_check::check(run.context, &range, &expectations, rows.as_deref())?;
    run.emit("eligible", &report, eligible_check::print_check)?;
    Ok(if report.outcome == CheckOutcome::Passed {
        Outcome::Pass
    } else {
        Outcome::StructuralDefects
    })
}

/// A command that runs with the tree given back, with its arguments and what it took of the
/// tree while it held it ([`take`]). It reads no record of the tree it was not handed here.
///
/// `keep` is what the record index holds whole. The server's ([`take`]) is chosen while it holds
/// the tree and reads no record's citations unless the index needs a rebuild
/// ([`Keep::for_load`]). A local `ctx resolve`'s reads the citations of the records that changed
/// since the index last held them whole ([`Keep::of`]), so a local command holds whole a message
/// a record now cites, as every local command does.
pub enum Taken<'a> {
    /// `ctx eligible`, which reads windows of the share: every window of a range, which over a
    /// whole share takes minutes.
    Eligible {
        selection: Selection,
        inputs: eligible::Inputs,
    },
    /// `ctx resolve`, which asks a source live for a pointer the store lacks, for as long as the
    /// source's timeout allows, judging threads by `eligibility`.
    Resolve {
        inputs: resolve::Inputs,
        keep: Keep<'a>,
        eligibility: Eligibility,
        pointers: Vec<String>,
        reach: Reach,
    },
    /// `ctx cite verify --live`, which asks the source of each pointer it checks live, with
    /// copies of the records it checks.
    Verify {
        inputs: resolve::Inputs,
        keep: Keep<'a>,
        documents: Vec<Doc>,
    },
}

/// What `cli`'s command takes of `context`, the loaded tree, when a server runs it with the
/// tree given back; `None` for a command that holds the tree for as long as it runs. `drafts`
/// are the records a remote caller sent for `cite verify` to check as text. Each is checked in
/// the order a local run checks it, so a refusal names the same thing.
#[must_use]
pub fn take(cli: &Cli, context: &Context, drafts: &[Doc]) -> Option<Result<Taken<'static>>> {
    Some(match &cli.command {
        Command::Eligible(arguments @ EligibleArgs { check: false, .. }) => {
            take_eligible(arguments, context)
        }
        Command::Resolve {
            thread,
            newest,
            pointers,
        } => Keep::for_load(context).and_then(|keep| {
            take_resolve(context, keep, pointers, resolve_reach(*thread, *newest))
        }),
        Command::Cite {
            command: CiteCommand::Verify { live: true, files },
        } => resolve::copied_documents(context, files, drafts).and_then(|documents| {
            Ok(Taken::Verify {
                inputs: resolve::Inputs::of(context)?,
                keep: Keep::for_load(context)?,
                documents,
            })
        }),
        _ => return None,
    })
}

/// `ctx eligible` without `--check`: the window or the range `arguments` select, then what it
/// reads of `context`.
fn take_eligible(arguments: &EligibleArgs, context: &Context) -> Result<Taken<'static>> {
    let range = eligible_range(arguments)?;
    let selection = match (&arguments.window, range) {
        (Some(id), _) => Selection::Window {
            id: id.clone(),
            only: arguments.only,
        },
        (None, Some(range)) => Selection::Range(range),
        // clap requires --window unless --from is given.
        (None, None) => return Err(anyhow!("ctx eligible needs --window or --from")),
    };
    Ok(Taken::Eligible {
        selection,
        inputs: eligible::Inputs::of(context)?,
    })
}

/// `ctx resolve` of `pointers`, each as far as `reach` goes, loading the index under `keep`: what
/// it reads of `context`, then the rule it judges threads by.
fn take_resolve<'a>(
    context: &Context,
    keep: Keep<'a>,
    pointers: &[String],
    reach: Reach,
) -> Result<Taken<'a>> {
    Ok(Taken::Resolve {
        inputs: resolve::Inputs::of(context)?,
        keep,
        eligibility: Eligibility::configured(&context.config)?,
        pointers: pointers.to_vec(),
        reach,
    })
}

/// Runs a command from what it took of the tree ([`take`]): the server with its tree given
/// back, and a local run, so both print the same. Before each window, pointer or record it
/// reads it asks `gave_up` whether its caller stopped waiting, and stops if so.
///
/// # Errors
///
/// Returns an error when the command fails or `gave_up` stopped it.
pub fn run_taken(
    taken: Taken<'_>,
    gave_up: &dyn Fn() -> bool,
    json: bool,
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    match taken {
        Taken::Eligible { selection, inputs } => {
            let report = eligible::report(&inputs, &selection, gave_up)?;
            output::emit(sink, json, "eligible", &report, eligible::print)?;
            Ok(Outcome::Pass)
        }
        Taken::Resolve {
            inputs,
            keep,
            eligibility,
            pointers,
            reach,
        } => {
            let payload = ResolvePayload {
                results: resolve::resolve(&inputs, &keep, &eligibility, &pointers, reach, gave_up)?,
            };
            let source_errors = payload.results.iter().any(|result| result.source_error);
            let unresolvable = payload
                .results
                .iter()
                .any(|result| result.pointer.is_none() || result.missing);
            output::emit(sink, json, "resolve", &payload, |payload, out| {
                resolve::print_resolved(&payload.results, out)
            })?;
            Ok(if source_errors {
                Outcome::SourceErrors
            } else if unresolvable {
                Outcome::StructuralDefects
            } else {
                Outcome::Pass
            })
        }
        Taken::Verify {
            inputs,
            keep,
            documents,
        } => {
            let documents: Vec<&Doc> = documents.iter().collect();
            let verification = resolve::verify_with(&inputs, &keep, &documents, true, gave_up)?;
            report_verify(&verification, json, sink)
        }
    }
}

/// The windows `--from` and `--until` name, when `--from` is given.
fn eligible_range(arguments: &EligibleArgs) -> Result<Option<Range>> {
    arguments
        .from
        .as_deref()
        .map(|from| -> Result<Range> {
            Ok(Range {
                from: WindowId::parse(from)?,
                until: arguments
                    .until
                    .as_deref()
                    .map(WindowId::parse)
                    .transpose()?,
            })
        })
        .transpose()
}

fn run_pending(run: &mut Run<'_, '_>, limit: Option<usize>, threads: bool) -> Result<Outcome> {
    let payload = marker::pending(run.context, limit, threads)?;
    run.emit("pending", &payload, marker::print_pending)?;
    Ok(Outcome::Pass)
}

fn run_marker(run: &mut Run<'_, '_>, command: &MarkerCommand) -> Result<Outcome> {
    match command {
        MarkerCommand::Show => {
            let payload = MarkerShowPayload {
                marker: marker::show(run.context)?,
                page: marker::show_page(run.context)?,
            };
            run.emit("marker show", &payload, |payload, out| {
                marker::print(payload.marker.as_ref(), out)?;
                payload
                    .page
                    .as_ref()
                    .map_or(Ok(()), |page| marker::print_page(page, out))
            })?;
        }
        MarkerCommand::Advance { window } => {
            // The marker is on the share, and the server moves it under its write lease. A
            // move made here takes that lease while it writes, and moves nothing while another
            // copy, such as a running server, holds it.
            let lease = lease::for_role("server").context(concat!(
                "ctx marker advance moves the marker the server moves, so it takes the server ",
                "lease"
            ))?;
            let moved = marker::advance(run.context, window, &session_id::caller());
            give_back(lease, run.sink.err);
            let payload = MarkerAdvancePayload {
                marker: Some(moved?),
            };
            run.emit("marker advance", &payload, |payload, out| {
                marker::print(payload.marker.as_ref(), out)
            })?;
        }
        MarkerCommand::Page { window, ends_at } => {
            // The page record is on the share beside the marker, and the server writes it under
            // its write lease, as it moves the marker.
            let lease = lease::for_role("server").context(
                "ctx marker page records what the server records, so it takes the server lease",
            )?;
            let recorded = marker::page(run.context, window, ends_at, &session_id::caller());
            give_back(lease, run.sink.err);
            let payload = MarkerPagePayload { page: recorded? };
            run.emit("marker page", &payload, |payload, out| {
                marker::print_page(&payload.page, out)
            })?;
        }
    }
    Ok(Outcome::Pass)
}

fn run_rules(run: &mut Run<'_, '_>) -> Result<Outcome> {
    let document = run
        .context
        .tree
        .rules()
        .ok_or_else(|| anyhow!("rules.md is missing from the tree root"))?;
    let (settle, settle_error) = crate::settle::rules(&run.context.config, &run.context.tree.root);
    let (extract, extract_error) = crate::extract_toml::for_rules(&run.context.tree.root);
    let payload = RulesPayload {
        path: document.rel.to_string_lossy().into_owned(),
        bytes: document.raw.len(),
        text: &document.raw,
        cycle_log: document.front.extra_str("cycle_log"),
        ingest_notes: document.front.extra_str("ingest_notes"),
        ingest_notes_status: run.context.tree.ingest_notes().map(|notes| {
            if notes.is_ok() {
                "valid"
            } else {
                "invalid"
            }
        }),
        schemas: records_schema::files(&run.context.tree)?,
        settle,
        settle_error,
        extract,
        extract_error,
    };
    // The rules page and each schema are the tree's own text, printed without the control
    // characters that would drive a terminal.
    run.emit("rules", &payload, |payload, out| {
        writeln!(out, "{}", output::printable(&payload.path))?;
        write!(out, "\n{}", output::printable(payload.text))?;
        for schema in &payload.schemas {
            writeln!(out, "\n{}", output::printable(&schema.path))?;
            write!(out, "\n{}", output::printable(&schema.text))?;
        }
        Ok(())
    })?;
    Ok(Outcome::Pass)
}

fn run_record_show(run: &mut Run<'_, '_>, path: &str) -> Result<Outcome> {
    let document = run.context.tree.record(path)?;
    let payload = RecordShowPayload {
        path: document.rel.to_string_lossy().into_owned(),
        sha256: crate::protocol::sha256_hex(document.raw.as_bytes()),
        text: &document.raw,
        frontmatter: run.json.then(|| document.frontmatter_json()).transpose()?,
        cites: run
            .json
            .then(|| -> Result<Vec<String>> {
                let schemes = crate::source::configured_schemes(&run.context.config.sources)?;
                Ok(crate::delta::cited_pointers(&document.raw, &schemes)
                    .into_iter()
                    .collect())
            })
            .transpose()?,
    };
    // The record is the tree's text, printed whole without its control characters.
    run.emit("record show", &payload, |payload, out| {
        write!(out, "{}", output::printable(payload.text))
    })?;
    Ok(Outcome::Pass)
}

fn run_dossier(run: &mut Run<'_, '_>, entity: &str, named: bool) -> Result<Outcome> {
    if named {
        let payload = search::named(&run.context.tree, entity)?;
        run.emit("dossier", &payload, search::print_named)?;
    } else {
        let payload = search::dossier(&run.context.tree, entity, &run.context.config)?;
        run.emit("dossier", &payload, search::print_dossier)?;
    }
    Ok(Outcome::Pass)
}

/// What `ctx resolve` reads of each pointer: clap takes `--newest` only with `--thread`.
fn resolve_reach(thread: bool, newest: Option<NonZeroUsize>) -> Reach {
    if thread {
        Reach::Thread { newest }
    } else {
        Reach::One
    }
}

fn run_resolve(run: &mut Run<'_, '_>, pointers: &[String], reach: Reach) -> Result<Outcome> {
    run_taken(
        take_resolve(run.context, Keep::of(run.context)?, pointers, reach)?,
        &|| false,
        run.json,
        run.sink,
    )
}

fn run_verify(run: &mut Run<'_, '_>, files: &[PathBuf], live: bool) -> Result<Outcome> {
    let verification = resolve::verify(run.context, files, run.drafts, live)?;
    report_verify(&verification, run.json, run.sink)
}

/// Prints what `ctx cite verify` found, and answers its outcome.
fn report_verify(
    verification: &resolve::Verification,
    json: bool,
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    output::emit(
        sink,
        json,
        "cite verify",
        verification,
        resolve::print_verification,
    )?;
    // A quote nothing could check is not a checked one, and the writer refuses it as it
    // refuses a broken one: the exit code says so to a cycle that reads only the code.
    Ok(if verification.source_errors {
        Outcome::SourceErrors
    } else if verification.broken.is_empty() && verification.unchecked.is_empty() {
        Outcome::Pass
    } else {
        Outcome::StructuralDefects
    })
}

fn run_state_path(run: &mut Run<'_, '_>) -> Result<Outcome> {
    let state = run.context.state()?;
    let payload = StatePathPayload {
        state_dir: state.root().to_string_lossy().into_owned(),
        store: state.store().to_string_lossy().into_owned(),
        data_dir: run.context.data()?.root().to_string_lossy().into_owned(),
    };
    run.emit("state path", &payload, |payload, out| {
        writeln!(out, "{}", payload.state_dir)?;
        writeln!(out, "{}", payload.store)?;
        writeln!(out, "{}", payload.data_dir)
    })?;
    Ok(Outcome::Pass)
}

/// `ctx status`: the Google MCP requests of the Pacific date `date`, today's when it is `None`,
/// as the usage files of the data directory and the state base count them.
fn run_status(run: &mut Run<'_, '_>, date: Option<NaiveDate>) -> Result<Outcome> {
    let date = date.unwrap_or_else(|| google::pacific_date(Utc::now()));
    let data_dir = run.context.data()?.root().to_path_buf();
    let state_dir = run.context.state()?.root().to_path_buf();
    let status = google::usage::status(&[&data_dir, &state_dir], date)?;
    run.emit("status", &status, google::usage::print)?;
    Ok(Outcome::Pass)
}

/// `--date`: a date written `YYYY-MM-DD`.
fn parse_date(value: &str) -> std::result::Result<NaiveDate, String> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|error| format!("a date is written YYYY-MM-DD: {error}"))
}

fn parse_window_end(value: &str) -> std::result::Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|error| format!("window end must be RFC 3339: {error}"))
}

/// `--expect-sha256`, taken only as the server takes it ([`names_a_record_state`]), so a value
/// it would refuse is refused here, before anything is sent.
fn parse_expect_sha256(value: &str) -> std::result::Result<String, String> {
    if names_a_record_state(value) {
        return Ok(value.to_owned());
    }
    Err(format!(
        "neither 64 lowercase hexadecimal digits nor `{ABSENT}`: name the sha256 \
         `ctx record show --json` gave for the record, or `{ABSENT}` when there was none"
    ))
}

/// `record rm --expect-sha256`: the hash of the record it removes, which holds text, so a
/// [`names_a_record_state`] hash and never [`ABSENT`], as the server takes it.
fn parse_removed_sha256(value: &str) -> std::result::Result<String, String> {
    if value != ABSENT && names_a_record_state(value) {
        return Ok(value.to_owned());
    }
    Err(
        "not 64 lowercase hexadecimal digits: name the sha256 `ctx record show --json` gave \
         for the record it removes"
            .to_owned(),
    )
}

fn print_fetch(payload: &FetchPayload<'_>, out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(out, "{}", payload.window)?;
    for (source, manifest) in payload.sources {
        write!(
            out,
            "{}: {}",
            output::printable(source),
            manifest.status.label()
        )?;
        // That the source failed, as the manifest says it: the error itself, which can quote a
        // server or name an item the deployment excludes, the fetch said on standard error, the
        // job log, beside the source's lines ([`crate::fetch`]).
        if let Some(error) = &manifest.error {
            write!(out, ": {}", crate::redact::one_line(error))?;
        }
        writeln!(out)?;
        // A source that ran can still hold a stream that failed, which holds that stream's
        // cursor; each is named on a line of its own, its id flattened too since a source names
        // its own streams, and the job log says why.
        for (stream, result) in &manifest.streams {
            if result.status != Status::Error {
                continue;
            }
            write!(out, "  stream {}: error", crate::redact::flattened(stream))?;
            if let Some(error) = &result.error {
                write!(out, ": {}", crate::redact::one_line(error))?;
            }
            writeln!(out)?;
        }
    }
    // Each on a line of its own and flattened, as the manifest holds it, so the fetch job's log
    // carries what the manifest says without anyone opening it.
    for warning in payload.warnings {
        writeln!(out, "warning: {}", crate::redact::one_line(warning))?;
    }
    cursor::print_advance(payload.cursors, out)
}

/// One line for each window a replay wrote, naming the origin window it delivers again and how
/// many new messages it holds, then one for the origin windows it took that kept no message, one
/// for the messages the deployment excludes, and one for how many origin windows the cohort has
/// left.
fn print_replay(payload: &ReplayPayload<'_>, out: &mut dyn Write) -> std::io::Result<()> {
    for window in &payload.windows {
        if let Some(origin) = window.replay_of {
            writeln!(
                out,
                "{} replays {origin}: {} new message(s)",
                window.window, window.delta.new_messages
            )?;
        }
    }
    let written = payload
        .windows
        .iter()
        .filter_map(|window| window.replay_of)
        .collect::<std::collections::BTreeSet<_>>();
    let empty = payload
        .replayed
        .iter()
        .map(String::as_str)
        .filter(|origin| !written.contains(origin))
        .collect::<Vec<_>>();
    if !empty.is_empty() {
        writeln!(
            out,
            "kept no message, so wrote no window: {}",
            empty.join(", ")
        )?;
    }
    if payload.excluded > 0 {
        writeln!(
            out,
            "{} message(s) left out as the deployment excludes them",
            payload.excluded
        )?;
    }
    writeln!(out, "{} origin window(s) left to replay", payload.remaining)
}

fn run_open(run: &mut Run<'_, '_>, filter: &OpenFilter<'_>, threads: bool) -> Result<Outcome> {
    let context = run.context;
    let mut items = open_items_with_filters(&context.tree, filter, today_utc())?;
    let mut stale = if context.config.sources.is_empty() {
        BTreeMap::new()
    } else {
        delta::staleness(
            &context.data()?.windows(),
            &context.tree,
            &Exclusion::configured(&context.config)?,
        )?
    };
    let shown: BTreeSet<&str> = items.iter().map(|item| item.path.as_str()).collect();
    stale.retain(|path, _| shown.contains(path.as_str()));
    let marks = (!stale.is_empty())
        .then(|| Eligibility::configured(&context.config))
        .transpose()?;
    let store = delta::answer_store(context, marks.as_ref(), threads)?;
    if let (Some(marks), Some(store)) = (&marks, &store) {
        delta::mark_stale(&mut stale, store, marks)?;
    }
    apply_staleness(&mut items, stale);
    if let Some(store) = store.as_ref().filter(|_| threads) {
        let schemes = source::configured_schemes(&context.config.sources)?;
        let citing = Citing::build(&context.tree, &schemes, store)?;
        for item in &mut items {
            item.threads = Some(citing.keys_of(&item.path).map(str::to_owned).collect());
        }
    }
    let payload = OpenPayload { items };
    run.emit("open", &payload, |payload, out| {
        open::print(&payload.items, out)
    })?;
    Ok(Outcome::Pass)
}

fn run_thread(run: &mut Run<'_, '_>, pointers: &[String], records: &[String]) -> Result<Outcome> {
    let payload = ThreadPayload {
        threads: thread::inspect(run.context, pointers, records)?,
    };
    run.emit("thread", &payload, |payload, out| {
        thread::print(&payload.threads, out)
    })?;
    Ok(Outcome::Pass)
}

fn run_unit(
    run: &mut Run<'_, '_>,
    key: &str,
    replay: bool,
    max_tokens: Option<usize>,
) -> Result<Outcome> {
    let options = crate::unit::Options {
        replay,
        max_tokens: max_tokens.unwrap_or(crate::unit::MAX_TOKENS),
    };
    let unit = crate::unit::build(run.context, key, options, run.unit_context.take())?;
    // Each join 3 miss is a line of its own on standard error, which a log counts by zone:
    // notes in a zone the table does not hold, and notes in a zone it holds that matched no
    // event.
    for miss in &unit.zone_misses {
        let message = output::printable(&miss.message);
        let zone = output::printable(&miss.zone);
        match miss.miss {
            crate::unit::joins::Miss::NotInTable => writeln!(
                run.sink.err,
                "ctx thread: {message} join 3: zone {zone} not in NOTES_ZONES"
            )?,
            crate::unit::joins::Miss::NoEvent => writeln!(
                run.sink.err,
                "ctx thread: {message} join 3: no event for zone {zone}"
            )?,
        }
    }
    run.emit("thread", &unit, crate::unit::print)?;
    Ok(Outcome::Pass)
}
