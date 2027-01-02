//! The eligibility rule: which stored messages the graph reads.
//!
//! A tree whose GitHub source names a `person_login` reads people's GitHub discussion and what
//! needs that person, and not the traffic of agents and bots: their comments and reviews, and
//! every commit. The rule judges one stored record at a time from what the record carries — its
//! pointer, label, author, text, title, and the facts the source keeps in `raw` — so a window
//! fetched before the rule existed is judged the way a new one is. The fetch applies it before
//! it writes a window, `ctx pending` and `ctx delta` apply it when they read a stored one, and
//! the record index holds whole only what it keeps and what the tree cites, noting the rest by
//! the window that holds it (`store::Keep`).
//!
//! A Gmail source with `github_notification_rule = "eligible-only"` judges GitHub's notification
//! mail by its `X-GitHub-Reason` and `X-GitHub-Sender` headers against the same person; any
//! other mail is not ruled.
//!
//! Without a `person_login` the rule is off and every message is kept.
//!
//! Each verdict also says who wrote the message ([`AuthorKind`]), and readers write it in the
//! slot before each author (`record::render`). Every Slack, GitHub and Gmail scheme tells its
//! author one way, whether the rule judges it or not: a Slack message by what Slack says of its
//! sender, a GitHub record by its account and by the first and last lines of its text, and GitHub's
//! notification mail by its sender's account.

#[cfg(test)]
mod author_tests;
pub mod check;
pub mod raw;
pub mod report;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{bail, Context as _, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::config::{SourceConfig, TreeConfig};
use crate::exclude::glob;
use crate::record::Record;
use crate::source::gmail::{header, notification_rule, NotificationRule};
use crate::windows::{self, Window};
use raw::GithubRaw;

/// How many windows' dropped sets one process keeps.
pub const DROPPED_CACHE_WINDOWS: usize = 1024;

/// What GitHub's mail says when a review is asked of a team rather than of the person.
const TEAM_REQUEST: &str = r"(?i)requested review from @[a-z0-9-]+/[a-z0-9._-]+";

/// What GitHub's mail says when a review is asked of the person by name: "@ada requested your
/// review on: example-org/tasks#58 ...".
const REVIEW_REQUEST_BY_NAME: &str = "requested your review";

/// [`TEAM_REQUEST`], compiled once; [`Eligibility::configured`] refuses a rule it cannot build.
static TEAM_REQUEST_SHAPE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(TEAM_REQUEST));

/// The pointers each window's records drop, by the window's directory and the rule's
/// fingerprint. A completed window never changes, so a set read once answers every later read.
type DroppedCache = BTreeMap<(PathBuf, u64), Arc<BTreeSet<String>>>;

static DROPPED: Mutex<DroppedCache> = Mutex::new(BTreeMap::new());

/// The rule each pointer scheme is judged by, and how each tells who wrote its messages.
pub struct Eligibility {
    schemes: BTreeMap<String, Scheme>,
    fingerprint: u64,
}

/// How a configured Slack, GitHub or Gmail scheme's messages tell who wrote them, with the
/// agent patterns its accounts are tested against, the signatures an agent signs its texts with, and
/// the rule that judges them, if any.
enum Scheme {
    Slack,
    Github {
        agents: Vec<String>,
        signatures: Vec<String>,
        rule: Option<People>,
    },
    Mail {
        agents: Vec<String>,
        rule: Option<MailRule>,
    },
}

/// The rule of a Gmail source with `github_notification_rule = "eligible-only"`.
struct MailRule {
    people: People,
    /// [`TEAM_REQUEST_SHAPE`].
    team_request: Regex,
}

/// What the rule reads of one record before it judges it: who wrote it, and the rule that
/// judges its scheme, if one does.
struct Read<'s, 'r> {
    author_kind: AuthorKind,
    rule: Option<Ruled<'s, 'r>>,
}

/// The rule that judges a record, with what it reads: GitHub's `raw`, or the mail's
/// `X-GitHub-Reason`.
enum Ruled<'s, 'r> {
    Github(&'s People, GithubRaw),
    Mail(&'s MailRule, &'r str),
}

/// A GitHub source's eligibility settings: `person_login`, the person whose work the rule
/// keeps, `agent_logins`, the logins that are agents, and `agent_signatures`, the first or last
/// lines by which a text posted from a person's login says an agent wrote it, `*` standing for any
/// run of characters in both. Every reader of the settings reads them as this, and the rule's fingerprint reads
/// each field by name, so a setting that changes verdicts changes the fingerprint too, and a
/// field added here is a compile error there until the fingerprint reads it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct PersonRule {
    pub person_login: String,
    #[serde(default)]
    pub agent_logins: Vec<String>,
    #[serde(default)]
    pub agent_signatures: Vec<String>,
}

