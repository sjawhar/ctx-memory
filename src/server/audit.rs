//! The nightly quote audit: every quote of every record checked against its source once a day.
//!
//! A remote `cite verify` must name the records it checks (`command::allowed`), because one that
//! names none checks every record and held this server's one tree lock for minutes, and every
//! write already checks the quotes of the records it writes. What neither of those finds is a
//! quote whose source changed after its record was written. This audit finds it: at the hour
//! `--cite-audit-hour` names, it checks every record a batch at a time, each batch holding the
//! tree for itself alone, so a write or a read waits at most one batch.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};

use super::Shared;
use crate::redact::one_line;
use crate::resolve;
use crate::tree::Doc;

/// The most records one batch checks while it holds the tree.
pub const BATCH_RECORDS: usize = 200;

/// What one audit found: how many quotes it checked, each quote that does not hold or that
/// nothing could check, each record it could not check at all, with why, and how many batches
/// it took the tree for.
#[derive(Debug, Default)]
pub struct Audit {
    pub quotes: usize,
    pub broken: Vec<resolve::Broken>,
    pub failed: Vec<(PathBuf, String)>,
    pub batches: usize,
}

/// Checks every quote of every record the tree holds now, [`BATCH_RECORDS`] records at a time,
/// taking the tree for each batch alone, and writes to `out` one line `cite audit: broken
/// <path>: <pointer>` for each quote that does not hold, or that nothing could check, and then
/// `cite audit: <n> quotes, <b> broken`. A record a write removed between two batches is not
/// checked; one a write added is checked at the next audit.
///
/// A batch whose check fails is checked again a record at a time, so one record that cannot be
/// checked, as when the window of a message it cites cannot be read, stops neither the batch
/// nor the audit: it is one line `cite audit: failed <path>: <why>`, and the summary ends with
/// `, <f> failed`.
///
/// # Errors
///
/// Returns an error when the tree cannot be taken or `out` cannot be written.
pub(super) fn audit(shared: &Shared, out: &mut dyn Write) -> Result<Audit> {
    let paths: Vec<PathBuf> = shared
        .tree()?
        .tree
        .docs
        .iter()
        .map(|document| document.rel.clone())
        .collect();
    let mut found = Audit::default();
    for batch in paths.chunks(BATCH_RECORDS) {
        let batch: HashSet<&PathBuf> = batch.iter().collect();
        let verifications = {
            let context = shared.tree()?;
            let documents: Vec<&Doc> = context
                .tree
                .docs
                .iter()
                .filter(|document| batch.contains(&document.rel))
                .collect();
            match resolve::verify_documents(&context, &documents, false) {
                Ok(verification) => vec![Ok(verification)],
                Err(_) => documents
                    .iter()
                    .map(|document| {
                        resolve::verify_documents(&context, &[*document], false).map_err(|error| {
                            (
                                document.rel.clone(),
                                shared.hide_paths(&format!("{error:#}")),
                            )
                        })
                    })
                    .collect(),
            }
        };
        found.batches += 1;
        for verification in verifications {
            let verification = match verification {
                Ok(verification) => verification,
                Err((path, why)) => {
                    writeln!(
                        out,
                        "{}",
                        one_line(&format!("cite audit: failed {}: {why}", path.display()))
                    )?;
                    found.failed.push((path, why));
                    continue;
                }
            };
            found.quotes += verification.quotes;
            for broken in verification
                .broken
                .into_iter()
                .chain(verification.unchecked)
            {
                writeln!(
                    out,
                    "{}",
                    one_line(&format!(
                        "cite audit: broken {}: {}",
                        broken.file, broken.pointer
                    ))
                )?;
                found.broken.push(broken);
            }
        }
    }
    let failed = if found.failed.is_empty() {
        String::new()
    } else {
        format!(", {} failed", found.failed.len())
    };
    writeln!(
        out,
        "cite audit: {} quotes, {} broken{failed}",
        found.quotes,
        found.broken.len()
    )?;
    Ok(found)
}

/// When the audit next runs: the next time after `now` that the UTC clock reads `hour`:00.
pub(super) fn next_run(now: DateTime<Utc>, hour: u8) -> DateTime<Utc> {
    let day = TimeDelta::days(1);
    now.date_naive()
        .and_hms_opt(u32::from(hour), 0, 0)
        .map_or(now + day, |at| {
            let at = at.and_utc();
            if at > now {
                at
            } else {
                at + day
            }
        })
}

