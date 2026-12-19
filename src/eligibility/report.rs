//! `ctx eligible`: what the eligibility rule keeps and drops in stored windows.
//!
//! A window's messages are the set `ctx pending` draws its pages from: the new messages of the
//! window's `delta.json`, in the order pending cuts pages from (`ts`, then pointer). Each is
//! judged with the configuration pending uses: a message the read-time exclusion names is
//! dropped as `excluded`, and any other gets the rule's verdict on its record. So the kept rows
//! of a window are exactly what pending lists of it, and a row's `ts` places it against a
//! page's boundary as pending places it.

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::io::Write;

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{AuthorKind, Decision, Eligibility, Reason, Verdict};
use crate::config::DataDir;
use crate::context::Context;
use crate::delta;
use crate::exclude::Exclusion;
use crate::output::printable;
use crate::record::Record;
use crate::windows::{self, Window, WindowId};

/// What a report reads of a tree: the rule and the read-time exclusion its `ctx.toml`
/// configures, and the data directory whose windows it judges. No record of the tree is among
/// them, so a server takes them while it holds the tree and reads the windows, which can take
/// minutes, with the tree given back.
pub struct Inputs {
    eligibility: Eligibility,
    exclusion: Exclusion,
    data: DataDir,
}

impl Inputs {
    /// What a report reads of `context`.
    ///
    /// # Errors
    ///
    /// Returns an error when the rule's configuration is refused or the data directory cannot
    /// be resolved.
    pub fn of(context: &Context) -> Result<Self> {
        Ok(Self {
            eligibility: Eligibility::configured(&context.config)?,
            exclusion: Exclusion::configured(&context.config)?,
            data: DataDir::new(context.data()?.root().to_path_buf()),
        })
    }
}

/// The windows from one id through another, both included; neither id need name a window.
#[derive(Debug)]
pub struct Range {
    pub from: WindowId,
    /// The last id, or none for every window after `from`.
    pub until: Option<WindowId>,
}

impl Range {
    /// The completed windows of `data` in the range, oldest first.
    ///
    /// # Errors
    ///
    /// Returns an error when the windows cannot be read.
    pub fn windows(&self, data: &DataDir) -> Result<Vec<Window>> {
        Ok(windows::after(&data.windows(), None)?
            .into_iter()
            .filter(|window| {
                window.id >= self.from
                    && self.until.as_ref().is_none_or(|until| window.id <= *until)
            })
            .collect())
    }
}

/// The windows a report covers.
#[derive(Debug)]
pub enum Selection {
    /// One window, `newest` or an id, listed message by message: every message, or only those
    /// with the decision `only` names.
    Window { id: String, only: Option<Decision> },
    /// Every window in the range, counted.
    Range(Range),
}

/// What the rule keeps and drops in the selected windows.
#[derive(Debug, Serialize)]
pub struct Report {
    pub windows: Vec<WindowReport>,
}

/// One window's counts, and with `--window` its rows.
#[derive(Debug, Serialize)]
pub struct WindowReport {
    pub window: String,
    pub kept: usize,
    pub dropped: usize,
    pub unknown: usize,
    pub by_reason: BTreeMap<Reason, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<MessageReport>>,
}

/// One new message of a window, with the verdict on it.
#[derive(Clone, Debug, Serialize)]
pub struct MessageReport {
    pub pointer: String,
    /// The delta message's own time, which pending orders and cuts pages by.
    pub ts: DateTime<Utc>,
    /// The decision `reason` makes.
    pub verdict: Decision,
    pub reason: Reason,
    pub author: Option<String>,
    pub author_kind: AuthorKind,
    pub label: Option<String>,
}

/// The record that stands for each message of `window`, by pointer, read once for every reader
/// of its rows: its newest own record, or its newest context record when it has none, the
/// record the delta lists and the rule judges when `ctx pending` asks it
/// ([`windows::standing`]).
///
/// # Errors
///
/// Returns an error when the window's records cannot be read.
pub fn window_records(window: &Window) -> Result<BTreeMap<String, Record>> {
    let mut records = BTreeMap::new();
    for sourced in window.records()? {
        let record = sourced.record;
        match records.entry(record.pointer.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(record);
            }
            Entry::Occupied(mut slot) => {
                if windows::supersedes(&record, slot.get()) {
                    slot.insert(record);
                }
            }
        }
    }
    Ok(records)
}

