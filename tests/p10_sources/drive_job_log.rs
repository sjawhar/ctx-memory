//! What a `ctx fetch` of the Drive source writes where an ingest reads it, the window's manifest
//! and the fetch's standard output, and what only its standard error, the job log, carries: the
//! title and pointer of a file the deployment excludes, and what Google answered about a file.

use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, scratch};
use crate::support::fake_google::{FakeGoogle, McpReply, McpRoute};
use crate::support::windows::published_manifest;

/// The window every fetch here reads up to.
const WINDOW_END: &str = "2026-10-25T18:00:00Z";

/// What a `ctx fetch` of one Drive source left.
struct Fetched {
    success: bool,
    /// The window's `manifest.json`, as its file holds it.
    manifest: String,
    stdout: String,
    stderr: String,
}

impl Fetched {
    /// Each output an ingest reads, the manifest and standard output, that holds `text`.
    fn naming(&self, text: &str) -> Vec<&'static str> {
        [("manifest.json", &self.manifest), ("stdout", &self.stdout)]
            .into_iter()
            .filter(|(_, output)| output.contains(text))
            .map(|(name, _)| name)
            .collect()
    }

    /// The window's warnings, as its manifest holds them.
    fn warnings(&self) -> Result<Vec<String>> {
        let manifest: Value = serde_json::from_str(&self.manifest)?;
        Ok(manifest
            .get("warnings")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |warnings| {
                warnings
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            }))
    }
}

/// Runs a text-mode `ctx fetch` of one Drive source, `meet = false` and `settings`, against
/// `routes` of Google's Drive MCP server, for the window that ends at [`WINDOW_END`], with
/// `arguments` after `fetch` and `environment` set.
fn fetch(
    label: &str,
    routes: Vec<McpRoute>,
    settings: &str,
    arguments: &[&str],
    environment: &[(&str, &str)],
) -> Result<Fetched> {
    let server = FakeGoogle::start_mcp(routes)?;
    let root = scratch(label)?;
    let fetched = fetch_under(&root, &server, settings, arguments, environment);
    remove_scratch(&root)?;
    fetched
}

fn fetch_under(
    root: &Path,
    server: &FakeGoogle,
    settings: &str,
    arguments: &[&str],
    environment: &[(&str, &str)],
) -> Result<Fetched> {
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"drive\"\nkind = \"drive\"\nmeet = false\n{settings}"
        ),
    )?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .arg("--memory")
        .arg(&tree)
        .args(["fetch", "--window-end", WINDOW_END])
        .args(arguments)
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("CTX_GOOGLE_API_BASE", server.base())
        .env("CTX_CREDENTIAL_GOOGLE", "ya29.drive-test");
    for name in [
        "CTX_SERVER",
        "CTX_MEMORY",
        "CTX_MEMORY_REMOTE",
        "CTX_LEASE_BUCKET",
        "CLOUD_RUN_JOB",
        "CTX_EXCLUDE",
        "CTX_EXCLUDE_KEYS",
        "CTX_EXCLUDE_TERMS",
        "CTX_EXCLUDE_REPOSITORIES",
        "CTX_EXCLUDE_EMAILS",
        "CTX_GOOGLE_TOKEN_URL",
    ] {
        command.env_remove(name);
    }
    command.envs(environment.iter().copied());
    let output = command.output().context("running ctx fetch")?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    let manifest = published_manifest(&root.join("data"))
        .with_context(|| format!("reading the fetch's window: {stdout}{stderr}"))?;
    Ok(Fetched {
        success: output.status.success(),
        manifest,
        stdout,
        stderr,
    })
}

/// Drive's error result for a call about a file: Google's error with `code`, `status`, the
/// `ErrorInfo` `reason`, and `message`, which is the result's text too.
fn drive_error(code: u16, status: &str, reason: &str, message: &str) -> McpReply {
    McpReply::ToolError {
        text: message.to_owned(),
        google_error: Some(json!({
            "code": code,
            "status": status,
            "message": message,
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": reason,
                "domain": "googleapis.com"
            }]
        })),
    }
}

/// A file of `mime` modified at `modified`, as `search_files` names it.
fn file(id: &str, title: &str, mime: &str, modified: &str) -> Value {
    json!({"id": id, "title": title, "mimeType": mime, "modifiedTime": modified})
}

const DOCUMENT: &str = "application/vnd.google-apps.document";

