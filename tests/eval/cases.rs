//! The public cases and search: each public case is the replay probe's, whole and synthetic, and
//! `scripts/eval search` scores recall over the probe's tree.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::rig::files;
use super::{eval, line_holds, printed_line_holds, repo, some_line_names, support, text};

/// Search recall counts each expected record found in its query's top results and names the ctx
/// it ran. A queries file that expects a path no hit can name is refused, as it would otherwise
/// score as a miss: a record the tree does not hold, a path with a leading `./`, a `..` part or a
/// leading `/`, and a file of the tree that is not a markdown record.
#[test]
fn search_recall_counts_each_expected_record_in_the_top_results() -> Result<()> {
    let root = support::scratch("eval-search")?;
    fs::create_dir_all(root.join("home"))?;
    let queries = root.join("queries.tsv");
    let search = || {
        eval(&root, &root)
            .args(["search", "--queries"])
            .arg(&queries)
            .arg("--tree")
            .arg(repo().join(REFERENCE).join("tree"))
            .output()
    };
    fs::write(
        &queries,
        "# query, then the records a good answer holds\n\
         snapshot permission partner\tquestions/permission-for-snapshot-use.md\n\
         grader pinned calibration\tdecisions/keep-the-grader-pinned.md\tmetrics/daily-spend-2026-11-11.md\n",
    )?;
    let output = search()?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(
        printed.starts_with(&format!(
            "eval: search with ctx {} on ",
            env!("CARGO_PKG_VERSION")
        )),
        "{printed}"
    );
    // Each query by its number and text, with its expected records found of its expected, in its
    // top 10.
    printed_line_holds(
        &printed,
        "eval: search query 1: ",
        &["snapshot permission partner"],
        &["1", "1", "10"],
    )?;
    printed_line_holds(
        &printed,
        "eval: search query 2: ",
        &["grader pinned calibration"],
        &["1", "2", "10"],
    )
    .context("the record no good answer holds counts as missed")?;
    // Last, the recall over 2 queries at 10, 0.667 with its interval, 2 of 3 expected records.
    line_holds(
        printed.lines().last().unwrap_or_default(),
        "eval: search: ",
        &[],
        &["2", "10", "0.667", "95", "0.094", "0.992", "2", "3"],
    )?;
    let record = "questions/which-proofs-team-b-takes.md";
    let tree = repo().join(REFERENCE).join("tree").display().to_string();
    // Each refusal names the query line, 1, the path it expects, and why no hit can name it: a
    // path ctx's hits never take is refused by the eval itself, before ctx reads it.
    let unnamed = ["record path", "hits"];
    for (path, why) in [
        (
            "questions/no-such-record.md".to_owned(),
            &["record", tree.as_str()][..],
        ),
        (format!("./{record}"), &unnamed[..]),
        (format!("questions/../{record}"), &unnamed[..]),
        (format!("/{record}"), &unnamed[..]),
        ("schemas/question.yaml".to_owned(), &["markdown record"][..]),
    ] {
        fs::write(
            &queries,
            format!("which proofs\tdecisions/keep-the-grader-pinned.md\t{path}\n"),
        )?;
        let refused = search()?;
        assert_eq!(refused.status.code(), Some(2), "{path}: {}", text(&refused));
        let mut names = vec!["1", path.as_str()];
        names.extend(why);
        some_line_names(&text(&refused), &names).context(path.clone())?;
        assert!(
            !text(&refused).contains("recall@"),
            "{path}: {}",
            text(&refused)
        );
    }
    Ok(())
}

/// The public case every other is compared with: each holds the same tree and windows.
const REFERENCE: &str = "evals/cases/probe-unchanged-decision";

/// The sha256 of [`REFERENCE`]'s tree and data: each file's relative path and bytes, in path
/// order. Every public case holds the same bytes, so a change there is a change to every public
/// case, and this pin makes it one a reviewer sees.
const PROBE_DIGEST: &str = "2f3ee5c01cdfcad2b4ee072b45d1ce1efd608e018890f92e157db7ada086c021";

