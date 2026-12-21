//! Local and live cited-pointer lookup.

use std::num::NonZeroUsize;

use anyhow::{anyhow, Context as _, Result};
use chrono::Utc;

use crate::config::{SourceConfig, StateDir};
use crate::eligibility::Eligibility;
use crate::pointer::{Pointer, Schemes};
use crate::record::render;
use crate::source::slack::Mentions;
use crate::source::{self, Request as SourceRequest, ResolveRequest, Session, SourceRef};
use crate::store::Store;

use super::ResolvedRecord;

pub(super) struct ResolvedText {
    pub(super) text: Option<String>,
    pub(super) records: Vec<ResolvedRecord>,
    pub(super) verbatim: bool,
    pub(super) source_error: Option<String>,
    pub(super) omitted_messages: Option<NonZeroUsize>,
    pub(super) dropped_messages: Option<NonZeroUsize>,
    /// Why the live read of a thread whose stored messages the rule drops all failed: the answer
    /// is still the stored thread's.
    pub(super) live_error: Option<String>,
}

/// What every lookup reads: the tree's configured sources, this copy's state directory, the
/// local store, the configured schemes, and the names a served Slack message's mentions read
/// with.
#[derive(Clone, Copy)]
pub(super) struct Lookup<'a> {
    pub(super) sources: &'a [SourceConfig],
    pub(super) state: &'a StateDir,
    pub(super) store: &'a Store,
    pub(super) schemes: &'a Schemes,
    pub(super) mentions: &'a Mentions<'a>,
    pub(super) eligibility: &'a Eligibility,
}

/// How much of a pointer's conversation a lookup reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// The message the pointer names, or a Gmail thread pointer's whole thread.
    One,
    /// The message and the replies stored under it, every version, whatever the eligibility
    /// rule says: what a citation check reads.
    Replies,
    /// Every message stored under the pointer's thread key that the eligibility rule keeps,
    /// oldest first; with `newest`, only that many of the newest.
    Thread { newest: Option<NonZeroUsize> },
}

#[derive(Clone, Copy)]
pub(super) enum ResolutionMode {
    Resolve,
    Verify { live: bool, refresh: bool },
}

impl ResolutionMode {
    const fn live(self) -> bool {
        match self {
            Self::Resolve => true,
            Self::Verify { live, .. } => live,
        }
    }

    const fn needs_verbatim(self) -> bool {
        matches!(self, Self::Verify { .. })
    }

    const fn force_live(self) -> bool {
        matches!(self, Self::Verify { refresh: true, .. })
    }
}

pub(super) fn thread_refresh_pointer(
    store: &Store,
    schemes: &Schemes,
    pointer: &Pointer,
) -> Result<Pointer> {
    let thread = store.get(pointer)?.and_then(|record| record.thread);
    Ok(thread
        .as_deref()
        .and_then(|thread| schemes.parse(thread))
        .unwrap_or_else(|| pointer.clone()))
}

/// What a source's records are taken to be when no hello has declared it.
///
/// The built-in sources declare themselves: Slack, Gmail, Drive, GitHub and Matrix store the
/// text their API returned, and Calendar renders an event, so only the first five are verbatim.
fn default_verbatim(source: Option<&SourceConfig>, scheme: &str) -> bool {
    source.map_or(
        matches!(scheme, "slack" | "gmail" | "drive" | "github" | "matrix"),
        |source| {
            matches!(
                source.kind.as_str(),
                "slack" | "gmail" | "drive" | "github" | "matrix"
            )
        },
    )
}

fn is_builtin_source(source: &SourceConfig) -> bool {
    source::builtin_ops(&source.kind).is_some()
}

/// Whether `source` may answer a pointer live: a built-in source when its hello declares
/// resolve ([`source::builtin_ops`]), and any other source, whose hello is read only when it runs.
fn resolves_live(source: &SourceConfig) -> bool {
    source::builtin_ops(&source.kind).is_none_or(|ops| ops.contains(&source::Op::Resolve))
}

fn source_for_scheme<'a>(
    sources: &'a [SourceConfig],
    scheme: &str,
) -> Result<Option<&'a SourceConfig>> {
    for source in sources {
        if source::scheme(source)? == scheme {
            return Ok(Some(source));
        }
    }
    Ok(None)
}

