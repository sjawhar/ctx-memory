//! Pull-request facts read through GraphQL, and which review requests need the person.
//!
//! The REST feed says who wrote each issue and pull request, but not who is asked to review a
//! pull request, why, or whether it is ready for that review. Two batched GraphQL queries ask
//! for those facts: one for every item the run read ([`items_query`]), and one for the head of
//! each pull request that waits on the person alone as code owner ([`heads_query`]).
//!
//! A request is decided by what the change needs, never by who wrote it ([`kind`]): a person's
//! explicit request needs the person at once; a code-owner request needs the person once the
//! change is ready — not a draft, every required check passed, approved on its head by someone
//! else, no changes requested, and no other code owner's review pending. A request to a team is
//! not a request to the person.
//!
//! GraphQL spells a bot's login without the `[bot]` that REST gives it; every login here is
//! spelled as REST spells it, so one test of a login serves both.
//!
//! Required commit statuses that cannot be read leave the request waiting, and so does a
//! ruleset rule the source does not read ([`BranchRules::unseen_gates`]).

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use anyhow::{bail, Context as _, Result};

use crate::api::github::Repo;
pub(super) use crate::eligibility::raw::ClassicProtection;
use crate::eligibility::raw::PendingRequestRaw;
use crate::eligibility::People;

use super::events::UnreadReason;
use super::states::{AccountKind, CheckState, MergeState, ReviewDecision, ReviewState};

/// How many items one query asks about.
pub(super) const ITEMS_PER_QUERY: usize = 10;

/// What each item query asks of an issue or a pull request.
const ITEM_FIELDS: &str = "__typename \
    ... on Issue { number state title url assignees(first: 20) { pageInfo { hasNextPage hasPreviousPage } nodes { login } } \
      timelineItems(itemTypes: [ASSIGNED_EVENT], last: 100) { pageInfo { hasNextPage hasPreviousPage } nodes { __typename ... on AssignedEvent { \
        createdAt actor { __typename login } assignee { __typename ... on User { login } } } } } } \
    ... on PullRequest { number state isDraft title url headRefOid baseRefName reviewDecision \
      author { __typename login } \
      baseRef { branchProtectionRule { requiresCodeOwnerReviews requiredStatusCheckContexts } } \
      assignees(first: 20) { pageInfo { hasNextPage hasPreviousPage } nodes { login } } \
      reviewRequests(first: 100) { pageInfo { hasNextPage hasPreviousPage } nodes { asCodeOwner requestedReviewer { __typename \
        ... on User { login } ... on Team { slug } ... on Bot { login } } } } \
      timelineItems(itemTypes: [REVIEW_REQUESTED_EVENT, ASSIGNED_EVENT], last: 100) { pageInfo { hasNextPage hasPreviousPage } nodes { __typename \
        ... on ReviewRequestedEvent { createdAt actor { __typename login } \
          requestedReviewer { __typename ... on User { login } ... on Team { slug } } } \
        ... on AssignedEvent { createdAt actor { __typename login } assignee { __typename ... on User { login } } } } } }";

const CHECK_FIELDS: &str = "pageInfo { hasNextPage hasPreviousPage endCursor } nodes { __typename \
    ... on CheckRun { name status conclusion completedAt isRequired(pullRequestNumber: $i0) } \
    ... on StatusContext { context state createdAt isRequired(pullRequestNumber: $i0) } }";

/// A login as REST spells it, and GitHub's kind of account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Login {
    pub(super) login: String,
    pub(super) kind: AccountKind,
}

/// Who a review is asked of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Reviewer {
    User(String),
    Team(String),
    Bot(String),
    /// GitHub returned no reviewer identity.
    Hidden,
}

impl Reviewer {
    /// Whether the review is asked of the user `person`.
    pub(super) fn is_user(&self, person: &str) -> bool {
        matches!(self, Self::User(login) if login.eq_ignore_ascii_case(person))
    }
}

/// A review request still pending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingRequest {
    pub(super) reviewer: Reviewer,
    pub(super) as_code_owner: bool,
}

impl PendingRequest {
    pub(super) fn raw(&self) -> PendingRequestRaw {
        let (reviewer, team) = match &self.reviewer {
            Reviewer::User(login) | Reviewer::Bot(login) => (Some(login.clone()), Some(false)),
            Reviewer::Team(slug) => (Some(slug.clone()), Some(true)),
            Reviewer::Hidden => (None, None),
        };
        PendingRequestRaw {
            reviewer,
            team,
            as_code_owner: self.as_code_owner,
        }
    }
}

/// When a review was asked, by whom, of whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RequestEvent {
    pub(super) at: DateTime<Utc>,
    pub(super) actor: Option<Login>,
    pub(super) reviewer: Reviewer,
}

/// When an item was assigned, by whom, to whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AssignEvent {
    pub(super) at: DateTime<Utc>,
    pub(super) actor: Option<Login>,
    pub(super) assignee: String,
}

