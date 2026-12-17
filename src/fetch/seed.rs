//! Seeding the GitHub source's watch list before a fetch reads it: from the windows after the
//! marker (`--watch-waiting`), from a file of items (`--watch-items`), or from the open review
//! requests of one repository (`--seed-open-requests`). No seed puts on a list an item the
//! deployment's pointer patterns exclude, the tree's `[ingest] exclude` and `CTX_EXCLUDE`, as
//! the fetch stores none ([`crate::exclude`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{bail, Context as _, Result};

use crate::config::{DataDir, SourceConfig};
use crate::context::Context;
use crate::eligibility::PersonRule;
use crate::exclude::Exclusion;
use crate::source::github::{github_item, record_item, seed_watch, Event, OpenRequests, Unread};
use crate::source::FetchRun;
use crate::windows;

use super::FetchOptions;

/// The items of each repository stream, `github:<owner>/<repo>`, by number.
type Items = BTreeMap<String, BTreeSet<u64>>;

/// Seeds the watch lists as `options` asks, before the sources run: from the windows after the
/// marker (`--watch-waiting`), then from a file of items (`--watch-items`), then from one
/// repository's open review requests (`--seed-open-requests`), saying on standard error how
/// many items each seed added.
///
/// # Errors
///
/// Returns an error when a seed asked for fails, as [`from_waiting`], [`from_file`] and
/// [`from_open_requests`] say.
pub(super) fn requested(
    context: &Context,
    data: &DataDir,
    options: &FetchOptions,
    run: &mut FetchRun,
    exclusion: &Exclusion,
) -> Result<()> {
    if options.watch_waiting {
        let (items, windows) = from_waiting(context, data, exclusion)?;
        eprintln!("ctx fetch: watch: seeded {items} item(s) from {windows} window(s)");
    }
    if let Some(file) = &options.watch_items {
        let items = from_file(context, data, file, exclusion)?;
        eprintln!(
            "ctx fetch: watch: seeded {items} item(s) from {}",
            file.display()
        );
    }
    if let Some(repository) = &options.seed_open_requests {
        let items = from_open_requests(context, data, repository, run, exclusion)?;
        if run.github_stopped() {
            eprintln!("ctx fetch: watch: seed of {repository} stopped by the rate limit; it was not completed");
        } else {
            eprintln!("ctx fetch: watch: seeded {items} open review request(s) of {repository}");
        }
    }
    Ok(())
}

/// Adds the open pull requests of `repository`, `owner/name`, whose pending review requests
/// name the person, to the watch list of every GitHub source that names a `person_login`, read
/// as that source reads the repository ([`open_requests`]), so the fetch's fact reads decide
/// each, however long ago it last changed; returns how many items were new to a list. A
/// repository whose requests GitHub does not show warns, adds nothing, and logs its facts
/// unread (`{"event":"facts-unread", …}`), and the fetch goes on.
///
/// # Errors
///
/// Returns an error when no GitHub source names a `person_login`, a source does not read the
/// repository, GitHub fails a read, or a watch list cannot be read or written.
fn from_open_requests(
    context: &Context,
    data: &DataDir,
    repository: &str,
    run: &mut FetchRun,
    exclusion: &Exclusion,
) -> Result<usize> {
    let ruled = ruled_sources(context, "--seed-open-requests")?;
    let mut added = 0;
    for spec in ruled {
        let found = run
            .open_requests(&crate::source::config_json(spec)?, repository)
            .with_context(|| format!("source {}", spec.id))?;
        match found {
            OpenRequests::Found { stream, numbers } => {
                added += seed_watch(
                    &data.source_state(&spec.id),
                    &kept(spec, exclusion, &BTreeMap::from([(stream, numbers)]))?,
                )
                .inspect_err(log_unread)?;
            }
            OpenRequests::Unread { gap, warning } => {
                eprintln!("ctx fetch: watch: warning: source {}: {warning}", spec.id);
                eprintln!("{}", Event::FactsUnread(gap).line());
            }
        }
    }
    Ok(added)
}

