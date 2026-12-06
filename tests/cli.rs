use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use serde_json::Value;

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> Result<PathBuf> {
    let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-cli-test-{}-{suffix}",
        std::process::id()
    ));
    std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

fn remove_scratch(path: &Path) -> Result<()> {
    std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

fn fixture_tree() -> Result<PathBuf> {
    let tree = scratch()?;
    std::fs::write(tree.join("ctx.toml"), "version = 1\n")?;
    std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    std::fs::create_dir(tree.join("decisions"))?;
    std::fs::write(
        tree.join("decisions/open.md"),
        "---\ntype: decision\nstatus: open\ntitle: Example decision\n---\nOpen decision.\n",
    )?;
    Ok(tree)
}

fn binary() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
}

fn ctx(tree: &Path, arguments: &[&str]) -> Result<Value> {
    let tree = tree.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree])
        .args(arguments)
        .output()
        .context("running ctx")?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// Writes `script` to `path` as an executable, from a child process.
///
/// Tests run on many threads, and a child another thread forks holds a copy of every file this
/// process has open until it execs. A program this process wrote itself could be held open for
/// writing by such a child when ctx runs it, which then fails with "Text file busy". Only the
/// short-lived `sh` below holds the file open, and it starts nothing else.
fn write_executable(path: &Path, script: &str) -> Result<()> {
    let mut writer = std::process::Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    writer
        .stdin
        .take()
        .context("the writer has no standard input")?
        .write_all(script.as_bytes())?;
    let status = writer.wait()?;
    anyhow::ensure!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
    Ok(())
}

fn plugin(bin: &Path, script: &str) -> Result<()> {
    write_executable(&bin.join("ctx-hello"), script)
}

#[test]
fn open_works_without_home_on_a_tree_without_sources() -> Result<()> {
    let tree = fixture_tree()?;
    let tree_text = tree.to_str().context("test tree path is not valid UTF-8")?;
    let path = std::env::var("PATH").context("PATH is not set")?;
    let output = binary()
        .args(["--memory", tree_text, "--json", "open"])
        .env_clear()
        .env("PATH", path)
        .output()
        .context("running ctx open")?;
    remove_scratch(&tree)?;

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(value.get("version"), Some(&serde_json::json!(1)));
    assert_eq!(value.get("command"), Some(&serde_json::json!("open")));
    assert_eq!(
        value
            .get("data")
            .and_then(|data| data.get("items"))
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}

#[test]
fn rules_prints_the_rules_page() -> Result<()> {
    let tree = fixture_tree()?;
    let value = ctx(&tree, &["--json", "rules"])?;
    remove_scratch(&tree)?;

    assert_eq!(
        value.get("data").and_then(|data| data.get("path")),
        Some(&serde_json::json!("rules.md"))
    );
    assert!(value
        .get("data")
        .and_then(|data| data.get("text"))
        .and_then(Value::as_str)
        .is_some_and(|text| text.contains("# Rules")));
    Ok(())
}

/// A writer has to know which fields its record type requires before it writes: the server
/// refuses a record that breaks its type's schema, and the tree owns those schemas. `ctx rules`
/// prints each one after the rules page, in both forms.
#[test]
fn rules_prints_each_schema_the_tree_owns() -> Result<()> {
    let tree = scratch()?;
    std::fs::write(tree.join("ctx.toml"), "version = 1\n")?;
    std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    let schemas = tree.join("schemas");
    std::fs::create_dir(&schemas)?;
    std::fs::write(
        schemas.join("decision.yaml"),
        "type: object\nrequired: [type, status, statement, revisit_by]\n",
    )?;
    std::fs::write(
        schemas.join("metric.yaml"),
        "type: object\nrequired: [type, name, value, unit, as_of]\n",
    )?;
    let tree_text = tree.to_str().context("test tree path is not valid UTF-8")?;
    let printed = binary()
        .args(["--memory", tree_text, "rules"])
        .output()
        .context("running ctx rules")?;
    let value = ctx(&tree, &["--json", "rules"])?;
    remove_scratch(&tree)?;

    let stdout = String::from_utf8(printed.stdout)?;
    assert_eq!(printed.status.code(), Some(0), "{stdout}");
    for expected in [
        "schemas/decision.yaml",
        "required: [type, status, statement, revisit_by]",
        "schemas/metric.yaml",
        "required: [type, name, value, unit, as_of]",
    ] {
        assert!(
            stdout.contains(expected),
            "ctx rules never prints {expected:?}: {stdout}"
        );
    }
    let kinds: Vec<&str> = value
        .pointer("/data/schemas")
        .and_then(Value::as_array)
        .context("the rules answer lists the schemas")?
        .iter()
        .filter_map(|schema| schema.get("kind").and_then(Value::as_str))
        .collect();
    assert_eq!(kinds, ["decision", "metric"], "{value}");
    Ok(())
}

/// A rules page that keeps a cycle log names it in its `cycle_log` field, so a program can tell a
/// cycle's log entry from its records: `ctx rules --json` reports the field, and `null` when the
/// page names none.
#[test]
fn rules_reports_the_cycle_log_the_rules_page_names() -> Result<()> {
    let tree = scratch()?;
    std::fs::write(tree.join("ctx.toml"), "version = 1\n")?;
    std::fs::write(
        tree.join("rules.md"),
        "---\ntype: rules\ncycle_log: logs/cycles.md\n---\n# Rules\n",
    )?;
    let named = ctx(&tree, &["--json", "rules"]);
    std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    let unnamed = ctx(&tree, &["--json", "rules"]);
    remove_scratch(&tree)?;

    let named = named?;
    assert_eq!(
        named.pointer("/data/cycle_log"),
        Some(&serde_json::json!("logs/cycles.md")),
        "{named}"
    );
    let unnamed = unnamed?;
    assert_eq!(
        unnamed.pointer("/data/cycle_log"),
        Some(&serde_json::Value::Null),
        "{unnamed}"
    );
    Ok(())
}

#[test]
fn dossier_page_resolves_a_unique_basename() -> Result<()> {
    let tree = fixture_tree()?;
    let entities = tree.join("entities");
    std::fs::create_dir(&entities).with_context(|| format!("creating {}", entities.display()))?;
    std::fs::write(
        entities.join("alice.md"),
        "---\ntitle: Alice\n---\n# Alice\n",
    )
    .with_context(|| format!("writing {}", entities.display()))?;

    let value = ctx(&tree, &["--json", "dossier", "alice"])?;
    remove_scratch(&tree)?;

    assert_eq!(
        value
            .get("data")
            .and_then(|data| data.get("page"))
            .and_then(|page| page.get("path")),
        Some(&serde_json::json!("entities/alice.md"))
    );
    Ok(())
}

#[test]
fn unknown_command_runs_ctx_dash_name_from_path_with_context_env() -> Result<()> {
    let bin = scratch()?;
    write_executable(
        &bin.join("ctx-hello"),
        "#!/bin/sh\necho \"$CTX_MEMORY|$CTX_JSON|$1\"\n",
    )?;
    let tree = fixture_tree()?;
    let path = std::env::var("PATH").context("PATH is not set")?;
    let tree_text = tree.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree_text, "--json", "hello", "world"])
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .context("running external ctx command")?;
    remove_scratch(&tree)?;
    remove_scratch(&bin)?;

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("{}|1|world", tree.display())
    );
    Ok(())
}