/// What GitHub says of one issue or pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ItemFacts {
    pub(super) number: u64,
    pub(super) is_pull: bool,
    /// Whether GitHub calls it `OPEN`, not closed or merged.
    pub(super) open: bool,
    pub(super) draft: bool,
    pub(super) title: String,
    pub(super) url: String,
    pub(super) head: Option<String>,
    pub(super) base: Option<String>,
    pub(super) rules: Option<BranchRules>,
    pub(super) classic_protection: ClassicProtection,
    pub(super) completeness: Completeness,
    pub(super) read_head: Option<HeadFacts>,
    pub(super) review_decision: Option<ReviewDecision>,
    pub(super) author: Option<Login>,
    pub(super) assignees: Vec<String>,
    pub(super) requests: Vec<PendingRequest>,
    pub(super) request_events: Vec<RequestEvent>,
    pub(super) assign_events: Vec<AssignEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Completeness {
    Complete,
    Incomplete(Wait),
    /// The facts are read but for a list longer than the one page its read asks for, `Wait`
    /// saying which read: the item query's timeline, assignees or review requests
    /// ([`Wait::IncompleteFacts`]), or the branch's rules ([`Wait::BranchRules`]). Every later
    /// read asks for the same page, so no read of the item reads more of it.
    Cut(Wait),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BranchRules {
    pub(super) code_owner: bool,
    pub(super) contexts: Vec<String>,
    /// How many approving reviews the branch's rulesets require, the largest of them, or
    /// `None` when a `pull_request` rule does not say. Classic protection never sets it: GitHub
    /// answers a review decision for a branch that has it.
    pub(super) required_approvals: Option<u32>,
    /// Whether a `pull_request` rule requires reviews the source does not judge: approvals
    /// from listed reviewers (`required_reviewers` with `minimum_approvals` above 0), or
    /// resolved review threads (`required_review_thread_resolution`).
    pub(super) unjudged_reviews: bool,
    /// Whether the branch's rulesets hold a rule that can keep the merge state `BLOCKED` for
    /// a reason that is neither a review nor a check: `update`, `required_signatures` or
    /// `merge_queue`. While one does, `BLOCKED` says nothing about the code-owner review.
    pub(super) merge_blockers: bool,
    /// The ruleset rule types the source does not read that may block the merge until a result
    /// exists (`workflows`, `code_scanning`, `required_deployments`, or a type this build does
    /// not know). While any is set, no head fact can make the request ready: it waits with
    /// `unread-gate:<types>`.
    pub(super) unseen_gates: BTreeSet<String>,
}

/// A reviewer's latest opinion of a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HeadReview {
    pub(super) author: Login,
    pub(super) state: ReviewState,
    pub(super) commit: Option<String>,
    pub(super) at: Option<DateTime<Utc>>,
}

/// A check run or legacy commit status GitHub requires for this pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RequiredCheck {
    pub(super) name: String,
    pub(super) state: CheckState,
    pub(super) completed: Option<DateTime<Utc>>,
}

/// What GitHub says of a pull request's head: its reviews and its required checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HeadFacts {
    pub(super) head: String,
    pub(super) reviews: Vec<HeadReview>,
    pub(super) required: Vec<RequiredCheck>,
    pub(super) complete: bool,
    /// GitHub's `mergeStateStatus`. Computing it costs GitHub a trial merge, so only head
    /// reads for requests that could be ready ask for it ([`heads_query`]).
    pub(super) merge_state: Option<MergeState>,
    /// GitHub reports no check and no status on the head (`statusCheckRollup` null or with no
    /// context), and every other fact of the head is read: the head has no required check
    /// when the branch's rules, read in full, name none.
    pub(super) no_checks: bool,
    /// The list of latest reviews is longer than the one page the head query asks for, which
    /// every later head read asks for again, and is the head's one gap: its checks are read in
    /// full and its merge state is one the source judges. A head with no check is not cut.
    pub(super) cut: bool,
    pub(super) unread: Option<Wait>,
    /// How many later pages of the head's check contexts the read got; the first page comes
    /// with the head.
    pub(super) context_pages: usize,
}

/// Why a pending review request does not need the person yet; a log line names it as
/// [`Wait::name`] spells it, and JSON the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Wait {
    /// The item is closed or merged.
    Closed,
    Draft,
    /// The pull request's review decision is `APPROVED` already.
    Approved,
    /// Another code owner's review is pending too.
    OtherCodeOwner,
    HiddenCodeOwnerReviewer,
    /// The run has no facts of the pull request's current head.
    NoHeadFacts,
    /// The branch's ruleset holds a rule the source does not read; the request line names the
    /// rule types (`unread-gate:<types>`).
    UnreadGate,
    /// A required check has not passed.
    Checks,
    RequiredCheckPending,
    /// No one else approved the current head.
    UnreviewedHead,
    /// Someone else requested changes.
    ChangesRequested,
    /// The change conflicts with its base branch, so no review merges it.
    MergeConflict,
    /// The base moved on and the branch requires the change to take it first.
    BehindBase,
    #[serde(rename = "unread-branch-rules")]
    BranchRules,
    #[serde(rename = "no-code-owner-rule")]
    CodeOwnerNotRequired,
    IncompleteFacts,
    CommentCoverage,
    CommentScanLimit,
    #[serde(rename = "unread-required-statuses")]
    RequiredStatuses,
    GraphqlBudget,
    RestBudget,
    RestRateLimit,
    RestThrottled,
}

