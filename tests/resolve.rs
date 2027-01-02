#[path = "support/echo_env.rs"]
mod echo_env;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use serde_json::Value;

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

fn scratch(label: &str) -> Result<PathBuf> {
    let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-resolve-{label}-test-{}-{suffix}",
        std::process::id()
    ));
    fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

fn remove_scratch(path: &Path) -> Result<()> {
    fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

/// Writes a tree whose one decision quotes `quote` from the echo source.
fn tree(root: &Path, quote: &str) -> Result<PathBuf> {
    tree_with(
        root,
        &format!("source: echo:C0EXAMPLE01/1\ntier: 1\nquote: {quote}\n"),
    )
}

/// Writes a tree whose one decision carries `provenance`: its source, tier and quote lines.
fn tree_with(root: &Path, provenance: &str) -> Result<PathBuf> {
    let tree = root.join("tree");
    let decisions = tree.join("decisions");
    fs::create_dir_all(&decisions).with_context(|| format!("creating {}", decisions.display()))?;
    fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"example\"\ndata_dir = {:?}\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n",
            root.join("data").display().to_string()
        ),
    )
    .with_context(|| format!("writing {}", tree.join("ctx.toml").display()))?;
    fs::write(
        decisions.join("example.md"),
        format!(
            "---\ntype: decision\nstatus: open\nrevisit_by: 2026-12-01\n{provenance}---\nA decision body.\n"
        ),
    )
    .with_context(|| format!("writing {}", decisions.join("example.md").display()))?;
    Ok(tree)
}

/// Writes one completed window holding `text` for the cited pointer.
fn window(root: &Path, id: &str, generated_at: &str, text: &str) -> Result<()> {
    let dir = root.join("data/windows").join(id);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::write(
        dir.join("manifest.json"),
        format!(
            "{{\"version\":1,\"window\":\"{id}\",\"generated_at\":\"{generated_at}\",\"window_end\":\"{generated_at}\",\"sources\":{{}},\"warnings\":[],\"exit_status\":\"ok\"}}"
        ),
    )
    .with_context(|| format!("writing {}", dir.join("manifest.json").display()))?;
    fs::write(
        dir.join("records.jsonl"),
        format!(
            "{{\"source\":\"echo\",\"record\":{{\"pointer\":\"echo:C0EXAMPLE01/1\",\"stream\":\"C0EXAMPLE01\",\"ts\":\"2026-10-25T12:00:00Z\",\"author\":\"Alice\",\"text\":\"{text}\",\"raw\":null}}}}\n"
        ),
    )
    .with_context(|| format!("writing {}", dir.join("records.jsonl").display()))?;
    fs::write(dir.join("rendered.md"), "# window\n")
        .with_context(|| format!("writing {}", dir.join("rendered.md").display()))?;
    Ok(())
}

/// Declares the echo source verbatim, as a fetch's protocol hello does.
fn sources(root: &Path) -> Result<()> {
    let path = root.join("data/sources.json");
    fs::create_dir_all(root.join("data"))
        .with_context(|| format!("creating {}", root.display()))?;
    fs::write(
        &path,
        "{\"version\":1,\"sources\":{\"echo\":{\"verbatim\":true}}}",
    )
    .with_context(|| format!("writing {}", path.display()))
}

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    echo_env::clear_echo_environment(&mut command);
    command
}

fn verify(tree: &Path, state: &Path) -> Result<Output> {
    let tree = tree.to_str().context("tree path is not valid UTF-8")?;
    binary()
        .args(["--json", "--memory", tree, "cite", "verify"])
        .env("CTX_STATE_DIR", state)
        .env_remove("CTX_DATA_DIR")
        .output()
        .context("running ctx cite verify")
}

fn data(output: &Output) -> Result<Value> {
    let value: Value = serde_json::from_slice(&output.stdout).context("decoding verify output")?;
    value
        .get("data")
        .cloned()
        .context("verify output has a data envelope")
}

fn broken(output: &Output) -> Result<Vec<String>> {
    Ok(data(output)?
        .get("broken")
        .and_then(Value::as_array)
        .context("verify output lists broken citations")?
        .iter()
        .filter_map(|broken| broken.get("why").and_then(Value::as_str).map(str::to_owned))
        .collect())
}

/// The number of pointers whose quoted text the run actually checked.
fn checked(output: &Output) -> Result<u64> {
    data(output)?
        .get("checked")
        .and_then(Value::as_u64)
        .context("verify output counts checked citations")
}

/// The words the cited message holds; every quote the length tests make appears in it.
const SIGNED: &str = "ok, the vendor signed the renewal; vendors sign yearly, ok";

/// Runs `ctx cite verify` on a decision with `provenance`, citing a message that says
/// [`SIGNED`], and returns the run and its data.
fn verify_provenance(label: &str, provenance: &str) -> Result<(Output, Value)> {
    let root = scratch(label)?;
    let tree = tree_with(&root, provenance)?;
    sources(&root)?;
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        SIGNED,
    )?;
    let verified = verify(&tree, &root.join("state"));
    remove_scratch(&root)?;
    let verified = verified?;
    let data = data(&verified)?;
    Ok((verified, data))
}

/// Each `unchecked` finding as its pointer and reason.
fn unchecked(data: &Value) -> Vec<(String, String)> {
    data.get("unchecked")
        .and_then(Value::as_array)
        .map_or_default(|findings| {
            findings
                .iter()
                .map(|finding| {
                    let text = |key: &str| {
                        finding
                            .get(key)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    };
                    (text("pointer"), text("why"))
                })
                .collect()
        })
}

