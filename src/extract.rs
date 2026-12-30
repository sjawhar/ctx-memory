//! `ctx extract`: the thread ingest, one thread at a time. For each thread it reads the unit the
//! server builds (`ctx thread --unit`), makes one model call whose answer is the input of one
//! tool, checks the answer, asks the model in a second call whether the messages show each status
//! the answer gives ([`status`]), renders every byte it writes, and sends the thread's records in one
//! change stamped with the thread, so the server writes the thread's ledger entry. A thread
//! whose ledger entry (written, unchanged, filtered or released) names its present thread and
//! extractor versions, whose unit covers no window, or whose every new message a filter rule
//! drops makes no call; a named replay (`--replay`) passes a released entry.
//!
//! It runs as a client of the server: its reads go to `/v1/command` and its change to
//! `/v1/records/change`. It prints one `message_end` line for each call as soon as the call
//! returns, so a thread stopped later keeps the cost line of each call it paid for, and a cost-0
//! one for a thread that makes none. When a thread ends, whether written, unchanged, filtered,
//! skipped or held, it prints one `extract_end` line,
//! `{"type":"extract_end","thread":<key>,"covered_through":<window|null>}`: the window the
//! thread's ledger entry covers, or null for a thread held or whose unit covers no window. Then
//! the thread's reason line, if any, and one summary line, for operators:
//! `ctx extract: <key> <outcome> calls <n> cost <usd> seconds <s> puts <n> extractor <version>
//! covered_through <window>`, the window `none` where the `extract_end` line has null. On those
//! lines each control character of the key is a space, so a key starts no line of its own.
//!
//! Every key it is given, to extract, replay or release, has the runner's thread-key shape
//! (`runner/lib/contract.jq`, `thread_key`), which holds no white space and no control
//! character; any other is refused with exit 2, naming the key as a JSON string, before
//! anything is read.
//!
//! Once a thread's unit is read, no failure of the server or the model ends the run: the thread
//! is held, its line naming the cause by name, id and path, and the run goes on. A log line
//! carries no source text and no prose of an error, which may quote it, and names a string the
//! model chose only as a JSON string.

pub mod check;
pub mod filter_check;
pub mod given;
pub mod inventory;
pub mod line;
pub mod links;
pub mod mend;
pub mod model;
pub mod prompt;
pub mod reads;
pub mod render;
pub mod status;
pub mod tier;
pub mod verdict;

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::{bail, Result};
use chrono::Utc;
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};

use self::line::{Turn, Usage};
use self::links::Page;
use self::model::{Model, MAX_OUTPUT_TOKENS};
use self::prompt::TOOL_DESCRIPTION;
use self::reads::{read_page, read_unit, Rules};
use self::render::Plan;
use self::status::Proposal;
use self::verdict::{Reason, Verdict, ASKED_SCHEMA, TOOL};
use crate::cli::{ExtractArgs, ExtractCommand};
use crate::config::UserConfig;
use crate::extract_toml::{Config, Filter};
use crate::ledger;
use crate::output::{Outcome, Sink};
use crate::protocol::{RecordFile, Refused, ThreadStamp, LEDGER_SINCE};
use crate::remote::{self, failure, Client, Stamped};
use crate::schema::today_utc;
use crate::unit::Unit;

/// How many times a change whose only stale pages are linking pages is applied again.
const LINK_TRIES: usize = 4;

/// The most characters a thread key holds after its scheme's `:`, as the runner's `thread_key`
/// takes one.
const KEY_REST: usize = 2000;

/// Whether `key` has the runner's thread-key shape (`runner/lib/contract.jq`, `thread_key`): a
/// scheme of a lowercase letter, then lowercase letters, digits, `+`, `.` or `-`; `:`; then 1 to
/// [`KEY_REST`] characters, none of them white space or a control character. The cases
/// `tests/support/thread_keys.rs` lists hold it and `thread_key` to the same answers.
fn thread_key_shaped(key: &str) -> bool {
    let Some((scheme, rest)) = key.split_once(':') else {
        return false;
    };
    let mut scheme = scheme.chars();
    scheme
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && scheme.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '+' | '.' | '-')
        })
        && (1..=KEY_REST).contains(&rest.chars().count())
        && !rest
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