impl Wait {
    /// The name a log line spells it with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Draft => "draft",
            Self::Approved => "approved",
            Self::OtherCodeOwner => "other-code-owner",
            Self::HiddenCodeOwnerReviewer => "hidden-code-owner-reviewer",
            Self::NoHeadFacts => "no-head-facts",
            Self::UnreadGate => "unread-gate",
            Self::Checks => "checks",
            Self::RequiredCheckPending => "required-check-pending",
            Self::UnreviewedHead => "unreviewed-head",
            Self::ChangesRequested => "changes-requested",
            Self::MergeConflict => "merge-conflict",
            Self::BehindBase => "behind-base",
            Self::BranchRules => "unread-branch-rules",
            Self::CodeOwnerNotRequired => "no-code-owner-rule",
            Self::IncompleteFacts => "incomplete-facts",
            Self::CommentCoverage => "comment-coverage",
            Self::CommentScanLimit => "comment-scan-limit",
            Self::RequiredStatuses => "unread-required-statuses",
            Self::GraphqlBudget => "graphql-budget",
            Self::RestBudget => "rest-budget",
            Self::RestRateLimit => "rest-rate-limit",
            Self::RestThrottled => "rest-throttled",
        }
    }

    /// The facts left unread, when the request waits because the run did not read them rather
    /// than on the change itself.
    pub(super) const fn unread(self) -> Option<UnreadReason> {
        match self {
            Self::IncompleteFacts => Some(UnreadReason::IncompleteFacts),
            Self::CommentCoverage => Some(UnreadReason::CommentCoverage),
            Self::CommentScanLimit => Some(UnreadReason::CommentScanLimit),
            Self::BranchRules => Some(UnreadReason::UnreadBranchRules),
            Self::RequiredStatuses => Some(UnreadReason::UnreadRequiredStatuses),
            Self::NoHeadFacts => Some(UnreadReason::NoHeadFacts),
            Self::GraphqlBudget => Some(UnreadReason::GraphqlBudget),
            Self::RestBudget => Some(UnreadReason::RestBudget),
            Self::RestRateLimit => Some(UnreadReason::RestRateLimit),
            Self::RestThrottled => Some(UnreadReason::RestThrottled),
            // An unread gate is counted once for its repository and base branch, not for each
            // request that waits on it.
            Self::Closed
            | Self::Draft
            | Self::Approved
            | Self::OtherCodeOwner
            | Self::HiddenCodeOwnerReviewer
            | Self::Checks
            | Self::RequiredCheckPending
            | Self::UnreviewedHead
            | Self::ChangesRequested
            | Self::MergeConflict
            | Self::BehindBase
            | Self::UnreadGate
            | Self::CodeOwnerNotRequired => None,
        }
    }
}

/// Whether the person's pending review request needs the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A person asked the person by name.
    ByName(RequestEvent),
    /// A code-owner request on a change ready for the person's review, since `at`.
    Ready {
        event: RequestEvent,
        approvers: Vec<String>,
        at: DateTime<Utc>,
    },
    /// A request that does not need the person yet — on a closed item, or a code-owner request
    /// on a change not ready — and the first reason why.
    Waiting {
        event: RequestEvent,
        why: Wait,
    },
    /// A request by name that an agent or a bot made, which never needs the person.
    NotEligible(RequestEvent),
    /// A review is pending from the person, and the timeline the query reads holds no event
    /// that asked for it.
    NoRequestEvent,
    UnreadFacts,
    /// No review is pending from the person.
    None,
}

/// The query for the facts of `numbers` in `repo`, each under its alias `i<k>`.
pub(super) fn items_query(repo: &Repo, numbers: &[u64]) -> Value {
    aliased_query(repo, numbers, |index| {
        format!("i{index}: issueOrPullRequest(number: $i{index}) {{ {ITEM_FIELDS} }}")
    })
}

/// The heads of pull requests whose readiness needs a head read: the merge state, reviewers'
/// latest opinions, and the head commit's check runs with whether each is required. GitHub
/// works out a merge to answer `mergeStateStatus`, so the item query does not ask for it.
pub(super) fn heads_query(repo: &Repo, numbers: &[u64]) -> Value {
    aliased_query(repo, numbers, |index| {
        format!(
            "i{index}: pullRequest(number: $i{index}) {{ headRefOid mergeStateStatus \
             latestOpinionatedReviews(first: 100) {{ pageInfo {{ hasNextPage hasPreviousPage }} nodes {{ state submittedAt author {{ __typename login }} commit {{ oid }} }} }} \
             commits(last: 1) {{ nodes {{ commit {{ oid statusCheckRollup {{ contexts(first: 100) {{ {} }} }} }} }} }} }}",
            CHECK_FIELDS.replace("$i0", &format!("$i{index}"))
        )
    })
}

pub(super) fn contexts_query(repo: &Repo, number: u64, after: &str) -> Value {
    json!({
        "query": format!("query($o: String!, $n: String!, $i0: Int!, $after: String!) {{ \
            repository(owner: $o, name: $n) {{ i0: pullRequest(number: $i0) {{ headRefOid \
            commits(last: 1) {{ nodes {{ commit {{ oid statusCheckRollup {{ \
            contexts(first: 100, after: $after) {{ {CHECK_FIELDS} }} }} }} }} }} }} }} }}"),
        "variables": {"o": repo.owner, "n": repo.name, "i0": number, "after": after},
    })
}