fn quotes_unchecked(data: &Value) -> Option<u64> {
    data.get("quotes_unchecked").and_then(Value::as_u64)
}

/// Matching is a substring search, so `ok` is found inside `book` and a two-word fragment
/// inside most messages: a quote any of whose fragments holds fewer than 3 words and fewer
/// than 12 letters and digits proves nothing about its source, even where it appears. It
/// checks nothing, so it cannot bear out a tier 1 record, and the record is refused.
#[test]
fn a_quote_too_short_to_be_evidence_does_not_bear_out_a_tier_one_record() -> Result<()> {
    // One word; two words of 9 letters; two words of 11 letters; and a fragment of one word
    // after one long enough.
    for quote in [
        "ok",
        "the vendor",
        "vendors sign",
        "the vendor signed ... ok",
    ] {
        let (verified, data) = verify_provenance(
            "short-quote",
            &format!("source: echo:C0EXAMPLE01/1\ntier: 1\nquote: {quote}\n"),
        )?;

        assert_eq!(verified.status.code(), Some(1), "{quote:?}: {data}");
        assert_eq!(broken(&verified)?, Vec::<String>::new(), "{quote:?}");
        let findings = unchecked(&data);
        assert!(
            findings.len() == 1
                && findings.iter().all(|(pointer, why)| pointer == "tier 1"
                    && why.contains("at least 3 words or 12 letters and digits")),
            "{quote:?} bore out a tier 1 record: {findings:?}"
        );
        assert_eq!(quotes_unchecked(&data), Some(1), "{quote:?}: {data}");
    }
    Ok(())
}

/// At the minimum — three words, or two words of 12 letters, in every fragment — a quote that
/// appears in its source is checked, and bears out a tier 1 record.
#[test]
fn a_quote_of_three_words_or_twelve_letters_bears_out_a_tier_one_record() -> Result<()> {
    for quote in [
        "the vendor signed",
        "vendor signed",
        "the vendor signed ... sign yearly, ok",
    ] {
        let (verified, data) = verify_provenance(
            "long-quote",
            &format!("source: echo:C0EXAMPLE01/1\ntier: 1\nquote: {quote}\n"),
        )?;

        assert_eq!(verified.status.code(), Some(0), "{quote:?}: {data}");
        assert_eq!(unchecked(&data), Vec::new(), "{quote:?}");
        assert_eq!(quotes_unchecked(&data), Some(0), "{quote:?}: {data}");
    }
    Ok(())
}

/// A short quote is not refused for its length alone: at tier 3 it is a summary's, which need
/// not be checked, and the run counts it among the quotes nothing checked.
#[test]
fn a_short_quote_at_tier_three_is_unchecked_and_not_refused() -> Result<()> {
    let (verified, data) = verify_provenance(
        "short-quote-tier-three",
        "source: echo:C0EXAMPLE01/1\ntier: 3\nquote: ok\n",
    )?;

    assert_eq!(verified.status.code(), Some(0), "{data}");
    assert_eq!(unchecked(&data), Vec::new());
    assert_eq!(quotes_unchecked(&data), Some(1), "{data}");
    Ok(())
}

/// A short quote beside one that bears the record's tier out is counted unchecked, and the
/// record stands on the other.
#[test]
fn a_short_quote_beside_one_that_holds_is_unchecked_and_not_refused() -> Result<()> {
    let (verified, data) = verify_provenance(
        "short-quote-beside",
        "tier: 1\nquotes:\n  - quote: the vendor signed\n    source: echo:C0EXAMPLE01/1\n  - quote: ok\n    source: echo:C0EXAMPLE01/1\n",
    )?;

    assert_eq!(verified.status.code(), Some(0), "{data}");
    assert_eq!(unchecked(&data), Vec::new());
    assert_eq!(quotes_unchecked(&data), Some(1), "{data}");
    Ok(())
}

#[test]
fn cite_verify_accepts_an_older_version() -> Result<()> {
    let root = scratch("older-version")?;
    let tree = tree(&root, "the first text")?;
    sources(&root)?;
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        "the first text",
    )?;
    window(
        &root,
        "20261025T130000Z-0000",
        "2026-10-25T13:00:00Z",
        "the edited text",
    )?;

    let verified = verify(&tree, &root.join("state"))?;
    let store = root.join("state/example/store.sqlite3").is_file();
    let findings = broken(&verified)?;
    let checked = checked(&verified)?;
    remove_scratch(&root)?;

    assert!(
        store,
        "the store is rebuilt from the windows when it is missing"
    );
    assert_eq!(findings, Vec::<String>::new());
    assert_eq!(
        checked, 1,
        "the verbatim flag from sources.json makes the quote checkable"
    );
    assert_eq!(verified.status.code(), Some(0));
    Ok(())
}

#[test]
fn cite_verify_rejects_a_quote_no_version_holds() -> Result<()> {
    let root = scratch("no-version")?;
    let tree = tree(&root, "a text no version holds")?;
    sources(&root)?;
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        "the first text",
    )?;
    window(
        &root,
        "20261025T130000Z-0000",
        "2026-10-25T13:00:00Z",
        "the edited text",
    )?;

    let verified = verify(&tree, &root.join("state"))?;
    let findings = broken(&verified)?;
    remove_scratch(&root)?;

    assert_eq!(verified.status.code(), Some(1));
    assert_eq!(
        findings,
        vec!["quote does not appear in the resolved text".to_owned()]
    );
    Ok(())
}

