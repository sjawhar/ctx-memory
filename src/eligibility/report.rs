//! `ctx eligible`: what the eligibility rule keeps and drops in stored windows.
//!
//! A window's messages are the set `ctx pending` draws its pages from: the new messages of the
//! window's `delta.json`, in the order pending cuts pages from (`ts`, then pointer). Each is
//! judged with the configuration pending uses: a message the read-time exclusion names is
//! dropped as `excluded`, and any other gets the rule's verdict on its record. So the kept rows
//! of a window are exactly what pending lists of it, and a row's `ts` places it against a
//! page's boundary as pending places it.

use std::collections::BTreeMap;
use std::io::Write;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{AuthorKind, Eligibility, Reason, Verdict};
use crate::context::Context;
use crate::delta;
use crate::exclude::Exclusion;
use crate::output::printable;
use crate::record::Record;
use crate::windows::{self, Window, WindowId};

/// Which rows a report lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Only {
    Kept,
    Dropped,
}

/// The windows a report covers: one window, listed message by message, or every window from
/// one id through another, counted.
#[derive(Debug)]
pub struct Selection {
    pub window: Option<String>,
    pub from: Option<WindowId>,
    pub until: Option<WindowId>,
    pub only: Option<Only>,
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
    pub verdict: &'static str,
    pub reason: Reason,
    pub author: Option<String>,
    pub author_kind: AuthorKind,
    pub label: Option<String>,
}

/// Each new message of `window`, oldest first, with the verdict the tree's exclusion and
/// `eligibility` give it.
///
/// # Errors
///
/// Returns an error when the window has no delta, or its delta or records cannot be read.
pub fn rows(
    context: &Context,
    window: &Window,
    eligibility: &Eligibility,
) -> Result<Vec<MessageReport>> {
    let mut messages = delta::read(window, &Exclusion::default(), &Eligibility::off())?
        .with_context(|| {
            format!(
                "window {} has no delta; `ctx delta --window {} --write` computes one where the fetch lease can be taken",
                window.id, window.id
            )
        })?
        .new_messages;
    delta::oldest_first(&mut messages);
    let exclusion = Exclusion::configured(&context.config)?;
    let records: BTreeMap<String, Record> = window
        .records()?
        .into_iter()
        .map(|sourced| (sourced.record.pointer.clone(), sourced.record))
        .collect();
    Ok(messages
        .into_iter()
        .map(|message| {
            let record = records.get(&message.pointer);
            let judged = record.filter(|record| !record.context).map_or(
                Verdict {
                    kept: true,
                    reason: Reason::NotRuled,
                    author_kind: AuthorKind::Unknown,
                },
                |record| eligibility.verdict(record),
            );
            let verdict = if exclusion.matches(&message.pointer) {
                Verdict {
                    kept: false,
                    reason: Reason::Excluded,
                    author_kind: judged.author_kind,
                }
            } else {
                judged
            };
            MessageReport {
                ts: message.ts,
                verdict: if verdict.kept { "kept" } else { "dropped" },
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

/// The report `selection` asks for, under the tree's own rule.
///
/// # Errors
///
/// Returns an error when the rule's configuration is refused, a named window does not exist,
/// or a selected window cannot be read.
pub fn report(context: &Context, selection: &Selection) -> Result<Report> {
    let eligibility = Eligibility::configured(&context.config)?;
    let data = context.data()?;
    let selected = match &selection.window {
        Some(window) => vec![Window::open(windows::resolve_arg(
            window,
            &data.windows(),
        )?)?],
        None => windows::after(&data.windows(), None)?
            .into_iter()
            .filter(|window| {
                selection
                    .from
                    .as_ref()
                    .is_none_or(|from| window.id >= *from)
                    && selection
                        .until
                        .as_ref()
                        .is_none_or(|until| window.id <= *until)
            })
            .collect(),
    };
    let windows = selected
        .iter()
        .map(|window| {
            let rows = rows(context, window, &eligibility)?;
            let kept = rows.iter().filter(|row| row.verdict == "kept").count();
            let dropped = rows.len() - kept;
            let mut by_reason = BTreeMap::new();
            for row in &rows {
                *by_reason.entry(row.reason).or_insert(0) += 1;
            }
            let messages = selection.window.is_some().then(|| {
                rows.into_iter()
                    .filter(|row| {
                        selection
                            .only
                            .is_none_or(|only| (only == Only::Kept) == (row.verdict == "kept"))
                    })
                    .collect()
            });
            Ok(WindowReport {
                window: window.id.to_string(),
                kept,
                dropped,
                by_reason,
                messages,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Report { windows })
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
            "{} kept {} dropped {} ({})",
            window.window,
            window.kept,
            window.dropped,
            reasons.join(", ")
        )?;
        for row in window.messages.iter().flatten() {
            writeln!(
                out,
                "{} {} {} {} {}",
                row.verdict,
                row.reason.name(),
                row.author_kind.name(),
                printable(row.author.as_deref().unwrap_or("unknown")),
                printable(&row.pointer)
            )?;
        }
    }
    Ok(())
}

/// One row as a rows file holds it, with its window.
#[derive(Serialize)]
struct RowLine<'a> {
    window: &'a str,
    pointer: &'a str,
    verdict: &'a str,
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
