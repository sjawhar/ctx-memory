//! Shared vocabulary for records and sweep checks.

use chrono::{NaiveDate, Utc};

pub const OPEN_KINDS: [&str; 3] = ["decision", "commitment", "question"];
pub const OPEN_STATES: [&str; 3] = ["open", "deferred", "proposed"];
/// The statuses `ctx open --kind meeting` lists: a meeting the ingest has not yet judged held,
/// cancelled or `unconfirmed`. Such a meeting may still cite notes or a transcript.
pub const OPEN_MEETING_STATES: [&str; 2] = ["open", "scheduled"];
/// The status of a decision `ctx open --kind standing` lists: one that was made and stands.
pub const STANDING_DECISION_STATE: &str = "decided";
/// The statuses of a metric `ctx open --kind standing` lists: a reading that still stands.
pub const STANDING_METRIC_STATES: [&str; 3] = ["current", "active", "open"];
pub const NEEDS_TIER: [&str; 3] = ["meeting", "spec", "contract"];
pub const NEEDS_QUOTE: [&str; 4] = ["decision", "commitment", "metric", "claim"];

/// Returns the current calendar date in UTC.
#[must_use]
pub fn today_utc() -> NaiveDate {
    Utc::now().date_naive()
}