#[test]
fn external_command_rejects_invalid_user_config() -> Result<()> {
    let bin = scratch()?;
    plugin(&bin, "#!/bin/sh\nexit 0\n")?;
    let config_home = scratch()?;
    std::fs::create_dir(config_home.join("ctx"))?;
    std::fs::write(config_home.join("ctx/config.toml"), "memory = 1\n")?;
    let path = std::env::var("PATH").context("PATH is not set")?;
    let output = binary()
        .arg("hello")
        .env("PATH", format!("{}:{path}", bin.display()))
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .context("running external ctx command with invalid user config")?;
    remove_scratch(&config_home)?;
    remove_scratch(&bin)?;

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("config.toml"));
    Ok(())
}

#[test]
fn external_command_removes_inherited_json_without_the_flag() -> Result<()> {
    let bin = scratch()?;
    plugin(&bin, "#!/bin/sh\nprintf '%s\\n' \"${CTX_JSON-unset}\"\n")?;
    let path = std::env::var("PATH").context("PATH is not set")?;
    let output = binary()
        .arg("hello")
        .env_clear()
        .env("PATH", format!("{}:{path}", bin.display()))
        .env("CTX_JSON", "1")
        .output()
        .context("running external ctx command with inherited JSON")?;
    remove_scratch(&bin)?;

    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "unset");
    Ok(())
}

#[test]
fn external_command_removes_inherited_state_without_a_tree() -> Result<()> {
    let bin = scratch()?;
    plugin(
        &bin,
        "#!/bin/sh\nprintf '%s\\n' \"${CTX_STATE_DIR-unset}\"\n",
    )?;
    let path = std::env::var("PATH").context("PATH is not set")?;
    let output = binary()
        .arg("hello")
        .env_clear()
        .env("PATH", format!("{}:{path}", bin.display()))
        .env("CTX_STATE_DIR", "/base")
        .output()
        .context("running external ctx command with inherited state")?;
    remove_scratch(&bin)?;

    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "unset");
    Ok(())
}

