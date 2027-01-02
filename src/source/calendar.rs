//! Built-in Google Calendar source, read through Google's Calendar MCP server.
//!
//! Each configured calendar is one stream whose cursor is the time through which it is stored. A
//! fetch lists the calendar by time (`list_events`), from a day before that time to a day past
//! its horizon, [`HORIZON`] past the window end, and records each event that starts before the
//! horizon and that the source's list of recorded events does not hold, or holds at another
//! version by Google's `updated`. An event the list holds whose start lies in the span the
//! listing covered, and which the listing no longer names, or names cancelled, is recorded again
//! as cancelled ([`CANCELLED`]) and leaves the list. A record's timestamp is the event's start,
//! so an event that starts after the window ends is a context record. An event whose text names a
//! key of the content net ([`super::content_net`]) is never stored, and the list of recorded
//! events does not name it; the list keeps it among the withheld with its `updated`, so a fetch
//! judges and logs it again only once Google lists it changed. An event the deployment's patterns
//! exclude is not rendered at all, since the fetch drops its record.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, SubsecRound as _, TimeZone as _, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::google::{Mcp, Product, Usage};
use crate::atomic::write_private;
use crate::exclude::Exclusion;
use crate::record::Record;

use super::content_net::{self, ContentNet, Hit, NetLists};
use super::{
    cursor_time, slice_end, window_start, FetchRequest, Message, Op, Request, ResolveRequest,
    Source, Warning, PROTOCOL_VERSION,
};

/// The operations this source's hello declares, for a fetch and a resolve alike: it fetches,
/// and resolves nothing live.
pub(super) const OPS: &[Op] = &[Op::Fetch];

/// How far past its window end a fetch records a calendar's events: 400 days, a year and a
/// month to spare.
///
/// A recurring series with no end has instances for decades. Reading this far keeps a trip
/// booked for next year and the next instance or two of a yearly series, and stops every other
/// series here. Each fetch lists up to its own reach, so each series yields its next instance as
/// the reach comes to it, and an event booked or moved past it is recorded once the reach comes
/// to its start.
const HORIZON: Duration = Duration::days(400);

/// How much earlier than the time a calendar is stored through, and later than the end of the
/// span it keeps, a listing asks Google to reach.
///
/// A record's start is an all-day event's date at midnight UTC, and Google places that date at
/// midnight in the calendar's time zone, from 12 hours behind UTC to 14 ahead. The margin lets
/// Google's bounds hold every event whose start lies inside the span this source keeps, so an
/// event of that span the listing does not name is gone from it.
const LISTING_MARGIN: Duration = Duration::days(1);

/// How many events a page of a listing asks for: the most `list_events` gives.
const PAGE_SIZE: u32 = 250;

/// The event types a listing asks for: every type `list_events` names, as the Calendar API
/// listed them to the source before it, which asked for no type. Asked for none, the tool gives
/// only `DEFAULT`, `OUT_OF_OFFICE`, `FOCUS_TIME` and `FROM_GMAIL`, without working locations and
/// birthdays.
const EVENT_TYPES: [&str; 6] = [
    "DEFAULT",
    "OUT_OF_OFFICE",
    "FOCUS_TIME",
    "WORKING_LOCATION",
    "BIRTHDAY",
    "FROM_GMAIL",
];

/// Built-in source for Google Calendar events.
pub struct CalendarSource;

