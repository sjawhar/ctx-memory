//! `GET /v1/windows/{id}/context`: the server runs the tree's context source for one window and
//! answers what it said, cleaned, or that it is unavailable — never an error status.

mod support;

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde_json::Value;

use support::{commit, fetch_window, fixture_clone, git, remove_fixture, write_executable, Server};

/// The one caller the fixture's `[context_source]` lets read a window's context.
const CYCLE: &str = "cycle@example.com";

/// A cloned fixture tree whose `[context_source]` runs `stub` (a shell script) and whose open
/// question is tracked by a link, with one fetched window. Returns the tree, the window id and
/// the file the stub writes its standard input to.
fn tree_with_source(label: &str, stub: &str, extra: &str) -> Result<(PathBuf, String, PathBuf)> {
    tree_with_source_for(label, stub, extra, &format!("'{CYCLE}'"), &["C0EXAMPLE01"])
}

/// [`tree_with_source`] whose `callers` are `callers`, a TOML list body, and whose echo source
/// reads `streams`, one message each.
fn tree_with_source_for(
    label: &str,
    stub: &str,
    extra: &str,
    callers: &str,
    streams: &[&str],
) -> Result<(PathBuf, String, PathBuf)> {
    let tree = fixture_clone(label)?;
    let root = tree
        .parent()
        .context("the fixture has a root")?
        .to_path_buf();
    let program = root.join("context-stub");
    let request = root.join("context-request.json");
    write_executable(
        &program,
        &format!("#!/bin/sh\ncat > '{}'\n{stub}\n", request.display()),
    )?;
    let streams = streams
        .iter()
        .map(|stream| format!("\"{stream}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut config = std::fs::read_to_string(tree.join("ctx.toml"))?.replace(
        "streams = [\"C0EXAMPLE01\"]",
        &format!("streams = [{streams}]"),
    );
    std::fmt::Write::write_fmt(
        &mut config,
        format_args!(
        "\n[context_source]\ncommand = ['{}']\ncallers = [{callers}]\nkey_pattern = 'C0EXAMPLE[0-9]+'\nlink_prefixes = ['https://tracker.example/']\n{extra}",
        program.display()
        ),
    )?;
    std::fs::write(tree.join("ctx.toml"), config)?;
    // A clone holds no empty directory, so the fixture's `decisions/` is made here.
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(
        tree.join("decisions/tracked.md"),
        "---\ntype: question\nstatus: open\ntitle: Who owns the cadence\nowner: unassigned\ntracked_by:\n  - https://tracker.example/issues/7\n---\nNobody has said.\n",
    )?;
    git(&tree, &["add", "."])?;
    commit(&tree, "a context source and a tracked question")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let window = fetch_window(&tree)?;
    Ok((tree, window, request))
}

fn ask(server: &Server, window: &str, caller: Option<&str>) -> Result<support::Reply> {
    let headers: Vec<(&str, &str)> =
        caller.map_or_default(|caller| vec![("Tailscale-User-Login", caller)]);
    server.get(
        server.tailnet_address()?,
        &format!("/v1/windows/{window}/context"),
        &headers,
    )
}

fn items(reply: &support::Reply) -> Result<&Vec<Value>> {
    reply
        .field("items")?
        .as_array()
        .with_context(|| format!("items is not a list: {}", reply.body))
}

/// The program gets the window and its subjects on standard input — a key from the window's
/// messages and the link an open record is tracked by — and its items come back cleaned.
#[test]
fn the_context_source_is_sent_the_windows_subjects() -> Result<()> {
    let (tree, window, request) = tree_with_source(
        "context-subjects",
        r#"printf '%s' '{"items":[{"ref":"OPS-7","title":"Cadence\u001b[2J owner","status":"done","updated_at":"2026-11-01T00:00:00Z","links":["https://chat.example/archives/C1/p1","javascript:alert(1)"]}]}'"#,
        "",
    )?;
    let server = Server::start(&tree, &[])?;
    let reply = ask(&server, &window, Some(CYCLE))?;
    drop(server);
    let sent = std::fs::read_to_string(&request).unwrap_or_default();
    remove_fixture(&tree)?;

    assert_eq!(reply.status, 200, "{}", reply.body);
    let sent: Value = serde_json::from_str(&sent).context("the program got no JSON request")?;
    assert_eq!(
        sent.get("window").cloned().unwrap_or_default(),
        Value::from(window.as_str())
    );
    assert_eq!(
        sent.get("subjects").cloned().unwrap_or_default(),
        serde_json::json!(["C0EXAMPLE01", "https://tracker.example/issues/7"])
    );
    let items = items(&reply)?;
    assert_eq!(items.len(), 1, "{}", reply.body);
    let item = items.first().context("no item")?;
    assert_eq!(item.get("ref").cloned().unwrap_or_default(), "OPS-7");
    assert_eq!(
        item.get("title").cloned().unwrap_or_default(),
        "Cadence[2J owner"
    );
    assert_eq!(
        item.get("links").cloned().unwrap_or_default(),
        serde_json::json!(["https://chat.example/archives/C1/p1"])
    );
    assert!(reply.body.get("unavailable").is_none(), "{}", reply.body);
    Ok(())
}

/// A window worked in pages has the context of the page `ctx pending` lists: its subjects come
/// from that page's messages alone, and once that page is recorded, from the next page's.
#[test]
fn a_window_worked_in_pages_is_sent_the_subjects_of_its_page() -> Result<()> {
    let (tree, window, request) = tree_with_source_for(
        "context-pages",
        r#"printf '%s' '{"items":[]}'"#,
        "\n[ingest]\npage_messages = 2\n",
        &format!("'{CYCLE}'"),
        &[
            "C0EXAMPLE01",
            "C0EXAMPLE02",
            "C0EXAMPLE03",
            "C0EXAMPLE04",
            "C0EXAMPLE05",
        ],
    )?;
    let server = Server::start(&tree, &[])?;
    let first = ask(&server, &window, Some(CYCLE))?;
    let first_sent = std::fs::read_to_string(&request).unwrap_or_default();
    // A page record is refused a client that names no protocol version, as one older than
    // paging names none; the cycle's ctx names its own.
    let recorded = server.post(
        server.tailnet_address()?,
        "/v1/marker/page",
        &serde_json::json!({ "window": window, "ends_at": "echo:C0EXAMPLE02/record", "session": "cycle-1" }),
        &[("Tailscale-User-Login", CYCLE), ("X-Ctx-Protocol", "1")],
    )?;
    let second = ask(&server, &window, Some(CYCLE))?;
    let second_sent = std::fs::read_to_string(&request).unwrap_or_default();
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(recorded.status, 200, "{}", recorded.body);
    assert_eq!(second.status, 200, "{}", second.body);
    let subjects = |sent: &str| -> Result<Value> {
        let sent: Value = serde_json::from_str(sent).context("the program got no JSON request")?;
        Ok(sent.get("subjects").cloned().unwrap_or_default())
    };
    assert_eq!(
        subjects(&first_sent)?,
        serde_json::json!([
            "C0EXAMPLE01",
            "C0EXAMPLE02",
            "https://tracker.example/issues/7"
        ])
    );
    assert_eq!(
        subjects(&second_sent)?,
        serde_json::json!([
            "C0EXAMPLE03",
            "C0EXAMPLE04",
            "https://tracker.example/issues/7"
        ])
    );
    Ok(())
}

/// A program that does not answer in its time is stopped, and the answer is 200 and
/// `unavailable`, well before the program would have finished.
#[test]
fn a_context_source_that_hangs_answers_unavailable() -> Result<()> {
    let (tree, window, _) =
        tree_with_source("context-hang", "exec sleep 60", "timeout_secs = 1\n")?;
    let server = Server::start(&tree, &[])?;
    let started = std::time::Instant::now();
    let reply = ask(&server, &window, Some(CYCLE))?;
    let took = started.elapsed();
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(
        reply
            .text("unavailable")?
            .contains("did not answer within 1s"),
        "{}",
        reply.body
    );
    assert_eq!(items(&reply)?.len(), 0, "{}", reply.body);
    assert!(took.as_secs() < 30, "the answer took {took:?}");
    Ok(())
}

/// A program that fails, prints something other than its JSON, or prints past the output cap
/// answers 200 and `unavailable`: context is optional, and its failure is no server error.
#[test]
fn a_context_source_that_fails_or_floods_answers_unavailable() -> Result<()> {
    for (label, stub, reason) in [
        ("context-exit", "exit 3", "exited with status 3"),
        (
            "context-garbage",
            "echo not json",
            "other than its JSON answer",
        ),
        (
            "context-flood",
            "head -c 400000 /dev/zero | tr '\\0' a",
            "more than",
        ),
    ] {
        let (tree, window, _) = tree_with_source(label, stub, "")?;
        let server = Server::start(&tree, &[])?;
        let reply = ask(&server, &window, Some(CYCLE))?;
        drop(server);
        remove_fixture(&tree)?;

        assert_eq!(reply.status, 200, "{label}: {}", reply.body);
        assert!(
            reply.text("unavailable")?.contains(reason),
            "{label}: {}",
            reply.body
        );
        assert_eq!(items(&reply)?.len(), 0, "{label}: {}", reply.body);
    }
    Ok(())
}

/// The fixed words of the line the server's log gets when a context source fails and wrote on
/// its standard error: the line after them is the last line the program wrote there.
const RELAYED: &str = "its last line on standard error: ";

/// The words every relay line holds, however little follows them: a log line ends with no
/// space, so a relay of nothing would end in `error:`, which [`RELAYED`] would not match.
const RELAY_WORDS: &str = "its last line on standard error";

/// Runs a context source that ends as `stub` says behind a server whose standard error is kept,
/// asks it for the window's context, and answers the reply, the server's standard error and the
/// program's path.
fn failed_read(label: &str, stub: &str, extra: &str) -> Result<(support::Reply, String, String)> {
    let (tree, window, _) = tree_with_source(label, stub, extra)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("server-stderr");
    let program = root.join("context-stub").display().to_string();
    let server = Server::start_with_stderr(&tree, &[], std::fs::File::create(&log)?)?;
    let reply = ask(&server, &window, Some(CYCLE));
    drop(server);
    let text = std::fs::read_to_string(&log);
    remove_fixture(&tree)?;
    Ok((reply?, text?, program))
}

/// The server's log lines that relay what a context source wrote on its standard error.
fn relayed(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains(RELAY_WORDS))
        .collect()
}

