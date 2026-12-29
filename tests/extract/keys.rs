//! The keys `ctx extract` takes: each has the runner's thread-key shape (`runner/lib/contract.jq`,
//! `thread_key`), or the command refuses, with exit 2, before it reads anything. And how its
//! lines print a key, or a pointer the model chose.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use super::support::fake_http::{self, Response};
use super::{
    citing, covered, crafted_pointers, extract_lines, outcome, question_thread, summary_field,
    World, ROOT_Q,
};

#[path = "../support/thread_keys.rs"]
mod thread_keys;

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

/// Each case of the one thread-key table ([`thread_keys::thread_key_cases`]) gets the same answer
/// from this build's `ctx extract` as from `contract.jq`'s `thread_key`, as this checkout's
/// runner library holds it, and both are the table's: a key jq takes reaches the server, and a
/// key jq refuses is refused as no thread key, with no request sent. Control: a build whose check
/// refuses only a space, a newline, a carriage return and an escape takes the tab, U+00A0,
/// U+2028, U+3000, DEL and U+009B that jq refuses.
#[test]
fn ctx_extract_takes_the_keys_the_runners_thread_key_takes() -> Result<()> {
    let world = World::new("extract-key-cases")?;
    let (origin, count) = counting()?;
    let cases = thread_keys::thread_key_cases();
    let keys: Vec<&str> = cases.iter().map(|(key, _)| key.as_str()).collect();
    let jq = Command::new("jq")
        .arg("-nc")
        .arg("-L")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("runner/lib"))
        .args(["--argjson", "keys"])
        .arg(serde_json::to_string(&keys)?)
        .arg(r#"include "contract"; $keys | map(thread_key)"#)
        .output()
        .context("running jq")?;
    ensure!(
        jq.status.success(),
        "jq failed: {}",
        String::from_utf8_lossy(&jq.stderr)
    );
    let by_jq: Vec<bool> = serde_json::from_slice(&jq.stdout)?;
    ensure!(by_jq.len() == cases.len(), "jq answered {by_jq:?}");
    let mut wrong = Vec::new();
    for ((key, want), jq_takes) in cases.iter().zip(by_jq) {
        let before = count.load(Ordering::SeqCst);
        let output = world.extract_at(&origin, &["--session", "test-run", key], &[])?;
        let sent = count.load(Ordering::SeqCst) > before;
        let refused = output.exit_code == 2 && output.stderr.contains("is not a thread key");
        let shown: String = key.chars().take(40).collect();
        if sent == refused {
            wrong.push(format!(
                "{shown:?}: ctx extract sent a request: {sent}; refused the key: {refused}; \
                 {output:?}"
            ));
        } else if sent != jq_takes || sent != *want {
            wrong.push(format!(
                "{shown:?} ({} characters): ctx extract takes it: {sent}; contract.jq's \
                 thread_key: {jq_takes}; the table: {want}",
                key.chars().count()
            ));
        }
    }
    ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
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

/// A pointer the model chose is printed on the held line only inside a JSON string, so no
/// crafted pointer ([`crafted_pointers`]) can read as coverage or as a line of its own: the held
/// line ends with the string's closing quote and is no JSON, the only JSON lines are the thread's
/// three `message_end` lines and its `extract_end` line, whose `covered_through` is null, and the
/// summary line ends `held … covered_through none`. The words sent back to the model name the
/// pointer as it was given. Control: a build that prints a reason's pointer bare ends the held
/// line with the crafted window, or prints the crafted JSON line whole.
#[test]
fn a_held_line_quotes_a_pointer_the_model_chose() -> Result<()> {
    let mut world = World::new("extract-held-pointer")?;
    question_thread(&world)?;
    world.start()?;
    let window_tail = regex::Regex::new(r" covered_through [0-9A-Za-z-]{1,64}$")?;
    for (run, crafted) in crafted_pointers().iter().enumerate() {
        for _ in 0..3 {
            world.model.answer(&citing(crafted))?;
        }
        let output = world.extract(&["--session", "test-run", ROOT_Q])?;
        assert_eq!(output.exit_code, 1, "{output:?}");
        assert_eq!(world.model.calls()?, 3 * run + 3, "{output:?}");
        let requests = world.model.requests()?;
        let resent = requests
            .get(3 * run + 1)
            .and_then(|(_, body)| body.pointer("/messages/2/content/0/content"))
            .and_then(Value::as_str)
            .context("the second request sends the refusal back")?;
        assert!(
            resent.contains(&format!(
                "{crafted} is no message or cited excerpt of the unit"
            )),
            "{resent}"
        );
        let held = extract_lines(&output, ROOT_Q)
            .into_iter()
            .find(|line| line.starts_with(&format!("ctx extract: {ROOT_Q} held: ")))
            .context("a held line")?;
        assert!(
            held.contains(&format!("pointer {}", json!(crafted))),
            "{held}"
        );
        assert!(held.ends_with('"'), "{held}");
        assert!(!window_tail.is_match(held), "{held}");
        let kinds: Vec<Value> = output
            .stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .map(|line| line.get("type").cloned().unwrap_or(Value::Null))
            .collect();
        assert_eq!(
            kinds,
            [
                json!("message_end"),
                json!("message_end"),
                json!("message_end"),
                json!("extract_end")
            ],
            "{output:?}"
        );
        assert_eq!(outcome(&output, ROOT_Q)?, "held");
        assert_eq!(summary_field(&output, ROOT_Q, "calls")?, "3");
        assert_eq!(summary_field(&output, ROOT_Q, "covered_through")?, "none");
        assert_eq!(covered(&output, ROOT_Q)?, Value::Null, "{output:?}");
        assert_eq!(world.entry(ROOT_Q)?, None);
    }
    Ok(())
}
