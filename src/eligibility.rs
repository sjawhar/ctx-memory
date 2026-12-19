//! The eligibility rule: which stored messages the graph reads.
//!
//! A tree whose GitHub source names a `person_login` reads people's GitHub discussion and what
//! needs that person, and not the traffic of agents and bots: their comments and reviews, and
//! every commit. The rule judges one stored record at a time from what the record carries — its
//! pointer, label, author, text, title, and the facts the source keeps in `raw` — so a window
//! fetched before the rule existed is judged the way a new one is. The fetch applies it before
//! it writes a window, and `ctx pending` and `ctx delta` apply it when they read a stored one.
//!
//! A Gmail source with `github_notification_rule = "eligible-only"` judges GitHub's notification
//! mail by its `X-GitHub-Reason` and `X-GitHub-Sender` headers against the same person; any
//! other mail is not ruled.
//!
//! Without a `person_login` the rule is off and every message is kept.
//!
//! Each verdict also says who wrote the message ([`AuthorKind`]), and readers name an agent's or
//! a bot's message by it (`record::render`). A message the rule does not judge is still told
//! by what its source keeps: a Slack message by what Slack says of its sender, and a GitHub
//! record or GitHub's notification mail by the same test of the account as the rule's.

pub mod check;
pub mod raw;
pub mod report;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{bail, Context as _, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{SourceConfig, TreeConfig};
use crate::exclude::glob;
use crate::record::Record;
use crate::source::gmail::{notification_rule, NotificationRule};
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

/// The rule each pointer scheme is judged by.
pub struct Eligibility {
    rules: BTreeMap<String, Rule>,
    unruled: BTreeMap<String, Unruled>,
    fingerprint: u64,
}

enum Rule {
    Github(People),
    GmailNotifications {
        people: People,
        /// [`TEAM_REQUEST_SHAPE`].
        team_request: Regex,
    },
}

/// A configured source the rule does not judge, by what tells who wrote its messages.
#[derive(Clone, Copy)]
enum Unruled {
    Slack,
    Github,
    Gmail,
}

/// A GitHub source's eligibility settings: `person_login`, the person whose work the rule
/// keeps, and `agent_logins`, the logins that are agents, `*` standing for any run of
/// characters. Every reader of the settings reads them as this, and the rule's fingerprint
/// hashes it whole, so a setting that changes verdicts changes the fingerprint too.
#[derive(Clone, Debug, Default, Deserialize, Hash, PartialEq, Eq)]
pub struct PersonRule {
    pub person_login: String,
    #[serde(default)]
    pub agent_logins: Vec<String>,
}

impl PersonRule {
    /// The rule `source` names: none unless it is a GitHub source with a `person_login`.
    ///
    /// # Errors
    ///
    /// Returns an error when `person_login` is not a string or `agent_logins` is not a list
    /// of strings.
    pub fn of(source: &SourceConfig) -> Result<Option<Self>> {
        if source.kind != "github" || !source.settings.contains_key("person_login") {
            return Ok(None);
        }
        let settings: toml::Table = ["person_login", "agent_logins"]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), source.settings.get(key)?.clone())))
            .collect();
        toml::Value::Table(settings)
            .try_into()
            .map(Some)
            .with_context(|| {
                format!(
                    "source {}: person_login must be a string and agent_logins a list of strings",
                    source.id
                )
            })
    }

    /// The person and the agents the rule names.
    ///
    /// # Errors
    ///
    /// Returns an error when the person or an agent pattern is empty.
    pub fn people(&self) -> Result<People> {
        People::new(&self.person_login, &self.agent_logins)
    }
}

/// The person whose work the rule keeps, and the logins that are agents.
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