/// What `read_file_content` answers about the file `id`.
fn read_of(id: &str, reply: McpReply) -> McpRoute {
    let id = json!(id);
    McpRoute::new("drive", "read_file_content", reply)
        .when(move |arguments| arguments.get("fileId") == Some(&id))
}

/// The text `read_file_content` makes of the file `id`.
fn text_of(id: &str, text: &str) -> McpRoute {
    read_of(id, McpReply::Structured(json!({ "fileContent": text })))
}

/// The routes of a first fetch whose listing names `files`, each read in `reads` answered as it
/// says, any other read with a short text.
fn first_fetch(files: &[Value], reads: Vec<McpRoute>) -> Vec<McpRoute> {
    let mut routes = reads;
    routes.push(McpRoute::new(
        "drive",
        "read_file_content",
        McpReply::Structured(json!({"fileContent": "Notes of the meeting."})),
    ));
    routes.push(McpRoute::new(
        "drive",
        "search_files",
        McpReply::Structured(json!({ "files": files })),
    ));
    routes
}

/// The files of [`a_drive_files_warnings_leave_the_window_with_the_file`], with their pointers
/// and titles: a kept document, and four files whose ids start `1Falcon`, each of which raises a
/// warning of its own, and the routes of a first fetch of them.
fn falcon_files() -> ([(&'static str, &'static str); 4], Vec<McpRoute>) {
    let excluded = [
        ("drive:1FalconRefusedExample0000000", "Falcon roadmap"),
        (
            "drive:1FalconRecordingExample00000",
            "Falcon kickoff recording",
        ),
        ("drive:1FalconNotesExample000000000", "Falcon notes"),
        ("drive:1FalconFutureExample00000000", "Falcon future plan"),
    ];
    let at = "2026-10-25T17:00:00Z";
    let files = [
        file(
            "1QuarterlyPlanExample0000000",
            "Quarterly plan",
            DOCUMENT,
            at,
        ),
        file(
            "1FalconRefusedExample0000000",
            "Falcon roadmap",
            DOCUMENT,
            at,
        ),
        file(
            "1FalconRecordingExample00000",
            "Falcon kickoff recording",
            "video/mp4",
            at,
        ),
        file("1FalconNotesExample000000000", "Falcon notes", DOCUMENT, at),
        file(
            "1FalconFutureExample00000000",
            "Falcon future plan",
            DOCUMENT,
            "2099-01-01T00:00:00Z",
        ),
    ];
    let reads = vec![
        read_of(
            "1FalconRefusedExample0000000",
            drive_error(
                403,
                "PERMISSION_DENIED",
                "cannotExportFile",
                "This file cannot be exported by the user.",
            ),
        ),
        text_of(
            "1FalconNotesExample000000000",
            &"The notes of the meeting run on. ".repeat(20),
        ),
        text_of(
            "1QuarterlyPlanExample0000000",
            &"The plan is to ship in March. ".repeat(20),
        ),
    ];
    (excluded, first_fetch(&files, reads))
}

/// Each warning a Drive record can raise names its file by pointer and title: a read Drive
/// refuses, a file that is neither a Google document, a PDF nor text, a text longer than
/// `max_export_bytes`, and a date later than any clock. Files the deployment excludes by pointer
/// pattern are dropped from the window, and so are those warnings: neither the window's manifest
/// nor the fetch's standard output names such a file, and the job log names each, with its
/// warning whole. Control: with no pattern, each warning is in the window, naming its file.
#[test]
fn a_drive_files_warnings_leave_the_window_with_the_file() -> Result<()> {
    for patterned in [false, true] {
        let environment: &[(&str, &str)] = if patterned {
            &[("CTX_EXCLUDE", "drive:1Falcon*")]
        } else {
            &[]
        };
        let fetched = fetch(
            &format!("drive-excluded-warnings-{patterned}"),
            falcon_files().1,
            "max_export_bytes = 400\n",
            &[],
            environment,
        )?;
        assert!(fetched.success, "{}{}", fetched.stdout, fetched.stderr);
        let warnings = fetched.warnings()?;
        for (pointer, title) in falcon_files().0 {
            if patterned {
                assert_eq!(
                    fetched.naming(pointer),
                    Vec::<&str>::new(),
                    "{pointer}: {warnings:?}"
                );
                assert_eq!(
                    fetched.naming(title),
                    Vec::<&str>::new(),
                    "{title}: {warnings:?}"
                );
                assert!(
                    fetched
                        .stderr
                        .lines()
                        .any(|line| line.contains(pointer) && line.contains(title)),
                    "the job log does not name {pointer}: {}",
                    fetched.stderr
                );
            } else {
                assert!(
                    warnings
                        .iter()
                        .any(|warning| warning.contains(pointer) && warning.contains(title)),
                    "no warning of the window names {pointer}: {warnings:?}"
                );
            }
        }
        // The file no pattern names keeps its record and its warning either way.
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("drive:1QuarterlyPlanExample0000000")),
            "patterned {patterned}: {warnings:?}"
        );
    }
    Ok(())
}