impl PersonRule {
    /// The rule `source` names: none unless it is a GitHub source with a `person_login`.
    ///
    /// # Errors
    ///
    /// Returns an error when `person_login` is not a string, or `agent_logins` or
    /// `agent_signatures` is not a list of strings.
    pub fn of(source: &SourceConfig) -> Result<Option<Self>> {
        if source.kind != "github" || !source.settings.contains_key("person_login") {
            return Ok(None);
        }
        let settings: toml::Table = ["person_login", "agent_logins", "agent_signatures"]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), source.settings.get(key)?.clone())))
            .collect();
        toml::Value::Table(settings)
            .try_into()
            .map(Some)
            .with_context(|| {
                format!(
                    concat!(
                        "source {}: person_login must be a string, and agent_logins and ",
                        "agent_signatures each a list of strings"
                    ),
                    source.id
                )
            })
    }

    /// The person and the agents the rule names.
    ///
    /// # Errors
    ///
    /// Returns an error when the person or an agent pattern is empty, or when a signature is not
    /// a line a text can start or end with: it is empty, starts with `>`, starts or ends with white
    /// space, or holds a line break or another control character.
    pub fn people(&self) -> Result<People> {
        let mut people = People::new(&self.person_login, &self.agent_logins)?;
        for signature in &self.agent_signatures {
            if last_line(signature) != Some(signature) || signature.contains(char::is_control) {
                bail!(
                    concat!(
                        "an agent_signatures entry must be one line with no control character, ",
                        "no white space at either end and no `>` at its start: {:?}"
                    ),
                    signature
                );
            }
        }
        people
            .rule
            .agent_signatures
            .clone_from(&self.agent_signatures);
        Ok(people)
    }
}

/// The person whose work the rule keeps, and how an agent's messages are told from people's.
#[derive(Clone, Debug)]
pub struct People {
    /// The settings, the person and the patterns lowercased: what the rule compares, and what
    /// its fingerprint hashes.
    rule: PersonRule,
    mention: Regex,
}

/// Why a message was kept or dropped. Each reason decides which of the two
/// ([`Reason::decision`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    NotRuled,
    Person,
    NamesPerson,
    Assigned,
    ReviewRequestByName,
    ReviewRequestReady,
    ThreadInvolvesPerson,
    Commit,
    Agent,
    Bot,
    ReviewRequestNotEligible,
    NotificationNotForPerson,
    /// A message the read-time exclusion names; set by `ctx eligible`, never by
    /// [`Eligibility::verdict`].
    Excluded,
    MissingRecord,
}

/// Whether a message is kept or dropped, as a report spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    Kept,
    Dropped,
    Unknown,
}

/// Who wrote a message, as the rule tells; unknown until something tells it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthorKind {
    Person,
    Agent,
    Bot,
    #[default]
    Unknown,
}

/// Why a GitHub review-request record needs the person, as its `raw.kind` spells it. The
/// GitHub source writes it and the rule reads it back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    /// A person asked the person by name.
    ByName,
    /// A code-owner request on a change ready for the person's review.
    Ready,
}

/// The rule's answer for one message; whether it is kept follows from the reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub reason: Reason,
    pub author_kind: AuthorKind,
}

impl Reason {
    /// The name a report prints, as JSON spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NotRuled => "not-ruled",
            Self::Person => "person",
            Self::NamesPerson => "names-person",
            Self::Assigned => "assigned",
            Self::ReviewRequestByName => "review-request-by-name",
            Self::ReviewRequestReady => "review-request-ready",
            Self::ThreadInvolvesPerson => "thread-involves-person",
            Self::Commit => "commit",
            Self::Agent => "agent",
            Self::Bot => "bot",
            Self::ReviewRequestNotEligible => "review-request-not-eligible",
            Self::NotificationNotForPerson => "notification-not-for-person",
            Self::Excluded => "excluded",
            Self::MissingRecord => "missing-record",
        }
    }

    /// Whether a message with this reason is kept or dropped.
    #[must_use]
    pub const fn decision(self) -> Decision {
        match self {
            Self::NotRuled
            | Self::Person
            | Self::NamesPerson
            | Self::Assigned
            | Self::ReviewRequestByName
            | Self::ReviewRequestReady
            | Self::ThreadInvolvesPerson => Decision::Kept,
            Self::Commit
            | Self::Agent
            | Self::Bot
            | Self::ReviewRequestNotEligible
            | Self::NotificationNotForPerson
            | Self::Excluded => Decision::Dropped,
            Self::MissingRecord => Decision::Unknown,
        }
    }
}