#[test]
fn external_command_passes_an_absolute_configured_state_base() -> Result<()> {
    let bin = scratch()?;
    plugin(
        &bin,
        "#!/bin/sh\nprintf '%s\\n' \"${CTX_STATE_DIR-unset}\"\n",
    )?;
    let tree = fixture_tree()?;
    std::fs::write(tree.join("ctx.toml"), "version = 1\nid = \"example\"\n")?;
    let config_home = scratch()?;
    std::fs::create_dir(config_home.join("ctx"))?;
    std::fs::write(
        config_home.join("ctx/config.toml"),
        "state_dir = \"relative-state\"\n",
    )?;
    let tree_text = tree.to_str().context("test tree path is not valid UTF-8")?;
    let path = std::env::var("PATH").context("PATH is not set")?;
    let output = binary()
        .args(["--memory", tree_text, "hello"])
        .env_clear()
        .env("PATH", format!("{}:{path}", bin.display()))
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .context("running external ctx command with relative state")?;
    let expected = std::env::current_dir()?.join("relative-state");
    remove_scratch(&config_home)?;
    remove_scratch(&tree)?;
    remove_scratch(&bin)?;

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        expected
            .to_str()
            .context("expected path is not valid UTF-8")?
    );
    Ok(())
}

#[test]
fn unknown_command_with_no_executable_exits_two() -> Result<()> {
    let output = binary()
        .arg("nonesuch")
        .output()
        .context("running unknown ctx command")?;

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("ctx-nonesuch"));
    Ok(())
}

#[test]
fn json_errors_use_the_error_envelope() -> Result<()> {
    let output = binary()
        .args(["--memory", "/nonexistent", "--json", "sweep"])
        .output()
        .context("running failing ctx sweep")?;

    assert_eq!(output.status.code(), Some(2));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    assert!(value
        .get("error")
        .and_then(|error| error.get("message"))
        .is_some_and(Value::is_string));
    Ok(())
}

/// The writer refuses a record whose quote nothing could check, and `cite verify` is the
/// check a writer runs first. It used to pass such a record with exit 0, so a cycle that
/// read the exit code took it for a checked one.
#[test]
fn cite_verify_fails_on_a_quote_nothing_could_check() -> Result<()> {
    let tree = fixture_tree()?;
    let state = scratch()?;
    // A tree resolves its state directory by its id.
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"cite-unchecked\"\n",
    )?;
    std::fs::write(
        tree.join("decisions/overheard.md"),
        "---\ntype: decision\nstatus: open\ntitle: Overheard\ntier: 1\nquote: \"invented words\"\nsource: \"overheard in standup\"\n---\nA claim nothing checked.\n",
    )?;
    let tree_text = tree.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree_text, "--json", "cite", "verify"])
        .env("CTX_STATE_DIR", &state)
        .output()
        .context("running ctx cite verify")?;
    let help = binary()
        .args(["cite", "verify", "--help"])
        .output()
        .context("running ctx cite verify --help")?;
    remove_scratch(&tree)?;
    remove_scratch(&state)?;

    let value: Value = serde_json::from_slice(&output.stdout)?;
    assert!(
        value
            .pointer("/data/unchecked")
            .and_then(Value::as_array)
            .is_some_and(|unchecked| !unchecked.is_empty()),
        "the quote was not reported unchecked: {value}"
    );
    assert_eq!(output.status.code(), Some(1), "{value}");
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("nothing could check"),
        "the help does not say an unchecked quote fails: {}",
        String::from_utf8_lossy(&help.stdout)
    );
    Ok(())
}

#[test]
fn rules_without_a_rules_page_exits_two() -> Result<()> {
    let tree = scratch()?;
    std::fs::write(tree.join("ctx.toml"), "version = 1\n")?;
    let tree_text = tree.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree_text, "rules"])
        .output()
        .context("running ctx rules")?;
    remove_scratch(&tree)?;

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("rules.md"));
    Ok(())
}

/// Every control character in `text` but a tab or a newline.
fn controls(text: &str) -> Vec<char> {
    text.chars()
        .filter(|character| character.is_control() && !matches!(character, '\t' | '\n'))
        .collect()
}

/// The rules page is the tree's text: `ctx rules` prints it without the controls that would
/// drive a terminal (an `OSC` title ended by `BEL`, a C1 `CSI`), and what followed each stays.
#[test]
fn rules_are_printed_without_control_characters() -> Result<()> {
    let tree = scratch()?;
    std::fs::write(tree.join("ctx.toml"), "version = 1\n")?;
    std::fs::write(
        tree.join("rules.md"),
        "---\ntype: rules\n---\n# Rules\n\nCite \u{1b}]0;owned\u{7}every \u{9b}31mclaim.\n",
    )?;
    let tree_text = tree.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree_text, "rules"])
        .output()
        .context("running ctx rules");
    remove_scratch(&tree)?;
    let output = output?;

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("Cite ]0;ownedevery 31mclaim."),
        "the rules text is missing: {stdout:?}"
    );
    assert_eq!(controls(&stdout), Vec::<char>::new(), "{stdout:?}");
    Ok(())
}

