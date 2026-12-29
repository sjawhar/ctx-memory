//! What a context read asks about: the subjects of a window, thread or record, found in the
//! stored messages and records it names, in the order they are found and within their limits.

use std::collections::HashSet;

use anyhow::{Context as _, Result};
use regex::Regex;

use super::{
    Asks, Limits, Prepared, Refused, Scope, FIELD_CHARS, LINK_CHARS, MAX_SUBJECTS, SUBJECT_BYTES,
    TOTAL_SECONDS,
};
use crate::config::ContextSourceConfig;
use crate::delta::cited_pointers;
use crate::eligibility::{Eligibility, GithubAgents};
use crate::open::cited_sources;
use crate::pointer::Schemes;
use crate::redact::one_line;
use crate::settle::is_judged_line;
use crate::store::{Keep, Store};
use crate::thread::{self, Citing};
use crate::tree::Doc;
use crate::tree::Tree;
use crate::windows::{self, Window, WindowId};

/// Reads what asking for `scope`'s context needs, while the tree is held, so the program
/// itself runs without it. At most `limits.max_subjects` subjects are kept. A window names the
/// subjects of the messages an answer lists and of every open record's `tracked_by`; a thread,
/// those of its stored messages the eligibility rule keeps and of the records that cite it; a
/// record, its own and those of the threads it cites; a record read for what it tracks, only
/// those its own text names outside its provenance fields; a record read for where it was raised,
/// the GitHub items its sources are messages on.
///
/// # Errors
///
/// Returns [`Refused`] when `scope` names no completed window id or no registered pointer, or,
/// where the tree has a context source, no window or record that exists, and another error
/// when what it names cannot be read.
pub fn prepare(
    context: &crate::context::Context,
    scope: Scope<&str>,
    limits: Limits,
) -> Result<Option<Prepared>> {
    match scope {
        Scope::Window(window) => prepare_window(context, window, limits),
        Scope::Thread(pointer) => prepare_thread(context, pointer, limits),
        Scope::Record(path) => prepare_record(context, path, limits),
        Scope::Tracked(path) | Scope::Raised(path) => prepare_own(context, path, scope, limits),
    }
}

fn prepare_window(
    context: &crate::context::Context,
    window: &str,
    limits: Limits,
) -> Result<Option<Prepared>> {
    let id = WindowId::parse(window)
        .map_err(|error| Refused::Malformed(one_line(&format!("{error:#}"))))?;
    let Some(config) = context.config.context_source.clone() else {
        return Ok(None);
    };
    let dir = context.data()?.windows().join(id.as_str());
    let window = Window::open(dir)
        .map_err(|_| Refused::Missing(format!("window {id} does not exist or is incomplete")))?;
    // The context is of the messages an answer lists of the window now: what the eligibility
    // rule and the deployment leave of it, and of a window worked in pages, the page it lists,
    // so a cycle on a later page is not handed what the window's first page named. The
    // subjects come in the answer's order, so the cap keeps those of its oldest messages.
    let listed = crate::marker::listed_pointers(context, &window)?;
    let mut subjects = subjects(&config, &window, &context.tree, &listed)?;
    subjects.truncate(limits.max_subjects);
    let schemes = crate::source::configured_schemes(&context.config.sources)?;
    Ok(Some(Prepared {
        window: id.as_str().to_owned(),
        seconds: seconds(&config, limits),
        config,
        subjects,
        subjects_dropped: 0,
        schemes,
        newest_cited: None,
        closing: false,
        asks: Asks::default(),
        later_of: Vec::new(),
        authors: GithubAgents::default(),
    }))
}

