//! What the GitHub source reports beside its warnings, one JSON object a line on standard
//! error: each pending review request with its verdict (`{"event":"review-request", …}`), each
//! set of facts a run left unread under the eligibility rule (`{"event":"facts-unread", …}`),
//! each stream retired after a complete installation listing no longer contains it
//! (`{"event":"repository-retired", …}`), and the requests charged to each repository
//! (`{"event":"request-counts", …}`).
//! `scripts/eligibility-check` reads the structured eligibility lines, not warning text.

use std::borrow::Cow;

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

use super::pulls::Wait;
use super::{Collected, Out, Stop};

/// Why facts the eligibility rule needs were left unread, as a `facts-unread` line and the
/// warning beside it name it. The variants run in the order of their names, so a run warns of
/// them in that order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnreadReason {
    /// The run's GraphQL fact budget ran out.
    GraphqlBudget,
    /// A list the facts hold was cut short, or GitHub answered without a field the query
    /// asked for.
    IncompleteFacts,
    /// A repository comment scan lacked coverage and must be retried.
    CommentCoverage,
    /// The repository comment scan spent the available REST budget.
    CommentScanLimit,
    /// GitHub listed repositories without an id, which the run does not read.
    MissingRepositoryId,
    /// The head the run read is not the pull request's head.
    NoHeadFacts,
    /// A review is pending from the person, and the timeline read holds no event that asked
    /// for it.
    NoRequestEvent,
    /// The run's REST request budget ran out.
    RestBudget,
    /// GitHub's remaining REST rate limit is under the run's floor.
    RestRateLimit,
    /// GitHub refused a request to protect its rate limit.
    RestThrottled,
    /// GitHub's GraphQL API did not answer a fact query.
    UnansweredQuery,
    UnreadBranchRules,
    /// A base branch's ruleset holds a rule the source does not read, so no request on it can
    /// be judged ready.
    UnreadGate,
    /// GitHub refused an installation's repository listing, or gave no answer to the read of a
    /// repository `public_repositories` names.
    UnreadRepositoryListing,
    UnreadRequiredStatuses,
    /// The watch list cannot be read.
    UnreadWatchList,
    /// A repository `public_repositories` names is one GitHub does not show the token: it
    /// answers that it is private, or refuses it with `403` or `404`.
    UnreadableRepository,
}

impl UnreadReason {
    /// The name a warning spells it with, as JSON spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::IncompleteFacts => "incomplete-facts",
            Self::CommentCoverage => "comment-coverage",
            Self::CommentScanLimit => "comment-scan-limit",
            Self::UnreadBranchRules => "unread-branch-rules",
            Self::UnreadGate => "unread-gate",
            Self::UnreadRequiredStatuses => "unread-required-statuses",
            Self::NoHeadFacts => "no-head-facts",
            Self::NoRequestEvent => "no-request-event",
            Self::GraphqlBudget => "graphql-budget",
            Self::UnansweredQuery => "unanswered-query",
            Self::RestBudget => "rest-budget",
            Self::RestRateLimit => "rest-rate-limit",
            Self::RestThrottled => "rest-throttled",
            Self::UnreadRepositoryListing => "unread-repository-listing",
            Self::MissingRepositoryId => "missing-repository-id",
            Self::UnreadWatchList => "unread-watch-list",
            Self::UnreadableRepository => "unreadable-repository",
        }
    }

    /// Whether the next fetch reads the facts by itself, so fetching again is worth it: only a
    /// spent budget, of GraphQL fact queries or of REST requests, which the next run's budget
    /// goes on from. A rate limit (`RestRateLimit`, `RestThrottled`) waits on GitHub's reset, not
    /// on the next run.
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::GraphqlBudget | Self::RestBudget | Self::CommentCoverage | Self::CommentScanLimit
        )
    }
}

/// Facts a run left unread: of `count` items of `stream`, or of the source as a whole when
/// `stream` is `None`, `count` being `None` when the run cannot know how many items they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Unread {
    pub stream: Option<String>,
    pub reason: UnreadReason,
    pub count: Option<usize>,
    /// [`UnreadReason::retryable`], so a reader needs no list of reasons of its own.
    pub retryable: bool,
}

impl Unread {
    #[must_use]
    pub fn new(stream: Option<&str>, reason: UnreadReason, count: Option<usize>) -> Self {
        Self {
            stream: stream.map(str::to_owned),
            reason,
            count,
            retryable: reason.retryable(),
        }
    }