/// A context source that fails says why on its standard error, and that is where an operator
/// looks: the server writes the last line that is not blank to its own log, which Cloud Logging
/// keeps, in one line naming the program and how it ended. The reason the agent reads stays the
/// one the answer always gave, with nothing the program wrote in it.
#[test]
fn a_failed_context_source_relays_its_last_stderr_line_to_the_log() -> Result<()> {
    let (reply, log, program) = failed_read(
        "context-stderr",
        "echo 'reading the tracker' >&2; echo 'tracker: 401 the token was refused' >&2; printf '\\n   \\n' >&2; exit 3",
        "",
    )?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        reply.text("unavailable")?,
        "the context source exited with status 3",
        "{}",
        reply.body
    );
    assert!(!reply.body.to_string().contains("401"), "{}", reply.body);
    let lines = relayed(&log);
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines.first().copied().unwrap_or_default();
    assert!(
        line.contains(&program)
            && line.contains("exited with status 3")
            && line.ends_with(&format!("{RELAYED}tracker: 401 the token was refused")),
        "{line}"
    );
    assert!(!log.contains("reading the tracker"), "{log}");
    Ok(())
}

/// A context source that fails and wrote nothing on its standard error adds no line to the log:
/// an empty relay would say the program spoke when it did not.
#[test]
fn a_failed_context_source_that_wrote_no_stderr_relays_nothing() -> Result<()> {
    let (reply, log, _) = failed_read("context-no-stderr", "printf '\\n  \\n' >&2; exit 3", "")?;
    assert!(
        reply.text("unavailable")?.contains("exited with status 3"),
        "{}",
        reply.body
    );
    assert_eq!(relayed(&log), Vec::<&str>::new(), "{log}");
    Ok(())
}