/// A machine that does not fetch gets the source's verbatim declaration with the share, after
/// its own index was built. The next `ctx cite verify` must check the quote against the
/// declaration the share now carries, instead of skipping it as an undeclared source's.
#[test]
fn cite_verify_reads_a_declaration_that_reached_the_share_later() -> Result<()> {
    let root = scratch("late-declaration")?;
    let tree = tree(&root, "a text no version holds")?;
    let state = root.join("state");
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        "the first text",
    )?;
    // The index is built while nothing has declared the source.
    let first = verify(&tree, &state)?;
    let skipped = checked(&first)?;

    // The fetch job's declaration reaches the share, as a pull brings it.
    sources(&root)?;
    let second = verify(&tree, &state)?;
    let findings = broken(&second)?;
    let checked = checked(&second)?;
    remove_scratch(&root)?;

    // A quote nothing could check fails `cite verify`, as it fails the writer.
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(skipped, 0, "an undeclared source's quote is not checked");
    assert_eq!(
        checked, 1,
        "the declaration on the share makes the quote checkable"
    );
    assert_eq!(
        findings,
        vec!["quote does not appear in the resolved text".to_owned()]
    );
    assert_eq!(second.status.code(), Some(1));
    Ok(())
}

/// Runs `ctx resolve` against the tree, with the echo source on `PATH` only when asked.
fn resolve(tree: &Path, state: &Path, pointer: &str, with_source: bool) -> Result<Output> {
    let tree = tree.to_str().context("tree path is not valid UTF-8")?;
    let mut command = binary();
    command
        .args(["--json", "--memory", tree, "resolve", pointer])
        .env("CTX_STATE_DIR", state)
        .env_remove("CTX_DATA_DIR");
    if with_source {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let inherited = std::env::var("PATH").context("PATH is not set")?;
        command.env("PATH", format!("{}:{inherited}", fixtures.display()));
    } else {
        command.env("PATH", "/nonexistent");
    }
    command.output().context("running ctx resolve")
}

/// Every file under the shared data directory, with its bytes, so a read's effect is visible.
fn shared_files(data: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut found = Vec::new();
    let mut pending = vec![data.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in
            fs::read_dir(&directory).with_context(|| format!("reading {}", directory.display()))?
        {
            let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let bytes =
                    fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                found.push((path, bytes));
            }
        }
    }
    found.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(found)
}

fn resolved_text(value: &Value) -> Option<String> {
    value
        .get("results")
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .and_then(|result| result.get("text"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

#[test]
fn a_live_resolve_survives_a_rebuilt_store() -> Result<()> {
    let root = scratch("live-resolve")?;
    let tree = tree(&root, "the first text")?;
    let state = root.join("state");

    let live = resolve(&tree, &state, "echo:C0EXAMPLE01/9", true)?;
    fs::remove_file(state.join("example/store.sqlite3"))
        .context("removing the local index after the live resolve")?;
    let offline = resolve(&tree, &state, "echo:C0EXAMPLE01/9", false)?;
    let live_data = data(&live)?;
    let offline_data = data(&offline)?;
    remove_scratch(&root)?;

    assert_eq!(live.status.code(), Some(0));
    assert!(resolved_text(&live_data).is_some_and(|text| text.contains("echo echo:C0EXAMPLE01/9")));
    assert_eq!(
        offline.status.code(),
        Some(0),
        "the evidence a live resolve kept survives the index being rebuilt"
    );
    assert!(
        resolved_text(&offline_data).is_some_and(|text| text.contains("echo echo:C0EXAMPLE01/9")),
        "{offline_data:?}"
    );
    Ok(())
}

/// The fetch writes windows and no machine's store, so a local read that built its store before
/// a window was published reads that window the next time it runs.
#[test]
fn a_local_resolve_sees_a_window_published_after_its_store_was_built() -> Result<()> {
    let root = scratch("late-window")?;
    let tree = tree(&root, "the first text")?;
    let state = root.join("state");
    sources(&root)?;
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        "the first text",
    )?;
    let first = resolve(&tree, &state, "echo:C0EXAMPLE01/1", false)?;
    let built = state.join("example/store.sqlite3").is_file();
    window(
        &root,
        "20261025T130000Z-0000",
        "2026-10-25T13:00:00Z",
        "the edited text",
    )?;
    let second = resolve(&tree, &state, "echo:C0EXAMPLE01/1", false)?;
    let (first_data, second_data) = (data(&first)?, data(&second)?);
    remove_scratch(&root)?;

    assert!(built, "the first resolve built no store");
    assert_eq!(
        (first.status.code(), second.status.code()),
        (Some(0), Some(0))
    );
    assert!(
        resolved_text(&first_data).is_some_and(|text| text.ends_with("\nthe first text")),
        "{first_data}"
    );
    assert!(
        resolved_text(&second_data).is_some_and(|text| text.ends_with("\nthe edited text")),
        "the resolve answered from the store it built before the window: {second_data}"
    );
    Ok(())
}

#[test]
fn a_local_resolve_reads_an_older_window_published_after_its_store_was_built() -> Result<()> {
    let root = scratch("backfilled-window")?;
    let tree = tree(&root, "the first text")?;
    let state = root.join("state");
    sources(&root)?;
    window(
        &root,
        "20261025T130000Z-0000",
        "2026-10-25T13:00:00Z",
        "the first text",
    )?;
    let first = resolve(&tree, &state, "echo:C0EXAMPLE01/1", false)?;
    assert_eq!(first.status.code(), Some(0));
    assert!(
        resolved_text(&data(&first)?).is_some_and(|text| text.ends_with("\nthe first text")),
        "{}",
        String::from_utf8_lossy(&first.stdout)
    );
    assert!(state.join("example/store.sqlite3").is_file());
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T14:00:00Z",
        "the edited text",
    )?;
    let warm = resolve(&tree, &state, "echo:C0EXAMPLE01/1", false)?;
    let cold = resolve(&tree, &root.join("cold"), "echo:C0EXAMPLE01/1", false)?;
    let (warm_data, cold_data) = (data(&warm)?, data(&cold)?);
    remove_scratch(&root)?;

    assert_eq!((warm.status.code(), cold.status.code()), (Some(0), Some(0)));
    assert!(
        resolved_text(&warm_data).is_some_and(|text| text.ends_with("\nthe edited text")),
        "the warm resolve missed the backfill: {warm_data}"
    );
    assert_eq!(resolved_text(&warm_data), resolved_text(&cold_data));
    Ok(())
}

#[test]
fn a_read_never_writes_the_shared_data_directory() -> Result<()> {
    let root = scratch("read-only-share")?;
    let tree = tree(&root, "the first text")?;
    let state = root.join("state");
    // No sources.json: a read must neither create one nor change one.
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        "the first text",
    )?;
    let before = shared_files(&root.join("data"))?;

    let resolved = resolve(&tree, &state, "echo:C0EXAMPLE01/9", true)?;
    let verified = verify(&tree, &state)?;
    let after = shared_files(&root.join("data"))?;
    remove_scratch(&root)?;

    assert_eq!(resolved.status.code(), Some(0));
    assert_eq!(verified.status.code(), Some(0));
    assert_eq!(
        after, before,
        "ctx resolve and ctx cite verify leave the shared data directory untouched"
    );
    Ok(())
}

