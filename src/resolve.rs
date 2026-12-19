//! Local record resolution and citation verification.

mod evidence;
mod lookup;
mod provenance;
mod quotes;

use std::collections::BTreeMap;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde::Serialize;

use crate::config::{DataDir, SourceConfig, StateDir};
use crate::context::Context;
use crate::eligibility::Eligibility;
use crate::output::printable;
use crate::pointer::Pointer;
use crate::source;
use crate::source::slack::Mentions;
use crate::store::{Keep, Store};
use crate::tree::{Doc, Tree};

pub(crate) use evidence::{long_enough, quote_holds};
pub use lookup::Reach;
use lookup::{resolve_with_live, Lookup, ResolutionMode};
use provenance::verify_pointers;
use quotes::{quote_claims, refresh_quote_sources, verify_quotes};

/// The outcome for one `ctx resolve` input.
#[derive(Debug, Serialize)]
pub struct Resolved {
    pub input: String,
    pub pointer: Option<String>,
    pub text: Option<String>,
    /// The source identity and timestamp of each message included in `text`, in the same order.
    pub records: Vec<ResolvedRecord>,
    pub error: Option<String>,
    /// The older messages of the thread `--newest` leaves out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omitted_messages: Option<NonZeroUsize>,
    /// The stored messages of the thread the eligibility rule drops, when it keeps none of them.
    /// Such a thread is answered from the store when its source cannot resolve live; a source
    /// that can is asked live first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_messages: Option<NonZeroUsize>,
    /// Why that live read failed. The answer is still the stored thread's, so it is no error of
    /// the answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_error: Option<String>,
    #[serde(skip)]
    pub source_error: bool,
    #[serde(skip)]
    pub missing: bool,
}

/// One source message selected by a resolve, independent of its human-readable rendering.
#[derive(Debug, Serialize)]
pub struct ResolvedRecord {
    pub pointer: String,
    /// UTC with fixed nanosecond precision, so ordered timestamps also sort as strings.
    #[serde(serialize_with = "serialize_source_time")]
    pub ts: chrono::DateTime<chrono::Utc>,
}

fn serialize_source_time<S: serde::Serializer>(
    timestamp: &chrono::DateTime<chrono::Utc>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(&timestamp.format("%Y-%m-%dT%H:%M:%S%.9fZ"))
}

/// A citation whose target or quoted text cannot be verified locally.
#[derive(Debug, Serialize)]
pub struct Broken {
    pub file: String,
    pub line: usize,
    pub pointer: String,
    pub why: String,
}

/// The aggregate outcome from citation verification.
#[derive(Debug, Default, Serialize)]
pub struct Verification {
    pub checked: usize,
    pub broken: Vec<Broken>,
    pub skipped: BTreeMap<String, usize>,
    pub quotes_unchecked: usize,
    /// Quotes the verification could not check, with the reason each one defeated it: the
    /// cited source has never declared whether its records are its own words, it stores
    /// renderings rather than the words themselves, no configured source owns the scheme the
    /// claim names, or a claim at tier 1 or 2 names no resolvable pointer at all. A record
    /// that ranks at tier 1 or 2 with no quote at those tiers checked against its source is
    /// listed here too, as `tier 1` or `tier 2`, and so is a record whose frontmatter does not
    /// parse, whose quotes nothing could read, as `frontmatter`. `cite verify` exits 1 on any of
    /// these, and the single writer refuses them, since it cannot tell whether the quote it is
    /// about to commit should have been checked.
    pub unchecked: Vec<Broken>,
    #[serde(skip)]
    pub source_errors: bool,
    /// Every quote claim read, checked or not: the server's nightly audit reports it. Not part
    /// of `cite verify --json`, whose answer stays as it was.
    #[serde(skip)]
    pub quotes: usize,
}

/// What resolution reads of a tree: its configured sources, its data directory and this copy's
/// state directory, which hold the record index. No record of the tree is among them.
#[derive(Clone, Copy)]
pub struct Reads<'a> {
    sources: &'a [SourceConfig],
    data: &'a DataDir,
    state: &'a StateDir,
}

impl<'a> Reads<'a> {
    /// What resolution reads of `context`.
    ///
    /// # Errors
    ///
    /// Returns an error when the data or the state directory cannot be resolved.
    pub fn of(context: &'a Context) -> Result<Self> {
        Ok(Self {
            sources: &context.config.sources,
            data: context.data()?,
            state: context.state()?,
        })
    }
}