/// Each new message of `window`, oldest first, with the verdict `exclusion`, the tree's
/// read-time exclusion, and `eligibility` give it, judged by the window's `records`.
///
/// # Errors
///
/// Returns an error when the window has no delta, or its delta cannot be read.
pub fn rows(
    window: &Window,
    eligibility: &Eligibility,
    exclusion: &Exclusion,
    records: &BTreeMap<String, Record>,
) -> Result<Vec<MessageReport>> {
    let mut messages =
        delta::read_required(window, &Exclusion::default(), &Eligibility::off())?.new_messages;
    delta::oldest_first(&mut messages);
    Ok(messages
        .into_iter()
        .map(|message| {
            let record = records.get(&message.pointer);
            let judged = match record.filter(|record| !record.context) {
                Some(record) => eligibility.verdict(record),
                None => Verdict::new(Reason::MissingRecord, AuthorKind::Unknown),
            };
            let verdict =
                if judged.decision() != Decision::Unknown && exclusion.matches(&message.pointer) {
                    Verdict::new(Reason::Excluded, judged.author_kind)
                } else {
                    judged
                };
            MessageReport {
                ts: message.ts,
                verdict: verdict.decision(),
                reason: verdict.reason,
                author: record
                    .and_then(|record| record.author.clone())
                    .or(message.author),
                author_kind: verdict.author_kind,
                label: record
                    .and_then(|record| record.label.clone())
                    .or(message.label),
                pointer: message.pointer,
            }
        })
        .collect())
}

/// The report `selection` asks for, from what it reads of a tree.
///
/// Before each window of a range it asks `gave_up` whether its caller has stopped waiting, and
/// stops if so: a range can cover every window of a share, which takes minutes to read.
///
/// # Errors
///
/// Returns an error when a named window does not exist, a selected window cannot be read, or
/// `gave_up` says the caller stopped waiting.
pub fn report(
    inputs: &Inputs,
    selection: &Selection,
    gave_up: &dyn Fn() -> bool,
) -> Result<Report> {
    let Inputs {
        eligibility,
        exclusion,
        data,
    } = inputs;
    let judged = |window: &Window| rows(window, eligibility, exclusion, &window_records(window)?);
    let windows = match selection {
        Selection::Window { id, only } => {
            let window = Window::open(windows::resolve_arg(id, &data.windows())?)?;
            let rows = judged(&window)?;
            let mut counted = counts(&window, &rows);
            counted.messages = Some(
                rows.into_iter()
                    .filter(|row| only.is_none_or(|only| row.verdict == only))
                    .collect(),
            );
            vec![counted]
        }
        Selection::Range(range) => range
            .windows(data)?
            .iter()
            .map(|window| {
                if gave_up() {
                    bail!("the caller stopped waiting for this report");
                }
                Ok(counts(window, &judged(window)?))
            })
            .collect::<Result<_>>()?,
    };
    Ok(Report { windows })
}

fn counts(window: &Window, rows: &[MessageReport]) -> WindowReport {
    let (mut kept, mut dropped, mut unknown) = (0, 0, 0);
    let mut by_reason = BTreeMap::new();
    for row in rows {
        match row.verdict {
            Decision::Kept => kept += 1,
            Decision::Dropped => dropped += 1,
            Decision::Unknown => unknown += 1,
        }
        *by_reason.entry(row.reason).or_insert(0) += 1;
    }
    WindowReport {
        window: window.id.to_string(),
        kept,
        dropped,
        unknown,
        by_reason,
        messages: None,
    }
}

/// One line for each window, `<window> kept <k> dropped <d> (<reason> <n>, …)`, then one for
/// each row it lists: `<verdict> <reason> <author kind> <author> <pointer>`.
///
/// # Errors
///
/// Returns an error when `out` refuses a line.
pub fn print(report: &Report, out: &mut dyn Write) -> std::io::Result<()> {
    for window in &report.windows {
        let reasons: Vec<String> = window
            .by_reason
            .iter()
            .map(|(reason, count)| format!("{} {count}", reason.name()))
            .collect();
        writeln!(
            out,
            "{} kept {} dropped {} unknown {} ({})",
            window.window,
            window.kept,
            window.dropped,
            window.unknown,
            reasons.join(", ")
        )?;
        for row in window.messages.iter().flatten() {
            writeln!(
                out,
                "{} {} {} {} {}",
                row.verdict.name(),
                row.reason.name(),
                row.author_kind.name(),
                printable(row.author.as_deref().unwrap_or("unknown")),
                printable(&row.pointer)
            )?;
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct RowLine<'a> {
    window: &'a str,
    pointer: &'a str,
    verdict: Decision,
    reason: Reason,
    author: Option<&'a str>,
    author_kind: AuthorKind,
    label: Option<&'a str>,
}

/// Writes `rows` of `window` as JSON Lines: `{window, pointer, verdict, reason, author,
/// author_kind, label}`. Authors stay in this file and never reach a check's report.
///
/// # Errors
///
/// Returns an error when a row cannot be written.
pub fn write_rows(out: &mut dyn Write, window: &str, rows: &[MessageReport]) -> Result<()> {
    for row in rows {
        serde_json::to_writer(
            &mut *out,
            &RowLine {
                window,
                pointer: &row.pointer,
                verdict: row.verdict,
                reason: row.reason,
                author: row.author.as_deref(),
                author_kind: row.author_kind,
                label: row.label.as_deref(),
            },
        )?;
        writeln!(out)?;
    }
    Ok(())
}
