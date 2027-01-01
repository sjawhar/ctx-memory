//! Repositories the `public_repositories` key names: public repositories no installation
//! lists, each read with the first installation's token under the same eligibility rule, watch
//! list and fact reads as an installed one; and the open review requests of a repository the
//! source reads, which `ctx fetch --seed-open-requests` puts on the watch list.
//!
//! A token of any installation reads public data, so no other token, permission or
//! installation is needed, and the source searches no organization: it reads only the
//! repositories the key names, and each one GitHub answers as private, or refuses with `403` or
//! `404`, is counted unread ([`UnreadReason::UnreadableRepository`]) and never read. One whose id
//! the deployment excludes is withheld as a listed one is, and one whose every pointer its
//! patterns name is neither read nor named. A window's warning names one GitHub refuses, or
//! gives no answer on, by no name: GitHub gave no id to check against the excluded ones, so only
//! the job log names it ([`crate::source::Warning::detail`]).
//!
//! The run's pre-pass owes a query for a repository whose stream is settled, or which the event
//! store serves: that query goes before the run's hello and also asks what `GET /repos` says of
//! the repository, so the run sends `GET /repos` only for a repository the pre-pass owes no
//! query, or whose query did not say all of that ([`super::activity::ask_before_hello`]). When
//! GitHub's rate limit stops the run while those queries are asked, no read follows, and each
//! repository not yet resolved is held as the stop holds a read ([`Public::Stopped`]).
//!
//! A repository `public_repositories_from_events` names as well, which must be one
//! `public_repositories` names, is read from the GitHub event store as an installed one is
//! ([`super::bus::Run::select`]), under the same budgets, reading order, rule, watch list and
//! fact reads as any public one.

use std::collections::BTreeSet;
use std::fmt;

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{de, Deserialize, Deserializer};
use serde_json::Value;

use crate::api::github::{api_base, GithubClient, Repo, RepositoryRead};
use crate::credentials;
use crate::source::Warning;

use super::activity::Early;
use super::collect::{Governor, Reader, RunLimit};
use super::events::{Unread, UnreadReason};
use super::planning::{list_repositories, Listed, Patterns};
use super::pulls::Wait;
use super::records::stream_id;
use super::{excluded, installations, parse_config, Excluded, GithubApi, GithubConfig};

/// A repository by owner and name, `owner/name`: an owner of ASCII letters, digits and `-`, and
/// a name of those, `_` and `.`, which are the characters GitHub allows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Named {
    pub(super) owner: String,
    pub(super) name: String,
}

impl Named {
    /// Reads `text` as `owner/name`.
    ///
    /// # Errors
    ///
    /// Returns an error naming `text` when it is not `owner/name`.
    pub(super) fn parse(text: &str) -> Result<Self> {
        let refused = || anyhow!("\"{text}\", which is not a repository's owner/name");
        let (owner, name) = text.split_once('/').ok_or_else(refused)?;
        let owner_allowed = !owner.is_empty()
            && owner
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        let name_allowed = !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if !owner_allowed || !name_allowed {
            return Err(refused());
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    /// The stream a repository of this name is read as.
    pub(super) fn stream(&self) -> String {
        format!("github:{self}")
    }
}

impl fmt::Display for Named {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.owner, self.name)
    }
}

impl<'de> Deserialize<'de> for Named {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .map_err(|error| de::Error::custom(format!("public_repositories names {error}")))
    }
}

/// Reads the `public_repositories_from_events` key, each entry an `owner/name`
/// ([`Named::parse`]), so an entry it refuses is named under that key.
pub(super) fn served_names<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Named>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|text| {
            Named::parse(text).map_err(|error| {
                de::Error::custom(format!("public_repositories_from_events names {error}"))
            })
        })
        .collect()
}

/// What became of one repository the key names.
pub(super) enum Public {
    /// An installation lists it as this repository, by its name, in any case, or under the id
    /// GitHub answered the name with: it is read with that installation's repositories, once.
    Listed(u64, Repo),
    /// An installation lists it, and the deployment excludes it by id, or no installation
    /// lists it and the deployment's patterns name each of its pointers under the name the key
    /// gives: it is not read.
    Withheld,
    /// No installation lists it, and GitHub answered it with an id the deployment excludes,
    /// whatever it says of the repository: it is withheld as a listed one is.
    Excluded(Repo),
    /// No installation lists it, and the deployment's patterns name each pointer of the
    /// repository under the name GitHub answered with, whatever it says of the repository: it
    /// is not read, and nothing names it.
    Covered(Repo),
    /// No installation lists it, and GitHub answered that it is public: it is read as this
    /// repository, as GitHub names it now.
    Read(Repo),
    /// GitHub does not show it to the token: the facts so left unread, and the warning that
    /// names them.
    Unreadable(Unread, Warning),
    /// GitHub gave no verdict on it this run: the facts so left unread, and the warning.
    Unanswered(Unread, Warning),
    /// GitHub's rate limit stopped the run's reads, for this reason, while the pre-pass asked
    /// before the hello, and before the run read it: its stream is held as the stop holds a read.
    Stopped(UnreadReason),
}