/// A program that fails after a long stderr, a stack dump of many goroutines say, still has its
/// last line relayed: the server keeps the end of what the program wrote there, not the start,
/// and a stderr past that size is no reason to call the program one that could not be run.
#[test]
fn a_failed_context_source_with_a_long_stderr_relays_its_last_line() -> Result<()> {
    let (reply, log, program) = failed_read(
        "context-long-stderr",
        "head -c 65536 /dev/zero | tr '\\0' x >&2; printf '\\ntracker: panic in the search\\n' >&2; exit 3",
        "",
    )?;
    assert_eq!(
        reply.text("unavailable")?,
        "the context source exited with status 3",
        "{}",
        reply.body
    );
    let lines = relayed(&log);
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines.first().copied().unwrap_or_default();
    assert!(
        line.contains(&program)
            && line.ends_with(&format!("{RELAYED}tracker: panic in the search")),
        "{line}"
    );
    Ok(())
}

/// The server keeps the last 16 KiB of a longer stderr, and the cut can fall inside a line, a
/// credential among it: the redaction knows a token by its start, so the end of one that the cut
/// split is no longer known. The part of a line the cut fell in is never relayed: a whole line
/// after it still is, and when none is, nothing is.
#[test]
fn a_relay_never_holds_the_part_of_a_line_the_stderr_cut_fell_in() -> Result<()> {
    // From just after the token's `g` to the end is 16,384 bytes: `hp_`, the token's 36
    // characters, ` refused `, 16,335 `y` and the newline.
    let split = "head -c 5000 /dev/zero | tr '\\0' x >&2; \
        printf '\\ntracker: token ghp_%s refused ' \"$(head -c 36 /dev/zero | tr '\\0' A)\" >&2; \
        head -c 16335 /dev/zero | tr '\\0' y >&2; printf '\\n' >&2";
    let (_, log, _) = failed_read("context-stderr-split", &format!("{split}; exit 3"), "")?;
    assert_eq!(relayed(&log), Vec::<&str>::new(), "{log}");
    assert!(!log.contains("AAAAAAAAAAAAAAAA"), "{log}");

    let (_, log, _) = failed_read(
        "context-stderr-split-then-line",
        &format!("{split}; echo 'tracker: the search was refused' >&2; exit 3"),
        "",
    )?;
    let lines = relayed(&log);
    assert_eq!(lines.len(), 1, "{log}");
    assert!(
        lines.first().is_some_and(
            |line| line.ends_with(&format!("{RELAYED}tracker: the search was refused"))
        ),
        "{log}"
    );
    assert!(!log.contains("AAAAAAAAAAAAAAAA"), "{log}");
    Ok(())
}