/// Runs `ctx extract`.
///
/// # Errors
///
/// Returns an error, before anything is read, when a key is no thread key; and when no server
/// is configured, the server is too old, the rules or the model's settings cannot be read, or
/// output fails. A thread that cannot be extracted is held, not an error: the command goes on
/// to the next and exits 1.
pub fn run(arguments: &ExtractArgs, sink: &mut Sink<'_>) -> Result<Outcome> {
    if let Some(ExtractCommand::Filter { check, samples }) = &arguments.command {
        return filter_check::filter_check(check, samples, sink);
    }
    let released = match &arguments.command {
        Some(ExtractCommand::Release { key, .. }) => Some(key),
        _ => None,
    };
    if let Some(key) = arguments
        .keys
        .iter()
        .chain(released)
        .find(|key| !thread_key_shaped(key))
    {
        bail!(
            "ctx extract: {} is not a thread key: a thread key is a lowercase scheme, `:` and 1 \
             to {KEY_REST} characters with no white space or control character",
            line::quoted(key)
        );
    }
    let user = UserConfig::load()?;
    let Some(base) = remote::server_url(&user) else {
        bail!(
            "ctx extract reads and writes through the server; set CTX_SERVER or server in the \
             user config"
        );
    };
    let client = Client::new(&base, Some(&arguments.session))?;
    let server = client.protocol()?;
    if server < LEDGER_SINCE {
        bail!(
            "the server speaks protocol {server}, and ctx extract needs {LEDGER_SINCE}, which \
             builds thread units and writes the thread ledger"
        );
    }
    let rules = Rules::read(&client)?;
    let version = prompt::extractor_version(&rules, &model::id_from_env()?, arguments.max_tokens);
    if arguments.print_version {
        writeln!(sink.out, "{version}")?;
        return Ok(Outcome::Pass);
    }
    if let Some(ExtractCommand::Release { key, reason }) = &arguments.command {
        return release(&client, &version, arguments, key, reason, sink);
    }
    if arguments.keys.is_empty() {
        bail!("ctx extract names no thread; give each thread's key");
    }
    let model = Model::from_env()?;
    let settings = match &rules.settings {
        Ok(config) => config
            .filter()
            .map(|filter| (config, filter))
            .map_err(|_| "extract.toml's filter rules do not build".to_owned()),
        Err(why) => Err(why.clone()),
    };
    let extraction = Extraction {
        client: &client,
        model: &model,
        system: prompt::system_text(&rules),
        rules: &rules,
        settings,
        version,
        arguments,
    };
    let mut held = false;
    for (offset, key) in arguments.keys.iter().enumerate() {
        held |= extraction.thread(key, arguments.first + offset, sink)?;
    }
    Ok(if held {
        Outcome::Code(1)
    } else {
        Outcome::Pass
    })
}

/// The stamp of a change for `unit`'s thread, under the extractor `version`.
fn stamp(
    unit: &Unit,
    version: &str,
    outcome: ledger::Outcome,
    reason: Option<String>,
) -> ThreadStamp {
    ThreadStamp {
        covered_through: unit.covered_through.clone(),
        extractor: version.to_owned(),
        key: unit.thread_key.clone(),
        outcome,
        reason,
        version: unit.thread_version.clone(),
    }
}

/// `ctx extract release`: passes the held thread `key`, so the server writes its `released`
/// entry. It calls no model.
fn release(
    client: &Client,
    version: &str,
    arguments: &ExtractArgs,
    key: &str,
    reason: &str,
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    let unit = read_unit(client, key, arguments.max_tokens, arguments.replay, sink)?;
    let stamp = ThreadStamp {
        covered_through: None,
        ..stamp(
            &unit,
            version,
            ledger::Outcome::Released,
            Some(reason.to_owned()),
        )
    };
    match client.stamped_change(Vec::new(), &arguments.session, stamp)? {
        Stamped::Answered(answered) => {
            writeln!(
                sink.out,
                "ctx extract: {} released covered_through {}: {}",
                crate::redact::flattened(key),
                answered.ledger.covered_through,
                crate::redact::one_line(reason)
            )?;
            Ok(Outcome::Pass)
        }
        Stamped::Refused(refused) => bail!("{}", refusal(&refused)),
        Stamped::Stale(_) => bail!("the server answered the release as stale"),
    }
}

/// A server refusal as a log line names it: each finding's kind and path, the path as a JSON
/// string since a new record's path holds the key the model chose, never its detail, which may
/// quote the record.
fn refusal(refused: &Refused) -> String {
    let findings: Vec<String> = refused
        .findings
        .iter()
        .map(|finding| format!("{} {}", finding.kind, line::quoted(&finding.path)))
        .collect();
    format!("the server refused the change: {}", findings.join("; "))
}

/// How one thread ended. Every ending but a held one or a unit that covers no window names the
/// window the thread's ledger entry covers once it ended: the server's answer for a change it
/// took, or the entry that made the thread skip.
enum Ending {
    /// The server wrote the entry this outcome names: `written` or `unchanged`.
    Stamped(ledger::Outcome, String),
    Filtered(String, String),
    /// Skipped, with why, as its reason line names it.
    Skipped(String, Option<String>),
    /// Held, with why, as a log line may carry it.
    Held(String),
}

/// Why a conversation stopped short of a plan to write.
enum Stop {
    Held(String),
    /// A record the answer edits is not the text the unit read.
    Stale(String),
}