/// [`Reads`], copied, so a server takes them while it holds the tree and asks the sources, each
/// for as long as its timeout allows, with the tree given back.
pub struct Inputs {
    sources: Vec<SourceConfig>,
    data: DataDir,
    state: StateDir,
}

impl Inputs {
    /// What resolution reads of `context`, copied.
    ///
    /// # Errors
    ///
    /// Returns an error when the data or the state directory cannot be resolved.
    pub fn of(context: &Context) -> Result<Self> {
        let reads = Reads::of(context)?;
        Ok(Self {
            sources: reads.sources.to_vec(),
            data: DataDir::new(reads.data.root().to_path_buf()),
            state: StateDir::new(reads.state.root().to_path_buf()),
        })
    }

    /// What the copies hold, as resolution reads it.
    #[must_use]
    pub fn reads(&self) -> Reads<'_> {
        Reads {
            sources: &self.sources,
            data: &self.data,
            state: &self.state,
        }
    }
}

/// Resolves `pointers` from the local store, loaded under `keep`, then through each owning
/// source's `resolve` operation, each as far as `reach` goes, judging threads by `eligibility`.
/// Before each pointer it asks `gave_up` whether its caller stopped waiting, and stops if so:
/// each can wait on its source for as long as the source's timeout allows.
///
/// # Errors
///
/// Returns an error when a configured source cannot run, the local store cannot be opened,
/// updated, or read, or `gave_up` says the caller stopped waiting.
pub fn resolve(
    reads: Reads<'_>,
    keep: &Keep<'_>,
    eligibility: &Eligibility,
    pointers: &[String],
    reach: Reach,
    gave_up: &dyn Fn() -> bool,
) -> Result<Vec<Resolved>> {
    let Reads {
        sources,
        data,
        state,
    } = reads;
    let schemes = source::configured_schemes(sources)?;
    let store = Store::load(data, state, keep)?;
    let mentions = Mentions::new(&store, sources)?;
    let lookup = Lookup {
        sources,
        state,
        store: &store,
        schemes: &schemes,
        mentions: &mentions,
        eligibility,
    };
    pointers
        .iter()
        .map(|input| {
            if gave_up() {
                bail!("the caller stopped waiting for this answer");
            }
            Ok(match schemes.parse(input) {
                Some(pointer) => {
                    let resolved =
                        resolve_with_live(lookup, &pointer, reach, ResolutionMode::Resolve)?;
                    let source_error = resolved.source_error;
                    let missing = matches!(reach, Reach::One)
                        && resolved.text.is_none()
                        && resolved.records.is_empty()
                        && source_error.is_none();
                    let source_failed = source_error.is_some();
                    Resolved {
                        input: input.clone(),
                        pointer: Some(pointer.to_string()),
                        text: resolved.text,
                        records: resolved.records,
                        error: source_error.or_else(|| missing.then(|| "not found".to_owned())),
                        omitted_messages: resolved.omitted_messages,
                        dropped_messages: resolved.dropped_messages,
                        live_error: resolved.live_error,
                        source_error: source_failed,
                        missing,
                    }
                }
                None => Resolved {
                    input: input.clone(),
                    pointer: None,
                    text: None,
                    records: Vec::new(),
                    error: Some("invalid or unregistered pointer".to_owned()),
                    source_error: false,
                    missing: false,
                    omitted_messages: None,
                    dropped_messages: None,
                    live_error: None,
                },
            })
        })
        .collect()
}

/// Verifies source resolution and quote containment for pointers in selected tree documents.
///
/// With no file named, every document of the tree is checked. A named file is checked however
/// the caller writes its path: relative to the working directory or to the tree's root, or
/// absolute. One the caller sent as a draft (`drafts`, by the path the caller named) is checked
/// as that text. A path that names no record of the tree is an error, never `checked 0`: the
/// caller asked for that file to be checked, and nothing was.
///
/// # Errors
///
/// Returns an error when a named file is no record of the tree, the context has no state
/// directory, a requested live source cannot run, or the local store cannot be opened,
/// updated, or read.
pub fn verify(
    context: &Context,
    files: &[PathBuf],
    drafts: &[Doc],
    live: bool,
) -> Result<Verification> {
    verify_documents(context, &named_documents(context, files, drafts)?, live)
}