/// A pointer no configured source can own is a caller's mistake, and the exit says so; a
/// stored one still exits 0.
#[test]
fn resolve_exits_one_for_an_unresolvable_pointer_and_zero_for_a_stored_one() -> Result<()> {
    let root = scratch("resolve-exit")?;
    let tree = tree(&root, "the first text")?;
    let state = root.join("state");
    sources(&root)?;
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        "the first text",
    )?;
    let stored = resolve(&tree, &state, "echo:C0EXAMPLE01/1", true)?;
    let invalid = resolve(&tree, &state, "not-a-pointer", true)?;
    remove_scratch(&root)?;
    assert_eq!(stored.status.code(), Some(0));
    assert_eq!(invalid.status.code(), Some(1));
    let printed: Value = serde_json::from_slice(&invalid.stdout)?;
    assert_eq!(
        printed
            .pointer("/data/results/0/error")
            .and_then(Value::as_str),
        Some("invalid or unregistered pointer")
    );
    Ok(())
}

fn missing_fixture(label: &str) -> Result<(PathBuf, PathBuf)> {
    let root = scratch(label)?;
    let tree = tree(&root, "the first text")?;
    sources(&root)?;
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        "the first text",
    )?;
    let records = root.join("data/windows/20261025T120000Z-0000/records.jsonl");
    fs::write(
        &records,
        fs::read_to_string(&records)?.replace("C0EXAMPLE01/1", "C0EXAMPLE01/101"),
    )?;
    Ok((root, tree))
}

fn missing_resolve(root: &Path, tree: &Path, args: &[&str], empty: bool) -> Result<Output> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = format!("{}:{}", fixtures.display(), std::env::var("PATH")?);
    let mut cmd = binary();
    cmd.arg("--memory")
        .arg(tree)
        .args(args)
        .env("CTX_STATE_DIR", root.join("state"))
        .env_remove("CTX_DATA_DIR")
        .env("PATH", path);
    if empty {
        cmd.env("ECHO_RESOLVE", "empty");
    }
    cmd.output().context("running resolve")
}

#[test]
fn resolve_exits_one_for_a_pointer_that_names_no_message() -> Result<()> {
    let (root, tree) = missing_fixture("missing-message")?;
    let missing = "echo:C0EXAMPLE01/999";
    let stored = "echo:C0EXAMPLE01/101";
    let one = missing_resolve(&root, &tree, &["--json", "resolve", missing], true)?;
    let found = missing_resolve(&root, &tree, &["--json", "resolve", stored], true)?;
    let both = missing_resolve(&root, &tree, &["--json", "resolve", missing, stored], true)?;
    let one_data = data(&one)?;
    let found_data = data(&found)?;
    let both_data = data(&both)?;
    remove_scratch(&root)?;
    assert_eq!(one.status.code(), Some(1), "{one:?}");
    assert_eq!(
        one_data.pointer("/results/0/pointer"),
        Some(&serde_json::json!(missing))
    );
    assert_eq!(
        one_data.pointer("/results/0/error"),
        Some(&serde_json::json!("not found"))
    );
    assert_eq!(
        one_data.pointer("/results/0/records"),
        Some(&serde_json::json!([]))
    );
    assert_eq!(found.status.code(), Some(0), "{found:?}");
    assert_eq!(found_data.pointer("/results/0/error"), Some(&Value::Null));
    assert_eq!(
        found_data
            .pointer("/results/0/records")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(both.status.code(), Some(1), "{both:?}");
    assert_eq!(
        both_data.pointer("/results/0"),
        one_data.pointer("/results/0")
    );
    assert_eq!(
        both_data.pointer("/results/1"),
        found_data.pointer("/results/0")
    );
    Ok(())
}

#[test]
fn resolve_text_form_prints_not_found_as_an_error() -> Result<()> {
    let (root, tree) = missing_fixture("missing-text")?;
    let output = missing_resolve(&root, &tree, &["resolve", "echo:C0EXAMPLE01/999"], true)?;
    remove_scratch(&root)?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("  error: not found"));
    Ok(())
}