/// What an accepted answer writes: its plan, and the puts of its records.
type Writes = (Plan, Vec<RecordFile>);

/// An answer that passes every check code makes, with what it writes and the statuses it proposes.
struct Passed {
    answer: Value,
    writes: Writes,
    proposals: Vec<Proposal>,
}

/// An answer code has checked and rendered, or the reasons it is refused.
enum Checked {
    Passed(Passed),
    Refused(Vec<Reason>),
}

/// The answer in `tool`, the last call of the answer's tool, or the reason that refuses an answer
/// that made none.
fn answer_in(tool: Option<&Value>) -> Result<&Value, Reason> {
    let tool =
        tool.ok_or_else(|| Reason::new("tool", TOOL, format!("the answer made no {TOOL} call")))?;
    Ok(tool.get("input").unwrap_or(&Value::Null))
}

/// What every answer about one unit is checked against: the unit, the run's settings, and the
/// messages a filter rule dropped, each with its rule. Those are code's dispositions, so an answer
/// needs none for them.
#[derive(Clone, Copy)]
struct Basis<'b> {
    unit: &'b Unit,
    config: &'b Config,
    dropped: &'b [(&'b str, &'b str)],
}

/// What a call asks: its system text and the one tool its answer must call.
struct Ask<'a> {
    system: &'a str,
    tool: &'a str,
    description: &'a str,
    schema: &'a str,
}

/// The call that checks the statuses an answer proposes.
const CHECK_STATUSES: Ask<'static> = Ask {
    system: status::INSTRUCTIONS,
    tool: status::TOOL,
    description: status::TOOL_DESCRIPTION,
    schema: status::SCHEMA,
};

/// The user's message that holds `text`.
fn user(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": text}]})
}

/// What one thread's extraction has spent and sent so far.
#[derive(Default)]
struct Tally {
    calls: usize,
    cost: f64,
    puts: usize,
}

/// The tool calls of an answer's `content`, in their order.
fn tool_calls(content: &Value) -> impl Iterator<Item = &Value> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
}

/// Each of `reasons` as a log line names it.
fn summaries(reasons: &[Reason]) -> String {
    let named: Vec<String> = reasons.iter().map(Reason::summary).collect();
    named.join("; ")
}

/// Prints the line that names what the answer to the thread `key` lost, as `reasons` name it: a new
/// record refused as a duplicate or written unsettled, or a given record that keeps its status
/// ([`check::without_refused`]); no line when it lost nothing.
fn left_out(key: &str, reasons: &[Reason], sink: &mut Sink<'_>) {
    if reasons.is_empty() {
        return;
    }
    let shown = crate::redact::flattened(key);
    let _ = writeln!(
        sink.out,
        "ctx extract: {shown} left out: {}",
        summaries(reasons)
    );
}

/// What a refused answer of `content` is sent back with: a result for each of its tool calls,
/// since the service refuses a request that leaves one without, the last with `why`; or `why` as
/// text when it made no call.
fn refused_calls(content: &Value, why: &str) -> Vec<Value> {
    let mut results: Vec<Value> = tool_calls(content)
        .map(|call| {
            json!({
                "type": "tool_result", "tool_use_id": call.get("id"), "is_error": true,
                "content": "Not read: the last call of an answer is the answer."
            })
        })
        .collect();
    match results.last_mut().and_then(|last| last.get_mut("content")) {
        Some(content) => *content = json!(why),
        None => results.push(json!({"type": "text", "text": why})),
    }
    results
}

/// A Messages API request that forces one strict tool. It is not a [`Value`], which would put the
/// asked schema's fields in the order of their names.
#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    max_tokens: u32,
    system: Value,
    tools: [Tool<'a>; 1],
    tool_choice: Value,
    messages: &'a [Value],
}

/// The tool of a [`Request`].
#[derive(Serialize)]
struct Tool<'a> {
    name: &'a str,
    description: &'a str,
    strict: bool,
    input_schema: &'a RawValue,
}

/// One run of `ctx extract`: the server, the model, the system prompt, the tree's rules and the
/// extractor version.
struct Extraction<'a> {
    client: &'a Client,
    model: &'a Model,
    system: String,
    rules: &'a Rules,
    /// The run's settings and filter rules, built once, or why every thread is held.
    settings: std::result::Result<(&'a Config, Filter<'a>), String>,
    version: String,
    arguments: &'a ExtractArgs,
}

/// One thread of the run: its key, its session (`<run>.t<K>`) and when its work started.
struct Thread<'t> {
    key: &'t str,
    session: String,
    started: Instant,
}

