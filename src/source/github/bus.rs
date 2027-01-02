//! The read-only `ClickHouse` endpoint and the GitHub delivery envelope it stores.

pub(super) mod changes;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use reqwest::blocking::Client;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::api::github::Repo;
use crate::credentials::{self, Secret};

use super::cursor_state::Position;
use super::public::Named;
use super::{records::stream_id, FetchRequest};

const URL: &str = "CTX_GITHUB_EVENTS_URL";
const PROXY: &str = "CTX_GITHUB_EVENTS_PROXY";
const AUDIENCE: &str = "CTX_GITHUB_EVENTS_AUDIENCE";
const ADDRESS: &str = "CTX_GITHUB_EVENTS_ADDRESS";
// A Google identity token lasts an hour; a store keeps one for 45 minutes.
const TOKEN_AGE: Duration = Duration::from_mins(45);
const PREFIX: &str = "notifications.github.";
pub(super) const PAGE: usize = 20_000;
pub(super) const OVERLAP: TimeDelta = TimeDelta::minutes(10);
const DELAY: TimeDelta = TimeDelta::minutes(1);
/// How far behind the window a watermark may be for the shared read of every owner to reach
/// it: two ordinary 15-minute fetch intervals.
const RECENT: TimeDelta = TimeDelta::minutes(30);
/// How much of the lane one run reads for a repository whose watermark is further behind,
/// through a query of its owner's deliveries alone.
pub(super) const CATCH_UP: TimeDelta = TimeDelta::hours(1);
/// How near the end of a read the store must hold a delivery of a public repository it serves,
/// when GitHub dates the repository's newest change after that end ([`Run::select`]): the age
/// past which [`Lane::bounds`] takes the whole store for stale.
const SILENCE: TimeDelta = OVERLAP;
/// Why a public repository the store serves is read through the REST feed when GitHub shows a
/// change the store holds no delivery for ([`Run::select`]).
pub(super) const STORE_SILENT: &str = "store-silent";
/// Why a public repository the store serves is read from the store but holds its cursor: the
/// pre-pass gave no answer of when the repository last changed ([`Selection::unconfirmed`]).
pub(super) const ACTIVITY_UNREAD: &str = "activity-unread";

// The global lane is also the liveness signal: a quiet owner is not a stale store. Read the
// first row using the table order, independently of the one-hour filter on the latest write.
const BOUNDS_SQL: &str = "SELECT toString(maxOrNull(written_at)) AS newest, \
    toString((SELECT written_at FROM events.github_lane ORDER BY written_at LIMIT 1)) AS oldest \
    FROM events.github_lane WHERE written_at > now64(3, 'UTC') - INTERVAL 1 HOUR FORMAT JSONEachRow";

/// Where a run reads the GitHub deliveries of the repositories its installations list, and of
/// the public repositories it serves from the store: the event store ([`Store`]), the only one
/// a deployment has.
pub(super) trait Lane {
    /// Whether the lane is live, and then the window it holds.
    fn bounds(&self, now: DateTime<Utc>) -> Result<Liveness>;

    /// The deliveries written after `from` and by `window.to` of each of `scopes`, with the
    /// installation deliveries of the same time. A scope is an owner's login, for every
    /// repository of that owner ([`owners`]), or `owner.name`, for that one repository
    /// ([`repositories`]): a delivery's subject starts with either, lower-cased.
    fn window(
        &self,
        window: Window,
        from: DateTime<Utc>,
        scopes: BTreeSet<String>,
    ) -> Result<Batch>;

    /// What names the lane in a catalog's scope, so a catalog read from another lane is not
    /// reused.
    fn name(&self) -> &str;
}

pub(super) struct Store {
    client: Client,
    url: reqwest::Url,
    identity: Option<Identity>,
}

/// The Google identity token a store behind a token-checking front door is sent, minted by the
/// metadata server for `audience` on the first query and again once it is [`TOKEN_AGE`] old.
struct Identity {
    audience: String,
    minted: Mutex<Option<(Instant, Secret)>>,
}

impl Identity {
    fn token(&self) -> Result<Secret> {
        let mut minted = self
            .minted
            .lock()
            .map_err(|_| anyhow!("the GitHub event-store token lock was poisoned"))?;
        if let Some((_, token)) = minted.as_ref().filter(|(at, _)| at.elapsed() < TOKEN_AGE) {
            return Ok(token.clone());
        }
        let token = credentials::metadata_identity_token(&self.audience)
            .with_context(|| format!("minting the GitHub event-store token for {AUDIENCE}"))?;
        *minted = Some((Instant::now(), token.clone()));
        Ok(token)
    }
}