impl CalendarSource {
    /// Creates a Calendar source that calls Google's Calendar MCP server.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for CalendarSource {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for CalendarSource {
    fn run(&self, request: &Request, sink: &mut dyn FnMut(Message) -> Result<()>) -> Result<()> {
        match request {
            Request::Fetch(request) => {
                let mut config = parse_config(&request.config)?;
                config.net = ContentNet::configured(&config.net_lists())?;
                emit_fetch_hello(request, &config, sink)?;
                let api = Mcp::load(Product::Calendar, Usage::for_fetch(request))?;
                fetch_with_api(request, &config, &api, sink)
            }
            Request::Resolve(request) => {
                let _config = parse_config(&request.config)?;
                emit_resolve_hello(request, sink)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CalendarConfig {
    calendars: Vec<String>,
    /// Keys of the content net: an event whose text names one is never stored.
    #[serde(default)]
    exclude_keys: Vec<String>,
    /// Terms of the content net: an event whose text names one whole is never stored.
    #[serde(default)]
    exclude_terms: Vec<String>,
    /// Repositories of the content net, `owner/name`: an event whose text names one is never
    /// stored.
    #[serde(default)]
    exclude_repositories: Vec<String>,
    /// Addresses of the content net: an event one organizes, creates or attends is never stored.
    #[serde(default)]
    exclude_emails: Vec<String>,
    /// The net these lists and their variables make, built by the process that runs the fetch,
    /// after the configuration is read.
    #[serde(skip)]
    net: ContentNet,
}

impl CalendarConfig {
    fn net_lists(&self) -> NetLists<'_> {
        NetLists {
            keys: &self.exclude_keys,
            terms: &self.exclude_terms,
            repositories: &self.exclude_repositories,
            addresses: &self.exclude_emails,
        }
    }
}

fn parse_config(value: &Value) -> Result<CalendarConfig> {
    let config =
        CalendarConfig::deserialize(value).context("parsing Calendar source configuration")?;
    if config.calendars.is_empty() {
        bail!("Calendar source calendars must not be empty");
    }
    let mut calendars = BTreeSet::new();
    for calendar in &config.calendars {
        if calendar.is_empty() {
            bail!("Calendar source calendar id must not be empty");
        }
        if !calendars.insert(calendar) {
            bail!("Calendar source calendar {calendar:?} appears more than once");
        }
    }
    Ok(config)
}

pub(super) fn validate_config(value: &Value) -> Result<()> {
    ContentNet::validate_settings(&parse_config(value)?.net_lists())
}

/// Checks that `stream` has the shape of a calendar id. A calendar's cursor reads a bare RFC 3339
/// time, which a rewind hands it, as the time it is stored through, and lists from there
/// (`Span::of`). A fetch from a cursor the last one did not propose keeps every event its list
/// holds (`CalendarList::stored_as_of`).
pub(super) fn check_rewind_stream(stream: &str) -> Result<()> {
    if !stream.is_empty() && !stream.contains(char::is_whitespace) {
        return Ok(());
    }
    bail!("{stream:?} is not a calendar id: one has no spaces, such as primary")
}

/// Checks that a Calendar source with this configuration reads the calendar `stream`.
pub(super) fn check_rewind_stream_read(config: &Value, stream: &str) -> Result<()> {
    let config = parse_config(config)?;
    if config.calendars.iter().any(|calendar| calendar == stream) {
        return Ok(());
    }
    bail!(
        "a calendar source with this configuration reads the calendars {}, not {stream}",
        config.calendars.join(", ")
    )
}

/// What the source asks of Google's Calendar MCP server.
trait CalendarApi {
    /// Every event `list_events` answers for `arguments`, following every page.
    fn list_events(&self, arguments: Value) -> Result<Vec<Value>>;
}

impl CalendarApi for Mcp {
    fn list_events(&self, arguments: Value) -> Result<Vec<Value>> {
        self.pages("list_events", arguments, "events")
    }
}

fn emit_fetch_hello(
    request: &FetchRequest,
    config: &CalendarConfig,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: OPS.to_vec(),
        verbatim: false,
        streams: planned(request, config)?
            .into_iter()
            .map(str::to_owned)
            .collect(),
        unlisted: false,
    })
}

/// The calendars a fetch reads: each configured one but those the deployment excludes whole,
/// whose every pointer its patterns name, `<scheme>:<calendar>/…`, or whose id, an address, its
/// net names (`exclude_emails`). A calendar's id is an address, which a window must not name
/// when the deployment excludes it, so such a calendar is neither planned nor read.
fn planned<'c>(request: &FetchRequest, config: &'c CalendarConfig) -> Result<Vec<&'c str>> {
    let exclusion = Exclusion::new(&request.exclude)?;
    let scheme = &request.source.scheme;
    Ok(config
        .calendars
        .iter()
        .map(String::as_str)
        .filter(|calendar| {
            !exclusion.covers(&format!("{scheme}:{calendar}/"))
                && !config.net.names_address(calendar)
        })
        .collect())
}