/// Reports whether an offline check cannot know if a cited source's records are its own words.
///
/// A built-in source has a known default (Slack, Gmail and Drive store verbatim text; Calendar
/// renders an event), so its status is never unknown. For any other source the fact lives only
/// in the verbatim declaration a fetch writes to `sources.json`: until one has, the offline
/// check treats the source as non-verbatim by default, which is a guess, not knowledge.
pub(super) fn source_verbatim_unknown(
    sources: &[SourceConfig],
    store: &Store,
    pointer: &Pointer,
) -> Result<bool> {
    let Some(source) = source_for_scheme(sources, &pointer.scheme)? else {
        return Ok(false);
    };
    if is_builtin_source(source) {
        return Ok(false);
    }
    Ok(store.source_verbatim(&source.id)?.is_none())
}

pub(super) fn resolve_with_live(
    lookup: Lookup<'_>,
    pointer: &Pointer,
    reach: Reach,
    mode: ResolutionMode,
) -> Result<ResolvedText> {
    let Lookup {
        sources,
        state,
        store,
        schemes,
        mentions,
        eligibility,
    } = lookup;
    let Local {
        text,
        records,
        omitted_messages,
        dropped_messages,
    } = resolve_local(store, schemes, mentions, eligibility, pointer, reach, mode)?;
    let live = mode.live();
    let needs_verbatim = mode.needs_verbatim();
    let force_live = mode.force_live();
    let source = (text.is_none() || needs_verbatim || force_live)
        .then(|| source_for_scheme(sources, &pointer.scheme))
        .transpose()?
        .flatten();
    let source_verbatim = if needs_verbatim {
        match source {
            Some(source) => store.source_verbatim(&source.id)?,
            None => None,
        }
    } else {
        None
    };
    let default_verbatim = default_verbatim(source, &pointer.scheme);
    let needs_verbatim_hello = needs_verbatim
        && live
        && text.is_some()
        && source.is_some_and(|source| !is_builtin_source(source))
        && source_verbatim.is_none();
    // A thread the store holds, whose messages the rule drops all, is answered from the store
    // when its source cannot resolve live, as GitHub's cannot: asking it would report a source
    // failure for a thread the store holds. A source that resolves live, such as Gmail's, is
    // still asked, since it may hold messages of the thread the store does not hold yet.
    if (text.is_some() && !needs_verbatim_hello && !force_live)
        || !live
        || (dropped_messages.is_some() && !source.is_some_and(resolves_live))
    {
        return Ok(ResolvedText {
            text,
            records,
            verbatim: source_verbatim.unwrap_or(default_verbatim),
            source_error: None,
            omitted_messages,
            dropped_messages,
            live_error: None,
        });
    }
    let Some(source) = source else {
        return Ok(ResolvedText {
            text: None,
            records: Vec::new(),
            verbatim: default_verbatim,
            source_error: None,
            omitted_messages: None,
            dropped_messages: None,
            live_error: None,
        });
    };
    let outcome = resolve_from_source(state, source, &pointer.scheme, pointer, schemes)?;
    if let Some(error) = outcome.error.as_deref() {
        // A thread the store holds, whose messages the rule drops all, answers from the store
        // when the live read fails: that read was an extra one of a thread the store answers.
        let error = format!("source {} resolve failed: {error}", source.id);
        let stored = dropped_messages.is_some();
        return Ok(ResolvedText {
            text: None,
            records: Vec::new(),
            verbatim: source_verbatim.unwrap_or(default_verbatim),
            source_error: (!stored).then(|| error.clone()),
            omitted_messages: None,
            dropped_messages,
            live_error: stored.then_some(error),
        });
    }
    let verbatim = outcome.verbatim.unwrap_or(default_verbatim);
    // A read keeps its evidence on this machine: the shared data directory has one writer, the
    // fetch job, and a rebuild of this machine's index replays what is kept here.
    store.put_resolved(&source.id, Some(verbatim), &outcome.records, Utc::now())?;
    let Local {
        text,
        records,
        omitted_messages,
        dropped_messages,
    } = resolve_local(store, schemes, mentions, eligibility, pointer, reach, mode)?;
    Ok(ResolvedText {
        text,
        records,
        verbatim,
        source_error: None,
        omitted_messages,
        dropped_messages,
        live_error: None,
    })
}

