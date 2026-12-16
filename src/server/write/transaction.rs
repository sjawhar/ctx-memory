//! The serialized write transaction and rollback protocol.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};

use crate::config::RULES_FILE;
use crate::context::Context;
use crate::git::{Access, Author, Push, Repo};
use crate::protocol::{names_a_record_state, sha256_hex, Committed, Finding, RecordChange, ABSENT};
use crate::redact::one_line;
use crate::sweep;
use crate::tree::record_path;

use super::super::{identity::Caller, unpoisoned, Deadline, FindingsCache};
use super::validation::{
    check, credential_findings, in_the_way, ingest_notes_path, inside_the_tree, instruction_file,
    is_rules_page, structure, too_long, unloaded, Base, Structure,
};
use super::{Applied, Change, Edit, Named, Shared, Unheld};

/// Why one write did not happen.
///
/// The answers differ. A caller that asked for something this server will never do is told
/// so once, with 400, and gains nothing by trying again; a server that could not finish a
/// write it accepted answers 500, which a caller and a probe both read as "come back", and
/// which no retry of the same request makes worse. A copy that lost the write lease part-way
/// through answers 503, as one that never held it does. A remote that kept failing the push
/// on its own side is waited out: 503 with `Retry-After`, which the client sends again.
pub(super) enum ApplyError {
    /// The request cannot be applied, whatever the server's state is.
    Caller(anyhow::Error),
    /// The server could not carry out a request it accepted.
    Server(anyhow::Error),
    /// This copy no longer holds the write lease, so it published nothing.
    Unheld(anyhow::Error),
    /// A push that did not end cleanly, followed by a look at the remote that failed too, so
    /// nobody can say yet whether the commit landed; why. 503, not 500: the follow loop
    /// settles it.
    Unknown(String),
    /// Every push the write made ([`publish`]) failed on the remote's side, and the remote,
    /// asked after the last, does not hold the commit; why. Nothing was published, so the
    /// same write sent again is applied once at most.
    RemoteFailed(String),
}

/// How many times, in all, a write makes again a push that failed on the remote's side.
///
/// A remote whose backend failed for a moment takes the next push; one that is down for
/// minutes is waited out by the client, which sends the write again after the `Retry-After`
/// the server answers with, while the writer lock is free for other writes. The count is the
/// write's, not each push's: a write rebased onto a merge publishes twice and shares it.
const PUSH_RETRIES: u32 = 2;

/// The pause before each push made again. The writer lock is held through it and the caller
/// waits in its request, so it is kept short: the two add 4 seconds to a write the remote
/// fails, against the client's 120 second request timeout.
const PUSH_PAUSE: Duration = Duration::from_secs(2);

/// How long after the server took its request a write may still make a push again.
///
/// The client gives up on a request after 120 seconds, and a write its caller gave up on runs
/// on: a retry that landed after that would publish a record whose caller was told the request
/// timed out. Each push, and the fetch after a failed one, may take up to
/// `git::NETWORK_TIMEOUT` (25 s), and the lease check before each push reads Cloud Storage, so
/// a retry is not bounded by its own count. Instead a push is made again only when the request
/// has been in the server less than this, the identification of its caller and its waits for
/// the index and the tree included, checked right before the push, after the pause and the
/// lease check. A retry's push and its fetch then end within 30 + 25 + 25 = 80 seconds of the
/// request reaching the server, inside the client's 120. A remote that fails fast, as the one
/// that refused with `(failure)` did, is retried; a write that got there slowly is deferred to
/// the client at once.
const RETRY_DEADLINE: Duration = Duration::from_secs(30);

/// What one write may still spend on pushes made again: when its request reached the
/// server, and how many retries it has made ([`PUSH_RETRIES`], [`RETRY_DEADLINE`]).
struct Retries {
    started: Instant,
    made: u32,
}

