//! The grammar `/v1/command` takes, kept for each protocol version.
//!
//! A remote caller sends `/v1/command` an argv, and the server runs it only when its clap parses
//! it and the server's allowlist lets it through. Which argvs those are is part of the protocol: a
//! client that sends a flag its server's clap does not know is refused with a usage error, and one
//! that sends a command its server now refuses fails where it used to work. So the grammar, as
//! [`remote_grammar`] renders it — each remote command's clap tree and what the allowlist
//! refuses — is kept in `tests/protocol/grammar-v<N>.txt` for the protocol version `N` it belongs
//! to, and a change to it that leaves the version as it is fails here.
//!
//! When it fails, the change is a protocol change: bump `VERSION` in `src/protocol.rs` by one
//! (README.md, "Protocol versions"), then write the new version's file with
//!
//! ```text
//! CTX_WRITE_GRAMMAR=1 cargo test --test protocol_grammar
//! ```
//!
//! It writes only the file of a version that has none yet, so it cannot make an unbumped change
//! pass; the files of earlier versions stay as they are, the grammar each of them spoke. A change
//! of value names alone, the `<NAME>`s clap prints, sends nothing new: the test says so, and the
//! bump is then the author's choice, or the current file is deleted and written again in review.

use std::path::PathBuf;

use anyhow::{bail, Context as _, Result};
use ctx_memory::protocol::VERSION;
use ctx_memory::server::grammar::remote_grammar;

/// The variable that makes the test write the grammar file of a version that has none.
const WRITE: &str = "CTX_WRITE_GRAMMAR";

/// The file that holds the grammar of protocol `version`.
fn grammar_file(version: u32) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/protocol")
        .join(format!("grammar-v{version}.txt"))
}

/// The grammar the code renders is the one the file of [`VERSION`] holds, byte for byte.
#[test]
fn the_remote_grammar_is_the_one_its_protocol_version_names() -> Result<()> {
    let rendered = remote_grammar();
    let path = grammar_file(VERSION);
    let shown = path.display();
    let pinned = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("reading {shown}")),
    };
    let next = VERSION + 1;
    match pinned {
        Some(pinned) if pinned == rendered => Ok(()),
        Some(pinned) if without_value_names(&pinned) == without_value_names(&rendered) => bail!(
            "only value names changed in the grammar /v1/command takes ({}). A value name, the \
             <NAME> clap prints, is never sent: a client's argv is the same, so no client breaks. \
             Bump protocol::VERSION in src/protocol.rs to {next} and add \
             tests/protocol/grammar-v{next}.txt if you want the bump anyway; if not, delete \
             {shown} and write it again with `{WRITE}=1 cargo test --test protocol_grammar`, \
             and say in review that only value names changed.",
            first_difference(&pinned, &rendered)
        ),
        Some(pinned) => bail!(
            "the grammar /v1/command takes changed, and protocol {VERSION} still names the one in \
             {shown} ({}). A change to it is a protocol change: bump protocol::VERSION in \
             src/protocol.rs to {next} and add tests/protocol/grammar-v{next}.txt, which \
             `{WRITE}=1 cargo test --test protocol_grammar` writes (README.md, \"Protocol \
             versions\"). {shown} stays as it is.",
            first_difference(&pinned, &rendered)
        ),
        None if std::env::var_os(WRITE).is_some() => {
            std::fs::write(&path, &rendered).with_context(|| format!("writing {shown}"))?;
            eprintln!("wrote {shown}");
            Ok(())
        }
        None => bail!(
            "protocol {VERSION} has no grammar file: add {shown}, which `{WRITE}=1 cargo test \
             --test protocol_grammar` writes"
        ),
    }
}

/// The rendering names what the server runs and what it refuses, so a renderer that lost a part
/// of the grammar cannot pass by matching a file that lost it too.
#[test]
fn the_rendering_names_what_the_server_runs_and_refuses() {
    let rendered = remote_grammar();
    for line in [
        "word sweep: runs",
        "word <any other>: refused",
        "global --memory: one value, <MEMORY>, num_args 1",
        "command sweep",
        "command record show",
        "probe sweep: sweep -> runs",
        "probe delta --write: delta --write -> refused, parsed as local",
        "probe record put: record put x -> refused, parsed as put",
        "probe cite verify --memory: cite verify --memory x -> refused, parsed as forward",
        "pair search --json --verbatim: search --json --verbatim x -> runs",
        "pair delta --threads --write: no argv parses",
        "values search --limit: \"0\" \"1\" \"1000000\"",
    ] {
        assert!(
            rendered.lines().any(|rendered| rendered == line),
            "the rendering has no line {line:?}:\n{rendered}"
        );
    }
}

/// The rendering reads nothing from the environment. An empty `CTX_MEMORY`, which clap would
/// read as a `--memory` it refuses, used to make every probe say `no argv parses`.
#[test]
fn the_rendering_does_not_read_the_environment() {
    let before = remote_grammar();
    let kept = std::env::var_os("CTX_MEMORY");
    std::env::set_var("CTX_MEMORY", "");
    let during = remote_grammar();
    match kept {
        Some(value) => std::env::set_var("CTX_MEMORY", value),
        None => std::env::remove_var("CTX_MEMORY"),
    }
    assert!(
        before == during,
        "an empty CTX_MEMORY changed the rendering, first at: {}",
        first_difference(&before, &during)
    );
}

/// `text` with each value name, the `<NAME>` between angle brackets, emptied to `<>`. A value
/// name is what clap prints for an argument's value; no argv carries it.
fn without_value_names(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    for c in text.chars() {
        match c {
            '<' => {
                inside = true;
                out.push(c);
            }
            '>' if inside => {
                inside = false;
                out.push(c);
            }
            _ if inside => {}
            _ => out.push(c),
        }
    }
    out
}

/// Where the file and the rendering first differ, by line.
fn first_difference(pinned: &str, rendered: &str) -> String {
    let mut pinned_lines = pinned.lines();
    let mut rendered_lines = rendered.lines();
    let mut number = 1_usize;
    loop {
        match (pinned_lines.next(), rendered_lines.next()) {
            (Some(file), Some(code)) if file == code => number += 1,
            (None, None) => return "the two differ only in their line endings".to_owned(),
            (file, code) => {
                return format!(
                    "first at line {number}: the file has {}, the code renders {}",
                    shown(file),
                    shown(code)
                )
            }
        }
    }
}

fn shown(line: Option<&str>) -> String {
    line.map_or_else(|| "nothing".to_owned(), |line| format!("{line:?}"))
}