    /// The warning's own words for these facts, `GitHub facts unread: …; reason=<reason>`,
    /// with `detail` after.
    #[must_use]
    pub fn warning(&self, detail: &str) -> String {
        let stream = self
            .stream
            .as_deref()
            .map_or_else(String::new, |stream| format!("{stream}: "));
        let count = self.count.map_or_else(
            || "item count unknown".to_owned(),
            |count| format!("{count} item(s)"),
        );
        format!(
            "{stream}GitHub facts unread: {count}; reason={}{detail}",
            self.reason.name()
        )
    }
}

/// The warning's own words, with no detail: an error that leaves these facts unread carries
/// them as its context, so the fetch can log the line beside it.
impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.warning(""))
    }
}

/// Whom a pending review request asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestTo {
    Person,
    Team,
}

impl RequestTo {
    /// The name a log line spells it with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Team => "team",
        }
    }
}

/// What became of a pending review request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestVerdict {
    /// A record: a person asked the person by name.
    ByName,
    /// A record: a code-owner request on a change ready for the person's review.
    Ready,
    /// No record yet: the request may need the person later.
    Waiting,
    /// No record: the request never needs the person.
    NotEligible,
}

impl RequestVerdict {
    /// The name a log line spells it with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ByName => "by-name",
            Self::Ready => "ready",
            Self::Waiting => "waiting",
            Self::NotEligible => "not-eligible",
        }
    }
}

/// Why a pending review request got its verdict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Why {
    /// A person asked the person by name.
    ByName,
    /// The change is ready for the person's review.
    Ready,
    /// An agent or a bot asked the person by name.
    AgentRequest,
    /// The review is asked of a team.
    Team,
    /// The timeline read holds no event that asked the person.
    NoRequestEvent,
    /// Why the request waits, as [`Wait`] names it.
    #[serde(untagged)]
    Waiting(Wait),
    /// The request waits on ruleset gates the source does not read.
    #[serde(untagged)]
    UnreadGate(Gates),
}

impl Why {
    /// The name a log line spells it with.
    #[must_use]
    pub fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::ByName => "by-name",
            Self::Ready => "ready",
            Self::AgentRequest => "agent-request",
            Self::Team => "team",
            Self::NoRequestEvent => "no-request-event",
            Self::Waiting(why) => why.name(),
            Self::UnreadGate(gates) => return Cow::Owned(gates.name()),
        })
    }
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name())
    }
}

/// The ruleset rule types a request waits on that the source does not read, sorted: written
/// `unread-gate:<types>`, the types comma-joined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gates(pub Vec<String>);

impl Gates {
    fn name(&self) -> String {
        format!("unread-gate:{}", self.0.join(","))
    }
}

impl Serialize for Gates {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.name())
    }
}

impl<'de> Deserialize<'de> for Gates {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        name.strip_prefix("unread-gate:")
            .filter(|types| !types.is_empty())
            .map(|types| Self(types.split(',').map(str::to_owned).collect()))
            .ok_or_else(|| de::Error::custom(format!("{name} is not unread-gate:<types>")))
    }
}

/// What became of one pending review request, as the source logs it and `ctx eligible
/// --check` reads it back: the item (`github:<owner>/<repo>#<n>`), whom the review is asked
/// of, the verdict and its reason, and the required checks still pending. It never names a
/// person, a team, a title or any text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestLine {
    pub item: String,
    pub to: RequestTo,
    pub verdict: RequestVerdict,
    pub why: Why,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
}