fn prepare_thread(
    context: &crate::context::Context,
    pointer: &str,
    limits: Limits,
) -> Result<Option<Prepared>> {
    let Some(cited) = Cited::load(context)? else {
        return Ok(None);
    };
    let parsed = cited
        .schemes
        .parse(pointer)
        .ok_or_else(|| Refused::Malformed(format!("invalid or unregistered pointer: {pointer}")))?;
    let key = thread::key_in_configured(&cited.store, &cited.schemes, &parsed.to_string())?;
    let mut found = Found::default();
    cited.thread(&mut found, &key)?;
    // The records that cite the thread are found through every record of the tree, which only a
    // thread's context needs.
    let citing = Citing::build(&context.tree, &cited.schemes, &cited.store)?;
    for path in citing.records(&key) {
        if let Some(document) = context
            .tree
            .docs
            .iter()
            .find(|document| document.rel.to_string_lossy() == path)
        {
            cited.document(&mut found, document);
        }
    }
    Ok(Some(cited.prepared(Scope::Thread(pointer), found, limits)))
}

fn prepare_record(
    context: &crate::context::Context,
    path: &str,
    limits: Limits,
) -> Result<Option<Prepared>> {
    let Some(cited) = Cited::load(context)? else {
        return Ok(None);
    };
    let document = context
        .tree
        .record(path)
        .map_err(|_| Refused::Missing(format!("record {path} does not exist")))?;
    let mut found = Found::default();
    cited.document(&mut found, document);
    // The threads this record cites, from its own citations alone, as the citation index finds
    // them: no other record is read.
    for key in thread::cited_keys(document, &cited.schemes, &cited.store)? {
        cited.thread(&mut found, &key)?;
    }
    // The newest message it cites, which `ctx settle` reads what is newer than.
    let newest = newest_in(&cited.store, document, &cited.schemes)?;
    // Later changes are of the record's own changes alone: those its own text names and the
    // GitHub items its sources are messages on, whatever else it rests on, never one a thread it
    // cites only mentions. A record whose frontmatter does not parse still has its read, with the
    // later changes of its sources alone.
    let texts = own_texts(document, path).unwrap_or_default();
    let named = own_found(
        document,
        &texts,
        false,
        cited.pattern.as_ref(),
        &cited.schemes,
        &cited.config.link_prefixes,
    );
    let sourced = sourced_on(document, &cited.schemes, &cited.config.link_prefixes);
    let mut own: Vec<String> = Vec::new();
    for subject in named.subjects.into_iter().chain(sourced.subjects) {
        if !own.contains(&subject) {
            own.push(subject);
        }
    }
    own.truncate(limits.max_subjects);
    let mut prepared = cited.prepared(Scope::Record(path), found, limits);
    prepared.newest_cited = newest;
    prepared.later_of = own;
    Ok(Some(prepared))
}

/// The texts a record's own subjects are found in: each string of its frontmatter but its
/// provenance ([`PROVENANCE`]), and each line of its body but those `ctx settle` wrote with the
/// model's words ([`is_judged_line`]).
fn own_texts(document: &Doc, path: &str) -> Result<Vec<String>> {
    let mut frontmatter = document
        .frontmatter_json()
        .with_context(|| format!("reading the frontmatter of {path}"))?;
    if let Some(fields) = frontmatter.as_object_mut() {
        for field in PROVENANCE {
            fields.remove(field);
        }
    }
    let mut texts = Vec::new();
    strings(&frontmatter, &mut texts);
    texts.extend(document.body().lines().filter(|line| !is_judged_line(line)));
    Ok(texts.into_iter().map(str::to_owned).collect())
}

/// What a record's own text names: with `raised`, the GitHub items it was raised on
/// ([`raised_on`]), none when that is not all it rests on; else what the key pattern matches and
/// the web addresses under a link prefix in `texts`.
fn own_found(
    document: &Doc,
    texts: &[String],
    raised: bool,
    pattern: Option<&Regex>,
    schemes: &Schemes,
    prefixes: &[String],
) -> Found {
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    if raised {
        return raised_on(document, &texts, schemes, prefixes).unwrap_or_default();
    }
    let mut found = Found::default();
    for text in texts {
        found.scan(text, pattern, prefixes);
    }
    found
}