impl Store {
    /// The store `CTX_GITHUB_EVENTS_URL` names, which every run that reads an installation
    /// needs: without it the GitHub source fails rather than poll GitHub.
    pub(super) fn load() -> Result<Self> {
        let url = super::super::environment(URL)?.with_context(|| {
            format!(
                "set {URL}: the GitHub source reads the repositories its installations list \
                 from the GitHub event store"
            )
        })?;
        let url = reqwest::Url::parse(&url)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .with_context(|| {
                format!("{URL} must be an HTTP endpoint without credentials, a query or a fragment")
            })?;
        let mut client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(75));
        if let Some(proxy) = super::super::environment(PROXY)? {
            let proxy =
                reqwest::Proxy::all(proxy).map_err(|_| anyhow::anyhow!("invalid {PROXY}"))?;
            client = client.proxy(proxy);
        }
        if let Some(address) = super::super::environment(ADDRESS)? {
            let host = url
                .host_str()
                .with_context(|| format!("{URL} has no host"))?;
            // Port 0 leaves the port to the URL: its own, or its scheme's.
            let address = address
                .parse::<SocketAddr>()
                .or_else(|_| address.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 0)))
                .map_err(|_| {
                    anyhow!(
                        "{ADDRESS} must be an IP address or an IP address and port, such as \
                         192.0.2.1 or 192.0.2.1:443"
                    )
                })?;
            client = client.resolve(host, address);
        }
        let identity = super::super::environment(AUDIENCE)?
            .filter(|audience| !audience.trim().is_empty())
            .map(|audience| Identity {
                audience,
                minted: Mutex::new(None),
            });
        Ok(Self {
            client: client
                .build()
                .context("opening GitHub event-store HTTP client")?,
            url,
            identity,
        })
    }

    fn query(
        &self,
        sql: &str,
        params: &[(String, String)],
    ) -> Result<impl Iterator<Item = Result<String>>> {
        let mut request = self
            .client
            .post(self.url.clone())
            .query(params)
            .body(sql.to_owned());
        if let Some(identity) = &self.identity {
            request = request.bearer_auth(identity.token()?.expose());
        }
        let response = request
            .send()
            .map_err(reqwest::Error::without_url)
            .context("reading GitHub event store")?;
        if !response.status().is_success() {
            bail!("GitHub event store returned HTTP {}", response.status());
        }
        Ok(BufReader::new(response)
            .lines()
            .map(|line| line.context("reading an event-store row")))
    }
}

impl Lane for Store {
    fn bounds(&self, now: DateTime<Utc>) -> Result<Liveness> {
        let mut lines = self.query(BOUNDS_SQL, &[])?;
        let line = lines
            .next()
            .context("event store did not return a liveness row")??;
        let bounds: Bounds = serde_json::from_str(&line).context("reading event-store bounds")?;
        let Some(newest) = bounds.newest.filter(|newest| *newest >= now - OVERLAP) else {
            return Ok(Liveness::Stale(bounds.newest));
        };
        let oldest = bounds
            .oldest
            .context("event store returned a newest row with no oldest row")?;
        Ok(Liveness::Live(Window {
            oldest,
            to: (now - DELAY).min(newest),
        }))
    }

    /// Reads the scopes together, not one query per repository. When a full page ends on a
    /// repeated sort key, reread that boundary from before the key; do not skip tied rows.
    fn window(
        &self,
        window: Window,
        from: DateTime<Utc>,
        scopes: BTreeSet<String>,
    ) -> Result<Batch> {
        // The text form is named apart from the column: ClickHouse lets an alias stand for the
        // column of its name in WHERE and ORDER BY too, so `toString(written_at) AS written_at`
        // made the comparison with the DateTime64 bounds compare a string, which ClickHouse
        // refuses. toString keeps the form `time` reads whatever date_time_output_format says.
        let mut sql = String::from("SELECT subject, toString(written_at) AS written_at_text, body FROM events.github_lane WHERE (\
            subject IN ('notifications.github.unknown.unknown.installation', 'notifications.github.unknown.unknown.installation_repositories')");
        let mut params = vec![
            ("param_last_w".to_owned(), sql_time(from)),
            ("param_last_s".to_owned(), String::new()),
            ("param_to".to_owned(), sql_time(window.to)),
        ];
        // ClickHouse's lower() changes ASCII letters only, as `to_ascii_lowercase` does.
        for (index, scope) in scopes.into_iter().enumerate() {
            write!(
                sql,
                " OR startsWith(lower(subject), {{owner{index}:String}})"
            )?;
            params.push((
                format!("param_owner{index}"),
                format!("{PREFIX}{}.", scope.to_ascii_lowercase()),
            ));
        }
        write!(sql, ") AND (written_at, subject) > ({{last_w:DateTime64(3, 'UTC')}}, {{last_s:String}}) \
            AND written_at <= {{to:DateTime64(3, 'UTC')}} ORDER BY written_at, subject LIMIT {PAGE} FORMAT JSONEachRow")?;
        let mut batch = Batch::default();
        let mut seen = BTreeSet::new();
        loop {
            // Decode the page incrementally. Keep only the last group until we know whether
            // the SQL LIMIT cut it in half; the next page rereads that group if it did.
            let mut current = None;
            let mut group = Vec::new();
            let mut count = 0;
            let mut resume = None;
            for line in self.query(&sql, &params)? {
                let row: Row =
                    serde_json::from_str(&line?).context("reading GitHub event-store row")?;
                let key = (row.written_at, row.subject);
                if current.as_ref() != Some(&key) {
                    if let Some(previous) = current.replace(key) {
                        resume = Some(previous);
                        batch.add(&mut seen, group.drain(..));
                    }
                }
                match Event::parse(
                    current.as_ref().context("missing event sort key")?,
                    &row.body,
                )? {
                    Some(Parsed::Delivery(event)) => group.push(*event),
                    Some(Parsed::Heard(heard)) => batch.hear(heard),
                    None => {}
                }
                count += 1;
            }
            if count < PAGE {
                batch.add(&mut seen, group);
                break;
            }
            let (time, subject) = resume.context("too many GitHub lane rows with one sort key")?;
            let mut first = params.iter_mut();
            first.next().context("missing time parameter")?.1 = sql_time(time);
            first.next().context("missing subject parameter")?.1 = subject;
        }
        Ok(batch)
    }

    fn name(&self) -> &str {
        self.url.as_str()
    }
}

fn sql_time(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

fn time(raw: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
    NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f").map(|value| value.and_utc())
}

fn read_time<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
    time(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}

fn optional_time<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DateTime<Utc>>, D::Error> {
    Option::<String>::deserialize(d)?
        .as_deref()
        .map(time)
        .transpose()
        .map_err(serde::de::Error::custom)
}

#[derive(Deserialize)]
struct Bounds {
    #[serde(deserialize_with = "optional_time")]
    newest: Option<DateTime<Utc>>,
    #[serde(deserialize_with = "optional_time")]
    oldest: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy)]
