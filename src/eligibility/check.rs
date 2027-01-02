//! C1's named checks: `ctx eligible --check` judges the rows of the selected windows against the
//! rule's own promises and a list of expectations, and prints a report that names no author, no
//! title and no text, so it may go to a job log.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Serialize;

use super::raw::{self, AccountsRaw, PendingRequestRaw, ReviewRequestRaw};
use super::report::{rows, window_records, write_rows, MessageReport, Range};
use super::{AuthorKind, Decision, Eligibility, People, Reason, RequestKind};
use crate::context::Context;
use crate::exclude::Exclusion;
use crate::record::Record;
use crate::source::github::{record_item, RequestLine, RequestTo, RequestVerdict};

/// A check the report runs, as the report names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Check {
    NoCommitKept,
    BotsKeptOnlyForThePerson,
    MentionsKept,
    ExpectedKept,
    ExpectedReady,
    RequestsNotStored,
}

impl Check {
    /// Every check, in the order the report prints them.
    pub const ALL: [Self; 6] = [
        Self::NoCommitKept,
        Self::BotsKeptOnlyForThePerson,
        Self::MentionsKept,
        Self::ExpectedKept,
        Self::ExpectedReady,
        Self::RequestsNotStored,
    ];

    /// The name the report prints, as JSON spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NoCommitKept => "no-commit-kept",
            Self::BotsKeptOnlyForThePerson => "bots-kept-only-for-the-person",
            Self::MentionsKept => "mentions-kept",
            Self::ExpectedKept => "expected-kept",
            Self::ExpectedReady => "expected-ready",
            Self::RequestsNotStored => "requests-not-stored",
        }
    }
}

/// What the caller expects of the windows.
#[derive(Debug, Default)]
pub struct Expectations {
    /// Pointers that must be kept.
    pub kept: Vec<String>,
    /// Items (`github:<o>/<r>#<n>`) that must have a kept ready review-request record.
    pub ready: Vec<String>,
    /// The fill's review-request lines, when a fill ran.
    pub requests: Option<Vec<RequestLine>>,
}

/// One row of a window with the record it judges.
#[derive(Debug)]
pub struct Row {
    pub report: MessageReport,
    pub record: Record,
    /// Whether the rule judges the record as GitHub's notification mail
    /// ([`Eligibility::judges_as_notification_mail`]), under whatever scheme its Gmail source
    /// names.
    pub notification_mail: bool,
}

impl Row {
    /// The row of `record`, which the rule judged `report`, marked as GitHub's notification mail
    /// when the rule judges it so.
    #[must_use]
    pub fn new(report: MessageReport, record: Record, eligibility: &Eligibility) -> Self {
        Self {
            notification_mail: eligibility.judges_as_notification_mail(&record),
            report,
            record,
        }
    }
}

/// How the check ended.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    Failed,
    /// What could not be read, so nothing was judged.
    Unknown(String),
}

/// One check's finding.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub check: Check,
    pub text: String,
}

/// The checks run, their findings, the counts, and the outcome.
#[derive(Debug, Serialize)]
pub struct CheckReport {
    pub checks: Vec<Check>,
    pub not_checked: Vec<Check>,
    pub findings: Vec<Finding>,
    pub counts: BTreeMap<String, usize>,
    pub outcome: Outcome,
}

impl CheckReport {
    fn unknown(what: String) -> Self {
        Self {
            checks: Check::ALL.to_vec(),
            not_checked: Check::ALL.to_vec(),
            findings: Vec::new(),
            counts: BTreeMap::new(),
            outcome: Outcome::Unknown(what),
        }
    }
}

/// Whether `text` names `person` as `@login`: an occurrence no `[a-z0-9_.-]` stands before and
/// no `[a-z0-9-]` follows, compared without regard to ASCII case alone, as GitHub's logins are
/// ASCII. A second reading of the rule's own pattern, so a fault in that pattern shows here.
#[must_use]
pub fn mentions_person(text: &str, person: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let needle = format!("@{}", person.to_ascii_lowercase());
    text.match_indices(&needle).any(|(start, _)| {
        let before = text.get(..start).and_then(|head| head.chars().next_back());
        let after = text
            .get(start + needle.len()..)
            .and_then(|tail| tail.chars().next());
        before.is_none_or(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c)))
            && after.is_none_or(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
    })
}