/// The frontmatter fields that say where a record's claim comes from, not what it tracks.
pub const PROVENANCE: [&str; 4] = ["source", "sources", "quote", "quotes"];

/// The subjects a record's own text gives, with no other record read. `scope` says which.
///
/// - [`Scope::Tracked`]: what the key pattern matches and the web addresses under a link prefix in
///   its body and in every frontmatter field but its provenance ([`PROVENANCE`]). It turns no
///   pointer into a subject, so a thread the record cites and the item it was raised on are not
///   among them. A line `ctx settle` wrote with the model's reason or note ([`is_judged_line`])
///   names nothing the record tracks, so it is passed over.
/// - [`Scope::Raised`]: the GitHub items its sources are messages on ([`raised_on`]).
///
/// It also reads, from the store, the newest message the record cites anywhere, its provenance
/// included, which `ctx settle` weighs against its items.
fn prepare_own(
    context: &crate::context::Context,
    path: &str,
    scope: Scope<&str>,
    limits: Limits,
) -> Result<Option<Prepared>> {
    let Some((config, pattern)) = source(context)? else {
        return Ok(None);
    };
    let document = context
        .tree
        .record(path)
        .map_err(|_| Refused::Missing(format!("record {path} does not exist")))?;
    let texts = own_texts(document, path)?;
    let schemes = crate::source::configured_schemes(&context.config.sources)?;
    let found = own_found(
        document,
        &texts,
        matches!(scope, Scope::Raised(_)),
        pattern.as_ref(),
        &schemes,
        &config.link_prefixes,
    );
    let (subjects, subjects_dropped) = found.kept(limits.max_subjects);
    // A record with no subject has no item to weigh a message against, so its store goes unread.
    let newest_cited = if subjects.is_empty() {
        None
    } else {
        newest_cited(context, document, &schemes)?
    };
    // Every item a record's own text names, or that it was raised on, is its own.
    let later_of = subjects.clone();
    Ok(Some(Prepared {
        window: scope.label(),
        seconds: seconds(&config, limits),
        subjects,
        subjects_dropped,
        schemes,
        config,
        newest_cited,
        closing: matches!(scope, Scope::Raised(_)),
        asks: Asks::default(),
        later_of,
        authors: GithubAgents::default(),
    }))
}

/// The GitHub items `document` was raised on: those its sources ([`cited_sources`]) are messages
/// on. `None` when that is not all it rests on: a source is anything else, such as a chat message,
/// a commit or free text, or `own`, the rest of its text, names another GitHub item.
fn raised_on(
    document: &Doc,
    own: &[&str],
    schemes: &Schemes,
    prefixes: &[String],
) -> Option<Found> {
    let mut found = Found::default();
    for source in cited_sources(document) {
        let pointers = cited_pointers(&source, schemes);
        if pointers.is_empty() {
            return None;
        }
        for pointer in pointers {
            found.add(&item_link(&pointer, schemes, prefixes)?);
        }
    }
    own.iter()
        .flat_map(|text| cited_pointers(text, schemes))
        .filter_map(|pointer| github_link_configured(&pointer, schemes))
        .all(|link| found.seen.contains(&link))
        .then_some(found)
}

/// The GitHub items `document`'s sources ([`cited_sources`]) are messages on, whatever else it
/// rests on.
fn sourced_on(document: &Doc, schemes: &Schemes, prefixes: &[String]) -> Found {
    let mut found = Found::default();
    for source in cited_sources(document) {
        for pointer in cited_pointers(&source, schemes) {
            if let Some(link) = item_link(&pointer, schemes, prefixes) {
                found.add(&link);
            }
        }
    }
    found
}

/// The web address of the GitHub item `pointer` names, when it is under a link prefix.
fn item_link(pointer: &str, schemes: &Schemes, prefixes: &[String]) -> Option<String> {
    github_link_configured(pointer, schemes)
        .filter(|link| prefixes.iter().any(|prefix| link.starts_with(prefix)))
}

