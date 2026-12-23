//! What each Google credential spent of its daily allowance of MCP requests, per Pacific date.
//!
//! Google counts the requests of its MCP servers against a daily allowance that turns over at
//! midnight in Mountain View, so the counts are kept per Pacific date (`America/Los_Angeles`), per
//! credential and per product. A credential is named by its fingerprint ([`super::Mcp`] makes
//! it), never by itself. One file, [`FILE`], holds the counts of every source that writes into
//! one directory: a fetch's is the data directory, which every machine that fetches the tree
//! shares, and a resolve's is the state base, since a resolve never writes the data directory.
//! Each change reads, changes and writes the file whole under an exclusive lock of a sibling file,
//! [`LOCK_FILE`], so two sources counting at once each keep the other's count. `ctx status`
//! ([`status`], [`print`]) adds up both directories' files for one date.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use super::Product;
use crate::atomic::write_private;
use crate::output::printable;
use crate::source::{FetchRequest, ResolveRequest};

/// The counts of one directory's sources.
pub const FILE: &str = "google-mcp-usage.json";
/// The file whose exclusive lock a change of [`FILE`] holds while it reads and writes it.
pub const LOCK_FILE: &str = "google-mcp-usage.lock";
/// Each write drops the dates more than this many days before the Pacific date it counts for, so
/// the file keeps at least the last 30 days and grows no further.
const KEPT_DAYS: i64 = 40;

/// Where one source's Google MCP requests are counted, and the source that makes them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Usage {
    dir: PathBuf,
    source: String,
}

impl Usage {
    /// Counts the requests of the source `source` in `dir`'s [`FILE`].
    #[must_use]
    pub const fn new(dir: PathBuf, source: String) -> Self {
        Self { dir, source }
    }

    /// Where a fetch counts: the data directory, the grandparent of its `state_dir`
    /// (`<data_dir>/sources/<id>`).
    #[must_use]
    pub fn for_fetch(request: &FetchRequest) -> Self {
        Self::above(&request.state_dir, &request.source.id)
    }

    /// Where a resolve counts: the state base, the grandparent of its `state_dir`
    /// (`<state_dir>/sources/<id>`), since a resolve never writes the shared data directory.
    #[must_use]
    pub fn for_resolve(request: &ResolveRequest) -> Self {
        Self::above(&request.state_dir, &request.source.id)
    }

    /// The grandparent of `state_dir`, or `state_dir` itself when it has none, for the source
    /// `source`.
    fn above(state_dir: &Path, source: &str) -> Self {
        let dir = state_dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(state_dir);
        Self::new(dir.to_path_buf(), source.to_owned())
    }

    /// The directory whose [`FILE`] holds the counts.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The source whose requests these are.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Counts one request of `product` that costs `cost` for the credential `fingerprint` on the
    /// Pacific date `date`, before it is sent; or, when that credential reached the product's
    /// daily limit on that date, counts nothing and answers Google's words of the limit, so the
    /// request is not sent.
    pub(super) fn charge(
        &self,
        fingerprint: &str,
        product: Product,
        date: NaiveDate,
        cost: u64,
    ) -> Result<Option<String>> {
        self.change(date, |days| {
            let credential = days.credential(date, fingerprint);
            if let Some(limit) = credential
                .products
                .get(product.name())
                .and_then(|spent| spent.daily_limit.clone())
            {
                return (Some(limit), false);
            }
            credential.sources.insert(self.source.clone());
            let spent = credential
                .products
                .entry(product.name().to_owned())
                .or_default();
            spent.requests = spent.requests.saturating_add(cost);
            (None, true)
        })
    }

    /// Marks that the credential `fingerprint` reached `product`'s daily limit on the Pacific date
    /// `date`, in Google's words `message`.
    pub(super) fn mark(
        &self,
        fingerprint: &str,
        product: Product,
        date: NaiveDate,
        message: &str,
    ) -> Result<()> {
        self.change(date, |days| {
            let credential = days.credential(date, fingerprint);
            credential.sources.insert(self.source.clone());
            credential
                .products
                .entry(product.name().to_owned())
                .or_default()
                .daily_limit = Some(message.to_owned());
            ((), true)
        })
    }