impl From<anyhow::Error> for ApplyError {
    fn from(error: anyhow::Error) -> Self {
        Self::Server(error)
    }
}
/// Applies one change: pull, write, check, commit, push, and reload what the server serves.
///
/// Every step after the first change on disk can fail, and a failure must leave the clone as
/// the remote has it. Otherwise the commit stays here unpushed and the next caller's push
/// publishes it — a record whose own author was told the write failed — or, when the remote
/// has moved, every later write and every follow pass fails on a clone that cannot
/// fast-forward. So the body of the write runs inside [`attempt`], and anything it leaves
/// behind is thrown away here before the caller is answered. `started` is when the request
/// reached the server, which bounds the write's retries ([`RETRY_DEADLINE`]). A write whose
/// `deadline` passed while it waited for the tree is [`Applied::Expired`]: its caller has given
/// up on it, so it does nothing.
pub(super) fn apply(
    shared: &Shared,
    caller: &Caller,
    change: &Change,
    session: &str,
    started: Instant,
    deadline: Option<Deadline>,
) -> Result<Applied, ApplyError> {
    // A write that carries a credential is refused before anything is written, so the
    // credential never reaches the clone's disk, let alone the graph repository. It is refused
    // before the path is read for anything else, because every other refusal quotes the path.
    let credentials = credential_findings(change, session)?;
    if !credentials.is_empty() {
        return Ok(Applied::Refused(credentials));
    }
    let (edits, refused) = edits(change)?;
    if !refused.is_empty() {
        return Ok(Applied::Refused(refused));
    }
    let mut tree = shared.tree()?;
    if deadline.is_some_and(Deadline::passed) {
        return Ok(Applied::Expired);
    }
    protect_ingest_notes(&tree, &edits)?;
    // The lease is checked once the tree is this write's, and before the clone is touched: a
    // check made before the wait for the tree could be stale by the time the write starts, and
    // a copy that may not write leaves the tree and the remote exactly as it found them.
    if let Err(error) = shared.hold_lease() {
        return Ok(Applied::Unheld(Unheld::of(shared, &error)));
    }
    let root = tree.tree.root.clone();
    let repo = Repo::open_with_credential(&root, &tree.config.credentials, Access::Write)?;
    if repo.cloned_by_ctx() {
        // Outside a write, nothing in a clone `ctx` made is anybody's work. A commit there is
        // one whose caller was told the write failed — a rollback that itself failed leaves
        // it — and this write's push would publish it. A clone that cannot be put back the way
        // the remote has it takes no write until it can.
        let discarded = repo.discard_strays().context(
            "the clone holds what the remote does not, and putting it back the way the remote \
             has it failed, so it takes no write",
        )?;
        let tainted = shared.tainted();
        shared.untaint();
        if discarded || tainted {
            *tree = Context::open(&root)?;
        }
    } else {
        // In a tree somebody works in, what the remote does not have is theirs. A failed write
        // is undone by putting the tree back where the write found it, which would throw their
        // uncommitted work away, and a push would publish their commits with none of the
        // checks a write gets here.
        let work = repo.unpublished()?;
        if !work.is_empty() {
            return Ok(Applied::Conflict(format!(
                "{} holds work the remote does not have, which a write here would publish or \
                 throw away; commit and push it, stash it or remove it first: {}",
                root.display(),
                work.join(", ")
            )));
        }
        // What a failed rollback left is gone with the rest, so the tree may be read again.
        if shared.tainted() {
            shared.untaint();
            *tree = Context::open(&root)?;
        }
    }
    // Nothing has been written yet, so a failed pull needs no undoing.
    repo.pull_ff_only()?;
    // Where the clone stands before this write touches it. Every way out of `attempt` that is
    // not a published commit comes back here, which removes exactly what this write added.
    let before = repo.head()?;

    let mut retries = Retries { started, made: 0 };
    let outcome = attempt(
        shared,
        &repo,
        &mut tree,
        &root,
        &edits,
        caller,
        change,
        &before,
        session,
        &mut retries,
    );
    if outcome.is_err() {
        // A clone that cannot be put back is wedged: `/healthz` says so, and the next write or
        // follow pass throws the commit away before anything else happens in a clone `ctx`
        // made, or refuses to write in anyone else's. Until then the tree served stays the one
        // from before this write: the disk holds what the write left, which was never
        // published and may have been refused, and reading it back would serve it. The mark
        // keeps the follow loop and panic recovery from reading it back too.
        match repo.reset_to(&before) {
            Ok(()) => *tree = Context::open(&root)?,
            Err(error) => {
                shared.taint();
                eprintln!(
                    "the clone could not be reset after a failed write: {}",
                    one_line(&format!("{error:#}"))
                );
            }
        }
    }
    outcome
}

