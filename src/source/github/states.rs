//! GitHub's words for accounts, review decisions, reviews and checks, parsed where the source
//! reads them. Each mapping from GitHub's spelling is written here once; everything after the
//! boundary matches on the variants.

/// GitHub's kind of an account: GraphQL's `__typename`, REST's `type`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AccountKind {
    User,
    Bot,
    /// Any other kind (`Organization`, `Mannequin`, …), as GitHub spells it.
    Other(String),
}

impl AccountKind {
    pub(super) fn parse(kind: &str) -> Self {
        match kind {
            "User" => Self::User,
            "Bot" => Self::Bot,
            other => Self::Other(other.to_owned()),
        }
    }

    /// GitHub's spelling, which records keep.
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::User => "User",
            Self::Bot => "Bot",
            Self::Other(kind) => kind,
        }
    }
}

/// A pull request's review decision (`reviewDecision`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
    /// A decision this build does not know, as GitHub spells it.
    Other(String),
}

impl ReviewDecision {
    pub(super) fn parse(decision: &str) -> Self {
        match decision {
            "APPROVED" => Self::Approved,
            "CHANGES_REQUESTED" => Self::ChangesRequested,
            "REVIEW_REQUIRED" => Self::ReviewRequired,
            other => Self::Other(other.to_owned()),
        }
    }

    /// GitHub's spelling, which records keep.
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Approved => "APPROVED",
            Self::ChangesRequested => "CHANGES_REQUESTED",
            Self::ReviewRequired => "REVIEW_REQUIRED",
            Self::Other(decision) => decision,
        }
    }

    /// Whether the decision still waits on a review, so the head's facts can decide it.
    pub(super) const fn awaits_review(&self) -> bool {
        matches!(self, Self::ReviewRequired | Self::ChangesRequested)
    }
}

/// Whether GitHub would merge a pull request now (`mergeStateStatus`), as far as the source
/// reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MergeState {
    /// `CLEAN`, `HAS_HOOKS` or `UNSTABLE`: every requirement of the branch is met.
    Mergeable,
    /// `BLOCKED`: a requirement of the branch is not met.
    Blocked,
    /// `DIRTY`: the change conflicts with its base, so no review can merge it.
    Conflicting,
    /// `BEHIND`: the base moved on and the branch requires an update first.
    Behind,
    /// `UNKNOWN`: GitHub has not worked out whether the change merges. Asking starts the
    /// work, so the run asks once more a moment later.
    NotComputed,
    /// `DRAFT`, or a state this build does not know: nothing it says decides whether a review
    /// is still required.
    Other,
}

impl MergeState {
    pub(super) fn parse(state: &str) -> Self {
        match state {
            "CLEAN" | "HAS_HOOKS" | "UNSTABLE" => Self::Mergeable,
            "BLOCKED" => Self::Blocked,
            "DIRTY" => Self::Conflicting,
            "BEHIND" => Self::Behind,
            "UNKNOWN" => Self::NotComputed,
            _ => Self::Other,
        }
    }
}

/// A reviewer's latest opinion (`state` of a review).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ReviewState {
    Approved,
    ChangesRequested,
    /// Any other opinion (`COMMENTED`, `DISMISSED`, …), as GitHub spells it.
    Other(String),
}

impl ReviewState {
    pub(super) fn parse(state: &str) -> Self {
        match state {
            "APPROVED" => Self::Approved,
            "CHANGES_REQUESTED" => Self::ChangesRequested,
            other => Self::Other(other.to_owned()),
        }
    }

    /// GitHub's spelling, which records keep.
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Approved => "APPROVED",
            Self::ChangesRequested => "CHANGES_REQUESTED",
            Self::Other(state) => state,
        }
    }
}

/// Where a required check stands.
///
/// GitHub says "pending" two ways, and the two wait for different reasons
/// (docs/sources.md): a REST commit status `pending` ([`Self::from_commit_status`]) and a
/// check run whose status is `PENDING` are [`Self::Pending`], which waits with
/// `required-check-pending` and is named in the review-request log's `checks`; a GraphQL
/// legacy status context `PENDING` ([`Self::from_status_context`]) is completed with
/// [`Conclusion::Pending`], which waits with `checks`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CheckState {
    Pending,
    /// The check ran to an end, with GitHub's conclusion when it gave one.
    Completed(Option<Conclusion>),
    /// A check run queued, in progress or waiting.
    InProgress,
}

/// How a completed check ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Conclusion {
    Success,
    Neutral,
    Skipped,
    Failure,
    /// A legacy status context that is still pending.
    Pending,
    /// Any other conclusion (`ERROR`, `EXPECTED`, `CANCELLED`, …), as GitHub spells it.
    Other(String),
}

