//! A full-text index over a loaded tree.
//!
//! Records carry their claims in frontmatter — the quote, the title, the statement, and the
//! people, dates and source pointers around them — so the index covers the whole of it beside
//! the markdown body. SQLite's FTS5 does the matching and BM25 the ranking; authority tier
//! breaks a tie, keeping a direct source ahead of a summary. A compound name a record writes
//! with a hyphen or a dot is also found by its joined form, and the other way round (`joined`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context as _, Result};
use rusqlite::Connection;
use serde_json::Value;

use crate::embed::{cosine, Embed, Embedding, MEANING_THRESHOLD};
use crate::tree::{Doc, Tier, Tree};

mod joined;

use joined::Joins;
pub(crate) use joined::{joinable, joined_spelling};

/// The tier value stored for a record that declares none. It sorts after every real tier.
const UNTIERED: i64 = 9;

/// Frontmatter keys whose text already has a column of its own. Anything else a record
/// declares — `owner`, `attendees`, `status`, `source`, a tree's own fields — goes to
/// [`Fields::attributes`], so `ctx search` can never call a term absent that the tree holds.
const COLUMN_KEYS: [&str; 2] = ["statement", "quote"];

/// One document that matched a query.
#[derive(Debug, Clone)]
pub struct Hit {
    /// The document's position in the tree it was built from. A path string cannot identify
    /// it: a file name is bytes, not text, and one undecodable name would break every lookup.
    pub position: usize,
    /// Tree-relative path, lossily decoded for display.
    pub path: String,
    /// BM25 relevance. The score is negative and a smaller number is a better match.
    pub score: f64,
    /// Authority tier 1–4, or `None` when the record declares none.
    pub tier: Option<u8>,
    /// Matching text, with the surrounding words FTS5 selected.
    pub snippet: String,
    /// This document matched only because its meaning is close, not because it holds a query
    /// word.
    pub by_meaning: bool,
}

/// What one query found: its hits, best first, and a notice when meaning search was asked for
/// but is unavailable, so the result is text alone.
#[derive(Debug, Clone, Default)]
pub struct Hits {
    pub hits: Vec<Hit>,
    pub notice: Option<String>,
}

/// The indexed text of one document, column by column. Borrowed where the document already
/// holds the text, so indexing a large tree copies only what it joins.
struct Fields<'a> {
    title: String,
    quote: String,
    statement: &'a str,
    aliases: String,
    /// Every other frontmatter value: owner, attendees, status, type, dates, source pointers
    /// and whatever else the tree's own record types declare.
    attributes: String,
    body: &'a str,
}

impl Fields<'_> {
    /// Each column's text, in the order the index stores the columns.
    fn texts(&self) -> [&str; 6] {
        [
            &self.title,
            &self.quote,
            self.statement,
            &self.aliases,
            &self.attributes,
            self.body,
        ]
    }
}

/// Appends every scalar in a frontmatter value as its text, skipping the keys that have
/// their own column. A number or a boolean is a term a reader may search by, so it is
/// indexed like a string.
fn push_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Number(number) => out.push(number.to_string()),
        Value::Bool(flag) => out.push(flag.to_string()),
        Value::Array(values) => {
            for value in values {
                push_strings(value, out);
            }
        }
        Value::Object(entries) => {
            for (key, value) in entries {
                if !COLUMN_KEYS.contains(&key.as_str()) {
                    push_strings(value, out);
                }
            }
        }
        Value::Null => {}
    }
}

fn fields(doc: &Doc) -> Fields<'_> {
    let front = &doc.front;
    let title = [
        front.title.as_deref(),
        front.name.as_deref(),
        front.what.as_deref(),
        front.question.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n");

    let mut other: Vec<String> = [
        front.kind.as_deref(),
        front.status.as_deref(),
        front.owner.as_deref(),
    ]
    .into_iter()
    .flatten()
    .chain(front.waiting_on.iter().map(String::as_str))
    .chain(front.tracked_by.iter().map(String::as_str))
    .map(str::to_owned)
    .collect();
    for date in [
        front.date,
        front.opened,
        front.due,
        front.revisit_by,
        front.last_reviewed,
    ]
    .into_iter()
    .flatten()
    {
        other.push(date.to_string());
    }
    for entry in &front.quotes {
        if let Some(source) = entry.source.as_deref() {
            other.push(source.to_owned());
        }
    }
    for source in front.source_entries() {
        for (key, value) in source {
            if !COLUMN_KEYS.contains(&key.as_str()) {
                push_strings(value, &mut other);
            }
        }
    }
    for (key, value) in &front.extra {
        if !COLUMN_KEYS.contains(&key.as_str()) {
            push_strings(value, &mut other);
        }
    }
    // A tree repeats a value across fields — one source pointer under `source`, `sources`
    // and every `quotes` entry — and one copy is all a search needs.
    let mut seen = HashSet::new();
    other.retain(|value| seen.insert(value.clone()));
    // Frontmatter that did not parse leaves every typed field empty, so index its text as it
    // stands: the tree holds those terms, and a search must not call them absent.
    if doc.front_error.is_some() {
        other.push(doc.frontmatter_text().into_owned());
    }

    Fields {
        title,
        quote: front.quote_texts().join("\n"),
        statement: front.extra_str("statement").unwrap_or_default(),
        aliases: front.aliases.join("\n"),
        attributes: other.join("\n"),
        body: doc.body(),
    }
}

