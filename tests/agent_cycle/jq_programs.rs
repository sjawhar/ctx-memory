//! Every jq program the runner's shell code holds, and every jq module of its library, run by the
//! jq this suite runs. The runner supports jq 1.7 and later, and a construct one supported jq
//! takes can be one another refuses: jq 1.8.2 aborts at compile time on a module that jq 1.7.1
//! runs, and jq 1.7.1 refuses a `?` before a field access that jq 1.8 takes. So a program or
//! module a supported jq cannot compile fails here, under whichever jq the suite is given, rather
//! than in a cycle; CI runs these tests a second time under jq 1.7.1's release binary, the jq the
//! agent image installs. The program that takes a thread's coverage from `ctx extract`'s lines is
//! also run over those lines, under the same jq.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, ensure, Context as _, Result};
use serde_json::{json, Value};

use super::fixtures::{function_in, remove_scratch, repo, runner_lib, scratch, script_function};
use crate::threads::harness::{test_runner_lib, W1};

#[path = "../support/thread_keys.rs"]
mod thread_keys;

/// One `jq` command of the runner's shell code: where it is, its flags, the variables it binds
/// (`--arg`, `--argjson`, `--slurpfile`, `--rawfile`, each with its name), whether it names a
/// library directory (`-L`), and its program as the shell would hand it to jq.
#[derive(Debug)]
struct Invocation {
    at: String,
    flags: Vec<String>,
    bindings: Vec<(String, String)>,
    library: bool,
    program: String,
}

/// A piece of one shell word: single-quoted text, double-quoted text as written, or unquoted text.
#[derive(Debug)]
enum Piece {
    Single(String),
    Double(String),
    Bare(String),
}

/// Reads the shell code of one file far enough to find each `jq` command word in it: outside
/// single quotes, comments and quoted here-documents, and inside command substitutions, double
/// quotes and unquoted here-documents, where the shell runs it too.
struct Scanner<'a> {
    text: &'a [char],
    pos: usize,
    found: Vec<usize>,
    heredocs: Vec<(String, bool, bool)>,
}