/// The newest stored message `document` cites anywhere in its text, its provenance included.
fn newest_cited(
    context: &crate::context::Context,
    document: &crate::tree::Doc,
    schemes: &Schemes,
) -> Result<Option<super::CitedMessage>> {
    let store = Store::load(context.data()?, context.state()?, &Keep::of(context)?)?;
    newest_in(&store, document, schemes)
}

/// The newest message of `store` that `document` cites anywhere in its text.
fn newest_in(
    store: &Store,
    document: &crate::tree::Doc,
    schemes: &Schemes,
) -> Result<Option<super::CitedMessage>> {
    let mut newest: Option<super::CitedMessage> = None;
    for pointer in crate::delta::cited_pointers(&document.raw, schemes) {
        let Some((_, record)) = store.get_sourced(&pointer)? else {
            continue;
        };
        if newest.as_ref().is_none_or(|known| record.ts > known.ts) {
            newest = Some(super::CitedMessage {
                pointer,
                ts: record.ts,
            });
        }
    }
    Ok(newest)
}

/// The tree's context source and its compiled key pattern; `None` when it names none.
fn source(
    context: &crate::context::Context,
) -> Result<Option<(ContextSourceConfig, Option<Regex>)>> {
    let Some(config) = context.config.context_source.clone() else {
        return Ok(None);
    };
    let pattern = compiled(&config)?;
    Ok(Some((config, pattern)))
}

/// The source's key pattern, compiled.
fn compiled(config: &ContextSourceConfig) -> Result<Option<Regex>> {
    config
        .key_pattern
        .as_deref()
        .map(Regex::new)
        .transpose()
        .context("key_pattern")
}

/// Every string in `value`, in order.
fn strings<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(text) => out.push(text),
        serde_json::Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        serde_json::Value::Object(fields) => fields.values().for_each(|field| strings(field, out)),
        _ => {}
    }
}

fn seconds(config: &ContextSourceConfig, limits: Limits) -> u64 {
    config
        .timeout_secs
        .unwrap_or(TOTAL_SECONDS)
        .min(limits.seconds)
        .min(TOTAL_SECONDS)
}

struct Cited {
    config: ContextSourceConfig,
    pattern: Option<Regex>,
    schemes: Schemes,
    store: Store,
    eligibility: Eligibility,
}

impl Cited {
    fn load(context: &crate::context::Context) -> Result<Option<Self>> {
        let Some((config, pattern)) = source(context)? else {
            return Ok(None);
        };
        let schemes = crate::source::configured_schemes(&context.config.sources)?;
        let store = Store::load(context.data()?, context.state()?, &Keep::of(context)?)?;
        let eligibility = Eligibility::configured(&context.config)?;
        Ok(Some(Self {
            config,
            pattern,
            schemes,
            store,
            eligibility,
        }))
    }

    fn thread(&self, found: &mut Found, key: &str) -> Result<()> {
        for record in self.store.thread_records(key)? {
            if self.eligibility.admits(&record) {
                for text in [
                    Some(record.text.as_str()),
                    record.title.as_deref(),
                    record.url.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    found.scan(text, self.pattern.as_ref(), &self.config.link_prefixes);
                }
            }
        }
        Ok(())
    }

    /// Adds the subjects of `document`'s own text, but for the lines `ctx settle` wrote with the
    /// model's words ([`is_judged_line`]), and the GitHub items its pointers are messages on.
    fn document(&self, found: &mut Found, document: &Doc) {
        let prefixes = &self.config.link_prefixes;
        let own: String = document
            .raw
            .lines()
            .filter(|line| !is_judged_line(line))
            .fold(
                String::with_capacity(document.raw.len()),
                |mut text, line| {
                    text.push_str(line);
                    text.push('\n');
                    text
                },
            );
        found.scan(&own, self.pattern.as_ref(), prefixes);
        for pointer in cited_pointers(&own, &self.schemes) {
            if let Some(link) = item_link(&pointer, &self.schemes, prefixes) {
                found.add(&link);
            }
        }
    }

