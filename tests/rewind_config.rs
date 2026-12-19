//! `[[ingest.rewind]]` in `ctx.toml`, as loading a tree takes or refuses it, through the `ctx`
//! binary: each built-in kind takes a rewind of a stream it reads, and an entry that names no
//! source, a stream its source does not read, an external source's stream, a malformed time, a
//! `from` not before its `at` or a stream an earlier entry rewinds fails the load.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// One source of each built-in kind and one external source.
const SOURCES: &str = r#"version = 1
id = "example"

[[sources]]
id = "drive"
kind = "drive"
shared_drives = ["0AEXAMPLEDRIVE01"]

[[sources]]
id = "gmail"
kind = "gmail"

[[sources]]
id = "calendar"
kind = "calendar"
calendars = ["primary"]

[[sources]]
id = "slack"
kind = "slack"
workspace = "example"

[[sources]]
id = "github"
kind = "github"

[[sources]]
id = "matrix"
kind = "matrix"
homeserver = "https://matrix.example.org"

[[sources]]
id = "linear"
kind = "linear"
scheme = "linear"
"#;

/// A rewind of `stream` of `source` from 2026-11-01, at 2026-12-01.
fn rewind(source: &str, stream: &str) -> String {
    rewind_at(
        source,
        stream,
        "2026-11-01T00:00:00Z",
        "2026-12-01T00:00:00Z",
    )
}

fn rewind_at(source: &str, stream: &str, from: &str, at: &str) -> String {
    format!(
        "\n[[ingest.rewind]]\nsource = \"{source}\"\nstream = \"{stream}\"\nfrom = \"{from}\"\nat = \"{at}\"\n"
    )
}

/// `ctx cursor show` on a tree whose `ctx.toml` is [`SOURCES`] followed by `rest`: it loads the
/// tree's configuration and reads no source.
fn load(rest: &str) -> Result<Output> {
    let root = std::env::temp_dir().join(format!(
        "ctx-rewind-config-test-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    // A directory of this name is a dead run's: no live process shares this process id.
    let _ = std::fs::remove_dir_all(&root);
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(tree.join("ctx.toml"), format!("{SOURCES}{rest}"))?;
    let output = shown(&root, &tree);
    std::fs::remove_dir_all(&root).with_context(|| format!("removing {}", root.display()))?;
    output
}

fn shown(root: &Path, tree: &Path) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_ctx"))
        .arg("--memory")
        .arg(tree)
        .args(["cursor", "show"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env_remove("CTX_SERVER")
        .output()
        .context("running ctx cursor show")
}

/// Asserts that the load failed as a configuration error, and that its standard error says each
/// of `said`.
fn assert_refused(output: &Output, said: &[&str]) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    for words in said {
        assert!(stderr.contains(words), "{words:?} not in: {stderr}");
    }
}

/// Control for every refusal below: the same sources with no rewind load.
#[test]
fn the_sources_alone_load() -> Result<()> {
    let output = load("")?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Every stream a built-in source reads takes a bare RFC 3339 time as its cursor, so each can
/// be rewound: the Drive changes feed, its Meet folder and each shared drive, the Gmail mailbox,
/// each listed calendar, a Slack channel, a GitHub repository and a Matrix room.
#[test]
fn each_built_in_kind_takes_a_rewind_of_a_stream_it_reads() -> Result<()> {
    let rewinds = [
        ("drive", "drive"),
        ("drive", "meet"),
        ("drive", "shared-drive:0AEXAMPLEDRIVE01"),
        ("gmail", "me"),
        ("calendar", "primary"),
        ("slack", "C0EXAMPLE01"),
        ("slack", "G0EXAMPLE02"),
        ("github", "github:example-org/example"),
        ("matrix", "!family:example.org"),
    ]
    .iter()
    .map(|(source, stream)| rewind(source, stream))
    .collect::<String>();
    let output = load(&rewinds)?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// A stream the source's configuration does not read, or that is not a stream of its kind at
/// all, fails the load, naming the entry by its place and what it names, and why.
#[test]
fn a_rewind_of_a_stream_its_source_does_not_read_fails_the_load_naming_the_entry() -> Result<()> {
    let cases = [
        (
            "drive",
            "shared-drive:0AOTHERDRIVE02",
            "reads the streams drive, meet, shared-drive:0AEXAMPLEDRIVE01",
        ),
        ("gmail", "inbox", "one stream, me"),
        (
            "calendar",
            "team@example.org",
            "reads the calendars primary",
        ),
        ("slack", "general", "Slack conversation id"),
        // A direct message is read only with direct_messages = true.
        ("slack", "D0EXAMPLE03", "Slack conversation id"),
        ("github", "example-org/example", "github:<owner>/<name>"),
        ("matrix", "#family:example.org", "room id"),
    ];
    for (source, stream, why) in cases {
        let output = load(&rewind(source, stream))?;
        assert_refused(
            &output,
            &[
                &format!("ingest.rewind entry 1 (source {source}, stream {stream})"),
                why,
            ],
        );
    }
    Ok(())
}

#[test]
fn a_rewind_that_names_no_configured_source_fails_the_load() -> Result<()> {
    let output = load(&rewind("dropbox", "files"))?;
    assert_refused(
        &output,
        &[
            "ingest.rewind entry 1 (source dropbox, stream files)",
            "no source has id dropbox",
        ],
    );
    Ok(())
}

/// An external source's cursors are its own, which ctx cannot read, so none of its streams can
/// be rewound.
#[test]
fn a_rewind_of_an_external_sources_stream_fails_the_load() -> Result<()> {
    let output = load(&rewind("linear", "ENG"))?;
    assert_refused(
        &output,
        &[
            "ingest.rewind entry 1 (source linear, stream ENG)",
            "external",
        ],
    );
    Ok(())
}

#[test]
fn a_rewind_whose_time_is_not_rfc_3339_fails_the_load() -> Result<()> {
    let output = load(&rewind_at(
        "gmail",
        "me",
        "last week",
        "2026-12-01T00:00:00Z",
    ))?;
    assert_refused(&output, &["from = \"last week\""]);
    Ok(())
}

/// A rewind reads from a time before the fetch it takes effect in: one whose `from` is not
/// before its `at` would move the stream past what it has not read.
#[test]
fn a_rewind_whose_from_is_not_before_its_at_fails_the_load() -> Result<()> {
    let output = load(&rewind_at(
        "gmail",
        "me",
        "2026-12-01T00:00:00Z",
        "2026-12-01T00:00:00Z",
    ))?;
    assert_refused(
        &output,
        &[
            "ingest.rewind entry 1 (source gmail, stream me)",
            "from 2026-12-01T00:00:00Z is not before at 2026-12-01T00:00:00Z",
        ],
    );
    Ok(())
}

#[test]
fn two_rewinds_of_one_stream_fail_the_load() -> Result<()> {
    let output = load(&format!(
        "{}{}{}",
        rewind("gmail", "me"),
        rewind("calendar", "primary"),
        rewind_at(
            "gmail",
            "me",
            "2026-10-01T00:00:00Z",
            "2026-12-01T00:00:00Z"
        )
    ))?;
    assert_refused(
        &output,
        &[
            "ingest.rewind entry 3 (source gmail, stream me)",
            "entry 1 rewinds the same stream",
        ],
    );
    Ok(())
}
