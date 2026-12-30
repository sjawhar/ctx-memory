//! What a context source writes on its standard error: the server's log gets the last whole line
//! of it, whether the program answers or fails, in one bounded line with no credential, and the
//! answer the agent reads holds none of it.

use anyhow::{Context as _, Result};

use super::support::{remove_fixture, Reply, Server};
use super::{ask, items, tree_with_source, CYCLE};

/// The fixed words of the line the server's log gets when a context source wrote on its
/// standard error: the line after them is the last line the program wrote there.
const RELAYED: &str = "its last line on standard error: ";

/// The words every relay line holds, however little follows them: a log line ends with no
/// space, so a relay of nothing would end in `error:`, which [`RELAYED`] would not match.
const RELAY_WORDS: &str = "its last line on standard error";

/// Runs a context source that ends as `stub` says, by a failure or an answer, behind a server
/// whose standard error is kept, asks it for the window's context, and answers the reply, the
/// server's standard error and the program's path.
fn logged_read(label: &str, stub: &str, extra: &str) -> Result<(Reply, String, String)> {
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
    let (reply, log, program) = logged_read(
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
    let (reply, log, _) = logged_read("context-no-stderr", "printf '\\n  \\n' >&2; exit 3", "")?;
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
    let (reply, log, program) = logged_read(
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
    let (_, log, _) = logged_read("context-stderr-split", &format!("{split}; exit 3"), "")?;
    assert_eq!(relayed(&log), Vec::<&str>::new(), "{log}");
    assert!(!log.contains("AAAAAAAAAAAAAAAA"), "{log}");

    let (_, log, _) = logged_read(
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
    let (reply, log, _) = logged_read(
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
/// the server keeps only the end of its standard error and reads it for nothing but the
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

/// A program that answers may count its calls on its standard error, and the server's log is where
/// an operator adds them up: its last line is relayed there too, whether it answers with items or
/// says it cannot answer, and the reply holds none of it. One that wrote only
/// blanks there adds no line.
#[test]
fn a_context_source_that_answers_has_its_last_stderr_line_relayed() -> Result<()> {
    const COUNTS: &str = "echo 'tracker: starting' >&2; echo 'tracker: 3 calls, 2 queries' >&2";
    const ITEM: &str = r#"{"items":[{"ref":"OPS-7","title":"Owner","status":"done","links":[]}]}"#;
    for (label, answer) in [
        ("context-stderr-items", ITEM),
        ("context-stderr-cannot", r#"{"unavailable":"it is closed"}"#),
    ] {
        let (reply, log, program) =
            logged_read(label, &format!("{COUNTS}; printf '%s' '{answer}'"), "")?;
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert!(
            !reply.body.to_string().contains("3 calls"),
            "{}",
            reply.body
        );
        let lines = relayed(&log);
        assert_eq!(lines.len(), 1, "{label}: {log}");
        let line = lines.first().copied().unwrap_or_default();
        assert!(
            line.contains(&format!("{program}: it answered; "))
                && line.ends_with(&format!("{RELAYED}tracker: 3 calls, 2 queries")),
            "{label}: {line}"
        );
        assert!(!log.contains("tracker: starting"), "{label}: {log}");
    }
    let (reply, log, _) = logged_read(
        "context-stderr-silent",
        &format!("printf ' \\n' >&2; printf '%s' '{ITEM}'"),
        "",
    )?;
    assert_eq!(items(&reply)?.len(), 1, "{}", reply.body);
    assert_eq!(relayed(&log), Vec::<&str>::new(), "{log}");
    Ok(())
}

/// A program that exits with status 0 and prints no answer has failed: its last line on standard
/// error says why, so it is relayed as a failure's is.
#[test]
fn a_context_source_that_prints_no_answer_relays_its_last_stderr_line() -> Result<()> {
    let (reply, log, _) = logged_read(
        "context-stderr-no-answer",
        "echo 'tracker: no route' >&2; echo oops",
        "",
    )?;
    assert!(reply.text("unavailable").is_ok(), "{}", reply.body);
    assert!(
        !reply.body.to_string().contains("no route"),
        "{}",
        reply.body
    );
    let lines = relayed(&log);
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines.first().copied().unwrap_or_default();
    assert!(
        line.ends_with(&format!("{RELAYED}tracker: no route")) && !line.contains("it answered"),
        "{line}"
    );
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
        let (reply, log, program) = logged_read(label, stub, extra)?;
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
    let (_, log, _) = logged_read(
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
    let kept = line
        .split_once(RELAYED)
        .map_or(0, |(_, said)| said.chars().count());
    assert_eq!(kept, 301, "300 characters and the ellipsis: {line}");
    Ok(())
}