pub(super) struct Window {
    pub(super) oldest: DateTime<Utc>,
    pub(super) to: DateTime<Utc>,
}

impl Window {
    /// Whether the lane holds everything after `cursor`, so the lane alone can read a stream
    /// from it: it does unless `cursor` is older than the lane's first row.
    pub(super) fn can_resume(self, cursor: DateTime<Utc>) -> bool {
        cursor >= self.oldest
    }

    /// Whether the shared read of every owner reaches `watermark` ([`RECENT`]).
    pub(super) fn recent(self, watermark: DateTime<Utc>) -> bool {
        watermark >= self.to - RECENT
    }

    /// Where a run's read of a repository whose watermark is `watermark` ends: the window's
    /// end, or, for a watermark further behind than [`RECENT`], [`CATCH_UP`] after it.
    pub(super) fn end(self, watermark: DateTime<Utc>) -> DateTime<Utc> {
        if self.recent(watermark) {
            self.to
        } else {
            (watermark + CATCH_UP).min(self.to)
        }
    }

    /// What the run reads of the lane for `repos`: one shared query of every owner from the
    /// earliest recent watermark, and, for each repository further behind, a query of its
    /// owner alone from its watermark to [`Window::end`]. A catalog checked longer ago than
    /// [`RECENT`] does not widen the shared query; the run lists the installations again.
    pub(super) fn reads<'a>(
        self,
        request: &FetchRequest,
        state: &super::State,
        repos: impl IntoIterator<Item = &'a Repo>,
    ) -> Reads {
        let from = state
            .catalog
            .as_ref()
            .map(|catalog| catalog.checked)
            .filter(|checked| self.can_resume(*checked) && self.recent(*checked))
            .unwrap_or(self.to);
        self.reads_from(from, request, &state.events, repos, owner_scope)
    }

    /// [`Window::reads`] from no later than `from`, each repository read under its `scope`.
    fn reads_from<'a>(
        self,
        mut from: DateTime<Utc>,
        request: &FetchRequest,
        saved: &BTreeMap<String, super::cursor_state::EventCursor>,
        repos: impl IntoIterator<Item = &'a Repo>,
        scope: fn(&Repo) -> String,
    ) -> Reads {
        let mut lagging = BTreeSet::new();
        for repo in repos {
            let Some(watermark) =
                watermark(request, saved, repo).filter(|watermark| self.can_resume(*watermark))
            else {
                continue;
            };
            if self.recent(watermark) {
                from = from.min(watermark);
            } else {
                lagging.insert((scope(repo), watermark));
            }
        }
        Reads {
            from: from - OVERLAP,
            lagging,
        }
    }
}

/// The lane queries of one run ([`Window::reads`]).
pub(super) struct Reads {
    /// Where the shared query of every scope starts.
    from: DateTime<Utc>,
    /// The scope and watermark of each repository further behind than [`RECENT`].
    lagging: BTreeSet<(String, DateTime<Utc>)>,
}

/// Reads `scopes`' deliveries as `reads` plans them, into one batch.
pub(super) fn read_lane(
    lane: &dyn Lane,
    window: Window,
    reads: Reads,
    scopes: BTreeSet<String>,
) -> Result<Batch> {
    let mut batch = lane.window(window, reads.from, scopes)?;
    for (scope, watermark) in reads.lagging {
        let bounded = Window {
            to: window.end(watermark),
            ..window
        };
        batch.merge(lane.window(bounded, watermark - OVERLAP, BTreeSet::from([scope]))?);
    }
    Ok(batch)
}

/// Adds to `batch` the deliveries of `repos`, the public repositories the run reads from the
/// store (`public_repositories_from_events`), each under its own scope ([`repositories`]): the
/// store holds them because another installation of the webhook app sends them, and their
/// owner's other repositories, which that installation may also cover, private ones too, are
/// not read. The queries are planned as [`Window::reads`] plans the owners', from the
/// repositories' own watermarks.
pub(super) fn read_served<'a>(
    lane: &dyn Lane,
    window: Window,
    request: &FetchRequest,
    state: &super::State,
    repos: impl IntoIterator<Item = &'a Repo> + Clone,
    batch: &mut Batch,
) -> Result<()> {
    let scopes = repositories(repos.clone());
    if scopes.is_empty() {
        return Ok(());
    }
    let reads = window.reads_from(window.to, request, &state.events, repos, repository_scope);
    batch.merge(read_lane(lane, window, reads, scopes)?);
    Ok(())
}

/// Where the run reads `repo` from: the event checkpoint its published cursor still matches,
/// or else the time its cursor is stored through.
fn watermark(
    request: &FetchRequest,
    saved: &BTreeMap<String, super::cursor_state::EventCursor>,
    repo: &Repo,
) -> Option<DateTime<Utc>> {
    let stream = stream_id(repo);
    let cursor = request.cursors.get(&stream)?;
    saved
        .get(&stream)
        .filter(|event| &event.cursor == cursor)
        .map(|event| event.to)
        .or_else(|| position(request, repo).map(|position| position.stored))
}

pub(super) enum Liveness {
    Live(Window),
    Stale(Option<DateTime<Utc>>),
}

#[derive(Deserialize)]
struct Row {
    subject: String,
    #[serde(rename = "written_at_text", deserialize_with = "read_time")]
    written_at: DateTime<Utc>,
    body: String,
}

#[derive(Default, Deserialize)]
struct Payload {
    #[serde(default)]
    repo: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    installation_id: String,
    #[serde(default)]
    repository_id: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    number: Option<MarkerNumber>,
    #[serde(default)]
    url: String,
    #[serde(default)]
    review_id: String,
}