fn probe_digest(probe: &Path) -> Result<String> {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    for part in ["tree", "data"] {
        for file in files(&probe.join(part))? {
            hasher.update(format!("{part}/{}\0", file.display()).as_bytes());
            hasher.update(fs::read(probe.join(part).join(&file))?);
            hasher.update(b"\0");
        }
    }
    Ok(hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        }))
}

/// The public cases are the replay probe's, whole: each holds the probe's tree and windows byte
/// for byte and nothing else beside its three files, names only the probe's synthetic `echo:`
/// pointers and statuses, and labels itself as a public probe case. This repository is public,
/// so no real thread is ever a case here.
#[test]
fn the_public_cases_are_the_replay_probes_and_only_synthetic() -> Result<()> {
    let cases = repo().join("evals/cases");
    let probe = repo().join(REFERENCE);
    assert_eq!(
        probe_digest(&probe)?,
        PROBE_DIGEST,
        "{REFERENCE} changed: every public case holds its tree and data, so read the change for real data, then update PROBE_DIGEST"
    );
    let mut ids = Vec::new();
    for entry in fs::read_dir(&cases)? {
        let dir = entry?.path();
        let id = dir
            .file_name()
            .context("a case name")?
            .to_string_lossy()
            .to_string();
        let own: Vec<PathBuf> = files(&dir)?
            .into_iter()
            .filter(|file| !file.starts_with("tree") && !file.starts_with("data"))
            .collect();
        assert_eq!(
            own,
            [
                PathBuf::from("expect.txt"),
                PathBuf::from("labels.json"),
                PathBuf::from("threads.txt")
            ],
            "{id} holds a file no case holds"
        );
        for part in ["tree", "data"] {
            let want = files(&probe.join(part))?;
            assert_eq!(files(&dir.join(part))?, want, "{id}/{part}");
            for file in want {
                assert_eq!(
                    fs::read(dir.join(part).join(&file))?,
                    fs::read(probe.join(part).join(&file))?,
                    "{id}/{part}/{}",
                    file.display()
                );
            }
        }
        let labels: Value = serde_json::from_slice(&fs::read(dir.join("labels.json"))?)?;
        let keys: Vec<&String> = labels
            .as_object()
            .context("labels.json is an object")?
            .keys()
            .collect();
        assert_eq!(
            keys,
            ["case", "labeller", "note", "source", "split", "unit"],
            "{id}"
        );
        // Every public case holds the probe's whole tree and windows, which the windows engine
        // reads in each of them: the cases are one unit.
        assert_eq!(labels.get("unit"), Some(&json!("probe")), "{id}");
        assert_eq!(labels.get("case"), Some(&json!(id)), "{id}");
        assert_eq!(labels.get("split"), Some(&json!("public")), "{id}");
        assert!(
            labels
                .get("source")
                .and_then(Value::as_str)
                .is_some_and(|source| source.starts_with("the replay probe (probes/replay")),
            "{id}"
        );
        let threads = fs::read_to_string(dir.join("threads.txt"))?;
        assert!(!threads.trim().is_empty(), "{id}");
        for thread in threads.lines() {
            assert!(thread.starts_with("echo:"), "{id}: {thread}");
        }
        let expect = fs::read_to_string(dir.join("expect.txt"))?;
        for line in expect.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let [path, field, value] = fields.as_slice() else {
                anyhow::bail!("{id}: {line} is not three fields");
            };
            assert!(dir.join("tree").join(path).is_file(), "{id}: {line}");
            match *field {
                "cites" => assert!(value.starts_with("echo:"), "{id}: {line}"),
                "status" | "changed" => assert!(
                    !value.is_empty() && value.chars().all(|c| c.is_ascii_lowercase()),
                    "{id}: {line}"
                ),
                _ => anyhow::bail!("{id}: {line} names a field no public case uses"),
            }
        }
        ids.push(id);
    }
    ids.sort();
    assert_eq!(ids.len(), 9, "{ids:?}");
    Ok(())
}