pub(super) const CONTEXTS_PATH: &str = "/commits/nodes/0/commit/statusCheckRollup/contexts";

pub(super) fn append_contexts(node: &mut Value, answer: &Value) -> Result<()> {
    let page = aliased_nodes(answer, &[0])?
        .into_iter()
        .next()
        .flatten()
        .context("no context page")?;
    if page.get("headRefOid") != node.get("headRefOid")
        || page.pointer("/commits/nodes/0/commit/oid") != node.get("headRefOid")
    {
        bail!("the pull request head changed while reading its checks");
    }
    let next = page
        .pointer(CONTEXTS_PATH)
        .context("no context connection")?;
    let contexts = node
        .pointer_mut(CONTEXTS_PATH)
        .context("no original context connection")?;
    let added = next
        .get("nodes")
        .and_then(Value::as_array)
        .context("no context nodes")?;
    contexts
        .get_mut("nodes")
        .and_then(Value::as_array_mut)
        .context("no original context nodes")?
        .extend(added.iter().cloned());
    for field in ["hasNextPage", "endCursor"] {
        *contexts
            .pointer_mut(&format!("/pageInfo/{field}"))
            .with_context(|| format!("no {field}"))? = next
            .pointer(&format!("/pageInfo/{field}"))
            .with_context(|| format!("no next {field}"))?
            .clone();
    }
    Ok(())
}

fn aliased_query(repo: &Repo, numbers: &[u64], field: impl Fn(usize) -> String) -> Value {
    let mut parameters = vec!["$o: String!".to_owned(), "$n: String!".to_owned()];
    let mut fields = Vec::with_capacity(numbers.len());
    let mut variables = Map::new();
    variables.insert("o".to_owned(), Value::String(repo.owner.clone()));
    variables.insert("n".to_owned(), Value::String(repo.name.clone()));
    for (index, number) in numbers.iter().enumerate() {
        parameters.push(format!("$i{index}: Int!"));
        fields.push(field(index));
        variables.insert(format!("i{index}"), json!(number));
    }
    let query = format!(
        "query({}) {{ repository(owner: $o, name: $n) {{ {} }} }}",
        parameters.join(", "),
        fields.join(" ")
    );
    json!({ "query": query, "variables": variables })
}

/// The facts of each of `numbers`, in their order: `None` for one GitHub does not have.
///
/// # Errors
///
/// Returns an error when GitHub answered an error other than an item it cannot find, or an
/// item it answered lacks a field the query asked for.
pub(super) fn parse_items(answer: &Value, numbers: &[u64]) -> Result<Vec<Option<ItemFacts>>> {
    aliased_nodes(answer, numbers)?
        .into_iter()
        .zip(numbers)
        .enumerate()
        .map(|(index, (node, number))| {
            node.map(|node| -> Result<ItemFacts> {
                let mut item =
                    item_facts(node).with_context(|| format!("reading item {number}"))?;
                if item.is_pull
                    && answer
                        .get("errors")
                        .and_then(Value::as_array)
                        .is_some_and(|errors| {
                            let alias = format!("i{index}");
                            errors.iter().any(|error| {
                                classic_permission_error(error) == Some(alias.as_str())
                            })
                        })
                {
                    item.classic_protection = ClassicProtection::Unreadable;
                    item.rules = None;
                }
                Ok(item)
            })
            .transpose()
        })
        .collect()
}

/// The facts of each of the pull requests `numbers`' heads, in their order.
///
/// # Errors
///
/// As [`parse_items`].
pub(super) fn parse_heads(answer: &Value, numbers: &[u64]) -> Result<Vec<Option<HeadFacts>>> {
    aliased_nodes(answer, numbers)?
        .into_iter()
        .zip(numbers)
        .map(|(node, number)| {
            node.map(|node| {
                head_facts(node).with_context(|| format!("reading the head of {number}"))
            })
            .transpose()
        })
        .collect()
}

/// Each alias's node, `None` where the answer holds none. `NOT_FOUND` permits a missing item;
/// a permission error on the optional classic rule permits a readable REST ruleset fallback.
/// Other errors leave the whole answer unread.
fn aliased_nodes<'a>(answer: &'a Value, numbers: &[u64]) -> Result<Vec<Option<&'a Value>>> {
    if let Some(errors) = answer
        .get("errors")
        .and_then(Value::as_array)
        .filter(|errors| !errors.is_empty())
    {
        if !errors.iter().all(|error| {
            error.get("type").and_then(Value::as_str) == Some("NOT_FOUND")
                || classic_permission_error(error).is_some()
        }) {
            let text: String = Value::Array(errors.clone())
                .to_string()
                .chars()
                .take(300)
                .collect();
            bail!("GitHub answered with errors: {text}");
        }
    }
    let repository = answer
        .get("data")
        .filter(|data| !data.is_null())
        .context("the answer carries no data")?
        .get("repository");
    Ok((0..numbers.len())
        .map(|index| {
            repository
                .and_then(|repository| repository.get(format!("i{index}")))
                .filter(|node| node.is_object())
        })
        .collect())
}

