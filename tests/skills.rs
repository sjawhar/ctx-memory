//! The skills ship with the package and are read by the agent that runs a cycle, so what
//! they tell it to do is part of the contract.

use std::io::Read as _;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use clap::error::ErrorKind;
use ctx_memory::cli::{parse_argv, Remote};

fn skill(name: &str) -> Result<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("skills")
        .join(name)
        .join("SKILL.md");
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

fn markdown_tree(root: &Path) -> Result<String> {
    let mut pending = vec![root.to_path_buf()];
    let mut text = String::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                std::fs::File::open(&path)?.read_to_string(&mut text)?;
                text.push('\n');
            }
        }
    }
    Ok(text)
}

/// Every `ctx …` command a skill writes in a code span, with each `<placeholder>` filled in, and
/// the command each `ctx_*` read tool it names runs, with `1` for the tool's path, pointer, query
/// or entity.
fn ctx_commands(text: &str) -> Vec<(String, Vec<String>)> {
    let tools: [(&str, &[&str]); 7] = [
        ("ctx_rules", &["rules"]),
        ("ctx_record_show", &["record", "show", "1"]),
        ("ctx_resolve", &["resolve", "1"]),
        ("ctx_open", &["open"]),
        ("ctx_pending", &["pending"]),
        ("ctx_search", &["search", "1"]),
        ("ctx_dossier", &["dossier", "1"]),
    ];
    text.split('`')
        .skip(1)
        .step_by(2)
        .filter_map(|span| {
            if let Some((tool, argv)) = tools.iter().find(|(tool, _)| span == *tool) {
                return Some((
                    (*tool).to_owned(),
                    argv.iter().map(|word| (*word).to_owned()).collect(),
                ));
            }
            let command = span.strip_prefix("ctx ")?;
            let mut filled = String::new();
            let mut rest = command;
            while let Some((before, after)) = rest.split_once('<') {
                filled.push_str(before);
                // `1` parses wherever a placeholder stands: a path, an id or a count.
                filled.push('1');
                rest = after.split_once('>').map_or("", |(_, tail)| tail);
            }
            filled.push_str(rest);
            let argv = filled
                .split_whitespace()
                .map(|word| word.trim_matches('"').to_owned())
                .collect();
            Some((format!("ctx {command}"), argv))
        })
        .collect()
}

/// Whether a command runs only on a machine with its own tree, filling in required arguments
/// a skill leaves out when it only names the command (`ctx dossier`), each with `1`, which
/// parses as a path, an id or a count.
fn runs_only_locally(argv: &[String]) -> Result<bool> {
    let mut argv = argv.to_vec();
    loop {
        match parse_argv(&argv) {
            Ok(cli) => return Ok(cli.command.remote() == Remote::Local),
            Err(error) if error.kind() == ErrorKind::MissingRequiredArgument && argv.len() < 8 => {
                argv.push("1".to_owned());
            }
            Err(error) => bail!("{} does not parse: {error}", argv.join(" ")),
        }
    }
}

/// The scheduled cycle has no tree: every `ctx` command it runs goes to the server, and a
/// command the server does not answer — `fetch`, `state path`, a cursor — fails there. So the
/// skill names no command that runs only on a machine with its own tree.
#[test]
fn the_ingest_skill_names_only_commands_the_server_answers() -> Result<()> {
    let text =
        markdown_tree(&Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/ctx-memory-ingest"))?;
    let commands = ctx_commands(&text);
    assert!(
        commands.len() >= 8,
        "the ingest skill names only {} ctx commands, so this check reads nothing: {commands:?}",
        commands.len()
    );
    let mut local = Vec::new();
    for (written, argv) in &commands {
        if runs_only_locally(argv)? {
            local.push(written.clone());
        }
    }
    assert!(
        local.is_empty(),
        "the ingest skill tells the cycle to run commands only a local tree answers: {local:?}"
    );
    Ok(())
}

/// A maintenance pass runs in the same session as a cycle, with no tree of its own, so its
/// instructions too name only commands the server answers, and some command at all.
#[test]
fn each_maintenance_pass_names_only_commands_the_server_answers() -> Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/ctx-memory-ingest/maintenance");
    let mut passes = 0;
    for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let commands = ctx_commands(&text);
        assert!(
            commands.len() >= 3,
            "{} names only {} ctx commands: {commands:?}",
            path.display(),
            commands.len()
        );
        for (written, argv) in &commands {
            assert!(
                !runs_only_locally(argv)?,
                "{} tells the session to run `{written}`, which only a local tree answers",
                path.display()
            );
        }
        passes += 1;
    }
    assert!(passes >= 1, "the ingest skill keeps no maintenance pass");
    Ok(())
}