impl Decision {
    /// The name a report prints, as JSON spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Kept => "kept",
            Self::Dropped => "dropped",
            Self::Unknown => "unknown",
        }
    }
}

impl AuthorKind {
    /// The name a report prints, as JSON spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
            Self::Bot => "bot",
            Self::Unknown => "unknown",
        }
    }
}

impl Verdict {
    /// The verdict on a message the rule does not judge and whose author nothing tells: kept,
    /// its author unknown.
    pub const NOT_RULED: Self = Self::new(Reason::NotRuled, AuthorKind::Unknown);

    #[must_use]
    pub const fn new(reason: Reason, author_kind: AuthorKind) -> Self {
        Self {
            reason,
            author_kind,
        }
    }

    /// Whether the message is kept or dropped.
    #[must_use]
    pub const fn decision(self) -> Decision {
        self.reason.decision()
    }

    /// Whether the message is kept.
    #[must_use]
    pub const fn kept(self) -> bool {
        matches!(self.decision(), Decision::Kept)
    }
}

impl Eligibility {
    /// The rule the tree's sources configure: a GitHub source with `person_login` rules its
    /// scheme, and a Gmail source with `github_notification_rule = "eligible-only"` rules its
    /// scheme with the person of the one GitHub source that names one. Every Slack, GitHub and
    /// Gmail scheme, ruled or not, tells who wrote its messages: a ruled GitHub scheme by its
    /// own rule's agent patterns and signatures, and every other GitHub or Gmail scheme by those
    /// of the tree's one GitHub source with a person, or by none when no source or two name one.
    /// Mail is told by its sender alone: GitHub ends each mail with its own footer.
    ///
    /// # Errors
    ///
    /// Returns an error when `person_login` or an `agent_logins` pattern is empty or not a
    /// string, when an `agent_signatures` entry is not a line a text can end with, when a Gmail source's configuration cannot be read (its
    /// `github_notification_rule` among it), or when a Gmail source asks for the eligible-only
    /// rule and not exactly one GitHub source names a person.
    pub fn configured(config: &TreeConfig) -> Result<Self> {
        let mut people = BTreeMap::new();
        for source in &config.sources {
            let Some(rule) = PersonRule::of(source)? else {
                continue;
            };
            let named = rule
                .people()
                .with_context(|| format!("github source {}", source.id))?;
            people.insert(crate::source::scheme(source)?, named);
        }
        let mut named = people.values();
        let person = match (named.next(), named.next()) {
            (Some(named), None) => Some(named),
            _ => None,
        };
        let lent = person.map_or_else(PersonRule::default, |named| named.rule.clone());
        let mut schemes = BTreeMap::new();
        for source in &config.sources {
            let name = crate::source::scheme(source)?;
            let scheme = match source.kind.as_str() {
                "slack" => Scheme::Slack,
                "github" => {
                    let rule = people.get(&name).cloned();
                    let told = rule.as_ref().map_or(&lent, |named| &named.rule);
                    Scheme::Github {
                        agents: told.agent_logins.clone(),
                        signatures: told.agent_signatures.clone(),
                        rule,
                    }
                }
                "gmail" => Scheme::Mail {
                    agents: lent.agent_logins.clone(),
                    rule: mail_rule(source, person)?,
                },
                _ => continue,
            };
            schemes.insert(name, scheme);
        }
        let mut hasher = Sha256::new();
        let mut ruled = false;
        for (name, scheme) in &schemes {
            let (kind, named) = match scheme {
                Scheme::Github {
                    rule: Some(named), ..
                } => ("github", named),
                Scheme::Mail {
                    rule: Some(rule), ..
                } => ("gmail", &rule.people),
                _ => continue,
            };
            ruled = true;
            let PersonRule {
                person_login,
                agent_logins,
                agent_signatures,
            } = &named.rule;
            for setting in [name.as_str(), kind, person_login.as_str()]
                .into_iter()
                .chain(agent_logins.iter().map(String::as_str))
            {
                hasher.update(setting);
                hasher.update([SETTING_END]);
            }
            for signature in agent_signatures {
                hasher.update([SIGNATURE_START]);
                hasher.update(signature);
                hasher.update([SETTING_END]);
            }
            hasher.update([RULE_END]);
        }
        let fingerprint = if ruled { fingerprint_of(hasher) } else { 0 };
        Ok(Self {
            schemes,
            fingerprint,
        })
    }