impl Payload {
    /// The kind of a delivery without GitHub's event name: what the listener's own summary says
    /// it is, or else what its subject says.
    fn delivery_kind(&self, subject_kind: &str, tail: Option<&str>) -> Kind {
        if (subject_kind, tail) == ("pr", Some("checks")) {
            return Kind::Check;
        }
        match self.kind.as_str() {
            "repository" => Kind::Repository,
            "installation" | "installation_repositories" => Kind::Installation,
            "ruleset" => Kind::Rules,
            "ci" | "checks" | "stream" | "workflow" | "job" => Kind::Other,
            "comment" if self.url.contains(REVIEW_COMMENT_ANCHOR) => Kind::ReviewComment,
            "comment" => Kind::Comment,
            "sub_issue" => Kind::SubIssue,
            "review" => Kind::Review,
            "issue" => Kind::Issue,
            "pr" => Kind::Pull,
            _ => match subject_kind {
                "issue" => Kind::Issue,
                "pr" => Kind::Pull,
                "mention" => Kind::Comment,
                "push" => Kind::Push,
                _ => Kind::Other,
            },
        }
    }

    /// The object the summary names, for a delivery that carries neither GitHub's body nor an
    /// omission marker: it is read alone, as an omission marker's is.
    fn names(&self, kind: Kind) -> Option<Omitted> {
        let number = self
            .number
            .as_ref()?
            .value()
            .filter(|number| *number != 0)?;
        let object_id = match kind {
            Kind::Issue | Kind::SubIssue | Kind::Pull => String::new(),
            Kind::Comment => anchored_id(&self.url, COMMENT_ANCHOR)?,
            Kind::ReviewComment => anchored_id(&self.url, REVIEW_COMMENT_ANCHOR)?,
            Kind::Review => {
                Some(self.review_id.clone()).filter(|id| id.parse().is_ok_and(|id: u64| id != 0))?
            }
            _ => return None,
        };
        Some(Omitted::object(&self.repo, &self.action, number, object_id))
    }
}

/// What precedes a comment's id in its page address.
const COMMENT_ANCHOR: &str = "#issuecomment-";
const REVIEW_COMMENT_ANCHOR: &str = "#discussion_r";