/// A file the skill sends the session to read ships beside it: a pointer to a file that is not
/// there leaves the session to guess what it held.
#[test]
fn every_file_the_ingest_skill_names_ships_with_it() -> Result<()> {
    let text =
        markdown_tree(&Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/ctx-memory-ingest"))?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/ctx-memory-ingest");
    let named: Vec<&str> = text
        .split("skill://ctx-memory-ingest/")
        .skip(1)
        .filter_map(|rest| rest.split(['`', ' ', ',', ')']).next())
        .collect();
    assert!(
        named.iter().any(|path| path.starts_with("references/")),
        "the ingest skill names no reference file, so this check reads nothing: {named:?}"
    );
    for path in named {
        assert!(
            root.join(path).is_file(),
            "the ingest skill names skill://ctx-memory-ingest/{path}, which is not in the skill"
        );
    }
    Ok(())
}

fn superseded_by_names_a_record_path(value: &str) -> bool {
    let value = value.trim();
    Path::new(value)
        .extension()
        .is_some_and(|extension| extension == "md")
        || (value.starts_with('<') && value.ends_with('>') && value.contains(".md"))
}

/// A record's `superseded_by` names the replacing record by its path with `.md`, as the reader
/// follows it with `ctx record show`; a bare path names no record. Each `superseded_by:` example
/// the skills give says that form.
#[test]
fn every_superseded_by_example_names_a_record_path_with_md() -> Result<()> {
    assert!(superseded_by_names_a_record_path(" metrics/a.md"));
    assert!(!superseded_by_names_a_record_path(" <kept path>"));
    let mut examples = Vec::new();
    for skill in ["ctx-memory", "ctx-memory-ingest"] {
        let text = markdown_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("skills")
                .join(skill),
        )?;
        for line in text.lines() {
            for rest in line.split("superseded_by:").skip(1) {
                examples.push(rest.split('`').next().unwrap_or_default().to_owned());
            }
        }
    }
    assert!(
        !examples.is_empty(),
        "the skills give no superseded_by example, so this check reads nothing"
    );
    let bare: Vec<&String> = examples
        .iter()
        .filter(|value| !superseded_by_names_a_record_path(value))
        .collect();
    assert!(
        bare.is_empty(),
        "a superseded_by example gives no record path with .md: {bare:?}"
    );
    Ok(())
}

/// An agent's skill list shows each skill by its description, and Oh My Pi cuts a description
/// longer than 100 characters short while it has no compressed copy of it. The reading skill's
/// description, read from its front matter, stays whole at that width.
#[test]
fn the_reading_skill_description_fits_a_skill_list() -> Result<()> {
    let text = skill("ctx-memory")?;
    let front = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map(|(front, _)| front)
        .context("the reading skill has no front matter")?;
    let front: serde_json::Value =
        serde_saphyr::from_str(front).context("parsing the reading skill's front matter")?;
    let description = front
        .get("description")
        .and_then(serde_json::Value::as_str)
        .context("the reading skill's front matter has no string description")?;
    let chars = description.chars().count();
    assert!(
        chars <= 100,
        "the reading skill's description is {chars} characters; a skill list cuts it after 100: {description:?}"
    );
    Ok(())
}

#[test]
fn the_command_check_sees_an_invalid_command_in_an_extracted_reference() -> Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("ctx-skill-coverage-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(root.join("references"))?;
    std::fs::write(root.join("SKILL.md"), "Run `ctx rules --json`.")?;
    std::fs::write(
        root.join("references/thread.md"),
        "Wrong: `ctx fetch`. Right: `ctx search words`.",
    )?;
    let commands = ctx_commands(&markdown_tree(&root)?);
    std::fs::remove_dir_all(&root)?;
    let mut local = Vec::new();
    for (text, argv) in commands {
        if runs_only_locally(&argv)? {
            local.push(text);
        }
    }
    assert_eq!(local, vec!["ctx fetch"]);
    Ok(())
}