fn emit_resolve_hello(
    request: &ResolveRequest,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: OPS.to_vec(),
        verbatim: false,
        streams: Vec::new(),
        unlisted: false,
    })
}

/// The file a fetch lists the events it recorded in, under the source's state directory.
const EMITTED_FILE: &str = "emitted.json";

/// The text of the record that replaces a cancelled event's, as a removed chat message reads
/// `[message removed]`.
const CANCELLED: &str = "[event cancelled]";

/// The events a calendar's fetches recorded, by id.
type Recorded = BTreeMap<String, Entry>;

/// The events of a calendar the content net withheld, by id, each with Google's `updated` of the
/// version it withheld.
type Withheld = BTreeMap<String, String>;

/// One event a calendar's fetches recorded: the latest start a record of it may have, and what
/// the list knows of the version of the event that record carries.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(from = "StoredEntry", into = "StoredEntry")]
struct Entry {
    start: DateTime<Utc>,
    version: Version,
}

/// What the list knows of the version of an event its record carries, by Google's `updated`.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Version {
    /// Nothing: the entry was written by a build that kept no `updated`, or Google gave the event
    /// none. That build recorded every change up to its cursor's time, so a listing records the
    /// event again only when its `updated` is after the time the calendar is stored through.
    Unknown,
    /// The event's `updated` as the listing that recorded it, or listed it since, gave it.
    Updated(String),
    /// A fetch whose window may never have been stored recorded the event, so the stored windows
    /// may hold another version of it: a listing records it again, whatever its `updated`.
    Unsure,
}

/// An entry as `emitted.json` holds it: the bare start, as a build that kept no `updated` wrote
/// it and as this one writes an entry whose version is unknown, or the start with the event's
/// `updated`, or marked unsure.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum StoredEntry {
    Start(DateTime<Utc>),
    Listed {
        start: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unsure: bool,
    },
}

impl From<StoredEntry> for Entry {
    fn from(stored: StoredEntry) -> Self {
        match stored {
            StoredEntry::Start(start) => Self {
                start,
                version: Version::Unknown,
            },
            StoredEntry::Listed {
                start,
                updated,
                unsure,
            } => Self {
                start,
                version: match (unsure, updated) {
                    (true, _) => Version::Unsure,
                    (false, Some(updated)) => Version::Updated(updated),
                    (false, None) => Version::Unknown,
                },
            },
        }
    }
}

impl From<Entry> for StoredEntry {
    fn from(entry: Entry) -> Self {
        let start = entry.start;
        match entry.version {
            Version::Unknown => Self::Start(start),
            Version::Updated(updated) => Self::Listed {
                start,
                updated: Some(updated),
                unsure: false,
            },
            Version::Unsure => Self::Listed {
                start,
                updated: None,
                unsure: true,
            },
        }
    }
}

/// What each calendar's fetches recorded, kept in `<state_dir>/emitted.json`.
///
/// A fetch has no view of the store, and a listing by time names no event that was deleted. This
/// list tells an event that may have been stored, whose removal from the calendar is recorded,
/// from one never recorded, which is not; and, by the version of each event Google's `updated`
/// names, an event that changed since its record from one that did not, which is not recorded
/// again. Each entry keeps the latest start a record of it may have. An entry is forgotten once
/// that start is more than [`HORIZON`] before the window end, so the list holds the events
/// recorded within the horizon either side of the window, never a series' decades.
#[derive(Default, Deserialize, Serialize)]
struct Emitted {
    #[serde(default)]
    calendars: BTreeMap<String, CalendarList>,
}

/// One calendar's entries, and the events the content net withheld.
///
/// A fetch saves its entries before its window is stored, and a window may never be stored. So
/// they are kept beside those of the windows known to be stored, with the cursor the fetch
/// proposed. A fetch that starts from that cursor knows the window was stored and takes them as
/// they are. A fetch that starts from another cannot tell: the window may never have been stored,
/// or stored with its cursor left behind, as a fetch given an older window end leaves it. It
/// keeps every entry, each at the later of its two starts, and records again each event the two
/// lists hold at different versions or only the unconfirmed one holds: a spurious
/// `[event cancelled]` record, or a record the store holds already, costs less than a cancelled
/// meeting the tree shows as still on, or a change it never shows.
///
/// A withheld event is never stored, whichever window the fetch that withheld it read, so the
/// events withheld are kept once, as the last fetch's listing found them: a later fetch that
/// lists one at the same `updated` neither judges nor logs it again. A list an earlier build
/// wrote names none.
#[derive(Deserialize, Serialize)]
struct CalendarList {
    #[serde(default)]
    stored: Recorded,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proposed: Option<Proposed>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    withheld: Withheld,
}