fn protect_ingest_notes(context: &Context, edits: &[Edit<'_>]) -> Result<(), ApplyError> {
    if let Some(notes) = ingest_notes_path(context) {
        if let Some(edit) = edits
            .iter()
            .find(|edit| edit.path.eq_ignore_ascii_case(&notes))
        {
            return Err(ApplyError::Caller(anyhow!(
                "{} is the tree's ingest notes, which the rules page names and which bind every \
                 cycle: they change only through a reviewed pull request on GitHub, never through \
                 this server",
                edit.path
            )));
        }
    }
    Ok(())
}

fn warn_ingest_notes(context: &Context) -> bool {
    if let Some(Err(error)) = context.tree.ingest_notes() {
        eprintln!(
            "warning: invalid ingest_notes setting: {}",
            one_line(&format!("{error:#}"))
        );
        true
    } else {
        false
    }
}

/// The files `change` writes, each path made a record path, and the findings that refuse a
/// path no file can have. A path this server never writes, a batch that names one path twice,
/// a batch that names none, an expected hash that is no hash and a delete that expects
/// [`ABSENT`] are the caller's error.
fn edits(change: &Change) -> Result<(Vec<Edit<'_>>, Vec<Finding>), ApplyError> {
    let named = change.files();
    if named.is_empty() {
        return Err(ApplyError::Caller(anyhow!(
            "the batch names no record; a write changes at least one"
        )));
    }
    let mut edits: Vec<Edit<'_>> = Vec::with_capacity(named.len());
    let mut refused = Vec::new();
    for Named {
        path: named,
        content,
        expect,
    } in named
    {
        let path = record_path(named).map_err(ApplyError::Caller)?;
        // The rules page binds every cycle, so a write that rewrote it would steer every later
        // one. It changes only through a reviewed pull request on GitHub, which the follow loop
        // pulls.
        if is_rules_page(&path) {
            return Err(ApplyError::Caller(anyhow!(
                "{RULES_FILE} is the rules page, which binds every cycle: it changes only \
                 through a reviewed pull request on GitHub, never through this server"
            )));
        }
        // A person who clones the graph and runs an agent there hands it these files as its
        // instructions, from wherever they are in the tree. Like the rules page, they change
        // only through review.
        if let Some(name) = instruction_file(&path) {
            return Err(ApplyError::Caller(anyhow!(
                "{path} is named {name}, which an agent run in a clone of the graph reads as its \
                 instructions: such a file changes only through a reviewed pull request on \
                 GitHub, never through this server"
            )));
        }
        // One commit cannot put two texts at one path, and whichever won would be a record its
        // caller never saw checked.
        if edits.iter().any(|edit| edit.path == path) {
            return Err(ApplyError::Caller(anyhow!(
                "{path} is named twice in one batch; a batch writes each record once"
            )));
        }
        // A name the file system cannot hold fails at the disk with the server's own path in
        // the error; it is the caller's path that is wrong, so it is refused here, before the
        // tree is touched.
        if let Some(finding) = too_long(&path) {
            refused.push(finding);
        }
        // The caller's value is not quoted: it is not a hash, so it may be anything at all.
        if expect.is_some_and(|expect| !names_a_record_state(expect)) {
            return Err(ApplyError::Caller(anyhow!(
                "the expect_sha256 of {path} is neither 64 lowercase hexadecimal digits nor \
                 `{ABSENT}`: name the sha256 `ctx record show --json` gave for the record, or \
                 `{ABSENT}` when there was none"
            )));
        }
        // A delete removes a record, so the text its writer read is never `absent`: a change
        // that names it would delete nothing, or be answered as written for a file that was
        // never there.
        if content.is_none() && expect == Some(ABSENT) {
            return Err(ApplyError::Caller(anyhow!(
                "the expect_sha256 of {path} is `{ABSENT}`, but a delete removes a record: name \
                 the sha256 `ctx record show --json` gave for the record it removes"
            )));
        }
        edits.push(Edit {
            path,
            content: content.map(std::borrow::Cow::Borrowed),
            expect,
            kept: Vec::new(),
        });
    }
    Ok((edits, refused))
}

/// The paths of `edits` whose record is no longer what its writer read, as `held` has it:
/// a file whose [`sha256_hex`] is not the one expected, a file where
/// [`ABSENT`] was expected, or no file where a hash was. A request each of whose files already
/// holds the text it writes, and of whose deletes no file is left, is not stale: it is the same
/// write sent again after it landed ([`sent_again`]), and has nothing left to change. A request
/// that would change any file is checked against every expectation it names, so a batch that
/// holds one record another writer already wrote is still refused whole.
fn stale_paths(edits: &[Edit<'_>], held: &[Option<Vec<u8>>]) -> Vec<String> {
    if edits.iter().all(|edit| edit.expect.is_none()) || sent_again(edits, held) {
        return Vec::new();
    }
    edits
        .iter()
        .zip(held)
        .filter(|(edit, held)| {
            edit.expect.is_some_and(|expect| {
                held.as_deref()
                    .map_or_else(|| ABSENT.to_owned(), sha256_hex)
                    != expect
            })
        })
        .map(|(edit, _)| edit.path.clone())
        .collect()
}

/// Whether every file of `edits` already is what the write leaves, as `held` has it: each put's
/// file holds its text, and no file is left where a delete removes one.
fn sent_again(edits: &[Edit<'_>], held: &[Option<Vec<u8>>]) -> bool {
    edits
        .iter()
        .zip(held)
        .all(|(edit, held)| held.as_deref() == edit.content.as_deref().map(str::as_bytes))
}

/// [`Applied::Stale`] for each record of `edits` whose writer named the text it read and that
/// a commit between `before` and `upstream`, the remote's `main` as the last fetch found it,
/// changed, or `None` when there is none. The writer never read what that commit wrote, so its
/// write is stale however cleanly git would join the two. The clone is put on `upstream`, which
/// the remote has published, so the server serves what the writer is to read again.
fn stale_upstream(
    repo: &Repo,
    tree: &mut Context,
    root: &Path,
    before: &str,
    upstream: &str,
    edits: &[Edit<'_>],
) -> Result<Option<Applied>, ApplyError> {
    let guarded: Vec<String> = edits
        .iter()
        .filter(|edit| edit.expect.is_some())
        .map(|edit| edit.path.clone())
        .collect();
    let changed = repo.changed_between(before, upstream, &guarded)?;
    if changed.is_empty() {
        return Ok(None);
    }
    repo.reset_to(upstream)?;
    *tree = Context::open(root)?;
    Ok(Some(Applied::Stale(changed)))
}

/// The findings that refuse `edits` before anything is written, `paths` their record paths. A
/// put below a file, or onto a directory, would fail at the disk: the parts of the path that
/// exist decide it, and so do the other records of the batch. No commit takes a file at a path
/// git ignores, no rollback removes it, and the tree does not load it, so nothing would check
/// it: such a put is refused before it is written, which also leaves alone any file somebody
/// keeps there, and such a delete is the caller's error.
fn refused_before_writing(
    repo: &Repo,
    root: &Path,
    edits: &[Edit<'_>],
    paths: &[String],
) -> Result<Vec<Finding>, ApplyError> {
    let blocked: Vec<Finding> = edits
        .iter()
        .filter(|edit| edit.content.is_some())
        .filter_map(|edit| in_the_way(root, &edit.path, paths))
        .collect();
    if !blocked.is_empty() {
        return Ok(blocked);
    }
    let mut ignored = Vec::new();
    for edit in edits {
        if !repo.ignores(&edit.path)? {
            continue;
        }
        if edit.content.is_none() {
            return Err(ApplyError::Caller(anyhow!(
                "{} is not a record in this tree: git ignores it",
                edit.path
            )));
        }
        ignored.push(unloaded(&edit.path));
    }
    Ok(ignored)
}

fn read_held(absolutes: &[PathBuf]) -> Result<Vec<Option<Vec<u8>>>, ApplyError> {
    absolutes
        .iter()
        .map(|absolute| match std::fs::read(absolute) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ApplyError::Server(
                anyhow::Error::new(error).context(format!("reading {}", absolute.display())),
            )),
        })
        .collect()
}

fn settle_edits<'a>(edits: &[Edit<'a>], held: &[Option<Vec<u8>>]) -> Vec<Edit<'a>> {
    let mut settled = edits.to_vec();
    for (edit, bytes) in settled.iter_mut().zip(held) {
        if let (Some(sent), Some(stored)) = (
            edit.content.as_deref(),
            bytes.as_deref().and_then(|b| std::str::from_utf8(b).ok()),
        ) {
            let result = super::noop::settle(stored, sent);
            let text = match result.text {
                std::borrow::Cow::Owned(text) => Some(text),
                std::borrow::Cow::Borrowed(_) => None,
            };
            edit.kept = result.kept;
            if let Some(text) = text {
                edit.content = Some(std::borrow::Cow::Owned(text));
            }
        }
    }
    settled
}

