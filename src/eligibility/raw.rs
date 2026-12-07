//! The facts a GitHub record carries in its `raw` beyond its own fields: the GitHub source
//! writes them as these types, and the eligibility rule and its check read them back as the
//! same types. Each type keeps the JSON names the source has always written, and every field is
//! optional or defaulted, so a record fetched before a field existed, or with `raw: null`,
//! reads as one without it.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::RequestKind;

/// The `raw` of an issue's or a pull request's own record. The source adds what GitHub says of
/// a pull request's review to it ([`PullFactsRaw`]) once it reads that.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemRaw {
    /// GitHub's kind of the account that wrote it (`User`, `Bot`, …).
    pub author_type: Option<String>,
    /// GitHub's REST state, `open` or `closed`.
    pub state: Option<String>,
    /// The logins it is assigned to.
    pub assignees: Vec<String>,
}

/// What GitHub says of a pull request's review, which the source adds to its own record's
/// [`ItemRaw`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PullFactsRaw {
    pub draft: bool,
    pub head: Option<String>,
    pub review_decision: Option<String>,
    pub classic_protection: ClassicProtection,
    pub review_requests: Vec<PendingRequestRaw>,
}

/// The `raw` of a comment, a review or a review comment: who wrote it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthorRaw {
    pub author_type: Option<String>,
}

/// The `raw` of a review-request record: why the request needs the person, who asked, whom,
/// and the facts the request was judged by.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewRequestRaw {
    pub kind: Option<RequestKind>,
    pub actor: Option<String>,
    pub actor_type: Option<String>,
    /// The person the request asks.
    pub requested: Option<String>,
    pub as_code_owner: Option<bool>,
    pub head: Option<String>,
    pub code_owner_required: Option<bool>,
    pub classic_protection: Option<ClassicProtection>,
    pub review_requests: Option<Vec<PendingRequestRaw>>,
    /// The reviews of the head, when the source read it.
    pub reviews: Option<Vec<ReviewRaw>>,
}

/// The `raw` of an assigned record: whom the item is assigned to, and who assigned it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssignedRaw {
    pub assignee: Option<String>,
    pub actor: Option<String>,
    pub actor_type: Option<String>,
}

/// A review request still pending: of a user or a bot (`team: false`), of a team
/// (`team: true`), or of a reviewer GitHub did not name (both `null`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PendingRequestRaw {
    pub reviewer: Option<String>,
    pub team: Option<bool>,
    pub as_code_owner: bool,
}

/// A reviewer's latest opinion of a pull request's head.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewRaw {
    pub author: Option<String>,
    pub state: Option<String>,
    pub commit: Option<String>,
}

/// What GitHub says of the base branch's classic protection rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClassicProtection {
    /// An issue has no base branch.
    NotApplicable,
    Absent,
    Present,
    /// GitHub would not show it to the app.
    Unreadable,
}

/// The account kinds any GitHub record's `raw` may name, read whatever its label: who wrote it
/// (`author_type`), and who acted for an event record (`actor_type`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct AccountsRaw {
    pub author_type: Option<String>,
    pub actor_type: Option<String>,
}

/// The `raw` of one GitHub record, by the kind its label names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GithubRaw {
    Item(ItemRaw),
    ReviewRequest(ReviewRequestRaw),
    Assigned(AssignedRaw),
    Authored(AuthorRaw),
}

impl GithubRaw {
    /// The `raw` of a record labelled `label`.
    #[must_use]
    pub fn read(label: Option<&str>, raw: &Value) -> Self {
        match label {
            Some("issue" | "pull_request") => Self::Item(read(raw)),
            Some("review-request") => Self::ReviewRequest(read(raw)),
            Some("assigned") => Self::Assigned(read(raw)),
            _ => Self::Authored(read(raw)),
        }
    }

    /// GitHub's kind of the account that wrote the record, or that acted for an event record.
    #[must_use]
    pub fn account_kind(&self) -> Option<&str> {
        match self {
            Self::Item(raw) => raw.author_type.as_deref(),
            Self::Authored(raw) => raw.author_type.as_deref(),
            Self::ReviewRequest(raw) => raw.actor_type.as_deref(),
            Self::Assigned(raw) => raw.actor_type.as_deref(),
        }
    }
}

/// `raw` read as `T`: the defaults for `raw: null`, and for a `raw` that is not a `T`, so a
/// record whose facts cannot be read is judged as one with none.
#[must_use]
pub fn read<T: DeserializeOwned + Default>(raw: &Value) -> T {
    T::deserialize(raw).unwrap_or_default()
}

/// `raw` as a record stores it. The types here hold only strings, numbers, flags and lists of
/// them, which always serialize; were one ever not to, the record would carry no facts.
pub fn write<T: Serialize>(raw: &T) -> Value {
    serde_json::to_value(raw).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{read, write, AuthorRaw, GithubRaw, ItemRaw, ReviewRequestRaw};
    use crate::eligibility::RequestKind;

    #[test]
    fn a_record_fetched_without_facts_reads_as_one_with_none() {
        assert_eq!(
            GithubRaw::read(Some("review-request"), &Value::Null),
            GithubRaw::ReviewRequest(ReviewRequestRaw::default())
        );
        assert_eq!(
            GithubRaw::read(Some("issue"), &json!({"author_type": "User"})),
            GithubRaw::Item(ItemRaw {
                author_type: Some("User".to_owned()),
                ..ItemRaw::default()
            })
        );
        // A kind the rule does not know is no kind, as it was when the rule read the key alone.
        let unknown: ReviewRequestRaw = read(&json!({"kind": "waiting", "requested": "ada"}));
        assert_eq!(unknown.kind, None);
        let ready: ReviewRequestRaw = read(&json!({"kind": "ready"}));
        assert_eq!(ready.kind, Some(RequestKind::Ready));
    }

    #[test]
    fn facts_are_written_under_the_names_the_source_always_wrote() {
        assert_eq!(
            write(&AuthorRaw { author_type: None }),
            json!({"author_type": null})
        );
        assert_eq!(
            write(&ItemRaw {
                author_type: Some("Bot".to_owned()),
                state: Some("open".to_owned()),
                assignees: vec!["ada".to_owned()],
            }),
            json!({"author_type": "Bot", "state": "open", "assignees": ["ada"]})
        );
    }
}