    fn prepared(self, scope: Scope<&str>, found: Found, limits: Limits) -> Prepared {
        let (subjects, subjects_dropped) = found.kept(limits.max_subjects);
        Prepared {
            window: scope.label(),
            seconds: seconds(&self.config, limits),
            config: self.config,
            subjects,
            subjects_dropped,
            schemes: self.schemes,
            newest_cited: None,
            closing: matches!(scope, Scope::Raised(_)),
            asks: Asks::default(),
            later_of: Vec::new(),
            authors: GithubAgents::default(),
        }
    }
}

/// The web issue URL of a GitHub item pointer, including a comment or review pointer.
#[must_use]
pub fn github_link(pointer: &str) -> Option<String> {
    let (repository, number) = thread::github_item(pointer)?
        .strip_prefix("github:")?
        .split_once('#')?;
    let (owner, repo) = repository.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some(format!("https://github.com/{repository}/issues/{number}"))
}

/// Infers an issue link under the configured GitHub grammar. The caller still checks
/// URL-prefix admission; literal `github:` keeps the context-free interpretation.
fn github_link_configured(pointer: &str, schemes: &Schemes) -> Option<String> {
    if pointer.starts_with("github:") {
        return github_link(pointer);
    }
    let item = schemes.github_item(pointer)?;
    Some(format!(
        "https://github.com/{}/issues/{}",
        item.repository, item.number
    ))
}

/// The subjects of one window: what the key pattern matches and the web addresses under a link
/// prefix, in the messages `listed` names, the messages an answer lists of the window, and then
/// in the `tracked_by` of every open record, each once, at most [`MAX_SUBJECTS`].
///
/// Each message is read in the record that stands for it, its newest own record
/// ([`windows::standing`]), which the delta lists and the eligibility rule judges: an older
/// version of it and a context copy are not read. The subjects come out in `listed`'s order,
/// the answer's oldest message first, then those of the open records, so a caller that keeps
/// only the first of them keeps those of the oldest messages listed.
///
/// # Errors
///
/// Returns an error when the window's records cannot be read or the key pattern does not
/// compile.
pub fn subjects(
    config: &ContextSourceConfig,
    window: &Window,
    tree: &Tree,
    listed: &[String],
) -> Result<Vec<String>> {
    let pattern = compiled(config)?;
    let records = window.records()?;
    let standing = windows::standing(&records);
    let mut found = Found::default();
    for sourced in listed
        .iter()
        .filter_map(|pointer| standing.get(pointer.as_str()))
    {
        let record = &sourced.record;
        for text in [
            Some(record.text.as_str()),
            record.title.as_deref(),
            record.url.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            found.scan(text, pattern.as_ref(), &config.link_prefixes);
        }
    }
    for item in crate::open::open_items(tree) {
        for entry in &item.tracked_by {
            found.scan(entry, pattern.as_ref(), &config.link_prefixes);
        }
    }
    Ok(found.subjects)
}

/// The subjects found so far, in the order they were found.
#[derive(Default)]
struct Found {
    subjects: Vec<String>,
    seen: HashSet<String>,
    bytes: usize,
    /// Subjects left out past the cap of subjects or of bytes, each counted once.
    dropped: usize,
}