/// The entries of the last fetch that saved them, and the cursor it proposed.
#[derive(Deserialize, Serialize)]
struct Proposed {
    cursor: String,
    recorded: Recorded,
}

impl CalendarList {
    /// The entries of the windows that may have been stored, as a fetch from `cursor` finds them.
    fn stored_as_of(&self, cursor: Option<&str>) -> Recorded {
        let Some(proposed) = &self.proposed else {
            return self.stored.clone();
        };
        if Some(proposed.cursor.as_str()) == cursor {
            return proposed.recorded.clone();
        }
        let mut stored = self.stored.clone();
        for (id, entry) in &proposed.recorded {
            match stored.get_mut(id) {
                Some(held) => {
                    held.start = held.start.max(entry.start);
                    if held.version != entry.version {
                        held.version = Version::Unsure;
                    }
                }
                None => {
                    stored.insert(
                        id.clone(),
                        Entry {
                            start: entry.start,
                            version: Version::Unsure,
                        },
                    );
                }
            }
        }
        stored
    }
}

impl Emitted {
    /// Reads the list. One this build cannot read is dropped with a warning rather than failing
    /// the fetch: each calendar then does without it, as one with a cursor and no list does.
    /// The reader's words, which can quote the list's calendars and events, only the job log
    /// carries.
    fn load(dir: &Path) -> (Self, Option<Warning>) {
        let path = dir.join(EMITTED_FILE);
        let unread = |error: &dyn std::fmt::Display| {
            let said = |why: &str| {
                format!(
                    "{} cannot be read{why}; a removal of an event stored before this fetch is not recorded, and every event it lists is recorded again",
                    path.display()
                )
            };
            Warning::new(said("")).with_detail(said(&format!(" ({error})")))
        };
        match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(list) => (list, None),
                Err(error) => (Self::default(), Some(unread(&error))),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => (Self::default(), None),
            Err(error) => (Self::default(), Some(unread(&error))),
        }
    }

    /// Saves `calendar`'s entries, and every other calendar's as the file has them now.
    fn save(dir: &Path, calendar: &str, list: CalendarList) -> Result<()> {
        let (mut emitted, _) = Self::load(dir);
        emitted.calendars.insert(calendar.to_owned(), list);
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let bytes = serde_json::to_vec_pretty(&emitted)
            .context("serializing the recorded Calendar events")?;
        write_private(&dir.join(EMITTED_FILE), &bytes)
    }
}

/// One calendar's records, warnings, and the cursor that follows them, whether its listing
/// stopped short of the window end, the events it has recorded since, and the events the content
/// net withheld as the listing names them.
#[derive(Default)]
struct Collected {
    records: Vec<Record>,
    warnings: Vec<String>,
    cursor: String,
    stopped: bool,
    recorded: Recorded,
    withheld: Withheld,
}

/// The start before which a recorded event is forgotten: [`HORIZON`] before the window end, so
/// the list does not grow for decades. The removal of an event that old is not recorded.
fn forget_before(request: &FetchRequest) -> DateTime<Utc> {
    request.window_end.trunc_subsecs(0) - HORIZON
}