/// A stderr longer than what the server keeps, with no newline in its kept end, holds no whole
/// line there, so nothing is relayed.
#[test]
fn a_long_stderr_with_no_whole_line_in_its_kept_end_relays_nothing() -> Result<()> {
    let (reply, log, _) = failed_read(
        "context-stderr-no-line",
        "head -c 20000 /dev/zero | tr '\\0' z >&2; exit 3",
        "",
    )?;
    assert!(
        reply.text("unavailable")?.contains("exited with status 3"),
        "{}",
        reply.body
    );
    assert_eq!(relayed(&log), Vec::<&str>::new(), "{log}");
    Ok(())
}

/// A program that writes a long standard error, debug logging say, and then answers is answered:
/// the server keeps only the end of its standard error and reads it for nothing but a failure's
/// relay, so its volume is no reason to throw the answer away.
#[test]
fn a_context_source_that_floods_stderr_and_answers_has_its_answer_used() -> Result<()> {
    let (tree, window, _) = tree_with_source(
        "context-stderr-flood-answer",
        r#"head -c 65536 /dev/zero | tr '\0' x >&2; printf '%s' '{"items":[{"ref":"OPS-7","title":"Cadence owner","status":"done","links":[]}]}'"#,
        "",
    )?;
    let server = Server::start(&tree, &[])?;
    let reply = ask(&server, &window, Some(CYCLE));
    drop(server);
    remove_fixture(&tree)?;
    let reply = reply?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(reply.body.get("unavailable").is_none(), "{}", reply.body);
    assert_eq!(items(&reply)?.len(), 1, "{}", reply.body);
    Ok(())
}

/// A program stopped by a signal, or stopped at its time limit, has its last line on standard
/// error relayed too, with how it ended: the time limit's line is often the only clue to what
/// the program was waiting on.
#[test]
fn a_context_source_stopped_by_a_signal_or_its_time_limit_relays_its_last_stderr_line() -> Result<()>
{
    for (label, stub, extra, how, said) in [
        (
            "context-stderr-signal",
            "echo 'tracker: out of memory' >&2; kill -KILL $$",
            "",
            "was stopped by a signal",
            "tracker: out of memory",
        ),
        (
            "context-stderr-timeout",
            "echo 'tracker: still waiting on the search' >&2; exec sleep 60",
            "timeout_secs = 1\n",
            "did not answer within 1s",
            "tracker: still waiting on the search",
        ),
    ] {
        let (reply, log, program) = failed_read(label, stub, extra)?;
        assert!(
            reply.text("unavailable")?.contains(how),
            "{label}: {}",
            reply.body
        );
        assert!(
            !reply.body.to_string().contains(said),
            "{label}: {}",
            reply.body
        );
        let lines = relayed(&log);
        assert_eq!(lines.len(), 1, "{label}: {log}");
        let line = lines.first().copied().unwrap_or_default();
        assert!(
            line.contains(&program) && line.contains(how) && line.ends_with(said),
            "{label}: {line}"
        );
    }
    Ok(())
}

/// What a program writes on its standard error is outside text: the relayed line is one line,
/// with no control character, cut to a bounded length, and with no credential in it.
#[test]
fn a_relayed_stderr_line_is_one_bounded_line_with_no_credential() -> Result<()> {
    let token = format!("ghp_{}", "A".repeat(36));
    let (_, log, _) = failed_read(
        "context-stderr-bounded",
        &format!(
            "printf 'tracker: \\033[2Jtoken {token} refused %s\\n' \"$(head -c 5000 /dev/zero | tr '\\0' x)\" >&2; exit 4"
        ),
        "",
    )?;
    let lines = relayed(&log);
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines.first().copied().unwrap_or_default();
    assert!(
        line.contains("exited with status 4")
            && line.contains("tracker: [2Jtoken [redacted] refused xxx"),
        "{line}"
    );
    assert!(!line.chars().any(char::is_control), "{line:?}");
    assert!(!log.contains(&token), "{log}");
    assert!(
        line.chars().count() <= 400,
        "{} characters: {line}",
        line.chars().count()
    );
    Ok(())
}