impl Scanner<'_> {
    fn at(&self, offset: usize) -> Option<char> {
        self.text.get(self.pos + offset).copied()
    }

    fn word_start(&self) -> bool {
        self.pos
            .checked_sub(1)
            .and_then(|before| self.text.get(before))
            .is_none_or(|c| matches!(c, ' ' | '\t' | '\n' | ';' | '|' | '&' | '(' | ')'))
    }

    fn skip_past(&mut self, close: char) {
        while let Some(c) = self.at(0) {
            self.pos += 1;
            if c == close {
                return;
            }
        }
    }

    /// Shell code up to the `)` that closes a command substitution when `nested`, else to the end.
    fn code(&mut self, nested: bool) {
        let mut depth = 0usize;
        while let Some(c) = self.at(0) {
            match c {
                '#' if self.word_start() => {
                    while self.at(0).is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                }
                '\'' => {
                    self.pos += 1;
                    self.skip_past('\'');
                }
                '"' => {
                    self.pos += 1;
                    self.double(None);
                }
                '\\' => self.pos += 2,
                '`' => {
                    self.pos += 1;
                    self.skip_past('`');
                }
                '$' if self.at(1) == Some('(') => {
                    self.pos += 2;
                    self.code(true);
                }
                '(' => {
                    depth += 1;
                    self.pos += 1;
                }
                ')' => {
                    self.pos += 1;
                    if nested && depth == 0 {
                        return;
                    }
                    depth = depth.saturating_sub(1);
                }
                '<' if self.at(1) == Some('<') && self.at(2) == Some('<') => self.pos += 3,
                '<' if self.at(1) == Some('<') => {
                    self.pos += 2;
                    self.heredoc_operator();
                }
                '\n' => {
                    self.pos += 1;
                    for (delimiter, expands, tabs) in std::mem::take(&mut self.heredocs) {
                        self.heredoc_body(&delimiter, expands, tabs);
                    }
                }
                'j' if self.word_start()
                    && self.at(1) == Some('q')
                    && self
                        .at(2)
                        .is_none_or(|c| matches!(c, ' ' | '\t' | '\n' | '\\')) =>
                {
                    self.found.push(self.pos);
                    self.pos += 2;
                }
                _ => self.pos += 1,
            }
        }
    }

    /// Double-quoted text after its opening quote, through its closing one; or, with `end`, the
    /// body of an unquoted here-document, which expands the same way and ends at `end`.
    fn double(&mut self, end: Option<usize>) {
        while let Some(c) = self.at(0) {
            if end.is_some_and(|end| self.pos >= end) {
                return;
            }
            match c {
                '"' if end.is_none() => {
                    self.pos += 1;
                    return;
                }
                '\\' => self.pos += 2,
                '`' => {
                    self.pos += 1;
                    self.skip_past('`');
                }
                '$' if self.at(1) == Some('(') => {
                    self.pos += 2;
                    self.code(true);
                }
                _ => self.pos += 1,
            }
        }
    }

    fn heredoc_operator(&mut self) {
        let tabs = self.at(0) == Some('-');
        if tabs {
            self.pos += 1;
        }
        while self.at(0).is_some_and(|c| c == ' ' || c == '\t') {
            self.pos += 1;
        }
        let mut delimiter = String::new();
        let mut expands = true;
        while let Some(c) = self.at(0) {
            match c {
                '\'' | '"' => {
                    expands = false;
                    self.pos += 1;
                    while let Some(q) = self.at(0) {
                        self.pos += 1;
                        if q == c {
                            break;
                        }
                        delimiter.push(q);
                    }
                }
                '\\' => {
                    expands = false;
                    self.pos += 1;
                }
                c if c.is_alphanumeric() || c == '_' || c == '-' => {
                    delimiter.push(c);
                    self.pos += 1;
                }
                _ => break,
            }
        }
        self.heredocs.push((delimiter, expands, tabs));
    }

    /// The text from `start` to `end`, or what of it the file holds.
    fn slice(&self, start: usize, end: usize) -> String {
        self.text
            .get(start..end.min(self.text.len()))
            .unwrap_or_default()
            .iter()
            .collect()
    }

    fn heredoc_body(&mut self, delimiter: &str, expands: bool, tabs: bool) {
        let start = self.pos;
        let mut line_start = self.pos;
        let (body_end, after) = loop {
            let line_end = (line_start..self.text.len())
                .find(|&i| self.text.get(i) == Some(&'\n'))
                .unwrap_or(self.text.len());
            let line = self.slice(line_start, line_end);
            let line = if tabs {
                line.trim_start_matches('\t')
            } else {
                &line
            };
            if line == delimiter || line_end == self.text.len() {
                break (line_start, (line_end + 1).min(self.text.len()));
            }
            line_start = line_end + 1;
        };
        if expands {
            self.pos = start;
            self.double(Some(body_end));
        }
        self.pos = after;
    }

    /// The words of the command whose `jq` is at `pos`, after `jq`, up to the end of the command.
    fn words(&mut self, pos: usize) -> Vec<Vec<Piece>> {
        self.pos = pos + 2;
        let mut words = Vec::new();
        loop {
            while let Some(c) = self.at(0) {
                if c == ' ' || c == '\t' {
                    self.pos += 1;
                } else if c == '\\' && self.at(1) == Some('\n') {
                    self.pos += 2;
                } else {
                    break;
                }
            }
            match self.at(0) {
                None | Some('\n' | ';' | '|' | '&' | ')' | '<' | '>') => return words,
                Some(c) if c.is_ascii_digit() && matches!(self.at(1), Some('<' | '>')) => {
                    return words
                }
                _ => {}
            }
            let mut pieces = Vec::new();
            while let Some(c) = self.at(0) {
                match c {
                    ' ' | '\t' | '\n' | ';' | '|' | '&' | ')' | '<' | '>' => break,
                    '\\' if self.at(1) == Some('\n') => break,
                    '\'' => {
                        self.pos += 1;
                        let start = self.pos;
                        self.skip_past('\'');
                        pieces.push(Piece::Single(self.slice(start, self.pos - 1)));
                    }
                    '"' => {
                        self.pos += 1;
                        let start = self.pos;
                        let found = self.found.len();
                        self.double(None);
                        self.found.truncate(found);
                        pieces.push(Piece::Double(self.slice(start, self.pos - 1)));
                    }
                    '$' if self.at(1) == Some('(') => {
                        let start = self.pos;
                        self.pos += 2;
                        let found = self.found.len();
                        self.code(true);
                        self.found.truncate(found);
                        pieces.push(Piece::Bare(self.slice(start, self.pos)));
                    }
                    _ => {
                        let start = self.pos;
                        self.pos += if c == '\\' { 2 } else { 1 };
                        pieces.push(Piece::Bare(self.slice(start, self.pos)));
                    }
                }
            }
            words.push(pieces);
        }
    }
}

/// Whether quoted or plain text `s` holds nothing the shell would expand or unescape.
fn plain(s: &str) -> bool {
    !s.contains(['$', '\\', '`'])
}