/// Judges `rows` against the rule's promises and `expectations`.
#[must_use]
pub fn judge(rows: &[Row], people: &People, expectations: &Expectations) -> CheckReport {
    if rows.is_empty() {
        return CheckReport::unknown("the selected windows hold no new message".to_owned());
    }
    if let Some(row) = rows
        .iter()
        .find(|row| row.report.verdict == Decision::Unknown)
    {
        return CheckReport::unknown(format!("no source record for {}", row.report.pointer));
    }
    if expectations
        .requests
        .as_ref()
        .is_some_and(std::vec::Vec::is_empty)
    {
        return CheckReport::unknown("the review-request log holds no line".to_owned());
    }
    let last_person_line: BTreeMap<&str, &RequestLine> = expectations
        .requests
        .iter()
        .flatten()
        .filter(|line| line.to == RequestTo::Person)
        .map(|line| (line.item.as_str(), line))
        .collect();
    let mut findings = kept_row_findings(rows, people);
    findings.extend(mention_findings(rows, people));
    findings.extend(expectation_findings(rows, expectations, &last_person_line));
    findings.extend(request_findings(rows, &last_person_line, people));
    let outcome = if findings.is_empty() {
        Outcome::Passed
    } else {
        Outcome::Failed
    };
    CheckReport {
        checks: Check::ALL.to_vec(),
        not_checked: [
            (Check::ExpectedKept, expectations.kept.is_empty()),
            (Check::ExpectedReady, expectations.ready.is_empty()),
            (Check::RequestsNotStored, expectations.requests.is_none()),
        ]
        .into_iter()
        .filter_map(|(check, absent)| absent.then_some(check))
        .collect(),
        findings,
        counts: counts(rows, expectations.requests.as_deref().unwrap_or_default()),
        outcome,
    }
}

fn is_kept(row: &Row) -> bool {
    row.report.verdict == Decision::Kept
}

/// Who wrote `row`, judged apart from the report's own answer: for GitHub's notification mail
/// the account its `X-GitHub-Sender` names, since its author is the mail's `From`; for any other
/// row the record's author and the account kind it carries, whatever its label says, and for a
/// GitHub row also the first and the last line of its text, since no other source's text is signed.
fn author_kind(row: &Row, people: &People) -> AuthorKind {
    if row.notification_mail {
        let sender = super::header(&row.record.raw, "X-GitHub-Sender").map(str::trim);
        return people.kind(sender, None);
    }
    let accounts: AccountsRaw = raw::read(&row.record.raw);
    let account = people.kind(
        row.record.author.as_deref(),
        accounts.author_type.or(accounts.actor_type).as_deref(),
    );
    if github_row(row) {
        super::text_kind(account, &people.rule.agent_signatures, &row.record.text)
    } else {
        account
    }
}

/// Whether `row` was written by a bot or an agent.
fn automated(row: &Row, people: &People) -> bool {
    matches!(
        author_kind(row, people),
        AuthorKind::Bot | AuthorKind::Agent
    )
}

/// Whether `row` names the person: GitHub's notification mail by its text alone, as the rule
/// reads it, since its Subject carries the issue's title and not words of the mail; any other
/// row by its text or title.
fn names_the_person(row: &Row, people: &People) -> bool {
    mentions_person(&row.record.text, people.person())
        || (!row.notification_mail
            && row
                .record
                .title
                .as_deref()
                .is_some_and(|title| mentions_person(title, people.person())))
}

/// Whether `row`, kept, was kept for nothing that needs the person. GitHub's notification mail
/// that no person sent is, unless its text names the person, whatever reason it was kept for:
/// its `X-GitHub-Reason` lists the thread's reasons, so none of them vouches for this mail. Any
/// other row a bot or an agent wrote is, unless it was kept for a reason that needs the person.
fn kept_without_the_person(row: &Row, people: &People) -> bool {
    if row.notification_mail {
        author_kind(row, people) != AuthorKind::Person && !names_the_person(row, people)
    } else {
        automated(row, people)
            && !matches!(
                row.report.reason,
                Reason::NamesPerson
                    | Reason::Assigned
                    | Reason::ReviewRequestByName
                    | Reason::ReviewRequestReady
            )
    }
}

/// `no-commit-kept` and `bots-kept-only-for-the-person`.
fn kept_row_findings(rows: &[Row], people: &People) -> Vec<Finding> {
    let mut findings = Vec::new();
    for row in rows.iter().filter(|row| is_kept(row)) {
        if commit(row) {
            findings.push(Finding {
                check: Check::NoCommitKept,
                text: format!("kept {}", row.report.pointer),
            });
        }
        if kept_without_the_person(row, people) {
            findings.push(Finding {
                check: Check::BotsKeptOnlyForThePerson,
                text: format!(
                    "kept {} as {}",
                    row.report.pointer,
                    row.report.reason.name()
                ),
            });
        }
    }
    findings
}

fn github_row(row: &Row) -> bool {
    row.report.pointer.starts_with("github:") || row.record.stream.starts_with("github:")
}

fn commit(row: &Row) -> bool {
    (github_row(row) && super::is_commit(&row.report.pointer))
        || row.record.label.as_deref() == Some("commit")
        || row.report.label.as_deref() == Some("commit")
}