fn classic_permission_error(error: &Value) -> Option<&str> {
    if error.get("type").and_then(Value::as_str) != Some("FORBIDDEN") {
        return None;
    }
    let path = error.get("path")?.as_array()?;
    let [repository, alias, base, rule] = path.as_slice() else {
        return None;
    };
    if repository.as_str() == Some("repository")
        && base.as_str() == Some("baseRef")
        && rule.as_str() == Some("branchProtectionRule")
    {
        alias.as_str()
    } else {
        None
    }
}

fn item_facts(node: &Value) -> Result<ItemFacts> {
    let is_pull = text(node, "__typename")? == "PullRequest";
    let number = node
        .get("number")
        .and_then(Value::as_u64)
        .context("no number")?;
    let mut request_events = Vec::new();
    let mut assign_events = Vec::new();
    for event in nodes(node, "timelineItems") {
        let at = time(event, "createdAt")?;
        let actor = event.get("actor").and_then(login);
        if let Some(assignee) = event.get("assignee") {
            if let Some(assignee) = assignee.get("login").and_then(Value::as_str) {
                assign_events.push(AssignEvent {
                    at,
                    actor,
                    assignee: assignee.to_owned(),
                });
            }
        } else if let Some(reviewer) = event.get("requestedReviewer").and_then(reviewer) {
            request_events.push(RequestEvent {
                at,
                actor,
                reviewer,
            });
        }
    }
    let rules = classic_rules(node)?;
    let classic_protection = if !is_pull {
        ClassicProtection::NotApplicable
    } else if rules.is_some() {
        ClassicProtection::Present
    } else if node.get("baseRef").is_some_and(Value::is_null)
        || node
            .pointer("/baseRef/branchProtectionRule")
            .is_some_and(Value::is_null)
    {
        ClassicProtection::Absent
    } else {
        ClassicProtection::Unreadable
    };
    Ok(ItemFacts {
        number,
        is_pull,
        open: text(node, "state")? == "OPEN",
        draft: if is_pull {
            node.get("isDraft")
                .and_then(Value::as_bool)
                .context("no isDraft")?
        } else {
            false
        },
        title: text(node, "title")?.to_owned(),
        url: text(node, "url")?.to_owned(),
        head: optional_text(node, "headRefOid"),
        base: optional_text(node, "baseRefName"),
        rules,
        classic_protection,
        completeness: completeness(node, is_pull),
        read_head: None,
        review_decision: optional_text(node, "reviewDecision")
            .map(|decision| ReviewDecision::parse(&decision)),
        author: node.get("author").and_then(login),
        assignees: nodes(node, "assignees")
            .filter_map(|assignee| assignee.get("login").and_then(Value::as_str))
            .map(str::to_owned)
            .collect(),
        requests: nodes(node, "reviewRequests")
            .map(|request| -> Result<PendingRequest> {
                let requested = request
                    .get("requestedReviewer")
                    .context("no requestedReviewer")?;
                Ok(PendingRequest {
                    reviewer: if requested.is_null() {
                        Reviewer::Hidden
                    } else {
                        reviewer(requested).context("unknown requestedReviewer")?
                    },
                    as_code_owner: request
                        .get("asCodeOwner")
                        .and_then(Value::as_bool)
                        .context("no asCodeOwner")?,
                })
            })
            .collect::<Result<_>>()?,
        request_events,
        assign_events,
    })
}

fn classic_rules(node: &Value) -> Result<Option<BranchRules>> {
    node.pointer("/baseRef/branchProtectionRule")
        .filter(|rule| !rule.is_null())
        .map(|rule| -> Result<BranchRules> {
            Ok(BranchRules {
                code_owner: rule
                    .get("requiresCodeOwnerReviews")
                    .and_then(Value::as_bool)
                    .context("no requiresCodeOwnerReviews")?,
                contexts: rule
                    .get("requiredStatusCheckContexts")
                    .and_then(Value::as_array)
                    .context("no requiredStatusCheckContexts")?
                    .iter()
                    .map(|context| {
                        context
                            .as_str()
                            .map(str::to_owned)
                            .context("invalid required status context")
                    })
                    .collect::<Result<_>>()?,
                required_approvals: None,
                unjudged_reviews: false,
                merge_blockers: false,
                unseen_gates: BTreeSet::new(),
            })
        })
        .transpose()
}