/// The body of one write, from the first change on disk to the push that publishes it.
///
/// The tree with this write in it is a candidate until the write is published, and the server
/// goes on serving `tree` meanwhile: a write that is refused, or whose rollback fails, never
/// reaches a reader. `tree` is read again from disk only once the clone is back where the
/// write found it.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one write's whole context; splitting it would hide the order of the steps"
)]
fn attempt(
    shared: &Shared,
    repo: &Repo,
    tree: &mut Context,
    root: &Path,
    edits: &[Edit<'_>],
    caller: &Caller,
    change: &Change,
    before: &str,
    session: &str,
    retries: &mut Retries,
) -> Result<Applied, ApplyError> {
    // A path through a symbolic link is refused before git is asked anything about it: git
    // will not answer for a path beyond a link.
    let absolutes = edits
        .iter()
        .map(|edit| inside_the_tree(root, &edit.path).map_err(ApplyError::Caller))
        .collect::<Result<Vec<PathBuf>, ApplyError>>()?;
    let paths: Vec<String> = edits.iter().map(|edit| edit.path.clone()).collect();
    // A put below a file, onto a directory or at a path git ignores is refused before anything
    // is written.
    let refused = refused_before_writing(repo, root, edits, &paths)?;
    if !refused.is_empty() {
        *tree = Context::open(root)?;
        return Ok(Applied::Refused(refused));
    }
    let held = read_held(&absolutes)?;
    let settled = settle_edits(edits, &held);
    let edits = settled.as_slice();
    // The clone holds `main` as the pull found it, so a record whose writer read another text
    // than this one is stale. The tree served is read again, so the writer reads it anew.
    let stale = stale_paths(edits, &held);
    if !stale.is_empty() {
        *tree = Context::open(root)?;
        return Ok(Applied::Stale(stale));
    }
    let report_base_error = |error: &anyhow::Error| {
        eprintln!(
            "write check base could not load: {}",
            one_line(&shared.hide_paths(&format!("{error:#}")))
        );
    };
    let base = cached_structure(&shared.findings_cache, root, before, &report_base_error)?;
    // A refused repair restores an unreadable base; keep the last readable served snapshot.
    let base_unreadable = base.is_none();
    let added = added_paths(edits, &absolutes);
    // A change sent again after it landed finds each file as it leaves it: a guarded delete
    // whose file is already gone has nothing left to remove. An unguarded delete of no file is
    // still refused by `apply_to_disk`, as it was.
    let landed = sent_again(edits, &held);
    for (edit, absolute) in edits.iter().zip(&absolutes) {
        if landed && edit.content.is_none() && edit.expect.is_some() {
            continue;
        }
        apply_to_disk(absolute, edit)?;
    }
    let mut candidate = Context::open(root)?;
    let warned_ingest_notes = warn_ingest_notes(&candidate);
    protect_ingest_notes(&candidate, edits)?;

    let checked = check(&candidate, edits, base_of(base.as_deref()), &added)?;
    if !checked.findings.is_empty() {
        repo.reset_to(before)?;
        if !base_unreadable {
            *tree = Context::open(root)?;
        }
        return Ok(Applied::Refused(checked.findings));
    }
    let mut candidate_structure = checked.structure;
    // A put that leaves each file as `main` has it — the retry of a write whose answer was
    // lost, or was "unknown" — has nothing to commit: its records are already published, in
    // the commit the clone is on.
    if repo.uncommitted()?.is_empty() {
        *tree = candidate;
        return Ok(Applied::Committed(Committed {
            commit: before.to_owned(),
            changes: sent_again_changes(edits, &held),
        }));
    }

    let author = Author {
        name: caller.name.clone(),
        email: caller.email.clone(),
    };
    let message = commit_message(change, &paths, session);
    let mut commit = repo.commit(&paths, &message, &author)?;
    let mut diff = record_diff(repo, before)?;

    // The lease is checked once more right before each push (`publish`): another copy may take
    // it over 30 seconds after the last check this copy passed, and a push is bounded to less
    // than that (`git::NETWORK_TIMEOUT`), so a push that lands, lands while this copy still
    // holds it. A failed check is undone like any other failure, before the caller is answered.
    if let Some(why) = publish(shared, repo, retries)? {
        // The remote's `main` the rebase replays this write onto, named while `HEAD` is still
        // on the branch: a rebase that stops part-way leaves it detached.
        let upstream = repo.remote_branch()?;
        let guard = |tree: &mut Context| stale_upstream(repo, tree, root, before, &upstream, edits);
        if let Err(error) = repo.pull_rebase(&author) {
            if !repo.rebase_in_progress() {
                // No rebase started: the pull never reached the remote, or failed before it
                // replayed anything. That is the server's trouble, not a race the caller lost,
                // and `apply` puts the clone back.
                return Err(ApplyError::Server(
                    error.context("rebasing the write onto the newer main"),
                ));
            }
            // A guarded record a commit on the newer main changed is stale, whether or not
            // the rebase could have joined the two.
            if let Some(stale) = guard(tree)? {
                return Ok(stale);
            }
            // A record a person edited on GitHub and this write touch the same lines. git
            // stopped part-way through the rebase and is waiting for a person, which no
            // caller of this server can be: the clone goes back to where this write found
            // it, and the caller is told it lost the race rather than that the server broke.
            let why = format!(
                "the write was rebased onto a newer main and conflicted ({why}): {error:#}"
            );
            repo.reset_to(before)?;
            *tree = Context::open(root)?;
            return Ok(Applied::Conflict(why));
        }
        if let Some(stale) = guard(tree)? {
            return Ok(stale);
        }
        let rebased = repo.head()?;
        // The base is the tree the rebase put this write on, so a finding the newer main
        // brought is not this write's.
        let base = repo.run(&["rev-parse", &upstream])?;
        let on_upstream = cached_structure_at(
            &shared.findings_cache,
            repo,
            root,
            &base,
            &rebased,
            &report_base_error,
        )?;
        candidate = Context::open(root)?;
        if !warned_ingest_notes {
            warn_ingest_notes(&candidate);
        }
        protect_ingest_notes(&candidate, edits)?;
        let checked = check(&candidate, edits, base_of(on_upstream.as_deref()), &added)?;
        if !checked.findings.is_empty() {
            // The rebase put this write on a tree it no longer fits. Leave `main` as the
            // remote has it and tell the caller what broke.
            repo.reset_to(before)?;
            if !base_unreadable {
                *tree = Context::open(root)?;
            }
            return Ok(Applied::Refused(checked.findings));
        }
        candidate_structure = checked.structure;
        commit = repo.head()?;
        diff = record_diff(repo, "refs/remotes/origin/main")?;
        if let Some(why) = publish(shared, repo, retries)? {
            if let Some(stale) = guard(tree)? {
                return Ok(stale);
            }
            repo.reset_to(before)?;
            *tree = Context::open(root)?;
            return Ok(Applied::Conflict(why));
        }
    }
    // The candidate is the published commit's tree, including ctx.toml: the write changed only
    // the files it names, and the clone held nothing else the remote lacks. Its findings match
    // a disk load while the ignore rules outside that commit remain unchanged.
    remember_structure(&shared.findings_cache, &commit, candidate_structure);
    *tree = candidate;
    Ok(Applied::Committed(Committed {
        commit,
        changes: record_content_changes(edits, &diff),
    }))
}

/// The base [`check`] compares a write with: the structural findings of the tree it starts
/// from, or [`Base::Unreadable`] when that tree did not load.
fn base_of(structure: Option<&Structure>) -> Base<'_> {
    structure.map_or(Base::Unreadable, Base::Known)
}

