//! Validation of records, paths and credentials before a write commits.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::config::RULES_FILE;
use crate::context::Context;
use crate::protocol::Finding;
use crate::redact::{credentials_in, redacted};
use crate::resolve;
use crate::sweep;
use crate::tree::{wikilinks, Doc, Resolution, Tree};

use super::{Change, Edit};

/// The absolute path a write touches, refused when any part of it is a symbolic link.
///
/// [`record_path`](crate::tree::record_path) keeps a path inside the tree by its text. That is
/// not enough on its own: a symbolic link committed to `main` under a `.md` name would send the
/// write wherever it points, and the server runs as root in its container. Every existing
/// component is checked, so neither the file nor a directory on the way to it can redirect the
/// write.
pub(super) fn inside_the_tree(root: &Path, path: &str) -> Result<PathBuf> {
    let mut absolute = root.to_path_buf();
    for part in Path::new(path).components() {
        let std::path::Component::Normal(name) = part else {
            bail!("{path} is not a record path");
        };
        absolute.push(name);
        let Ok(metadata) = std::fs::symlink_metadata(&absolute) else {
            // Nothing is there yet, so nothing redirects the write. A directory this write
            // creates is created by this server and is not a link.
            continue;
        };
        if metadata.file_type().is_symlink() {
            bail!("{path} leads through a symbolic link, which is not part of this tree");
        }
    }
    Ok(absolute)
}

pub(super) struct Checked {
    pub findings: Vec<Finding>,
    pub orphans: Vec<String>,
}

#[derive(Clone, Copy)]
pub(super) enum OrphanBase<'a> {
    Known(&'a HashSet<String>),
    Unreadable,
}

