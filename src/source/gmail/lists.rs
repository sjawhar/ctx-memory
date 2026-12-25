//! Mailing lists whose mail a Gmail fetch never stores, by the list's identifier.
//!
//! A mailing list's messages carry its identifier in their `List-Id` header (RFC 2919), such
//! as GitHub's notification mail about one repository, `List-Id: example-org/busy
//! <busy.example-org.github.com>`. Nothing in the message's pointer, `gmail:<message id>`, names
//! the list, so no pointer pattern can exclude it, and Gmail's MCP tools give no `List-Id`: the
//! fetch's search leaves the list out with Gmail's `-list:` operator ([`ExcludedLists::terms`]),
//! and a search for the lists' mail ([`ExcludedLists::any_term`]) names the threads whose list
//! mail is dated in the fetch's span, whose candidates the fetch withholds too
//! (`Withheld::list_threads` in `fetch.rs`). A resolve cannot tell a message's list, so it
//! answers the lists' mail.

use std::collections::BTreeSet;

use anyhow::{bail, Result};

/// The environment variable that adds List-IDs, one per comma, to the source's
/// `exclude_list_ids`.
pub(in crate::source) const EXCLUDE_LIST_IDS_ENV: &str = "CTX_GMAIL_EXCLUDE_LIST_IDS";

/// The List-IDs whose mail a fetch never stores, lowercased: a List-ID is a domain-like name, so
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
    /// group of several lists' search term ([`ExcludedLists::any_term`]).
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

    /// The search terms that leave each list's mail out, `-list:<id>`, in the order of the ids.
    pub(super) fn terms(&self) -> impl Iterator<Item = String> + '_ {
        self.0.iter().map(|id| format!("-list:{id}"))
    }

    /// The search term that finds the mail of any of the lists: `list:<id>` for one, and for
    /// several `{list:<id> list:<id> …}`, which Gmail's search reads as any of them; none when
    /// this names no list.
    pub(super) fn any_term(&self) -> Option<String> {
        let mut term = String::new();
        for id in &self.0 {
            term.push_str(if term.is_empty() { "list:" } else { " list:" });
            term.push_str(id);
        }
        match self.0.len() {
            0 => None,
            1 => Some(term),
            _ => Some(format!("{{{term}}}")),
        }
    }
}

/// Whether `id` is a List-ID of RFC 2919's form: at most 255 octets (§2) of
/// `list-label "." list-id-namespace`, two or more dot-atom labels, each one or more `atext`
/// characters (RFC 5322 §3.2.3) but `{` and `}`, which no real List-ID holds and which would
/// close or open the group of several lists' search term ([`ExcludedLists::any_term`]).
fn is_list_id(id: &str) -> bool {
    let atext = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`|~".contains(c);
    id.len() <= 255
        && id.contains('.')
        && id
            .split('.')
            .all(|label| !label.is_empty() && label.chars().all(atext))
}
