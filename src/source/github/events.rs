//! What the GitHub source reports beside its warnings under the eligibility rule, one JSON
//! object a line on standard error: each set of facts a run left unread
//! (`{"event":"facts-unread", …}`). A reader such as `scripts/eligibility-check` decides by
//! these lines alone, never by a warning's words.

use serde::{Deserialize, Serialize};

use super::collect::Stop;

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
    /// GitHub refused an installation's repository listing.
    UnreadRepositoryListing,
    UnreadRequiredStatuses,
    /// The watch list cannot be read.
    UnreadWatchList,
}

impl UnreadReason {
    /// The name a warning spells it with, as JSON spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::IncompleteFacts => "incomplete-facts",
            Self::UnreadBranchRules => "unread-branch-rules",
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
        }
    }

    /// Whether the next fetch reads the facts by itself, so fetching again is worth it: only
    /// a spent fact budget, which the next run's budget goes on from.
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(self, Self::GraphqlBudget)
    }
}

impl From<Stop> for UnreadReason {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Budget | Stop::Truncated => Self::RestBudget,
            Stop::RateLimit => Self::RestRateLimit,
            Stop::Throttled => Self::RestThrottled,
        }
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

/// One line the source logs to standard error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum Event {
    FactsUnread(Unread),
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
        }
    }
}