/// Paid REST requests for one stream, partitioned by endpoint. Zero counts are omitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct RestCounts {
    #[serde(skip_serializing_if = "zero")]
    issue_feed: u32,
    #[serde(skip_serializing_if = "zero")]
    issue_comments: u32,
    #[serde(skip_serializing_if = "zero")]
    reviews: u32,
    #[serde(skip_serializing_if = "zero")]
    review_comments: u32,
    #[serde(skip_serializing_if = "zero")]
    repository_issue_comments: u32,
    #[serde(skip_serializing_if = "zero")]
    repository_review_comments: u32,
    #[serde(skip_serializing_if = "zero")]
    comment_parent: u32,
    #[serde(skip_serializing_if = "zero")]
    branch_rules: u32,
    #[serde(skip_serializing_if = "zero")]
    commit_status: u32,
    #[serde(skip_serializing_if = "zero")]
    commits: u32,
    #[serde(skip_serializing_if = "zero")]
    compare: u32,
    #[serde(skip_serializing_if = "zero")]
    other: u32,
    /// Issue searches, which find the configured person's items outside the repositories the
    /// source lists ([`super::outside`]).
    #[serde(skip_serializing_if = "zero")]
    search: u32,
    /// Pages of the configured person's public activity list ([`super::outside`]).
    #[serde(skip_serializing_if = "zero")]
    user_events: u32,
    /// Reads of a repository the person's items are in, which say whether it is public
    /// ([`super::outside`]). They are counted here, not by URL, since the client reads a
    /// repository with a call of its own, not a page.
    #[serde(skip_serializing_if = "zero")]
    repository: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // Serde passes the field by reference.
fn zero(count: &u32) -> bool {
    *count == 0
}

impl RestCounts {
    pub(super) fn total(self) -> u32 {
        [
            self.issue_feed,
            self.issue_comments,
            self.reviews,
            self.review_comments,
            self.repository_issue_comments,
            self.repository_review_comments,
            self.comment_parent,
            self.branch_rules,
            self.commit_status,
            self.commits,
            self.compare,
            self.other,
            self.search,
            self.user_events,
            self.repository,
        ]
        .into_iter()
        .sum()
    }

    /// Counts one read of a repository the person's items are in.
    pub(super) fn count_repository(&mut self) {
        self.repository += 1;
    }

    /// Pagination links can name the same repository by numeric ID rather than owner and name,
    /// and the person's activity list by the person's numeric ID (`user/<id>/events/public`).
    pub(super) fn charge(&mut self, url: &str) {
        let path = url
            .split_once("://")
            .and_then(|(_, authority)| authority.split_once('/'))
            .map_or("", |(_, path)| path);
        let route = path.split('?').next().unwrap_or_default();
        let mut segments = route.split('/');
        while let Some(segment) = segments.next() {
            let rest: Vec<&str> = segments.clone().collect();
            match (segment, rest.as_slice()) {
                ("search", ["issues"]) => {
                    self.search += 1;
                    return;
                }
                ("users" | "user", [_, "events", "public"]) => {
                    self.user_events += 1;
                    return;
                }
                ("repos" | "repositories", _) => break,
                _ => {}
            }
        }
        let mut parts = route.split('/');
        let count = loop {
            let skip = match parts.next() {
                Some("repos") => 2,
                Some("repositories") => 1,
                Some(_) => continue,
                None => break &mut self.other,
            };
            let mut route = parts.clone().skip(skip);
            let endpoint = (route.next(), route.next(), route.next());
            if route.next().is_some() {
                continue;
            }
            match endpoint {
                (Some("issues"), None, None) => break &mut self.issue_feed,
                (Some("issues"), Some(_), Some("comments")) => break &mut self.issue_comments,
                (Some("pulls"), Some(_), Some("reviews")) => break &mut self.reviews,
                (Some("pulls"), Some(_), Some("comments")) => break &mut self.review_comments,
                (Some("issues"), Some("comments"), None) => {
                    break &mut self.repository_issue_comments
                }
                (Some("pulls"), Some("comments"), None) => {
                    break &mut self.repository_review_comments
                }
                (Some("issues"), Some(number), None) if number.parse::<u64>().is_ok() => {
                    break &mut self.comment_parent;
                }
                (Some("rules"), Some("branches"), Some(_)) => break &mut self.branch_rules,
                (Some("commits"), Some(_), Some("status")) => break &mut self.commit_status,
                (Some("commits"), _, _) => break &mut self.commits,
                (Some("compare"), _, _) => break &mut self.compare,
                _ => {}
            }
        };
        *count += 1;
    }
}

