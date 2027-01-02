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

/// `ctx status --date` adds up the Google MCP counts of the data directory and the state base for
/// that Pacific date: each credential with the sources that used it, each product's requests and
/// the daily limit Google answered, as text and with `--json` as data. A date with none says so,
/// and a date not written `YYYY-MM-DD` is refused.
#[test]
fn status_prints_the_google_mcp_counts_of_a_pacific_date() -> Result<()> {
    let tree = fixture_tree()?;
    std::fs::write(tree.join("ctx.toml"), "version = 1\nid = \"status-test\"\n")?;
    let data = tree.join("data");
    let state = tree.join("state");
    std::fs::create_dir_all(state.join("status-test"))?;
    std::fs::create_dir(&data)?;
    std::fs::write(
        data.join("google-mcp-usage.json"),
        serde_json::json!({
            "2026-12-21": {"0123456789ab": {"sources": ["gmail-work"],
                "products": {"gmail": {"requests": 990}}}},
            "2026-12-22": {"0123456789ab": {"sources": ["calendar", "gmail-work"], "products": {
                "calendar": {"requests": 3},
                "gmail": {"requests": 1000, "daily_limit": "Queries per day exhausted."}
            }}}
        })
        .to_string(),
    )?;
    std::fs::write(
        state.join("status-test/google-mcp-usage.json"),
        serde_json::json!({"2026-12-22": {"0123456789ab": {"sources": ["gmail-work"],
            "products": {"gmail": {"requests": 1}}}}})
        .to_string(),
    )?;
    let status = |arguments: &[&str]| {
        let tree = tree.to_str().context("test tree path is not valid UTF-8")?;
        binary()
            .args(["--memory", tree])
            .args(arguments)
            .env("CTX_DATA_DIR", &data)
            .env("CTX_STATE_DIR", &state)
            .env_remove("CTX_SERVER")
            .output()
            .context("running ctx status")
    };
    let outputs = [
        status(&["status", "--date", "2026-12-22"]),
        status(&["--json", "status", "--date", "2026-12-22"]),
        status(&["status", "--date", "2026-12-20"]),
        status(&["status", "--date", "22/12/2026"]),
    ];
    remove_scratch(&tree)?;
    let [text, json, none, refused] = outputs;
    let (text, json, none, refused) = (text?, json?, none?, refused?);

    let stdout =
        |output: &std::process::Output| String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(
        text.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    assert_eq!(
        stdout(&text),
        "Google MCP requests on 2026-12-22 (Pacific):\n\
         credential 0123456789ab: calendar, gmail-work\n  \
         calendar 3 requests\n  \
         gmail 1001 requests; daily limit reached: Queries per day exhausted.\n"
    );
    let json: Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(json.get("command"), Some(&Value::from("status")));
    assert_eq!(
        json.get("data"),
        Some(
            &serde_json::json!({"date": "2026-12-22", "credentials": {"0123456789ab": {
                "sources": ["calendar", "gmail-work"],
                "products": {
                    "calendar": {"requests": 3},
                    "gmail": {"requests": 1001, "daily_limit": "Queries per day exhausted."}
                }
            }}})
        )
    );
    assert_eq!(none.status.code(), Some(0));
    assert_eq!(
        stdout(&none),
        "No Google MCP requests are counted for 2026-12-20 (Pacific).\n"
    );
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("a date is written YYYY-MM-DD"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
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

/// `ctx record show --json` names in `data.cites` every pointer the record cites, read as ctx
/// reads citations everywhere: anywhere in its text, the body included, and a Slack permalink as
/// the message it links. A record that cites nothing gives `[]`, and the text form is unchanged.
#[test]
fn record_show_json_lists_every_pointer_the_record_cites() -> Result<()> {
    let tree = fixture_tree()?;
    let cited = "---\ntype: decision\nstatus: open\ntitle: Cited decision\n---\nAgreed in \
                 slack:C0EXAMPLE01/1700000000.000001 and in \
                 https://acme.slack.com/archives/C0EXAMPLE02/p1700000000000002 too.\n";
    std::fs::write(tree.join("decisions/cited.md"), cited)?;
    let shown = ctx_output(&tree, &["--json", "record", "show", "decisions/cited.md"]);
    let none = ctx_output(&tree, &["--json", "record", "show", "decisions/open.md"]);
    let plain = ctx_output(&tree, &["record", "show", "decisions/cited.md"]);
    remove_scratch(&tree)?;
    let (shown, none, plain) = (shown?, none?, plain?);
    for output in [&shown, &none, &plain] {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let shown: Value = serde_json::from_slice(&shown.stdout)?;
    assert_eq!(
        shown.pointer("/data/cites"),
        Some(&serde_json::json!([
            "slack:C0EXAMPLE01/1700000000.000001",
            "slack:C0EXAMPLE02/1700000000.000002"
        ]))
    );
    let none: Value = serde_json::from_slice(&none.stdout)?;
    assert_eq!(none.pointer("/data/cites"), Some(&serde_json::json!([])));
    assert_eq!(String::from_utf8(plain.stdout)?, cited);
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

/// A tree with one Slack source, whose `ctx.toml` ends with `setting`.
fn slack_tree(setting: &str) -> Result<PathBuf> {
    let tree = scratch()?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n[[sources]]\nid = \"slack\"\nkind = \"slack\"\nworkspace = \"example\"\n{setting}"),
    )?;
    Ok(tree)
}

/// `ctx slack manifest` prints the manifest the app must have for the tree: the five channel
/// scopes while its Slack source leaves `direct_messages` unset, and the nine once it sets
/// `direct_messages = true`. The text it prints is YAML, as Slack's App Manifest page takes it,
/// and holds the manifest `--json` gives.
#[test]
fn slack_manifest_registers_the_scopes_of_the_trees_sign_in() -> Result<()> {
    let five = [
        "channels:history",
        "channels:read",
        "groups:history",
        "groups:read",
        "users:read",
    ];
    let nine = [
        &five[..],
        &["im:history", "im:read", "mpim:history", "mpim:read"],
    ]
    .concat();
    for (setting, scopes) in [("", five.to_vec()), ("direct_messages = true\n", nine)] {
        let tree = slack_tree(setting)?;
        let json = ctx(&tree, &["--json", "slack", "manifest"]);
        let text = binary()
            .arg("--memory")
            .arg(&tree)
            .args(["slack", "manifest"])
            .output();
        remove_scratch(&tree)?;
        let (json, text) = (json?, text?);
        assert_eq!(
            json.pointer("/command"),
            Some(&Value::from("slack manifest"))
        );
        assert_eq!(
            json.pointer("/data/oauth_config/scopes/user"),
            Some(&serde_json::json!(scopes)),
            "the tree's setting: {setting:?}"
        );
        assert!(
            text.status.success(),
            "{}",
            String::from_utf8_lossy(&text.stderr)
        );
        let printed: Value = serde_saphyr::from_str(&String::from_utf8(text.stdout)?)
            .context("parsing the printed manifest as YAML")?;
        assert_eq!(Some(&printed), json.pointer("/data"));
    }
    Ok(())
}

/// `ctx slack login` asks for the scopes of the tree's Slack sources, so it finds the tree
/// first, as every command does. With no tree to find it fails, saying how to name one,
/// before it reads the app's client secret or opens the callback port.
#[test]
fn slack_login_finds_the_tree_before_it_signs_in() -> Result<()> {
    let root = scratch()?;
    let output = binary()
        .args(["slack", "login"])
        .current_dir(&root)
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", &root)
        .env_remove("CTX_MEMORY")
        .env_remove("CTX_SECRET_SLACK_APP")
        .env_remove("CTX_CREDENTIAL_SLACK_APP")
        .env_remove("CTX_CREDENTIAL_SLACK_APP_FILE")
        .stdin(std::process::Stdio::null())
        .output();
    remove_scratch(&root)?;
    let output = output?;
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("could not locate a tree"), "{stderr}");
    assert!(!stderr.contains("client id and secret"), "{stderr}");
    Ok(())
}

/// While `CTX_SESSION_TOKEN_FILE` is set, remote commands send that session token, so a member
/// sign-in would be saved and never sent. `ctx login` refuses before it prints an authorize URL.
#[test]
fn login_refuses_while_a_session_token_file_is_set() -> Result<()> {
    let root = scratch()?;
    let client = root.join("desktop-client.json");
    std::fs::write(
        &client,
        r#"{"installed":{"client_id":"1234567890-fixture.apps.googleusercontent.com","client_secret":"stand-in"}}"#,
    )?;
    let output = binary()
        .args(["login", "--paste"])
        .current_dir(&root)
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", &root)
        .env("CTX_SERVER", "https://ctx.example.invalid")
        .env("CTX_GOOGLE_DESKTOP_CLIENT", &client)
        .env("CTX_SESSION_TOKEN_FILE", root.join("session-token"))
        .env_remove("CTX_MEMORY")
        .env_remove("CTX_SERVER_AUDIENCE")
        .stdin(std::process::Stdio::null())
        .output();
    remove_scratch(&root)?;
    let output = output?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("unset CTX_SESSION_TOKEN_FILE"), "{stderr}");
    assert!(!stderr.contains("accounts.google.com"), "{stderr}");
    Ok(())
}

/// The client secret of a stand-in Slack app, which no Slack workspace knows.
const STAND_IN_SECRET: &str = "stand-in-client-secret";

/// A `--memory` path that holds no `ctx.toml`, one that does not exist or an empty directory,
/// names no tree whose Slack sources the scopes could follow, so `ctx slack login` and `ctx slack
/// manifest` refuse it, saying how to name a tree. The sign-in stops before it reads the app's
/// client secret: with a stand-in one set, it prints no authorize URL.
#[test]
fn slack_commands_refuse_a_path_that_holds_no_tree() -> Result<()> {
    let root = scratch()?;
    let empty = root.join("empty");
    std::fs::create_dir(&empty)?;
    let missing = root.join("missing");
    let mut runs = Vec::new();
    for tree in [&missing, &empty] {
        for command in ["login", "manifest"] {
            let child = binary()
                .arg("--memory")
                .arg(tree)
                .args(["slack", command])
                .current_dir(&root)
                .env("HOME", &root)
                .env("XDG_CONFIG_HOME", &root)
                // No `xdg-open` on this PATH: a sign-in that reaches its URL opens no browser.
                .env("PATH", &root)
                .env(
                    "CTX_CREDENTIAL_SLACK_APP",
                    serde_json::json!({
                        "client_id": "1234567890.0987654321",
                        "client_secret": STAND_IN_SECRET,
                    })
                    .to_string(),
                )
                .env_remove("CTX_SECRET_SLACK_APP")
                .env_remove("CTX_CREDENTIAL_SLACK_APP_FILE")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn();
            runs.push((tree.display().to_string(), command, child.and_then(stopped)));
        }
    }
    remove_scratch(&root)?;
    for (tree, command, output) in runs {
        let output = output?;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        let run = format!("ctx --memory {tree} slack {command}");
        assert_eq!(output.status.code(), Some(2), "{run}: {stderr}");
        assert!(
            stderr.contains("holds no ctx.toml") && stderr.contains("--memory"),
            "{run}: {stderr}"
        );
        assert!(
            !stderr.contains("oauth/v2/authorize") && stdout.is_empty(),
            "{run} printed a URL or a manifest: {stdout}{stderr}"
        );
    }
    Ok(())
}

/// The output of `child` once it exits, or once it is stopped after 20 seconds, as a sign-in
/// that prints its URL and waits for the callback would be.
fn stopped(mut child: std::process::Child) -> std::io::Result<std::process::Output> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while child.try_wait()?.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if child.try_wait()?.is_none() {
        child.kill()?;
    }
    child.wait_with_output()
}
