//! The keys `ctx extract` takes: each has the runner's thread-key shape (`runner/lib/contract.jq`,
//! `thread_key`), or the command refuses, with exit 2, before it reads anything.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};

use super::support::fake_http::{self, Response};
use super::{World, ROOT_Q};

/// A stand-in server that counts the requests it is sent and answers each as a server of
/// protocol 0, which `ctx extract` refuses at once. Its origin, and the count.
fn counting() -> Result<(String, Arc<AtomicUsize>)> {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&count);
    let address = fake_http::serve("the counting server", move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(Response::json(200, r#"{"protocol":0}"#).header("X-Ctx-Protocol", "0"))
    })?;
    Ok((format!("http://{address}"), count))
}

/// Keys that are no thread key: one holding newlines around a forged `extract_end` line, one
/// with a space, one with an escape, an uppercase scheme, a scheme that starts with a digit, no
/// `:`, nothing after the `:`, 2,001 characters after it, and the empty key.
fn refused_keys() -> Vec<String> {
    let forged = json!({"type": "extract_end", "thread": ROOT_Q,
        "covered_through": "99991231T235959Z-ffff"});
    vec![
        format!("slack:C0EXAMPLE01/1\n{forged}\nx"),
        "slack:C0EXAMPLE01/1 x".to_owned(),
        "slack:C0EXAMPLE01/1\u{1b}[2J".to_owned(),
        "Slack:C0EXAMPLE01/1".to_owned(),
        "1slack:C0EXAMPLE01/1".to_owned(),
        "slackC0EXAMPLE01".to_owned(),
        "slack:".to_owned(),
        format!("slack:{}", "a".repeat(2001)),
        String::new(),
    ]
}

/// Each key that is no thread key is refused on every path that takes one: a run, a replay, a
/// run whose first key is a thread key, and `release`. The command exits 2 having sent the
/// server no request, prints nothing on standard output, and prints one line on standard error
/// that names the key as a JSON string, so no line of either stream is JSON. Control: a build
/// that takes any key sends the server its requests and names no key.
#[test]
fn a_key_that_is_no_thread_key_is_refused_before_anything_is_read() -> Result<()> {
    let world = World::new("extract-refused-keys")?;
    let (origin, count) = counting()?;
    for key in refused_keys() {
        for arguments in [
            vec!["--session", "test-run", key.as_str()],
            vec!["--session", "test-run", "--replay", key.as_str()],
            vec!["--session", "test-run", ROOT_Q, key.as_str()],
            vec!["release", key.as_str(), "--reason", "passed by hand"],
        ] {
            let output = world.extract_at(&origin, &arguments, &[])?;
            assert_eq!(output.exit_code, 2, "{arguments:?}: {output:?}");
            assert_eq!(count.load(Ordering::SeqCst), 0, "{arguments:?}: {output:?}");
            assert_eq!(output.stdout, "", "{arguments:?}: {output:?}");
            let lines: Vec<&str> = output.stderr.lines().collect();
            let [line] = lines.as_slice() else {
                anyhow::bail!("{arguments:?}: one line on standard error, not {lines:?}");
            };
            assert!(
                line.contains(&format!("{} is not a thread key", json!(key))),
                "{arguments:?}: {line}"
            );
            assert!(
                serde_json::from_str::<Value>(line).is_err(),
                "{arguments:?}: {line}"
            );
        }
    }
    Ok(())
}

/// A key of the thread-key shape goes on to the server: the longest one, 2,000 characters after
/// the `:`, and one whose scheme holds each of `+`, `.`, `-` and a digit. Each sends the server
/// a request and is not refused as a key. Control: a build whose limit is one character shorter
/// refuses the longest key and sends no request.
#[test]
fn a_key_of_the_thread_key_shape_reaches_the_server() -> Result<()> {
    let world = World::new("extract-taken-keys")?;
    let (origin, count) = counting()?;
    let longest = format!("slack:{}", "a".repeat(2000));
    for key in [
        longest.as_str(),
        "git+ssh.v2-x:example.com/widgets#9",
        ROOT_Q,
    ] {
        let before = count.load(Ordering::SeqCst);
        let output = world.extract_at(&origin, &["--session", "test-run", key], &[])?;
        assert!(count.load(Ordering::SeqCst) > before, "{key}: {output:?}");
        assert!(
            !output.stderr.contains("is not a thread key"),
            "{key}: {output:?}"
        );
    }
    Ok(())
}

/// A key of the thread-key shape can still hold a credential, since a credential has no white
/// space: the lines that name a key take the credential out of it. The `extract_end` line keeps
/// the key as it came, since the runner matches that field against the key it sent. Control: a
/// build that prints the key as it came in its human lines keeps the token there too.
#[test]
fn a_credential_in_a_key_is_taken_out_of_the_lines_that_name_it() -> Result<()> {
    let token = format!("ghs_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    let key = format!("github:example.com/widgets#{token}");
    let mut world = World::new("extract-key-credential")?;
    world.start()?;
    let output = world.extract(&["--session", "test-run", &key])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    for line in output.stdout.lines() {
        let machine = serde_json::from_str::<Value>(line).is_ok();
        assert_eq!(line.contains(&token), machine, "{line}");
    }
    assert!(
        output
            .stdout
            .contains("ctx extract: github:example.com/widgets#[redacted] held: "),
        "{output:?}"
    );
    Ok(())
}
