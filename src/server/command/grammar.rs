//! The grammar `/v1/command` takes, kept for each protocol version.
//!
//! A remote caller sends `/v1/command` an argv, and the server runs it only when its clap parses
//! it and its allowlist ([`super::ALLOWED`], [`super::allowed`]) lets it through. Which argvs those
//! are is part of the protocol: a client that sends a flag its server's clap does not know is
//! refused with a usage error, and one that sends a command its server now refuses fails where it
//! used to work. So the grammar, as [`remote_grammar`] renders it, is kept in
//! `tests/protocol/grammar-v<N>.txt` for the protocol version `N` it belongs to, and a change to it
//! that leaves the version as it is fails this module's snapshot test.
//!
//! When it fails, the change is a protocol change: bump `VERSION` in `src/protocol.rs` by one
//! (README.md, "Protocol versions"), then write the new version's file with
//!
//! ```text
//! CTX_WRITE_GRAMMAR=1 cargo test --lib server::command::grammar
//! ```
//!
//! It writes only the file of a version that has none yet, so it cannot make an unbumped change
//! pass; the files of earlier versions stay as they are, the grammar each of them spoke. A change
//! of value names alone, the `<NAME>`s clap prints, sends nothing new: the test says so, and the
//! bump is then the author's choice, or the current file is deleted and written again in review.

use std::path::PathBuf;

use anyhow::{bail, Context as _, Result};
use clap::{Arg, ArgAction, ArgGroup, CommandFactory as _, FromArgMatches as _};

use super::{allowed, ALLOWED};
use crate::cli::{self, Remote};
use crate::protocol::{self, VERSION};

/// The values a probe gives an argument that takes one, tried in this order until clap accepts
/// the argv: words most value parsers take, then each possible value of the command's arguments.
const PROBE_VALUES: &[&str] = &["x", "1", "x=y", "absent"];

/// The values each argument that takes one is tried with, alone in an argv clap otherwise
/// accepts, to say which of them its value parser takes and whether the allowlist check answers
/// it as it answers that argv. A change of parser shows only where it changes which of these it
/// takes: a number that may no longer be 0 or above a million, or that no longer takes 2^64, a
/// path that may no longer be empty; and a refusal that turns on a value only where it turns on
/// one of these, an absolute path among them.
const SAMPLE_VALUES: &[&str] = &[
    "",
    "-1",
    "0",
    "1",
    "1000000",
    "18446744073709551616",
    "/x",
    "a,b",
    "absent",
    "x",
    "x=y",
    "2026-01-01T00:00:00Z",
];