/// Where the installations' listings put the repository `stream` names, by name, in any case.
pub(super) fn placed(listed: &Listed, stream: &str) -> Option<Public> {
    if let Some((installation, repo)) = listed
        .repos
        .iter()
        .find(|(_, repo)| stream_id(repo).eq_ignore_ascii_case(stream))
    {
        return Some(Public::Listed(*installation, repo.clone()));
    }
    listed
        .withheld
        .iter()
        .any(|withheld| withheld.eq_ignore_ascii_case(stream))
        .then_some(Public::Withheld)
}

/// Resolves `named` against what the installations list: a repository they list by that name
/// needs no read; one whose every pointer `patterns` name is not read; any other is read with
/// `installation`'s token, the first configured one: from what the query before the run's hello
/// said of it, when that said all of it ([`Early::read`]), or else with `GET /repos`. A
/// repository GitHub answers with an id `excluded` names is [`Public::Excluded`], and one whose
/// every pointer `patterns` name under the name GitHub gives is [`Public::Covered`], whatever
/// GitHub says of it, so no warning names either.
///
/// # Errors
///
/// Returns an error when the read fails ([`GithubClient::repository`]).
pub(super) fn resolve<C: GithubApi + ?Sized>(
    installation: u64,
    named: &Named,
    listed: &Listed,
    excluded: &Excluded,
    patterns: &Patterns,
    (api, governor): (&C, &mut Governor),
    early: &mut Early,
) -> Result<Public> {
    let stream = named.stream();
    if let Some(placed) = placed(listed, &stream) {
        return Ok(placed);
    }
    if patterns.exclude_whole(&named.to_string()) {
        return Ok(Public::Withheld);
    }
    let read = match early.read(named) {
        Some(read) => read,
        None => {
            if let Some(reason) = early.stopped() {
                return Ok(Public::Stopped(reason));
            }
            Reader::new(api, installation, governor)
                .repository(&named.owner, &named.name)
                .with_context(|| format!("reading {named}, which public_repositories names"))?
        }
    };
    Ok(match read {
        RepositoryRead::Found { repo, private } => {
            if let Some((installation, held)) =
                listed.repos.iter().find(|(_, held)| held.id == repo.id)
            {
                Public::Listed(*installation, held.clone())
            } else if let Some(placed) = placed(listed, &stream_id(&repo)) {
                placed
            } else if excluded.ids.contains(&repo.id) {
                Public::Excluded(repo)
            } else if patterns.exclude_whole(&format!("{}/{}", repo.owner, repo.name)) {
                Public::Covered(repo)
            } else if private {
                // GitHub gave its id, which the deployment does not exclude: the warning names it.
                let gap = Unread::new(Some(&stream), UnreadReason::UnreadableRepository, None);
                let warning = Warning::new(gap.warning(
                    "; public_repositories names it, and GitHub answers that it is private, so it is not read",
                ));
                Public::Unreadable(gap, warning)
            } else {
                Public::Read(repo)
            }
        }
        RepositoryRead::Refused(status) => {
            let gap = Unread::new(Some(&stream), UnreadReason::UnreadableRepository, None);
            let warning = unnamed(
                &gap,
                &format!("GitHub answers the installation's token {status}, so it is not read"),
            );
            Public::Unreadable(gap, warning)
        }
        RepositoryRead::Unanswered(why) => {
            let gap = Unread::new(Some(&stream), UnreadReason::UnreadRepositoryListing, None);
            let warning = unnamed(&gap, "GitHub gave no answer on it; it is read by the next fetch")
                .with_detail(gap.warning(&format!(
                    "; public_repositories names it, and GitHub gave no answer on it ({why}); it is read by the next fetch"
                )));
            Public::Unanswered(gap, warning)
        }
    })
}

/// The warning that `gap`, the facts of a repository `public_repositories` names, are unread,
/// `why` saying why: GitHub gave no id by which to tell it from one the deployment excludes, so
/// the window's words name no repository, and the job log's name it.
fn unnamed(gap: &Unread, why: &str) -> Warning {
    let anonymous = Unread::new(None, gap.reason, gap.count);
    Warning::new(anonymous.warning(&format!(
        "; a repository public_repositories names is not read: {why}; GitHub gave no id to check against those the deployment excludes, so only the job log names it"
    )))
    .with_detail(gap.warning(&format!("; public_repositories names it, and {why}")))
}

/// The open pull requests of one repository whose pending review requests name the person.
pub enum OpenRequests {
    /// The repository's stream, and each such pull request by number.
    Found {
        stream: String,
        numbers: BTreeSet<u64>,
    },
    /// The repository's requests could not be read: the facts so left unread, and the warning
    /// that names them.
    Unread { gap: Unread, warning: String },
}

/// Lists the open pull requests of `repository`, `owner/name`, whose pending review requests
/// name the GitHub source's person by name, with the token the fetch reads that repository
/// with: the token of the installation that lists it, or the first installation's for one
/// `public_repositories` names. It reads the installations' listings, that repository when the
/// key names it, and its open pull requests, and nothing else. A request to a team is not the
/// person's, whoever is on the team.
///
/// # Errors
///
/// Returns an error when the configuration cannot be read or names no `person_login`, the
/// source reads no repository of that name, or GitHub fails a read.
pub fn open_requests(config: &Value, repository: &str) -> Result<OpenRequests> {
    open_requests_in_run(config, repository, &mut RunLimit::default())
}