#[test]
fn resolve_of_a_thread_the_source_answers_empty_still_exits_zero() -> Result<()> {
    let (root, tree) = missing_fixture("missing-thread")?;
    let output = missing_resolve(
        &root,
        &tree,
        &["--json", "resolve", "--thread", "echo:C0EXAMPLE01/999"],
        true,
    )?;
    let result = data(&output)?;
    remove_scratch(&root)?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(result.pointer("/results/0/error"), Some(&Value::Null));
    assert_eq!(
        result.pointer("/results/0/records"),
        Some(&serde_json::json!([]))
    );
    Ok(())
}

#[test]
fn the_echo_fixture_without_the_empty_mode_still_answers_every_pointer() -> Result<()> {
    let (root, tree) = missing_fixture("echo-normal")?;
    let output = missing_resolve(
        &root,
        &tree,
        &["--json", "resolve", "echo:C0EXAMPLE01/999"],
        false,
    )?;
    let result = data(&output)?;
    remove_scratch(&root)?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(result.pointer("/results/0/error"), Some(&Value::Null));
    assert_eq!(
        result
            .pointer("/results/0/records")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}

/// A message whose text would drive a terminal: it sets the window title (`OSC 0`, ended by
/// `BEL`), clears the screen (`CSI 2J`), returns the carriage and backs over a character, and
/// starts a sequence with the one-character C1 `CSI` (U+009B). Written with JSON escapes, as a
/// window stores it.
const HOSTILE: &str = "\\u001b]0;owned\\u0007the vendor \\u001b[2Jagreed\\r\\b to \\u009b31mrenew";

/// Whether `text` holds a control character other than a tab or a newline.
fn controls(text: &str) -> Vec<char> {
    text.chars()
        .filter(|character| character.is_control() && !matches!(character, '\t' | '\n'))
        .collect()
}

/// Window text comes from anyone who can post in a source. `ctx resolve` prints it to a
/// person's terminal or into a pipe an agent reads, and prints it without the controls that
/// would drive the terminal; `--json` keeps the text whole, every control escaped.
#[test]
fn resolve_prints_none_of_the_window_s_control_characters() -> Result<()> {
    let root = scratch("control-text")?;
    let tree = tree(&root, "the first text")?;
    let state = root.join("state");
    window(
        &root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        HOSTILE,
    )?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let text = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["--memory", tree_text, "resolve", "echo:C0EXAMPLE01/1"])
        .env("CTX_STATE_DIR", &state)
        .env_remove("CTX_DATA_DIR")
        .env("PATH", "/nonexistent")
        .output()
        .context("running ctx resolve");
    let json = resolve(&tree, &state, "echo:C0EXAMPLE01/1", false);
    remove_scratch(&root)?;
    let (text, json) = (text?, json?);

    let printed = String::from_utf8_lossy(&text.stdout).into_owned();
    assert_eq!(text.status.code(), Some(0), "{printed}");
    // The controls go; what followed each is plain text, which drives nothing. The carriage
    // return shows as a space, as the quote check reads it, and the backspace goes.
    assert!(
        printed.contains("]0;ownedthe vendor [2Jagreed  to 31mrenew"),
        "the text around the controls is missing: {printed:?}"
    );
    assert_eq!(controls(&printed), Vec::<char>::new(), "{printed:?}");

    let raw = String::from_utf8_lossy(&json.stdout).into_owned();
    assert_eq!(json.status.code(), Some(0), "{raw}");
    assert_eq!(
        controls(&raw),
        Vec::<char>::new(),
        "the JSON carries a raw control: {raw:?}"
    );
    let kept = resolved_text(&data(&json)?).unwrap_or_default();
    assert!(
        ['\u{1b}', '\u{7}', '\u{9b}']
            .iter()
            .all(|control| kept.contains(*control)),
        "the JSON text is not whole: {kept:?}"
    );
    Ok(())
}

fn thread_fixture(root: &Path, count: usize, ruled: bool) -> Result<PathBuf> {
    let tree = tree_with(
        root,
        "source: github:example-org/widgets#42/comment/1\ntier: 1\nquote: the second message settles this question\n",
    )?;
    let config = if ruled {
        "kind = \"github\"\nperson_login = \"example-person\"\nagent_logins = [\"*-example-agent\"]"
    } else {
        "kind = \"echo\"\nstreams = [\"github:example-org/widgets\"]"
    };
    fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\ndata_dir = {:?}\n[[sources]]\nid = \"github\"\nscheme = \"github\"\n{config}\n", root.join("data").display().to_string()),
    )?;
    window(
        root,
        "20261025T120000Z-0000",
        "2026-10-25T12:00:00Z",
        "unused",
    )?;
    let mut records = String::new();
    for index in 0..count {
        let pointer = if count == 4 {
            [
                "github:example-org/widgets#42",
                "github:example-org/widgets#42/comment/1",
                "github:example-org/widgets#42/review/2",
                "github:example-org/widgets#43",
            ]
            .get(index)
            .context("one pointer per fixture message")?
            .to_string()
        } else {
            format!("github:example-org/widgets#42/comment/{}", index + 1)
        };
        let author = if ruled {
            *["example-person", "build-bot[bot]", "ci-example-agent"]
                .get(index % 3)
                .context("fixture author")?
        } else {
            "example-person"
        };
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-25T00:00:00Z")?
            + chrono::Duration::seconds(i64::try_from(index)?);
        let text = if index == 2 {
            "the second message settles this question"
        } else {
            "a different message with no settling words"
        };
        let record = serde_json::json!({
            "source": "github",
            "record": {"pointer": pointer, "stream": "github:example-org/widgets", "ts": at.to_rfc3339(),
                "author": author, "text": text, "raw": {"author_type": if author.ends_with("[bot]") { "Bot" } else { "User" }}}
        });
        records.push_str(&serde_json::to_string(&record)?);
        records.push('\n');
    }
    fs::write(
        root.join("data/windows/20261025T120000Z-0000/records.jsonl"),
        records,
    )?;
    fs::write(
        root.join("data/sources.json"),
        r#"{"version":1,"sources":{"github":{"verbatim":true}}}"#,
    )?;
    Ok(tree)
}

