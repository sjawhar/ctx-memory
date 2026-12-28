//! Mailing lists whose mail is never stored, by the list's identifier.
//!
//! A mailing list's messages carry its identifier in their `List-Id` header (RFC 2919), such
//! as GitHub's notification mail about one repository, `List-Id: example-org/busy
//! <busy.example-org.github.com>`. Nothing in the message's pointer, `gmail:<message id>`, names
//! the list, so no pointer pattern can exclude it, and Gmail's MCP tools give the header only in
//! a message's raw text, which Google refuses of many. Gmail's search tells the lists' mail
//! instead: a fetch leaves it out with the `-list:` operator ([`ExcludedLists::terms`]), and
//! searches for it ([`ExcludedLists::any_terms`]) name the threads that hold it, whose other mail
//! is withheld too (`Withheld::list_threads` and `Withheld::threads_of_lists` in `fetch.rs`).

use std::collections::BTreeSet;

use anyhow::{bail, Result};

/// The environment variable that adds List-IDs, one per comma, to the source's
/// `exclude_list_ids`.
pub(in crate::source) const EXCLUDE_LIST_IDS_ENV: &str = "CTX_GMAIL_EXCLUDE_LIST_IDS";

/// The most lists one search names: with the most spans of time beside them it stays well under
/// the count of terms from which Gmail's search finds nothing (`SEARCH_SPANS` in `fetch.rs`).
const SEARCH_LISTS: usize = 20;

/// The List-IDs whose mail is never stored, lowercased: a List-ID is a domain-like name, so
/// `Busy.Example-Org.github.com` and `busy.example-org.github.com` are one list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ExcludedLists(BTreeSet<String>);

impl ExcludedLists {
    /// The configuration's List-IDs and those `environment`, the value of
    /// [`EXCLUDE_LIST_IDS_ENV`], names, separated by commas. Both lists apply, so neither can take
    /// a list off the other. An empty entry between two commas of the environment is skipped.
    ///
    /// # Errors
    ///
    /// Returns an error when an entry is not a List-ID of RFC 2919's form: at most 255 octets of
    /// two or more labels joined by dots, each of one or more of the characters a dot-atom allows
    /// but `{` and `}` (letters, digits and ``!#$%&'*+-/=?^_`|~``), such as
    /// `busy.example-org.github.com`. An empty entry in the configuration, a whole header value,
    /// `busy..example-org.github.com` or `busy.example-org.github.com;` would match no message,
    /// so the mail it was meant to exclude would be stored, and a `{` or `}` would break the
    /// group of several lists' search term ([`ExcludedLists::any_terms`]).
    pub(super) fn from_parts(configured: &[String], environment: Option<&str>) -> Result<Self> {
        let listed = environment
            .into_iter()
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let mut ids = BTreeSet::new();
        for id in configured.iter().map(|id| id.trim()).chain(listed) {
            if !is_list_id(id) {
                bail!(
                    "{id:?} is not a List-ID: name the identifier between the angle brackets of the header alone, labels joined by dots, such as busy.example-org.github.com"
                );
            }
            ids.insert(id.to_ascii_lowercase());
        }
        Ok(Self(ids))
    }

    /// Whether this names no list.
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The search terms that leave a list's mail out, `-list:<id>`, in the order of the ids, for
    /// the first [`SEARCH_LISTS`] of the lists. A fetch withholds the mail of the others by its
    /// thread, once its search has found it.
    pub(super) fn terms(&self) -> impl Iterator<Item = String> + '_ {
        self.0
            .iter()
            .take(SEARCH_LISTS)
            .map(|id| format!("-list:{id}"))
    }

    /// Whether `id`, lowercased, is one of the lists.
    pub(super) fn contains(&self, id: &str) -> bool {
        self.0.contains(id)
    }

    /// The search terms that together find the mail of any of the lists, one for each
    /// [`SEARCH_LISTS`] of them: `list:<id>` for one list, and for several
    /// `{list:<id> list:<id> …}`, which Gmail's search reads as any of them; none when this
    /// names no list.
    pub(super) fn any_terms(&self) -> Vec<String> {
        let terms = self
            .0
            .iter()
            .map(|id| format!("list:{id}"))
            .collect::<Vec<_>>();
        terms
            .chunks(SEARCH_LISTS)
            .map(|group| match group {
                [one] => one.clone(),
                several => format!("{{{}}}", several.join(" ")),
            })
            .collect()
    }
}

/// Whether `id` is a List-ID of RFC 2919's form: at most 255 octets (§2) of
/// `list-label "." list-id-namespace`, two or more dot-atom labels, each one or more `atext`
/// characters (RFC 5322 §3.2.3) but `{` and `}`, which no real List-ID holds and which would
/// close or open the group of several lists' search term ([`ExcludedLists::any_terms`]).
fn is_list_id(id: &str) -> bool {
    let atext = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`|~".contains(c);
    id.len() <= 255
        && id.contains('.')
        && id
            .split('.')
            .all(|label| !label.is_empty() && label.chars().all(atext))
}