fn fetch_with_api<C: CalendarApi + ?Sized>(
    request: &FetchRequest,
    config: &CalendarConfig,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let exclusion = Exclusion::new(&request.exclude)?;
    let (emitted, warning) = Emitted::load(&request.state_dir);
    if let Some(warning) = warning {
        sink(warning.into_message(None))?;
    }
    for calendar in planned(request, config)? {
        let cursor = request.cursors.get(calendar).map(String::as_str);
        let list = emitted.calendars.get(calendar);
        let held = list.map(|list| {
            let mut stored = list.stored_as_of(cursor);
            stored.retain(|_, entry| entry.start >= forget_before(request));
            stored
        });
        let missing = (held.is_none() && cursor.is_some()).then(|| {
            format!(
                "Calendar {calendar} has no list of the events it stored ({EMITTED_FILE}), as an earlier build kept none; a removal of an event stored before this fetch is not recorded, and every event it lists is recorded again"
            )
        });
        let withheld = list.map(|list| &list.withheld);
        // The list is saved before any record is sent: a record stored without its entry would
        // leave its removal unrecorded, so a save that fails stores nothing and leaves the
        // cursor, and the next fetch reads the same events again.
        let collected = collect_calendar(
            request,
            calendar,
            api,
            held.as_ref(),
            withheld,
            &config.net,
            &exclusion,
        )
        .and_then(|mut collected| {
            let mut recorded = std::mem::take(&mut collected.recorded);
            recorded.retain(|_, entry| entry.start >= forget_before(request));
            let list = CalendarList {
                stored: held.unwrap_or_default(),
                proposed: Some(Proposed {
                    cursor: collected.cursor.clone(),
                    recorded,
                }),
                withheld: std::mem::take(&mut collected.withheld),
            };
            Emitted::save(&request.state_dir, calendar, list)?;
            if let Some(missing) = missing {
                collected.warnings.insert(0, missing);
            }
            Ok(collected)
        });
        let stopped = collected.as_ref().is_ok_and(|collected| collected.stopped);
        let collected =
            collected.map(|collected| (collected.warnings, collected.records, collected.cursor));
        super::emit_stream_with_stop(calendar, collected, stopped, sink)?;
    }
    Ok(())
}

/// What one fetch lists of a calendar.
struct Span {
    /// The time the calendar is stored through: its cursor's, or the backfill window's start.
    through: DateTime<Utc>,
    /// Where the span whose events the fetch records ends: the horizon, [`HORIZON`] past the
    /// window end to the second, or the end of a slice.
    end: DateTime<Utc>,
    /// Whether the fetch lists one slice of a calendar more than [`super::MAX_SLICE_DAYS`] behind
    /// its window end, and stops at the slice's end.
    sliced: bool,
}

impl Span {
    /// The span a fetch of `calendar` lists: from the time its cursor names, or the backfill
    /// window's start when it has none, to the horizon, or one slice of
    /// [`super::MAX_SLICE_DAYS`] when that time is further than that behind the window end.
    ///
    /// The cursor is the bare time, as this source writes it and as a rewind hands it; each form
    /// an earlier build wrote reads as the time it carries ([`cursor_time`]): a sync token with
    /// the time beside it, `<syncToken>@<rfc3339>`, and a rewind's sliced cursor, whose time is
    /// the one listed from. A bare sync token, which a build older still wrote, names no time, and
    /// listing from the backfill window instead would step over every event between; the stream
    /// stops, asking for a rewind.
    fn of(request: &FetchRequest, calendar: &str) -> Result<Self> {
        let through = match request.cursors.get(calendar) {
            None => window_start(None, request.window_end, request.backfill_hours)?,
            Some(cursor) => cursor_time(cursor).ok_or_else(|| {
                anyhow!(
                    "Calendar {calendar}'s cursor is a sync token with no time through which its events are stored, and Google's Calendar MCP server takes no sync token; give it a time to list from with an [[ingest.rewind]] entry in ctx.toml, no later than the end of the window that set its cursor (ctx cursor show)"
                )
            })?,
        };
        let slice = slice_end(through, request.window_end);
        Ok(if slice < request.window_end {
            Self {
                through,
                end: slice,
                sliced: true,
            }
        } else {
            Self {
                through,
                end: request.window_end.trunc_subsecs(0) + HORIZON,
                sliced: false,
            }
        })
    }