/// The documents [`verify`] checks for `files`, each copied, so a check of them can run with the
/// tree given back.
///
/// # Errors
///
/// Returns an error when a named file is no record of the tree.
pub fn copied_documents(context: &Context, files: &[PathBuf], drafts: &[Doc]) -> Result<Vec<Doc>> {
    Ok(named_documents(context, files, drafts)?
        .into_iter()
        .map(|document| Doc::from_text(document.rel.clone(), document.raw.clone()))
        .collect())
}

/// The documents a check of `files` reads, in the order they are named, each once: a draft the
/// caller sent for a file stands for it, and no file names every document of the tree.
fn named_documents<'a>(
    context: &'a Context,
    files: &[PathBuf],
    drafts: &'a [Doc],
) -> Result<Vec<&'a Doc>> {
    let mut documents: Vec<&Doc> = Vec::new();
    if files.is_empty() {
        documents.extend(&context.tree.docs);
    }
    for file in files {
        let document = match drafts.iter().find(|draft| draft.rel == *file) {
            Some(draft) => draft,
            None => named_document(&context.tree, file)?,
        };
        if !documents
            .iter()
            .any(|chosen| std::ptr::eq(*chosen, document))
        {
            documents.push(document);
        }
    }
    Ok(documents)
}

/// Verifies source resolution and quote containment in `documents`.
///
/// # Errors
///
/// Returns an error when the context has no state directory, a requested live source cannot
/// run, or the local store cannot be opened, updated, or read.
pub fn verify_documents(context: &Context, documents: &[&Doc], live: bool) -> Result<Verification> {
    verify_documents_under(context, &Keep::of(context)?, documents, live)
}

/// [`verify_documents`] with the index loaded under `keep`, which decides what it holds whole,
/// as a server write's checks load it under the citations of the tree already published.
///
/// # Errors
///
/// Returns an error when the context has no state directory, a requested live source cannot
/// run, or the local store cannot be opened, updated, or read.
pub fn verify_documents_under(
    context: &Context,
    keep: &Keep<'_>,
    documents: &[&Doc],
    live: bool,
) -> Result<Verification> {
    verify_with(Reads::of(context)?, keep, documents, live, &|| false)
}

/// [`verify_documents_under`] from what it reads of a tree. Before each document it asks
/// `gave_up` whether its caller stopped waiting, and stops if so: with `live`, each can wait on
/// its sources for as long as their timeouts allow.
///
/// # Errors
///
/// Returns an error when a requested live source cannot run, the local store cannot be opened,
/// updated, or read, or `gave_up` says the caller stopped waiting.
pub fn verify_with(
    reads: Reads<'_>,
    keep: &Keep<'_>,
    documents: &[&Doc],
    live: bool,
    gave_up: &dyn Fn() -> bool,
) -> Result<Verification> {
    let Reads {
        sources,
        data,
        state,
    } = reads;
    let schemes = source::configured_schemes(sources)?;
    let store = Store::load(data, state, keep)?;
    let mentions = Mentions::new(&store, sources)?;
    let mut verification = Verification::default();
    let eligibility = Eligibility::off();
    let lookup = Lookup {
        sources,
        state,
        store: &store,
        schemes: &schemes,
        mentions: &mentions,
        eligibility: &eligibility,
    };
    for document in documents {
        if gave_up() {
            bail!("the caller stopped waiting for this check");
        }
        verify_document(lookup, document, live, &mut verification)?;
    }
    Ok(verification)
}

/// The record of `tree` that `named` names: a path relative to the working directory, or to
/// the tree's root, or an absolute one.
fn named_document<'t>(tree: &'t Tree, named: &Path) -> Result<&'t Doc> {
    let mut candidates = Vec::with_capacity(2);
    if named.is_absolute() {
        candidates.push(named.to_path_buf());
    } else {
        if let Ok(directory) = std::env::current_dir() {
            candidates.push(directory.join(named));
        }
        candidates.push(tree.root.join(named));
    }
    for candidate in candidates {
        let Ok(real) = candidate.canonicalize() else {
            continue;
        };
        let Ok(relative) = real.strip_prefix(&tree.root) else {
            continue;
        };
        if let Some(document) = tree.docs.iter().find(|document| document.rel == relative) {
            return Ok(document);
        }
    }
    bail!(
        "{} names no record of this tree, so nothing checked it",
        printable(&named.to_string_lossy())
    )
}

