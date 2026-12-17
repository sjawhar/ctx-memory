//! The deployment's exclusions: the source messages it never ingests, named by pointer pattern.
//!
//! A busy stream can drown every other one: a repository whose agents commit thousands of times
//! an hour fills each window with commit messages no record will ever cite, and spends the fetch
//! budget other streams need. An operator names such messages by pointer pattern, in `ctx.toml`
//! (`[ingest] exclude`) or in `CTX_EXCLUDE` (comma-separated), and both lists apply.
//!
//! A pattern is a pointer in which `*` stands for any run of characters, `/` and none included:
//! `github:example-org/busy@*` is every commit of one repository, `slack:C0123/*` every message
//! of one channel. The fetch hands the patterns to each source, so a source can skip reading what
//! would be dropped, and drops every record a pattern names before it writes the window, with
//! each warning about such a record ([`crate::source::Warning::about`]). A source leaves out of
//! its plan a stream whose name names its items and whose every pointer a pattern names — a
//! GitHub repository, a Calendar calendar, a Matrix room, a Slack channel — so the window names
//! it nowhere, and no seed of the GitHub watch list adds an item the fetch would store nothing of.
//! A delta read from a window also
//! leaves those messages out, so a window fetched before the exclusion existed shrinks without
//! its files being rewritten.

use std::borrow::Cow;
use std::collections::BTreeSet;

use anyhow::{bail, Result};

use crate::config::TreeConfig;

/// The environment variable that adds patterns to the tree's own, separated by commas.
pub const EXCLUDE_ENV: &str = "CTX_EXCLUDE";

/// The pointer patterns a deployment excludes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exclusion {
    patterns: Vec<String>,
    /// Each of `patterns` lowercased, in the same order, which a pointer under a GitHub source's
    /// scheme is compared with too ([`Exclusion::matches`]).
    lowered: Vec<String>,
    /// The schemes of the configured GitHub sources ([`Self::with_github_schemes`]).
    github: BTreeSet<String>,
}

impl Exclusion {
    /// The tree's patterns and those `CTX_EXCLUDE` names, with the tree's GitHub sources'
    /// schemes ([`Self::for_tree`]).
    ///
    /// # Errors
    ///
    /// Returns an error when a pattern is empty.
    pub fn configured(config: &TreeConfig) -> Result<Self> {
        Self::for_tree(config, std::env::var(EXCLUDE_ENV).ok().as_deref())
    }

    /// The patterns of `config` and of `environment`, in that order, with the schemes of
    /// `config`'s GitHub sources ([`Self::with_github_schemes`]).
    ///
    /// # Errors
    ///
    /// Returns an error when a pattern is empty.
    pub fn for_tree(config: &TreeConfig, environment: Option<&str>) -> Result<Self> {
        Ok(Self::from_parts(&config.ingest.exclude, environment)?
            .with_github_schemes(crate::source::github_schemes(&config.sources)?))
    }