    /// Reads [`FILE`] under the lock of [`LOCK_FILE`], lets `change` change it, and writes it
    /// back whole, without the dates more than [`KEPT_DAYS`] before `today`, when `change` says it
    /// changed it.
    fn change<T>(
        &self,
        today: NaiveDate,
        change: impl FnOnce(&mut Days) -> (T, bool),
    ) -> Result<T> {
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let lock_path = self.dir.join(LOCK_FILE);
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        fs2::FileExt::lock_exclusive(&lock)
            .with_context(|| format!("locking {}", lock_path.display()))?;
        let path = self.dir.join(FILE);
        let mut days = Days::read(&path)?;
        let (answer, changed) = change(&mut days);
        if changed {
            days.prune(today);
            let bytes =
                serde_json::to_vec_pretty(&days).context("serializing the Google MCP counts")?;
            write_private(&path, &bytes)?;
        }
        drop(lock);
        Ok(answer)
    }
}

/// One usage file: per Pacific date, per credential fingerprint, what the credential spent.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
struct Days(BTreeMap<NaiveDate, BTreeMap<String, Credential>>);

impl Days {
    /// The file at `path`; none at all is no count.
    fn read(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "reading {}: it is not the Google MCP counts ctx writes",
                    path.display()
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// What the credential `fingerprint` spent on `date`, empty when the file names none.
    fn credential(&mut self, date: NaiveDate, fingerprint: &str) -> &mut Credential {
        self.0
            .entry(date)
            .or_default()
            .entry(fingerprint.to_owned())
            .or_default()
    }

    /// Drops every date more than [`KEPT_DAYS`] before `today`.
    fn prune(&mut self, today: NaiveDate) {
        self.0
            .retain(|date, _| today.signed_duration_since(*date).num_days() <= KEPT_DAYS);
    }
}

/// What one credential spent on one Pacific date.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Credential {
    /// The ids of the sources that sent requests with it.
    #[serde(default)]
    pub sources: BTreeSet<String>,
    /// Per product (`gmail`, `drive`, `calendar`), its requests and its daily-limit mark.
    #[serde(default)]
    pub products: BTreeMap<String, Spent>,
}

/// What one credential spent of one product's allowance on one Pacific date.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Spent {
    /// What its requests cost, each attempt counted: 10 for `search_threads`, 1 for any other
    /// tool.
    #[serde(default)]
    pub requests: u64,
    /// Google's words when it answered that the daily limit was reached; no request of this
    /// product with this credential is sent again until the Pacific date changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_limit: Option<String>,
}

/// What `ctx status` shows: per credential fingerprint, what it spent on one Pacific date.
#[derive(Debug, Serialize)]
pub struct Status {
    pub date: NaiveDate,
    pub credentials: BTreeMap<String, Credential>,
}

/// What the credentials spent on the Pacific date `date`, added up over the [`FILE`] of each of
/// `dirs`; a directory named twice, or with no file, adds nothing more.
///
/// # Errors
///
/// Returns an error when a file is there but cannot be read as the counts.
pub fn status(dirs: &[&Path], date: NaiveDate) -> Result<Status> {
    let mut read: Vec<PathBuf> = Vec::new();
    let mut credentials: BTreeMap<String, Credential> = BTreeMap::new();
    for dir in dirs {
        let named = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if read.contains(&named) {
            continue;
        }
        read.push(named);
        let Some(day) = Days::read(&dir.join(FILE))?.0.remove(&date) else {
            continue;
        };
        for (fingerprint, spent) in day {
            let credential = credentials.entry(fingerprint).or_default();
            credential.sources.extend(spent.sources);
            for (product, spent) in spent.products {
                let total = credential.products.entry(product).or_default();
                total.requests = total.requests.saturating_add(spent.requests);
                if total.daily_limit.is_none() {
                    total.daily_limit = spent.daily_limit;
                }
            }
        }
    }
    Ok(Status { date, credentials })
}