/// Every text a search may match in one document, in the order the index stores it.
#[must_use]
pub fn document_text(doc: &Doc) -> String {
    fields(doc).texts().join("\n")
}

/// Builds an FTS5 query from free text: every word, any of which may match, and the join
/// variants `joins` finds for the words.
///
/// Each word becomes an FTS5 string literal, so query punctuation and the operator words
/// `AND`, `OR` and `NOT` are searched for rather than obeyed.
fn match_query(query: &str, joins: &Joins) -> Option<String> {
    let words: Vec<&str> = query
        .split_whitespace()
        .filter(|term| term.chars().any(char::is_alphanumeric))
        .collect();
    let variants = joins.variants(&words);
    let terms: Vec<String> = words
        .iter()
        .copied()
        .chain(variants.iter().map(String::as_str))
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

pub struct Index {
    connection: Connection,
    /// The joined form of every compound name the tree holds, for the queries that name one.
    joins: Joins,
    meaning: Option<Meaning>,
    /// Set when meaning search was asked for but is unavailable, so a result is text alone.
    notice: Option<String>,
    /// The row of each document in the full-text table, by the document's position in the tree
    /// this index answers for. A row keeps its id while the tree is reloaded around it
    /// ([`Index::carry`]); its position is read here, never stored in the row.
    rows: Vec<i64>,
    /// The position of each row's document: `rows` read the other way.
    row_positions: HashMap<i64, usize>,
}

/// The record vectors one index holds, and the embedder it asks for a query's vector.
struct Meaning {
    embedder: Arc<dyn Embed>,
    records: Vec<Vectored>,
}

/// One document's embedding, beside what a meaning-only hit needs to stand on its own.
struct Vectored {
    position: usize,
    path: String,
    tier: Option<u8>,
    preview: String,
    /// `None` until it is embedded, when [`Index::carry`] or a failed [`Index::build`] left it.
    vector: Option<Vec<f32>>,
}

/// The most changed documents [`Index::carry`] embeds itself. A carry runs while the server's tree
/// is held, and a model may take one text a call, so each document adds a network call to the time
/// every other request waits. A carry leaves any more to [`Index::unembedded`].
const CARRY_EMBEDS: usize = 8;

/// One document of an index that has no vector yet, and the embedder to ask for it. It borrows
/// nothing of the index, so the call is made with the tree free.
pub(crate) struct Unembedded {
    embedder: Arc<dyn Embed>,
    pub(crate) rel: PathBuf,
    text: String,
}

impl Unembedded {
    /// Asks the embedder for this document's vector.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedder fails or answers no vector.
    pub(crate) fn embed(&self) -> Result<Vec<f32>> {
        self.embedder
            .embed(&[self.text.as_str()])
            .and_then(|made| {
                made.into_iter()
                    .next()
                    .context("the embedder gave no vector")
            })
            .with_context(|| format!("embedding {}", self.rel.display()))
    }
}

/// Standard reciprocal-rank-fusion constant: a rank's weight is `1/(K + rank)`.
const RRF_K: f64 = 60.0;

impl Index {
    /// Indexes every document in `tree`, and embeds each one when `embedding` is ready.
    ///
    /// When meaning search is configured but its embeddings cannot be computed — a dev box
    /// with no Google credential — the index keeps a text-only form and a notice, rather than
    /// failing, so `ctx search` still answers.
    ///
    /// # Errors
    ///
    /// Returns an error when the in-memory database cannot be created or written.
    pub fn build(tree: &Tree, embedding: &Embedding) -> Result<Self> {
        let mut connection = Connection::open_in_memory().context("opening the search index")?;
        connection
            .execute_batch(
                "CREATE VIRTUAL TABLE documents USING fts5(
                     title, quote, statement, aliases, attributes, body,
                     path UNINDEXED, tier UNINDEXED,
                     tokenize = 'unicode61'
                 );",
            )
            .context("creating the search index")?;
        let mut joins = Joins::default();
        let mut rows = Vec::with_capacity(tree.docs.len());
        let transaction = connection
            .transaction()
            .context("indexing the tree in one transaction")?;
        for (position, doc) in tree.docs.iter().enumerate() {
            let row = i64::try_from(position)
                .unwrap_or(i64::MAX)
                .saturating_add(1);
            insert_doc(&transaction, &mut joins, row, doc)?;
            rows.push(row);
        }
        transaction
            .commit()
            .context("committing the search index")?;
        let (meaning, notice) = match embedding {
            Embedding::Off => (None, None),
            Embedding::Ready(embedder) => {
                let (records, notice) = match embed_records(tree, embedder.as_ref()) {
                    Ok(records) => (records, None),
                    Err(error) => (
                        tree.docs
                            .iter()
                            .enumerate()
                            .map(|(position, doc)| vectored(position, doc, None))
                            .collect(),
                        Some(format!("meaning search is off; {error:#}")),
                    ),
                };
                let embedder = Arc::clone(embedder);
                (Some(Meaning { embedder, records }), notice)
            }
        };
        Ok(Self {
            connection,
            joins,
            meaning,
            notice,
            row_positions: positions_of(&rows),
            rows,
        })
    }

    /// This index, built for `old`, brought to `new`, the tree a write or a pull loaded in its
    /// place: each document whose file changed, went or came is taken out, indexed and embedded
    /// again, and every other one keeps its row and its vector. It answers every query as
    /// [`Index::build`] of `new` would (`a_carried_index_answers_as_a_rebuilt_one`), at the cost
    /// of the changed documents alone, where a build reads and embeds every one.
    ///
    /// When more than [`CARRY_EMBEDS`] documents changed, or some wait for a vector already, none
    /// is embedded here: each is found by its text alone until [`Index::embedded`] gives it the
    /// vector [`Index::unembedded`] asks for. So does one whose call fails.
    ///
    /// `old` must be the tree this index was built for, as [`crate::context::Context::replace`]
    /// passes it: the index keeps no copy of that tree's text, so only a tree with another number
    /// of documents is told apart from it.
    ///
    /// # Errors
    ///
    /// Returns an error when `old` holds another number of documents than this index, or when a
    /// changed document cannot be indexed. The index is then gone, and the next search builds one.
    pub fn carry(mut self, old: &Tree, new: &Tree) -> Result<Self> {
        if self.rows.len() != old.docs.len() {
            bail!(
                "the index holds {} documents and the tree it was built for {}",
                self.rows.len(),
                old.docs.len()
            );
        }
        let old_positions: HashMap<&Path, usize> = old
            .docs
            .iter()
            .enumerate()
            .map(|(position, doc)| (doc.rel.as_path(), position))
            .collect();
        let mut unchanged = vec![false; old.docs.len()];
        let from_old: Vec<Option<usize>> = new
            .docs
            .iter()
            .map(|doc| {
                let position = *old_positions.get(doc.rel.as_path())?;
                let same = old.docs.get(position)?.raw == doc.raw;
                if same {
                    if let Some(slot) = unchanged.get_mut(position) {
                        *slot = true;
                    }
                }
                same.then_some(position)
            })
            .collect();

        let mut next_row = self
            .rows
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let mut rows = Vec::with_capacity(new.docs.len());
        let transaction = self
            .connection
            .transaction()
            .context("updating the search index in one transaction")?;
        for ((doc, row), kept) in old.docs.iter().zip(&self.rows).zip(&unchanged) {
            if !kept {
                transaction
                    .execute("DELETE FROM documents WHERE rowid = ?1", [row])
                    .with_context(|| format!("taking {} out of the index", doc.rel.display()))?;
                for text in fields(doc).texts() {
                    self.joins.remove(text);
                }
            }
        }
        for (doc, from) in new.docs.iter().zip(&from_old) {
            if let Some(row) = from.and_then(|position| self.rows.get(position)) {
                rows.push(*row);
            } else {
                insert_doc(&transaction, &mut self.joins, next_row, doc)?;
                rows.push(next_row);
                next_row = next_row.saturating_add(1);
            }
        }
        transaction
            .commit()
            .context("committing the search index")?;
        if let Some(meaning) = self.meaning.take() {
            self.meaning = Some(meaning.carry(new, &from_old));
            self.clear_notice();
        }
        self.row_positions = positions_of(&rows);
        self.rows = rows;
        Ok(self)
    }

    /// The first document of `tree`, the tree this index answers for, that has no vector yet and is
    /// not in `but`; `None` when there is none, or when meaning search is not configured.
    pub(crate) fn unembedded(&self, tree: &Tree, but: &BTreeSet<PathBuf>) -> Option<Unembedded> {
        let meaning = self.meaning.as_ref()?;
        tree.docs
            .iter()
            .zip(&meaning.records)
            .find(|(doc, record)| record.vector.is_none() && !but.contains(&doc.rel))
            .map(|(doc, _)| Unembedded {
                embedder: Arc::clone(&meaning.embedder),
                rel: doc.rel.clone(),
                text: document_text(doc),
            })
    }

    /// Gives the document `made` was of `vector`, unless it went or its text changed since. `tree`
    /// is the tree this index answers for. The notice of a failed build goes with the last one
    /// given.
    pub(crate) fn embedded(&mut self, tree: &Tree, made: &Unembedded, vector: Vec<f32>) {
        let Some(meaning) = self.meaning.as_mut() else {
            return;
        };
        let found = tree
            .docs
            .iter()
            .zip(&mut meaning.records)
            .find(|(doc, _)| doc.rel == made.rel);
        if let Some((doc, record)) = found {
            if document_text(doc) == made.text {
                record.vector = Some(vector);
            }
        }
        self.clear_notice();
    }

    /// Drops the notice of a failed build once every document has its vector.
    fn clear_notice(&mut self) {
        if self.notice.is_some() && self.meaning.as_ref().is_some_and(Meaning::whole) {
            self.notice = None;
        }
    }

    /// Returns the documents that match `query`, best match first.
    ///
    /// With meaning search off, the result is the text match alone, ranked by BM25 and then by
    /// authority tier. With it on, a record whose meaning is close is found even when it shares
    /// no word with the query, and the two rankings are fused by reciprocal rank.
    ///
    /// `limit` of 0 returns every match.
    ///
    /// # Errors
    ///
    /// Returns an error when the index cannot be queried.
    pub fn search(&self, query: &str, limit: usize) -> Result<Hits> {
        let lexical = self.lexical(query)?;
        let keep = if limit == 0 { usize::MAX } else { limit };
        let on = self.meaning.as_ref().filter(|_| self.notice.is_none());
        let Some(meaning) = on else {
            return Ok(Hits {
                hits: lexical.into_iter().take(keep).collect(),
                notice: self.notice.clone(),
            });
        };
        let query_vector = match meaning.embedder.embed_queries(&[query]) {
            Ok(vectors) => vectors.into_iter().next(),
            Err(error) => {
                return Ok(Hits {
                    hits: lexical.into_iter().take(keep).collect(),
                    notice: Some(format!("meaning search is off for this query; {error:#}")),
                })
            }
        };
        let Some(query_vector) = query_vector else {
            return Ok(Hits {
                hits: lexical.into_iter().take(keep).collect(),
                notice: self.notice.clone(),
            });
        };
        let hits = fuse(&lexical, meaning, &query_vector, keep);
        Ok(Hits {
            hits,
            notice: self.notice.clone(),
        })
    }

    /// The text matches for `query`, ranked by BM25, then tier, then position in the tree, every
    /// match returned. The position breaks a tie the same way however the rows were added.
    fn lexical(&self, query: &str) -> Result<Vec<Hit>> {
        let Some(match_query) = match_query(query, &self.joins) else {
            return Ok(Vec::new());
        };
        let mut statement = self
            .connection
            .prepare(
                "SELECT rowid AS row,
                        path,
                        CAST(tier AS INTEGER) AS tier_number,
                        bm25(documents, 4.0, 4.0, 3.0, 2.0, 2.0, 1.0) AS score,
                        snippet(documents, -1, '', '', '…', 12) AS snippet
                 FROM documents
                 WHERE documents MATCH ?1",
            )
            .context("preparing the search query")?;
        let mut hits = statement
            .query_map(rusqlite::params![match_query], |row| {
                let tier: i64 = row.get("tier_number")?;
                let row_id: i64 = row.get("row")?;
                Ok((
                    tier,
                    row_id,
                    Hit {
                        position: usize::MAX,
                        path: row.get("path")?,
                        score: row.get("score")?,
                        tier: u8::try_from(tier).ok().filter(|tier| *tier < 5),
                        snippet: row.get("snippet")?,
                        by_meaning: false,
                    },
                ))
            })
            .context("running the search query")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("reading search results")?
            .into_iter()
            .map(|(tier, row, mut hit)| {
                hit.position = *self
                    .row_positions
                    .get(&row)
                    .with_context(|| format!("search row {row} names no document"))?;
                Ok((tier, hit))
            })
            .collect::<Result<Vec<_>>>()?;
        hits.sort_by(|(left_tier, left), (right_tier, right)| {
            left.score
                .total_cmp(&right.score)
                .then(left_tier.cmp(right_tier))
                .then(left.position.cmp(&right.position))
        });
        Ok(hits.into_iter().map(|(_, hit)| hit).collect())
    }
}