    /// The rule that keeps every message.
    #[must_use]
    pub const fn off() -> Self {
        Self {
            schemes: BTreeMap::new(),
            fingerprint: 0,
        }
    }

    /// Whether every message is kept.
    #[must_use]
    pub fn is_off(&self) -> bool {
        !self.schemes.values().any(Scheme::is_ruled)
    }

    /// Whether any configured source's messages can tell who wrote them, so that an author kind
    /// can be other than unknown: a Slack, GitHub or Gmail source.
    #[must_use]
    pub fn tells_authors(&self) -> bool {
        !self.schemes.is_empty()
    }

    /// Whether the message at `pointer` can tell who wrote it: its scheme is a Slack, GitHub or
    /// Gmail source's. Any other message's author is unknown, whatever it says.
    #[must_use]
    pub fn tells_author_of(&self, pointer: &str) -> bool {
        self.schemes.contains_key(scheme_of(pointer))
    }

    /// The agent login patterns and signatures of every GitHub source of the tree, by which
    /// [`GithubAgents::kind`] tells who wrote a comment the context source reads.
    #[must_use]
    pub fn github_agents(&self) -> GithubAgents {
        let mut told = GithubAgents::default();
        for scheme in self.schemes.values() {
            if let Scheme::Github {
                agents, signatures, ..
            } = scheme
            {
                told.agents.extend(agents.iter().cloned());
                told.signatures.extend(signatures.iter().cloned());
            }
        }
        told
    }

    /// A hash of every setting that decides a verdict, 0 for the rule that keeps everything, so
    /// two rules with the same fingerprint judge every record alike in one release of ctx. It
    /// hashes no code: another release may judge a record differently under the same settings,
    /// and the record index names the rule of each message it notes by this and the release.
    #[must_use]
    pub(crate) const fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// The person of the one GitHub source that names a `person_login`, when exactly one does.
    #[must_use]
    pub fn person(&self) -> Option<&People> {
        let mut github = self.schemes.values().filter_map(|scheme| match scheme {
            Scheme::Github { rule, .. } => rule.as_ref(),
            Scheme::Slack | Scheme::Mail { .. } => None,
        });
        match (github.next(), github.next()) {
            (Some(people), None) => Some(people),
            _ => None,
        }
    }

    /// Whether the rule keeps `record`.
    #[must_use]
    pub fn admits(&self, record: &Record) -> bool {
        self.verdict(record).kept()
    }

    /// The rule's answer for `record`, by its pointer's scheme: who wrote it, read once, and,
    /// where a rule judges the scheme, that rule's decision. A message no rule judges is kept.
    #[must_use]
    pub fn verdict(&self, record: &Record) -> Verdict {
        let Read { author_kind, rule } = self.read(record);
        match rule {
            None => Verdict::new(Reason::NotRuled, author_kind),
            Some(Ruled::Github(people, raw)) => github_verdict(people, record, &raw, author_kind),
            Some(Ruled::Mail(rule, reasons)) => {
                notification_verdict(rule, record, reasons, author_kind)
            }
        }
    }

    /// Who wrote `record`, as its verdict says, without the rule's decision: what a reader writes
    /// in the slot before its author.
    #[must_use]
    pub fn author_kind(&self, record: &Record) -> AuthorKind {
        self.read(record).author_kind
    }

    /// Who wrote `record`, by its pointer's scheme, with the rule that judges it and what that
    /// rule reads. Mail that is not GitHub's notification mail names no author.
    fn read<'s, 'r>(&'s self, record: &'r Record) -> Read<'s, 'r> {
        let (author_kind, rule) = match self.schemes.get(scheme_of(&record.pointer)) {
            None => (AuthorKind::Unknown, None),
            Some(Scheme::Slack) => (slack_author(&record.raw), None),
            Some(Scheme::Github {
                agents,
                signatures,
                rule,
            }) => {
                let raw = GithubRaw::read(record.label.as_deref(), &record.raw);
                let account = account_kind(agents, record.author.as_deref(), raw.account_kind());
                let author_kind = text_kind(account, signatures, &record.text);
                (
                    author_kind,
                    rule.as_ref().map(|people| Ruled::Github(people, raw)),
                )
            }
            Some(Scheme::Mail { agents, rule }) => match header(&record.raw, "X-GitHub-Reason") {
                None => (AuthorKind::Unknown, None),
                Some(reasons) => {
                    let sender = header(&record.raw, "X-GitHub-Sender").map(str::trim);
                    (
                        account_kind(agents, sender, None),
                        rule.as_ref().map(|rule| Ruled::Mail(rule, reasons)),
                    )
                }
            },
        };
        Read { author_kind, rule }
    }