/// Adds each issue and pull request the windows after the marker name to the watch list of
/// every GitHub source that names a `person_login`, so its fact reads bring back the review
/// requests and assignments those windows were fetched without; returns how many items were
/// new to a list, and how many windows were read.
///
/// # Errors
///
/// Returns an error when no GitHub source names a `person_login`, or the marker, a window or a
/// watch list cannot be read or written.
fn from_waiting(
    context: &Context,
    data: &DataDir,
    exclusion: &Exclusion,
) -> Result<(usize, usize)> {
    let ruled = ruled_sources(context, "--watch-waiting")?;
    let (_, held) = crate::marker::held(data)?;
    let waiting = windows::after(&data.windows(), held.as_ref())?;
    let mut items = Items::new();
    for window in &waiting {
        for sourced in window.records()? {
            if let Some((stream, number)) = record_item(&sourced.record) {
                items.entry(stream).or_default().insert(number);
            }
        }
    }
    Ok((seed(data, &ruled, &items, exclusion)?, waiting.len()))
}

/// Adds the issues and pull requests `file` names, one `github:<owner>/<repo>#<number>` a
/// line, blank lines left out, to the watch list of every GitHub source that names a
/// `person_login`; returns how many items were new to a list.
///
/// # Errors
///
/// Returns an error when no GitHub source names a `person_login`, a line names no item, or
/// the file or a watch list cannot be read or written.
fn from_file(
    context: &Context,
    data: &DataDir,
    file: &Path,
    exclusion: &Exclusion,
) -> Result<usize> {
    let ruled = ruled_sources(context, "--watch-items")?;
    let text = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let mut items = Items::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (stream, number) = github_item(line)
            .filter(|(stream, number)| *line == format!("{stream}#{number}"))
            .with_context(|| {
                format!(
                    "{}: {line} is not github:<owner>/<repo>#<number>",
                    file.display()
                )
            })?;
        items.entry(stream).or_default().insert(number);
    }
    seed(data, &ruled, &items, exclusion)
}

/// The GitHub sources the eligibility rule reads, by the rule's own reading of their settings:
/// a `person_login` it refuses, such as an empty one, refuses the seed too. `flag` names the
/// seed in the refusal when there is none.
fn ruled_sources<'a>(context: &'a Context, flag: &str) -> Result<Vec<&'a SourceConfig>> {
    let mut ruled = Vec::new();
    for spec in &context.config.sources {
        if let Some(rule) = PersonRule::of(spec)? {
            rule.people()
                .with_context(|| format!("source {}", spec.id))?;
            ruled.push(spec);
        }
    }
    if ruled.is_empty() {
        bail!("{flag} needs a github source with person_login");
    }
    Ok(ruled)
}

/// Adds `items` to the watch list of each of `ruled`, but those `exclusion` names; returns how
/// many were new to a list.
fn seed(
    data: &DataDir,
    ruled: &[&SourceConfig],
    items: &Items,
    exclusion: &Exclusion,
) -> Result<usize> {
    let mut added = 0;
    for spec in ruled {
        added += seed_watch(&data.source_state(&spec.id), &kept(spec, exclusion, items)?)
            .inspect_err(log_unread)?;
    }
    Ok(added)
}

/// `items` but each the fetch would store nothing of: one whose pointer,
/// `<scheme>:<owner>/<repo>#<number>` under `spec`'s pointer scheme, `exclusion` names, with
/// every pointer under it, `…#<number>/…`, where its comments, reviews and facts are. An item
/// whose own pointer alone a pattern names stays: its facts are stored.
fn kept(spec: &SourceConfig, exclusion: &Exclusion, items: &Items) -> Result<Items> {
    let scheme = crate::source::scheme(spec)?;
    Ok(items
        .iter()
        .filter_map(|(stream, numbers)| {
            let repository = stream.strip_prefix("github:").unwrap_or(stream);
            let numbers = numbers
                .iter()
                .copied()
                .filter(|number| {
                    let item = format!("{scheme}:{repository}#{number}");
                    !(exclusion.matches(&item) && exclusion.covers(&format!("{item}/")))
                })
                .collect::<BTreeSet<_>>();
            (!numbers.is_empty()).then(|| (stream.clone(), numbers))
        })
        .collect())
}

/// Logs the facts a failed seed of the watch list leaves unread, as the source logs a set it
/// leaves unread (`{"event":"facts-unread", …}`), beside the error that names it.
fn log_unread(error: &anyhow::Error) {
    if let Some(unread) = error.downcast_ref::<Unread>() {
        eprintln!("{}", Event::FactsUnread(unread.clone()).line());
    }
}