/// A cursor is what a source answered, and `ctx cursor show` prints it without its controls.
#[test]
fn cursors_are_printed_without_control_characters() -> Result<()> {
    let tree = fixture_tree()?;
    let data = tree.join("data");
    std::fs::create_dir(&data)?;
    std::fs::write(
        data.join("cursors.json"),
        "{\"version\":1,\"sources\":{\"echo\":{\"C0EXAMPLE01\":{\"cursor\":\"1700000000.1\\u001b]0;owned\\u0007\\u009b2J\",\"window\":\"20261025T120000Z-0000\"}}}}",
    )?;
    let tree_text = tree.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree_text, "cursor", "show"])
        .env("CTX_DATA_DIR", &data)
        .env("CTX_STATE_DIR", tree.join("state"))
        .output()
        .context("running ctx cursor show");
    remove_scratch(&tree)?;
    let output = output?;

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("echo C0EXAMPLE01 1700000000.1]0;owned2J 20261025T120000Z-0000"),
        "the cursor is missing: {stdout:?}"
    );
    assert_eq!(controls(&stdout), Vec::<char>::new(), "{stdout:?}");
    Ok(())
}

/// Runs `ctx` on a tree, whatever its exit code, with no server configured.
fn ctx_output(tree: &Path, arguments: &[&str]) -> Result<std::process::Output> {
    let tree = tree.to_str().context("test tree path is not valid UTF-8")?;
    binary()
        .args(["--memory", tree])
        .args(arguments)
        .env_remove("CTX_SERVER")
        .output()
        .context("running ctx")
}

/// An update to a record starts from what the record holds now, so `ctx record show` prints it
/// whole, frontmatter and body, as the tree holds it, and names it in the tree's own spelling.
#[test]
fn record_show_prints_the_whole_record() -> Result<()> {
    let tree = fixture_tree()?;
    let text = ctx_output(&tree, &["record", "show", "decisions/open.md"]);
    let json = ctx_output(&tree, &["--json", "record", "show", "decisions//open.md"]);
    remove_scratch(&tree)?;
    let (text, json) = (text?, json?);

    let record =
        "---\ntype: decision\nstatus: open\ntitle: Example decision\n---\nOpen decision.\n";
    assert_eq!(
        text.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&text.stdout), record);
    assert_eq!(
        json.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let value: Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(
        value.get("command"),
        Some(&serde_json::json!("record show"))
    );
    assert_eq!(
        value.pointer("/data/path"),
        Some(&serde_json::json!("decisions/open.md"))
    );
    assert_eq!(
        value.pointer("/data/text"),
        Some(&serde_json::json!(record))
    );
    Ok(())
}

#[test]
fn record_show_json_exposes_parsed_frontmatter_without_changing_text() -> Result<()> {
    let tree = fixture_tree()?;
    let text="---\ntype: question\nstatus: answered\nquotes:\n  - source: echo:C0EXAMPLE01/old\n    quote: 'The answer is yes: proceed.'\n    tier: 2\n---\n# Answer\nThe body stays intact.\n";
    std::fs::write(tree.join("decisions/open.md"), text)?;
    let shown = ctx_output(&tree, &["--json", "record", "show", "decisions/open.md"])?;
    let plain = ctx_output(&tree, &["record", "show", "decisions/open.md"])?;
    remove_scratch(&tree)?;
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
    let shown: Value = serde_json::from_slice(&shown.stdout)?;
    assert_eq!(
        shown.pointer("/data/frontmatter/status"),
        Some(&serde_json::json!("answered"))
    );
    assert_eq!(
        shown.pointer("/data/frontmatter/quotes/0/source"),
        Some(&serde_json::json!("echo:C0EXAMPLE01/old"))
    );
    assert_eq!(shown.pointer("/data/text"), Some(&serde_json::json!(text)));
    assert!(plain.status.success());
    assert_eq!(String::from_utf8(plain.stdout)?, text);
    Ok(())
}

/// A path that names no record of the tree is an error, never empty text: a cycle that read
/// nothing must not take it for an empty record.
#[test]
fn record_show_refuses_a_path_that_names_no_record() -> Result<()> {
    let tree = fixture_tree()?;
    let missing = ctx_output(&tree, &["record", "show", "decisions/missing.md"]);
    let not_markdown = ctx_output(&tree, &["record", "show", "ctx.toml"]);
    remove_scratch(&tree)?;

    for (path, output) in [
        ("decisions/missing.md", missing?),
        ("ctx.toml", not_markdown?),
    ] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{path}: {stderr}");
        assert!(output.stdout.is_empty(), "{path}: {:?}", output.stdout);
        assert!(
            stderr.contains(path),
            "the refusal does not name {path}: {stderr}"
        );
    }
    Ok(())
}