fn head_facts(node: &Value) -> Result<HeadFacts> {
    let reviews: Vec<HeadReview> = nodes(node, "latestOpinionatedReviews")
        .filter_map(|review| {
            Some(HeadReview {
                author: review.get("author").and_then(login)?,
                state: ReviewState::parse(review.get("state").and_then(Value::as_str)?),
                commit: review
                    .pointer("/commit/oid")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                at: time(review, "submittedAt").ok(),
            })
        })
        .collect();
    let commit = nodes(node, "commits")
        .last()
        .and_then(|node| node.get("commit"));
    let rollup = commit.and_then(|commit| commit.get("statusCheckRollup"));
    let contexts: Vec<&Value> = rollup
        .into_iter()
        .flat_map(|rollup| nodes(rollup, "contexts"))
        .collect();
    let required: Vec<RequiredCheck> = contexts
        .iter()
        .filter(|context| context.get("isRequired").and_then(Value::as_bool) == Some(true))
        .filter_map(|context| required_check(context))
        .collect();
    let reviews_page = page(node, "latestOpinionatedReviews");
    let reviews_read = reviews_page.is_some()
        && reviews.len() == nodes(node, "latestOpinionatedReviews").count()
        && reviews.iter().all(|review| review.at.is_some());
    let on_head = commit.and_then(|commit| commit.get("oid")) == node.get("headRefOid");
    let no_checks = reviews_read
        && on_head
        && contexts.is_empty()
        && rollup.is_some_and(|rollup| rollup.is_null() || complete(rollup, "contexts"));
    let complete = reviews_read
        && required.len()
            == contexts
                .iter()
                .filter(|context| context.get("isRequired").and_then(Value::as_bool) == Some(true))
                .count()
        && required
            .iter()
            .all(|check| check.completed.is_some() || !check.state.completed())
        && on_head
        && rollup.is_some_and(|rollup| complete(rollup, "contexts"))
        && !contexts.is_empty()
        && contexts.iter().all(|context| {
            matches!(
                context.get("__typename").and_then(Value::as_str),
                Some("CheckRun" | "StatusContext")
            ) && context.get("isRequired").is_some_and(Value::is_boolean)
        });
    let merge_state =
        optional_text(node, "mergeStateStatus").map(|state| MergeState::parse(&state));
    let whole = reviews_page == Some(true);
    Ok(HeadFacts {
        head: text(node, "headRefOid")?.to_owned(),
        reviews,
        required,
        complete: complete && whole,
        cut: !whole
            && complete
            && !matches!(
                merge_state,
                None | Some(MergeState::NotComputed | MergeState::Other)
            ),
        merge_state,
        no_checks: no_checks && whole,
        unread: None,
        context_pages: 0,
    })
}

fn required_check(context: &Value) -> Option<RequiredCheck> {
    match context.get("__typename").and_then(Value::as_str)? {
        "CheckRun" => Some(RequiredCheck {
            name: context.get("name")?.as_str()?.to_owned(),
            state: CheckState::from_check_run(
                context.get("status")?.as_str()?,
                context.get("conclusion").and_then(Value::as_str),
            ),
            completed: time(context, "completedAt").ok(),
        }),
        "StatusContext" => Some(RequiredCheck {
            name: context.get("context")?.as_str()?.to_owned(),
            state: CheckState::from_status_context(context.get("state")?.as_str()?)?,
            completed: time(context, "createdAt").ok(),
        }),
        _ => None,
    }
}

/// A GraphQL actor or author as REST spells it: a bot's login ends in `[bot]`.
fn login(actor: &Value) -> Option<Login> {
    let name = actor.get("login").and_then(Value::as_str)?;
    let kind = AccountKind::parse(actor.get("__typename").and_then(Value::as_str)?);
    let login = if kind == AccountKind::Bot && !name.to_ascii_lowercase().ends_with("[bot]") {
        format!("{name}[bot]")
    } else {
        name.to_owned()
    };
    Some(Login { login, kind })
}

fn reviewer(node: &Value) -> Option<Reviewer> {
    let name = |field: &str| node.get(field).and_then(Value::as_str).map(str::to_owned);
    match node.get("__typename").and_then(Value::as_str)? {
        "User" => name("login").map(Reviewer::User),
        "Team" => name("slug").map(Reviewer::Team),
        "Bot" => login(node).map(|bot| Reviewer::Bot(bot.login)),
        _ => None,
    }
}

fn nodes<'a>(node: &'a Value, connection: &str) -> impl Iterator<Item = &'a Value> {
    node.get(connection)
        .and_then(|found| found.get("nodes"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|found| !found.is_null())
}

/// Whether the item query read every field of `node`'s item ([`Completeness`]): a list that is
/// one page of a longer one cuts it, and a list or field GitHub left out or null leaves it
/// incomplete.
fn completeness(node: &Value, is_pull: bool) -> Completeness {
    let lists: &[&str] = if is_pull {
        &["timelineItems", "assignees", "reviewRequests"]
    } else {
        &["timelineItems", "assignees"]
    };
    let read = lists.iter().all(|list| page(node, list).is_some())
        && (!is_pull
            || (node.get("reviewDecision").is_some()
                && node.get("baseRefName").is_some_and(Value::is_string)));
    if !read {
        Completeness::Incomplete(Wait::IncompleteFacts)
    } else if lists.iter().all(|list| page(node, list) == Some(true)) {
        Completeness::Complete
    } else {
        Completeness::Cut(Wait::IncompleteFacts)
    }
}

/// Whether `connection` of `node` is one page that holds the whole list (`Some(true)`) or one
/// page of a longer list (`Some(false)`); `None` when GitHub answered it null, without it, or
/// with a node or a page field missing.
fn page(node: &Value, connection: &str) -> Option<bool> {
    let connection = node.get(connection)?;
    if !connection
        .get("nodes")?
        .as_array()?
        .iter()
        .all(Value::is_object)
    {
        return None;
    }
    let more = |field: &str| {
        connection
            .pointer(&format!("/pageInfo/{field}"))
            .and_then(Value::as_bool)
    };
    let (next, previous) = (more("hasNextPage")?, more("hasPreviousPage")?);
    Some(!next && !previous)
}