fn anchored_id(url: &str, anchor: &str) -> Option<String> {
    let (_, id) = url.rsplit_once(anchor)?;
    id.parse::<u64>().ok().filter(|id| *id != 0)?;
    Some(id.to_owned())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PayloadWire {
    Text(String),
    Map(Payload),
}

#[derive(Deserialize)]
struct Envelope {
    source: String,
    dedupe_key: String,
    #[serde(default)]
    github_event: String,
    github_body: Option<String>,
    github_body_omitted: Option<Omitted>,
    payload: Option<PayloadWire>,
}

#[derive(Deserialize)]
pub(super) struct Omitted {
    pub(super) repository: String,
    pub(super) event: String,
    #[serde(default)]
    pub(super) action: String,
    #[serde(default)]
    pub(super) object_id: String,
    #[serde(default)]
    pub(super) object_name: String,
    #[serde(default)]
    pub(super) number: Option<MarkerNumber>,
    #[serde(default)]
    pub(super) head_sha: String,
    #[serde(default)]
    pub(super) before: String,
}

impl Omitted {
    fn object(repository: &str, action: &str, number: u64, object_id: String) -> Self {
        Self {
            repository: repository.to_owned(),
            event: String::new(),
            action: action.to_owned(),
            object_id,
            object_name: String::new(),
            number: Some(MarkerNumber::Number(number)),
            head_sha: String::new(),
            before: String::new(),
        }
    }

    /// The object a body names when the body leaves out a field the run needs of it, as a
    /// listener that keeps only some fields can. The object is then read alone. A pull request
    /// or a review made without the kind of account that wrote it (`user.type`), or a pull
    /// request without its assignees, would lose them. An issue or a pull request without the
    /// time it was opened (`created_at`) would give an old text as new.
    fn partial(kind: Kind, body: &Value) -> Option<Self> {
        let action = body
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let item = body.get(kind.item_path(action)?)?;
        let object = match kind {
            Kind::Issue | Kind::SubIssue | Kind::Pull => item,
            Kind::Review => body.get("review")?,
            _ => return None,
        };
        // GitHub names no author for a deleted account, and that `null` is whole.
        let typed = object.get("user").is_none_or(|user| {
            user.as_object()
                .is_none_or(|user| user.contains_key("type"))
        });
        let has = |field: &str| object.get(field).is_some();
        let whole = match kind {
            Kind::Review => typed,
            Kind::Pull => typed && has("assignees") && has("created_at"),
            _ => has("created_at"),
        };
        if whole {
            return None;
        }
        let object_id = match kind {
            Kind::Review => object
                .get("id")?
                .as_u64()
                .filter(|id| *id != 0)?
                .to_string(),
            _ => String::new(),
        };
        let field =
            |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().to_owned();
        Some(Self::object(
            &field(body.pointer("/repository/full_name")),
            action,
            item.get("number")?.as_u64().filter(|number| *number != 0)?,
            object_id,
        ))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum MarkerNumber {
    Number(u64),
    Text(String),
}

impl MarkerNumber {
    pub(super) fn value(&self) -> Option<u64> {
        match self {
            Self::Number(number) => Some(*number),
            Self::Text(number) => number.parse().ok(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Issue,
    Pull,
    Comment,
    Review,
    ReviewComment,
    Push,
    SubIssue,
    /// The relay's settlement of a pull request's checks, which its subject numbers.
    Check,
    /// GitHub's own check run, check suite or commit status, which names a commit.
    HeadCheck,
    /// A branch protection rule or ruleset changed.
    Rules,
    Repository,
    Installation,
    Other,
}

impl Kind {
    fn webhook(kind: &str) -> Self {
        match kind {
            "issues" => Self::Issue,
            "pull_request" => Self::Pull,
            "issue_comment" => Self::Comment,
            "pull_request_review" => Self::Review,
            "pull_request_review_comment" => Self::ReviewComment,
            "push" => Self::Push,
            "sub_issues" => Self::SubIssue,
            "check_run" | "check_suite" | "status" => Self::HeadCheck,
            "branch_protection_rule" | "branch_protection_configuration" | "repository_ruleset" => {
                Self::Rules
            }
            "repository" => Self::Repository,
            "installation" | "installation_repositories" => Self::Installation,
            _ => Self::Other,
        }
    }

    /// The field that holds the issue or the pull request of an `action` delivery.
    pub(super) fn item_path(self, action: &str) -> Option<&'static str> {
        match self {
            Self::Issue | Self::Comment => Some("issue"),
            Self::Pull | Self::Review | Self::ReviewComment => Some("pull_request"),
            Self::SubIssue if action.starts_with("parent_issue_") => Some("sub_issue"),
            Self::SubIssue => Some("parent_issue"),
            _ => None,
        }
    }
}

pub(super) struct Event {
    pub(super) key: String,
    pub(super) at: DateTime<Utc>,
    pub(super) kind: Kind,
    pub(super) body: Option<Value>,
    pub(super) omitted: Option<Omitted>,
    pub(super) repo: Option<Named>,
    pub(super) repo_id: Option<u64>,
    pub(super) installation: Option<u64>,
    pub(super) check_item: Option<u64>,
    /// The organization a rule delivery that names no repository governs.
    organization: Option<String>,
    /// Whether only the subject names the repository, as in an old envelope without the
    /// repository's name and id. A subject cannot tell `owner/tasks` from `owner/tasks.x`, so a
    /// public repository the store serves takes no such delivery ([`Event::belongs_to`]).
    by_subject: bool,
}

/// What one lane row tells the run ([`Event::parse`]).
enum Parsed {
    /// A delivery the run projects.
    Delivery(Box<Event>),
    /// Only that the store wrote a delivery of a repository ([`Batch::newest`]): one of a kind
    /// the run does not project, or a body it skips for the copy that carries the body whole.
    Heard(Heard),
}

/// That the store wrote a delivery of the repository `stream` names, lower-cased, and whose id
/// is `repo_id` when the delivery gives it, at `at`.
struct Heard {
    stream: String,
    repo_id: Option<u64>,
    at: DateTime<Utc>,
}

impl Event {
    fn parse((at, subject): &(DateTime<Utc>, String), row: &str) -> Result<Option<Parsed>> {
        let envelope: Envelope =
            serde_json::from_str(row).context("reading a GitHub event envelope")?;
        if envelope.source != "github" || envelope.dedupe_key.is_empty() {
            return Ok(None);
        }
        let mut topic = subject.strip_prefix(PREFIX).unwrap_or_default().split('.');
        let (owner, repository) = (
            topic.next().unwrap_or_default(),
            topic.next().unwrap_or_default(),
        );
        let subject_kind = topic.next().unwrap_or_default();
        let topic_number = topic.next().and_then(|value| value.parse().ok());
        let tail = topic.next();
        let github_kind = envelope
            .github_body_omitted
            .as_ref()
            .map_or(envelope.github_event.as_str(), |marker| {
                marker.event.as_str()
            });
        let payload = match envelope.payload {
            Some(PayloadWire::Text(text)) => serde_json::from_str(&text).unwrap_or_default(),
            Some(PayloadWire::Map(map)) => map,
            None => Payload::default(),
        };
        let body = envelope
            .github_body
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()
            .context("reading the body of a GitHub delivery")?;
        let kind = if github_kind.is_empty() {
            payload.delivery_kind(subject_kind, tail)
        } else {
            Kind::webhook(github_kind)
        };
        let projected = kind != Kind::Other
            && (envelope.github_body_omitted.is_some()
                || !body.as_ref().is_some_and(|body| match kind {
                    Kind::Pull => body.pointer("/pull_request/html_url").is_none(),
                    Kind::Review => body.pointer("/review/html_url").is_none(),
                    Kind::Push => body.get("compare").is_none(),
                    _ => false,
                }));
        let (repo, repo_id, by_subject) = repository_of(
            body.as_ref(),
            envelope.github_body_omitted.as_ref(),
            &payload,
            (owner, repository),
        );
        if !projected {
            return Ok(repo.filter(|_| !by_subject).map(|repo| {
                Parsed::Heard(Heard {
                    stream: repo.stream().to_ascii_lowercase(),
                    repo_id,
                    at: *at,
                })
            }));
        }
        let installation = body
            .as_ref()
            .and_then(|body| body.pointer("/installation/id"))
            .and_then(Value::as_u64)
            .or_else(|| payload.installation_id.parse().ok());
        let organization = if kind == Kind::Rules && repo.is_none() {
            organization(body.as_ref(), owner)
        } else {
            None
        };
        let omitted = envelope.github_body_omitted.or_else(|| {
            body.as_ref()
                .map_or_else(|| payload.names(kind), |body| Omitted::partial(kind, body))
        });
        Ok(Some(Parsed::Delivery(Box::new(Self {
            key: envelope.dedupe_key,
            at: *at,
            kind,
            body,
            omitted,
            repo,
            repo_id,
            installation,
            check_item: (kind == Kind::Check).then_some(topic_number).flatten(),
            organization,
            by_subject,
        }))))
    }

    /// Whether the delivery is one of `repo`'s: the id it gives, when it gives one, is `repo`'s.
    /// For a public repository the store serves (`served`), the delivery must name its
    /// repository itself, by its body, its omission marker or the listener's summary: the
    /// store is asked for such a repository's rows by the start of their subject, which a
    /// repository whose name begins with its name shares.
    pub(super) fn belongs_to(&self, repo: &Repo, served: bool) -> bool {
        self.repo_id.is_none_or(|id| id == repo.id) && !(served && self.by_subject)
    }

    /// Whether the window cannot project the delivery: it has no body, and nothing names the
    /// object to read in its place. A rule delivery needs no body: it concerns every watched
    /// item of its repository whatever its body says.
    pub(super) fn missing_body(&self) -> bool {
        self.body.is_none()
            && self.omitted.is_none()
            && !matches!(
                self.kind,
                Kind::Repository | Kind::Installation | Kind::Check | Kind::Rules
            )
    }

    /// The object the run reads alone for the delivery, when it reads one.
    fn reads_alone(&self) -> Option<(u64, &str)> {
        let named = self.omitted.as_ref().filter(|named| {
            let gone = named.action == "deleted"
                || named.action == "transferred" && self.kind == Kind::Issue;
            !gone
                && matches!(
                    self.kind,
                    Kind::Issue
                        | Kind::SubIssue
                        | Kind::Pull
                        | Kind::Comment
                        | Kind::Review
                        | Kind::ReviewComment
                )
        })?;
        Some((named.number.as_ref()?.value()?, &named.object_id))
    }
}

/// The repository a delivery names, GitHub's id of it, and whether only the subject names it:
/// as its body or its omission marker names it, else as the listener's summary does, else, for
/// an old envelope without them, as its subject's `owner` and `repository` do.
fn repository_of(
    body: Option<&Value>,
    marker: Option<&Omitted>,
    payload: &Payload,
    (owner, repository): (&str, &str),
) -> (Option<Named>, Option<u64>, bool) {
    let full_name = body
        .and_then(|body| body.pointer("/repository/full_name"))
        .and_then(Value::as_str)
        .or_else(|| marker.map(|marker| marker.repository.as_str()))
        .filter(|name| !name.is_empty())
        .unwrap_or(&payload.repo);
    let named = Named::parse(full_name).ok();
    let by_subject = named.is_none();
    let repo = named.or_else(|| {
        // Old envelopes without normalized repository metadata can only name an unambiguous
        // repository via the subject. A body or marker supplies the real spelling.
        (repository != "unknown")
            .then(|| Named::parse(&format!("{owner}/{repository}")).ok())
            .flatten()
    });
    let repo_id = body
        .and_then(|body| body.pointer("/repository/id"))
        .and_then(Value::as_u64)
        .or_else(|| payload.repository_id.parse().ok());
    let by_subject = by_subject && repo.is_some();
    (repo, repo_id, by_subject)
}

/// How many objects a run reads alone for one repository when it can spend `requests` there. A
/// lane read that a budget stops stores nothing and starts from the same watermark again, while
/// the REST feed keeps what it finished, so a window past this goes through the feed. An object
/// costs its own read, and its item's facts at most two more: a repository that has fallen
/// behind, as one does when its lane reads stop, is held to what covers all three.
fn affordable(requests: u32, recent: bool) -> usize {
    let objects = if recent {
        requests - requests / 4
    } else {
        requests / 4
    };
    usize::try_from(objects).unwrap_or(usize::MAX)
}

/// The lower-case login of the organization a delivery names, else of its subject's owner.
fn organization(body: Option<&Value>, owner: &str) -> Option<String> {
    body.and_then(|body| body.pointer("/organization/login"))
        .and_then(Value::as_str)
        .or((owner != "unknown").then_some(owner))
        .filter(|login| !login.is_empty())
        .map(str::to_ascii_lowercase)
}

#[derive(Default)]
pub(super) struct Batch {
    repos: BTreeMap<String, Vec<Event>>,
    /// Rule deliveries that name an organization and no repository, by lower-case login.
    organizations: BTreeMap<String, Vec<Event>>,
    authority: Vec<Event>,
    /// When the store last wrote a delivery of each repository, by its lower-case stream and
    /// the id the delivery gives, whatever its kind and whether or not the run projects it. A
    /// delivery only its subject names counts for no repository ([`Event::by_subject`]).
    heard: BTreeMap<(String, Option<u64>), DateTime<Utc>>,
}

impl Batch {
    fn add(&mut self, seen: &mut BTreeSet<String>, events: impl IntoIterator<Item = Event>) {
        for event in events {
            if let Some(named) = event.repo.as_ref().filter(|_| !event.by_subject) {
                self.hear(Heard {
                    stream: named.stream().to_ascii_lowercase(),
                    repo_id: event.repo_id,
                    at: event.at,
                });
            }
            if !seen.insert(event.key.clone()) {
                continue;
            }
            if matches!(event.kind, Kind::Installation | Kind::Repository) {
                self.authority.push(event);
            } else if let Some(named) = &event.repo {
                self.repos
                    .entry(named.stream().to_ascii_lowercase())
                    .or_default()
                    .push(event);
            } else if let Some(organization) = &event.organization {
                self.organizations
                    .entry(organization.clone())
                    .or_default()
                    .push(event);
            }
        }
    }

    fn hear(&mut self, heard: Heard) {
        let newest = self
            .heard
            .entry((heard.stream, heard.repo_id))
            .or_insert(heard.at);
        *newest = (*newest).max(heard.at);
    }

    /// When the store last wrote a delivery of `repo` that this batch read, of any kind: what
    /// shows that the store still receives the repository ([`Run::select`]).
    pub(super) fn newest(&self, repo: &Repo) -> Option<DateTime<Utc>> {
        let stream = stream_id(repo).to_ascii_lowercase();
        self.heard
            .iter()
            .filter(|((heard, id), _)| *heard == stream && id.is_none_or(|id| id == repo.id))
            .map(|(_, at)| *at)
            .max()
    }

    /// Adds the deliveries of `other` this batch lacks, each repository's and each
    /// organization's in the order they were written.
    fn merge(&mut self, other: Self) {
        for ((stream, repo_id), at) in other.heard {
            self.hear(Heard {
                stream,
                repo_id,
                at,
            });
        }
        let mut seen = self
            .repos
            .values()
            .chain(self.organizations.values())
            .flatten()
            .chain(&self.authority)
            .map(|event| event.key.clone())
            .collect();
        self.add(
            &mut seen,
            other
                .repos
                .into_values()
                .chain(other.organizations.into_values())
                .flatten()
                .chain(other.authority),
        );
        for events in self
            .repos
            .values_mut()
            .chain(self.organizations.values_mut())
        {
            events.sort_by_key(|event| event.at);
        }
        self.authority.sort_by_key(|event| event.at);
    }

    /// The repository's deliveries, then the rule deliveries of the organization that owns it.
    pub(super) fn events<'a>(&'a self, repo: &Repo) -> impl Iterator<Item = &'a Event> {
        let own = self
            .repos
            .get(&stream_id(repo).to_ascii_lowercase())
            .map_or(&[][..], Vec::as_slice);
        let organization = self
            .organizations
            .get(&repo.owner.to_ascii_lowercase())
            .map_or(&[][..], Vec::as_slice);
        own.iter().chain(organization)
    }

    pub(super) fn refreshes(
        &self,
        installations: &[u64],
        catalog: &super::cursor_state::Catalog,
        request: &FetchRequest,
        to: DateTime<Utc>,
    ) -> bool {
        self.authority.iter().any(|event| {
            event.at > catalog.checked
                && (event.kind == Kind::Repository
                    || event
                        .installation
                        .is_some_and(|id| installations.contains(&id)))
        }) || self.repos.iter().any(|(stream, events)| {
            !catalog
                .repos
                .values()
                .flatten()
                .any(|repo| stream_id(repo).eq_ignore_ascii_case(stream))
                && !request
                    .cursors
                    .keys()
                    .any(|known| known.eq_ignore_ascii_case(stream))
                && events.iter().any(|event| {
                    event.at > catalog.checked
                        && event.at <= to
                        && event
                            .installation
                            .is_some_and(|id| installations.contains(&id))
                })
        })
    }
}

pub(super) fn position(request: &FetchRequest, repo: &Repo) -> Option<Position> {
    let cursor = request.cursors.get(&stream_id(repo))?;
    Position::read(Some(cursor), request.window_end, request.backfill_hours).ok()
}

pub(super) struct Discovery<'a> {
    pub(super) governor: &'a mut super::Governor,
    pub(super) state: super::State,
    pub(super) warnings: Vec<super::Warning>,
    pub(super) scope: String,
    pub(super) to: DateTime<Utc>,
    pub(super) reuse: bool,
}

/// The lane scope of every repository of each owner of `repos` ([`Lane::window`]).
pub(super) fn owners<'a>(repos: impl IntoIterator<Item = &'a Repo>) -> BTreeSet<String> {
    repos.into_iter().map(owner_scope).collect()
}

/// The lane scope of each of `repos` alone, `owner.name` ([`Lane::window`]). A delivery's
/// subject names its repository so, lower-cased; a store that writes a repository's subject
/// otherwise serves it nothing, which [`Run::select`] tells from a quiet repository.
pub(super) fn repositories<'a>(repos: impl IntoIterator<Item = &'a Repo>) -> BTreeSet<String> {
    repos.into_iter().map(repository_scope).collect()
}