impl Thread<'_> {
    /// What a `message_end` line of this thread says when it made no call: no cost, no usage,
    /// no details or status, no tool call, and the time since its work started.
    fn turn<'s>(&'s self, stop_reason: &'s str) -> Turn<'s> {
        Turn {
            session: &self.session,
            thread: self.key,
            cost: 0.0,
            usage: Usage::default(),
            stop_reason,
            stop_details: None,
            error_status: None,
            tool_calls: 0,
            duration_ms: self.started.elapsed().as_millis(),
        }
    }

    /// Prints the cost-0 `message_end` line of a thread that made no call.
    fn no_call(&self, reason: &str, sink: &mut Sink<'_>) -> Result<()> {
        writeln!(sink.out, "{}", line::message_end(&self.turn(reason)))?;
        Ok(())
    }
}

/// What a change's send came to: an ending, or records another thread changed, which build the
/// unit again, named as JSON strings.
enum Sent {
    Ended(Ending),
    Rebuild(String),
}

/// The pages a thread's new records are linked from, as read with the unit: its container's
/// index page, with that page's title, and `index.md`.
struct Links {
    page: Page,
    title: String,
    index: Page,
}

/// Why a thread whose unit was built again is held: `paths` changed, each named as a JSON string.
fn again(paths: &str) -> String {
    format!("{paths} changed again since the unit was built a second time")
}

/// The container page at `path` and `index.md`, as the server's tree holds them now, or why a
/// thread is held when either cannot be read, with the cause.
fn pages(client: &Client, path: &str) -> Result<(Page, Page), String> {
    read_page(client, path)
        .and_then(|page| Ok((page, read_page(client, "index.md")?)))
        .map_err(|error| {
            format!(
                "reading {path} or index.md from the server failed: {}",
                failure::named(&error)
            )
        })
}

/// Why a thread is held when the record at `path` could not be read, with the cause; the path
/// as a JSON string, since a new record's path holds the key the model chose.
fn unread(path: &str, error: &anyhow::Error) -> String {
    format!(
        "reading {} from the server failed: {}",
        line::quoted(path),
        failure::named(error)
    )
}