    /// The patterns of a configuration list and of an environment value, in that order.
    ///
    /// # Errors
    ///
    /// Returns an error when a pattern is empty.
    pub fn from_parts(configured: &[String], environment: Option<&str>) -> Result<Self> {
        let listed = environment
            .into_iter()
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty());
        let mut patterns = Vec::new();
        for pattern in configured.iter().map(String::as_str).chain(listed) {
            if pattern.trim().is_empty() {
                bail!("an exclusion pattern must not be empty");
            }
            if !patterns.iter().any(|kept| kept == pattern) {
                patterns.push(pattern.to_owned());
            }
        }
        Ok(Self {
            lowered: patterns
                .iter()
                .map(|pattern| pattern.to_ascii_lowercase())
                .collect(),
            patterns,
            github: BTreeSet::new(),
        })
    }

    /// An exclusion of exactly these patterns.
    ///
    /// # Errors
    ///
    /// Returns an error when a pattern is empty.
    pub fn new(patterns: &[String]) -> Result<Self> {
        Self::from_parts(patterns, None)
    }

    /// The patterns, as the configuration and the environment gave them.
    #[must_use]
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// This exclusion, with `schemes` the schemes of the configured GitHub sources.
    #[must_use]
    pub fn with_github_schemes(mut self, schemes: impl IntoIterator<Item = String>) -> Self {
        self.github.extend(schemes);
        self
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether a pattern names `pointer`: as written, or, for a pointer under a configured
    /// GitHub source's scheme, with both lowercased whole ([`Self::github_folded`]).
    #[must_use]
    pub fn matches(&self, pointer: &str) -> bool {
        let folded = self.github_folded(pointer);
        self.patterns
            .iter()
            .zip(&self.lowered)
            .any(|(pattern, lowered)| {
                glob(pattern.as_bytes(), pointer.as_bytes())
                    || folded
                        .as_deref()
                        .is_some_and(|folded| glob(lowered.as_bytes(), folded.as_bytes()))
            })
    }

    /// Whether every pointer that starts with `prefix` is excluded, so a source need not read
    /// any of them.
    ///
    /// A pattern names every such pointer exactly when it ends in `*` and what comes before that
    /// star matches a prefix of `prefix` (the empty one included): the star then takes the rest
    /// of `prefix` and anything after it. A pattern that ends in anything else misses a pointer
    /// that ends differently. A prefix under a configured GitHub source's scheme is compared as
    /// written, and with both lowercased whole, as [`Self::matches`] compares a pointer.
    #[must_use]
    pub fn covers(&self, prefix: &str) -> bool {
        let folded = self.github_folded(prefix);
        self.patterns
            .iter()
            .zip(&self.lowered)
            .any(|(pattern, lowered)| {
                covered(pattern, prefix)
                    || folded
                        .as_deref()
                        .is_some_and(|folded| covered(lowered, folded))
            })
    }

    /// `pointer` lowercased whole, when its scheme is a configured GitHub source's
    /// ([`Self::with_github_schemes`]), and nothing for any other scheme. GitHub names a
    /// repository the same in any case, and an item's number, id or commit hash never differs
    /// from another's by case alone, so a pattern lowercased names the same GitHub items in any
    /// case. Another source's names are its own to case, whatever their punctuation.
    fn github_folded<'a>(&self, pointer: &'a str) -> Option<Cow<'a, str>> {
        let (scheme, _) = pointer.split_once(':')?;
        if !self.github.contains(scheme) {
            return None;
        }
        Some(if pointer.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(pointer.to_ascii_lowercase())
        } else {
            Cow::Borrowed(pointer)
        })
    }
}

/// Whether `pattern` names every pointer that starts with `prefix` ([`Exclusion::covers`]).
fn covered(pattern: &str, prefix: &str) -> bool {
    pattern.strip_suffix('*').is_some_and(|head| {
        (0..=prefix.len())
            .filter_map(|end| prefix.get(..end))
            .any(|start| glob(head.as_bytes(), start.as_bytes()))
    })
}

/// Whether `pattern`, in which `*` matches any run of bytes, matches all of `text`.
///
/// The usual two-pointer match: on a mismatch after a star, the star takes one byte more and
/// the match resumes from there. It never backtracks further than the last star, which is
/// enough because a star matches any run.
pub(crate) fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut resume: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(b'*') => {
                resume = Some((p, t));
                p += 1;
            }
            Some(byte) if Some(byte) == text.get(t) => {
                p += 1;
                t += 1;
            }
            _ => match resume {
                Some((star, taken)) => {
                    p = star + 1;
                    t = taken + 1;
                    resume = Some((star, taken + 1));
                }
                None => return false,
            },
        }
    }
    pattern
        .get(p..)
        .is_some_and(|rest| rest.iter().all(|byte| *byte == b'*'))
}

#[cfg(test)]
mod tests {
    use super::Exclusion;

    fn exclusion(patterns: &[&str]) -> Exclusion {
        let patterns = patterns.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        Exclusion::new(&patterns).unwrap_or_default()
    }

    /// [`exclusion`], with `github` and `gh` the schemes of configured GitHub sources.
    fn github(patterns: &[&str]) -> Exclusion {
        exclusion(patterns).with_github_schemes(["github".to_owned(), "gh".to_owned()])
    }