fn owner_scope(repo: &Repo) -> String {
    repo.owner.to_ascii_lowercase()
}

fn repository_scope(repo: &Repo) -> String {
    format!("{}.{}", repo.owner, repo.name).to_ascii_lowercase()
}

pub(super) fn scope(
    lane: &dyn Lane,
    installations: &[u64],
    request: &FetchRequest,
    excluded: &super::Excluded,
) -> Result<String> {
    use sha2::{Digest as _, Sha256};
    let bytes = serde_json::to_vec(&(
        lane.name(),
        installations,
        &request.exclude,
        &excluded.ids,
        &excluded.list_ids,
    ))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) struct Run {
    pub(super) window: Window,
    pub(super) batch: Batch,
    pub(super) count: usize,
    pub(super) rest: u64,
}

/// When GitHub's pre-pass says a public repository the store serves last changed: the
/// evidence by which [`Run::select`] tells a quiet repository from one the store holds nothing
/// of.
#[derive(Clone, Copy)]
pub(super) enum Changed {
    /// GitHub was not asked, or gave no answer.
    Unknown,
    /// It holds nothing that can change.
    Never,
    /// Its newest change, to whole seconds.
    At(DateTime<Utc>),
}

pub(super) struct Selection<'a> {
    pub(super) position: Option<Position>,
    previous: Option<&'a super::cursor_state::EventCursor>,
    pub(super) events: Vec<&'a Event>,
    /// Why the run reads the repository through the REST feed, when it does.
    pub(super) fallback: Option<&'static str>,
    /// Where the run's read of the repository ends ([`Window::end`]), or, for a public
    /// repository the store serves, where the store is shown to hold it to, and so its cursor.
    pub(super) end: DateTime<Utc>,
    /// Whether GitHub gave no answer of when the repository, a public one the store serves,
    /// last changed ([`ACTIVITY_UNREAD`]). The run then reads the store to `end` all the same,
    /// but cannot tell that the store still receives the repository, so the stream holds the
    /// cursor it was given, and the next run that GitHub answers reads the window again.
    pub(super) unconfirmed: bool,
}