/// However much the program answers within its output cap, the items stay under the answer's
/// byte cap and the answer counts what it left out.
#[test]
fn the_answer_stays_under_its_byte_cap() -> Result<()> {
    let stub = r#"awk 'BEGIN { printf "{\"items\":["; for (i = 0; i < 400; i++) { if (i) printf ","; t = ""; for (j = 0; j < 300; j++) t = t "x"; printf "{\"ref\":\"OPS-%d\",\"title\":\"%s\",\"status\":\"open\",\"links\":[\"https://tracker.example/OPS-%d\"]}", i, t, i } printf "]}" }'"#;
    let (tree, window, _) = tree_with_source("context-cap", stub, "")?;
    let server = Server::start(&tree, &[])?;
    let reply = ask(&server, &window, Some(CYCLE))?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(reply.status, 200, "{}", reply.body);
    let items = items(&reply)?;
    let bytes = serde_json::to_vec(items)?.len();
    assert!(bytes <= 48 * 1024, "the items take {bytes} bytes");
    assert_ne!(items.len(), 0, "{}", reply.body);
    for item in items {
        assert!(item
            .get("title")
            .cloned()
            .unwrap_or_default()
            .as_str()
            .is_some_and(|t| t.chars().count() <= 200));
    }
    let dropped = reply
        .field("dropped")?
        .as_u64()
        .context("dropped is a count")?;
    assert_eq!(usize::try_from(dropped)? + items.len(), 400);
    Ok(())
}

/// A tree with no context source answers an empty list, and nothing is wrong.
#[test]
fn a_tree_with_no_context_source_answers_an_empty_list() -> Result<()> {
    let tree = fixture_clone("context-none")?;
    let window = fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let reply = ask(&server, &window, Some("ada@example.com"))?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(items(&reply)?.len(), 0, "{}", reply.body);
    assert!(reply.body.get("unavailable").is_none(), "{}", reply.body);
    Ok(())
}