impl std::ops::AddAssign for RestCounts {
    fn add_assign(&mut self, other: Self) {
        let Self {
            issue_feed,
            issue_comments,
            reviews,
            review_comments,
            repository_issue_comments,
            repository_review_comments,
            comment_parent,
            branch_rules,
            commit_status,
            commits,
            compare,
            other: others,
            search,
            user_events,
            repository,
        } = other;
        self.issue_feed += issue_feed;
        self.issue_comments += issue_comments;
        self.reviews += reviews;
        self.review_comments += review_comments;
        self.repository_issue_comments += repository_issue_comments;
        self.repository_review_comments += repository_review_comments;
        self.comment_parent += comment_parent;
        self.branch_rules += branch_rules;
        self.commit_status += commit_status;
        self.commits += commits;
        self.compare += compare;
        self.other += others;
        self.search += search;
        self.user_events += user_events;
        self.repository += repository;
    }
}

/// One line the source logs to standard error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum Event {
    FactsUnread(Unread),
    /// The record of a pending review request, which the source stores only when the request
    /// needs the person.
    ReviewRequest(RequestLine),
    /// A complete installation listing no longer includes the repository.
    RepositoryRetired {
        stream: String,
    },
    /// Attempts charged to the REST and GraphQL fact budgets for a repository.
    RequestCounts {
        stream: String,
        rest: RestCounts,
        #[serde(rename = "graphql-items")]
        graphql_items: u32,
        stopped: Option<&'static str>,
    },
    /// The run reads an installed repository, or a public one the event store serves, through
    /// the REST feed, and why the lane cannot serve it.
    RestFeed {
        stream: String,
        why: &'static str,
    },
    /// The run reads a public repository the event store serves from the store, and holds the
    /// cursor its stream was given, and why: the run cannot tell that the store still receives
    /// the repository. No REST feed is read, so this is no `rest-feed`.
    CursorHeld {
        stream: String,
        why: &'static str,
    },
    /// The comment scan hit a paid REST limit before certifying the window.
    CommentScanLimit {
        stream: String,
        requests: u32,
        scope: &'static str,
        #[serde(rename = "single-second")]
        single_second: bool,
        retryable: bool,
    },
    /// The same second could not be certified after more than three fetches.
    RepositoryCommentSecondHeld {
        stream: String,
        second: String,
        runs_held: u32,
    },
    /// Item reads could not certify coverage of an overloaded comment second.
    RepositoryCommentFallback {
        stream: String,
        second: String,
        count_at_least: usize,
        runs_held: u32,
    },
}

impl Event {
    /// The line, one JSON object. Should it ever fail to serialize, the line names the event
    /// alone, which a reader cannot take for a complete one.
    #[must_use]
    pub fn line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| format!(r#"{{"event":"{}"}}"#, self.name()))
    }

    const fn name(&self) -> &'static str {
        match self {
            Self::FactsUnread(_) => "facts-unread",
            Self::ReviewRequest(_) => "review-request",
            Self::RepositoryRetired { .. } => "repository-retired",
            Self::RequestCounts { .. } => "request-counts",
            Self::RestFeed { .. } => "rest-feed",
            Self::CursorHeld { .. } => "cursor-held",
            Self::RepositoryCommentFallback { .. } => "repository-comment-fallback",
            Self::RepositoryCommentSecondHeld { .. } => "repository-comment-second-held",
            Self::CommentScanLimit { .. } => "comment-scan-limit",
        }
    }
}

pub(super) fn log_comment_scan_limit(
    out: &mut Out<'_>,
    stream: &str,
    result: &anyhow::Result<Collected>,
) {
    if let Some(Stop::CommentScanLimit {
        repository,
        requests,
        single_second,
    }) = result.as_ref().ok().and_then(|read| read.stop)
    {
        (out.log)(Event::CommentScanLimit {
            stream: stream.to_owned(),
            requests,
            scope: if repository { "repository" } else { "run" },
            single_second,
            retryable: true,
        });
    }
}

pub(super) fn request_stop(
    result: &anyhow::Result<Collected>,
    blocked: Option<UnreadReason>,
    facts_held: bool,
) -> Option<&'static str> {
    let Ok(read) = result else {
        return Some("repository-error");
    };
    blocked.map(UnreadReason::name).or_else(|| {
        read.stop
            .map(Stop::count_reason)
            .or_else(|| (read.facts_left || facts_held).then_some("facts-unread"))
    })
}

pub(super) fn log_request_counts(
    out: &mut Out<'_>,
    stream: &str,
    (rest, graphql_items): (RestCounts, u32),
    stopped: Option<&'static str>,
) {
    (out.log)(Event::RequestCounts {
        stream: stream.to_owned(),
        rest,
        graphql_items,
        stopped,
    });
}