/// Who wrote a message, as the rule tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthorKind {
    Person,
    Agent,
    Bot,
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

    /// What a reader prints after the author's name: ` (agent)` or ` (bot)` for an agent's or
    /// a bot's message, and nothing for anyone else's.
    #[must_use]
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Agent => " (agent)",
            Self::Bot => " (bot)",
            Self::Person | Self::Unknown => "",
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
    /// scheme with the person of the one GitHub source that names one. Every other Slack,
    /// GitHub and Gmail source's scheme is unruled, and its verdicts still say who wrote each
    /// message.
    ///
    /// # Errors
    ///
    /// Returns an error when `person_login` or an `agent_logins` pattern is empty or not a
    /// string, when a Gmail source's configuration cannot be read (its
    /// `github_notification_rule` among it), or when a Gmail source asks for the eligible-only
    /// rule and not exactly one GitHub source names a person.
    pub fn configured(config: &TreeConfig) -> Result<Self> {
        let mut rules = BTreeMap::new();
        let mut people = Vec::new();
        for source in &config.sources {
            let Some(rule) = PersonRule::of(source)? else {
                continue;
            };
            let named = rule
                .people()
                .with_context(|| format!("source {}", source.id))?;
            rules.insert(crate::source::scheme(source)?, Rule::Github(named.clone()));
            people.push(named);
        }
        for source in config
            .sources
            .iter()
            .filter(|source| source.kind == "gmail")
        {
            let rule =
                notification_rule(source).with_context(|| format!("source {}", source.id))?;
            if rule == NotificationRule::EligibleOnly {
                let [named] = people.as_slice() else {
                    bail!(
                        concat!(
                            "source {}: github_notification_rule = \"eligible-only\" needs ",
                            "exactly one github source with person_login"
                        ),
                        source.id
                    );
                };
                rules.insert(
                    crate::source::scheme(source)?,
                    Rule::GmailNotifications {
                        people: named.clone(),
                        team_request: TEAM_REQUEST_SHAPE
                            .as_ref()
                            .map_err(Clone::clone)
                            .context("building the team-request pattern")?
                            .clone(),
                    },
                );
            }
        }
        let mut hasher = DefaultHasher::new();
        for (scheme, rule) in &rules {
            scheme.hash(&mut hasher);
            let (kind, named) = match rule {
                Rule::Github(named) => ("github", named),
                Rule::GmailNotifications { people, .. } => ("gmail", people),
            };
            kind.hash(&mut hasher);
            named.rule.hash(&mut hasher);
        }
        let fingerprint = if rules.is_empty() { 0 } else { hasher.finish() };
        let mut unruled = BTreeMap::new();
        for source in &config.sources {
            let kind = match source.kind.as_str() {
                "slack" => Unruled::Slack,
                "github" => Unruled::Github,
                "gmail" => Unruled::Gmail,
                _ => continue,
            };
            let scheme = crate::source::scheme(source)?;
            if !rules.contains_key(&scheme) {
                unruled.insert(scheme, kind);
            }
        }
        Ok(Self {
            rules,
            unruled,
            fingerprint,
        })
    }

    /// The rule that keeps every message.
    #[must_use]
    pub const fn off() -> Self {
        Self {
            rules: BTreeMap::new(),
            unruled: BTreeMap::new(),
            fingerprint: 0,
        }
    }

    /// Whether every message is kept.
    #[must_use]
    pub fn is_off(&self) -> bool {
        self.rules.is_empty()
    }

    /// Whether any configured source's messages can tell who wrote them, so that an author kind
    /// can be other than unknown: a Slack, GitHub or Gmail source.
    #[must_use]
    pub fn tells_authors(&self) -> bool {
        !self.rules.is_empty() || !self.unruled.is_empty()
    }

    /// The person of the one GitHub source that names a `person_login`, when exactly one does.
    #[must_use]
    pub fn person(&self) -> Option<&People> {
        let mut github = self.rules.values().filter_map(|rule| match rule {
            Rule::Github(people) => Some(people),
            Rule::GmailNotifications { .. } => None,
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

    /// The rule's answer for `record`, by the rule of its pointer's scheme. A message no rule
    /// judges is kept, and its author is told by what its source keeps.
    #[must_use]
    pub fn verdict(&self, record: &Record) -> Verdict {
        match self.rule_of(record) {
            Some(Rule::Github(people)) => github_verdict(people, record),
            Some(Rule::GmailNotifications {
                people,
                team_request,
            }) => notification_verdict(people, team_request, record),
            None => Verdict::new(Reason::NotRuled, self.unruled_author(record)),
        }
    }

    /// Who wrote `record`, as its verdict says: what a reader names an agent's or a bot's
    /// message by.
    #[must_use]
    pub fn author_kind(&self, record: &Record) -> AuthorKind {
        self.verdict(record).author_kind
    }

    /// Whether the rule judges `record` as GitHub's notification mail: its pointer's scheme is
    /// that of a Gmail source with `github_notification_rule = "eligible-only"`, whatever the
    /// source names it, and it carries `X-GitHub-Reason`.
    #[must_use]
    pub fn judges_as_notification_mail(&self, record: &Record) -> bool {
        matches!(self.rule_of(record), Some(Rule::GmailNotifications { .. }))
            && header(&record.raw, "X-GitHub-Reason").is_some()
    }

    /// The rule of `record`'s pointer's scheme.
    fn rule_of(&self, record: &Record) -> Option<&Rule> {
        self.rules.get(scheme_of(&record.pointer))
    }

    /// Who wrote `record`, a message no rule judges, by what its source keeps: a Slack message
    /// by what Slack says of its sender ([`slack_author`]); a GitHub record by its login and
    /// the account kind `raw` keeps, and GitHub's notification mail by its `X-GitHub-Sender`,
    /// each tested as the rule tests an account, with the agent patterns of the tree's one
    /// person when it names exactly one and none otherwise. Other mail, and a record of any
    /// other source, is unknown.
    fn unruled_author(&self, record: &Record) -> AuthorKind {
        let agents = self
            .person()
            .map_or(&[][..], |people| people.rule.agent_logins.as_slice());
        match self.unruled.get(scheme_of(&record.pointer)) {
            Some(Unruled::Slack) => slack_author(&record.raw),
            Some(Unruled::Github) => account_kind(
                agents,
                record.author.as_deref(),
                GithubRaw::read(record.label.as_deref(), &record.raw).account_kind(),
            ),
            Some(Unruled::Gmail) if header(&record.raw, "X-GitHub-Reason").is_some() => {
                account_kind(
                    agents,
                    header(&record.raw, "X-GitHub-Sender").map(str::trim),
                    None,
                )
            }
            Some(Unruled::Gmail) | None => AuthorKind::Unknown,
        }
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

/// Who sent a Slack message, by what Slack says in it (`raw`): a bot when an app sent it, which
/// Slack marks with a `bot_id`, or an integration did, the `bot_message` subtype; a person when
/// it names only a `user`; unknown when it names neither.
fn slack_author(raw: &Value) -> AuthorKind {
    let names = |key: &str| {
        raw.get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    };
    if names("bot_id") || raw.get("subtype").and_then(Value::as_str) == Some("bot_message") {
        AuthorKind::Bot
    } else if names("user") {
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

/// The verdict on a GitHub record; the first rule that matches decides.
fn github_verdict(people: &People, record: &Record) -> Verdict {
    let label = record.label.as_deref();
    let raw = GithubRaw::read(label, &record.raw);
    let author_kind = people.kind(record.author.as_deref(), raw.account_kind());
    let verdict = |reason| Verdict::new(reason, author_kind);
    if is_commit(&record.pointer) || label == Some("commit") {
        return verdict(Reason::Commit);
    }
    match &raw {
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
    if let GithubRaw::Item(item) = &raw {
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

/// The verdict on a mail: GitHub's notification mail by who sent it and what it says, other
/// mail not ruled. `X-GitHub-Reason` lists the reasons the whole thread involves the person
/// for, separated by `;` (a `,` is read the same way), not why GitHub sent this one mail: it
/// says only that the person is in the thread. Text that names the person keeps the mail,
/// whoever sent it. Otherwise a bot's, an agent's or an unknown sender's mail is dropped, a
/// review request being the GitHub source's to decide. A person's mail is dropped when
/// `team_request` matches its text (that request asks a team, not the person), is a review
/// request by name when the thread lists `review_requested` and the text says so, is kept when
/// the thread lists `mention`, `assign`, `author`, `comment` or `review_requested`, and is not
/// for the person otherwise.
fn notification_verdict(people: &People, team_request: &Regex, record: &Record) -> Verdict {
    let Some(reasons) = header(&record.raw, "X-GitHub-Reason") else {
        return Verdict::NOT_RULED;
    };
    let lists = |name: &str| {
        reasons
            .split([';', ','])
            .any(|reason| reason.trim().eq_ignore_ascii_case(name))
    };
    let sender = header(&record.raw, "X-GitHub-Sender").map(str::trim);
    let author_kind = people.kind(sender, None);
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

/// A header of a mail the Gmail source stored whole, its name matched without regard to case.
fn header<'a>(raw: &'a Value, name: &str) -> Option<&'a str> {
    raw.pointer("/payload/headers")
        .and_then(Value::as_array)?
        .iter()
        .find(|header| {
            header
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|found| found.eq_ignore_ascii_case(name))
        })?
        .get("value")
        .and_then(Value::as_str)
}