/// The grammar [`protocol::COMMAND_ROUTE`] takes, as text: what a remote caller may send and
/// what the server refuses, one fact a line, the same text for the same grammar.
///
/// Every line is read from the code, none is written out by hand, and none depends on the
/// order the code declares commands, arguments or possible values in, nor on the environment
/// (clap's `env` bindings are left out, so `CTX_MEMORY` changes nothing):
///
/// - `word`: each first word the allowlist check lets through before clap is asked, then any
///   other word and no word at all, which it refuses.
/// - `global` and `command`: clap's tree for the global flags and for each command a remote
///   caller may run, each subcommand, constraining group and argument with its names, its
///   positional index, what clap does with it, its value names and how many values it takes,
///   and its default and possible values. clap's own `help` subcommand and `--help` and
///   `--version` flags, which every command has alike, are left out.
/// - `probe` and `pair`: for each of those commands that takes no subcommand, with its own
///   arguments and the global ones, the shortest argv clap accepts, alone, with each optional
///   argument, and with each two of them, with what the allowlist check answers for it: `runs`,
///   or `refused` and the [`cli::Command::remote`] class of clap's parse. A probe for which no
///   argv of up to two added arguments parses says `no argv parses`, which is how a conflict
///   between two arguments, a global one among them, shows. It shows too where the two run
///   together but no one value of the probe's set fits both, since every argument of a probe is
///   given the same value: `open --kind` takes only `meeting`, and `--linked` only `FIELD=VALUE`.
/// - `values`: which of a fixed set of sample values each argument that takes one accepts, a
///   global one in each command, so a new value parser shows where it takes another set of them.
fn remote_grammar() -> String {
    let mut root = without_env(cli::Cli::command());
    root.build();
    let parser = Parser(root.clone());
    let mut lines = vec![format!(
        "# The grammar {} takes. README.md, \"Protocol versions\", says how to change it.",
        protocol::COMMAND_ROUTE
    )];
    words(&mut lines, &root);
    let root_args = own_args(&root, &[]);
    for arg in &root_args {
        let scope = if arg.is_global_set() {
            "global"
        } else {
            "root"
        };
        lines.push(format!("{scope} {}", describe_arg(arg)));
    }
    let globals: Vec<&str> = root_args
        .iter()
        .filter(|arg| arg.is_global_set())
        .map(|arg| arg.get_id().as_str())
        .collect();
    let global_args: Vec<&Arg> = root_args
        .iter()
        .copied()
        .filter(|arg| arg.is_global_set())
        .collect();
    let mut leaves = Vec::new();
    for command in subcommands(&root) {
        if first_word_runs(command.get_name()) {
            tree(
                &mut lines,
                &mut leaves,
                &[command.get_name()],
                command,
                &globals,
            );
        }
    }
    for (path, leaf) in &leaves {
        let mut declared = own_args(leaf, &globals);
        declared.extend(global_args.iter().copied());
        declared.sort_by_cached_key(|arg| (!arg.is_positional(), arg.get_index(), label(arg)));
        probe_leaf(&mut lines, &parser, path, &declared);
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// clap's parse of an argv, by a copy of the command tree without its `env` bindings.
struct Parser(clap::Command);

impl Parser {
    fn parse(&self, argv: &[String]) -> Option<cli::Cli> {
        let matches = self
            .0
            .clone()
            .try_get_matches_from(std::iter::once("ctx").chain(argv.iter().map(String::as_str)))
            .ok()?;
        cli::Cli::from_arg_matches(&matches).ok()
    }
}

/// An argv clap accepts: the arguments it gives, the one value it gives each, and clap's parse.
struct Found<'command> {
    given: Vec<&'command Arg>,
    value: String,
    argv: Vec<String>,
    parsed: cli::Cli,
}

/// `command` with no argument read from the environment, here or below.
fn without_env(command: clap::Command) -> clap::Command {
    command
        .mut_args(|arg| arg.env(None::<&'static str>))
        .mut_subcommands(without_env)
}

/// Whether the allowlist check lets `word` alone run, before clap is asked.
fn first_word_runs(word: &str) -> bool {
    allowed(&[word.to_owned()], None).is_ok()
}

/// The `word` lines. A first word the allowlist refuses is refused before clap reads it, as
/// any word clap does not know is, so only the words that run are named one by one: a new
/// command of this machine's own changes nothing a remote caller can send.
fn words(lines: &mut Vec<String>, root: &clap::Command) {
    let known: Vec<&str> = subcommands(root)
        .into_iter()
        .map(clap::Command::get_name)
        .collect();
    for name in known.iter().filter(|name| first_word_runs(name)) {
        lines.push(format!("word {name}: runs"));
    }
    let mut unknown: Vec<&str> = ALLOWED
        .iter()
        .copied()
        .filter(|name| !known.contains(name))
        .collect();
    unknown.sort_unstable();
    for name in unknown {
        let answer = verdict(&allowed(&[name.to_owned()], None));
        lines.push(format!(
            "word {name}: {answer} (clap knows no such command)"
        ));
    }
    lines.push(format!(
        "word <any other>: {}",
        verdict(&allowed(&["no-such-command".to_owned()], None))
    ));
    lines.push(format!("word <none>: {}", verdict(&allowed(&[], None))));
}

/// The commands clap's tree holds below `command`, by name, without the `help` subcommand clap
/// adds to every command that has subcommands.
fn subcommands(command: &clap::Command) -> Vec<&clap::Command> {
    let mut found: Vec<&clap::Command> = command
        .get_subcommands()
        .filter(|subcommand| {
            command.is_disable_help_subcommand_set() || subcommand.get_name() != "help"
        })
        .collect();
    found.sort_by_key(|subcommand| subcommand.get_name());
    found
}

/// The arguments `command` declares, positionals in their order and then options by name:
/// neither clap's own `--help` and `--version` nor a global argument the root declares
/// (`globals`) and clap copied down.
fn own_args<'command>(command: &'command clap::Command, globals: &[&str]) -> Vec<&'command Arg> {
    let mut args: Vec<&Arg> = command
        .get_arguments()
        .filter(|arg| {
            !matches!(
                arg.get_action(),
                ArgAction::Help | ArgAction::HelpShort | ArgAction::HelpLong | ArgAction::Version
            )
        })
        .filter(|arg| !globals.contains(&arg.get_id().as_str()))
        .collect();
    args.sort_by_cached_key(|arg| (!arg.is_positional(), arg.get_index(), label(arg)));
    args
}

/// Writes `command` at `path` and everything below it, and keeps each command that takes no
/// subcommand in `leaves`, for its probes.
fn tree<'command>(
    lines: &mut Vec<String>,
    leaves: &mut Vec<(Vec<&'command str>, &'command clap::Command)>,
    path: &[&'command str],
    command: &'command clap::Command,
    globals: &[&str],
) {
    let mut aliases: Vec<&str> = command.get_all_aliases().collect();
    aliases.sort_unstable();
    let aliases = if aliases.is_empty() {
        String::new()
    } else {
        format!(" (aliases {})", aliases.join(" "))
    };
    lines.push(format!("command {}{aliases}", path.join(" ")));
    let mut groups: Vec<String> = command
        .get_groups()
        .filter_map(|group| describe_group(command, group))
        .collect();
    groups.sort();
    for group in groups {
        lines.push(format!("  group {group}"));
    }
    for arg in own_args(command, globals) {
        lines.push(format!("  arg {}", describe_arg(arg)));
    }
    let children = subcommands(command);
    if children.is_empty() {
        leaves.push((path.to_vec(), command));
    }
    for child in children {
        let mut below = path.to_vec();
        below.push(child.get_name());
        tree(lines, leaves, &below, child, globals);
    }
}

/// One argument as the grammar names it, by the name a caller writes ([`label`]): then its
/// other names or its positional index, and each thing about it that changes what clap accepts.
/// Its id, a Rust field's name no caller writes, is left out.
fn describe_arg(arg: &Arg) -> String {
    let mut parts = Vec::new();
    if arg.is_positional() {
        parts.push(arg.get_index().map_or_else(
            || "positional".to_owned(),
            |index| format!("positional {index}"),
        ));
    } else {
        let mut names = Vec::new();
        if arg.get_long().is_some() {
            names.extend(arg.get_short().map(|short| format!("-{short}")));
        }
        let shorts = arg.get_all_short_aliases().unwrap_or_default();
        names.extend(shorts.into_iter().map(|short| format!("-{short}")));
        let longs = arg.get_all_aliases().unwrap_or_default();
        names.extend(longs.into_iter().map(|long| format!("--{long}")));
        names.sort();
        if !names.is_empty() {
            parts.push(format!("also {}", names.join(" ")));
        }
    }
    let action = arg.get_action();
    parts.push(match action {
        ArgAction::Set => "one value".to_owned(),
        ArgAction::Append => "values, repeatable".to_owned(),
        ArgAction::SetTrue => "flag".to_owned(),
        ArgAction::SetFalse => "flag that sets false".to_owned(),
        ArgAction::Count => "counted flag".to_owned(),
        other => format!("{other:?}"),
    });
    if action.takes_values() {
        if let Some(names) = arg.get_value_names() {
            let names: Vec<String> = names.iter().map(|name| format!("<{name}>")).collect();
            parts.push(names.join(" "));
        }
        if let Some(range) = arg.get_num_args() {
            parts.push(format!("num_args {range}"));
        }
        let defaults: Vec<String> = arg
            .get_default_values()
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        if !defaults.is_empty() {
            parts.push(format!("default {}", defaults.join(",")));
        }
        let possible = possible_values(arg);
        if !possible.is_empty() {
            parts.push(format!("one of {}", possible.join("|")));
        }
        if let Some(delimiter) = arg.get_value_delimiter() {
            parts.push(format!("split at {delimiter:?}"));
        }
    }
    for (set, name) in [
        (arg.is_required_set(), "required"),
        (arg.is_last_set(), "after --"),
        (arg.is_require_equals_set(), "needs ="),
        (
            arg.is_allow_hyphen_values_set(),
            "takes values that start with -",
        ),
        (
            arg.is_allow_negative_numbers_set(),
            "takes negative numbers",
        ),
        (arg.is_exclusive_set(), "exclusive"),
        (arg.is_trailing_var_arg_set(), "takes the rest"),
        (arg.is_ignore_case_set(), "any case"),
    ] {
        if set {
            parts.push(name.to_owned());
        }
    }
    format!("{}: {}", label(arg), parts.join(", "))
}

/// The possible values clap names for `arg`, by name.
fn possible_values(arg: &Arg) -> Vec<String> {
    let mut possible: Vec<String> = arg
        .get_possible_values()
        .iter()
        .map(|value| value.get_name().to_owned())
        .collect();
    possible.sort();
    possible
}

/// One group of `command` as the grammar names it, by its arguments' [`label`]s, with whether
/// one of them is required and whether several may be given; `None` for a group that does
/// neither, which accepts every argv it would without it. clap's derive makes one such group
/// for each struct of arguments, named after the Rust type.
fn describe_group(command: &clap::Command, group: &ArgGroup) -> Option<String> {
    let required = group.is_required_set();
    let several = group.clone().is_multiple();
    if !required && several {
        return None;
    }
    let mut args: Vec<String> = group
        .get_args()
        .map(|id| {
            command
                .get_arguments()
                .find(|arg| arg.get_id() == id)
                .map_or_else(|| id.as_str().to_owned(), label)
        })
        .collect();
    args.sort();
    let mut text = format!("of {}", args.join(" "));
    if required {
        text.push_str(", one required");
    }
    if several {
        text.push_str(", several");
    }
    Some(text)
}

/// How the grammar names one argument: its long name, its short one, or its value name.
fn label(arg: &Arg) -> String {
    if let Some(long) = arg.get_long() {
        return format!("--{long}");
    }
    if let Some(short) = arg.get_short() {
        return format!("-{short}");
    }
    let name = arg
        .get_value_names()
        .and_then(|names| names.first())
        .map_or_else(|| arg.get_id().as_str().to_uppercase(), ToString::to_string);
    format!("<{name}>")
}

/// Writes the `probe`, `pair` and `values` lines of the command at `path`, whose arguments,
/// its own and the global ones, are `declared`.
fn probe_leaf(lines: &mut Vec<String>, parser: &Parser, path: &[&str], declared: &[&Arg]) {
    let named = path.join(" ");
    let values = probe_values(declared);
    let base = shortest(parser, path, declared, &[], &values);
    lines.push(format!("probe {named}: {}", probed(base.as_ref())));
    let optional: Vec<&Arg> = declared
        .iter()
        .copied()
        .filter(|arg| !arg.is_required_set())
        .collect();
    let mut found = Vec::new();
    for arg in &optional {
        let alone = shortest(parser, path, declared, &[arg], &values);
        lines.push(format!(
            "probe {named} {}: {}",
            label(arg),
            probed(alone.as_ref())
        ));
        found.push((*arg, alone));
    }
    for (at, first) in optional.iter().enumerate() {
        for second in optional.iter().skip(at + 1) {
            let both = shortest(parser, path, declared, &[first, second], &values);
            lines.push(format!(
                "pair {named} {} {}: {}",
                label(first),
                label(second),
                probed(both.as_ref())
            ));
        }
    }
    let required = declared.iter().copied().filter(|arg| arg.is_required_set());
    let with_values = required
        .map(|arg| (arg, base.as_ref()))
        .chain(found.iter().map(|(arg, alone)| (*arg, alone.as_ref())))
        .filter(|(arg, _)| arg.get_action().takes_values());
    let mut value_lines = Vec::new();
    for (arg, within) in with_values {
        if let Some(within) = within {
            let answer = verdict(&allowed(&within.argv, Some(&within.parsed)));
            let accepted = accepted_values(arg, |value| {
                let argv = assemble(
                    path,
                    declared,
                    &within.given,
                    &within.value,
                    Some((arg, value)),
                );
                let parsed = parser.parse(&argv)?;
                let given = verdict(&allowed(&argv, Some(&parsed)));
                Some((given != answer).then_some(given))
            });
            value_lines.push(format!("values {named} {}: {accepted}", label(arg)));
        }
    }
    value_lines.sort();
    lines.extend(value_lines);
}

/// Which of the sample values, and of `arg`'s possible values, clap accepts, each quoted:
/// `answer` is `None` for a value clap refuses, and for one it accepts, the allowlist check's
/// answer when it differs from its answer for the argv the value was tried in, written after the
/// value as `="refused"` or `="runs"`, so a refusal that turns on a value shows.
fn accepted_values(arg: &Arg, answer: impl Fn(&str) -> Option<Option<&'static str>>) -> String {
    let mut samples: Vec<String> = SAMPLE_VALUES
        .iter()
        .map(|value| (*value).to_owned())
        .collect();
    for value in possible_values(arg) {
        if !samples.contains(&value) {
            samples.push(value);
        }
    }
    let accepted: Vec<String> = samples
        .iter()
        .filter_map(|value| match answer(value)? {
            None => Some(format!("{value:?}")),
            Some(differs) => Some(format!("{value:?}={differs:?}")),
        })
        .collect();
    if accepted.is_empty() {
        "none".to_owned()
    } else {
        accepted.join(" ")
    }
}

/// The values a probe tries for every value it gives: [`PROBE_VALUES`], then each possible
/// value of the command's arguments, by name.
fn probe_values(args: &[&Arg]) -> Vec<String> {
    let mut values: Vec<String> = PROBE_VALUES
        .iter()
        .map(|value| (*value).to_owned())
        .collect();
    let mut possible: Vec<String> = args.iter().flat_map(|arg| possible_values(arg)).collect();
    possible.sort();
    for value in possible {
        if !values.contains(&value) {
            values.push(value);
        }
    }
    values
}

/// The shortest argv for the command at `path`, whose arguments are `declared`, that clap
/// accepts with `targets` given: its required arguments, `targets`, and as few of its other
/// arguments as what `targets` require needs, up to two, each value one of
/// `values`, the same for all. The first that parses, trying fewer added arguments first and
/// them in `declared`'s order.
fn shortest<'command>(
    parser: &Parser,
    path: &[&str],
    declared: &[&'command Arg],
    targets: &[&'command Arg],
    values: &[String],
) -> Option<Found<'command>> {
    let required: Vec<&Arg> = declared
        .iter()
        .copied()
        .filter(|arg| arg.is_required_set())
        .collect();
    let optional: Vec<&Arg> = declared
        .iter()
        .copied()
        .filter(|arg| !arg.is_required_set())
        .filter(|arg| !targets.iter().any(|target| target.get_id() == arg.get_id()))
        .collect();
    // No added argument, then each one, then each two of them.
    let mut helpers: Vec<Vec<&Arg>> = vec![Vec::new()];
    helpers.extend(optional.iter().map(|arg| vec![*arg]));
    for (at, first) in optional.iter().enumerate() {
        helpers.extend(
            optional
                .iter()
                .skip(at + 1)
                .map(|second| vec![*first, *second]),
        );
    }
    for added in &helpers {
        let mut given = required.clone();
        given.extend(targets.iter().copied());
        given.extend(added.iter().copied());
        for value in values {
            let argv = assemble(path, declared, &given, value, None);
            if let Some(parsed) = parser.parse(&argv) {
                return Some(Found {
                    given,
                    value: value.clone(),
                    argv,
                    parsed,
                });
            }
        }
    }
    None
}

/// The argv that gives the command at `path` the arguments `given`, each value `value` but the
/// one `instead` names, which gets its own: the options first, then the positionals in their
/// order. clap fills positionals in order, so a positional is given with every positional of
/// `declared`, the command's arguments, before it.
fn assemble(
    path: &[&str],
    declared: &[&Arg],
    given: &[&Arg],
    value: &str,
    instead: Option<(&Arg, &str)>,
) -> Vec<String> {
    let value_of = |arg: &Arg| match instead {
        Some((other, own)) if other.get_id() == arg.get_id() => own,
        _ => value,
    };
    let mut argv: Vec<String> = path.iter().map(|word| (*word).to_owned()).collect();
    let mut positionals: Vec<&Arg> = Vec::new();
    for arg in given {
        if arg.is_positional() {
            positionals.push(arg);
        } else {
            argv.extend(tokens(arg, value_of(arg)));
        }
    }
    if let Some(last) = positionals.iter().filter_map(|arg| arg.get_index()).max() {
        for arg in declared {
            let before = arg.get_index().is_some_and(|index| index < last);
            let missing = !positionals
                .iter()
                .any(|given| given.get_id() == arg.get_id());
            if arg.is_positional() && before && missing {
                positionals.push(arg);
            }
        }
    }
    positionals.sort_by_key(|arg| arg.get_index());
    let mut separated = false;
    for arg in positionals {
        if arg.is_last_set() && !separated {
            argv.push("--".to_owned());
            separated = true;
        }
        argv.extend(tokens(arg, value_of(arg)));
    }
    argv
}

/// The words that give `arg` once, each value `value`: its name, and as many values as it
/// takes at the least, one at the least.
fn tokens(arg: &Arg, value: &str) -> Vec<String> {
    let count = arg
        .get_num_args()
        .map_or(1, |range| range.min_values().max(1));
    let values = std::iter::repeat_n(value, count).map(str::to_owned);
    if arg.is_positional() {
        return values.collect();
    }
    let name = label(arg);
    if !arg.get_action().takes_values() {
        return vec![name];
    }
    if arg.is_require_equals_set() {
        return vec![format!("{name}={value}")];
    }
    std::iter::once(name).chain(values).collect()
}

/// What a probe found: the argv and what the allowlist check answers for it, or that none
/// parses.
fn probed(found: Option<&Found<'_>>) -> String {
    let Some(found) = found else {
        return "no argv parses".to_owned();
    };
    let answer = match allowed(&found.argv, Some(&found.parsed)) {
        Ok(()) => "runs".to_owned(),
        Err(_) => format!(
            "refused, parsed as {}",
            remote_class(found.parsed.command.remote())
        ),
    };
    format!("{} -> {answer}", found.argv.join(" "))
}

/// What the allowlist check answered, in a word.
fn verdict(answer: &Result<(), String>) -> &'static str {
    if answer.is_ok() {
        "runs"
    } else {
        "refused"
    }
}