/// Every reason the files a write changes would fail `ctx sweep` or `ctx cite verify`.
///
/// A put may add no orphan: a record that `ctx sweep` reports under ORPHANS in the tree with
/// the write in it, and did not report in the tree the write starts from. Both sets come from
/// the sweep's orphan rule over trees loaded from disk. If the before tree cannot load, only
/// newly added paths are checked for orphans so an unreadable record can be repaired. A record
/// and its linking page can go in one batch. A delete is not checked: it adds no record, and
/// checking it would prevent removing either of two records that link each other.
///
/// The per-path checks match findings by the written paths, so a path the tree does not load
/// as a record would pass them by finding nothing. A put is therefore refused unless each
/// file it writes is in the loaded tree. A delete removes a record instead of adding one, so
/// it has nothing left to load.
///
/// The tree holds every file of the write, so a link from one record of a batch to another
/// finds its target, and the sweep runs once for the whole write.
pub(super) fn check(
    context: &Context,
    edits: &[Edit<'_>],
    orphaned_before: Option<OrphanBase<'_>>,
    added: &[String],
) -> Result<Checked> {
    let loaded = |path: &str| {
        context
            .tree
            .docs
            .iter()
            .any(|document| document.rel == Path::new(path))
    };
    let unloadable: Vec<Finding> = edits
        .iter()
        .filter(|edit| edit.content.is_some() && !loaded(&edit.path))
        .map(|edit| unloaded(&edit.path))
        .collect();
    if !unloadable.is_empty() {
        return Ok(Checked {
            findings: unloadable,
            orphans: Vec::new(),
        });
    }
    let sweep = sweep::run(&context.tree)?;
    let mut findings = rules_findings(&sweep);
    for edit in edits {
        findings.extend(structural_findings(&sweep, &edit.path));
    }
    if let Some(before) = orphaned_before {
        findings.extend(orphan_findings(
            &context.tree,
            &sweep.orphans,
            before,
            edits,
            added,
        ));
    }
    let written: Vec<&Doc> = context
        .tree
        .docs
        .iter()
        .filter(|document| {
            edits
                .iter()
                .any(|edit| document.rel == Path::new(&edit.path))
        })
        .collect();
    let verification = resolve::verify_documents(context, &written, false)?;
    // A record can carry many quotes from one source, so a quote finding names the record's
    // line it is on, and says how a writer finds the words that do hold.
    for broken in verification.broken {
        findings.push(Finding {
            kind: "quote".to_owned(),
            path: broken.file,
            detail: format!(
                "line {}: {} — {}; copy the quote word for word from `ctx resolve {}`, citing \
                 the pointer exactly as the window's records.jsonl gives it",
                broken.line, broken.pointer, broken.why, broken.pointer
            ),
        });
    }
    // The server is the one writer: a quote it cannot check must not be committed as if it
    // were. A read command only reports an unchecked quote, but a committed record whose quote
    // nothing verified is indistinguishable afterwards from one that was verified.
    for unchecked in verification.unchecked {
        findings.push(Finding {
            kind: "unchecked".to_owned(),
            path: unchecked.file,
            detail: format!("{} — {}", unchecked.pointer, unchecked.why),
        });
    }
    Ok(Checked {
        findings,
        orphans: sweep.orphans,
    })
}

fn orphan_findings(
    tree: &Tree,
    after: &[String],
    before: OrphanBase<'_>,
    edits: &[Edit<'_>],
    added: &[String],
) -> Vec<Finding> {
    after
        .iter()
        .filter(|path| match before {
            OrphanBase::Known(before) => !before.contains(*path),
            OrphanBase::Unreadable => added.contains(*path),
        })
        .map(|path| {
            let unreachable = tree.docs.iter().enumerate().find(|(_, doc)| doc.rel == Path::new(path)).and_then(|(position, doc)| {
                let ordinary = format!("[[{path}]]");
                let resolution = wikilinks(&ordinary).first().map(|link| tree.resolve(doc, &link.target));
                if matches!(&resolution, Some(Resolution::Found(found)) if *found == position) {
                    return None;
                }
                let ambiguous = match resolution {
                    Some(Resolution::Ambiguous(positions)) if positions.contains(&position) => Some(positions),
                    _ => None,
                };
                if let Some(positions) = ambiguous {
                    let matches: Vec<String> = positions
                        .iter()
                        .filter_map(|&position| tree.docs.get(position))
                        .map(|candidate| candidate.rel.to_string_lossy().into_owned())
                        .collect();
                    let added_matches: Vec<&str> = matches
                        .iter()
                        .filter(|candidate| added.contains(candidate))
                        .map(String::as_str)
                        .collect();
                    if !added_matches.is_empty() {
                        let choice = if added_matches.len() == 1 { "Give" } else { "Give one of" };
                        return Some(format!(
                            "no page links to {path} once this write is in, so `ctx sweep` would report it under ORPHANS. The ordinary link to it, `[[{path}]]`, is ambiguous because a folder note shares its stem: it matches {}. {choice} {}, which this write adds, another file name, change every link to it in this call, and write the call again.",
                            matches.join(", "),
                            added_matches.join(" and ")
                        ));
                    }
                }
                if edits.iter().any(|edit| edit.path == *path && edit.content.is_some()) {
                    Some(format!(
                        "no page links to {path} once this write is in, so `ctx sweep` would report it under ORPHANS. The ordinary link `[[{path}]]` does not reach that record. Give {path} another file name, update its links, and write the call again."
                    ))
                } else {
                    Some(format!(
                        "no page links to {path} once this write is in, so `ctx sweep` would report it under ORPHANS. This write does not write {path}, and the ordinary link `[[{path}]]` does not reach it. Keep a working link or give a colliding record another file name."
                    ))
                }
            });
            let detail = if let Some(unreachable) = unreachable {
                unreachable
            } else if edits.iter().any(|edit| edit.path == *path && edit.content.is_some()) {
                format!(
                    "no page links to {path} once this write is in, so `ctx sweep` would report it under ORPHANS. Write it in the same call as a page that links it by its full path, `[[{path}]]`: one `ctx record put --batch -` (or one `ctx_record_put` call) that holds {path} and the whole text of that page, with the `sha256` that `ctx record show --json` gave for it."
                )
            } else {
                format!(
                    "no page links to {path} once this write is in, so `ctx sweep` would report it under ORPHANS. This write does not write {path}: a page of this write took out its link, or a new record of this write took the name a page links it by. Keep that link, choose another file name, or link it by its full path, `[[{path}]]`, from a page of the same call."
                )
            };
            Finding {
                kind: "orphan".to_owned(),
                path: path.clone(),
                detail,
            }
        })
        .collect()
}

/// The finding for a put to a path this tree does not load as a record.
pub(super) fn unloaded(path: &str) -> Finding {
    Finding {
        kind: "not-a-record".to_owned(),
        path: path.to_owned(),
        detail: "this tree does not load the path as a record, so no check covers it".to_owned(),
    }
}

/// The longest file name, in bytes, that the file systems a clone lives on hold: `NAME_MAX` is
/// 255 on Linux's ext4, XFS, Btrfs, tmpfs and overlayfs alike.
const NAME_LIMIT: usize = 255;

/// The longest record path, in bytes. Linux takes a path of at most 4,096 bytes (`PATH_MAX`)
/// in one call, and the clone's own directory comes before the record path; this leaves it
/// room, and no record path is near it.
const PATH_LIMIT: usize = 1024;

/// The finding for a put or a delete whose path names a file no file system here can hold.
pub(super) fn too_long(path: &str) -> Option<Finding> {
    let why = if path.len() > PATH_LIMIT {
        format!(
            "the path is {} bytes long, and a record path is at most {PATH_LIMIT}",
            path.len()
        )
    } else {
        let longest = path.split('/').map(str::len).max().unwrap_or(0);
        if longest <= NAME_LIMIT {
            return None;
        }
        format!(
            "a name in the path is {longest} bytes long, and a file system holds names of at \
             most {NAME_LIMIT}"
        )
    };
    Some(Finding {
        kind: "not-a-record".to_owned(),
        path: path.to_owned(),
        detail: format!("no file can have this path: {why}"),
    })
}

/// The finding for a put whose path runs through a file, or ends at a directory: no record
/// file can be written there. Another record the same write puts counts as a file already
/// there, so `batch` is every path the write names.
pub(super) fn in_the_way(root: &Path, path: &str, batch: &[String]) -> Option<Finding> {
    let blocked = |why: String| Finding {
        kind: "not-a-record".to_owned(),
        path: path.to_owned(),
        detail: format!("no record file can be written here: {why}"),
    };
    if let Some(outer) = batch.iter().find(|other| {
        path.strip_prefix(other.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    }) {
        return Some(blocked(format!(
            "{outer} is another record of this write, so nothing can be written below it"
        )));
    }
    let parts: Vec<&str> = path.split('/').collect();
    let mut reached = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        reached.push(part);
        let Ok(metadata) = std::fs::symlink_metadata(&reached) else {
            // Nothing is there yet, so the rest of the path is this write's to make.
            return None;
        };
        let last = index + 1 == parts.len();
        let why = if last {
            metadata
                .is_dir()
                .then(|| "a directory is at this path".to_owned())
        } else {
            (!metadata.is_dir()).then(|| {
                format!(
                    "{} is a file, so nothing can be written below it",
                    parts.get(..=index).unwrap_or_default().join("/")
                )
            })
        };
        if let Some(why) = why {
            return Some(blocked(why));
        }
    }
    None
}

/// What `ctx sweep` found about this one path.
fn structural_findings(sweep: &sweep::Findings, path: &str) -> Vec<Finding> {
    let about = |kind: &str, detail: String| Finding {
        kind: kind.to_owned(),
        path: path.to_owned(),
        detail,
    };
    let mut findings = Vec::new();
    for gap in sweep.gaps.iter().filter(|gap| gap.from == path) {
        findings.push(about(
            "gap",
            format!(
                "the link {} has no file: write that record in the same call, or link a record \
                 that exists",
                gap.target
            ),
        ));
    }
    for ambiguous in sweep.ambiguous.iter().filter(|entry| entry.from == path) {
        findings.push(about(
            "ambiguous",
            format!(
                "the link {} matches {}",
                ambiguous.target,
                ambiguous.candidates.join(", ")
            ),
        ));
    }
    for violation in sweep
        .schema_violations
        .iter()
        .filter(|violation| violation.path == path)
    {
        findings.push(about(
            "schema",
            format!(
                "{}{} (`ctx rules` prints the schema of each record type)",
                violation.pointer, violation.message
            ),
        ));
    }
    for invalid in sweep
        .frontmatter_invalid
        .iter()
        .filter(|invalid| invalid.path == path)
    {
        findings.push(about(sweep::FRONTMATTER_INVALID, invalid.error.clone()));
    }
    for (kind, detail, items) in [
        (
            "untiered",
            "the record declares no authority tier",
            &sweep.untiered,
        ),
        (
            "unquoted",
            "the record carries no verbatim quote",
            &sweep.unquoted,
        ),
    ] {
        if items.iter().any(|item| item == path) {
            findings.push(about(kind, detail.to_owned()));
        }
    }
    // A negative-claim finding names its own record and line, so it is matched by path like
    // the other per-record findings rather than by the text the sweep prints.
    for negative in sweep
        .negatives
        .iter()
        .filter(|negative| negative.path == path)
    {
        findings.push(about(
            "negative",
            format!(
                "line {}: the record states an absence without naming the source checked",
                negative.line
            ),
        ));
    }
    findings
}

/// What `ctx sweep` found wrong with the rules page.
///
/// The page binds every cycle and is never written here, so a broken one refuses every write
/// until a reviewed change on GitHub fixes it: a cycle writing under a rules page nobody can
/// read follows rules nobody set.
fn rules_findings(sweep: &sweep::Findings) -> Vec<Finding> {
    let rules = |kind: &str, detail: String| Finding {
        kind: kind.to_owned(),
        path: RULES_FILE.to_owned(),
        detail,
    };
    let mut findings = Vec::new();
    if sweep.rules_missing {
        findings.push(rules(
            "rules-missing",
            format!("the tree has no root {RULES_FILE}"),
        ));
    }
    if sweep.rules_wrong_type {
        findings.push(rules(
            "rules-wrong-type",
            format!("{RULES_FILE} must have type: rules"),
        ));
    }
    if let Some(bytes) = sweep.rules_oversize {
        findings.push(rules(
            "rules-oversize",
            format!("{RULES_FILE} is {bytes} bytes, over the limit `ctx sweep` sets"),
        ));
    }
    findings
}

/// The file names an agent reads as its instructions, from anywhere in the tree it runs in.
const INSTRUCTION_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md", "GEMINI.md", "SKILL.md"];

/// Which of [`INSTRUCTION_FILES`] the path's file name is, compared without regard to case:
/// a case-insensitive file system, and an agent that looks up its file by any spelling, both
/// take `Agents.md` for `AGENTS.md`.
pub(super) fn instruction_file(path: &str) -> Option<&'static str> {
    let name = Path::new(path).file_name()?.to_str()?;
    INSTRUCTION_FILES
        .iter()
        .copied()
        .find(|instructions| instructions.eq_ignore_ascii_case(name))
}

/// Whether `path` names the rules page, in any letter case: a filesystem that folds case
/// would take `RULES.md` for it, and a reader that looks for it by name would too.
pub(super) fn is_rules_page(path: &str) -> bool {
    path.eq_ignore_ascii_case(RULES_FILE)
}

/// The record path the rules page names as the ingest notes, whether or not the tree holds a
/// record there. A write is checked against the served tree, which can be older than the rules
/// page that names the notes, and against the tree the write leaves, which a delete leaves
/// without them: so the name alone decides.
pub(super) fn ingest_notes_path(context: &Context) -> Option<String> {
    let named = context.tree.rules()?.front.extra_str("ingest_notes")?;
    crate::tree::named_record_path(named).ok()
}

/// One finding for each kind of credential a write carries, in each place the write would
/// store it: each record's path, which becomes a file name and part of the commit message; the
/// session, which becomes the commit's `Session:` line; and each record a put writes.
///
/// A finding names the kind of credential and where it is, never the credential: the answer
/// goes back to the caller, and through it into a transcript. So the path a finding names has
/// every credential taken out of it. A finding about the session names the write's first path.
pub(super) fn credential_findings(change: &Change, session: &str) -> Result<Vec<Finding>> {
    let mut carried = Vec::new();
    for (index, (path, content, _)) in change.files().into_iter().enumerate() {
        let shown = redacted(path)?;
        carried.push((shown.clone(), "the record path", path));
        if index == 0 {
            carried.push((shown.clone(), "the session", session));
        }
        if let Some(content) = content {
            carried.push((shown, "the record", content));
        }
    }
    let mut findings = Vec::new();
    for (shown, place, text) in carried {
        for name in credentials_in(text)? {
            findings.push(Finding {
                kind: "credential".to_owned(),
                path: shown.clone(),
                detail: format!(
                    "{place} holds what has the shape of {name}; a credential never goes into \
                     the graph: take it out, and revoke it if it is real"
                ),
            });
        }
    }
    Ok(findings)
}