impl Run {
    pub(super) fn new(window: Window, batch: Batch) -> Self {
        Self {
            window,
            batch,
            count: 0,
            rest: 0,
        }
    }

    /// The deliveries the run reads for `repo`, from its watermark: the event checkpoint the
    /// published cursor still matches, or else the cursor's own time, to [`Window::end`]. The
    /// repository is read through the REST feed instead ([`Selection::fallback`]) only where
    /// the lane cannot serve it: it has no cursor, its watermark is older than the lane's first
    /// row, a REST read of it stopped part way or a rewind asked for one, a delivery in its
    /// window has no body and nothing that names its object, or the window names more objects
    /// to read alone than `requests`, the most the run can spend on it, covers ([`affordable`]).
    /// A public repository the store serves (`changed`, when GitHub's pre-pass says it last
    /// changed) is read through the feed too when the store is not shown to hold it
    /// ([`Run::served`]); with no answer from GitHub it is read from the store and holds its
    /// cursor ([`Selection::unconfirmed`]).
    pub(super) fn select<'a>(
        &'a self,
        repo: &Repo,
        request: &FetchRequest,
        saved: &'a BTreeMap<String, super::cursor_state::EventCursor>,
        requests: u32,
        changed: Option<Changed>,
    ) -> Selection<'a> {
        let stream = stream_id(repo);
        let position = position(request, repo);
        let previous = saved
            .get(&stream)
            .filter(|state| request.cursors.get(&stream) == Some(&state.cursor));
        // The watermark `Window::reads` planned the lane queries from.
        let watermark = watermark(request, saved, repo);
        let from = watermark.unwrap_or(self.window.to) - OVERLAP;
        let end = watermark.map_or(self.window.to, |watermark| self.window.end(watermark));
        let served = changed
            .zip(watermark)
            .map(|(changed, watermark)| self.served(repo, changed, watermark, end));
        let end = served.and_then(Result::ok).unwrap_or(end);
        let silent = served.and_then(Result::err);
        let events: Vec<_> = self
            .batch
            .events(repo)
            .filter(|event| {
                event.at >= from
                    && event.at <= end
                    && event.belongs_to(repo, changed.is_some())
                    && !previous.is_some_and(|previous| previous.seen.contains_key(&event.key))
            })
            .collect();
        let unfinished = |position: &Position| {
            position.after.is_some()
                || position.past != 0
                || position.reading.is_some()
                || position.resume != position.stored
        };
        let named: BTreeSet<_> = events
            .iter()
            .filter_map(|event| event.reads_alone())
            .collect();
        let fallback = match (watermark, &position) {
            (None, _) => Some("no-cursor"),
            (Some(watermark), _) if !self.window.can_resume(watermark) => Some("before-the-lane"),
            (_, Some(position)) if position.rewound => Some("rewind"),
            (_, Some(position)) if unfinished(position) => Some("unfinished-read"),
            _ if silent.is_some() => silent,
            _ if events.iter().any(|event| event.missing_body()) => Some("delivery-without-body"),
            (Some(watermark), _)
                if named.len() > affordable(requests, self.window.recent(watermark)) =>
            {
                Some("too-many-objects")
            }
            _ => None,
        };
        Selection {
            position,
            previous,
            events,
            fallback,
            end,
            unconfirmed: matches!(changed, Some(Changed::Unknown)),
        }
    }

    /// How far the store is shown to hold `repo`, a public repository it serves, from
    /// `watermark` toward `end`, by when GitHub's pre-pass says it last changed; or why the run
    /// reads it through the REST feed instead. One GitHub shows no change of since the
    /// watermark is read to `end`, whatever the store holds: nothing can be missed. One whose
    /// newest change is by `end` is read to `end` when the store holds a delivery of it written
    /// at or after that change, as the change's own delivery is. One whose newest change is
    /// after `end` says nothing of the time before: it is read to the newest delivery the store
    /// holds of it, or its watermark when that is later, while that is within [`SILENCE`] of
    /// `end`. So a store that stops receiving it part way through a window leaves the rest of
    /// the window to the next run, which finds the store silent and reads the REST feed from
    /// there. Otherwise it is `store-silent`. One GitHub gave no answer of is read to `end`,
    /// since nothing can be told of it: its stream holds its cursor ([`Selection::unconfirmed`]).
    fn served(
        &self,
        repo: &Repo,
        changed: Changed,
        watermark: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, &'static str> {
        let heard = self.batch.newest(repo);
        match changed {
            // GitHub gives whole seconds, so a change dated the watermark's second may follow it.
            Changed::At(at) if at + TimeDelta::seconds(1) > watermark => {
                if at <= end {
                    heard
                        .filter(|heard| *heard >= at)
                        .map(|_| end)
                        .ok_or(STORE_SILENT)
                } else {
                    let held = heard.map_or(watermark, |heard| heard.max(watermark));
                    (held >= end - SILENCE)
                        .then(|| held.min(end))
                        .ok_or(STORE_SILENT)
                }
            }
            Changed::Unknown | Changed::Never | Changed::At(_) => Ok(end),
        }
    }
}

