//! What `ctx extract` reads from the server, each through `/v1/command` as a remote `ctx`
//! reads: the rules answer, a record as `record show` gives it, and a thread's unit.

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde_json::Value;

use super::links::Page;
use crate::extract_toml::Config;
use crate::output::Sink;
use crate::protocol::Captured;
use crate::records_schema::{SchemaFile, Validators};
use crate::remote::{Cause, Client, Failure, Status};
use crate::tree::NO_RECORD;
use crate::unit::Unit;

/// The rules answer's `data`, as `ctx --json rules` prints it.
#[derive(Deserialize)]
struct RulesAnswer {
    text: String,
    #[serde(default)]
    ingest_notes: Option<String>,
    #[serde(default)]
    ingest_notes_status: Option<String>,
    #[serde(default)]
    schemas: Vec<SchemaFile>,
    #[serde(default)]
    extract: Value,
    #[serde(default)]
    extract_error: Option<String>,
}

/// What the server's rules answer gives the extractor: the rules page, the text of the ingest
/// notes it names, the tree's schemas, each compiled once, `extract.toml` as the version hashes
/// it, and the run's settings.
pub struct Rules {
    pub text: String,
    pub ingest_notes: Option<String>,
    pub validators: Validators,
    pub extract: Value,
    /// `extract.toml`'s settings, or why every thread of the run is held: the file does not
    /// parse, the rules page's `ingest_notes` setting names no record the server can read, or
    /// the file is not the settings' shape.
    pub settings: std::result::Result<Config, String>,
}

impl Rules {
    /// The rules answer, with the text of the ingest notes record the rules page names. A rules
    /// page with no `ingest_notes` setting gives no notes; a setting that names no record the
    /// server can read holds every thread of the run.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot answer, the answer lacks the rules page, or a
    /// schema of the tree does not compile.
    pub fn read(client: &Client) -> Result<Self> {
        let answer: RulesAnswer =
            serde_json::from_value(command_data(client, &["--json", "rules"])?)
                .context("reading the rules answer")?;
        let (ingest_notes, invalid_notes) = match answer.ingest_notes {
            None => (None, None),
            Some(path) => {
                let valid = answer.ingest_notes_status.as_deref() == Some("valid");
                match valid.then(|| read_page(client, &path)).transpose()? {
                    Some(Page {
                        text: Some(text), ..
                    }) => (Some(text), None),
                    _ => (None, Some(path)),
                }
            }
        };
        let settings = if answer.extract_error.is_some() {
            Err("extract.toml does not parse".to_owned())
        } else if let Some(setting) = invalid_notes {
            Err(format!(
                "the rules page's ingest_notes setting, {setting}, names no record the server can \
                 read, so no thread is extracted until it does"
            ))
        } else {
            Config::from_json(&answer.extract)
                .map_err(|_| "extract.toml is not the thread ingest's settings".to_owned())
        };
        Ok(Self {
            text: answer.text,
            ingest_notes,
            validators: Validators::build(&answer.schemas)?,
            extract: answer.extract,
            settings,
        })
    }
}

/// Runs the read command `argv` through the server: what it captured, and its standard output
/// read as JSON, `null` when it is not JSON.
fn run_json(client: &Client, argv: &[&str]) -> Result<(Captured, Value)> {
    let words: Vec<String> = argv.iter().map(|word| (*word).to_owned()).collect();
    let captured = client.command(&words, &[])?;
    let printed = serde_json::from_str(&captured.stdout).unwrap_or(Value::Null);
    Ok((captured, printed))
}

/// The `data` of the JSON answer a read command printed, or the error it printed: refused, by
/// its exit code, when the command failed, and malformed when it printed no data.
fn data_of(argv: &[&str], captured: &Captured, mut printed: Value) -> Result<Value> {
    if captured.exit_code != 0 {
        return Err(Failure::error(
            Cause::Refused,
            Some(Status::Exit(captured.exit_code)),
            command_error(&printed, &captured.stderr),
        ));
    }
    printed.get_mut("data").map(Value::take).ok_or_else(|| {
        Failure::error(
            Cause::Malformed,
            None,
            format!("`ctx {}` printed no data", argv.join(" ")),
        )
    })
}

/// The `data` of a read command's JSON answer.
fn command_data(client: &Client, argv: &[&str]) -> Result<Value> {
    let (captured, printed) = run_json(client, argv)?;
    data_of(argv, &captured, printed)
}

fn command_error(printed: &Value, stderr: &str) -> String {
    printed
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map_or_else(|| stderr.trim().to_owned(), str::to_owned)
}

/// A record as `record show` gives it.
#[derive(Deserialize)]
struct RecordShown {
    sha256: String,
    text: String,
}

/// A page as the server's tree holds it now, or a page it does not hold.
///
/// # Errors
///
/// Returns an error when the server cannot answer, or answers with an error other than that
/// the tree holds no record at `path`.
pub fn read_page(client: &Client, path: &str) -> Result<Page> {
    let argv = ["--json", "record", "show", path];
    let (captured, printed) = run_json(client, &argv)?;
    if captured.exit_code != 0 && command_error(&printed, &captured.stderr).contains(NO_RECORD) {
        return Ok(Page {
            path: path.to_owned(),
            text: None,
            sha256: None,
        });
    }
    let shown: RecordShown = serde_json::from_value(data_of(&argv, &captured, printed)?)
        .with_context(|| format!("reading {path}"))?;
    Ok(Page {
        path: path.to_owned(),
        text: Some(shown.text),
        sha256: Some(shown.sha256),
    })
}

/// The unit of the thread `key`, as the server builds it. What the server's run printed on
/// standard error, such as join 3's miss lines, goes on to this one's.
///
/// # Errors
///
/// Returns an error when the server cannot answer, builds no unit, or answers with no unit.
pub fn read_unit(
    client: &Client,
    key: &str,
    max_tokens: usize,
    replay: bool,
    sink: &mut Sink<'_>,
) -> Result<Unit> {
    let cap = max_tokens.to_string();
    let mut argv = vec!["--json", "thread", "--unit", key, "--max-tokens", &cap];
    if replay {
        argv.push("--replay");
    }
    let (captured, printed) = run_json(client, &argv)?;
    write!(sink.err, "{}", captured.stderr)?;
    let data = data_of(&argv, &captured, printed).context("the server built no unit")?;
    serde_json::from_value(data).map_err(|error| {
        Failure::error(
            Cause::Malformed,
            None,
            format!("reading the thread's unit: {error}"),
        )
    })
}