fn thread_run(tree: &Path, state: &Path, args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["--memory", tree.to_str().context("UTF-8 tree path")?])
        .args(args)
        .env("CTX_STATE_DIR", state)
        .env_remove("CTX_DATA_DIR")
        .env("PATH", "/nonexistent")
        .output()
        .context("running thread resolve")
}

#[test]
fn resolve_thread_returns_every_stored_message_of_a_github_item() -> Result<()> {
    let root = scratch("github-thread")?;
    let tree = thread_fixture(&root, 4, false)?;
    let out = thread_run(
        &tree,
        &root.join("state"),
        &[
            "--json",
            "resolve",
            "--thread",
            "github:example-org/widgets#42/comment/1",
        ],
    )?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let result = data(&out)?;
    let text = result
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .context("resolved text")?;
    for pointer in [
        "github:example-org/widgets#42\n",
        "#42/comment/1",
        "#42/review/2",
    ] {
        assert!(text.contains(pointer), "{text}");
    }
    assert!(!text.contains("#43"), "{text}");
    remove_scratch(&root)
}

#[test]
fn resolve_thread_takes_the_thread_key_itself() -> Result<()> {
    let root = scratch("github-thread-key")?;
    let tree = thread_fixture(&root, 4, false)?;
    let out = thread_run(
        &tree,
        &root.join("state"),
        &[
            "--json",
            "resolve",
            "--thread",
            "github:example-org/widgets#42",
        ],
    )?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let result = data(&out)?;
    let text = result
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .context("resolved text")?;
    assert_eq!(text.matches("\ngithub:").count(), 3, "{text}");
    assert!(!text.contains("#43"));
    remove_scratch(&root)
}

#[test]
fn resolve_thread_newest_keeps_the_newest_and_counts_the_rest() -> Result<()> {
    let root = scratch("github-newest")?;
    let tree = thread_fixture(&root, 5, false)?;
    let args = [
        "resolve",
        "--thread",
        "--newest",
        "2",
        "github:example-org/widgets#42",
    ];
    let out = thread_run(
        &tree,
        &root.join("state"),
        &[&["--json"][..], &args].concat(),
    )?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let result = data(&out)?;
    assert_eq!(
        result
            .pointer("/results/0/omitted_messages")
            .and_then(Value::as_u64),
        Some(3)
    );
    let text = result
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .context("resolved text")?;
    assert!(
        text.contains("#42/comment/4")
            && text.contains("#42/comment/5")
            && !text.contains("#42/comment/3"),
        "{text}"
    );
    let text_out = thread_run(&tree, &root.join("state"), &args)?;
    assert!(String::from_utf8(text_out.stdout)?
        .contains("(3 older messages of this thread are not shown)"));
    remove_scratch(&root)
}

/// A tree whose echo source holds one thread, `echo:C0EXAMPLE01`, of two messages within one
/// second: `old` at `.1` and `reply` at `.2` past it. A time cut to the second makes them one.
fn fractional_fixture(root: &Path) -> Result<PathBuf> {
    let tree = tree(root, "the first text")?;
    sources(root)?;
    window(
        root,
        "20261127T020000Z-0000",
        "2026-11-27T02:00:00Z",
        "unused",
    )?;
    let records: String = [
        ("old", "2026-11-27T00:00:00.1Z"),
        ("reply", "2026-11-27T00:00:00.2Z"),
    ]
    .into_iter()
    .map(|(id, ts)| {
        serde_json::json!({"source": "echo", "record": {
            "pointer": format!("echo:C0EXAMPLE01/{id}"), "stream": "C0EXAMPLE01",
            "thread": "echo:C0EXAMPLE01", "ts": ts, "text": "Source message"}})
        .to_string()
            + "\n"
    })
    .collect();
    fs::write(
        root.join("data/windows/20261127T020000Z-0000/records.jsonl"),
        records,
    )?;
    Ok(tree)
}

/// `ctx resolve --json` names each record it selects by its pointer and its source time to the
/// nanosecond: the record of one pointer, and the newest message of a thread. The fixture's two
/// messages lie within one second, so a time cut to the second matches neither answer.
#[test]
fn resolve_json_projects_each_selected_records_pointer_and_source_time() -> Result<()> {
    let root = scratch("fractional-times")?;
    let tree = fractional_fixture(&root)?;
    let state = root.join("state");
    let mut answers = Vec::new();
    for args in [
        &["echo:C0EXAMPLE01/old"][..],
        &["--thread", "--newest", "1", "echo:C0EXAMPLE01"],
    ] {
        answers.push(thread_run(
            &tree,
            &state,
            &[&["--json", "resolve"][..], args].concat(),
        )?);
    }
    remove_scratch(&root)?;
    for (out, expected) in answers.iter().zip([
        serde_json::json!([{"pointer": "echo:C0EXAMPLE01/old", "ts": "2026-11-27T00:00:00.100000000Z"}]),
        serde_json::json!([{"pointer": "echo:C0EXAMPLE01/reply", "ts": "2026-11-27T00:00:00.200000000Z"}]),
    ]) {
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let result = data(out)?;
        assert_eq!(
            result.pointer("/results/0/records"),
            Some(&expected),
            "{result}"
        );
        assert!(
            result
                .pointer("/results/0/text")
                .and_then(Value::as_str)
                .is_some(),
            "{result}"
        );
    }
    Ok(())
}