/// Runs [`audit`] once a day at UTC `hour`, once this copy's record index is built, writing its
/// lines to standard error. An audit that fails is one line, `cite audit: failed: <why>`, and the
/// next runs the day after.
pub(super) fn schedule(shared: Arc<Shared>, hour: u8) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        shared.index_ready().await;
        loop {
            let now = Utc::now();
            let wait = (next_run(now, hour) - now).to_std().unwrap_or_default();
            tokio::time::sleep(wait).await;
            let auditing = Arc::clone(&shared);
            let audited =
                tokio::task::spawn_blocking(move || audit(&auditing, &mut std::io::stderr())).await;
            let why = match audited {
                Ok(Ok(_)) => continue,
                Ok(Err(error)) => format!("{error:#}"),
                Err(error) => format!("the audit stopped: {error}"),
            };
            eprintln!("cite audit: failed: {}", one_line(&shared.hide_paths(&why)));
        }
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use anyhow::{Context as _, Result};
    use chrono::{TimeZone as _, Utc};

    use super::{audit, next_run};
    use crate::context::Context;
    use crate::server::Shared;

    /// A record that cites the echo source's message with `quote` at tier 1.
    fn cited(quote: &str) -> String {
        format!(
            "---\ntype: decision\nstatus: open\ntitle: Keep the echo cadence\nquote: \"{quote}\"\n\
             source: \"echo:C0EXAMPLE01/record\"\ntier: 1\n---\nThe stream confirmed it.\n"
        )
    }

    /// A tree whose echo source stored one message, `echo C0EXAMPLE01`, with `records` records
    /// that quote it as it is and, when `broken` is set, one more that quotes words it never
    /// held, served by a [`Shared`].
    fn tree(root: &Path, records: usize, broken: bool) -> Result<Shared> {
        let data = root.join("data");
        let window = data.join("windows/20260102T000000Z-0000");
        std::fs::create_dir_all(&window)?;
        std::fs::write(
            window.join("manifest.json"),
            "{\"version\":1,\"window\":\"20260102T000000Z-0000\",\"generated_at\":\"2026-01-02T00:00:00Z\",\"window_end\":\"2026-01-02T00:00:00Z\",\"sources\":{},\"warnings\":[],\"exit_status\":\"ok\"}\n",
        )?;
        std::fs::write(
            window.join("records.jsonl"),
            "{\"source\":\"echo\",\"record\":{\"pointer\":\"echo:C0EXAMPLE01/record\",\"stream\":\"C0EXAMPLE01\",\"ts\":\"2026-01-01T23:00:00Z\",\"text\":\"echo C0EXAMPLE01\"}}\n",
        )?;
        std::fs::write(window.join("rendered.md"), "# window\n")?;
        crate::store::write_source_verbatim(&data.join("sources.json"), "echo", true)?;
        let id = root
            .file_name()
            .and_then(|name| name.to_str())
            .context("a root name")?;
        std::fs::write(
            root.join("ctx.toml"),
            format!(
                "version = 1\nid = \"{id}\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n",
                data.display()
            ),
        )?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        std::fs::create_dir_all(root.join("decisions"))?;
        for n in 0..records {
            std::fs::write(
                root.join(format!("decisions/r-{n:03}.md")),
                cited("echo C0EXAMPLE01"),
            )?;
        }
        if broken {
            std::fs::write(
                root.join("decisions/r-broken.md"),
                cited("words the source never carried"),
            )?;
        }
        Shared::new(Context::open_isolated(root, &root.join("state"))?)
    }

    fn scratch(label: &str) -> Result<std::path::PathBuf> {
        let root =
            std::env::temp_dir().join(format!("ctx-cite-audit-{label}-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root)?;
        }
        std::fs::create_dir_all(&root)?;
        Ok(root)
    }

    /// One broken quote among 450 records, each with one quote, is found and named by its
    /// record and pointer, in three batches of at most 200 records, and the summary counts the
    /// 450 quotes and the one broken.
    #[test]
    fn the_nightly_audit_prints_each_broken_quote() -> Result<()> {
        let root = scratch("broken")?;
        let audited = tree(&root, 449, true).and_then(|shared| {
            let mut out = Vec::new();
            let found = audit(&shared, &mut out)?;
            Ok((found, String::from_utf8(out)?))
        });
        std::fs::remove_dir_all(&root)?;
        let (found, out) = audited?;

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines,
            [
                "cite audit: broken decisions/r-broken.md: echo:C0EXAMPLE01/record",
                "cite audit: 450 quotes, 1 broken",
            ],
            "{out}"
        );
        assert_eq!(found.batches, 3, "{found:?}");
        Ok(())
    }

    /// Record names and unchecked source labels can carry credentials or newlines. A broken
    /// quote must not copy those credentials or forge a second log entry.
    #[test]
    fn the_audit_redacts_credentials_and_keeps_findings_on_one_line() -> Result<()> {
        let root = scratch("safe-lines")?;
        let audited = (|| -> Result<String> {
            drop(tree(&root, 0, false)?);
            let token = format!("ghs_{}", "a".repeat(24));
            std::fs::write(
                root.join(format!("decisions/{token}\nwrite failed: forged.md")),
                cited("words the source never carried"),
            )?;
            let source = serde_json::to_string(&format!("{token}\nwrite failed: source"))?;
            std::fs::write(
                root.join("decisions/source.md"),
                format!(
                    "---\ntype: decision\nstatus: open\ntitle: Unchecked source\n\
                     quote: \"words without a registered pointer\"\nsource: {source}\ntier: 1\n---\n"
                ),
            )?;
            let shared = Shared::new(Context::open_isolated(&root, &root.join("state"))?)?;
            let mut out = Vec::new();
            audit(&shared, &mut out)?;
            Ok(String::from_utf8(out)?)
        })();
        std::fs::remove_dir_all(&root)?;
        let out = audited?;
        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            [
                "cite audit: broken decisions/[redacted] write failed: forged.md: echo:C0EXAMPLE01/record",
                "cite audit: broken decisions/source.md: [redacted] write failed: source",
                "cite audit: 2 quotes, 2 broken",
            ]
        );
        Ok(())
    }

    /// Control: a tree whose every quote holds prints `0 broken` and no broken line. A record
    /// written after the first audit makes two claims and cites the message once more in its
    /// body, so the summary counts quotes, five, not the six pointers resolved.
    #[test]
    fn a_clean_tree_audits_to_0_broken() -> Result<()> {
        let root = scratch("clean")?;
        let audited = tree(&root, 3, false).and_then(|shared| {
            let mut out = Vec::new();
            audit(&shared, &mut out)?;
            Ok(String::from_utf8(out)?)
        });
        let out = audited.and_then(|three| {
            std::fs::write(
                root.join("decisions/two-claims.md"),
                "---\ntype: decision\nstatus: open\ntitle: Two claims\nquotes:\n  - quote: \"echo C0EXAMPLE01\"\n    source: \"echo:C0EXAMPLE01/record\"\n    tier: 1\n  - quote: \"echo C0EXAMPLE01\"\n    source: \"echo:C0EXAMPLE01/record\"\n    tier: 1\n---\nThe stream said it twice, at echo:C0EXAMPLE01/record.\n",
            )?;
            let shared = Shared::new(Context::open_isolated(&root, &root.join("state"))?)?;
            let mut out = Vec::new();
            audit(&shared, &mut out)?;
            Ok((three, String::from_utf8(out)?))
        });
        std::fs::remove_dir_all(&root)?;
        let (three, five) = out?;
        assert_eq!(three, "cite audit: 3 quotes, 0 broken\n");
        assert_eq!(five, "cite audit: 5 quotes, 0 broken\n");
        Ok(())
    }

    /// A record citing `pointer` with `quote` at tier 1.
    fn citing(pointer: &str, quote: &str) -> String {
        format!(
            "---\ntype: decision\nstatus: open\ntitle: Cites a comment\nquote: \"{quote}\"\n\
             source: \"{pointer}\"\ntier: 1\n---\nThe comment said it.\n"
        )
    }

    /// A record that cannot be checked at all, as the window of the noted message it cites
    /// cannot be read, is one `failed` line, and the audit goes on to the record after it, in
    /// the same batch: that record's quote is checked and counted.
    #[test]
    fn the_audit_records_a_record_it_cannot_check_and_goes_on() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        const BOT: &str = "github:example-org/tasks#7/comment/13";
        const PERSON: &str = "github:example-org/tasks#7/comment/11";
        let root = scratch("one-failing")?;
        let data = root.join("data");
        let window = data.join("windows/20260102T000000Z-0000");
        std::fs::create_dir_all(&window)?;
        std::fs::write(
            window.join("manifest.json"),
            "{\"version\":1,\"window\":\"20260102T000000Z-0000\",\"generated_at\":\"2026-01-02T00:00:00Z\",\"window_end\":\"2026-01-02T00:00:00Z\",\"sources\":{},\"warnings\":[],\"exit_status\":\"ok\"}\n",
        )?;
        let comment = |pointer: &str, author: &str, text: &str| {
            format!(
                "{{\"source\":\"github\",\"record\":{{\"pointer\":\"{pointer}\",\"stream\":\"github:example-org/tasks\",\"ts\":\"2026-01-01T23:00:00Z\",\"label\":\"comment\",\"author\":\"{author}\",\"text\":\"{text}\"}}}}\n"
            )
        };
        let records = window.join("records.jsonl");
        std::fs::write(
            &records,
            [
                comment(PERSON, "example-person", "the release is green"),
                comment(BOT, "ci[bot]", "lint passed on every target"),
            ]
            .concat(),
        )?;
        std::fs::write(window.join("rendered.md"), "# window\n")?;
        crate::store::write_source_verbatim(&data.join("sources.json"), "github", true)?;
        let id = root
            .file_name()
            .and_then(|name| name.to_str())
            .context("a root name")?;
        std::fs::write(
            root.join("ctx.toml"),
            format!(
                "version = 1\nid = \"{id}\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
                data.display()
            ),
        )?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        std::fs::create_dir_all(root.join("decisions"))?;
        std::fs::write(
            root.join("decisions/r-001.md"),
            citing(PERSON, "the release is green"),
        )?;
        let audited = (|| -> Result<(String, String)> {
            // The first audit builds the index, which notes the bot's comment.
            let shared = Shared::new(Context::open_isolated(&root, &root.join("state"))?)?;
            let mut first = Vec::new();
            audit(&shared, &mut first)?;
            drop(shared);
            std::fs::write(
                root.join("decisions/r-000.md"),
                citing(BOT, "lint passed on every target"),
            )?;
            std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o000))?;
            let shared = Shared::new(Context::open_isolated(&root, &root.join("state"))?)?;
            let mut out = Vec::new();
            let audited = audit(&shared, &mut out);
            std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o644))?;
            audited?;
            Ok((String::from_utf8(first)?, String::from_utf8(out)?))
        })();
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o644))?;
        std::fs::remove_dir_all(&root)?;
        let (first, out) = audited?;

        assert_eq!(first, "cite audit: 1 quotes, 0 broken\n", "control");
        let lines: Vec<&str> = out.lines().collect();
        let [failed, summary] = lines.as_slice() else {
            anyhow::bail!("the audit wrote {} lines, not 2: {out}", lines.len());
        };
        assert!(
            failed.starts_with("cite audit: failed decisions/r-000.md: ") && failed.contains(BOT),
            "{out}"
        );
        assert_eq!(
            *summary, "cite audit: 1 quotes, 0 broken, 1 failed",
            "{out}"
        );
        Ok(())
    }

    /// The audit runs at the next time the UTC clock reads the hour, strictly after now.
    #[test]
    fn the_audit_runs_at_the_next_time_the_clock_reads_its_hour() -> Result<()> {
        let at = |day: u32, hour: u32, minute: u32| {
            Utc.with_ymd_and_hms(2026, 12, day, hour, minute, 0)
                .single()
                .context("a valid time")
        };
        assert_eq!(next_run(at(16, 2, 30)?, 3), at(16, 3, 0)?);
        assert_eq!(next_run(at(16, 3, 0)?, 3), at(17, 3, 0)?);
        assert_eq!(next_run(at(16, 3, 1)?, 3), at(17, 3, 0)?);
        assert_eq!(next_run(at(16, 23, 59)?, 0), at(17, 0, 0)?);
        Ok(())
    }
}