    /// The cursor that follows the fetch: the end of its slice, or the window end.
    fn cursor(&self, request: &FetchRequest) -> String {
        let through = if self.sliced {
            self.end
        } else {
            request.window_end
        };
        through.to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    /// The arguments of the listing of `calendar` over this span, with [`LISTING_MARGIN`] on
    /// either side. Its times are written without an offset and read in UTC (`timeZone`), as
    /// Google asks of a time it is given. A time the calendar is stored through that lies past the
    /// horizon, as a fetch given a much older window end finds it, lists from the horizon, since
    /// Google refuses a listing whose start is not before its end.
    fn arguments(&self, calendar: &str) -> Value {
        let unzoned = |time: DateTime<Utc>| time.format("%Y-%m-%dT%H:%M:%S").to_string();
        json!({
            "calendarId": calendar,
            "startTime": unzoned((self.through - LISTING_MARGIN).min(self.end)),
            "endTime": unzoned(self.end + LISTING_MARGIN),
            "timeZone": "UTC",
            "pageSize": PAGE_SIZE,
            "eventType": EVENT_TYPES,
        })
    }
}

/// Reads one calendar: lists its span ([`Span::of`]) and records each event that starts before
/// the span's end and has changed since the list (`held`) last recorded it, or that the list does
/// not hold. An event the list holds that the listing names cancelled, or that starts in the
/// span the listing covers and is no longer named, is recorded as cancelled, at the start the
/// list keeps, and leaves the list.
///
/// An event whose pointer the deployment's patterns name (`exclusion`) is neither rendered nor
/// judged, since the fetch drops its record, and its entry stays as the list holds it: the tree
/// may hold a record of it stored before it was excluded. An event the content net withheld
/// (`withheld`) is off the list, so neither its absence nor its cancellation is recorded, and
/// while Google lists it at the `updated` it was withheld at, it is neither judged nor logged
/// again.
fn collect_calendar<C: CalendarApi + ?Sized>(
    request: &FetchRequest,
    calendar: &str,
    api: &C,
    held: Option<&Recorded>,
    withheld: Option<&Withheld>,
    net: &ContentNet,
    exclusion: &Exclusion,
) -> Result<Collected> {
    let span = Span::of(request, calendar)?;
    let events = api.list_events(span.arguments(calendar))?;
    let scheme = &request.source.scheme;
    let excluded =
        |id: &str| !exclusion.is_empty() && exclusion.matches(&format!("{scheme}:{calendar}/{id}"));
    let withheld_at = |id: &str| withheld.and_then(|withheld| withheld.get(id));
    let mut recorded = held.cloned().unwrap_or_default();
    recorded.retain(|id, _| withheld_at(id).is_none() || excluded(id));
    let mut collected = Collected {
        recorded,
        cursor: span.cursor(request),
        stopped: span.sliced,
        ..Collected::default()
    };
    let record = |event: &Value, start: DateTime<Utc>| {
        record_from_event(event, start, calendar, scheme, request.window_end)
    };
    let cancelled = |event: &Value, start: DateTime<Utc>| {
        record(event, start).map(|mut record| {
            CANCELLED.clone_into(&mut record.text);
            record
        })
    };
    let mut named = BTreeSet::new();
    for event in &events {
        let id = required_event_string(event, "id")?;
        named.insert(id);
        if excluded(id) {
            continue;
        }
        let listed = collected.recorded.get(id).cloned();
        if is_cancelled(event) {
            if let Some(listed) = listed {
                collected.keep(net, cancelled(event, listed.start)?, event, None);
            }
            continue;
        }
        if let Some(updated) =
            updated(event).filter(|updated| withheld_at(id).is_some_and(|at| at == updated))
        {
            collected.withheld.insert(id.to_owned(), updated.to_owned());
            continue;
        }
        let start = event_start(event)?;
        // An event past the span's end is left as the list has it, so once a later fetch's span
        // reaches it, it is recorded at its start if it changed.
        if start >= span.end {
            continue;
        }
        let version = version_of(event);
        if changed(listed.as_ref(), event, span.through) {
            let entry = Entry { start, version };
            collected.keep(net, record(event, start)?, event, Some(entry));
        } else if let Some(entry) = collected.recorded.get_mut(id) {
            entry.version = version;
        }
    }
    // Google names an event in a listing by time for as long as it starts in the span, so an
    // entry there the listing does not name was deleted, or moved out of the span.
    let gone: Vec<(String, DateTime<Utc>)> = collected
        .recorded
        .iter()
        .filter(|(id, entry)| {
            (span.through..span.end).contains(&entry.start)
                && !named.contains(id.as_str())
                && !excluded(id)
        })
        .map(|(id, entry)| (id.clone(), entry.start))
        .collect();
    for (id, start) in gone {
        // A deleted event as the Calendar API's sync listing named one: its id and status alone.
        let event = json!({"id": id, "status": "cancelled"});
        collected.keep(net, cancelled(&event, start)?, &event, None);
    }
    Ok(collected)
}

/// Whether a listing records `event` again, the list holding `listed` of it: the list holds none,
/// or holds another version, or one whose version it does not know and the event's `updated` is
/// after `through`, through which an earlier build recorded every change, or cannot be read; or
/// one a window that may never have been stored recorded.
fn changed(listed: Option<&Entry>, event: &Value, through: DateTime<Utc>) -> bool {
    let Some(listed) = listed else {
        return true;
    };
    let updated = updated(event);
    match &listed.version {
        Version::Updated(was) => updated != Some(was.as_str()),
        Version::Unknown => updated.is_some_and(|updated| {
            DateTime::parse_from_rfc3339(updated).map_or(true, |updated| updated > through)
        }),
        Version::Unsure => true,
    }
}

/// Google's `updated` of `event`: the time of its last change, as Google writes it.
fn updated(event: &Value) -> Option<&str> {
    event
        .get("updated")
        .and_then(Value::as_str)
        .filter(|updated| !updated.is_empty())
}

/// The version of `event` the list keeps for it.
fn version_of(event: &Value) -> Version {
    updated(event).map_or(Version::Unknown, |updated| {
        Version::Updated(updated.to_owned())
    })
}

impl Collected {
    /// Adds `record` of `event`, and lists the event as `listed`, or takes it off the list when
    /// `listed` is none, as a cancellation does; unless the content net withholds it: an excluded
    /// address organizes, created or attends it, or the record names a key. Then the record is
    /// dropped, the drop is logged by its pointer ([`content_net::withheld`]), and the event is
    /// taken off the list, though a stored window listed it before, so nothing more of it is
    /// recorded, its later removal included, while it is about a private project. A version of
    /// the event (`listed`) that Google names by its `updated` is kept among the withheld, so a
    /// later fetch that lists it unchanged neither judges nor logs it again.
    fn keep(&mut self, net: &ContentNet, record: Record, event: &Value, listed: Option<Entry>) {
        let taken_part_in = ["organizer", "creator"]
            .iter()
            .filter_map(|role| event.get(role))
            .chain(
                event
                    .get("attendees")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            )
            .filter_map(|person| person.get("email").and_then(Value::as_str))
            .any(|address| net.names_address(address));
        let hit = if taken_part_in {
            Some(Hit::Address)
        } else {
            net.hit_in_record(&record)
        };
        let id = event_id(event).map(str::to_owned);
        if let Some(hit) = hit {
            content_net::withheld(&hit, &record.pointer);
            if let Some(id) = id {
                self.recorded.remove(&id);
                if let Some(Entry {
                    version: Version::Updated(updated),
                    ..
                }) = listed
                {
                    self.withheld.insert(id, updated);
                }
            }
            return;
        }
        self.records.push(record);
        if let Some(id) = id {
            match listed {
                Some(entry) => self.recorded.insert(id, entry),
                None => self.recorded.remove(&id),
            };
        }
    }
}

fn is_cancelled(event: &Value) -> bool {
    event.get("status").and_then(Value::as_str) == Some("cancelled")
}

fn event_id(event: &Value) -> Option<&str> {
    event.get("id").and_then(Value::as_str)
}

/// Builds one record whose timestamp is the event's `start`.
///
/// An event that starts after the window ends is a context record: the window must not carry a
/// record after its end, and an upcoming meeting is still worth citing.
fn record_from_event(
    event: &Value,
    start: DateTime<Utc>,
    calendar: &str,
    scheme: &str,
    window_end: DateTime<Utc>,
) -> Result<Record> {
    let id = required_event_string(event, "id")?;
    let title = event
        .get("summary")
        .and_then(Value::as_str)
        .filter(|summary| !summary.is_empty())
        .map(str::to_owned);
    let organizer = event.get("organizer");
    let author = organizer.and_then(attendee_name);
    let author_id = organizer
        .and_then(|organizer| organizer.get("email"))
        .and_then(Value::as_str)
        .filter(|email| !email.is_empty())
        .map(str::to_owned);
    Ok(Record {
        pointer: format!("{scheme}:{calendar}/{id}"),
        stream: calendar.to_owned(),
        ts: start,
        label: Some(calendar.to_owned()),
        author,
        author_id,
        thread: None,
        title,
        url: event
            .get("htmlLink")
            .and_then(Value::as_str)
            .map(str::to_owned),
        text: render_event(event, start),
        aliases: vec![id.to_owned()],
        context: start > window_end,
        raw: event.clone(),
    })
}

/// Renders an event as its times, place, attendees, and description.
fn render_event(event: &Value, start: DateTime<Utc>) -> String {
    let mut lines = vec![match event_end(event) {
        Some(end) => format!(
            "When: {} to {end}",
            start.to_rfc3339_opts(SecondsFormat::Secs, true)
        ),
        None => format!("When: {}", start.to_rfc3339_opts(SecondsFormat::Secs, true)),
    }];
    if let Some(location) = event
        .get("location")
        .and_then(Value::as_str)
        .filter(|location| !location.is_empty())
    {
        lines.push(format!("Where: {location}"));
    }
    let attendees = event
        .get("attendees")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |attendees| {
            attendees.iter().map(render_attendee).collect()
        });
    if !attendees.is_empty() {
        lines.push(format!("Attendees: {}", attendees.join(", ")));
    }
    if let Some(description) = event
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.is_empty())
    {
        lines.push(String::new());
        lines.push(description.to_owned());
    }
    lines.join("\n")
}