    #[test]
    fn a_star_matches_any_run_and_a_literal_only_itself() {
        let commits = exclusion(&["github:example-org/busy@*"]);
        assert!(commits.matches("github:example-org/busy@0123abc"));
        assert!(!commits.matches("github:example-org/busy#12"));
        assert!(!commits.matches("github:example-org/busy-two@0123abc"));

        let channel = exclusion(&["slack:C0123/*"]);
        assert!(channel.matches("slack:C0123/1793332065.372469"));
        assert!(!channel.matches("slack:C01234/1793332065.372469"));

        let middle = exclusion(&["github:*/busy@*"]);
        assert!(middle.matches("github:example-org/busy@0123abc"));
        assert!(middle.matches("github:other/busy@ff"));
        assert!(!middle.matches("github:other/busy#1"));

        let exact = exclusion(&["gmail:abc"]);
        assert!(exact.matches("gmail:abc"));
        assert!(!exact.matches("gmail:abcd"));
        assert!(!Exclusion::default().matches("gmail:abc"));
    }

    /// GitHub names a repository the same in any case, and an item's number, id or commit hash
    /// never differs from another's by case alone, so under a configured GitHub source's scheme
    /// a pointer and a pattern are compared as wholes lowercased, as the GitHub source compares
    /// a whole repository's patterns.
    #[test]
    fn a_repositorys_items_are_named_in_any_case() {
        // A pattern written in GitHub's own casing still names it, with or without a mark, and
        // a pointer under a scheme no GitHub source has is compared as written.
        assert!(github(&["github:Example-Org/Busy*"]).matches("github:Example-Org/Busy#2"));
        assert!(github(&["github:Example-Org/*"]).matches("github:Example-Org/busy@ff"));
        assert!(github(&["jira:PROJ/*"]).matches("jira:PROJ/ISSUE-1#c1"));
        assert!(github(&["github:Example-Org/Busy*"]).covers("github:Example-Org/Busy#"));
        let issue = github(&["github:example-org/busy#2"]);
        assert!(issue.matches("github:Example-Org/Busy#2"));
        assert!(!issue.matches("github:Example-Org/Busy#21"));
        let written = github(&["github:Example-Org/Busy#2"]);
        assert!(written.matches("github:example-org/busy#2"));
        assert!(github(&["github:example-org/busy@*"]).matches("github:Example-Org/Busy@ff"));
        assert!(github(&["github:example-org/busy#*"]).covers("github:Example-Org/Busy#"));
        // A GitHub source that names its own scheme is matched under it.
        assert!(github(&["gh:example-org/busy#2"]).matches("gh:Example-Org/Busy#2"));
        assert!(github(&["github:example-org/busy@ff"]).matches("github:example-org/busy@FF"));
    }

    /// A pattern written in the pointer's own case matches it, whatever the pattern's shape: a
    /// glob over the owner, a glob over an item's kind, a glob that crosses the `#`. Each of
    /// these pairs matched before the exclusion folded case, and must still. Under a scheme no
    /// GitHub source has, a pointer whose `@` follows its first `/`, as a mail message's or an
    /// external source's can, matches the pattern written in its case too.
    #[test]
    fn a_pattern_in_the_pointers_own_case_still_matches_it() {
        for (pattern, pointer) in [
            ("mail:Archive/*", "mail:Archive/<a1@mail.example.com>"),
            ("echo:Inbox/*", "echo:Inbox/msg@Example.com/record"),
            ("github:MyOrg/*/comment/*", "github:MyOrg/Busy#5/comment/9"),
            ("github:*Busy#*", "github:MyOrg/Busy#5"),
            ("github:MyOrg/*", "github:MyOrg/Busy#5"),
            ("github:MyOrg/Busy#5", "github:MyOrg/Busy#5"),
        ] {
            assert!(github(&[pattern]).matches(pointer), "{pattern} {pointer}");
            assert!(
                exclusion(&[pattern]).matches(pointer),
                "{pattern} {pointer}"
            );
        }
        assert!(github(&["echo:Inbox/*"]).covers("echo:Inbox/msg@"));
    }

    /// A pattern that names a repository by a glob with no `#` or `@` folds as a pointer does:
    /// `github:Example-Org/Busy*` names `Example-Org/Busy#2` and `example-org/busy#2` alike,
    /// and covers each of its prefixes.
    #[test]
    fn a_repository_glob_folds_as_a_pointer_does() {
        let glob = github(&["github:Example-Org/Busy*"]);
        assert!(glob.matches("github:Example-Org/Busy#2"));
        assert!(glob.matches("github:example-org/busy#2"));
        assert!(glob.matches("github:example-org/busy@ff"));
        assert!(glob.covers("github:example-org/busy#"));
        assert!(glob.covers("github:Example-Org/Busy@"));
        assert!(!glob.matches("github:example-org/bus#2"));
    }