impl Meaning {
    /// Whether every document has its vector.
    fn whole(&self) -> bool {
        self.records.iter().all(|record| record.vector.is_some())
    }

    /// These vectors, brought to `new`: `from_old` names, for each of its documents, the
    /// position of the same unchanged document in the tree these vectors were made for, whose
    /// vector moves to it. Every other document is embedded here when they are at most
    /// [`CARRY_EMBEDS`] and no document waits for its vector already; one that is not, or whose
    /// call fails, waits for [`Index::embedded`].
    fn carry(self, new: &Tree, from_old: &[Option<usize>]) -> Self {
        let changed = from_old.iter().filter(|from| from.is_none()).count();
        let embeds = changed <= CARRY_EMBEDS && self.whole();
        let texts = new
            .docs
            .iter()
            .zip(from_old)
            .filter(|(_, from)| embeds && from.is_none())
            .map(|(doc, _)| document_text(doc))
            .collect::<Vec<_>>();
        let refs = texts.iter().map(String::as_str).collect::<Vec<_>>();
        // Only an unchanged document's vector is kept; the others are let go before any is
        // embedded, so the vectors held at once are never more than the new tree's.
        let reused: HashSet<usize> = from_old.iter().flatten().copied().collect();
        let mut kept: Vec<Option<Vec<f32>>> = self
            .records
            .into_iter()
            .enumerate()
            .map(|(position, record)| record.vector.filter(|_| reused.contains(&position)))
            .collect();
        // A failure is said by the pass that asks again, not here.
        let mut fresh = self
            .embedder
            .embed(&refs)
            .ok()
            .filter(|made| made.len() == refs.len())
            .unwrap_or_default()
            .into_iter();
        let records = new
            .docs
            .iter()
            .zip(from_old)
            .enumerate()
            .map(|(position, (doc, from))| {
                let vector = match from {
                    Some(old_position) => kept.get_mut(*old_position).and_then(Option::take),
                    None => fresh.next(),
                };
                vectored(position, doc, vector)
            })
            .collect();
        Self {
            embedder: self.embedder,
            records,
        }
    }
}