/// Only the callers `context_source.callers` names read a window's context: anyone else the
/// server admits is refused 403, and a request with no caller 401, before the program runs.
#[test]
fn a_caller_the_context_source_does_not_name_is_refused() -> Result<()> {
    let (tree, window, request) =
        tree_with_source("context-callers", r#"printf '%s' '{"items":[]}'"#, "")?;
    let server = Server::start(&tree, &[])?;
    let stranger = ask(&server, &window, Some("ada@example.com"))?;
    let nobody = ask(&server, &window, None)?;
    let ran_for_others = request.exists();
    let cycle = ask(&server, &window, Some(CYCLE))?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(stranger.status, 403, "{}", stranger.body);
    assert_eq!(nobody.status, 401, "{}", nobody.body);
    assert!(
        !ran_for_others,
        "the program ran for a caller it does not serve"
    );
    assert_eq!(cycle.status, 200, "{}", cycle.body);
    Ok(())
}

/// A tagged ingest cycle has no login header; `context_source.callers` names it by its tag,
/// which the server admits through `--tailnet-allow-tag`, and only that tag reads the context.
#[test]
fn a_tagged_cycle_named_by_its_tag_reads_the_context() -> Result<()> {
    let (tree, window, _) = tree_with_source_for(
        "context-tagged",
        r#"printf '%s' '{"items":[]}'"#,
        "",
        "'tag:ctx-ingest'",
        &["C0EXAMPLE01"],
    )?;
    let api = support::fake_tailscaled::FakeTailscaled::start(&[
        ("100.64.0.7", &["tag:ctx-ingest"]),
        ("100.64.0.8", &["tag:ctx-legion"]),
    ])?;
    let socket = api.socket.to_str().context("socket path is not UTF-8")?;
    let server = Server::start(
        &tree,
        &[
            "--tailnet-allow-tag",
            "tag:ctx-ingest,tag:ctx-legion",
            "--tailscale-socket",
            socket,
        ],
    )?;
    let path = format!("/v1/windows/{window}/context");
    let tailnet = server.tailnet_address()?;
    let ingest = server.get(tailnet, &path, &[("X-Forwarded-For", "100.64.0.7")])?;
    let legion = server.get(tailnet, &path, &[("X-Forwarded-For", "100.64.0.8")])?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(ingest.status, 200, "{}", ingest.body);
    assert_eq!(legion.status, 403, "{}", legion.body);
    Ok(())
}

/// A window id that is not one is 400, and one with no window behind it 404.
#[test]
fn a_window_that_is_not_there_is_refused() -> Result<()> {
    let (tree, _, _) = tree_with_source("context-window", r#"printf '%s' '{"items":[]}'"#, "")?;
    let server = Server::start(&tree, &[])?;
    let malformed = ask(&server, "newest", Some(CYCLE))?;
    let missing = ask(&server, "20200101T000000Z-0000", Some(CYCLE))?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(malformed.status, 400, "{}", malformed.body);
    assert_eq!(missing.status, 404, "{}", missing.body);
    Ok(())
}

fn scoped_fixture(label: &str) -> Result<(PathBuf, PathBuf)> {
    let (tree, _, request) = tree_with_source(label, r#"printf '%s' '{"items":[]}'"#, "")?;
    let config = std::fs::read_to_string(tree.join("ctx.toml"))?
        .replace(
            "key_pattern = 'C0EXAMPLE[0-9]+'",
            r"key_pattern = '\bACME-[0-9]+\b'",
        )
        .replace(
            "link_prefixes = ['https://tracker.example/']",
            "link_prefixes = ['https://github.com/']",
        );
    std::fs::write(tree.join("ctx.toml"), format!("{config}\n[[sources]]\nid = 'github'\nkind = 'github'\nperson_login = 'example-person'\n"))?;
    std::fs::write(tree.join("decisions/x.md"), "---\ntype: decision\nstatus: closed\nsource: github:example-org/widgets#42/comment/1\n---\nThe thread's record.\n")?;
    let root = tree.parent().context("fixture root")?;
    let window = "20261025T130000Z-0000";
    let dir = root.join("data/windows").join(window);
    std::fs::create_dir_all(&dir)?;
    let at = "2026-10-25T13:00:00Z";
    std::fs::write(dir.join("manifest.json"), serde_json::json!({"version":1,"window":window,"generated_at":at,"window_end":at,"sources":{},"warnings":[],"exit_status":"ok"}).to_string())?;
    let mut records = String::new();
    for (pointer, author, kind, text) in [
        (
            "github:example-org/widgets#42/comment/1",
            "example-person",
            "User",
            "see ACME-7",
        ),
        (
            "github:example-org/widgets#42/comment/2",
            "example-implementer[bot]",
            "Bot",
            "ACME-999",
        ),
        (
            "github:example-org/widgets#43/comment/1",
            "example-person",
            "User",
            "ACME-43",
        ),
    ] {
        let record = serde_json::json!({"source":"github","record":{"pointer":pointer,"stream":"github:example-org/widgets","ts":at,"author":author,"text":text,"raw":{"author_type":kind}}});
        records.push_str(&record.to_string());
        records.push('\n');
    }
    std::fs::write(dir.join("records.jsonl"), records)?;
    std::fs::write(dir.join("rendered.md"), "# window\n")?;
    git(&tree, &["add", "ctx.toml", "decisions/x.md"])?;
    commit(&tree, "thread context fixture")?;
    let data = ctx_memory::config::DataDir::new(root.join("data"));
    let state = ctx_memory::config::StateDir::new(root.join("state/server-write"));
    // Loading the store reads every window of the share into it.
    ctx_memory::store::Store::load(&data, &state)?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    Ok((tree, request))
}

#[test]
fn a_thread_context_names_the_keys_and_links_of_the_threads_messages_and_records() -> Result<()> {
    let (tree, request) = scoped_fixture("context-thread")?;
    let server = Server::start(&tree, &[])?;
    let reply = server.get(
        server.tailnet_address()?,
        "/v1/context?thread=github%3Aexample-org%2Fwidgets%2342",
        &[("Tailscale-User-Login", CYCLE)],
    )?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let sent: Value = serde_json::from_str(&std::fs::read_to_string(&request)?)?;
    assert_eq!(
        sent.get("window"),
        Some(&serde_json::json!("thread:github:example-org/widgets#42"))
    );
    assert_eq!(
        sent.get("subjects"),
        Some(&serde_json::json!([
            "ACME-7",
            "https://github.com/example-org/widgets/issues/42"
        ]))
    );
    drop(server);
    remove_fixture(&tree)
}

#[test]
fn a_record_context_names_its_cited_github_items_as_links() -> Result<()> {
    let (tree, request) = scoped_fixture("context-record")?;
    let server = Server::start(&tree, &[])?;
    let reply = server.get(
        server.tailnet_address()?,
        "/v1/context?record=decisions%2Fx.md",
        &[("Tailscale-User-Login", CYCLE)],
    )?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let sent: Value = serde_json::from_str(&std::fs::read_to_string(&request)?)?;
    assert_eq!(
        sent.get("window"),
        Some(&serde_json::json!("record:decisions/x.md"))
    );
    assert_eq!(
        sent.get("subjects"),
        Some(&serde_json::json!([
            "https://github.com/example-org/widgets/issues/42",
            "ACME-7"
        ]))
    );
    drop(server);
    remove_fixture(&tree)
}

#[test]
fn a_scoped_context_is_refused_to_a_caller_the_tree_does_not_name() -> Result<()> {
    let (tree, request) = scoped_fixture("context-scoped-caller")?;
    let server = Server::start(&tree, &[])?;
    for scope in [
        "thread=github%3Aexample-org%2Fwidgets%2342",
        "record=decisions%2Fx.md",
    ] {
        let path = format!("/v1/context?{scope}");
        let reply = server.get(
            server.tailnet_address()?,
            &path,
            &[("Tailscale-User-Login", "ada@example.com")],
        )?;
        assert_eq!(reply.status, 403, "{}", reply.body);
        assert!(
            !request.exists(),
            "context program ran for a refused caller"
        );
        assert_eq!(
            server.get(server.tailnet_address()?, &path, &[])?.status,
            401
        );
        assert_eq!(
            server
                .get(
                    server.tailnet_address()?,
                    &path,
                    &[("Tailscale-User-Login", CYCLE)]
                )?
                .status,
            200
        );
        std::fs::remove_file(&request)?;
    }
    drop(server);
    remove_fixture(&tree)
}

#[test]
fn a_context_with_no_scope_or_two_is_a_usage_error() -> Result<()> {
    let tree = fixture_clone("context-scope-usage")?;
    for args in [
        vec!["context"],
        vec![
            "context",
            "20261025T130000Z-0000",
            "--thread",
            "github:example-org/widgets#42",
        ],
        vec![
            "context",
            "--thread",
            "github:example-org/widgets#42",
            "--record",
            "decisions/x.md",
        ],
    ] {
        let output = support::ctx_local(&tree, &args)?;
        assert_eq!(
            output.exit_code, 2,
            "stdout={} stderr={}",
            output.stdout, output.stderr
        );
    }
    remove_fixture(&tree)
}

#[test]
fn scoped_context_cli_reads_local_and_remote_scopes() -> Result<()> {
    let (tree, request) = scoped_fixture("context-scope-cli")?;
    let local = support::ctx_local(
        &tree,
        &[
            "--json",
            "context",
            "--thread",
            "github:example-org/widgets#42",
            "--max-subjects",
            "1",
        ],
    )?;
    assert_eq!(
        local.exit_code, 0,
        "stdout={} stderr={}",
        local.stdout, local.stderr
    );
    let sent: Value = serde_json::from_str(&std::fs::read_to_string(&request)?)?;
    assert_eq!(sent.get("subjects"), Some(&serde_json::json!(["ACME-7"])));
    let server = Server::start(
        &tree,
        &[
            "--local-listen",
            "127.0.0.1:0",
            "--local-caller",
            "Cycle <cycle@example.com>",
        ],
    )?;
    let origin = format!("http://{}", server.local_address()?);
    let remote = support::ctx_remote(
        tree.parent().context("fixture root")?,
        &[("CTX_SERVER", &origin)],
        &[
            "--json",
            "context",
            "--record",
            "decisions/x.md",
            "--max-subjects",
            "1",
        ],
        None,
    )?;
    assert_eq!(
        remote.exit_code, 0,
        "stdout={} stderr={}",
        remote.stdout, remote.stderr
    );
    let sent: Value = serde_json::from_str(&std::fs::read_to_string(&request)?)?;
    assert_eq!(
        sent.get("subjects"),
        Some(&serde_json::json!([
            "https://github.com/example-org/widgets/issues/42"
        ]))
    );
    drop(server);
    remove_fixture(&tree)
}

#[test]
fn scoped_context_admits_github_links_only_under_a_configured_prefix() -> Result<()> {
    let (tree, request) = scoped_fixture("context-prefix")?;
    let config = std::fs::read_to_string(tree.join("ctx.toml"))?.replace(
        "link_prefixes = ['https://github.com/']",
        "link_prefixes = ['https://tracker.example/']",
    );
    std::fs::write(tree.join("ctx.toml"), config)?;
    let local = support::ctx_local(&tree, &["context", "--record", "decisions/x.md"])?;
    assert_eq!(local.exit_code, 0, "{}", local.stderr);
    let sent: Value = serde_json::from_str(&std::fs::read_to_string(&request)?)?;
    assert_eq!(sent.get("subjects"), Some(&serde_json::json!(["ACME-7"])));
    remove_fixture(&tree)
}

/// A record scope names the record however its path is spelled, as every other record read
/// does: `decisions//x.md` is `decisions/x.md`.
#[test]
fn a_record_context_takes_the_records_path_in_any_spelling_the_tree_accepts() -> Result<()> {
    let (tree, request) = scoped_fixture("context-record-spelling")?;
    let local = support::ctx_local(&tree, &["context", "--record", "decisions//x.md"])?;
    assert_eq!(local.exit_code, 0, "{}", local.stderr);
    let sent: Value = serde_json::from_str(&std::fs::read_to_string(&request)?)?;
    assert_eq!(
        sent.get("subjects"),
        Some(&serde_json::json!([
            "https://github.com/example-org/widgets/issues/42",
            "ACME-7"
        ]))
    );
    let thread = support::ctx_local(&tree, &["--json", "thread", "--record", "decisions//x.md"])?;
    assert_eq!(thread.exit_code, 0, "{}", thread.stderr);
    assert!(
        thread.stdout.contains("github:example-org/widgets#42"),
        "{}",
        thread.stdout
    );
    remove_fixture(&tree)
}

#[test]
fn scoped_context_refuses_malformed_scopes_and_missing_records() -> Result<()> {
    let (tree, request) = scoped_fixture("context-scope-errors")?;
    let server = Server::start(&tree, &[])?;
    for (query, status) in [
        ("", 400),
        (
            "thread=github%3Aexample-org%2Fwidgets%2342&record=decisions%2Fx.md",
            400,
        ),
        ("thread=not-a-pointer", 400),
        ("record=decisions%2Fmissing.md", 404),
    ] {
        let reply = server.get(
            server.tailnet_address()?,
            &format!("/v1/context?{query}"),
            &[("Tailscale-User-Login", CYCLE)],
        )?;
        assert_eq!(reply.status, status, "{}", reply.body);
        assert!(
            !request.exists(),
            "context program ran for an invalid scope"
        );
    }
    drop(server);
    remove_fixture(&tree)
}

#[test]
fn github_context_links_cover_item_events_but_not_commits_or_other_schemes() {
    use ctx_memory::context_source::scope::github_link;
    for suffix in [
        "",
        "/comment/1",
        "/review/2",
        "/review-comment/3",
        "/review-request/4",
        "/assigned/5",
    ] {
        assert_eq!(
            github_link(&format!("github:example-org/widgets.js#42{suffix}")).as_deref(),
            Some("https://github.com/example-org/widgets.js/issues/42")
        );
    }
    for pointer in [
        "github:example-org/widgets@abc",
        "github:example-org/widgets#bad",
        "echo:C0EXAMPLE01/record",
        "github:missing-repo#42",
    ] {
        assert_eq!(github_link(pointer), None);
    }
}

#[test]
fn local_thread_and_context_see_a_window_published_after_the_index_was_built() -> Result<()> {
    use serde_json::json;
    let (tree, request) = scoped_fixture("context-late-local-window")?;
    let before = support::ctx_local(
        &tree,
        &["--json", "thread", "github:example-org/widgets#42"],
    )?;
    assert_eq!(before.exit_code, 0, "{}", before.stderr);
    let root = tree.parent().context("fixture root")?;
    let dir = root.join("data/windows/20261025T140000Z-0000");
    std::fs::create_dir(&dir)?;
    std::fs::write(dir.join("manifest.json"), json!({"version":1,"window":"20261025T140000Z-0000","generated_at":"2026-10-25T14:00:00Z","window_end":"2026-10-25T14:00:00Z","sources":{},"warnings":[],"exit_status":"ok"}).to_string())?;
    std::fs::write(
        dir.join("records.jsonl"),
        format!(
            "{}\n",
            json!({"source":"github","record":{"pointer":"github:example-org/widgets#42/comment/44","stream":"github:example-org/widgets","ts":"2026-10-25T14:00:00Z","author":"example-person","text":"see ACME-88","raw":{"author_type":"User"}}})
        ),
    )?;
    std::fs::write(dir.join("rendered.md"), "# late window\n")?;
    let after = support::ctx_local(
        &tree,
        &["--json", "thread", "github:example-org/widgets#42"],
    )?;
    let after_json: Value = serde_json::from_str(&after.stdout)?;
    let context = support::ctx_local(
        &tree,
        &[
            "--json",
            "context",
            "--thread",
            "github:example-org/widgets#42",
        ],
    )?;
    assert_eq!(context.exit_code, 0, "{}", context.stderr);
    let sent: Value = serde_json::from_str(&std::fs::read_to_string(request)?)?;
    assert_eq!(
        after_json.pointer("/data/threads/0/stored_messages"),
        Some(&json!(2)),
        "{after_json}; context={sent}"
    );
    assert!(
        sent.get("subjects")
            .and_then(Value::as_array)
            .is_some_and(|subjects| subjects.contains(&json!("ACME-88"))),
        "{sent}"
    );
    remove_fixture(&tree)
}