fn complete(node: &Value, connection: &str) -> bool {
    page(node, connection) == Some(true)
}

fn text<'a>(node: &'a Value, field: &str) -> Result<&'a str> {
    node.get(field)
        .and_then(Value::as_str)
        .with_context(|| format!("no {field}"))
}

fn optional_text(node: &Value, field: &str) -> Option<String> {
    node.get(field).and_then(Value::as_str).map(str::to_owned)
}

fn time(node: &Value, field: &str) -> Result<DateTime<Utc>> {
    let raw = text(node, field)?;
    Ok(DateTime::parse_from_rfc3339(raw)
        .with_context(|| format!("parsing {field} {raw}"))?
        .with_timezone(&Utc))
}

/// The person's pending code-owner request, alone among the pending code-owner requests.
fn only_owner_request(item: &ItemFacts, person: &str) -> bool {
    let owners: Vec<&PendingRequest> = item
        .requests
        .iter()
        .filter(|request| request.as_code_owner)
        .collect();
    owners
        .iter()
        .any(|request| request.reviewer.is_user(person))
        && owners
            .iter()
            .all(|request| request.reviewer.is_user(person))
}

/// What the source makes of a pull request's review state.
enum Review {
    /// GitHub's own `reviewDecision`, or the state its other facts give when GitHub gives none.
    State(ReviewDecision),
    /// No review can merge the change, for the reason named.
    Waiting(Wait),
    /// Nothing the source read says what the review state is.
    Unknown,
}

/// The review state of `item` for `person`, with the facts of its head when the run has them.
///
/// GitHub answers `reviewDecision: null` for a pull request whose base branch has no classic
/// protection while its rulesets require no approving review, even when a ruleset requires
/// code-owner review; with a required count it answers a review decision. So where classic
/// protection was read and is absent, every `pull_request` rule says it requires no approving
/// review and no review the source does not judge, no rule of the branch can keep a merge
/// blocked for another reason ([`BranchRules::merge_blockers`]), the ruleset requires
/// code-owner review and the person's code-owner request is the only one pending, the state
/// is derived from the head's `mergeStateStatus`:
///
/// - GitHub would merge it now (`CLEAN`, `HAS_HOOKS` or `UNSTABLE`): the rule is met, as when
///   another owner of the path approved or the owned file left the diff, though the person's
///   request stays pending, so the person is not needed.
/// - `BLOCKED`: the person's review is required, unless a reviewer asked for changes.
/// - Any other merge state, or a head read that gave none, leaves the state unknown.
///
/// Until the head is read the state is `REVIEW_REQUIRED`, so [`needs_head`] picks the item
/// and the run reads its head, which costs GitHub the trial merge for that item alone.
fn review_state(item: &ItemFacts, head: Option<&HeadFacts>, person: &str) -> Review {
    let head = head.filter(|head| item.head.as_deref() == Some(head.head.as_str()));
    if head.is_some_and(|head| head.merge_state == Some(MergeState::Conflicting)) {
        return Review::Waiting(Wait::MergeConflict);
    }
    if let Some(decision) = &item.review_decision {
        return Review::State(decision.clone());
    }
    if item.classic_protection != ClassicProtection::Absent {
        return Review::Unknown;
    }
    let Some(rules) = &item.rules else {
        return Review::Unknown;
    };
    if rules.required_approvals != Some(0)
        || rules.unjudged_reviews
        || rules.merge_blockers
        || !rules.code_owner
        || !only_owner_request(item, person)
    {
        return Review::Unknown;
    }
    let Some(head) = head else {
        return Review::State(ReviewDecision::ReviewRequired);
    };
    match head.merge_state {
        Some(MergeState::Mergeable) => return Review::State(ReviewDecision::Approved),
        Some(MergeState::Behind) => return Review::Waiting(Wait::BehindBase),
        Some(MergeState::Blocked) => {}
        Some(MergeState::Conflicting) => return Review::Waiting(Wait::MergeConflict),
        None | Some(MergeState::NotComputed | MergeState::Other) => return Review::Unknown,
    }
    let changes_requested = head.reviews.iter().any(|review| {
        review.state == ReviewState::ChangesRequested
            && !review.author.login.eq_ignore_ascii_case(person)
    });
    Review::State(if changes_requested {
        ReviewDecision::ChangesRequested
    } else {
        ReviewDecision::ReviewRequired
    })
}

/// Whether the pull request's head facts can decide it: it is open, not a draft, not approved
/// yet, the person is the one code owner whose review is pending, and the branch's ruleset
/// holds no gate the source does not read.
pub(super) fn needs_head(item: &ItemFacts, person: &str) -> bool {
    item.is_pull
        && item.completeness == Completeness::Complete
        && item
            .rules
            .as_ref()
            .is_some_and(|rules| rules.code_owner && rules.unseen_gates.is_empty())
        && item.open
        && !item.draft
        && matches!(
            review_state(item, None, person),
            Review::State(decision) if decision.awaits_review()
        )
        && only_owner_request(item, person)
}