/// Puts one document in the full-text table as row `row`, and keeps its compound names.
fn insert_doc(connection: &Connection, joins: &mut Joins, row: i64, doc: &Doc) -> Result<()> {
    let fields = fields(doc);
    for text in fields.texts() {
        joins.add(text);
    }
    let path = doc.rel.to_string_lossy();
    let tier = doc
        .front
        .best_tier()
        .map_or(UNTIERED, |tier| i64::from(tier.number()));
    connection
        .prepare_cached(
            "INSERT INTO documents
                 (rowid, title, quote, statement, aliases, attributes, body, path, tier)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .context("preparing the index insert")?
        .execute(rusqlite::params![
            row,
            fields.title,
            fields.quote,
            fields.statement,
            fields.aliases,
            fields.attributes,
            fields.body,
            path,
            tier,
        ])
        .with_context(|| format!("indexing {path}"))?;
    Ok(())
}

/// Each row's position, from the rows listed by position.
fn positions_of(rows: &[i64]) -> HashMap<i64, usize> {
    rows.iter()
        .enumerate()
        .map(|(position, row)| (*row, position))
        .collect()
}

/// What a meaning hit needs of the document at `position`, beside its vector.
fn vectored(position: usize, doc: &Doc, vector: Option<Vec<f32>>) -> Vectored {
    Vectored {
        position,
        path: doc.rel.to_string_lossy().into_owned(),
        tier: doc.front.best_tier().map(Tier::number),
        preview: preview(doc),
        vector,
    }
}

/// Embeds every document, so a query can be matched to it by meaning.
fn embed_records(tree: &Tree, embedder: &dyn Embed) -> Result<Vec<Vectored>> {
    let texts = tree.docs.iter().map(document_text).collect::<Vec<_>>();
    let refs = texts.iter().map(String::as_str).collect::<Vec<_>>();
    let vectors = embedder.embed(&refs)?;
    if vectors.len() != tree.docs.len() {
        anyhow::bail!(
            "the embedder returned {} vectors for {} documents",
            vectors.len(),
            tree.docs.len()
        );
    }
    Ok(tree
        .docs
        .iter()
        .enumerate()
        .zip(vectors)
        .map(|((position, doc), vector)| vectored(position, doc, Some(vector)))
        .collect())
}

/// Fuses the text ranking with the meaning ranking by reciprocal rank, then keeps the best.
fn fuse(lexical: &[Hit], meaning: &Meaning, query_vector: &[f32], keep: usize) -> Vec<Hit> {
    let mut meaning_hits = meaning
        .records
        .iter()
        .filter_map(|record| {
            let score = cosine(query_vector, record.vector.as_ref()?);
            (score >= MEANING_THRESHOLD).then_some((record.position, score))
        })
        .collect::<Vec<_>>();
    meaning_hits.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut fused: BTreeMap<usize, f64> = BTreeMap::new();
    for (rank, hit) in lexical.iter().enumerate() {
        *fused.entry(hit.position).or_default() += rrf_weight(rank);
    }
    for (rank, (position, _)) in meaning_hits.iter().enumerate() {
        *fused.entry(*position).or_default() += rrf_weight(rank);
    }

    let lexical_by_position = lexical
        .iter()
        .map(|hit| (hit.position, hit))
        .collect::<BTreeMap<_, _>>();

    let mut ranked = fused.into_iter().collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                tier_rank(
                    lexical_by_position.get(&left.0),
                    meaning.records.get(left.0),
                )
                .cmp(&tier_rank(
                    lexical_by_position.get(&right.0),
                    meaning.records.get(right.0),
                ))
            })
    });

    ranked
        .into_iter()
        .take(keep)
        .filter_map(|(position, score)| {
            if let Some(hit) = lexical_by_position.get(&position) {
                let mut hit = (*hit).clone();
                hit.score = score;
                hit.by_meaning = false;
                Some(hit)
            } else {
                let record = meaning.records.get(position)?;
                Some(Hit {
                    position,
                    path: record.path.clone(),
                    score,
                    tier: record.tier,
                    snippet: record.preview.clone(),
                    by_meaning: true,
                })
            }
        })
        .collect()
}