#[test]
fn resolve_thread_newest_bounds_a_long_thread() -> Result<()> {
    let root = scratch("github-long")?;
    let tree = thread_fixture(&root, 2000, false)?;
    let out = thread_run(
        &tree,
        &root.join("state"),
        &[
            "--json",
            "resolve",
            "--thread",
            "--newest",
            "200",
            "github:example-org/widgets#42",
        ],
    )?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let result = data(&out)?;
    assert_eq!(
        result
            .pointer("/results/0/omitted_messages")
            .and_then(Value::as_u64),
        Some(1800)
    );
    let text = result
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .context("resolved text")?;
    assert_eq!(text.matches("\ngithub:").count(), 200);
    assert!(text.contains("#42/comment/1801") && text.contains("#42/comment/2000"));
    assert!(!text.contains("#42/comment/1800"));
    assert!(out.stdout.len() < 1024 * 1024);
    remove_scratch(&root)
}

/// `--newest 0` would keep no message and still claim to answer, so it is a usage error.
#[test]
fn resolve_thread_newest_refuses_zero() -> Result<()> {
    let root = scratch("github-newest-zero")?;
    let tree = thread_fixture(&root, 2, false)?;
    let newest = |count: &str| {
        thread_run(
            &tree,
            &root.join("state"),
            &[
                "resolve",
                "--thread",
                "--newest",
                count,
                "github:example-org/widgets#42",
            ],
        )
    };
    let zero = newest("0")?;
    assert_eq!(zero.status.code(), Some(2), "{zero:?}");
    let one = newest("1")?;
    assert_eq!(one.status.code(), Some(0), "control: {one:?}");
    remove_scratch(&root)
}

#[test]
fn resolve_thread_leaves_out_messages_the_eligibility_rule_refuses() -> Result<()> {
    let root = scratch("github-eligible")?;
    let tree = thread_fixture(&root, 3, true)?;
    let out = thread_run(
        &tree,
        &root.join("state"),
        &[
            "--json",
            "resolve",
            "--thread",
            "github:example-org/widgets#42/comment/2",
        ],
    )?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let result = data(&out)?;
    let text = result
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .context("resolved text")?;
    assert!(
        text.contains("example-person")
            && !text.contains("build-bot")
            && !text.contains("ci-example-agent"),
        "{text}"
    );
    remove_scratch(&root)
}

#[test]
fn resolve_without_thread_and_cite_verify_keep_their_reading() -> Result<()> {
    let root = scratch("github-cite-reach")?;
    let tree = thread_fixture(&root, 4, false)?;
    let out = thread_run(
        &tree,
        &root.join("state"),
        &[
            "--json",
            "resolve",
            "github:example-org/widgets#42/comment/1",
        ],
    )?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let result = data(&out)?;
    let text = result
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .context("resolved text")?;
    assert!(text.contains("#42/comment/1") && !text.contains("#42/review/2"));
    let checked = verify(&tree, &root.join("state"))?;
    assert_eq!(checked.status.code(), Some(1), "{checked:?}");
    let same_source = "---\ntype: decision\nstatus: open\nsource: github:example-org/widgets#42/review/2\ntier: 1\nquote: the second message settles this question\n---\nA decision.\n";
    fs::write(tree.join("decisions/example.md"), same_source)?;
    assert_eq!(verify(&tree, &root.join("state"))?.status.code(), Some(0));
    remove_scratch(&root)
}

#[test]
fn thread_newest_counts_only_eligible_messages_even_when_an_ineligible_message_is_last(
) -> Result<()> {
    let root = scratch("thread-newest-eligible")?;
    let tree = thread_fixture(&root, 8, true)?;
    let out = thread_run(
        &tree,
        &root.join("state"),
        &[
            "--json",
            "resolve",
            "--thread",
            "--newest",
            "2",
            "github:example-org/widgets#42",
        ],
    )?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let value = data(&out)?;
    assert_eq!(
        value.pointer("/results/0/omitted_messages"),
        Some(&serde_json::json!(1))
    );
    let text = value
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .context("resolved text")?;
    assert!(
        text.contains("#42/comment/4") && text.contains("#42/comment/7"),
        "{text}"
    );
    assert!(
        !text.contains("#42/comment/1") && !text.contains("#42/comment/8"),
        "{text}"
    );
    remove_scratch(&root)
}

#[test]
fn cite_verify_accepts_a_stored_bot_quote_that_thread_resolve_excludes() -> Result<()> {
    let root = scratch("bot-quote-eligible")?;
    let tree = thread_fixture(&root, 3, true)?;
    fs::write(tree.join("decisions/example.md"),"---\ntype: decision\nstatus: open\nsource: github:example-org/widgets#42/comment/2\ntier: 1\nquote: a different message with no settling words\n---\nA decision.\n")?;
    let verified = verify(&tree, &root.join("state"))?;
    assert_eq!(verified.status.code(), Some(0), "{verified:?}");
    assert_eq!(checked(&verified)?, 1);
    let resolved = thread_run(
        &tree,
        &root.join("state"),
        &[
            "--json",
            "resolve",
            "--thread",
            "github:example-org/widgets#42",
        ],
    )?;
    assert_eq!(resolved.status.code(), Some(0), "{resolved:?}");
    let value = data(&resolved)?;
    let text = value
        .pointer("/results/0/text")
        .and_then(Value::as_str)
        .context("resolved text")?;
    assert!(
        !text.contains("#42/comment/2") && !text.contains("build-bot"),
        "{text}"
    );
    remove_scratch(&root)
}