pub(crate) fn open_requests_in_run(
    config: &Value,
    repository: &str,
    limit: &mut RunLimit,
) -> Result<OpenRequests> {
    let config = parse_config(config)?;
    let installations = installations(&config)?;
    let excluded = excluded(&config)?;
    let client = GithubClient::load(&credentials::Config::new())?;
    limit.govern(config.request_budget, config.rate_limit_floor, |governor| {
        open_requests_with_api(
            &config,
            &installations,
            &excluded,
            repository,
            &client,
            governor,
        )
    })
}

pub(super) fn open_requests_with_api<C: GithubApi + ?Sized>(
    config: &GithubConfig,
    installations: &[u64],
    excluded: &Excluded,
    repository: &str,
    api: &C,
    governor: &mut Governor,
) -> Result<OpenRequests> {
    let rule = config
        .rule()?
        .context("the open review requests of a repository are read for person_login, which the source does not set")?;
    let wanted = Named::parse(repository).map_err(|error| anyhow!("{error:#}"))?;
    let stream = wanted.stream();
    // A seed reads no request's patterns: the operator names the repository it seeds.
    let patterns = Patterns::none();
    let listed = list_repositories(installations, excluded, &patterns, &[], api, governor)?;
    let named = config
        .public_repositories
        .iter()
        .any(|named| named.stream().eq_ignore_ascii_case(&stream));
    let first = installations
        .first()
        .copied()
        .context("the source names no installation")?;
    let placed = if named {
        Some(resolve(
            first,
            &wanted,
            &listed,
            excluded,
            &patterns,
            (api, &mut *governor),
            &mut Early::default(),
        )?)
    } else {
        placed(&listed, &stream)
    };
    let (installation, repo) = match placed {
        Some(Public::Listed(installation, repo)) => (installation, repo),
        Some(Public::Read(repo)) => (first, repo),
        Some(Public::Excluded(_) | Public::Withheld | Public::Covered(_)) => {
            bail!("the deployment excludes {repository} by id, so the source does not read it")
        }
        // A seed's warning goes to standard error, the job log, so it carries the warning whole.
        Some(Public::Unreadable(gap, warning) | Public::Unanswered(gap, warning)) => {
            return Ok(OpenRequests::Unread {
                gap,
                warning: warning.whole().to_owned(),
            });
        }
        Some(Public::Stopped(reason)) => {
            let gap = Unread::new(Some(&stream), reason, None);
            let warning = gap.warning(
                "; GitHub limited the request rate before the repository was read, so it is read by the next run",
            );
            return Ok(OpenRequests::Unread { gap, warning });
        }
        None if listed.any_throttled => {
            let gap = Unread::new(Some(&stream), UnreadReason::UnreadRepositoryListing, None);
            let warning = gap.warning(
                "; GitHub refused an installation's repository listing to protect its rate limit, so the installation that may list it is unknown this run",
            );
            return Ok(OpenRequests::Unread { gap, warning });
        }
        None => bail!(
            "the github source reads no repository {repository}: no installation lists it, and public_repositories does not name it"
        ),
    };
    let stream = stream_id(&repo);
    let mut reader = Reader::new(api, installation, governor);
    let person = rule.people.person();
    // GitHub pages the listing by page number, so one that closes on a page already read moves
    // every later pull request up a place: oldest first and read from the last page down, every
    // pull request still open is read ([`Reader::backward`]).
    let first = format!(
        "{}/repos/{}/{}/pulls?state=open&sort=created&direction=asc&per_page=100",
        api_base(),
        repo.owner,
        repo.name
    );
    let pulls = match reader.backward_unless_missing(first)? {
        None => {
            let gap = Unread::new(Some(&stream), UnreadReason::UnreadableRepository, None);
            let warning = gap.warning(
                "; GitHub answers its pull requests listing 404 Not Found, so no open request is read",
            );
            return Ok(OpenRequests::Unread { gap, warning });
        }
        Some((_, Some(stop))) => {
            let reason = Wait::from(stop)
                .unread()
                .context("a stopped read names the facts it leaves unread")?;
            let gap = Unread::new(Some(&stream), reason, None);
            let warning = gap.warning("; its open pull requests were not all listed");
            return Ok(OpenRequests::Unread { gap, warning });
        }
        Some((pulls, None)) => pulls,
    };
    let mut numbers = BTreeSet::new();
    for pull in &pulls {
        let asks_person = pull
            .get("requested_reviewers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|reviewer| reviewer.get("login").and_then(Value::as_str))
            .any(|login| login.trim().eq_ignore_ascii_case(person));
        if let (true, Some(number)) = (asks_person, pull.get("number").and_then(Value::as_u64)) {
            numbers.insert(number);
        }
    }
    Ok(OpenRequests::Found { stream, numbers })
}