/// The reciprocal-rank weight of a zero-based rank: `1/(K + rank + 1)`.
fn rrf_weight(rank: usize) -> f64 {
    let rank = u32::try_from(rank.saturating_add(1)).unwrap_or(u32::MAX);
    1.0 / (RRF_K + f64::from(rank))
}

/// The tier value used to break a fusion tie: a direct source precedes a summary.
fn tier_rank(lexical: Option<&&Hit>, meaning: Option<&Vectored>) -> i64 {
    lexical
        .map(|hit| hit.tier)
        .or_else(|| meaning.map(|record| record.tier))
        .flatten()
        .map_or(UNTIERED, i64::from)
}

/// A short line of a document, shown for a hit that matched only by meaning.
fn preview(doc: &Doc) -> String {
    doc.body()
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .or(doc.front.title.as_deref())
        .unwrap_or("")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{match_query, Joins};

    fn query(text: &str) -> Option<String> {
        match_query(text, &Joins::default())
    }

    /// Two neighbouring words also search for their joined form, which a tree that holds no
    /// such word matches nowhere, so the ranking of every record is as the words alone give it.
    #[test]
    fn query_words_are_literals_joined_by_or() {
        assert_eq!(
            query("vendor renewal").as_deref(),
            Some("\"vendor\" OR \"renewal\" OR \"vendorrenewal\"")
        );
        assert_eq!(query("vendor").as_deref(), Some("\"vendor\""));
    }

    #[test]
    fn an_operator_word_is_searched_for_not_obeyed() {
        assert_eq!(query("AND").as_deref(), Some("\"AND\""));
    }

    #[test]
    fn a_quoted_term_cannot_escape_its_literal() {
        assert_eq!(
            query("say \"hi\"").as_deref(),
            Some("\"say\" OR \"\"\"hi\"\"\" OR \"sayhi\"")
        );
    }

    #[test]
    fn punctuation_only_queries_match_nothing() {
        assert_eq!(query("  -- ").as_deref(), None);
    }

    mod carry {
        use std::collections::BTreeSet;
        use std::path::{Path, PathBuf};
        use std::sync::{Arc, Mutex};

        use anyhow::{Context as _, Result};

        use crate::config::TreeConfig;
        use crate::embed::{Embed, Embedding};
        use crate::index::{Hit, Index, CARRY_EMBEDS};
        use crate::tree::Tree;

        /// Points each text by the words it holds, so texts that share words mean the same thing,
        /// and keeps every record text it is asked to embed. Queries are not kept.
        struct Words(Mutex<Vec<String>>);

        impl Words {
            fn vector(text: &str) -> Vec<f32> {
                let mut vector = vec![0.0_f32; 16];
                for word in text.split(|c: char| !c.is_alphanumeric()) {
                    let word = word.to_lowercase();
                    if word.len() < 4 {
                        continue;
                    }
                    let slot = word.bytes().fold(0_usize, |sum, byte| {
                        sum.wrapping_mul(31).wrapping_add(usize::from(byte))
                    }) % 16;
                    if let Some(value) = vector.get_mut(slot) {
                        *value += 1.0;
                    }
                }
                let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
                if norm > 0.0 {
                    for value in &mut vector {
                        *value /= norm;
                    }
                }
                vector
            }

            fn asked(&self) -> Vec<String> {
                self.0.lock().map(|asked| asked.clone()).unwrap_or_default()
            }
        }

        impl Embed for Words {
            fn model(&self) -> &'static str {
                "words-1"
            }

            fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
                if let Ok(mut asked) = self.0.lock() {
                    asked.extend(texts.iter().map(|text| (*text).to_owned()));
                }
                Ok(texts.iter().map(|text| Self::vector(text)).collect())
            }

            fn embed_queries(&self, queries: &[&str]) -> Result<Vec<Vec<f32>>> {
                Ok(queries.iter().map(|query| Self::vector(query)).collect())
            }
        }

        fn root(label: &str) -> Result<PathBuf> {
            let root = std::env::temp_dir()
                .join(format!("ctx-index-carry-{label}-{}", std::process::id()));
            if root.exists() {
                std::fs::remove_dir_all(&root)?;
            }
            std::fs::create_dir_all(&root)?;
            Ok(root)
        }

        fn write(root: &Path, path: &str, title: &str, body: &str) -> Result<()> {
            let file = root.join(path);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&file, format!("---\ntitle: {title}\n---\n{body}\n"))
                .with_context(|| format!("writing {}", file.display()))
        }

        /// What a reader of one hit sees, with the score rounded past any float noise.
        fn seen(hits: &[Hit]) -> Vec<(usize, String, i64, Option<u8>, String, bool)> {
            hits.iter()
                .map(|hit| {
                    #[allow(clippy::cast_possible_truncation, reason = "a rounded score")]
                    let score = (hit.score * 1e9).round() as i64;
                    (
                        hit.position,
                        hit.path.clone(),
                        score,
                        hit.tier,
                        hit.snippet.clone(),
                        hit.by_meaning,
                    )
                })
                .collect()
        }

        /// A write that changes one record, removes one and adds one ahead of the rest leaves an
        /// index carried across it that answers every query as one built from the new tree
        /// does, compound names and meaning hits included, and it embeds only the two records
        /// the write changed.
        #[test]
        fn a_carried_index_answers_as_a_rebuilt_one() -> Result<()> {
            let root = root("rebuilt")?;
            write(
                &root,
                "people/ada.md",
                "Ada Lovelace\ntier: 1",
                "Ada runs the Blendo-Matic launch.",
            )?;
            write(
                &root,
                "projects/gateway.md",
                "Model gateway",
                "The gateway ships in January.",
            )?;
            write(
                &root,
                "notes/old.md",
                "Café-Matic notes",
                "Notes on the Café-Matic trial.",
            )?;
            write(
                &root,
                "notes/keep.md",
                "Gateway reading",
                "Reading about gateways, launch plans and the café matic machine.",
            )?;
            let words = Arc::new(Words(Mutex::new(Vec::new())));
            let embedding = Embedding::Ready(words.clone());
            let before = Tree::load(&root, &TreeConfig::default())?;
            let built = Index::build(&before, &embedding)?;
            let at_build = words.asked().len();

            write(
                &root,
                "projects/gateway.md",
                "Model gateway",
                "The gateway now ships in February.",
            )?;
            std::fs::remove_file(root.join("notes/old.md"))?;
            write(
                &root,
                "aaa/new.md",
                "New gateway record",
                "A Blendo-Matic gateway launch plan.",
            )?;
            let after = Tree::load(&root, &TreeConfig::default())?;
            let carried = built.carry(&before, &after)?;
            let embedded_by_carry = words.asked().split_off(at_build);
            let rebuilt = Index::build(&after, &embedding)?;
            std::fs::remove_dir_all(&root)?;

            assert_eq!(
                embedded_by_carry.len(),
                2,
                "the carry embedded {embedded_by_carry:?}"
            );
            for query in [
                "gateway",
                "February January",
                "blendomatic",
                "Blendo-Matic",
                "cafematic",
                "café matic",
                "Ada launch",
                "gateways reading plans",
            ] {
                assert_eq!(
                    seen(&carried.search(query, 0)?.hits),
                    seen(&rebuilt.search(query, 0)?.hits),
                    "query {query:?}"
                );
            }
            Ok(())
        }

        /// A reload that changes more documents than a carry embeds asks the embedder for none of
        /// them: each is found by its text at once, and by its meaning as in a rebuilt index once
        /// its vector is made, whatever other reload came between. A vector made of a text that
        /// changed since is not taken.
        #[test]
        fn a_large_reload_is_embedded_after_it() -> Result<()> {
            let root = root("large")?;
            let paths = (0..=CARRY_EMBEDS)
                .map(|n| format!("notes/n{n}.md"))
                .collect::<Vec<_>>();
            for path in &paths {
                write(&root, path, "Gateway note", "The gateway ships in January.")?;
            }
            write(&root, "keep.md", "Kept", "Reading about launch plans.")?;
            let words = Arc::new(Words(Mutex::new(Vec::new())));
            let embedding = Embedding::Ready(words.clone());
            let first = Tree::load(&root, &TreeConfig::default())?;
            let built = Index::build(&first, &embedding)?;
            let none = BTreeSet::new();
            assert!(built.unembedded(&first, &none).is_none());
            let at_build = words.asked().len();

            for path in &paths {
                write(
                    &root,
                    path,
                    "Gateway note",
                    "The gateway ships in February.",
                )?;
            }
            let second = Tree::load(&root, &TreeConfig::default())?;
            let carried = built.carry(&first, &second)?;
            assert_eq!(carried.search("February", 0)?.hits.len(), paths.len());
            let stale = carried
                .unembedded(&second, &none)
                .context("nothing is left to embed")?;

            // That one changes again before its vector is there.
            let again = stale.rel.to_string_lossy().into_owned();
            write(&root, &again, "Gateway note", "It ships in March.")?;
            let third = Tree::load(&root, &TreeConfig::default())?;
            let mut carried = carried.carry(&second, &third)?;
            assert_eq!(words.asked().len(), at_build, "a carry embedded");
            carried.embedded(&third, &stale, stale.embed()?);
            let mut made = 0;
            while let Some(next) = carried.unembedded(&third, &none) {
                carried.embedded(&third, &next, next.embed()?);
                made += 1;
            }
            assert_eq!(made, paths.len(), "the stale vector was taken");
            let rebuilt = Index::build(&third, &embedding)?;
            std::fs::remove_dir_all(&root)?;
            for query in ["February", "March", "gateway launch", "ships plans"] {
                assert_eq!(
                    seen(&carried.search(query, 0)?.hits),
                    seen(&rebuilt.search(query, 0)?.hits),
                    "query {query:?}"
                );
            }
            Ok(())
        }

        /// An index carried from a tree with another number of documents than it was built for
        /// is refused, so a caller builds a fresh one instead of answering from the wrong rows.
        #[test]
        fn an_index_is_not_carried_from_a_tree_of_another_size() -> Result<()> {
            let root = root("other")?;
            write(&root, "one.md", "One", "first")?;
            let one = Tree::load(&root, &TreeConfig::default())?;
            write(&root, "two.md", "Two", "second")?;
            let two = Tree::load(&root, &TreeConfig::default())?;
            let built = Index::build(&one, &Embedding::Off)?;
            let carried = built.carry(&two, &one);
            std::fs::remove_dir_all(&root)?;
            assert!(carried.is_err());
            Ok(())
        }
    }
}