#[cfg(test)]
thread_local! {
    static BASE_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The structural findings of the tree at `commit`, which the clone at `root` holds: from the
/// cache when it holds that commit's, and otherwise loaded from disk and cached. `None`, after
/// `report_error`, when the tree does not load.
fn cached_structure(
    cache: &FindingsCache,
    root: &Path,
    commit: &str,
    report_error: &impl Fn(&anyhow::Error),
) -> Result<Option<Arc<Structure>>> {
    let mut cached = unpoisoned(cache);
    if let Some((key, found)) = cached.as_ref() {
        if key == commit {
            return Ok(Some(Arc::clone(found)));
        }
    }
    let context = match Context::open(root) {
        Ok(context) => context,
        Err(error) => {
            report_error(&error);
            return Ok(None);
        }
    };
    let found = Arc::new(structure(&sweep::run(&context.tree)?));
    #[cfg(test)]
    BASE_LOADS.with(|loads| loads.set(loads.get() + 1));
    *cached = Some((commit.to_owned(), Arc::clone(&found)));
    Ok(Some(found))
}

/// Keeps `found`, the structural findings of the tree at `commit`, as the next write's base.
fn remember_structure(cache: &FindingsCache, commit: &str, found: Structure) {
    *unpoisoned(cache) = Some((commit.to_owned(), Arc::new(found)));
}

fn added_paths(edits: &[Edit<'_>], absolutes: &[PathBuf]) -> Vec<String> {
    edits
        .iter()
        .zip(absolutes)
        .filter(|(edit, absolute)| {
            edit.content.is_some() && std::fs::symlink_metadata(absolute).is_err()
        })
        .map(|(edit, _)| edit.path.clone())
        .collect()
}

/// [`cached_structure`] for `base`, a commit the clone is not on: the clone goes to it to load
/// it when the cache does not hold it, and back to `back_to` after.
fn cached_structure_at(
    cache: &FindingsCache,
    repo: &Repo,
    root: &Path,
    base: &str,
    back_to: &str,
    report_error: &impl Fn(&anyhow::Error),
) -> Result<Option<Arc<Structure>>, ApplyError> {
    if let Some(found) = unpoisoned(cache)
        .as_ref()
        .and_then(|(key, found)| (key == base).then(|| Arc::clone(found)))
    {
        return Ok(Some(found));
    }
    repo.reset_to(base)?;
    let result = cached_structure(cache, root, base, report_error);
    repo.reset_to(back_to)?;
    Ok(result?)
}

fn record_diff(repo: &Repo, base: &str) -> Result<String> {
    repo.run(&[
        "diff",
        "--raw",
        "--abbrev=64",
        "--no-renames",
        "-z",
        base,
        "HEAD",
        "--",
    ])
}

fn record_content_changes(edits: &[Edit<'_>], diff: &str) -> Vec<RecordChange> {
    // Raw diff pairs each header with a NUL-separated path. Compare blob IDs, not modes.
    let mut fields = diff.split_terminator('\0');
    let modified: HashSet<&str> = std::iter::from_fn(|| Some((fields.next()?, fields.next()?)))
        .filter_map(|(header, path)| {
            let mut header = header.split_ascii_whitespace();
            let before = header.nth(2)?;
            let after = header.next()?;
            (before != after).then_some(path)
        })
        .collect();
    edits
        .iter()
        .map(|edit| RecordChange {
            changed: modified.contains(edit.path.as_str()),
            path: edit.path.clone(),
            kept: edit.kept.iter().map(|kind| (*kind).to_owned()).collect(),
        })
        .collect()
}

/// The change evidence of a write that committed nothing because each file already is what it
/// leaves. A record whose writer read a text other than the one it now holds was changed by
/// this very write, sent before and answered too late: it reads `changed`, marked
/// `sent-again`, as the first answer would have, since the runner counts the records a session
/// changed from this evidence. A record that already held the text its writer read and writes
/// was not changed, and says so.
fn sent_again_changes(edits: &[Edit<'_>], held: &[Option<Vec<u8>>]) -> Vec<RecordChange> {
    let mut changes = record_content_changes(edits, "");
    for ((change, edit), held) in changes.iter_mut().zip(edits).zip(held) {
        let read_another = edit.expect.is_some_and(|expect| {
            held.as_deref()
                .map_or_else(|| ABSENT.to_owned(), sha256_hex)
                != expect
        });
        if read_another {
            change.changed = true;
            change.kept.push(SENT_AGAIN.to_owned());
        }
    }
    changes
}

/// What a record's change evidence names in `kept` when a resend found it already written.
const SENT_AGAIN: &str = "sent-again";

/// The message of the commit that publishes a write. Its subject names the one record it
/// changes, or how many records a batch puts, which the body lists; the session is the last
/// paragraph, a trailer.
fn commit_message(change: &Change, paths: &[String], session: &str) -> String {
    match paths {
        [path] => format!("{} {path}\n\nSession: {session}", change.verb()),
        _ => format!(
            "{} {} records\n\n{}\n\nSession: {session}",
            change.verb(),
            paths.len(),
            paths.join("\n")
        ),
    }
}

/// Pushes, and returns the remote's refusal when it moved on.
///
/// A push whose outcome nobody can tell is an error, and goes back the way every failed
/// write does: the clone returns to where the write found it. If the commit did land, the
/// clone's next pull takes it back, so neither answer loses it.
///
/// A push that failed on the remote's side, after which the remote does not hold the commit,
/// is made again after [`PUSH_PAUSE`], while the write has [`Retries`] left, each a line on
/// standard error. Each is the same push of the same commit: nothing in the clone changes
/// between them. Each asks the remote again what it holds, as every push does: a remote that
/// took the commit after all answers the push as one it already holds, or git refuses it and
/// [`Repo::push`] finds the commit on the remote, and either is [`Push::Pushed`].
fn publish(
    shared: &Shared,
    repo: &Repo,
    retries: &mut Retries,
) -> Result<Option<String>, ApplyError> {
    // Why the push before this one failed on the remote's side, when this one is a retry.
    let mut failed: Option<String> = None;
    loop {
        shared.hold_lease().map_err(ApplyError::Unheld)?;
        if let Some(why) = failed.take() {
            // After the pause and the lease check, which can take a while, and right before
            // the push it would make.
            if retries.started.elapsed() >= RETRY_DEADLINE {
                return Err(ApplyError::RemoteFailed(why));
            }
            eprintln!("{}", retry_line(retries.made, &why));
        }
        match repo.push()? {
            Push::Pushed => return Ok(None),
            Push::Rejected(why) => return Ok(Some(why)),
            Push::Unknown(why) => return Err(ApplyError::Unknown(why)),
            Push::RemoteFailed(why) if retries.made < PUSH_RETRIES => {
                retries.made += 1;
                failed = Some(why);
                std::thread::sleep(PUSH_PAUSE);
            }
            Push::RemoteFailed(why) => return Err(ApplyError::RemoteFailed(why)),
        }
    }
}

/// The line [`publish`] prints right before it makes a push again, the `retry`th time, one
/// line as [`one_line`] makes it: `push retried (<retry> of 2, after 2 s): <why>`, where `why`
/// says the remote does not hold the commit and what git printed for the push before. It is
/// short ahead of `why`, so the line's 300 characters reach git's own line for the ref. It
/// does not start `write failed:`, which an alert matches: the write may still land.
fn retry_line(retry: u32, why: &str) -> String {
    one_line(&format!(
        "push retried ({retry} of {PUSH_RETRIES}, after {} s): {why}",
        PUSH_PAUSE.as_secs()
    ))
}

/// Writes or removes one record file, at `absolute`, which [`inside_the_tree`] returned for
/// the edit's path.
fn apply_to_disk(absolute: &Path, edit: &Edit<'_>) -> Result<(), ApplyError> {
    if let Some(content) = &edit.content {
        if let Some(parent) = absolute.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(absolute, content.as_bytes())
            .with_context(|| format!("writing {}", absolute.display()))?;
        return Ok(());
    }
    if !absolute.is_file() {
        return Err(ApplyError::Caller(anyhow!(
            "{} is not a record in this tree",
            edit.path
        )));
    }
    std::fs::remove_file(absolute).with_context(|| format!("removing {}", absolute.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use anyhow::{Context as _, Result};

    use super::super::validation::Key;
    use super::cached_structure;

    #[test]
    fn the_findings_cache_reuses_only_the_matching_commit() -> Result<()> {
        let root = std::env::temp_dir().join(format!("ctx-findings-cache-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("ctx.toml"), "version = 1\nid = \"cache-test\"\n")?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        std::fs::write(root.join("orphan.md"), "# Orphan\n\n[[nowhere]]\n")?;
        let cache = Mutex::new(None);
        let ignore_error = |_: &anyhow::Error| {};
        let initial =
            cached_structure(&cache, &root, "first", &ignore_error)?.context("initial base")?;
        std::fs::remove_dir_all(&root)?;
        let same =
            cached_structure(&cache, &root, "first", &ignore_error)?.context("cached base")?;
        let changed = cached_structure(&cache, &root, "second", &ignore_error)?;

        assert!(initial.contains(&Key::Orphan("orphan.md".to_owned())));
        assert!(initial.contains(&Key::Gap {
            from: "orphan.md".to_owned(),
            target: "nowhere".to_owned()
        }));
        assert!(std::sync::Arc::ptr_eq(&initial, &same));
        assert!(
            changed.is_none(),
            "a different commit must reload from disk"
        );
        Ok(())
    }

    /// A delete in a change removes a record, so one that expects `absent` is the caller's
    /// error, refused before the tree is touched. Control: the same change with the record's
    /// hash is taken, and a put in it that expects `absent` is too.
    #[test]
    fn a_delete_that_expects_absent_is_refused_and_a_hashed_one_is_taken() -> Result<()> {
        use super::{edits, ApplyError, Change};
        use crate::protocol::{DeleteFile, RecordFile, ABSENT};

        let change = |delete: &str| Change::Together {
            deletes: vec![DeleteFile {
                expect_sha256: delete.to_owned(),
                path: "decisions/gone.md".to_owned(),
            }],
            puts: vec![RecordFile {
                content: "---\ntype: index\n---\n# New\n".to_owned(),
                expect_sha256: Some(ABSENT.to_owned()),
                path: "decisions/new.md".to_owned(),
            }],
        };
        let refused = match edits(&change(ABSENT)) {
            Err(ApplyError::Caller(error)) => format!("{error:#}"),
            Err(_) => anyhow::bail!("a delete expecting absent failed as no caller error"),
            Ok(_) => anyhow::bail!("a delete expecting absent was taken"),
        };
        assert!(refused.contains("a delete removes a record"), "{refused}");
        let hashed = change(&"0".repeat(64));
        let (taken, findings) =
            edits(&hashed).map_err(|_| anyhow::anyhow!("a delete naming a hash was refused"))?;
        assert_eq!(taken.len(), 2);
        assert!(findings.is_empty());
        Ok(())
    }

    /// Runs `body` on a fresh root in a child of this test process, `test` the test's name,
    /// whose environment names that root's own state and data directories and no lease bucket:
    /// the base-load counter is the child's own.
    fn in_a_child(test: &str, body: fn(&std::path::Path) -> Result<()>) -> Result<()> {
        const CHILD: &str = "CTX_CACHE_TEST_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            return body(std::path::Path::new(&root));
        }
        let name = test.rsplit("::").next().unwrap_or(test);
        let root = std::env::temp_dir().join(format!("ctx-cache-{name}-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, &root)
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env_remove("CTX_LEASE_BUCKET")
            .env_remove("K_SERVICE")
            .output()?;
        std::fs::remove_dir_all(&root)?;
        anyhow::ensure!(
            output.status.success(),
            "child failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// A clone of a bare remote under `root` whose `main` holds `ctx.toml`, a rules page that
    /// links `index.md`, and `files`, served by a [`Shared`](super::Shared).
    fn seeded(root: &std::path::Path, files: &[(&str, &str)]) -> Result<super::Shared> {
        let git = |directory: &std::path::Path, args: &[&str]| -> Result<()> {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(directory)
                .args(args)
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "git failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        git(
            root,
            &["init", "--bare", "--initial-branch=main", "remote.git"],
        )?;
        git(root, &["clone", "--quiet", "remote.git", "tree"])?;
        let tree = root.join("tree");
        std::fs::write(tree.join("ctx.toml"), "version = 1\nid = \"cache-test\"\n")?;
        std::fs::write(
            tree.join("rules.md"),
            "---\ntype: rules\n---\n# Rules\n\n[[index]]\n",
        )?;
        for (path, content) in files {
            std::fs::write(tree.join(path), content)?;
        }
        git(&tree, &["add", "."])?;
        git(
            &tree,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "seed",
            ],
        )?;
        git(&tree, &["push", "--quiet", "-u", "origin", "main"])?;
        super::Shared::new(crate::context::Context::open(&tree)?)
    }

    fn ada() -> crate::server::identity::Caller {
        crate::server::identity::Caller {
            name: "Ada".to_owned(),
            email: "ada@example.com".to_owned(),
            via: crate::server::identity::Via::Local,
        }
    }

    /// Applies `change` and fails unless it committed.
    fn committed(shared: &super::Shared, change: &super::Change) -> Result<()> {
        let result = super::apply(
            shared,
            &ada(),
            change,
            "cache-test",
            std::time::Instant::now(),
            None,
        );
        anyhow::ensure!(
            matches!(result, Ok(super::Applied::Committed(_))),
            "the write did not commit"
        );
        Ok(())
    }

    #[test]
    fn two_consecutive_puts_load_the_base_only_once() -> Result<()> {
        in_a_child(
            "server::write::transaction::tests::two_consecutive_puts_load_the_base_only_once",
            two_puts_in,
        )
    }

    fn two_puts_in(root: &std::path::Path) -> Result<()> {
        use super::{Change, BASE_LOADS};
        use crate::protocol::RecordFile;

        let shared = seeded(
            root,
            &[(
                "index.md",
                "---\ntype: index\n---\n# Index\n\n[[first]]\n[[second]]\n",
            )],
        )?;
        BASE_LOADS.with(|loads| loads.set(0));
        for path in ["first.md", "second.md"] {
            let change = Change::Put(vec![RecordFile {
                path: path.to_owned(),
                content: "---\ntype: index\n---\n# Record\n".to_owned(),
                expect_sha256: None,
            }]);
            committed(&shared, &change)?;
        }
        let loads = BASE_LOADS.with(std::cell::Cell::get);
        assert_eq!(loads, 1, "two consecutive puts must load their base once");
        Ok(())
    }

    /// Every write is checked against the findings of the tree it starts from, a delete's too,
    /// and those findings come from one cache keyed by commit: the delete loads its base once,
    /// and the put after it reads the findings the delete's commit left, loading nothing.
    #[test]
    fn the_base_findings_come_from_the_cache_on_the_second_write() -> Result<()> {
        in_a_child(
            "server::write::transaction::tests::the_base_findings_come_from_the_cache_on_the_second_write",
            delete_then_put_in,
        )
    }

    fn delete_then_put_in(root: &std::path::Path) -> Result<()> {
        use super::{Change, BASE_LOADS};
        use crate::protocol::RecordFile;

        let shared = seeded(
            root,
            &[
                ("index.md", "---\ntype: index\n---\n# Index\n\n[[first]]\n"),
                ("first.md", "---\ntype: index\n---\n# First\n"),
                // Nothing links it, so deleting it leaves no finding behind.
                ("stray.md", "---\ntype: index\n---\n# Stray\n"),
            ],
        )?;
        BASE_LOADS.with(|loads| loads.set(0));
        committed(
            &shared,
            &Change::Delete {
                path: "stray.md".to_owned(),
            },
        )?;
        committed(
            &shared,
            &Change::Put(vec![RecordFile {
                path: "first.md".to_owned(),
                content: "---\ntype: index\n---\n# First, again\n".to_owned(),
                expect_sha256: None,
            }]),
        )?;
        let loads = BASE_LOADS.with(std::cell::Cell::get);
        assert_eq!(
            loads, 1,
            "the delete must load its base once, and the put after it read the findings the \
             delete's commit left"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a production-size tree named by CTX_TIMING_TREE"]
    fn findings_cache_warm_and_cold_load_time() -> Result<()> {
        let root = std::env::var_os("CTX_TIMING_TREE")
            .context("CTX_TIMING_TREE must name the tree to measure")?;
        let root = std::path::Path::new(&root);
        let records = crate::context::Context::open(root)?.tree.docs.len();
        assert!(records > 0, "the timing tree loaded no records");
        let cache = Mutex::new(None);
        let ignore_error = |_: &anyhow::Error| {};
        let mut cold = Vec::new();
        let mut warm = Vec::new();
        for iteration in 0..5 {
            let commit = format!("commit-{iteration}");
            let start = std::time::Instant::now();
            let loaded =
                cached_structure(&cache, root, &commit, &ignore_error)?.context("cold base")?;
            cold.push(start.elapsed());
            let start = std::time::Instant::now();
            let reused =
                cached_structure(&cache, root, &commit, &ignore_error)?.context("warm base")?;
            warm.push(start.elapsed());
            assert!(std::sync::Arc::ptr_eq(&loaded, &reused));
        }
        cold.sort_unstable();
        warm.sort_unstable();
        let cold = cold.get(2).context("cold timing median")?;
        let warm = warm.get(2).context("warm timing median")?;
        println!(
            "{records} records; cold base median {:.6} ms; warm base median {:.6} ms",
            cold.as_secs_f64() * 1000.0,
            warm.as_secs_f64() * 1000.0
        );
        Ok(())
    }
}