    /// Only a configured GitHub source's scheme folds. Every other scheme is compared byte for
    /// byte, whatever its pointers' punctuation: a generic source's `echo:Team/Document@v1` is
    /// not `echo:team/document@v1`, a calendar's address is its own, and a Slack channel's id
    /// too. Nor does `github` fold when no GitHub source is configured.
    #[test]
    fn every_other_scheme_is_compared_as_written() {
        let generic = github(&["echo:Team/Document@v1"]);
        assert!(generic.matches("echo:Team/Document@v1"));
        assert!(!generic.matches("echo:team/document@v1"));
        assert!(!github(&["echo:team/document@*"]).covers("echo:Team/Document@"));
        let calendar = github(&["gcal:Team@example.com/*"]);
        assert!(calendar.matches("gcal:Team@example.com/EVENT"));
        assert!(!calendar.matches("gcal:team@example.com/EVENT"));
        assert!(!github(&["slack:c0123/*"]).matches("slack:C0123/1793332065.372469"));
        assert!(!exclusion(&["github:example-org/busy#2"]).matches("github:Example-Org/Busy#2"));
    }

    /// A tree's exclusion folds under the scheme of each GitHub source it configures, the
    /// built-in `github` or one the source names, and under no other source's scheme.
    #[test]
    fn a_trees_github_sources_name_the_schemes_that_fold() -> anyhow::Result<()> {
        let source = |id: &str, kind: &str, scheme: Option<&str>| crate::config::SourceConfig {
            id: id.to_owned(),
            kind: kind.to_owned(),
            scheme: scheme.map(str::to_owned),
            discover_field: None,
            timeout_secs: None,
            settings: toml::Table::new(),
        };
        let config = crate::config::TreeConfig {
            sources: vec![
                source("github", "github", None),
                source("work", "github", Some("gh")),
                source("echo", "echo", Some("echo")),
            ],
            ..crate::config::TreeConfig::default()
        };
        let tree = Exclusion::for_tree(
            &config,
            Some("github:example-org/busy#2,gh:example-org/busy#3,echo:Team/Document@v1"),
        )?;
        assert!(tree.matches("github:Example-Org/Busy#2"));
        assert!(tree.matches("gh:Example-Org/Busy#3"));
        assert!(!tree.matches("echo:team/document@v1"));
        Ok(())
    }

    #[test]
    fn a_pattern_covers_a_prefix_only_when_its_star_takes_every_ending() {
        let commits = exclusion(&["github:example-org/busy@*"]);
        assert!(commits.covers("github:example-org/busy@"));
        assert!(!commits.covers("github:example-org/busy#"));
        assert!(!commits.covers("github:example-org/bus"));

        let organisation = exclusion(&["github:example-org/*"]);
        assert!(organisation.covers("github:example-org/busy@"));
        assert!(organisation.covers("github:example-org/busy#"));
        assert!(!organisation.covers("github:other/busy@"));

        let any_repo = exclusion(&["github:*/busy@*"]);
        assert!(any_repo.covers("github:example-org/busy@"));
        assert!(!any_repo.covers("github:example-org/quiet@"));

        // A pattern that ends in a literal misses some ending, so it covers nothing.
        assert!(!exclusion(&["github:example-org/busy@*0"]).covers("github:example-org/busy@"));
    }

    #[test]
    fn the_environment_adds_patterns_to_the_trees_own() {
        let configured = vec!["github:example-org/busy@*".to_owned()];
        let both = Exclusion::from_parts(
            &configured,
            Some(" slack:C0123/* ,, github:example-org/busy@*"),
        )
        .unwrap_or_default();
        assert_eq!(
            both.patterns(),
            ["github:example-org/busy@*", "slack:C0123/*"]
        );
        assert!(Exclusion::from_parts(&[" ".to_owned()], None).is_err());
        assert!(Exclusion::from_parts(&[], Some(""))
            .unwrap_or_default()
            .is_empty());
    }
}