/// Whether the person's pending review request on `item` needs the person. The pull
/// request's author is never read.
pub(super) fn kind(item: &ItemFacts, head: Option<&HeadFacts>, people: &People) -> Kind {
    let person = people.person();
    if item.completeness != Completeness::Complete {
        return Kind::UnreadFacts;
    }
    let Some(pending) = item
        .requests
        .iter()
        .find(|request| request.reviewer.is_user(person))
    else {
        return Kind::None;
    };
    let Some(event) = item
        .request_events
        .iter()
        .filter(|event| event.reviewer.is_user(person))
        .max_by_key(|event| event.at)
        .cloned()
    else {
        return Kind::NoRequestEvent;
    };
    if !item.open {
        return Kind::Waiting {
            event,
            why: Wait::Closed,
        };
    }
    if !pending.as_code_owner {
        let Some(actor) = event.actor.as_ref() else {
            return Kind::UnreadFacts;
        };
        return if people.is_person(Some(&actor.login), Some(actor.kind.as_str())) {
            Kind::ByName(event)
        } else {
            Kind::NotEligible(event)
        };
    }
    code_owner_kind(item, head, people, event)
}

fn code_owner_kind(
    item: &ItemFacts,
    head: Option<&HeadFacts>,
    people: &People,
    event: RequestEvent,
) -> Kind {
    let person = people.person();
    let waiting = |why| Kind::Waiting {
        event: event.clone(),
        why,
    };
    if item.draft {
        return waiting(Wait::Draft);
    }
    let Some(rules) = &item.rules else {
        return waiting(Wait::BranchRules);
    };
    if !rules.code_owner {
        return waiting(Wait::CodeOwnerNotRequired);
    }
    if item
        .requests
        .iter()
        .any(|request| request.as_code_owner && request.reviewer == Reviewer::Hidden)
    {
        return waiting(Wait::HiddenCodeOwnerReviewer);
    }
    if !only_owner_request(item, person) {
        return waiting(Wait::OtherCodeOwner);
    }
    match review_state(item, head, person) {
        Review::State(ReviewDecision::Approved) => return waiting(Wait::Approved),
        Review::State(decision) if decision.awaits_review() => {}
        Review::Waiting(why) => return waiting(why),
        Review::State(_) | Review::Unknown => return waiting(Wait::IncompleteFacts),
    }
    if !rules.unseen_gates.is_empty() {
        return waiting(Wait::UnreadGate);
    }
    let Some(head) = head.filter(|head| item.head.as_deref() == Some(head.head.as_str())) else {
        return waiting(Wait::NoHeadFacts);
    };
    match head.merge_state {
        Some(MergeState::Mergeable | MergeState::Behind | MergeState::Blocked) => {}
        Some(MergeState::Conflicting) => return waiting(Wait::MergeConflict),
        None | Some(MergeState::NotComputed | MergeState::Other) => {
            return waiting(Wait::IncompleteFacts);
        }
    }
    // A head GitHub reports no check on is complete when the branch's rules, all of them read,
    // require none: classic protection GitHub would not show could require one still missing.
    let rules_read = item.classic_protection != ClassicProtection::Unreadable;
    let requires_none = head.no_checks && rules_read && rules.contexts.is_empty();
    if !(head.complete || requires_none) {
        return waiting(Wait::IncompleteFacts);
    }
    if let Some(reason) = head.unread {
        return waiting(reason);
    }
    if !rules
        .contexts
        .iter()
        .all(|name| head.required.iter().any(|check| check.name == *name))
    {
        return waiting(Wait::RequiredStatuses);
    }
    if head
        .required
        .iter()
        .any(|check| check.state == CheckState::Pending)
    {
        return waiting(Wait::RequiredCheckPending);
    }
    let passed = head.required.iter().all(|check| check.state.passed());
    if !passed {
        return waiting(Wait::Checks);
    }
    let approvals: Vec<&HeadReview> = head
        .reviews
        .iter()
        .filter(|review| {
            review.state == ReviewState::Approved
                && review.commit.as_deref() == Some(head.head.as_str())
                && !review.author.login.eq_ignore_ascii_case(person)
        })
        .collect();
    if approvals.is_empty() {
        return waiting(Wait::UnreviewedHead);
    }
    if head.reviews.iter().any(|review| {
        review.state == ReviewState::ChangesRequested
            && !review.author.login.eq_ignore_ascii_case(person)
    }) {
        return waiting(Wait::ChangesRequested);
    }
    let at = approvals
        .iter()
        .filter_map(|review| review.at)
        .chain(head.required.iter().filter_map(|check| check.completed))
        .fold(event.at, DateTime::max);
    Kind::Ready {
        approvers: approvals
            .iter()
            .map(|review| review.author.login.clone())
            .collect(),
        event,
        at,
    }
}

pub(super) fn watched(item: &ItemFacts, person: &str) -> bool {
    item.open
        && (item.completeness != Completeness::Complete
            || item
                .requests
                .iter()
                .any(|request| request.reviewer.is_user(person)))
}