/// `ctx record show` reads the tree and nothing else: a path that climbs out of it, an absolute
/// path, and a symbolic link in the tree that points out of it are each refused, and the file
/// outside is never printed.
#[test]
fn record_show_refuses_a_path_outside_the_tree() -> Result<()> {
    let tree = fixture_tree()?;
    let outside = scratch()?;
    let outcome = (|| -> Result<Vec<(String, std::process::Output)>> {
        let secret = outside.join("secret.md");
        std::fs::write(&secret, "---\ntype: decision\n---\nOUTSIDE THE TREE\n")?;
        std::os::unix::fs::symlink(&secret, tree.join("decisions/linked.md"))?;
        let name = outside
            .file_name()
            .and_then(|name| name.to_str())
            .context("scratch name is not valid UTF-8")?;
        let climbing = format!("../{name}/secret.md");
        let absolute = secret
            .to_str()
            .context("scratch path is not valid UTF-8")?
            .to_owned();
        let mut outputs = Vec::new();
        for path in [climbing, absolute, "decisions/linked.md".to_owned()] {
            let output = ctx_output(&tree, &["record", "show", &path])?;
            outputs.push((path, output));
        }
        Ok(outputs)
    })();
    remove_scratch(&tree)?;
    remove_scratch(&outside)?;

    for (path, output) in outcome? {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{path}: {stdout}{stderr}");
        assert!(
            !stdout.contains("OUTSIDE") && !stderr.contains("OUTSIDE"),
            "{path} printed the file outside the tree: {stdout}{stderr}"
        );
        assert!(
            stderr.contains(&path),
            "the refusal does not name {path}: {stderr}"
        );
    }
    Ok(())
}

/// The window `ctx eligible` tests read, and two later ones.
const ELIGIBLE_WINDOWS: [&str; 3] = [
    "20261025T120000Z-0000",
    "20261025T130000Z-0000",
    "20261025T140000Z-0000",
];

/// One message of a window: pointer, label, author, GitHub's kind of the author, and minute.
type Listed<'a> = (&'a str, &'a str, &'a str, &'a str, u32);

/// A person's comment, an agent's comment, and a commit.
const RULED_MESSAGES: [Listed<'static>; 3] = [
    (
        "github:example-org/tasks#7/comment/11",
        "comment",
        "ada",
        "User",
        1,
    ),
    (
        "github:example-org/tasks#7/comment/12",
        "comment",
        "example-reviewer[bot]",
        "Bot",
        2,
    ),
    (
        "github:example-org/tasks@d56570d",
        "commit",
        "ada",
        "User",
        3,
    ),
];

/// A tree whose GitHub source names `example-person`, with `ingest` as its `[ingest]` table.
fn eligible_tree(root: &Path, ingest: &str) -> Result<PathBuf> {
    let tree = root.join("tree");
    std::fs::create_dir(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n[ingest]\n{ingest}\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n"),
    )?;
    Ok(tree)
}

/// Writes completed window `id` under `root/data`, whose records and delta list `messages`,
/// as a fetch before the eligibility rule wrote them.
fn eligible_window(root: &Path, id: &str, messages: &[Listed<'_>]) -> Result<()> {
    let dir = root.join("data/windows").join(id);
    std::fs::create_dir_all(&dir)?;
    let end = "2026-10-25T12:00:00Z";
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::json!({"version": 1, "window": id, "generated_at": end, "window_end": end,
            "sources": {}, "warnings": [], "exit_status": "ok"})
        .to_string(),
    )?;
    let mut records = Vec::new();
    let mut new_messages = Vec::new();
    for (pointer, label, author, kind, minute) in messages {
        let stream = pointer.split(['#', '@']).next().unwrap_or(pointer);
        let ts = format!("2026-10-25T11:{minute:02}:00Z");
        records.push(
            serde_json::json!({"source": "github", "record": {"pointer": pointer,
                "stream": stream, "ts": ts, "label": label, "author": author,
                "text": "a message", "raw": {"author_type": kind}}})
            .to_string(),
        );
        new_messages.push(
            serde_json::json!({"pointer": pointer, "label": label, "ts": ts,
            "author": author, "is_reply": false, "thread": null, "excerpt": "a message",
            "matches": []}),
        );
    }
    std::fs::write(dir.join("records.jsonl"), records.join("\n") + "\n")?;
    std::fs::write(dir.join("rendered.md"), "# window\n")?;
    std::fs::write(
        dir.join("delta.json"),
        serde_json::json!({"version": 1, "window": id, "window_end": end, "generated_at": end,
            "previous_window": null, "new_messages": new_messages, "unreviewed": [],
            "closed_since_previous": [], "opened_since_previous": []})
        .to_string(),
    )?;
    Ok(())
}