/// Prints `status`: the date, then each credential fingerprint with the sources that used it,
/// and under it each product's requests and the daily-limit mark where one stands; or that the
/// date has no counts.
///
/// # Errors
///
/// Returns an error when `out` cannot be written.
pub fn print(status: &Status, out: &mut dyn Write) -> std::io::Result<()> {
    if status.credentials.is_empty() {
        return writeln!(
            out,
            "No Google MCP requests are counted for {} (Pacific).",
            status.date
        );
    }
    writeln!(out, "Google MCP requests on {} (Pacific):", status.date)?;
    for (fingerprint, credential) in &status.credentials {
        let sources: Vec<_> = credential.sources.iter().map(|id| printable(id)).collect();
        writeln!(
            out,
            "credential {}: {}",
            printable(fingerprint),
            sources.join(", ")
        )?;
        for (product, spent) in &credential.products {
            let unit = if spent.requests == 1 {
                "request"
            } else {
                "requests"
            };
            write!(out, "  {} {} {unit}", printable(product), spent.requests)?;
            if let Some(limit) = &spent.daily_limit {
                write!(out, "; daily limit reached: {}", printable(limit))?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{json, Value};

    use super::*;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    /// An empty directory of its own under the system's temporary directory.
    fn scratch(label: &str) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-google-usage-{label}-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(dir)
    }

    fn date(text: &str) -> Result<NaiveDate> {
        Ok(NaiveDate::parse_from_str(text, "%Y-%m-%d")?)
    }

    fn file(dir: &Path) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(dir.join(FILE))?)?)
    }

    /// The directory a fetch counts in is the data directory above its `state_dir`, and a
    /// resolve's the state base above its own.
    #[test]
    fn a_fetch_counts_in_the_data_directory_and_a_resolve_in_the_state_base() -> Result<()> {
        let request: FetchRequest = serde_json::from_value(json!({
            "protocol": 1,
            "source": {"id": "gmail-work", "kind": "gmail", "scheme": "gmail"},
            "config": {},
            "window_end": "2026-12-22T12:00:00Z",
            "backfill_hours": 0,
            "cursors": {},
            "discovered": [],
            "state_dir": "/srv/data/sources/gmail-work"
        }))?;
        let usage = Usage::for_fetch(&request);
        assert_eq!(usage.dir(), Path::new("/srv/data"));
        assert_eq!(usage.source(), "gmail-work");

        let request: ResolveRequest = serde_json::from_value(json!({
            "protocol": 1,
            "source": {"id": "drive", "kind": "drive", "scheme": "gdrive"},
            "config": {},
            "pointers": [],
            "state_dir": "/home/ada/.local/state/ctx/tree/sources/drive"
        }))?;
        let usage = Usage::for_resolve(&request);
        assert_eq!(usage.dir(), Path::new("/home/ada/.local/state/ctx/tree"));
        assert_eq!(usage.source(), "drive");
        Ok(())
    }

    /// Each write drops the dates more than 40 days before the date it counts for, and keeps the
    /// 40th. Control: before the write, the file holds both.
    #[test]
    fn a_write_drops_the_dates_more_than_forty_days_old() -> Result<()> {
        let dir = scratch("prune")?;
        let kept =
            json!({"0123456789ab": {"sources": ["gmail"], "products": {"gmail": {"requests": 7}}}});
        fs::write(
            dir.join(FILE),
            serde_json::to_vec(&json!({"2026-11-11": kept, "2026-11-12": kept}))?,
        )?;
        let before = file(&dir)?;
        let usage = Usage::new(dir.clone(), "drive".to_owned());
        let charged = usage.charge("fedcba987654", Product::Drive, date("2026-12-22")?, 1);
        let after = file(&dir);
        fs::remove_dir_all(&dir)?;
        let after = after?;

        assert_eq!(charged?, None);
        assert!(before.get("2026-11-11").is_some(), "{before}");
        assert_eq!(after.get("2026-11-11"), None, "{after}");
        assert_eq!(after.get("2026-11-12"), Some(&kept), "{after}");
        assert_eq!(
            after.pointer("/2026-12-22/fedcba987654"),
            Some(&json!({"sources": ["drive"], "products": {"drive": {"requests": 1}}}))
        );
        Ok(())
    }

    /// A credential marked for a product's daily limit is charged nothing more that date, and the
    /// charge answers Google's words; another product of it, and the next date, are charged.
    #[test]
    fn a_marked_product_is_refused_its_date_and_counted_the_next() -> Result<()> {
        let dir = scratch("mark")?;
        let usage = Usage::new(dir.clone(), "gmail".to_owned());
        let today = date("2026-12-22")?;
        let answers = (|| -> Result<_> {
            usage.charge("0123456789ab", Product::Gmail, today, 10)?;
            usage.mark(
                "0123456789ab",
                Product::Gmail,
                today,
                "Queries per day spent",
            )?;
            Ok((
                usage.charge("0123456789ab", Product::Gmail, today, 10)?,
                usage.charge("0123456789ab", Product::Calendar, today, 1)?,
                usage.charge("0123456789ab", Product::Gmail, date("2026-12-23")?, 10)?,
                file(&dir)?,
            ))
        })();
        fs::remove_dir_all(&dir)?;
        let (refused, other, next, written) = answers?;

        assert_eq!(refused, Some("Queries per day spent".to_owned()));
        assert_eq!(other, None);
        assert_eq!(next, None);
        assert_eq!(
            written.pointer("/2026-12-22/0123456789ab/products"),
            Some(&json!({
                "calendar": {"requests": 1},
                "gmail": {"requests": 10, "daily_limit": "Queries per day spent"}
            }))
        );
        assert_eq!(
            written.pointer("/2026-12-23/0123456789ab/products/gmail"),
            Some(&json!({"requests": 10}))
        );
        Ok(())
    }

    /// `ctx status` adds up the data directory's and the state base's counts of one date, once
    /// each when they are one directory, and prints each credential, its sources, each
    /// product's count and the daily-limit mark; a date with no counts says so.
    #[test]
    fn status_adds_up_both_directories_and_prints_one_date() -> Result<()> {
        let data = scratch("status-data")?;
        let state = scratch("status-state")?;
        let today = date("2026-12-22")?;
        let printed = (|| -> Result<_> {
            let fetch = Usage::new(data.clone(), "gmail-work".to_owned());
            fetch.charge("0123456789ab", Product::Gmail, today, 10)?;
            fetch.charge("0123456789ab", Product::Gmail, date("2026-12-21")?, 10)?;
            fetch.mark(
                "0123456789ab",
                Product::Gmail,
                today,
                "Queries per day spent",
            )?;
            Usage::new(data.clone(), "calendar".to_owned()).charge(
                "0123456789ab",
                Product::Calendar,
                today,
                1,
            )?;
            let resolve = Usage::new(state.clone(), "gmail-work".to_owned());
            resolve.charge("0123456789ab", Product::Gmail, today, 1)?;
            resolve.charge("fedcba987654", Product::Drive, today, 1)?;
            resolve.charge("fedcba987654", Product::Drive, today, 1)?;

            let status = status(&[&data, &state, &data], today)?;
            let mut text = Vec::new();
            print(&status, &mut text)?;
            let mut none = Vec::new();
            print(
                &super::status(&[&data, &state], date("2026-12-20")?)?,
                &mut none,
            )?;
            Ok((
                serde_json::to_value(&status)?,
                String::from_utf8(text)?,
                String::from_utf8(none)?,
            ))
        })();
        fs::remove_dir_all(&data)?;
        fs::remove_dir_all(&state)?;
        let (json, text, none) = printed?;

        assert_eq!(
            json,
            json!({"date": "2026-12-22", "credentials": {
                "0123456789ab": {"sources": ["calendar", "gmail-work"], "products": {
                    "calendar": {"requests": 1},
                    "gmail": {"requests": 11, "daily_limit": "Queries per day spent"}
                }},
                "fedcba987654": {"sources": ["gmail-work"], "products": {"drive": {"requests": 2}}}
            }})
        );
        assert_eq!(
            text,
            "Google MCP requests on 2026-12-22 (Pacific):\n\
             credential 0123456789ab: calendar, gmail-work\n  \
             calendar 1 request\n  \
             gmail 11 requests; daily limit reached: Queries per day spent\n\
             credential fedcba987654: gmail-work\n  \
             drive 2 requests\n"
        );
        assert_eq!(
            none,
            "No Google MCP requests are counted for 2026-12-20 (Pacific).\n"
        );
        Ok(())
    }
}