fn resolve_from_source(
    state: &StateDir,
    spec: &SourceConfig,
    scheme: &str,
    pointer: &Pointer,
    schemes: &Schemes,
) -> Result<crate::source::SourceOutcome> {
    let state_dir = state.source_state(&spec.id);
    std::fs::create_dir_all(&state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    let request = SourceRequest::Resolve(ResolveRequest {
        protocol: source::PROTOCOL_VERSION,
        source: SourceRef {
            id: spec.id.clone(),
            kind: spec.kind.clone(),
            scheme: scheme.to_owned(),
        },
        config: source::config_json(spec)?,
        pointers: vec![pointer.to_string()],
        state_dir,
    });
    let source = source::open(spec, scheme)?;
    let mut session = Session::new(&request, schemes);
    let run = source.run(&request, &mut |message| session.accept(message).map(|_| ()));
    Ok(session.finish(run))
}

struct Local {
    text: Option<String>,
    records: Vec<ResolvedRecord>,
    omitted_messages: Option<NonZeroUsize>,
    dropped_messages: Option<NonZeroUsize>,
}

/// The text `ctx resolve` prints for `pointer`, or its thread: each stored record as a reader
/// reads it, a Slack message with the people it mentions named ([`Mentions`]).
fn resolve_local(
    store: &Store,
    schemes: &Schemes,
    mentions: &Mentions<'_>,
    eligibility: &Eligibility,
    pointer: &Pointer,
    reach: Reach,
    mode: ResolutionMode,
) -> Result<Local> {
    // A message a reply read left out was said on standard error as it was left out.
    let LocalRecords {
        mut records,
        omitted,
        dropped,
        unreadable: _,
    } = local_records(store, schemes, eligibility, pointer, reach)?;
    if records.is_empty() {
        return Ok(Local {
            text: None,
            records: Vec::new(),
            omitted_messages: omitted,
            dropped_messages: dropped,
        });
    }
    for record in &mut records {
        mentions.serve(record)?;
    }
    let text = Some(
        records
            .iter()
            .map(|record| render(record, eligibility.author_kind(record)))
            .collect::<Vec<_>>()
            .join("\n\n"),
    );
    let records = if matches!(mode, ResolutionMode::Resolve) {
        records
            .into_iter()
            .map(|record| ResolvedRecord {
                pointer: record.pointer,
                ts: record.ts,
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(Local {
        text,
        records,
        omitted_messages: omitted,
        dropped_messages: dropped,
    })
}

/// What the store holds of a pointer as far as a [`Reach`] reads.
pub(super) struct LocalRecords {
    pub(super) records: Vec<crate::record::Record>,
    /// The older messages of a thread `--newest` leaves out.
    pub(super) omitted: Option<NonZeroUsize>,
    /// The stored messages of a thread the eligibility rule drops, when it keeps none of them.
    pub(super) dropped: Option<NonZeroUsize>,
    /// The noted messages of the thread a reply read ([`Reach::Replies`]) left out, as none of
    /// their windows could give them, each as `<pointer>: <why>`.
    pub(super) unreadable: Vec<String>,
}

/// The stored records `reach` reads of `pointer`. Only a thread read ([`Reach::Thread`]) is
/// judged by the eligibility rule. A reply read ([`Reach::Replies`]), which a quote check makes
/// of the thread around the message it cites, leaves out a noted message of that thread other
/// than `pointer` that cannot be read, said on standard error and in
/// [`LocalRecords::unreadable`], so the messages it can read are still searched.
pub(super) fn local_records(
    store: &Store,
    schemes: &Schemes,
    eligibility: &Eligibility,
    pointer: &Pointer,
    reach: Reach,
) -> Result<LocalRecords> {
    if let Reach::Thread { newest } = reach {
        let key = crate::thread::key_in_configured(store, schemes, &pointer.to_string())?;
        let thread = store.thread_messages(&key)?;
        let stored = thread.held.len() + thread.dropped;
        let mut records: Vec<_> = thread.held.into_iter().map(|(_, record)| record).collect();
        records.retain(|record| eligibility.admits(record));
        let dropped = NonZeroUsize::new(stored).filter(|_| records.is_empty());
        let omitted =
            newest.and_then(|limit| NonZeroUsize::new(records.len().saturating_sub(limit.get())));
        if let Some(omitted) = omitted {
            records.drain(..omitted.get());
        }
        return Ok(LocalRecords {
            records,
            omitted,
            dropped,
            unreadable: Vec::new(),
        });
    }
    let is_gmail_thread = pointer.scheme == "gmail" && pointer.locator.starts_with("thread/");
    if matches!(reach, Reach::One) && !is_gmail_thread {
        return store.get(pointer).map(|record| LocalRecords {
            records: record.into_iter().collect(),
            omitted: None,
            dropped: None,
            unreadable: Vec::new(),
        });
    }
    let pointer_text = pointer.to_string();
    // Only the quote check's reply read leaves an unreadable message out; a resolve that names
    // a Gmail thread answers with all of it or fails, as any read that names a message does.
    let read_thread = |thread: &Pointer| -> Result<crate::store::ThreadRead> {
        if matches!(reach, Reach::Replies) {
            store.thread_readable(thread, &pointer_text)
        } else {
            Ok(crate::store::ThreadRead {
                records: store.thread(thread)?,
                unreadable: Vec::new(),
            })
        }
    };
    let mut read = read_thread(pointer)?;
    let nested_thread = read
        .records
        .iter()
        .find(|record| record.pointer == pointer_text)
        .and_then(|record| record.thread.as_deref())
        .map(str::to_owned);
    if let Some(nested_thread) = nested_thread {
        let thread_pointer = schemes.parse(&nested_thread).ok_or_else(|| {
            anyhow!("stored thread pointer {nested_thread} is invalid for its configured scheme")
        })?;
        read = read_thread(&thread_pointer)?;
    }
    Ok(LocalRecords {
        records: read.records,
        omitted: None,
        dropped: None,
        unreadable: read.unreadable,
    })
}

#[cfg(test)]
mod tests {
    use anyhow::{anyhow, bail, Result};

    use super::resolves_live;
    use crate::config::SourceConfig;
    use crate::source::{self, Message, Op, Request, ResolveRequest, SourceRef, PROTOCOL_VERSION};

    fn spec(kind: &str, settings: &str) -> Result<SourceConfig> {
        Ok(SourceConfig {
            id: kind.to_owned(),
            kind: kind.to_owned(),
            scheme: None,
            discover_field: None,
            timeout_secs: None,
            settings: toml::from_str(settings)?,
        })
    }

    /// The operations `spec`'s source declares in the hello of a resolve: the resolve, of no
    /// pointer, runs until its first message, which is the hello, and stops there.
    fn resolve_hello_ops(spec: &SourceConfig) -> Result<Vec<Op>> {
        let scheme = source::scheme(spec)?;
        let request = Request::Resolve(ResolveRequest {
            protocol: PROTOCOL_VERSION,
            source: SourceRef {
                id: spec.id.clone(),
                kind: spec.kind.clone(),
                scheme: scheme.clone(),
            },
            config: source::config_json(spec)?,
            pointers: Vec::new(),
            state_dir: std::env::temp_dir(),
        });
        let mut declared = None;
        let run = source::open(spec, &scheme)?.run(&request, &mut |message| {
            if let Message::Hello { ops, .. } = message {
                declared = Some(ops);
            }
            bail!("stop after the first message")
        });
        declared.ok_or_else(|| anyhow!("{} sent no hello: {run:?}", spec.kind))
    }

    /// Each built-in source is asked live exactly when the hello of its resolve declares
    /// resolve, and `builtin_ops` gives that hello's declaration; a source that is not built in
    /// is asked, as its hello is read only when it runs.
    #[test]
    fn resolves_live_follows_each_built_in_sources_resolve_hello() -> Result<()> {
        for (kind, settings) in [
            ("github", ""),
            ("gmail", ""),
            ("slack", "workspace = \"example\"\n"),
            ("matrix", "homeserver = \"https://matrix.example.org\"\n"),
            ("drive", ""),
            ("calendar", "calendars = [\"primary\"]\n"),
        ] {
            let spec = spec(kind, settings)?;
            let declared = resolve_hello_ops(&spec)?;
            assert_eq!(
                source::builtin_ops(kind),
                Some(declared.as_slice()),
                "{kind}"
            );
            assert_eq!(
                resolves_live(&spec),
                declared.contains(&Op::Resolve),
                "{kind}"
            );
        }
        assert!(resolves_live(&spec("example-source", "")?));
        Ok(())
    }
}