impl Extraction<'_> {
    /// Extracts the thread `key`, the `number`-th of the run, and prints its lines once it ends:
    /// its `extract_end` line, with the window its ledger entry covers, then its reason line, if
    /// any, and its summary line. Whether it was held.
    fn thread(&self, key: &str, number: usize, sink: &mut Sink<'_>) -> Result<bool> {
        let thread = Thread {
            key,
            session: format!("{}.t{number}", self.arguments.session),
            started: Instant::now(),
        };
        let mut tally = Tally::default();
        let ending = self.extract(&thread, &mut tally, sink)?;
        let (outcome, covered, reason) = match &ending {
            Ending::Stamped(outcome, covered) => (outcome.name(), Some(covered.as_str()), None),
            Ending::Filtered(rules, covered) => (
                "filtered",
                Some(covered.as_str()),
                Some(format!("filtered: {rules}")),
            ),
            Ending::Skipped(why, covered) => (
                "skipped",
                covered.as_deref(),
                Some(format!("skipped: {why}")),
            ),
            Ending::Held(why) => (
                "held",
                None,
                Some(format!("held: {}", crate::redact::one_line(why))),
            ),
        };
        writeln!(sink.out, "{}", line::extract_end(key, covered))?;
        let shown = crate::redact::flattened(key);
        if let Some(reason) = reason {
            writeln!(sink.out, "ctx extract: {shown} {reason}")?;
        }
        writeln!(
            sink.out,
            "ctx extract: {shown} {outcome} calls {} cost {:.6} seconds {:.1} puts {} extractor {} covered_through {}",
            tally.calls,
            tally.cost,
            thread.started.elapsed().as_secs_f64(),
            tally.puts,
            self.version,
            covered.unwrap_or("none")
        )?;
        Ok(matches!(ending, Ending::Held(_)))
    }

    fn extract(
        &self,
        thread: &Thread<'_>,
        tally: &mut Tally,
        sink: &mut Sink<'_>,
    ) -> Result<Ending> {
        let (config, filter) = match &self.settings {
            Ok((config, filter)) => (*config, filter),
            Err(why) => return Ok(Ending::Held(why.clone())),
        };
        for build in 0..2 {
            let args = self.arguments;
            let unit = match read_unit(self.client, thread.key, args.max_tokens, args.replay, sink)
            {
                Ok(unit) => unit,
                Err(error) => {
                    return Ok(Ending::Held(format!(
                        "the server built no unit for it: {}",
                        failure::named(&error)
                    )))
                }
            };
            let dropped: Vec<(&str, &str)> = unit
                .messages
                .iter()
                .filter(|message| message.new)
                .filter_map(|message| {
                    filter
                        .drops(&message.stream, &message.text)
                        .map(|rule| (message.pointer.as_str(), rule))
                })
                .collect();
            if build == 0 {
                if let Some(ending) = self.before_call(thread, &unit, &dropped, sink)? {
                    return Ok(ending);
                }
            }
            let month = unit
                .messages
                .iter()
                .map(|message| message.ts)
                .max()
                .unwrap_or_else(Utc::now)
                .format("%Y-%m")
                .to_string();
            let (page_path, page_title) = links::container_page(thread.key, &month);
            let (page, index) = match pages(self.client, &page_path) {
                Ok(pages) => pages,
                Err(why) => return Ok(Ending::Held(why)),
            };
            let links = Links {
                page,
                title: page_title,
                index,
            };
            let changed = match self.converse(thread, &unit, config, &dropped, tally, sink) {
                Ok(writes) => match self.send(thread, &unit, &writes, links, tally) {
                    Sent::Ended(ending) => return Ok(ending),
                    Sent::Rebuild(paths) => paths,
                },
                Err(Stop::Held(why)) => return Ok(Ending::Held(why)),
                Err(Stop::Stale(path)) => line::quoted(&path),
            };
            if build > 0 {
                return Ok(Ending::Held(again(&changed)));
            }
            writeln!(
                sink.err,
                "ctx extract: {}: {changed} changed since the unit was built; building it again",
                crate::redact::flattened(thread.key)
            )?;
        }
        Ok(Ending::Held("the unit could not be built".to_owned()))
    }

    /// What ends a thread before any call: a ledger entry naming its present versions, a unit
    /// that covers no window, or new messages a filter rule all drops. A `released` entry skips
    /// as the others do, since the operator passed the thread and nothing has come since, except
    /// in a named replay, which is an operator asking for the thread.
    fn before_call(
        &self,
        thread: &Thread<'_>,
        unit: &Unit,
        dropped: &[(&str, &str)],
        sink: &mut Sink<'_>,
    ) -> Result<Option<Ending>> {
        if let Some(entry) = unit.ledger.as_ref().filter(|entry| {
            entry.thread_version == unit.thread_version
                && entry.extractor_version == self.version
                && !(self.arguments.replay && entry.outcome == ledger::Outcome::Released)
        }) {
            let why = match entry.outcome {
                ledger::Outcome::Released => {
                    format!("released covered_through {}", entry.covered_through)
                }
                ledger::Outcome::Written
                | ledger::Outcome::Unchanged
                | ledger::Outcome::Filtered => "unchanged".to_owned(),
            };
            thread.no_call("skipped", sink)?;
            return Ok(Some(Ending::Skipped(
                why,
                Some(entry.covered_through.clone()),
            )));
        }
        if unit.covered_through.is_none() {
            thread.no_call("skipped", sink)?;
            return Ok(Some(Ending::Skipped(
                "the unit covers no window".to_owned(),
                None,
            )));
        }
        let new = unit.messages.iter().filter(|message| message.new).count();
        if new == 0 || dropped.len() < new {
            return Ok(None);
        }
        let mut rules: Vec<&str> = dropped.iter().map(|(_, rule)| *rule).collect();
        rules.sort_unstable();
        rules.dedup();
        let reason = rules.join(", ");
        let stamped = stamp(
            unit,
            &self.version,
            ledger::Outcome::Filtered,
            Some(reason.clone()),
        );
        let ending = match self
            .client
            .stamped_change(Vec::new(), &thread.session, stamped)
        {
            Ok(Stamped::Answered(answered)) => {
                thread.no_call("filtered", sink)?;
                Ending::Filtered(reason, answered.ledger.covered_through)
            }
            Ok(Stamped::Refused(refused)) => Ending::Held(refusal(&refused)),
            Ok(Stamped::Stale(_)) => {
                Ending::Held("the server answered the filtered stamp as stale".to_owned())
            }
            Err(error) => Ending::Held(format!(
                "sending the filtered stamp to the server failed: {}",
                failure::named(&error)
            )),
        };
        Ok(Some(ending))
    }

    /// Sends the thread's one change: the record puts and the linking pages' puts, stamped. A
    /// `409` on linking pages alone reads them again and applies the lines again, with no new
    /// call; a `409` on a record asks for the unit to be built again.
    fn send(
        &self,
        thread: &Thread<'_>,
        unit: &Unit,
        (plan, puts): &Writes,
        mut links: Links,
        tally: &mut Tally,
    ) -> Sent {
        for _ in 0..LINK_TRIES {
            let linking = match links::link_puts(&plan.new, &links.page, &links.title, &links.index)
            {
                Ok(linking) => linking,
                Err(error) => return Sent::Ended(Ending::Held(format!("{error:#}"))),
            };
            let mut all = puts.clone();
            all.extend(linking);
            let outcome = if all.is_empty() {
                ledger::Outcome::Unchanged
            } else {
                ledger::Outcome::Written
            };
            let sent = all.len();
            let stamped = stamp(unit, &self.version, outcome, None);
            match self.client.stamped_change(all, &thread.session, stamped) {
                Ok(Stamped::Answered(answered)) => {
                    tally.puts = sent;
                    return Sent::Ended(Ending::Stamped(
                        answered.ledger.outcome,
                        answered.ledger.covered_through,
                    ));
                }
                Ok(Stamped::Stale(stale))
                    if stale
                        .paths
                        .iter()
                        .all(|path| *path == links.page.path || *path == links.index.path) =>
                {
                    let (page, index) = match pages(self.client, &links.page.path) {
                        Ok(pages) => pages,
                        Err(why) => return Sent::Ended(Ending::Held(why)),
                    };
                    links.page = page;
                    links.index = index;
                }
                Ok(Stamped::Stale(stale)) => {
                    let paths: Vec<String> =
                        stale.paths.iter().map(|path| line::quoted(path)).collect();
                    return Sent::Rebuild(paths.join(", "));
                }
                Ok(Stamped::Refused(refused)) => {
                    return Sent::Ended(Ending::Held(refusal(&refused)))
                }
                Err(error) => {
                    return Sent::Ended(Ending::Held(format!(
                        "sending the change to the server failed: {}",
                        failure::named(&error)
                    )))
                }
            }
        }
        Sent::Ended(Ending::Held(format!(
            "{} or index.md changed on each of {LINK_TRIES} tries",
            links.page.path
        )))
    }

    /// The call, sent back once with the reasons when the answer is refused by code or by the check
    /// of its statuses: the plan of what the answer writes, and its record puts. A second answer is
    /// written without what is refused of it, when it can be ([`Self::last_answer`]). When it cannot,
    /// or its call or its check would hold the thread, a first answer that only the check of its
    /// statuses refused is written without those statuses: the check supported its others, so nothing
    /// is asked again. A record changed since the unit was read builds the unit again all the same.
    fn converse(
        &self,
        thread: &Thread<'_>,
        unit: &Unit,
        config: &Config,
        dropped: &[(&str, &str)],
        tally: &mut Tally,
        sink: &mut Sink<'_>,
    ) -> Result<Writes, Stop> {
        let basis = Basis {
            unit,
            config,
            dropped,
        };
        let ask = Ask {
            system: &self.system,
            tool: TOOL,
            description: TOOL_DESCRIPTION,
            schema: ASKED_SCHEMA,
        };
        let mut messages = vec![user(&prompt::unit_text(unit, dropped))];
        let mut texts: BTreeMap<String, String> = BTreeMap::new();
        let (content, tool) = self.call(thread, &ask, &messages, tally, sink)?;
        let checked = match answer_in(tool.as_ref()) {
            Ok(answer) => self.checked(basis, answer, &mut texts)?,
            Err(reason) => Checked::Refused(vec![reason]),
        };
        let mut first = None;
        let reasons = match checked {
            Checked::Refused(reasons) => reasons,
            Checked::Passed(passed) => {
                let reasons = self.unsupported(thread, basis, &passed.proposals, tally, sink)?;
                if reasons.is_empty() {
                    return Ok(passed.writes);
                }
                first = Some((passed.answer, status::losses(&passed.proposals, &reasons)));
                reasons
            }
        };
        let details: Vec<&str> = reasons
            .iter()
            .map(|reason| reason.detail.as_str())
            .collect();
        let why = format!(
            "The answer was refused, and nothing was written. Answer again with every \
             reason fixed:\n- {}",
            details.join("\n- ")
        );
        let refused = refused_calls(&content, &why);
        messages.push(json!({"role": "assistant", "content": content}));
        messages.push(json!({"role": "user", "content": refused}));
        let second = self
            .call(thread, &ask, &messages, tally, sink)
            .and_then(|(_, tool)| match answer_in(tool.as_ref()) {
                Ok(answer) => self.last_answer(thread, basis, answer, &mut texts, tally, sink),
                Err(reason) => Ok((Checked::Refused(vec![reason]), Vec::new())),
            });
        let unwritten = matches!(second, Err(Stop::Held(_)) | Ok((Checked::Refused(_), _)));
        if let Some((answer, reasons)) = first.filter(|_| unwritten) {
            let (checked, lost) = self.lessened(basis, answer, reasons, &mut texts)?;
            if let Checked::Passed(passed) = checked {
                left_out(thread.key, &lost, sink);
                return Ok(passed.writes);
            }
        }
        match second? {
            (Checked::Passed(passed), lost) => {
                left_out(thread.key, &lost, sink);
                Ok(passed.writes)
            }
            (Checked::Refused(left), mut lost) => {
                lost.extend(left);
                Err(Stop::Held(format!(
                    "the answer was refused twice: {}",
                    summaries(&lost)
                )))
            }
        }
    }

    /// A second answer checked as the first is, and again without what is refused of it, and the
    /// reasons it lost something for. Holding the thread would lose the rest of the answer too, and a
    /// thread whose every answer is refused for the same state would stay held. The model is asked
    /// about the statuses once, when code passes the answer, and only about those the answer can
    /// lose: what is left holds none it did not support.
    fn last_answer(
        &self,
        thread: &Thread<'_>,
        basis: Basis<'_>,
        answer: &Value,
        texts: &mut BTreeMap<String, String>,
        tally: &mut Tally,
        sink: &mut Sink<'_>,
    ) -> Result<(Checked, Vec<Reason>), Stop> {
        let (checked, mut lost) = self.lessened(basis, answer.clone(), Vec::new(), texts)?;
        let Checked::Passed(mut passed) = checked else {
            return Ok((checked, lost));
        };
        passed.proposals.retain(Proposal::can_be_lost);
        let reasons = self.unsupported(thread, basis, &passed.proposals, tally, sink)?;
        if reasons.is_empty() {
            return Ok((Checked::Passed(passed), lost));
        }
        let (checked, more) = self.lessened(basis, passed.answer, reasons, texts)?;
        lost.extend(more);
        Ok((checked, lost))
    }

    /// `answer` without what `reasons` refuse, as code checks it, and the reasons it lost something
    /// for: a duplicate, a given record's state, or a new record's status
    /// ([`check::without_refused`]). A record's schema is read only once nothing else refuses the
    /// answer, so what is left is checked again until it passes or a reason stands for which nothing
    /// can be left out. With no reasons, the answer is first checked as it is.
    fn lessened(
        &self,
        basis: Basis<'_>,
        mut answer: Value,
        mut reasons: Vec<Reason>,
        texts: &mut BTreeMap<String, String>,
    ) -> Result<(Checked, Vec<Reason>), Stop> {
        let mut lost = Vec::new();
        loop {
            if !reasons.is_empty() {
                let rest = check::without_refused(basis.unit, &answer, &reasons)
                    .filter(|(rest, _)| *rest != answer);
                let Some((rest, resting)) = rest else {
                    return Ok((Checked::Refused(reasons), lost));
                };
                lost.append(&mut reasons);
                lost.extend(resting);
                answer = rest;
            }
            match self.checked(basis, &answer, texts)? {
                Checked::Refused(left) => reasons = left,
                passed @ Checked::Passed(_) => return Ok((passed, lost)),
            }
        }
    }

    /// The reasons the statuses of `proposals` are refused for, as one call of the model about them
    /// all finds them; no call when there are none. A call that fails, is refused or stops at
    /// `max_tokens` holds the thread, unless a first answer is kept ([`Self::converse`]).
    fn unsupported(
        &self,
        thread: &Thread<'_>,
        basis: Basis<'_>,
        proposals: &[Proposal],
        tally: &mut Tally,
        sink: &mut Sink<'_>,
    ) -> Result<Vec<Reason>, Stop> {
        if proposals.is_empty() {
            return Ok(Vec::new());
        }
        let messages = [user(&status::text(basis.unit, basis.dropped, proposals))];
        let (_, tool) = self.call(thread, &CHECK_STATUSES, &messages, tally, sink)?;
        let input = tool.as_ref().and_then(|tool| tool.get("input"));
        Ok(status::refusals(proposals, input))
    }

    /// One call of `ask` with `messages`, its `message_end` line printed as soon as it returns: the
    /// answer's content and its last call of the tool. A model may call the tool with empty
    /// lists and then again with its answer, so the last call is the answer. A refusal, a stop at `max_tokens` or a
    /// call that failed past its retries holds the thread, unless a first answer is kept
    /// ([`Self::converse`]).
    fn call(
        &self,
        thread: &Thread<'_>,
        ask: &Ask<'_>,
        messages: &[Value],
        tally: &mut Tally,
        sink: &mut Sink<'_>,
    ) -> Result<(Value, Option<Value>), Stop> {
        let schema: &RawValue = serde_json::from_str(ask.schema).map_err(|error| {
            Stop::Held(format!("the schema of {} does not read: {error}", ask.tool))
        })?;
        let request = Request {
            model: &self.model.id,
            max_tokens: MAX_OUTPUT_TOKENS,
            system: json!([{"type": "text", "text": ask.system, "cache_control": {"type": "ephemeral"}}]),
            tools: [Tool {
                name: ask.tool,
                description: ask.description,
                strict: true,
                input_schema: schema,
            }],
            tool_choice: json!({"type": "tool", "name": ask.tool}),
            messages,
        };
        tally.calls += 1;
        let answer = match self.model.call(&request) {
            Ok(answer) => answer,
            Err(failed) => {
                let line = line::message_end(&Turn {
                    error_status: failed.status,
                    duration_ms: failed.duration.as_millis(),
                    ..thread.turn("error")
                });
                let _ = writeln!(sink.out, "{line}");
                let status = failed.status.map_or_else(
                    || "no status".to_owned(),
                    |status| format!("status {status}"),
                );
                return Err(Stop::Held(format!(
                    "the model call failed: {}, {status}",
                    failed.cause
                )));
            }
        };
        let cost = line::cost(&answer.usage, &self.model.prices);
        tally.cost += cost;
        let content = answer.body.get("content").cloned().unwrap_or(json!([]));
        let calls: Vec<&Value> = tool_calls(&content)
            .filter(|block| block.get("name").and_then(Value::as_str) == Some(ask.tool))
            .collect();
        let tool = calls.last().copied().cloned();
        let stop = line::stop_reason(&answer.stop_reason);
        let line = line::message_end(&Turn {
            cost,
            usage: answer.usage,
            stop_details: answer.body.get("stop_details"),
            tool_calls: calls.len(),
            duration_ms: answer.duration.as_millis(),
            ..thread.turn(&stop)
        });
        let _ = writeln!(sink.out, "{line}");
        match answer.stop_reason.as_str() {
            "refusal" => Err(Stop::Held("the model refused the thread".to_owned())),
            "max_tokens" => Err(Stop::Held("the answer stopped at max_tokens".to_owned())),
            _ => Ok((content, tool)),
        }
    }

    /// `answer` checked and rendered: what it writes and the statuses it proposes, or the reasons it
    /// is refused. A new record at a path the tree already holds is refused, so the model can choose
    /// another key; a record the answer edits whose text changed since the unit was read stops the
    /// conversation.
    fn checked(
        &self,
        basis: Basis<'_>,
        answer: &Value,
        texts: &mut BTreeMap<String, String>,
    ) -> Result<Checked, Stop> {
        let Basis {
            unit,
            config,
            dropped,
        } = basis;
        let disposed: Vec<String> = dropped
            .iter()
            .map(|(pointer, _)| (*pointer).to_owned())
            .collect();
        let mut verdict: Verdict = match verdict::parse(answer) {
            Ok(verdict) => verdict,
            Err(reasons) => return Ok(Checked::Refused(reasons)),
        };
        mend::mend(unit, &mut verdict);
        let reasons = check::check(unit, &verdict, &disposed, config);
        if !reasons.is_empty() {
            return Ok(Checked::Refused(reasons));
        }
        let plan = match render::plan(unit, &verdict, config, today_utc()) {
            Ok(plan) => plan,
            Err(error) => {
                return Ok(Checked::Refused(vec![Reason::new(
                    "render",
                    "/",
                    format!("{error:#}"),
                )]))
            }
        };
        let mut taken = Vec::new();
        for file in &plan.new {
            let page = read_page(self.client, &file.path)
                .map_err(|error| Stop::Held(unread(&file.path, &error)))?;
            if page.shown.is_some() {
                taken.push(Reason::new(
                    "path-taken",
                    &file.path,
                    format!(
                        "a new record's path {} is a record the tree already holds; choose \
                         another key",
                        file.path
                    ),
                ));
            }
        }
        if !taken.is_empty() {
            return Ok(Checked::Refused(taken));
        }
        for edit in &plan.edits {
            if texts.contains_key(&edit.path) {
                continue;
            }
            let page = read_page(self.client, &edit.path)
                .map_err(|error| Stop::Held(unread(&edit.path, &error)))?;
            match page.shown {
                Some(shown) if render::is_read(&shown.text, &edit.sha256) => {
                    texts.insert(edit.path.clone(), shown.text);
                }
                _ => return Err(Stop::Stale(edit.path.clone())),
            }
        }
        let puts = match render::record_puts(&plan, texts) {
            Ok(puts) => puts,
            Err(error) => {
                return Ok(Checked::Refused(vec![Reason::new(
                    "render",
                    "/",
                    format!("{error:#}"),
                )]))
            }
        };
        let mut reasons = Vec::new();
        for put in &puts {
            let findings = self.rules.validators.findings(&put.content).map_err(|_| {
                Stop::Held(format!(
                    "checking {} against its type's schema failed",
                    line::quoted(&put.path)
                ))
            })?;
            reasons.extend(findings.into_iter().map(|finding| {
                Reason::new(
                    check::RECORD_SCHEMA,
                    &put.path,
                    format!(
                        "the rendered {} fails its type's schema: {finding}",
                        put.path
                    ),
                )
            }));
        }
        if !reasons.is_empty() {
            return Ok(Checked::Refused(reasons));
        }
        Ok(Checked::Passed(Passed {
            answer: answer.clone(),
            proposals: status::proposals(unit, &verdict, &plan, texts),
            writes: (plan, puts),
        }))
    }
}