/// The word as plain text, when it holds no expansion.
fn literal(word: &[Piece]) -> Option<String> {
    let mut text = String::new();
    for piece in word {
        match piece {
            Piece::Single(s) => text.push_str(s),
            Piece::Bare(s) | Piece::Double(s) if plain(s) => text.push_str(s),
            _ => return None,
        }
    }
    Some(text)
}

/// The program word as the shell hands it to jq: quoted and plain text as it is, and a
/// double-quoted `$(<function>)` as that function prints it, its final newlines removed: the
/// function `script`, the file the command is in, defines, else the runner's.
fn program_text(word: &[Piece], script: &str) -> Result<String> {
    let mut text = String::new();
    for piece in word {
        match piece {
            Piece::Single(s) => text.push_str(s),
            Piece::Bare(s) | Piece::Double(s) if plain(s) => text.push_str(s),
            Piece::Double(s)
                if s.starts_with("$(")
                    && s.ends_with(')')
                    && s[2..s.len() - 1]
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c == '_') =>
            {
                let name = &s[2..s.len() - 1];
                let function = match function_in(script, name)? {
                    Some(function) => function,
                    None => script_function(name)?,
                };
                let out = Command::new("sh")
                    .arg("-c")
                    .arg(format!("{function}\n{name}"))
                    .output()?;
                ensure!(out.status.success(), "the runner's {name} failed");
                text.push_str(String::from_utf8(out.stdout)?.trim_end_matches('\n'));
            }
            other => bail!("a jq program word this check cannot read: {other:?}"),
        }
    }
    Ok(text)
}

/// Every `jq` command of shell file `name`'s `text`.
fn invocations(name: &str, text: &str) -> Result<Vec<Invocation>> {
    let chars: Vec<char> = text.chars().collect();
    let mut scanner = Scanner {
        text: &chars,
        pos: 0,
        found: Vec::new(),
        heredocs: Vec::new(),
    };
    scanner.code(false);
    let mut found = Vec::new();
    for pos in std::mem::take(&mut scanner.found) {
        let at = format!(
            "{name}:{}",
            chars.iter().take(pos).filter(|&&c| c == '\n').count() + 1
        );
        let mut words = scanner.words(pos).into_iter();
        let mut invocation = Invocation {
            at: at.clone(),
            flags: Vec::new(),
            bindings: Vec::new(),
            library: false,
            program: String::new(),
        };
        let mut program = None;
        while let Some(word) = words.next() {
            match literal(&word).as_deref() {
                Some(option @ ("--arg" | "--argjson" | "--slurpfile" | "--rawfile")) => {
                    let name = words
                        .next()
                        .as_deref()
                        .and_then(literal)
                        .with_context(|| format!("{at}: {option} names no variable"))?;
                    words
                        .next()
                        .with_context(|| format!("{at}: {option} {name} has no value"))?;
                    invocation.bindings.push((option.to_owned(), name));
                }
                Some("-L") => {
                    words
                        .next()
                        .with_context(|| format!("{at}: -L names no directory"))?;
                    invocation.library = true;
                }
                Some(flag) if flag.starts_with('-') => invocation.flags.push(flag.to_owned()),
                _ => {
                    program = Some(program_text(&word, text).with_context(|| at.clone())?);
                    break;
                }
            }
        }
        invocation.program = program.with_context(|| format!("{at}: jq with no program"))?;
        found.push(invocation);
    }
    Ok(found)
}

/// How many `jq` command words `text` holds by a plainer count than the scanner's: each `jq` word
/// that starts a command or follows a space, on a line that is not a comment.
fn plain_count(text: &str) -> usize {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .map(|line| {
            let chars: Vec<char> = line.chars().collect();
            chars
                .windows(2)
                .enumerate()
                .filter(|&(i, pair)| {
                    pair == ['j', 'q']
                        && i.checked_sub(1)
                            .and_then(|before| chars.get(before))
                            .is_none_or(|c| matches!(c, ' ' | '\t' | '|' | '(' | ';'))
                        && chars
                            .get(i + 2)
                            .is_none_or(|&c| matches!(c, ' ' | '\t' | '\\'))
                })
                .count()
        })
        .sum()
}