/// One attendee as `Name <email> (response)`, with whatever parts the event carries.
fn render_attendee(attendee: &Value) -> String {
    let email = attendee.get("email").and_then(Value::as_str);
    let name = attendee
        .get("displayName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let response = attendee
        .get("responseStatus")
        .and_then(Value::as_str)
        .filter(|response| !response.is_empty());
    let mut rendered = match (name, email) {
        (Some(name), Some(email)) => format!("{name} <{email}>"),
        (Some(name), None) => name.to_owned(),
        (None, Some(email)) => email.to_owned(),
        (None, None) => "(unnamed)".to_owned(),
    };
    if let Some(response) = response {
        let _ = write!(rendered, " ({response})");
    }
    rendered
}

/// A person's display name, or their address when they have no name.
fn attendee_name(person: &Value) -> Option<String> {
    person
        .get("displayName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            person
                .get("email")
                .and_then(Value::as_str)
                .filter(|email| !email.is_empty())
        })
        .map(str::to_owned)
}

fn required_event_string<'a>(event: &'a Value, field: &str) -> Result<&'a str> {
    event
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("Calendar event is missing {field}"))
}

/// The start of an event: its time, or midnight UTC for an all-day event.
fn event_start(event: &Value) -> Result<DateTime<Utc>> {
    let start = event
        .get("start")
        .ok_or_else(|| anyhow!("Calendar event is missing start"))?;
    event_time(start, "start")
}

