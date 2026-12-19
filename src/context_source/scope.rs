//! What a context read asks about: the subjects of a window, thread or record, found in the
//! stored messages and records it names, in the order they are found and within their limits.

use std::collections::HashSet;

use anyhow::{Context as _, Result};
use regex::Regex;

use super::{
    Limits, Prepared, Refused, Scope, FIELD_CHARS, LINK_CHARS, MAX_SUBJECTS, SUBJECT_BYTES,
    TOTAL_SECONDS,
};
use crate::config::ContextSourceConfig;
use crate::delta::cited_pointers;
use crate::eligibility::Eligibility;
use crate::pointer::Schemes;
use crate::redact::one_line;
use crate::store::Store;
use crate::thread::{self, Citing};
use crate::tree::Doc;
use crate::tree::Tree;
use crate::windows::{self, Window, WindowId};

/// Reads what asking for `scope`'s context needs, while the tree is held, so the program
/// itself runs without it. At most `limits.max_subjects` subjects are kept. A window names the
/// subjects of the messages an answer lists and of every open record's `tracked_by`; a thread,
/// those of its stored messages the eligibility rule keeps and of the records that cite it; a
/// record, its own and those of the threads it cites; a record read for what it tracks, only
/// those its own text names outside its provenance fields.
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
        Scope::Tracked(path) => prepare_tracked(context, path, limits),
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
        schemes,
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
    let mut keys = std::collections::BTreeSet::new();
    for pointer in cited_pointers(document, &cited.schemes) {
        keys.insert(thread::key_in_configured(
            &cited.store,
            &cited.schemes,
            &pointer,
        )?);
    }
    for key in &keys {
        cited.thread(&mut found, key)?;
    }
    Ok(Some(cited.prepared(Scope::Record(path), found, limits)))
}

/// The frontmatter fields that say where a record's claim comes from, not what it tracks.
pub const PROVENANCE: [&str; 4] = ["source", "sources", "quote", "quotes"];

/// A record's own subjects: what the key pattern matches and the web addresses under a link
/// prefix in its body and in every frontmatter field but its provenance ([`PROVENANCE`]). It reads
/// neither the store nor any other record, and turns no pointer into a subject, so a thread the
/// record cites and the item it was raised on are not among them.
fn prepare_tracked(
    context: &crate::context::Context,
    path: &str,
    limits: Limits,
) -> Result<Option<Prepared>> {
    let Some(config) = context.config.context_source.clone() else {
        return Ok(None);
    };
    let pattern = config
        .key_pattern
        .as_deref()
        .map(Regex::new)
        .transpose()
        .context("key_pattern")?;
    let document = context
        .tree
        .record(path)
        .map_err(|_| Refused::Missing(format!("record {path} does not exist")))?;
    let mut frontmatter = document
        .frontmatter_json()
        .with_context(|| format!("reading the frontmatter of {path}"))?;
    if let Some(fields) = frontmatter.as_object_mut() {
        for field in PROVENANCE {
            fields.remove(field);
        }
    }
    let mut found = Found::default();
    let mut texts = Vec::new();
    strings(&frontmatter, &mut texts);
    texts.push(document.body());
    for text in texts {
        found.scan(text, pattern.as_ref(), &config.link_prefixes);
    }
    found.subjects.truncate(limits.max_subjects);
    Ok(Some(Prepared {
        window: Scope::Tracked(path).label(),
        seconds: seconds(&config, limits),
        subjects: found.subjects,
        schemes: crate::source::configured_schemes(&context.config.sources)?,
        config,
    }))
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
        let Some(config) = context.config.context_source.clone() else {
            return Ok(None);
        };
        let pattern = config
            .key_pattern
            .as_deref()
            .map(Regex::new)
            .transpose()
            .context("key_pattern")?;
        let schemes = crate::source::configured_schemes(&context.config.sources)?;
        let store = Store::load(context.data()?, context.state()?)?;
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

    fn document(&self, found: &mut Found, document: &Doc) {
        let prefixes = &self.config.link_prefixes;
        found.scan(&document.raw, self.pattern.as_ref(), prefixes);
        for pointer in cited_pointers(document, &self.schemes) {
            if let Some(link) = github_link_configured(&pointer, &self.schemes) {
                if prefixes.iter().any(|prefix| link.starts_with(prefix)) {
                    found.add(&link);
                }
            }
        }
    }

    fn prepared(self, scope: Scope<&str>, mut found: Found, limits: Limits) -> Prepared {
        found.subjects.truncate(limits.max_subjects);
        Prepared {
            window: scope.label(),
            seconds: seconds(&self.config, limits),
            config: self.config,
            subjects: found.subjects,
            schemes: self.schemes,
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
    let pattern = config
        .key_pattern
        .as_deref()
        .map(Regex::new)
        .transpose()
        .context("key_pattern")?;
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
}

impl Found {
    fn scan(&mut self, text: &str, pattern: Option<&Regex>, prefixes: &[String]) {
        if !prefixes.is_empty() {
            for word in text.split(|c: char| {
                c.is_whitespace()
                    || matches!(c, '<' | '>' | '|' | '(' | ')' | '[' | ']' | '"' | '\'')
            }) {
                let word = word.trim_end_matches(['.', ',', ';', ':', '!', '?']);
                if prefixes
                    .iter()
                    .any(|prefix| word.starts_with(prefix.as_str()))
                {
                    self.add(word);
                }
            }
        }
        if let Some(pattern) = pattern {
            for found in pattern.find_iter(text) {
                self.add(found.as_str());
            }
        }
    }

    fn add(&mut self, subject: &str) {
        if self.subjects.len() >= MAX_SUBJECTS
            || subject.is_empty()
            || subject.chars().count() > FIELD_CHARS.max(LINK_CHARS)
            || subject.chars().any(char::is_control)
            || self.bytes.saturating_add(subject.len()) > SUBJECT_BYTES
        {
            return;
        }
        if self.seen.insert(subject.to_owned()) {
            self.bytes += subject.len();
            self.subjects.push(subject.to_owned());
        }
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
