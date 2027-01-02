//! `GET /v1/windows/{id}/context`: the server runs the tree's context source for one window and
//! answers what it said, cleaned, or that it is unavailable — never an error status.

#[path = "context_source/scopes.rs"]
mod scopes;
#[path = "context_source/stderr.rs"]
mod stderr;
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
fn tree_with_source(
    label: &str,
    stub: &str,
    extra: &str,
) -> Result<(support::FixtureTree, String, PathBuf)> {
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
) -> Result<(support::FixtureTree, String, PathBuf)> {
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

fn scoped_fixture(label: &str) -> Result<(support::FixtureTree, PathBuf)> {
    scoped_fixture_with_scheme(label, "github")
}

fn scoped_fixture_with_scheme(
    label: &str,
    scheme: &str,
) -> Result<(support::FixtureTree, PathBuf)> {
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
    std::fs::write(tree.join("ctx.toml"), format!("{config}\n[[sources]]\nid = 'github'\nkind = 'github'\nscheme = '{scheme}'\nperson_login = 'example-person'\n"))?;
    std::fs::write(tree.join("decisions/x.md"), format!("---\ntype: decision\nstatus: closed\nsource: {scheme}:example-org/widgets#42/comment/1\n---\nThe thread's record.\n"))?;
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
        let pointer = pointer.replacen("github:", &format!("{scheme}:"), 1);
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
    ctx_memory::store::Store::load(&data, &state, &ctx_memory::store::Keep::everything())?;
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

/// A record read that asks for later changes names in `later_of` only the record's own items: the
/// issue it was raised on, and not `ACME-7`, which only a message of the thread it cites names.
/// Control: the same read without `later` sends no `later_of`.
#[test]
fn a_record_read_asks_later_changes_of_its_own_items_alone() -> Result<()> {
    let (tree, request) = scoped_fixture("context-record-later")?;
    let server = Server::start(&tree, &[])?;
    let mut sent = Vec::new();
    for query in [
        "record=decisions%2Fx.md&later=true",
        "record=decisions%2Fx.md",
    ] {
        let reply = server.get(
            server.tailnet_address()?,
            &format!("/v1/context?{query}"),
            &[("Tailscale-User-Login", CYCLE)],
        )?;
        assert_eq!(reply.status, 200, "{}", reply.body);
        sent.push(serde_json::from_str::<Value>(&std::fs::read_to_string(
            &request,
        )?)?);
    }
    drop(server);
    remove_fixture(&tree)?;

    let [later, plain] = sent.as_slice() else {
        anyhow::bail!("two reads were not sent: {sent:?}");
    };
    assert_eq!(
        later.get("subjects"),
        Some(&serde_json::json!([
            "https://github.com/example-org/widgets/issues/42",
            "ACME-7"
        ]))
    );
    assert_eq!(
        later.get("later_of"),
        Some(&serde_json::json!([
            "https://github.com/example-org/widgets/issues/42"
        ])),
        "{later}"
    );
    assert_eq!(plain.get("later_of"), None, "{plain}");
    Ok(())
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
    // A window's context reads no activity and no later changes: it says so, not answers as if
    // none were written.
    for query in ["since=2026-01-01T00%3A00%3A00Z", "later=true"] {
        let reply = server.get(
            server.tailnet_address()?,
            &format!("/v1/windows/w-1/context?{query}"),
            &[("Tailscale-User-Login", CYCLE)],
        )?;
        assert_eq!(reply.status, 400, "{}", reply.body);
        assert!(
            reply
                .body
                .to_string()
                .contains("since and later are for a record"),
            "{}",
            reply.body
        );
        assert!(!request.exists(), "context program ran for a window");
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

fn configured_context_rows(scheme: &str) -> Vec<Value> {
    [
        (
            "github",
            "widgets#42/comment/3",
            "github:example-org/widgets",
            "ci-example-agent",
            "User",
            "ACME-998",
            Some("https://github.com/example-org/widgets/issues/998"),
        ),
        (
            "github",
            "widgets#42/comment/4",
            "github:example-org/widgets",
            "example-person",
            "User",
            "ACME-8",
            None,
        ),
        (
            "github",
            "widgets#43/comment/4",
            "github:example-org/widgets",
            "example-person",
            "User",
            "ACME-44",
            Some("https://github.com/example-org/widgets/issues/43"),
        ),
        (
            "github",
            "widgets@d56570d",
            "github:example-org/widgets",
            "example-person",
            "User",
            "ACME-55",
            Some("https://github.com/example-org/widgets/commit/d56570d"),
        ),
        (
            "mirror",
            "widgets#42/comment/1",
            "mirror:example-org/widgets",
            "example-person",
            "User",
            "ACME-66",
            Some("https://github.com/example-org/widgets/issues/66"),
        ),
        // Literal `github` grouping follows the pointer's repository, while a configured scheme
        // requires matching stream metadata: a record of the item's stream whose pointer names
        // another repository joins no thread of the stream's items.
        (
            "github",
            "other#42/comment/99",
            "github:example-org/widgets",
            "example-person",
            "User",
            "ACME-77",
            Some("https://github.com/example-org/widgets/issues/77"),
        ),
        (
            "github",
            "widgets#42/comment/5",
            "github:example-org/widgets",
            "build-bot[bot]",
            "Bot",
            "ACME-997",
            Some("https://github.com/example-org/widgets/issues/997"),
        ),
    ]
    .into_iter()
    .map(|(source, locator, stream, author, kind, text, url)| {
        let pointer_scheme = if source == "github" { scheme } else { "mirror" };
        serde_json::json!({
            "source": source,
            "record": {
                "pointer": format!("{pointer_scheme}:example-org/{locator}"),
                "stream": stream, "ts": "2026-10-25T14:00:00Z",
                "author": author, "text": text, "title": text,
                "url": url,
                "raw": {"author_type": kind},
            },
        })
    })
    .collect()
}

fn configured_context_fixture(
    scheme: &str,
    allowed: bool,
) -> Result<(support::FixtureTree, PathBuf)> {
    let label = format!("context-configured-{scheme}-{allowed}");
    let (tree, request) = scoped_fixture_with_scheme(&label, scheme)?;
    let mut config = std::fs::read_to_string(tree.join("ctx.toml"))?.replace(
        "person_login = 'example-person'",
        "person_login = 'example-person'\nagent_logins = ['*-example-agent']",
    );
    if !allowed {
        config = config.replace(
            "link_prefixes = ['https://github.com/']",
            "link_prefixes = ['https://github.com/another-org/']",
        );
    }
    std::fs::write(
        tree.join("ctx.toml"),
        format!("{config}\n[[sources]]\nid = 'mirror'\nkind = 'echo'\nscheme = 'mirror'\n"),
    )?;
    std::fs::write(
        tree.join("decisions/x.md"),
        format!(
            "---\ntype: decision\nstatus: closed\n---\n\
             {scheme}:example-org/widgets#42/review/999\n"
        ),
    )?;
    std::fs::write(
        tree.join("decisions/not-items.md"),
        format!(
            "---\ntype: decision\nstatus: closed\n---\n\
             {scheme}:example-org/widgets@d56570d\n\
             mirror:example-org/widgets#42/review/999\n\
             unregistered:example-org/widgets#42/review/999\n"
        ),
    )?;
    let root = tree.parent().context("fixture root")?;
    let window = "20261025T140000Z-0000";
    let dir = root.join("data/windows").join(window);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::json!({
            "version": 1, "window": window,
            "generated_at": "2026-10-25T14:00:00Z", "window_end": "2026-10-25T14:00:00Z",
            "sources": {}, "warnings": [], "exit_status": "ok",
        })
        .to_string(),
    )?;
    let rows: Vec<_> = configured_context_rows(scheme)
        .iter()
        .map(Value::to_string)
        .collect();
    std::fs::write(dir.join("records.jsonl"), format!("{}\n", rows.join("\n")))?;
    std::fs::write(dir.join("rendered.md"), "# context controls\n")?;
    git(&tree, &["add", "ctx.toml", "decisions"])?;
    commit(&tree, "configured GitHub context cases")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    Ok((tree, request))
}

fn clear_context_request(request: &std::path::Path) -> Result<()> {
    match std::fs::remove_file(request) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn configured_context_observation(answer: &Value, request: &std::path::Path) -> Result<Value> {
    let observation = serde_json::json!({
        "window": answer.get("window"), "subjects": answer.get("subjects"),
    });
    assert!(
        answer.get("unavailable").is_none(),
        "context subjects differ: context unavailable: {answer}"
    );
    if answer
        .get("subjects")
        .and_then(Value::as_array)
        .is_some_and(|subjects| !subjects.is_empty())
    {
        let sent: Value = serde_json::from_str(&std::fs::read_to_string(request)?)?;
        assert_eq!(
            sent, observation,
            "context subjects differ: program request differs from response"
        );
    } else {
        assert!(
            !request.exists(),
            "context subjects differ: program ran with no subjects"
        );
    }
    Ok(observation)
}

fn configured_local_context(
    tree: &std::path::Path,
    request: &std::path::Path,
    args: &[&str],
) -> Result<Value> {
    clear_context_request(request)?;
    let output = support::ctx_local(tree, args)?;
    assert_eq!(
        output.exit_code, 0,
        "context subjects differ: local {args:?}; {}{}",
        output.stdout, output.stderr
    );
    let answer: Value = serde_json::from_str(&output.stdout)?;
    let answer = answer.get("data").context("local context response")?;
    configured_context_observation(answer, request)
}

fn configured_server_context(
    server: &Server,
    request: &std::path::Path,
    query: &str,
) -> Result<Value> {
    clear_context_request(request)?;
    let reply = server.get(
        server.tailnet_address()?,
        &format!("/v1/context?{query}"),
        &[("Tailscale-User-Login", CYCLE)],
    )?;
    assert_eq!(
        reply.status, 200,
        "context subjects differ: server {query}; {}",
        reply.body
    );
    configured_context_observation(&reply.body, request)
}

fn configured_context_expected(scheme: &str, allowed: bool, thread: bool) -> Value {
    let link = "https://github.com/example-org/widgets/issues/42";
    let mut subjects = vec!["ACME-7", "ACME-8"];
    if allowed {
        if thread {
            subjects.push(link);
        } else {
            subjects.insert(0, link);
        }
    }
    let scope = if thread {
        format!("thread:{scheme}:example-org/widgets#42/review/999")
    } else {
        "record:decisions/x.md".to_owned()
    };
    serde_json::json!({"window": scope, "subjects": subjects})
}

#[test]
fn configured_github_scheme_context_uses_item_links_and_admission_rules() -> Result<()> {
    use ctx_memory::context_source::scope::github_link;

    for pointer in [
        "gh-alt:example-org/widgets#42/comment/1",
        "unregistered:example-org/widgets#42",
    ] {
        assert_eq!(
            github_link(pointer),
            None,
            "context subjects differ: public API"
        );
    }
    let mut parity = Vec::new();
    for allowed in [true, false] {
        for scheme in ["github", "gh-alt"] {
            let (tree, request) = configured_context_fixture(scheme, allowed)?;
            let pointer = format!("{scheme}:example-org/widgets#42/review/999");
            let local_record = configured_local_context(
                &tree,
                &request,
                &["--json", "context", "--record", "decisions/x.md"],
            )?;
            let local_thread = configured_local_context(
                &tree,
                &request,
                &["--json", "context", "--thread", &pointer],
            )?;
            let server = Server::start(&tree, &[])?;
            let server_record =
                configured_server_context(&server, &request, "record=decisions%2Fx.md")?;
            let query = format!("thread={scheme}%3Aexample-org%2Fwidgets%2342%2Freview%2F999");
            let server_thread = configured_server_context(&server, &request, &query)?;
            let negative = configured_local_context(
                &tree,
                &request,
                &["--json", "context", "--record", "decisions/not-items.md"],
            )?;
            let server_negative =
                configured_server_context(&server, &request, "record=decisions%2Fnot-items.md")?;
            let actual = serde_json::json!({
                "local_record": local_record, "local_thread": local_thread,
                "server_record": server_record, "server_thread": server_thread,
                "negative": negative, "server_negative": server_negative,
            });
            let empty = serde_json::json!({
                "window": "record:decisions/not-items.md", "subjects": [],
            });
            let expected = serde_json::json!({
                "local_record": configured_context_expected(scheme, allowed, false),
                "server_record": configured_context_expected(scheme, allowed, false),
                "local_thread": configured_context_expected(scheme, allowed, true),
                "server_thread": configured_context_expected(scheme, allowed, true),
                "negative": empty, "server_negative": empty,
            });
            assert_eq!(
                actual, expected,
                "context subjects differ: {scheme}; allowed={allowed}"
            );
            parity.push(actual.to_string().replace("gh-alt:", "github:"));
            drop(server);
            remove_fixture(&tree)?;
        }
    }
    for pair in parity.as_chunks::<2>().0 {
        assert_eq!(
            pair.first(),
            pair.get(1),
            "context subjects differ: default/custom parity"
        );
    }
    Ok(())
}

/// `thread --unit` through `/v1/command` carries the context source's answer for a caller
/// `context_source.callers` names, and for any other caller `context: null` with
/// `context_withheld`, so the answer reaches no caller `/v1/context` would refuse.
#[test]
fn a_thread_unit_carries_the_context_answer_only_for_a_named_caller() -> Result<()> {
    let (tree, _, _) = tree_with_source(
        "context-unit",
        r#"printf '%s' '{"items":[{"ref":"OPS-7","title":"Cadence owner","status":"done"}]}'"#,
        "",
    )?;
    let server = Server::start(&tree, &[])?;
    let address = server.tailnet_address()?;
    let unit = |caller: &str| -> Result<Value> {
        let reply = server.post(
            address,
            "/v1/command",
            &serde_json::json!({ "argv": ["--json", "thread", "--unit", "echo:C0EXAMPLE01/record"] }),
            &[("Tailscale-User-Login", caller), ("X-Ctx-Protocol", "6")],
        )?;
        let printed: Value = serde_json::from_str(reply.text("stdout")?)
            .with_context(|| format!("thread --unit printed no JSON: {}", reply.body))?;
        printed.get("data").cloned().context("no data")
    };
    let named = unit(CYCLE)?;
    let other = unit("ada@example.com")?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(
        named.pointer("/context/items/0/ref"),
        Some(&Value::from("OPS-7")),
        "{named}"
    );
    assert_eq!(named.get("context_withheld"), Some(&Value::from(false)));
    assert_eq!(other.get("context"), Some(&Value::Null), "{other}");
    assert_eq!(other.get("context_withheld"), Some(&Value::from(true)));
    Ok(())
}