/// The time `field` of an event gives, such as its `start`: its time, or midnight UTC for a date.
fn event_time(time: &Value, field: &str) -> Result<DateTime<Utc>> {
    if let Some(value) = time.get("dateTime").and_then(Value::as_str) {
        return DateTime::parse_from_rfc3339(value)
            .map(|timestamp| timestamp.with_timezone(&Utc))
            .with_context(|| format!("parsing Calendar event {field} {value:?}"));
    }
    let value = time
        .get("date")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Calendar event {field} has neither dateTime nor date"))?;
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .with_context(|| format!("parsing Calendar event {field} date {value:?}"))?;
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow!("Calendar event {field} date {value:?} has no midnight"))?;
    Ok(Utc.from_utc_datetime(&midnight))
}

/// The end of an event, in UTC when it is a time and as written when it is a date.
fn event_end(event: &Value) -> Option<String> {
    let end = event.get("end")?;
    if let Some(value) = end.get("dateTime").and_then(Value::as_str) {
        return Some(DateTime::parse_from_rfc3339(value).map_or_else(
            |_| value.to_owned(),
            |timestamp| {
                timestamp
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Secs, true)
            },
        ));
    }
    end.get("date").and_then(Value::as_str).map(str::to_owned)
}

#[cfg(test)]
mod tests;