    /// Whether the rule judges `record` as GitHub's notification mail: its pointer's scheme is
    /// that of a Gmail source with `github_notification_rule = "eligible-only"`, whatever the
    /// source names it, and it carries `X-GitHub-Reason`.
    #[must_use]
    pub fn judges_as_notification_mail(&self, record: &Record) -> bool {
        matches!(
            self.schemes.get(scheme_of(&record.pointer)),
            Some(Scheme::Mail { rule: Some(_), .. })
        ) && header(&record.raw, "X-GitHub-Reason").is_some()
    }

    /// The pointers of `window`'s messages the rule drops, each judged by the record that stands
    /// for it, its newest own record ([`windows::standing`]); a message with only context
    /// records is no message. Each window is read once per rule in a process; an off rule
    /// reads nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when the window's records cannot be read.
    pub fn dropped_in(
        &self,
        window: &Window,
        delta: &crate::delta::Delta,
    ) -> Result<Arc<BTreeSet<String>>> {
        if self.is_off() {
            return Ok(Arc::new(BTreeSet::new()));
        }
        let key = (window.dir.clone(), self.fingerprint);
        if let Some(found) = DROPPED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return Ok(Arc::clone(found));
        }
        let records = window.records()?;
        let standing = windows::standing(&records);
        for pointer in delta
            .new_messages
            .iter()
            .map(|message| message.pointer.as_str())
            .chain(
                delta
                    .unreviewed
                    .iter()
                    .flat_map(|flag| flag.replies.iter().map(|reply| reply.pointer.as_str())),
            )
        {
            if standing
                .get(pointer)
                .is_none_or(|sourced| sourced.record.context)
            {
                bail!(
                    concat!(
                        "UNKNOWN: window {} has no source record for {}; eligibility cannot be ",
                        "established"
                    ),
                    window.id,
                    pointer
                );
            }
        }
        let dropped: BTreeSet<String> = standing
            .into_values()
            .filter(|sourced| !sourced.record.context && !self.admits(&sourced.record))
            .map(|sourced| sourced.record.pointer.clone())
            .collect();
        let dropped = Arc::new(dropped);
        let mut cache = DROPPED.lock().unwrap_or_else(PoisonError::into_inner);
        while cache.len() >= DROPPED_CACHE_WINDOWS {
            if cache.pop_first().is_none() {
                break;
            }
        }
        Ok(Arc::clone(cache.entry(key).or_insert(dropped)))
    }
}

impl Scheme {
    /// Whether a rule judges this scheme's messages.
    const fn is_ruled(&self) -> bool {
        matches!(
            self,
            Self::Github { rule: Some(_), .. } | Self::Mail { rule: Some(_), .. }
        )
    }
}

/// The rule `source`, a Gmail source, judges GitHub's notification mail by: the one GitHub
/// person's, `person`, under `github_notification_rule = "eligible-only"`, and none otherwise.
///
/// # Errors
///
/// Returns an error when the source's configuration cannot be read, or it asks for the
/// eligible-only rule and the tree has not exactly one GitHub source with a person.
fn mail_rule(source: &SourceConfig, person: Option<&People>) -> Result<Option<MailRule>> {
    let rule = notification_rule(source).with_context(|| format!("gmail source {}", source.id))?;
    if rule != NotificationRule::EligibleOnly {
        return Ok(None);
    }
    let Some(people) = person else {
        bail!(
            concat!(
                "gmail source {}: github_notification_rule = \"eligible-only\" needs ",
                "exactly one github source with person_login"
            ),
            source.id
        );
    };
    Ok(Some(MailRule {
        people: people.clone(),
        team_request: TEAM_REQUEST_SHAPE
            .as_ref()
            .map_err(Clone::clone)
            .context("building the team-request pattern")?
            .clone(),
    }))
}