impl Found {
    /// Takes the subjects of `text`: each word under a link prefix, then each match of the key
    /// pattern that does not sit inside such a word, since the word names its item, as an ask's
    /// page names the ask and not its issue.
    fn scan(&mut self, text: &str, pattern: Option<&Regex>, prefixes: &[String]) {
        let mut links: Vec<std::ops::Range<usize>> = Vec::new();
        if !prefixes.is_empty() {
            let is_break = |c: char| {
                c.is_whitespace()
                    || matches!(c, '<' | '>' | '|' | '(' | ')' | '[' | ']' | '"' | '\'')
            };
            let mut start = 0;
            for (index, c) in text
                .char_indices()
                .chain(std::iter::once((text.len(), ' ')))
            {
                if !is_break(c) {
                    continue;
                }
                let word = text
                    .get(start..index)
                    .unwrap_or_default()
                    .trim_end_matches(['.', ',', ';', ':', '!', '?']);
                if prefixes
                    .iter()
                    .any(|prefix| word.starts_with(prefix.as_str()))
                {
                    links.push(start..start + word.len());
                    self.add(word);
                }
                start = index + c.len_utf8();
            }
        }
        if let Some(pattern) = pattern {
            for found in pattern.find_iter(text) {
                if !links
                    .iter()
                    .any(|link| link.start <= found.start() && found.end() <= link.end)
                {
                    self.add(found.as_str());
                }
            }
        }
    }

    /// Keeps `subject` when it is new and within the limits; a new subject past them is counted
    /// in `dropped`, once.
    fn add(&mut self, subject: &str) {
        if subject.is_empty() || self.seen.contains(subject) {
            return;
        }
        self.seen.insert(subject.to_owned());
        if self.subjects.len() >= MAX_SUBJECTS
            || subject.chars().count() > FIELD_CHARS.max(LINK_CHARS)
            || subject.chars().any(char::is_control)
            || self.bytes.saturating_add(subject.len()) > SUBJECT_BYTES
        {
            self.dropped += 1;
            return;
        }
        self.bytes += subject.len();
        self.subjects.push(subject.to_owned());
    }