impl Selection<'_> {
    pub(super) const fn resumes_events(&self) -> bool {
        self.previous.is_some()
    }

    pub(super) fn checkpoint(
        &self,
        cursor: &str,
        to: DateTime<Utc>,
    ) -> super::cursor_state::EventCursor {
        let to = self.previous.map_or(to, |previous| previous.to.max(to));
        let keep = to - OVERLAP;
        let mut seen = BTreeMap::new();
        if let Some(previous) = self.previous {
            seen.extend(
                previous
                    .seen
                    .iter()
                    .filter(|(_, at)| **at >= keep)
                    .map(|(key, at)| (key.clone(), *at)),
            );
        }
        seen.extend(
            self.events
                .iter()
                .filter(|event| event.at >= keep)
                .map(|event| (event.key.clone(), event.at)),
        );
        super::cursor_state::EventCursor {
            cursor: cursor.to_owned(),
            to,
            seen,
        }
    }

    pub(super) fn cursor(&self, to: DateTime<Utc>, head: Option<String>) -> String {
        let time = self
            .position
            .as_ref()
            .map_or(to, |position| position.stored.max(to));
        let at = time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        head.or_else(|| {
            self.position
                .as_ref()
                .and_then(|position| position.head.clone())
        })
        .map_or_else(|| at.clone(), |head| format!("feed={at},head={head}@{at}"))
    }
}