/// Runs `ctx --json` on `tree` with `root`'s state and data directories and `exclude` as
/// `CTX_EXCLUDE`, and returns its `data`.
fn eligible_ctx(tree: &Path, root: &Path, arguments: &[&str], exclude: &str) -> Result<Value> {
    let output = binary()
        .arg("--json")
        .arg("--memory")
        .arg(tree)
        .args(arguments)
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("CTX_EXCLUDE", exclude)
        .env("CTX_SESSION", "test-session")
        .env_remove("CTX_SERVER")
        .output()
        .context("running ctx")?;
    anyhow::ensure!(
        output.status.success(),
        "ctx {arguments:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout)?;
    envelope.get("data").cloned().context("a data envelope")
}

/// Each `(field, field)` of the objects in the array at `path` of `value`.
fn pairs(value: &Value, path: &str, first: &str, second: &str) -> Vec<(String, String)> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let text = |field: &str| {
                        item.get(field)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    };
                    (text(first), text(second))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Each answer `ctx pending` gives while it lists window `id` a page at a time, oldest page
/// first, each page recorded with `ctx marker page` as a cycle records it before the next is
/// listed.
fn pending_pages(tree: &Path, root: &Path, id: &str, exclude: &str) -> Result<Vec<Value>> {
    let mut pages = Vec::new();
    for _ in 0..10 {
        let answer = eligible_ctx(tree, root, &["pending"], exclude)?;
        let last = answer
            .pointer("/windows/0/page/last")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let ends_at = answer
            .pointer("/windows/0/page/ends_at")
            .and_then(Value::as_str)
            .filter(|_| !last)
            .map(str::to_owned);
        pages.push(answer);
        let Some(ends_at) = ends_at else {
            break;
        };
        eligible_ctx(tree, root, &["marker", "page", id, &ends_at], exclude)?;
    }
    Ok(pages)
}

/// The `(ts, pointer)` pairs of each page `ctx pending` lists of window `id`, as
/// [`pending_pages`] reads them.
fn pages_of(
    tree: &Path,
    root: &Path,
    id: &str,
    exclude: &str,
) -> Result<Vec<Vec<(String, String)>>> {
    Ok(pending_pages(tree, root, id, exclude)?
        .iter()
        .map(|answer| pairs(answer, "/delta/new_messages", "ts", "pointer"))
        .collect())
}

/// The strings of the array at `path` of `value`.
fn strings(value: &Value, path: &str) -> Vec<String> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The `pointer` of each object in the array at `path` of `value`.
fn pointers(value: &Value, path: &str) -> Vec<String> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("pointer").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// A person's comment, an agent's comment, a person's comment on a stream [`MIXED_EXCLUDE`]
/// names, a commit, and a later comment of the person.
const MIXED_MESSAGES: [Listed<'static>; 5] = [
    RULED_MESSAGES[0],
    RULED_MESSAGES[1],
    (
        "github:example-org/private#1/comment/21",
        "comment",
        "ada",
        "User",
        4,
    ),
    RULED_MESSAGES[2],
    (
        "github:example-org/tasks#7/comment/15",
        "comment",
        "ada",
        "User",
        5,
    ),
];

/// The `CTX_EXCLUDE` the tests of [`MIXED_MESSAGES`] set.
const MIXED_EXCLUDE: &str = "github:example-org/private#*";

/// The kept rows are exactly what `ctx pending` lists for the window, in its order, with the
/// same exclusion; a message `CTX_EXCLUDE` names is a row dropped as `excluded`. With pages of
/// one message, the pages `ctx pending` lists one by one, as `ctx marker page` records each,
/// list the kept rows, and the first page's boundary cuts the rows as it cuts pending's.
#[test]
fn eligible_kept_rows_are_what_pending_lists() -> Result<()> {
    let exclude = MIXED_EXCLUDE;
    let messages = MIXED_MESSAGES;
    let id = ELIGIBLE_WINDOWS[0];
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    eligible_window(&root, id, &messages)?;
    let kept = eligible_ctx(
        &tree,
        &root,
        &["eligible", "--window", id, "--only", "kept"],
        exclude,
    );
    let every = eligible_ctx(&tree, &root, &["eligible", "--window", id], exclude);
    let pending = eligible_ctx(&tree, &root, &["pending"], exclude);
    remove_scratch(&root)?;
    let (kept, every, pending) = (kept?, every?, pending?);

    let kept_rows = pairs(&kept, "/windows/0/messages", "ts", "pointer");
    let pending_pairs = pairs(&pending, "/delta/new_messages", "ts", "pointer");
    assert_eq!(kept_rows, pending_pairs);
    assert_eq!(
        kept_rows
            .iter()
            .map(|(_, pointer)| pointer.as_str())
            .collect::<Vec<_>>(),
        vec![
            "github:example-org/tasks#7/comment/11",
            "github:example-org/tasks#7/comment/15"
        ]
    );
    assert!(
        pairs(&every, "/windows/0/messages", "pointer", "reason").contains(&(
            "github:example-org/private#1/comment/21".to_owned(),
            "excluded".to_owned()
        )),
        "{every}"
    );

    // Pages of one message, each recorded as a cycle records it.
    let root = scratch()?;
    let tree = eligible_tree(&root, "page_messages = 1")?;
    eligible_window(&root, id, &messages)?;
    let rows = eligible_ctx(&tree, &root, &["eligible", "--window", id], exclude);
    let pages = pages_of(&tree, &root, id, exclude);
    remove_scratch(&root)?;
    let (pages, rows) = (pages?, rows?);

    let union: Vec<(String, String)> = pages.iter().flatten().cloned().collect();
    assert_eq!(union, pending_pairs, "{pages:?}");
    let first_page = pages.first().cloned().unwrap_or_default();
    let boundary = first_page
        .last()
        .cloned()
        .context("the first page lists a message")?;
    for (ts, pointer, verdict) in rows
        .pointer("/windows/0/messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| {
            let text = |field: &str| {
                row.get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            (text("ts"), text("pointer"), text("verdict"))
        })
    {
        if (ts.as_str(), pointer.as_str()) <= (boundary.0.as_str(), boundary.1.as_str())
            && verdict == "kept"
        {
            assert!(first_page.contains(&(ts, pointer)), "{first_page:?}");
        }
    }
    Ok(())
}

/// The pointers the ingest runner needs a disposition for are what the eligibility rule keeps:
/// each window's `listed_pointers` in a `ctx pending` answer are that window's kept rows, in
/// their order, and with pages of one message the pages' `listed_pointers` together are the
/// kept rows, each page's being the messages its delta lists.
#[test]
fn eligible_kept_rows_are_the_pointers_pending_needs_a_disposition_for() -> Result<()> {
    let later: [Listed<'_>; 2] = [
        (
            "github:example-org/tasks#8/comment/31",
            "comment",
            "example-reviewer[bot]",
            "Bot",
            6,
        ),
        (
            "github:example-org/tasks#8/comment/32",
            "comment",
            "ada",
            "User",
            7,
        ),
    ];
    let (first, second) = (ELIGIBLE_WINDOWS[0], ELIGIBLE_WINDOWS[1]);
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    eligible_window(&root, first, &MIXED_MESSAGES)?;
    eligible_window(&root, second, &later)?;
    let kept = [first, second].map(|id| {
        eligible_ctx(
            &tree,
            &root,
            &["eligible", "--window", id, "--only", "kept"],
            MIXED_EXCLUDE,
        )
    });
    let pending = eligible_ctx(&tree, &root, &["pending"], MIXED_EXCLUDE);
    remove_scratch(&root)?;
    let [kept_first, kept_second] = kept;
    let (kept_first, kept_second, pending) = (kept_first?, kept_second?, pending?);
    let kept_first = pointers(&kept_first, "/windows/0/messages");
    let kept_second = pointers(&kept_second, "/windows/0/messages");

    assert_eq!(
        kept_first,
        vec![
            "github:example-org/tasks#7/comment/11",
            "github:example-org/tasks#7/comment/15"
        ]
    );
    assert_eq!(kept_second, vec!["github:example-org/tasks#8/comment/32"]);
    let listed: Vec<(String, Vec<String>)> = pending
        .get("windows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|window| {
            (
                window
                    .get("window")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                strings(window, "/listed_pointers"),
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![
            (first.to_owned(), kept_first.clone()),
            (second.to_owned(), kept_second),
        ],
        "{pending}"
    );

    // Pages of one message, each recorded as the runner records it.
    let root = scratch()?;
    let tree = eligible_tree(&root, "page_messages = 1")?;
    eligible_window(&root, first, &MIXED_MESSAGES)?;
    let pages = pending_pages(&tree, &root, first, MIXED_EXCLUDE);
    remove_scratch(&root)?;
    let pages = pages?;

    assert_eq!(pages.len(), 2, "{pages:?}");
    for page in &pages {
        assert_eq!(
            strings(page, "/windows/0/listed_pointers"),
            pointers(page, "/delta/new_messages"),
            "{page}"
        );
    }
    let union: Vec<String> = pages
        .iter()
        .flat_map(|page| strings(page, "/windows/0/listed_pointers"))
        .collect();
    assert_eq!(union, kept_first, "{pages:?}");
    Ok(())
}

#[test]
fn eligible_lists_each_message_of_a_window_with_its_verdict() -> Result<()> {
    let id = ELIGIBLE_WINDOWS[0];
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    eligible_window(&root, id, &RULED_MESSAGES)?;
    let every = eligible_ctx(&tree, &root, &["eligible", "--window", id], "");
    let dropped = eligible_ctx(
        &tree,
        &root,
        &["eligible", "--window", id, "--only", "dropped"],
        "",
    );
    remove_scratch(&root)?;
    let (every, dropped) = (every?, dropped?);

    assert_eq!(
        pairs(&every, "/windows/0/messages", "verdict", "reason"),
        vec![
            ("kept".to_owned(), "person".to_owned()),
            ("dropped".to_owned(), "bot".to_owned()),
            ("dropped".to_owned(), "commit".to_owned()),
        ]
    );
    assert_eq!(
        every.pointer("/windows/0/kept"),
        Some(&serde_json::json!(1))
    );
    assert_eq!(
        every.pointer("/windows/0/dropped"),
        Some(&serde_json::json!(2))
    );
    assert_eq!(
        every.pointer("/windows/0/by_reason"),
        Some(&serde_json::json!({"person": 1, "commit": 1, "bot": 1}))
    );
    assert_eq!(
        dropped
            .pointer("/windows/0/messages")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    Ok(())
}

#[test]
fn eligible_counts_every_window_from_one() -> Result<()> {
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    for id in ELIGIBLE_WINDOWS {
        eligible_window(&root, id, &RULED_MESSAGES)?;
    }
    let ranged = eligible_ctx(
        &tree,
        &root,
        &[
            "eligible",
            "--from",
            ELIGIBLE_WINDOWS[1],
            "--until",
            ELIGIBLE_WINDOWS[2],
        ],
        "",
    );
    let all = eligible_ctx(
        &tree,
        &root,
        &["eligible", "--from", "20000101T000000Z-0000"],
        "",
    );
    remove_scratch(&root)?;
    let (ranged, all) = (ranged?, all?);

    let windows = |data: &Value| -> Vec<Value> {
        data.get("windows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(
        windows(&ranged)
            .iter()
            .map(|window| window.get("window").cloned().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec![
            serde_json::json!(ELIGIBLE_WINDOWS[1]),
            serde_json::json!(ELIGIBLE_WINDOWS[2])
        ]
    );
    assert!(windows(&ranged)
        .iter()
        .all(|window| window.get("messages").is_none()));
    assert_eq!(windows(&all).len(), 3);
    assert!(windows(&all)
        .iter()
        .all(|window| window.get("kept") == Some(&serde_json::json!(1))));
    Ok(())
}

#[test]
fn starter_schemas_require_an_owner_or_an_owner_note_on_open_records() -> Result<()> {
    let root = scratch()?;
    let tree = root.join("starter");
    let copied = std::process::Command::new("cp")
        .arg("-R")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("starter"))
        .arg(&tree)
        .status()?;
    anyhow::ensure!(copied.success(), "copying the starter tree failed");
    let rules = std::fs::read_to_string(tree.join("rules.md"))?;
    std::fs::write(tree.join("rules.md"), format!("{rules}\n[[questions/q]]\n"))?;
    let mut outputs = Vec::new();
    for (status, extra, wanted, field) in [
        ("open", "", 1, "owner"),
        ("open", "owner: unassigned\n", 1, "owner_note"),
        (
            "open",
            "owner: unassigned\nowner_note: the thread names no one\n",
            0,
            "",
        ),
        ("answered", "", 0, ""),
        (
            "superseded",
            "superseded_by: questions/source-coverage.md\n",
            0,
            "",
        ),
    ] {
        std::fs::write(tree.join("questions/q.md"),format!("---\ntype: question\nstatus: {status}\nquestion: Who owns the work?\nrevisit_by: 2027-01-22\ntier: 3\nquote: Who owns the work?\nsource: example-person discussion\n{extra}---\n# Ownership\n"))?;
        let output = binary().arg("--memory").arg(&tree).arg("sweep").output()?;
        outputs.push((output, wanted, field));
    }
    remove_scratch(&root)?;
    for (output, wanted, field) in outputs {
        let text = String::from_utf8(output.stdout)?;
        assert_eq!(output.status.code(), Some(wanted), "{text}");
        if !field.is_empty() {
            assert!(text.contains(field), "{text}");
        }
    }
    Ok(())
}