impl People {
    /// The person `person` and the agent login patterns `agent_logins`, in which `*` stands
    /// for any run of characters; both are matched without regard to case.
    ///
    /// # Errors
    ///
    /// Returns an error when the person or a pattern is empty.
    pub fn new(person: &str, agent_logins: &[String]) -> Result<Self> {
        let person = person.trim().to_lowercase();
        if person.is_empty() {
            bail!("person_login must not be empty");
        }
        let agents = agent_logins
            .iter()
            .map(|pattern| {
                if pattern.is_empty() {
                    bail!("an agent_logins pattern must not be empty");
                }
                Ok(pattern.to_lowercase())
            })
            .collect::<Result<Vec<_>>>()?;
        // GitHub's logins are ASCII, so the login matches without regard to ASCII case alone
        // (`-u`): Unicode folding would read `ſ` as `s`. Any character outside ASCII bounds it.
        let mention = Regex::new(&format!(
            "(?:^|[^a-zA-Z0-9_.-])@(?i-u:{})(?:[^a-zA-Z0-9-]|$)",
            regex::escape(&person)
        ))
        .context("building the person's mention pattern")?;
        Ok(Self {
            rule: PersonRule {
                person_login: person,
                agent_logins: agents,
                agent_signatures: Vec::new(),
            },
            mention,
        })
    }

    /// The person's login, lowercased.
    #[must_use]
    pub fn person(&self) -> &str {
        &self.rule.person_login
    }

    /// Who `login` is: a bot when GitHub says so or the login ends in `[bot]`, an agent when
    /// an agent pattern matches the whole login, a person otherwise, and unknown without one.
    #[must_use]
    pub fn kind(&self, login: Option<&str>, user_type: Option<&str>) -> AuthorKind {
        account_kind(&self.rule.agent_logins, login, user_type)
    }

    /// Whether `login` is a person's.
    #[must_use]
    pub fn is_person(&self, login: Option<&str>, user_type: Option<&str>) -> bool {
        self.kind(login, user_type) == AuthorKind::Person
    }

    /// Whether `text` names the person as `@login`, a whole login and not part of a longer
    /// one or of an address, without regard to ASCII case.
    #[must_use]
    pub fn names_person(&self, text: &str) -> bool {
        self.mention.is_match(text)
    }

    /// Whether `login` is the person's own.
    fn is(&self, login: &str) -> bool {
        login.trim().eq_ignore_ascii_case(&self.rule.person_login)
    }
}

/// Who `login` is: a bot when GitHub says so (`user_type` `Bot`) or the login ends in `[bot]`,
/// an agent when one of `agents`, lowercased patterns, matches the whole login, a person
/// otherwise, and unknown without one.
fn account_kind(agents: &[String], login: Option<&str>, user_type: Option<&str>) -> AuthorKind {
    let Some(login) = login else {
        return AuthorKind::Unknown;
    };
    let login = login.to_lowercase();
    if user_type == Some("Bot") || login.ends_with("[bot]") {
        AuthorKind::Bot
    } else if agents
        .iter()
        .any(|pattern| glob(pattern.as_bytes(), login.as_bytes()))
    {
        AuthorKind::Agent
    } else {
        AuthorKind::Person
    }
}

/// The agent login patterns, lowercased, and the signatures of a tree's GitHub sources; in both
/// `*` stands for any run of characters ([`Eligibility::github_agents`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GithubAgents {
    agents: Vec<String>,
    signatures: Vec<String>,
}

impl GithubAgents {
    /// Who wrote `text` on GitHub as `login`, whose account GitHub calls `user_type`: a bot when
    /// GitHub says so or the login ends in `[bot]`; with no agent pattern and no signature, which
    /// cannot tell an agent from a person, unknown; else an agent when a pattern matches the login
    /// or a signature is the text's first or last line, and a person otherwise. `ending` is the
    /// whole text's last line, where the caller has it, since `text` may be cut short. Its lines may
    /// also be joined into one, which hides where the first one ended: a `text` of one line is
    /// signed when it starts with a signature.
    #[must_use]
    pub fn kind(
        &self,
        login: &str,
        user_type: Option<&str>,
        text: &str,
        ending: Option<&str>,
    ) -> AuthorKind {
        let account = account_kind(&self.agents, Some(login), user_type);
        if account == AuthorKind::Bot {
            return account;
        }
        if self.agents.is_empty() && self.signatures.is_empty() {
            return AuthorKind::Unknown;
        }
        let first = first_line(text);
        let joined = text.trim().lines().nth(1).is_none();
        let starts = |line| self.signatures.iter().any(|one| starts_with(line, one));
        if is_signature(&self.signatures, first)
            || is_signature(&self.signatures, last_line(ending.unwrap_or(text)))
            || (joined && first.is_some_and(starts))
        {
            AuthorKind::Agent
        } else {
            account
        }
    }
}