/// Runs `program` with the jq on PATH, with no input, each variable bound to an empty value of
/// its kind and the runner's library on the module path when `library`. A run that ends in a
/// compile error (exit 3), a usage error (2), a signal (jq 1.8.2's assertion aborts) or no
/// answer within ten seconds is a refusal, named with what jq said; any other end, a runtime error
/// over the empty input among them, means jq took the program.
fn jq_takes(
    program: &str,
    flags: &[String],
    bindings: &[(String, String)],
    library: Option<&Path>,
) -> Result<std::result::Result<(), String>> {
    let mut command = Command::new("timeout");
    command.args(["10", "jq", "-n"]).args(flags);
    if let Some(library) = library {
        command.arg("-L").arg(library);
    }
    for (option, name) in bindings {
        match option.as_str() {
            "--arg" | "--rawfile" => command.args(["--arg", name, ""]),
            "--argjson" => command.args(["--argjson", name, "null"]),
            "--slurpfile" => command.args(["--argjson", name, "[]"]),
            other => bail!("no empty value for {other}"),
        };
    }
    let out = command
        .arg(program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("running jq")?;
    let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    Ok(match out.status.code() {
        None => Err(format!("jq ended on a signal ({}): {said}", out.status)),
        Some(124) => Err("jq did not answer within ten seconds".to_owned()),
        Some(code @ (2 | 3)) => Err(format!("jq exited {code}: {said}")),
        // timeout(1) exits 128+N when it passes on a signal its child died of.
        Some(code) if code > 128 => Err(format!("jq exited {code}: {said}")),
        Some(_) => Ok(()),
    })
}

fn jq_version() -> Result<String> {
    let out = Command::new("jq").arg("--version").output()?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The shell files of the runner: every `runner/*.sh` and `runner/lib/*.sh`.
fn shell_files() -> Result<Vec<(String, String)>> {
    let mut files = Vec::new();
    for dir in ["runner", "runner/lib"] {
        for entry in std::fs::read_dir(repo().join(dir))? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "sh") {
                let name = path.strip_prefix(repo())?.display().to_string();
                files.push((name, std::fs::read_to_string(&path)?));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// The test's own controls: a program jq cannot compile is refused, a module with a def jq cannot
/// compile is refused once a program calls the def, and the scanner finds a `jq` inside a command
/// substitution, a double-quoted one and an unquoted here-document, and none in a comment, a
/// single-quoted string or a quoted here-document.
#[test]
fn the_jq_check_refuses_what_jq_cannot_compile_and_finds_every_jq_command() -> Result<()> {
    assert!(jq_takes(".[", &[], &[], None)?.is_err());
    assert!(jq_takes("{\"a\": 1} | .a", &[], &[], None)?.is_ok());
    let dir = super::fixtures::scratch("jq-module-control")?;
    std::fs::write(
        dir.join("bad.jq"),
        "def fine: 1;\ndef broken: undefined_function;\n",
    )?;
    let refused = jq_takes("include \"bad\"; broken", &[], &[], Some(&dir))?;
    super::fixtures::remove_scratch(&dir)?;
    assert!(refused.is_err(), "{refused:?}");
    let shell = r#"# jq -r '.comment'
a="$(printf '%s' "$x" | jq length)"
echo 'jq -c .single'
while read -r line; do :; done <<EOF
$(printf '%s' "$y" | jq -c '.[]')
EOF
cat <<'EOF'
$(jq -n quoted)
EOF
jq -cs --arg n "$v" \
	--argjson m "$(echo 1)" '[$n, $m]' "$file"
"#;
    let found = invocations("control.sh", shell)?;
    let programs: Vec<&str> = found.iter().map(|i| i.program.as_str()).collect();
    assert_eq!(programs, ["length", ".[]", "[$n, $m]"], "{found:?}");
    assert_eq!(
        found.last().map(|i| i.bindings.clone()),
        Some(vec![
            ("--arg".to_owned(), "n".to_owned()),
            ("--argjson".to_owned(), "m".to_owned())
        ])
    );
    Ok(())
}

/// Every jq program of the runner's shell code, and every def of every jq module of its library,
/// compiles under the jq this suite runs.
#[test]
fn every_runner_jq_program_and_module_compiles_under_this_jq() -> Result<()> {
    let version = jq_version()?;
    eprintln!("jq under test: {version}");
    let mut refused = Vec::new();
    let mut programs = 0;
    for (name, text) in shell_files()? {
        let found = invocations(&name, &text)?;
        ensure!(
            found.len() == plain_count(&text),
            "{name}: the scanner found {} jq commands, a plain count {}: {:?}",
            found.len(),
            plain_count(&text),
            found.iter().map(|i| &i.at).collect::<Vec<_>>()
        );
        for invocation in found {
            let library = invocation.library.then(runner_lib);
            if let Err(why) = jq_takes(
                &invocation.program,
                &invocation.flags,
                &invocation.bindings,
                library.as_deref(),
            )? {
                refused.push(format!("{}: {why}", invocation.at));
            }
            programs += 1;
        }
    }
    ensure!(
        programs > 100,
        "only {programs} jq programs found in the runner"
    );
    let mut defs = 0;
    for entry in std::fs::read_dir(runner_lib())? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "jq") {
            continue;
        }
        let module = path
            .file_stem()
            .and_then(|s| s.to_str())
            .context("a module name")?
            .to_owned();
        let out = Command::new("jq")
            .args(["-nr", "-L"])
            .arg(runner_lib())
            .args(["--arg", "m", &module, "$m | modulemeta | .defs[]"])
            .output()?;
        ensure!(
            out.status.success(),
            "jq could not read module {module}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let calls: Vec<String> = String::from_utf8(out.stdout)?
            .lines()
            .map(|def| {
                let (name, arity) = def.rsplit_once('/').unwrap_or((def, "0"));
                let arity: usize = arity.parse().unwrap_or(0);
                if arity == 0 {
                    format!("({name})?")
                } else {
                    format!("({name}({}))?", vec!["."; arity].join("; "))
                }
            })
            .collect();
        ensure!(!calls.is_empty(), "module {module} defines nothing");
        defs += calls.len();
        let program = format!("include \"{module}\"; [{}] | empty", calls.join(", "));
        if let Err(why) = jq_takes(&program, &[], &[], Some(&runner_lib()))? {
            refused.push(format!("lib/{module}.jq: {why}"));
        }
    }
    ensure!(defs > 0, "no jq module def found in runner/lib");
    eprintln!("{programs} programs and {defs} module defs checked under {version}");
    ensure!(
        refused.is_empty(),
        "{version} refuses:\n{}",
        refused.join("\n")
    );
    Ok(())
}

/// The jq command of `extract_thread` (`threads.sh`) that takes a thread's coverage from the lines
/// of its `ctx extract`, by `contract.jq`'s `extract_covered` (or, in an earlier library, by
/// reading `extract_end` lines itself), as the runner library under test holds it (this
/// checkout's, or the one `CTX_TEST_THREAD_RUNNER_LIB` names).
fn coverage_program() -> Result<Invocation> {
    let text = std::fs::read_to_string(test_runner_lib().join("threads.sh"))?;
    let (_, body) = text
        .split_once("\nextract_thread() (\n")
        .context("threads.sh defines no extract_thread")?;
    let (body, _) = body
        .split_once("\n)\n")
        .context("extract_thread has no end")?;
    let mut found: Vec<Invocation> = invocations("threads.sh extract_thread", body)?
        .into_iter()
        .filter(|invocation| {
            invocation.program.contains("extract_covered")
                || invocation.program.contains("extract_end")
        })
        .collect();
    ensure!(
        found.len() == 1,
        "extract_thread holds {} jq commands that take coverage: {found:?}",
        found.len()
    );
    Ok(found.remove(0))
}

/// What `program` (the coverage program) takes for thread `key` from `lines`, written to a file
/// as `extract_thread` writes its extract's output: the window, or nothing.
fn coverage(program: &Invocation, key: &str, lines: &[String]) -> Result<String> {
    let mut command = Command::new("jq");
    command.args(&program.flags);
    if program.library {
        command.arg("-L").arg(test_runner_lib());
    }
    for (option, name) in &program.bindings {
        ensure!(
            option == "--arg" && name == "key",
            "the coverage program binds {option} {name}, which this test does not give"
        );
        command.args(["--arg", "key", key]);
    }
    let dir = scratch("jq-coverage")?;
    let file = dir.join("lines");
    std::fs::write(&file, lines.join("\n") + "\n")?;
    let out = command.arg(&program.program).arg(&file).output();
    remove_scratch(&dir)?;
    let out = out.context("running jq")?;
    ensure!(
        out.status.success(),
        "jq failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?
        .trim_end_matches('\n')
        .to_owned())
}

/// A `message_end` line of thread `thread`, as `ctx extract` prints it, with no coverage.
fn message_end(thread: &str) -> String {
    json!({"type": "message_end", "session": "runner-test.t1", "thread": thread,
        "message": {"stopReason": "toolUse"}, "cost": 0})
    .to_string()
}

/// The `extract_end` line of thread `thread` whose `covered_through` is `covered`.
fn extract_end(thread: &str, covered: &Value) -> String {
    json!({"type": "extract_end", "thread": thread, "covered_through": covered}).to_string()
}

/// The coverage program takes a thread's window only from the `covered_through` of the thread's
/// one `extract_end` line, and only a string with the shape of a window id as the server mints
/// one (`contract.jq`'s `minted_window_id`): a written thread's and a released thread's skip give
/// their window; null, no `extract_end` line, a field left out, another thread's line, two lines
/// of the thread whichever of them carries a window (a thread that printed two is held), and a
/// value that is no window (a path such as `../x`, a string `contract.jq`'s looser `window_id`
/// takes, a window followed by a newline, a number, an object) give none. A
/// `message_end` line gives none, even one that names a window. A held thread's refused pointer
/// gives none, whether it ends the way a summary line names a window or is itself a `message_end`
/// or an `extract_end` line naming one, printed on a line of its own. A key holding quotes, a
/// backslash, and jq, shell and regex metacharacters is matched only as a whole string: its own
/// line gives its window, and another thread's line whose key it matches as a pattern, begins, or
/// would match if it were pasted into the program gives none.
#[expect(
    clippy::too_many_lines,
    reason = "one table lists every line the coverage program must take or refuse"
)]
#[test]
fn the_coverage_program_takes_only_the_extract_end_line_of_its_thread() -> Result<()> {
    let program = coverage_program()?;
    let key = "echo:A";
    let summary = |outcome: &str, covered: &str| {
        format!("ctx extract: {key} {outcome} calls 2 cost 0.200000 seconds 3.0 puts 1 extractor x covered_through {covered}")
    };
    let held = format!("ctx extract: {key} held: the answer was refused twice: pointer");
    let null = Value::Null;
    let window = json!(W1);
    let crafted = json!({"type": "message_end", "session": "runner-test.t2", "thread": key,
        "message": {"stopReason": "toolUse"}, "cost": 0, "covered_through": W1})
    .to_string();
    let mut cases: Vec<(&str, &str, Vec<String>, &str)> = vec![
        (
            "written",
            key,
            vec![
                message_end(key),
                message_end(key),
                extract_end(key, &window),
                summary("written", W1),
            ],
            W1,
        ),
        (
            "a released thread's skip",
            key,
            vec![
                message_end(key),
                extract_end(key, &window),
                format!("ctx extract: {key} skipped: released covered_through {W1}"),
                summary("skipped", W1),
            ],
            W1,
        ),
        (
            "null",
            key,
            vec![
                message_end(key),
                extract_end(key, &null),
                format!("ctx extract: {key} skipped: the unit covers no window"),
                summary("skipped", "none"),
            ],
            "",
        ),
        (
            "no extract_end line",
            key,
            vec![message_end(key), message_end(key)],
            "",
        ),
        (
            "a held thread's crafted pointer",
            key,
            vec![
                message_end(key),
                message_end(key),
                extract_end(key, &null),
                format!("{held} x extractor v covered_through 99991231T235959Z-ffff"),
                summary("held", "none"),
            ],
            "",
        ),
        (
            "a held thread's pointer that is a message_end line naming a window",
            key,
            vec![
                message_end(key),
                extract_end(key, &null),
                held.clone(),
                crafted.clone(),
                summary("held", "none"),
            ],
            "",
        ),
        (
            "a held thread's pointer that is a second extract_end line of its thread",
            key,
            vec![
                message_end(key),
                extract_end(key, &null),
                held.clone(),
                extract_end(key, &window),
                summary("held", "none"),
            ],
            "",
        ),
        (
            "two extract_end lines of the thread, only the first carrying a window",
            key,
            vec![
                message_end(key),
                extract_end(key, &window),
                extract_end(key, &null),
            ],
            "",
        ),
        (
            "a held thread's pointer that is another thread's extract_end line",
            key,
            vec![
                message_end(key),
                extract_end(key, &null),
                held.clone(),
                extract_end("echo:B", &window),
                summary("held", "none"),
            ],
            "",
        ),
        (
            "a message_end line naming a window, with no extract_end line",
            key,
            vec![message_end(key), crafted],
            "",
        ),
        (
            "another thread's line",
            key,
            vec![
                message_end(key),
                extract_end("echo:B", &window),
                format!("ctx extract: echo:B written calls 1 cost 0.100000 seconds 1.0 puts 1 extractor x covered_through {W1}"),
            ],
            "",
        ),
        (
            "a path",
            key,
            vec![message_end(key), extract_end(key, &json!("../x"))],
            "",
        ),
        (
            "a string contract.jq's window_id takes",
            key,
            vec![message_end(key), extract_end(key, &json!("zzzz"))],
            "",
        ),
        (
            "a string that holds a window",
            key,
            vec![extract_end(key, &json!(format!("{W1} extractor")))],
            "",
        ),
        (
            "a window followed by a newline",
            key,
            vec![extract_end(key, &json!(format!("{W1}\n")))],
            "",
        ),
        (
            "a number",
            key,
            vec![extract_end(key, &json!(20_261_030))],
            "",
        ),
        (
            "an object",
            key,
            vec![extract_end(key, &json!({"window": W1}))],
            "",
        ),
        (
            "a field left out",
            key,
            vec![json!({"type": "extract_end", "thread": key}).to_string()],
            "",
        ),
    ];
    let pattern = r#"echo:A"\.*[$(x)]"#;
    let prefixed = format!("{pattern}/1");
    let pasted = r#"echo:A"or(true)or""#;
    cases.extend([
        (
            "a key with quotes and pattern characters, its own line",
            pattern,
            vec![message_end(pattern), extract_end(pattern, &window)],
            W1,
        ),
        (
            "a key with pattern characters, another thread's line it matches",
            pattern,
            vec![extract_end(r#"echo:A"x"#, &window)],
            "",
        ),
        (
            "a key, another thread's line whose key it begins",
            pattern,
            vec![extract_end(&prefixed, &window)],
            "",
        ),
        (
            "a key that would match every thread if pasted into the program",
            pasted,
            vec![extract_end("echo:B", &window)],
            "",
        ),
        (
            "a key that would match every thread if pasted into the program, its own line",
            pasted,
            vec![extract_end("echo:B", &null), extract_end(pasted, &window)],
            W1,
        ),
    ]);
    let mut wrong = Vec::new();
    for (case, key, lines, want) in &cases {
        let got = coverage(&program, key, lines)?;
        if got != *want {
            wrong.push(format!("{case}: took {got:?}, not {want:?}"));
        }
    }
    ensure!(
        wrong.is_empty(),
        "under {}, the coverage program at {}:\n{}",
        jq_version()?,
        program.at,
        wrong.join("\n")
    );
    Ok(())
}

/// What definition `definition` of `contract.jq`, as the runner library under test holds it,
/// answers for each of `values`, in order, under the jq this suite runs.
fn contract_answers(definition: &str, values: &[Value]) -> Result<Vec<bool>> {
    let out = Command::new("jq")
        .arg("-nc")
        .arg("-L")
        .arg(test_runner_lib())
        .args(["--argjson", "values"])
        .arg(serde_json::to_string(values)?)
        .arg(format!(
            r#"include "contract"; $values | map({definition})"#
        ))
        .output()
        .context("running jq")?;
    ensure!(
        out.status.success(),
        "jq failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Vec<bool> = serde_json::from_slice(&out.stdout)?;
    ensure!(answers.len() == values.len(), "jq answered {answers:?}");
    Ok(answers)
}

/// `contract.jq`'s `thread_key`, as the runner library under test holds it, answers each case of
/// the one thread-key table ([`thread_keys::thread_key_cases`]) as the table says, under the jq
/// this suite runs; the extract tests hold `ctx extract` (`thread_key_shaped` in
/// `src/extract.rs`) to the same answers. So it refuses every white space and control character,
/// and a trailing newline, which jq's `$` would let through; it takes 2,000 characters after the
/// `:` but not 2,001, and takes a format character such as U+200B, which is neither.
#[test]
fn the_thread_key_shape_is_the_one_ctx_extract_takes() -> Result<()> {
    let cases = thread_keys::thread_key_cases();
    let keys: Vec<Value> = cases.iter().map(|(key, _)| json!(key)).collect();
    let taken = contract_answers("thread_key", &keys)?;
    let wrong: Vec<String> = cases
        .iter()
        .zip(&taken)
        .filter(|((_, want), got)| want != *got)
        .map(|((key, want), _)| {
            let shown: String = key.chars().take(40).collect();
            format!(
                "{shown:?} ({} characters): want {want}",
                key.chars().count()
            )
        })
        .collect();
    ensure!(
        wrong.is_empty(),
        "under {}, thread_key:\n{}",
        jq_version()?,
        wrong.join("\n")
    );
    Ok(())
}

/// `contract.jq`'s `minted_window_id`, as the runner library under test holds it, takes a window
/// id as the server mints one and nothing else. Of the values the coverage test gives an
/// `extract_end` line (`the_coverage_program_takes_only_the_extract_end_line_of_its_thread`), it
/// takes the windows and refuses a path, a string the looser `window_id` takes, a string that
/// holds a window, a number, an object and null; and it refuses a window followed by a newline,
/// which a pattern anchored with `^` and `$` takes, since jq's `$` also matches before a trailing
/// newline.
#[test]
fn the_minted_window_id_shape_takes_a_window_id_and_nothing_else() -> Result<()> {
    let cases = [
        (json!(W1), true),
        (json!("99991231T235959Z-ffff"), true),
        (json!("../x"), false),
        (json!("zzzz"), false),
        (json!(format!("{W1} extractor")), false),
        (json!(format!("{W1}\n")), false),
        (json!(20_261_030), false),
        (json!({"window": W1}), false),
        (Value::Null, false),
    ];
    let values: Vec<Value> = cases.iter().map(|(value, _)| value.clone()).collect();
    let taken = contract_answers("minted_window_id", &values)?;
    let wrong: Vec<String> = cases
        .iter()
        .zip(&taken)
        .filter(|((_, want), got)| want != *got)
        .map(|((value, want), _)| format!("{value}: want {want}"))
        .collect();
    ensure!(
        wrong.is_empty(),
        "under {}, minted_window_id:\n{}",
        jq_version()?,
        wrong.join("\n")
    );
    Ok(())
}

/// What `settled($type; $status)`, as `runner/thread-trial.sh`'s `settled_def` prints it, answers
/// for each `[type, status]` pair of `values`, in order, under the jq this suite runs.
fn trial_settled(values: &[Value]) -> Result<Vec<bool>> {
    let script = std::fs::read_to_string(repo().join("runner/thread-trial.sh"))?;
    let function =
        function_in(&script, "settled_def")?.context("thread-trial.sh defines no settled_def")?;
    let definition = Command::new("sh")
        .arg("-c")
        .arg(format!("{function}\nsettled_def"))
        .output()?;
    ensure!(definition.status.success(), "settled_def failed");
    let out = Command::new("jq")
        .arg("-nc")
        .args(["--argjson", "values"])
        .arg(serde_json::to_string(values)?)
        .arg(format!(
            "{} $values | map(settled(.[0]; .[1]))",
            String::from_utf8(definition.stdout)?
        ))
        .output()
        .context("running jq")?;
    ensure!(
        out.status.success(),
        "jq failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Vec<bool> = serde_json::from_slice(&out.stdout)?;
    ensure!(answers.len() == values.len(), "jq answered {answers:?}");
    Ok(answers)
}

/// The trial's `settled($type; $status)` (`thread-trial.sh`, `settled_def`) takes a
/// status that ends a record's item and no other, for each record type. The rows are every
/// status the tree's record schemas (`schemas/<type>.yaml`) list for the type, and the ones the
/// extractor's status table writes (`src/extract/inventory.rs`). Settled: a commitment
/// `completed`, a question `answered`, a decision `decided`, any of them `closed` or
/// `superseded`; a meeting `held`, `cancelled` or `unconfirmed`; a metric `superseded`. Not
/// settled: what `ctx open` still lists (`open` and `deferred`, and a meeting `open` or
/// `scheduled`), a metric `current`, and a question `not_found`, which records a search that
/// found nothing rather than a message that settled it.
#[test]
fn settled_takes_the_statuses_that_end_each_types_item_and_no_other() -> Result<()> {
    let cases = [
        ("commitment", "open", false),
        ("commitment", "completed", true),
        ("commitment", "deferred", false),
        ("commitment", "superseded", true),
        ("commitment", "closed", true),
        ("question", "open", false),
        ("question", "answered", true),
        ("question", "deferred", false),
        ("question", "superseded", true),
        ("question", "closed", true),
        ("question", "not_found", false),
        ("decision", "open", false),
        ("decision", "decided", true),
        ("decision", "deferred", false),
        ("decision", "superseded", true),
        ("decision", "closed", true),
        ("meeting", "scheduled", false),
        ("meeting", "held", true),
        ("meeting", "cancelled", true),
        ("meeting", "unconfirmed", true),
        ("meeting", "open", false),
        ("metric", "current", false),
        ("metric", "superseded", true),
        ("person", "open", false),
        ("person", "superseded", true),
    ];
    let values: Vec<Value> = cases
        .iter()
        .map(|(kind, status, _)| json!([kind, status]))
        .collect();
    let taken = trial_settled(&values)?;
    let wrong: Vec<String> = cases
        .iter()
        .zip(&taken)
        .filter(|((_, _, want), got)| want != *got)
        .map(|((kind, status, want), _)| format!("{kind} {status}: want {want}"))
        .collect();
    ensure!(
        wrong.is_empty(),
        "under {}, settled:\n{}",
        jq_version()?,
        wrong.join("\n")
    );
    Ok(())
}