/// What Google answers about a file is Google's words, which can name anything, a key the
/// deployment excludes among them: the read refusal's message never reaches the window's
/// manifest or the fetch's standard output, and the job log carries it. Control: with the key
/// not excluded, the window keeps the warning that the file could not be read.
#[test]
fn googles_answer_about_a_file_reaches_the_job_log_and_not_the_window() -> Result<()> {
    let refusal = "Export of SYNTH-12 planning notes is restricted.";
    for excluded in [false, true] {
        let routes = first_fetch(
            &[file(
                "1QuarterlyPlanExample0000000",
                "Quarterly plan",
                DOCUMENT,
                "2026-10-25T17:00:00Z",
            )],
            vec![read_of(
                "1QuarterlyPlanExample0000000",
                drive_error(403, "PERMISSION_DENIED", "cannotExportFile", refusal),
            )],
        );
        let (arguments, environment): (&[&str], &[(&str, &str)]) = if excluded {
            (&["--content-net"], &[("CTX_EXCLUDE_KEYS", "SYNTH")])
        } else {
            (&[], &[])
        };
        let fetched = fetch(
            &format!("drive-google-answer-{excluded}"),
            routes,
            "",
            arguments,
            environment,
        )?;
        assert!(fetched.success, "{}{}", fetched.stdout, fetched.stderr);
        if excluded {
            assert_eq!(
                fetched.naming("SYNTH-12"),
                Vec::<&str>::new(),
                "{}",
                fetched.manifest
            );
            assert!(
                fetched.stderr.lines().any(|line| line.contains(refusal)
                    && line.contains("drive:1QuarterlyPlanExample0000000")),
                "{}",
                fetched.stderr
            );
        }
        let warnings = fetched.warnings()?;
        assert!(
            warnings.iter().any(|warning| warning
                .contains("drive:1QuarterlyPlanExample0000000 Quarterly plan could not be read")),
            "excluded {excluded}: {warnings:?}"
        );
    }
    Ok(())
}

/// A built-in source's error carries the words of the code that raised it, which can name the
/// item it was reading: a Drive read refused for the caller, a token without Drive's scope, not
/// the file, ends the stream with an error that names the file. For a file the deployment
/// excludes by pointer pattern, neither the window's manifest nor the fetch's standard output
/// names it, and the job log does. Control: the manifest still says the stream failed.
#[test]
fn a_built_in_sources_error_reaches_the_job_log_and_not_the_window() -> Result<()> {
    let routes = first_fetch(
        &[file(
            "1FalconRefusedExample0000000",
            "Falcon roadmap",
            DOCUMENT,
            "2026-10-25T17:00:00Z",
        )],
        vec![read_of(
            "1FalconRefusedExample0000000",
            drive_error(
                403,
                "PERMISSION_DENIED",
                "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
                "Request had insufficient authentication scopes.",
            ),
        )],
    );
    let fetched = fetch(
        "drive-excluded-error",
        routes,
        "",
        &[],
        &[("CTX_EXCLUDE", "drive:1Falcon*")],
    )?;

    assert!(!fetched.success, "{}{}", fetched.stdout, fetched.stderr);
    for secret in ["1FalconRefusedExample0000000", "Falcon roadmap"] {
        assert_eq!(
            fetched.naming(secret),
            Vec::<&str>::new(),
            "{}",
            fetched.manifest
        );
    }
    assert!(
        fetched
            .stderr
            .lines()
            .any(|line| line.contains("source drive stream drive")
                && line.contains("drive:1FalconRefusedExample0000000 Falcon roadmap")),
        "{}",
        fetched.stderr
    );
    let manifest: Value = serde_json::from_str(&fetched.manifest)?;
    assert_eq!(
        manifest
            .pointer("/sources/drive/streams/drive/status")
            .and_then(Value::as_str),
        Some("error"),
        "{}",
        fetched.manifest
    );
    Ok(())
}