/// Who wrote `text`, posted from an account of the kind `account`: an agent when the first or the
/// last line of the text is one of `signatures`, whatever login posted it, and `account`
/// otherwise. A bot's text stays a bot's.
fn text_kind(account: AuthorKind, signatures: &[String], text: &str) -> AuthorKind {
    let signed =
        || is_signature(signatures, first_line(text)) || is_signature(signatures, last_line(text));
    if account != AuthorKind::Bot && signed() {
        AuthorKind::Agent
    } else {
        account
    }
}

/// Whether the whole of `line` is one of `signatures`, in which `*` stands for any run of
/// characters.
fn is_signature(signatures: &[String], line: Option<&str>) -> bool {
    line.is_some_and(|line| {
        signatures
            .iter()
            .any(|one| glob(one.as_bytes(), line.as_bytes()))
    })
}

/// Whether `line`, which may be several lines joined into one, starts with the words of
/// `signature`, in which `*` stands for any run of characters, and not with a longer word that
/// begins as it does.
fn starts_with(line: &str, signature: &str) -> bool {
    line.char_indices()
        .filter_map(|(at, character)| character.is_whitespace().then_some(at))
        .chain([line.len()])
        .filter_map(|end| line.get(..end))
        .any(|start| glob(signature.as_bytes(), start.as_bytes()))
}

/// The first line of `text` that is not blank, read as [`last_line`] reads the last.
fn first_line(text: &str) -> Option<&str> {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .and_then(own_words)
}

/// The last line of `text` that is not blank, without the white space at its ends, and none when
/// Markdown shows that line as code, after a tab or four spaces, or as a quote, after `>`: it is an
/// example of a line, or another text's.
fn last_line(text: &str) -> Option<&str> {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(own_words)
}

/// `line` without the white space at its ends, and none when Markdown shows it as code or as a
/// quote of someone else's words.
fn own_words(line: &str) -> Option<&str> {
    let unspaced = line.trim_start_matches(' ');
    let code = line.len() - unspaced.len() >= 4 || unspaced.starts_with('\t');
    (!code && !unspaced.starts_with('>')).then(|| line.trim())
}

/// Slackbot's user id: Slack's own messages, a reminder among them, name it with no `bot_id`.
const SLACKBOT: &str = "USLACKBOT";