fn configured_thread_fixture(root: &Path, scheme: &str) -> Result<PathBuf> {
    let tree = thread_fixture(root, 3, true)?;
    let config = fs::read_to_string(tree.join("ctx.toml"))?
        .replace("scheme = \"github\"", &format!("scheme = \"{scheme}\""));
    fs::write(
        tree.join("ctx.toml"),
        format!("{config}\n[[sources]]\nid = 'mirror'\nkind = 'echo'\nscheme = 'mirror'\n"),
    )?;
    let document = fs::read_to_string(tree.join("decisions/example.md"))?
        .replace("github:", &format!("{scheme}:"));
    fs::write(tree.join("decisions/example.md"), document)?;
    let path = root.join("data/windows/20261025T120000Z-0000/records.jsonl");
    let mut records = Vec::new();
    for line in fs::read_to_string(&path)?.lines() {
        let mut line: Value = serde_json::from_str(line)?;
        let pointer = line
            .pointer_mut("/record/pointer")
            .context("fixture pointer")?;
        *pointer = Value::String(pointer.as_str().context("text pointer")?.replacen(
            "github:",
            &format!("{scheme}:"),
            1,
        ));
        records.push(line.to_string());
    }
    // Literal `github` grouping follows the pointer's repository, while a configured scheme
    // requires matching stream metadata: a record of the item's stream whose pointer names
    // another repository joins no thread of the stream's items.
    for (locator, text) in [
        ("widgets#42/comment/4", "a second admitted message"),
        ("widgets#43/comment/1", "another item"),
        ("widgets@d56570d", "a commit"),
        ("other#42/comment/99", "a mismatched repository"),
    ] {
        records.push(
            serde_json::json!({
                "source": "github",
                "record": {
                    "pointer": format!("{scheme}:example-org/{locator}"),
                    "stream": "github:example-org/widgets", "ts": "2026-10-25T00:00:03Z",
                    "author": "example-person", "text": text, "raw": {"author_type": "User"},
                },
            })
            .to_string(),
        );
    }
    records.push(
        serde_json::json!({
            "source": "mirror",
            "record": {
                "pointer": "mirror:example-org/widgets#42/comment/1",
                "stream": "mirror:example-org/widgets", "ts": "2026-10-25T00:00:03Z",
                "author": "example-person", "text": "not a GitHub source",
            },
        })
        .to_string(),
    );
    fs::write(path, format!("{}\n", records.join("\n")))?;
    Ok(tree)
}

fn configured_thread_resolve(root: &Path, tree: &Path, pointer: &str) -> Result<Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .env_clear()
        .current_dir(root)
        .arg("--memory")
        .arg(tree)
        .args(["--json", "resolve", "--thread", pointer])
        .env("PATH", "/nonexistent")
        .env("TMPDIR", std::env::temp_dir())
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .output()?;
    assert!(
        output.status.success(),
        "thread records differ: {pointer}; {output:?}"
    );
    let data = data(&output)?;
    Ok(serde_json::json!({
        "records": data.pointer("/results/0/records"),
        "text": data.pointer("/results/0/text"),
        "error": data.pointer("/results/0/error"),
        "omitted": data.pointer("/results/0/omitted_messages"),
    }))
}

fn configured_thread_answer(scheme: &str) -> Value {
    let first = format!("{scheme}:example-org/widgets#42/comment/1");
    let second = format!("{scheme}:example-org/widgets#42/comment/4");
    serde_json::json!({
        "records": [
            {"pointer": first, "ts": "2026-10-25T00:00:00.000000000Z"},
            {"pointer": second, "ts": "2026-10-25T00:00:03.000000000Z"},
        ],
        "text": format!(
            "[2026-10-25T00:00:00+00:00] (person) example-person [top-level]\n{first}\n\
             a different message with no settling words\n\n\
             [2026-10-25T00:00:03+00:00] (person) example-person [top-level]\n{second}\n\
             a second admitted message"
        ),
        "error": null, "omitted": null,
    })
}

#[test]
fn configured_github_scheme_resolves_a_thread_without_a_stored_root() -> Result<()> {
    let mut parity = Vec::new();
    for scheme in ["github", "gh-alt"] {
        let root = scratch(&format!("configured-thread-{scheme}"))?;
        let tree = configured_thread_fixture(&root, scheme)?;
        let item = format!("{scheme}:example-org/widgets#42");
        let comment = format!("{item}/comment/1");
        let data = ctx_memory::config::DataDir::new(root.join("data"));
        let state = ctx_memory::config::StateDir::new(root.join("state/example"));
        let store =
            ctx_memory::store::Store::load(&data, &state, &ctx_memory::store::Keep::everything())?;
        assert!(
            store.get_sourced(&item)?.is_none()
                && ctx_memory::thread::key_in(&store, &item, None)? == item
                && store.thread_key_of(&comment)?.as_deref() == Some(item.as_str()),
            "thread records differ: {scheme}; unstored root={item}, comment key={:?}",
            store.thread_key_of(&comment)?
        );
        drop(store);
        for input in [
            item.clone(),
            comment,
            format!("{item}/review/999"),
            format!("{item}/comment/2"),
        ] {
            let actual = configured_thread_resolve(&root, &tree, &input)?;
            assert_eq!(
                actual,
                configured_thread_answer(scheme),
                "thread records differ: {scheme}; input={input}"
            );
            parity.push(actual.to_string().replace("gh-alt:", "github:"));
        }
        remove_scratch(&root)?;
    }
    assert!(
        parity.windows(2).all(|pair| pair.first() == pair.get(1)),
        "thread records differ: parity={parity:?}"
    );
    Ok(())
}