/// A citation that cannot be verified, at the line where the document writes it.
fn finding(document: &Doc, start: usize, pointer: String, why: String) -> Broken {
    Broken {
        file: document.rel.to_string_lossy().into_owned(),
        line: document.line_at(start),
        pointer,
        why,
    }
}

/// A cited pointer that cannot be verified, at the line where the document cites it.
fn broken(document: &Doc, start: usize, pointer: &Pointer, why: String) -> Broken {
    finding(document, start, pointer.to_string(), why)
}

/// Where the record writes `text`, for the line a finding names.
fn text_start(document: &Doc, text: &str) -> usize {
    document.raw.find(text).unwrap_or(0)
}

fn verify_document(
    lookup: Lookup<'_>,
    document: &Doc,
    live: bool,
    verification: &mut Verification,
) -> Result<()> {
    // A record whose frontmatter does not parse has no claims this check can read: its quotes,
    // tiers and sources are in text nothing parsed. Its pointers are still resolved below, but
    // passing it would tell a cycle that verifies before it writes that the writer will take
    // it, and the writer refuses it as frontmatter-invalid.
    if let Some(error) = &document.front_error {
        verification.unchecked.push(finding(
            document,
            0,
            "frontmatter".to_owned(),
            format!(
                "the frontmatter does not parse, so no quote of this record was checked: {error}"
            ),
        ));
    }
    let claims = quote_claims(document);
    let mut evidence = verify_pointers(lookup, document, live, verification)?;
    refresh_quote_sources(lookup, document, live, &claims, &mut evidence, verification)?;
    verify_quotes(document, lookup.schemes, &claims, &evidence, verification);
    Ok(())
}

/// Prints each resolved pointer and the text it resolved to.
///
/// # Errors
///
/// Returns an error when the output cannot be written.
pub fn print_resolved(results: &[Resolved], out: &mut dyn Write) -> std::io::Result<()> {
    // The resolved text is a source's, and an error may quote one: each is printed without
    // its control characters.
    for result in results {
        writeln!(out, "{}", printable(&result.input))?;
        if let Some(omitted) = result.omitted_messages {
            writeln!(
                out,
                "({omitted} older messages of this thread are not shown)"
            )?;
        }
        if let Some(error) = result.error.as_deref() {
            writeln!(out, "  error: {}", printable(error))?;
        } else if let Some(text) = result.text.as_deref() {
            writeln!(out, "{}", printable(text))?;
        } else if let Some(dropped) = result.dropped_messages {
            writeln!(
                out,
                "  (stored messages of this thread: {dropped}, all of which the eligibility rule drops)"
            )?;
            if let Some(live_error) = result.live_error.as_deref() {
                writeln!(
                    out,
                    "  (asking the source live failed: {})",
                    printable(live_error)
                )?;
            }
        } else {
            writeln!(out, "  not found")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

/// Prints a verification, including the quotes nothing checked.
///
/// A reader that sees only `checked` and the broken list would read "checked 0" as success
/// for a record whose quote nothing compared to a source — which the single writer refuses.
///
/// # Errors
///
/// Returns an error when the output cannot be written.
pub fn print_verification(verification: &Verification, out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(out, "checked {}", verification.checked)?;
    if verification.quotes_unchecked > 0 {
        writeln!(
            out,
            "quotes nothing checked {}",
            verification.quotes_unchecked
        )?;
    }
    for broken in &verification.broken {
        writeln!(
            out,
            "{}:{}: {} — {}",
            printable(&broken.file),
            broken.line,
            printable(&broken.pointer),
            printable(&broken.why)
        )?;
    }
    for unchecked in &verification.unchecked {
        writeln!(
            out,
            "unchecked {}:{}: {} — {}",
            printable(&unchecked.file),
            unchecked.line,
            printable(&unchecked.pointer),
            printable(&unchecked.why)
        )?;
    }
    for (scheme, skipped) in &verification.skipped {
        writeln!(out, "skipped {}: {skipped}", printable(scheme))?;
    }
    Ok(())
}