/// Who sent a Slack message, by what Slack says in it (`raw`): a bot when an app sent it, which
/// Slack marks with a `bot_id`, an integration did, the `bot_message` subtype, or Slackbot did;
/// a person when it names only another `user`; unknown when it names neither.
fn slack_author(raw: &Value) -> AuthorKind {
    let named = |key: &str| {
        raw.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    if named("bot_id").is_some()
        || named("subtype") == Some("bot_message")
        || named("user") == Some(SLACKBOT)
    {
        AuthorKind::Bot
    } else if named("user").is_some() {
        AuthorKind::Person
    } else {
        AuthorKind::Unknown
    }
}

/// The scheme of `pointer`: what comes before its first `:`, or the whole pointer.
fn scheme_of(pointer: &str) -> &str {
    pointer
        .split_once(':')
        .map_or(pointer, |(scheme, _)| scheme)
}

/// The verdict on a GitHub record, whose `raw` reads as `raw` and whose author is
/// `author_kind`; the first rule that matches decides.
fn github_verdict(
    people: &People,
    record: &Record,
    raw: &GithubRaw,
    author_kind: AuthorKind,
) -> Verdict {
    let label = record.label.as_deref();
    let verdict = |reason| Verdict::new(reason, author_kind);
    if is_commit(&record.pointer) || label == Some("commit") {
        return verdict(Reason::Commit);
    }
    match raw {
        GithubRaw::ReviewRequest(request) => {
            // A request the record says was asked of someone else is not the person's, as when
            // `person_login` changed after the window was fetched.
            let asks_person = request
                .requested
                .as_deref()
                .is_some_and(|login| people.is(login));
            return match request.kind {
                Some(RequestKind::Ready) if asks_person => verdict(Reason::ReviewRequestReady),
                Some(RequestKind::ByName)
                    if asks_person
                        && people
                            .is_person(request.actor.as_deref(), request.actor_type.as_deref()) =>
                {
                    verdict(Reason::ReviewRequestByName)
                }
                _ => verdict(Reason::ReviewRequestNotEligible),
            };
        }
        GithubRaw::Assigned(assigned)
            if assigned
                .assignee
                .as_deref()
                .is_some_and(|login| people.is(login)) =>
        {
            return verdict(Reason::Assigned);
        }
        GithubRaw::Item(_) | GithubRaw::Assigned(_) | GithubRaw::Authored(_) => {}
    }
    if author_kind == AuthorKind::Person {
        return verdict(Reason::Person);
    }
    if people.names_person(&record.text)
        || record
            .title
            .as_deref()
            .is_some_and(|title| people.names_person(title))
    {
        return verdict(Reason::NamesPerson);
    }
    if let GithubRaw::Item(item) = raw {
        if item.assignees.iter().any(|login| people.is(login)) {
            return verdict(Reason::Assigned);
        }
    }
    if author_kind == AuthorKind::Bot {
        verdict(Reason::Bot)
    } else {
        verdict(Reason::Agent)
    }
}

/// The verdict on GitHub's notification mail, `record`, by who sent it, `author_kind`, and what
/// it says. `reasons`, its `X-GitHub-Reason`, lists the reasons the whole thread involves the
/// person for, separated by `;` (a `,` is read the same way), not why GitHub sent this one mail:
/// it says only that the person is in the thread. Text that names the person keeps the mail,
/// whoever sent it. Otherwise a bot's, an agent's or an unknown sender's mail is dropped, a
/// review request being the GitHub source's to decide. A person's mail is dropped when the
/// rule's team-request pattern matches its text (that request asks a team, not the person), is
/// a review request by name when the thread lists `review_requested` and the text says so, is
/// kept when the thread lists `mention`, `assign`, `author`, `comment` or `review_requested`,
/// and is not for the person otherwise.
fn notification_verdict(
    rule: &MailRule,
    record: &Record,
    reasons: &str,
    author_kind: AuthorKind,
) -> Verdict {
    let MailRule {
        people,
        team_request,
    } = rule;
    let lists = |name: &str| {
        reasons
            .split([';', ','])
            .any(|reason| reason.trim().eq_ignore_ascii_case(name))
    };
    let review_requested = lists("review_requested");
    let verdict = |reason| Verdict::new(reason, author_kind);
    if people.names_person(&record.text) {
        verdict(Reason::NamesPerson)
    } else if author_kind != AuthorKind::Person {
        verdict(if review_requested {
            Reason::ReviewRequestNotEligible
        } else {
            Reason::NotificationNotForPerson
        })
    } else if team_request.is_match(&record.text) {
        verdict(Reason::ReviewRequestNotEligible)
    } else if review_requested && record.text.contains(REVIEW_REQUEST_BY_NAME) {
        verdict(Reason::ReviewRequestByName)
    } else if review_requested
        || ["mention", "assign", "author", "comment"]
            .into_iter()
            .any(lists)
    {
        verdict(Reason::ThreadInvolvesPerson)
    } else {
        verdict(Reason::NotificationNotForPerson)
    }
}

/// Whether a GitHub pointer names a commit: `github:<owner>/<repo>@<sha>`.
fn is_commit(pointer: &str) -> bool {
    pointer.split_once(':').is_some_and(|(_, locator)| {
        locator
            .split('#')
            .next()
            .is_some_and(|repository| repository.contains('@'))
    })
}

/// The byte a rule's fingerprint writes after each setting it reads. No UTF-8 text holds it, so
/// a setting's end is never part of a setting.
const SETTING_END: u8 = 0xff;

/// The byte a rule's fingerprint writes before each agent signature, so that one is never read
/// as an agent login, and a rule with none keeps the fingerprint it had before the setting. No
/// UTF-8 text holds it.
const SIGNATURE_START: u8 = 0xfd;

/// The byte a rule's fingerprint writes after each ruled scheme's settings, the end of its lists
/// of agents. No UTF-8 text holds it either, so no two runs of settings write the same
/// bytes.
const RULE_END: u8 = 0xfe;

/// A rule's fingerprint: the first eight bytes of `hasher`'s SHA-256, as a little-endian number.
/// The record index keeps it on disk with each message it notes, so it must be the same in every
/// build: it hashes bytes [`Eligibility::configured`] writes itself, never what a
/// [`std::hash::Hash`] implementation feeds a hasher, which the standard library does not keep
/// the same between Rust releases or platforms.
fn fingerprint_of(hasher: Sha256) -> u64 {
    let digest = hasher.finalize();
    let mut first = [0; 8];
    for (byte, from) in first.iter_mut().zip(digest) {
        *byte = from;
    }
    u64::from_le_bytes(first)
}