    /// The subjects kept, at most `limit` of them, and how many were left out, those past the
    /// limit among them.
    fn kept(mut self, limit: usize) -> (Vec<String>, usize) {
        let past = self.subjects.len().saturating_sub(limit);
        self.subjects.truncate(limit);
        (self.subjects, self.dropped + past)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_source::tests::config;

    fn scanned(config: &ContextSourceConfig, texts: &[&str]) -> Result<Vec<String>> {
        let pattern = config.key_pattern.as_deref().map(Regex::new).transpose()?;
        let mut found = Found::default();
        for text in texts {
            found.scan(text, pattern.as_ref(), &config.link_prefixes);
        }
        Ok(found.subjects)
    }

    /// A key the pattern matches and a link under a prefix are subjects, each once; a link
    /// under no prefix is not, and a chat client's `<url|label>` wrapping and trailing
    /// punctuation are not part of the link.
    #[test]
    fn keys_and_links_under_a_prefix_are_subjects() -> Result<()> {
        let config = config(
            Some(r"\b[A-Z][A-Z0-9]+-[0-9]+\b"),
            &["https://tracker.example/"],
        );
        let subjects = scanned(
            &config,
            &[
                "See OPS-12, and <https://tracker.example/issues/9|the issue>.",
                "Also https://elsewhere.example/OPS-77 and OPS-12 again.",
            ],
        )?;
        assert_eq!(
            subjects,
            ["https://tracker.example/issues/9", "OPS-12", "OPS-77"]
        );
        Ok(())
    }

    /// No more than [`MAX_SUBJECTS`] subjects go to the program however many a window names.
    #[test]
    fn subjects_stop_at_their_cap() -> Result<()> {
        let config = config(Some(r"K-[0-9]+"), &[]);
        let text: Vec<String> = (0..100).map(|n| format!("K-{n}")).collect();
        let subjects = scanned(&config, &[&text.join(" ")])?;
        assert_eq!(subjects.len(), MAX_SUBJECTS);
        Ok(())
    }

    /// Subjects stop once they take [`SUBJECT_BYTES`], however few of them there are.
    #[test]
    fn subjects_stop_at_their_byte_cap() -> Result<()> {
        let config = config(None, &["https://tracker.example/"]);
        let links: Vec<String> = (0..MAX_SUBJECTS)
            .map(|n| format!("https://tracker.example/{n}/{}", "é".repeat(200)))
            .collect();
        let subjects = scanned(&config, &[&links.join(" ")])?;
        let bytes: usize = subjects.iter().map(String::len).sum();
        assert!(bytes <= SUBJECT_BYTES, "{bytes} bytes");
        assert!(subjects.len() < MAX_SUBJECTS);
        Ok(())
    }

    /// A key inside an address taken as a subject is no subject of its own: the address names the
    /// item, such as an ask on an issue, which the bare key would name in its place. A key inside
    /// an address under no prefix, and a key on its own, still are.
    #[test]
    fn a_key_inside_a_link_subject_is_no_subject_of_its_own() -> Result<()> {
        let config = config(
            Some(r"\b[A-Z][A-Z0-9]+-[0-9]+\b"),
            &["https://tracker.example/"],
        );
        let subjects = scanned(
            &config,
            &["Asked at https://tracker.example/issues/OPS-4/asks/1, \
               https://elsewhere.example/OPS-77 and OPS-5."],
        )?;
        assert_eq!(
            subjects,
            [
                "https://tracker.example/issues/OPS-4/asks/1",
                "OPS-77",
                "OPS-5"
            ]
        );
        Ok(())
    }

    /// Each subject left out, past the cap of subjects or of bytes, is counted, so a reader that
    /// must see every subject knows when it did not; a subject seen twice is not.
    #[test]
    fn subjects_left_out_are_counted() -> Result<()> {
        let config = config(Some(r"K-[0-9]+"), &[]);
        let pattern = config.key_pattern.as_deref().map(Regex::new).transpose()?;
        let mut found = Found::default();
        let text: Vec<String> = (0..100).map(|n| format!("K-{n}")).collect();
        found.scan(&text.join(" K-0 "), pattern.as_ref(), &config.link_prefixes);
        assert_eq!(found.subjects.len(), MAX_SUBJECTS);
        assert_eq!(found.dropped, 100 - MAX_SUBJECTS);
        Ok(())
    }

    /// A record's context reads only that record and the threads it cites: it builds no index of
    /// which records cite which threads, which costs a read of every record of the tree while the
    /// tree is held, and which only a thread's context needs. Control: a thread's context builds
    /// one.
    #[test]
    fn a_record_scope_builds_no_index_of_the_trees_citations() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "ctx-memory-scope-record-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(root.join("decisions"))?;
        std::fs::write(
            root.join("ctx.toml"),
            format!(
                "version = 1\nid = \"scope\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"echo\"\n\
                 kind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n\n\
                 [context_source]\ncommand = [\"true\"]\ncallers = [\"ada@example.org\"]\n\
                 key_pattern = 'ACME-[0-9]+'\n",
                root.join("data").display()
            ),
        )?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        std::fs::write(
            root.join("decisions/a.md"),
            "---\ntype: decision\nstatus: open\n---\nACME-1, as echo:C0EXAMPLE01/1 says.\n",
        )?;
        let result = (|| -> Result<_> {
            let context = crate::context::Context::open_isolated(&root, &root.join("state"))?;
            let builds = || crate::thread::CITING_BUILDS.with(std::cell::Cell::get);
            let before = builds();
            let record = prepare(&context, Scope::Record("decisions/a.md"), Limits::default())?;
            let after_record = builds();
            let thread = prepare(
                &context,
                Scope::Thread("echo:C0EXAMPLE01/1"),
                Limits::default(),
            )?;
            Ok((
                record.map(|prepared| prepared.subjects),
                after_record - before,
                thread.is_some(),
                builds() - after_record,
            ))
        })();
        std::fs::remove_dir_all(&root)?;
        let (subjects, record_builds, thread_read, thread_builds) = result?;
        assert_eq!(subjects, Some(vec!["ACME-1".to_owned()]));
        assert_eq!(
            record_builds, 0,
            "a record's context built the citation index"
        );
        assert!(thread_read);
        assert_eq!(thread_builds, 1);
        Ok(())
    }
}