/// `mentions-kept`: every GitHub row a bot or an agent wrote that names the person is kept, and
/// so is GitHub's notification mail that names the person, whoever sent it.
fn mention_findings(rows: &[Row], people: &People) -> Vec<Finding> {
    rows.iter()
        .filter(|row| {
            let judged = row.notification_mail
                || (github_row(row) && !commit(row) && automated(row, people));
            judged && names_the_person(row, people) && !is_kept(row)
        })
        .map(|row| Finding {
            check: Check::MentionsKept,
            text: format!("dropped {}", row.report.pointer),
        })
        .collect()
}

/// `expected-kept` and `expected-ready`.
fn expectation_findings(
    rows: &[Row],
    expectations: &Expectations,
    last_person_line: &BTreeMap<&str, &RequestLine>,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for pointer in &expectations.kept {
        if !rows
            .iter()
            .filter(|row| is_kept(row))
            .any(|row| row.report.pointer == *pointer)
        {
            findings.push(Finding {
                check: Check::ExpectedKept,
                text: format!("wrongly dropped {pointer}"),
            });
        }
    }
    if expectations.ready.is_empty() {
        return findings;
    }
    let kept_ready: BTreeSet<String> = rows
        .iter()
        .filter(|row| {
            is_kept(row)
                && row.report.reason == Reason::ReviewRequestReady
                && row.report.pointer.contains("/review-request/")
        })
        .filter_map(|row| record_item(&row.record))
        .map(|(stream, number)| format!("{stream}#{number}"))
        .collect();
    for item in &expectations.ready {
        if !kept_ready.contains(item) {
            let why = last_person_line.get(item.as_str()).map_or_else(
                || "no request logged".to_owned(),
                |line| line.why.to_string(),
            );
            findings.push(Finding {
                check: Check::ExpectedReady,
                text: format!("wrongly dropped {item} ({why})"),
            });
        }
    }
    findings
}

/// `requests-not-stored`: no item whose last request line to the person says it waits, or
/// never needs the person, has a kept ready record.
fn request_findings(
    rows: &[Row],
    last_person_line: &BTreeMap<&str, &RequestLine>,
    people: &People,
) -> Vec<Finding> {
    rows.iter()
        .filter(|row| is_kept(row))
        .filter(|row| row.report.pointer.contains("/review-request/"))
        .filter_map(|row| {
            let facts: ReviewRequestRaw = raw::read(&row.record.raw);
            (facts.kind == Some(RequestKind::Ready)
                || row.report.reason == Reason::ReviewRequestReady)
                .then_some((row, facts))
        })
        .filter_map(|(row, facts)| {
            if let Some(why) = ready_exclusion(&facts, people.person()) {
                return Some(Finding {
                    check: Check::RequestsNotStored,
                    text: format!(
                        "stored {} though its raw facts say {why}",
                        row.report.pointer
                    ),
                });
            }
            let (stream, number) = record_item(&row.record)?;
            let item = format!("{stream}#{number}");
            let line = last_person_line.get(item.as_str()).filter(|line| {
                matches!(
                    line.verdict,
                    RequestVerdict::Waiting | RequestVerdict::NotEligible
                )
            })?;
            Some(Finding {
                check: Check::RequestsNotStored,
                text: format!(
                    "stored {} though its request was {} ({})",
                    row.report.pointer,
                    line.verdict.name(),
                    line.why
                ),
            })
        })
        .collect()
}

fn ready_exclusion(raw: &ReviewRequestRaw, person: &str) -> Option<&'static str> {
    let same_person =
        |login: Option<&str>| login.is_some_and(|login| login.eq_ignore_ascii_case(person));
    let Some(requests) = &raw.review_requests else {
        return Some("unread-readiness-facts");
    };
    let asks_person = |request: &&PendingRequestRaw| {
        same_person(request.reviewer.as_deref()) && request.team == Some(false)
    };
    if !requests.iter().any(|request| asks_person(&request)) {
        return Some("team-request");
    }
    if raw.as_code_owner != Some(true)
        || raw.code_owner_required != Some(true)
        || !requests
            .iter()
            .filter(asks_person)
            .any(|request| request.as_code_owner)
    {
        return Some("code-owner-not-required");
    }
    if requests
        .iter()
        .any(|request| request.as_code_owner && !asks_person(&request))
    {
        return Some("other-code-owner");
    }
    let reviewed = raw.reviews.iter().flatten().any(|review| {
        review.state.as_deref() == Some("APPROVED")
            && review
                .author
                .as_deref()
                .is_some_and(|author| !author.eq_ignore_ascii_case(person))
            && review
                .commit
                .as_deref()
                .is_some_and(|commit| Some(commit) == raw.head.as_deref())
    });
    if !reviewed {
        return Some("unreviewed-head");
    }
    None
}

