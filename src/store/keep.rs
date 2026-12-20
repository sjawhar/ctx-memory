//! Which records a store's index holds whole.

use std::collections::BTreeSet;

use anyhow::Result;

use crate::context::Context;
use crate::eligibility::Eligibility;
use crate::pointer::Schemes;
use crate::record::Record;

/// Which records a store's index holds whole, body and all.
///
/// It holds whole every record the eligibility rule keeps, every context record (the fetch keeps
/// those whatever the rule says), every record the tree cites or whose named thread the tree
/// cites, and every version of a message it already holds whole. Every other record is a message
/// the rule drops that nothing cites, and the index notes it without its body: its pointer,
/// version, thread, times and the window that holds it. A read that reaches such a record reads
/// it from that window and writes nothing, so what a reader gets is the same either way. On a
/// share fetched before the rule existed those messages are most of what it holds.
pub struct Keep<'a> {
    rule: Eligibility,
    cited: Cited<'a>,
}

/// The pointers the tree cites.
enum Cited<'a> {
    /// Read already.
    Read(BTreeSet<String>),
    /// The citations of `context`'s tree, which it reads once, the first time a record the rule
    /// drops or a load asks for them ([`Context::cited`]).
    Tree {
        context: &'a Context,
        schemes: Schemes,
    },
}

impl Keep<'static> {
    /// Holds every record whole, as a store with no eligibility rule does.
    #[must_use]
    pub fn everything() -> Self {
        Self::with(Eligibility::off(), BTreeSet::new())
    }

    /// Holds whole what `rule` keeps and every message in `cited`, and the threads in `cited`.
    #[must_use]
    pub fn with(rule: Eligibility, cited: BTreeSet<String>) -> Self {
        Self {
            rule,
            cited: Cited::Read(cited),
        }
    }

    /// [`Keep::of`] with the tree's citations read now, for a caller that gives the tree back
    /// before the store uses it, as `ctx serve`'s start does before it rebuilds the index.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree's pointer schemes cannot be read.
    pub fn read_now(context: &Context) -> Result<Self> {
        let schemes = crate::source::configured_schemes(&context.config.sources)?;
        Ok(Self::with(
            rule_of(context),
            context.cited(&schemes).clone(),
        ))
    }

    /// What the tree of `context`'s eligibility rule keeps, with no citation read: for a caller
    /// that stores only windows the fetch wrote under that rule, which hold no message it drops.
    /// A message it notes without its body is read from its window when a read names it.
    #[must_use]
    pub fn without_citations(context: &Context) -> Self {
        Self::with(rule_of(context), BTreeSet::new())
    }

    /// What a load that runs with the tree given back keeps whole, read while the tree is held.
    /// When the index of `context`'s tree needs a rebuild ([`super::Store::needs_rebuild`]), the
    /// tree's citations are read now ([`Keep::read_now`]), so the rebuild never notes a message
    /// the tree cites. Otherwise no citation is read ([`Keep::without_citations`]): a load of a
    /// usable index only reads new windows in, which hold no message the rule drops, and a read
    /// that names a message noted without its body reads it from its window. The check opens the
    /// index's file and reads its schema version; reading every record's citations of a tree a
    /// write or a pull just loaded took seconds on a tree of 10,000 records.
    ///
    /// # Errors
    ///
    /// Returns an error when the state directory cannot be resolved, the index's file cannot be
    /// read, or the tree's pointer schemes cannot be read.
    pub fn for_load(context: &Context) -> Result<Self> {
        if super::Store::needs_rebuild(context.state()?)? {
            Self::read_now(context)
        } else {
            Ok(Self::without_citations(context))
        }
    }
}

impl<'a> Keep<'a> {
    /// What the tree of `context` keeps: its eligibility rule, and the messages its records
    /// cite, read from the tree once a record the rule drops is stored or a load finds the index
    /// noting messages ([`crate::store::Store::load`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the tree's pointer schemes cannot be read.
    pub fn of(context: &'a Context) -> Result<Self> {
        Self::citing(context, context)
    }

    /// What the tree of `context` keeps, with the citations of the tree of `published` in place
    /// of its own: for a server write's checks, which load the index from the tree the write
    /// makes before that tree is published, so that a citation only the write makes holds
    /// nothing whole unless the write is published.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree's pointer schemes cannot be read.
    pub fn citing(context: &Context, published: &'a Context) -> Result<Self> {
        Ok(Self {
            rule: rule_of(context),
            cited: Cited::Tree {
                context: published,
                schemes: crate::source::configured_schemes(&published.config.sources)?,
            },
        })
    }

    /// Whether the index holds `record` whole, by what the record carries alone; a later
    /// version of a message the index holds whole is held whole too, which the store decides.
    pub(crate) fn keeps(&self, record: &Record) -> bool {
        record.context || self.rule.admits(record) || {
            let cited = self.cited();
            cited.contains(&record.pointer)
                || record
                    .thread
                    .as_deref()
                    .is_some_and(|thread| cited.contains(thread))
        }
    }

    /// The fingerprint of the eligibility rule, which a store records with each message it notes.
    pub(crate) fn rule_fingerprint(&self) -> u64 {
        self.rule.fingerprint()
    }

    /// The pointers the tree cites, with the thread each names.
    fn cited(&self) -> &BTreeSet<String> {
        match &self.cited {
            Cited::Read(cited) => cited,
            Cited::Tree { context, schemes } => context.cited(schemes),
        }
    }

    /// How the citations are known: as a set read already, or from a tree, record by record.
    pub(super) fn citations(&self) -> Citations<'_> {
        match &self.cited {
            Cited::Read(cited) => Citations::Read(cited),
            Cited::Tree { context, schemes } => Citations::Tree { context, schemes },
        }
    }
}

/// How a [`Keep`]'s citations are known ([`Keep::citations`]).
pub(super) enum Citations<'k> {
    /// A set read already, as the server's start reads it before it gives the tree back.
    Read(&'k BTreeSet<String>),
    /// The tree's own, each record's read when it is needed.
    Tree {
        context: &'k Context,
        schemes: &'k Schemes,
    },
}

/// The eligibility rule of `context`'s tree, or the rule that keeps every message when the tree
/// refuses its rule's settings. The index then holds every message whole, as it did before the
/// rule, so a command that judges no message answers as it did; each command that judges
/// messages reads the rule itself and reports the refusal.
fn rule_of(context: &Context) -> Eligibility {
    Eligibility::configured(&context.config).unwrap_or_else(|_| Eligibility::off())
}