/// The name of a [`Remote`] class, without what it carries.
fn remote_class(remote: Remote<'_>) -> &'static str {
    match remote {
        Remote::Local => "local",
        Remote::Forward => "forward",
        Remote::Put { .. } => "put",
        Remote::PutBatch { .. } => "put-batch",
        Remote::Rm { .. } => "rm",
        Remote::Change { .. } => "change",
        Remote::MarkerAdvance { .. } => "marker-advance",
        Remote::MarkerPage { .. } => "marker-page",
        Remote::Context { .. } => "context",
        Remote::Protocol => "protocol",
        Remote::Settle(_) => "settle",
    }
}

/// The variable that makes the snapshot test write the grammar file of a version that has none.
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
             {shown} and write it again with `{WRITE}=1 cargo test --lib server::command::grammar`, \
             and say in review that only value names changed.",
            first_difference(&pinned, &rendered)
        ),
        Some(pinned) => bail!(
            "the grammar /v1/command takes changed, and protocol {VERSION} still names the one in \
             {shown} ({}). A change to it is a protocol change: bump protocol::VERSION in \
             src/protocol.rs to {next} and add tests/protocol/grammar-v{next}.txt, which \
             `{WRITE}=1 cargo test --lib server::command::grammar` writes (README.md, \"Protocol \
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
             --lib server::command::grammar` writes"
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
        "probe open --kind: open --kind meeting -> runs",
        "values open --kind: \"meeting\" \"standing\"",
    ] {
        assert!(
            rendered.lines().any(|rendered| rendered == line),
            "the rendering has no line {line:?}:\n{rendered}"
        );
    }
}

/// A server of protocol 3 refuses `open --kind`: the grammar it speaks, which
/// `tests/protocol/grammar-v3.txt` keeps, gives `open` no such argument, so its clap answers the
/// argv with a usage error, exit 2, and runs nothing. A server of this protocol runs it. The v3
/// file's own `open` lines are the control that the file was read and holds the command.
#[test]
fn a_protocol_3_server_refuses_open_kind_and_this_one_runs_it() -> Result<()> {
    let path = grammar_file(3);
    let v3 =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let open: Vec<&str> = v3
        .lines()
        .skip_while(|line| *line != "command open")
        .skip(1)
        .take_while(|line| line.starts_with("  "))
        .collect();
    assert!(
        open.contains(&"  arg --overdue: flag"),
        "{} names no `open` argument: {open:?}",
        path.display()
    );
    assert!(
        open.iter().all(|line| !line.starts_with("  arg --kind")),
        "{open:?}"
    );
    assert!(
        v3.lines()
            .any(|line| line == "probe open --overdue: open --overdue -> runs"),
        "{} has no `open` probe",
        path.display()
    );
    assert!(
        v3.lines()
            .all(|line| !line.starts_with("probe open --kind")),
        "{v3}"
    );

    let rendered = remote_grammar();
    assert!(
        rendered
            .lines()
            .any(|line| line == "probe open --kind: open --kind meeting -> runs"),
        "this server does not run open --kind meeting:\n{rendered}"
    );
    Ok(())
}

/// The snapshot holds with `CTX_MEMORY` set empty, which clap reads as a `--memory` the server
/// refuses: a renderer or a parse that reads the environment makes every probe say
/// `no argv parses` there. The snapshot test runs again in a child process of its own with the
/// variable set, since this process's tests share their environment. When only that run fails,
/// the grammar did not change: the renderer reads the environment, and the failure says so
/// instead of asking for a new protocol version.
#[test]
fn the_snapshot_holds_with_an_empty_ctx_memory() -> Result<()> {
    let child = crate::test_environment::run_child(
        "server::command::grammar::the_remote_grammar_is_the_one_its_protocol_version_names",
        &[("CTX_MEMORY", "")],
        &[],
    );
    match child {
        Err(error)
            if std::fs::read_to_string(grammar_file(VERSION)).ok() == Some(remote_grammar()) =>
        {
            Err(reads_the_environment(error))
        }
        child => child,
    }
}

/// The failure of a snapshot that matches its file here and differs with `CTX_MEMORY` set empty.
fn reads_the_environment(error: anyhow::Error) -> anyhow::Error {
    error.context(
        "the grammar matches its file here but not with CTX_MEMORY set empty: the renderer, or \
         its parse, reads the environment. This is no protocol change, so bump nothing; make \
         them read only the tree without_env gives",
    )
}

/// That failure says the renderer reads the environment and that it is no protocol change.
#[test]
fn the_environment_failure_says_it_is_no_protocol_change() {
    let shown = format!(
        "{:#}",
        reads_the_environment(anyhow::anyhow!("isolated test failed"))
    );
    for part in [
        "reads the environment",
        "no protocol change",
        "isolated test failed",
    ] {
        assert!(shown.contains(part), "the failure has no {part:?}: {shown}");
    }
}

/// The rendering reads nothing from the environment: the tree it renders holds no `env` binding,
/// though the CLI's has some (`--memory` reads `CTX_MEMORY`), so an empty `CTX_MEMORY`, which clap
/// would read as a `--memory` it refuses, cannot make every probe say `no argv parses`. The tree is
/// read rather than the environment set, since this test shares its process with the library's.
#[test]
fn the_rendering_does_not_read_the_environment() {
    fn bound(command: &clap::Command) -> Vec<String> {
        let mut found: Vec<String> = command
            .get_arguments()
            .filter_map(|arg| arg.get_env().map(|env| format!("{} {env:?}", label(arg))))
            .collect();
        for subcommand in command.get_subcommands() {
            found.extend(bound(subcommand));
        }
        found
    }
    assert!(
        !bound(&cli::Cli::command()).is_empty(),
        "the CLI binds no argument to the environment, so this test checks nothing"
    );
    let rendered = bound(&without_env(cli::Cli::command()));
    assert!(
        rendered.is_empty(),
        "the tree the grammar renders still reads the environment: {rendered:?}"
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