impl Conclusion {
    fn parse(conclusion: &str) -> Self {
        match conclusion {
            "SUCCESS" => Self::Success,
            "NEUTRAL" => Self::Neutral,
            "SKIPPED" => Self::Skipped,
            "FAILURE" => Self::Failure,
            "PENDING" => Self::Pending,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl CheckState {
    /// A GraphQL check run's `status` and `conclusion`.
    pub(super) fn from_check_run(status: &str, conclusion: Option<&str>) -> Self {
        match status {
            "PENDING" => Self::Pending,
            "COMPLETED" => Self::Completed(conclusion.map(Conclusion::parse)),
            _ => Self::InProgress,
        }
    }

    /// A GraphQL legacy status context's `state`, or `None` for one GitHub does not document.
    pub(super) fn from_status_context(state: &str) -> Option<Self> {
        matches!(
            state,
            "SUCCESS" | "FAILURE" | "ERROR" | "PENDING" | "EXPECTED"
        )
        .then(|| Self::Completed(Some(Conclusion::parse(state))))
    }

    /// A REST commit status's `state`, or `None` for one GitHub does not document.
    pub(super) fn from_commit_status(state: &str) -> Option<Self> {
        match state {
            "pending" => Some(Self::Pending),
            "success" => Some(Self::Completed(Some(Conclusion::Success))),
            "failure" | "error" => Some(Self::Completed(Some(Conclusion::Failure))),
            _ => None,
        }
    }

    /// Whether the check passed: completed as a success, neutral, or skipped.
    pub(super) const fn passed(&self) -> bool {
        matches!(
            self,
            Self::Completed(Some(
                Conclusion::Success | Conclusion::Neutral | Conclusion::Skipped
            ))
        )
    }

    pub(super) const fn completed(&self) -> bool {
        matches!(self, Self::Completed(_))
    }
}

#[cfg(test)]
mod tests {
    use super::{AccountKind, CheckState, Conclusion, ReviewDecision, ReviewState};

    #[test]
    fn the_two_pending_encodings_stay_apart() {
        // REST's pending commit status, and a check run GitHub calls pending, are pending.
        assert_eq!(
            CheckState::from_commit_status("pending"),
            Some(CheckState::Pending)
        );
        assert_eq!(
            CheckState::from_check_run("PENDING", None),
            CheckState::Pending
        );
        // GraphQL's legacy status context says pending as a completed conclusion.
        let legacy = CheckState::from_status_context("PENDING");
        assert_eq!(
            legacy,
            Some(CheckState::Completed(Some(Conclusion::Pending)))
        );
        assert!(legacy.is_some_and(|state| !state.passed() && state != CheckState::Pending));
    }

    #[test]
    fn only_a_success_a_neutral_or_a_skip_passes() {
        for (state, passed) in [
            (
                CheckState::from_check_run("COMPLETED", Some("SUCCESS")),
                true,
            ),
            (
                CheckState::from_check_run("COMPLETED", Some("NEUTRAL")),
                true,
            ),
            (
                CheckState::from_check_run("COMPLETED", Some("SKIPPED")),
                true,
            ),
            (
                CheckState::from_check_run("COMPLETED", Some("FAILURE")),
                false,
            ),
            (
                CheckState::from_check_run("COMPLETED", Some("CANCELLED")),
                false,
            ),
            (CheckState::from_check_run("COMPLETED", None), false),
            (CheckState::from_check_run("IN_PROGRESS", None), false),
            (CheckState::from_check_run("QUEUED", None), false),
        ] {
            assert_eq!(state.passed(), passed, "{state:?}");
        }
        assert_eq!(
            CheckState::from_commit_status("error"),
            Some(CheckState::Completed(Some(Conclusion::Failure)))
        );
        assert_eq!(CheckState::from_commit_status("unknown"), None);
        assert_eq!(CheckState::from_status_context("UNKNOWN"), None);
        assert!(CheckState::from_status_context("SUCCESS").is_some_and(|state| state.passed()));
        assert!(CheckState::from_status_context("ERROR").is_some_and(|state| !state.passed()));
    }

    #[test]
    fn a_word_this_build_does_not_know_keeps_its_spelling() {
        assert_eq!(AccountKind::parse("Mannequin").as_str(), "Mannequin");
        assert_eq!(AccountKind::parse("Bot"), AccountKind::Bot);
        assert_eq!(ReviewDecision::parse("SOMETHING").as_str(), "SOMETHING");
        assert!(ReviewDecision::parse("CHANGES_REQUESTED").awaits_review());
        assert!(!ReviewDecision::parse("APPROVED").awaits_review());
        assert_eq!(ReviewState::parse("COMMENTED").as_str(), "COMMENTED");
    }
}