/// The rows by verdict, reason and author kind, the review-request lines by recipient, verdict
/// and why, and the rows judged as GitHub's notification mail, 0 included, so the report says
/// when the mail checks saw no mail.
fn counts(rows: &[Row], requests: &[RequestLine]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::from([(
        "rows notification-mail".to_owned(),
        rows.iter().filter(|row| row.notification_mail).count(),
    )]);
    let mut count = |key: String| *counts.entry(key).or_insert(0) += 1;
    for row in rows {
        count(format!("rows verdict {}", row.report.verdict.name()));
        count(format!("rows reason {}", row.report.reason.name()));
        count(format!(
            "rows author-kind {}",
            row.report.author_kind.name()
        ));
    }
    for line in requests {
        count(format!("requests to {}", line.to.name()));
        count(format!("requests verdict {}", line.verdict.name()));
        count(format!("requests why {}", line.why));
    }
    counts
}

/// Runs the checks over the windows in `range`, under the tree's rule; writes every row to
/// `rows_out` when given.
///
/// # Errors
///
/// Returns an error when the tree configures no person, a selected window cannot be read, or
/// the rows file cannot be written.
pub fn check(
    context: &Context,
    range: &Range,
    expectations: &Expectations,
    rows_out: Option<&Path>,
) -> Result<CheckReport> {
    let eligibility = Eligibility::configured(&context.config)?;
    let Some(people) = eligibility.person() else {
        bail!("ctx eligible --check needs exactly one github source with person_login");
    };
    let selected = range.windows(context.data()?)?;
    if selected.is_empty() {
        return Ok(CheckReport::unknown(
            "no window at or after --from".to_owned(),
        ));
    }
    let exclusion = Exclusion::configured(&context.config)?;
    let mut all = Vec::new();
    let mut written = Vec::new();
    let mut missing = None;
    for window in &selected {
        let mut records = window_records(window)?;
        let judged = rows(window, &eligibility, &exclusion, &records)?;
        write_rows(&mut written, window.id.as_str(), &judged)?;
        for report in judged {
            let Some(record) = records.remove(&report.pointer) else {
                missing.get_or_insert(report.pointer);
                continue;
            };
            all.push(Row::new(report, record, &eligibility));
        }
    }
    if let Some(path) = rows_out {
        std::fs::write(path, &written).with_context(|| format!("writing {}", path.display()))?;
    }
    if let Some(pointer) = missing {
        return Ok(CheckReport::unknown(format!(
            "no source record for {pointer}"
        )));
    }
    Ok(judge(&all, people, expectations))
}

/// The lines of a list file: one entry a line, blank lines left out.
///
/// # Errors
///
/// Returns an error when the file cannot be read.
pub fn read_list(path: &Path) -> Result<Vec<String>> {
    Ok(std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The review-request lines of a log file, in its order.
///
/// # Errors
///
/// Returns an error when the file cannot be read or a line is not a review-request line.
pub fn read_requests(path: &Path) -> Result<Vec<RequestLine>> {
    read_list(path)?
        .iter()
        .enumerate()
        .map(|(number, line)| {
            serde_json::from_str(line)
                .map_err(|error| anyhow!("{} line {}: {error}", path.display(), number + 1))
        })
        .collect()
}

/// The report: `UNKNOWN: <what>` first when nothing could be judged, then each check with
/// `passed` or `failed` and its findings, then the counts.
///
/// # Errors
///
/// Returns an error when `out` refuses a line.
pub fn print_check(report: &CheckReport, out: &mut dyn Write) -> std::io::Result<()> {
    if let Outcome::Unknown(what) = &report.outcome {
        writeln!(out, "UNKNOWN: {what}")?;
        return Ok(());
    }
    for &check in &report.checks {
        let mut found = report
            .findings
            .iter()
            .filter(|finding| finding.check == check)
            .peekable();
        if report.not_checked.contains(&check) {
            writeln!(out, "{}: not checked (no list given)", check.name())?;
        } else if found.peek().is_none() {
            writeln!(out, "{}: passed", check.name())?;
        } else {
            writeln!(out, "{}: failed", check.name())?;
        }
        for finding in found {
            writeln!(out, "  {}", finding.text)?;
        }
    }
    let outcome = if report.outcome == Outcome::Passed {
        "passed"
    } else {
        "failed"
    };
    if report.not_checked.is_empty() {
        if report.outcome == Outcome::Passed {
            writeln!(out, "summary: all checks passed")?;
        } else {
            writeln!(out, "summary: checks failed")?;
        }
    } else {
        writeln!(
            out,
            "summary: checks with inputs {outcome}; not checked: {}",
            report
                .not_checked
                .iter()
                .map(|check| check.name())
                .collect::<Vec<_>>()
                .join(", ")
        )?;
    }
    writeln!(out, "counts:")?;
    for (key, count) in &report.counts {
        writeln!(out, "  {key}: {count}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
