//! Remote mode's client: where it sends a caller's records and identity token.
//!
//! A `ctx` with `CTX_SERVER` set sends every command and record to that server, and inside
//! Google Cloud it sends an identity token with each. These tests run the real client against
//! loopback stand-ins, and a stand-in HTTP proxy for a server off this machine, so what they
//! prove is the request that left the client, or that none did.

mod support;

use std::collections::BTreeSet;
use std::io::Write as _;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context as _, Result};
use serde_json::json;

use support::fake_http::FakeHttp;
use support::Local;

/// Where the metadata server mints an identity token.
const IDENTITY: &str = "/computeMetadata/v1/instance/service-accounts/default/identity";

/// What a server answers a forwarded command with.
fn answered() -> String {
    json!({ "stdout": "answered\n", "stderr": "", "exit_code": 0 }).to_string()
}

/// A metadata server that mints `token` for any audience.
fn metadata(token: &str) -> Result<FakeHttp> {
    let metadata = FakeHttp::start()?;
    metadata.json(IDENTITY, 200, token)?;
    Ok(metadata)
}

/// Runs `ctx search quarterly` as a remote client in exactly `environment`: no tree, and no
/// identity, token or proxy setting the test does not give it.
fn search(environment: &[(&str, &str)]) -> Result<Local> {
    run_client(&["search", "quarterly"], None, environment)
}

/// Runs `ctx` with `args` as a remote client in exactly `environment`, with `input` on standard
/// input when there is one: no tree, and no identity, token or proxy setting the test does not
/// give it.
fn run_client(args: &[&str], input: Option<&str>, environment: &[(&str, &str)]) -> Result<Local> {
    let cwd = support::scratch("remote-client-cwd")?;
    let mut command = support::binary();
    command
        .args(args)
        .current_dir(&cwd)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in [
        "CTX_MEMORY",
        "CTX_SERVER",
        "CTX_SERVER_AUDIENCE",
        "CTX_IMPERSONATE_SA",
        "CTX_SESSION_TOKEN_FILE",
        "CTX_SESSION_CA_FILE",
        "CTX_MEMBER_TOKEN",
        "CTX_GOOGLE_DESKTOP_CLIENT",
        "GCE_METADATA_HOST",
        "CTX_IAM_CREDENTIALS_URL",
        "CTX_SESSION",
        "OMP_SESSION_ID",
        "PI_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "CTX_TEST_REQUEST_TIMEOUT_MS",
        "CTX_TEST_RETRY_PAUSE_MS",
        "CTX_TEST_RETRY_BUDGET_MS",
    ] {
        command.env_remove(name);
    }
    command.envs(environment.iter().copied());
    let output = (|| -> Result<std::process::Output> {
        let mut child = command.spawn().context("running ctx as a remote client")?;
        if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
            // A client that refuses its arguments exits without reading its input: the write
            // then meets a closed pipe, and the client's answer is still what the test reads.
            match stdin.write_all(input.as_bytes()) {
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                written => written?,
            }
        }
        child
            .wait_with_output()
            .context("waiting for ctx as a remote client")
    })();
    support::remove_scratch(&cwd)?;
    let output = output?;
    Ok(Local {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code().unwrap_or(-1),
    })
}

/// `server.url("")` with the encoding a query string gives it.
fn query_encoded(text: &str) -> String {
    text.replace(':', "%3A").replace('/', "%2F")
}

/// The token is minted for the origin it is sent to, and sent there.
#[test]
fn a_token_is_minted_for_the_server_it_is_sent_to() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json("/v1/command", 200, &answered())?;
    let metadata = metadata("token-for-this-server")?;
    let origin = server.url("");

    let client = search(&[
        ("CTX_SERVER", &origin),
        ("CTX_SERVER_AUDIENCE", &origin),
        ("GCE_METADATA_HOST", &metadata.address().to_string()),
    ])?;

    let minted = metadata.requests()?;
    let received = server.requests()?;
    assert_eq!(client.exit_code, 0, "{}", client.stderr);
    assert_eq!(client.stdout, "answered\n");
    assert!(
        minted.first().is_some_and(|request| request
            .target
            .contains(&format!("audience={}", query_encoded(&origin)))),
        "the token was not minted for {origin}: {minted:?}"
    );
    assert_eq!(
        received
            .first()
            .and_then(|request| request.headers.get("authorization"))
            .map(String::as_str),
        Some("Bearer token-for-this-server")
    );
    Ok(())
}

/// An identity token lasts an hour, and one client may run longer. A request the server answers
/// `401` was not carried out, so the client mints a token again and sends that request once more
/// with it. Control: when the metadata server still gives the same token, the `401` ends the
/// request with no second send.
#[test]
fn a_token_the_server_no_longer_takes_is_minted_again() -> Result<()> {
    let refusal = "<html><head><title>401 Unauthorized</title></head></html>";
    for (second, sends, exit) in [("token-two", 2, 0), ("token-one", 1, 2)] {
        let server = FakeHttp::start()?;
        server.json("/v1/command", 401, refusal)?;
        server.then_json("/v1/command", 200, &answered())?;
        let metadata = metadata("token-one")?;
        metadata.then_json(IDENTITY, 200, second)?;
        let origin = server.url("");
        let client = search(&[
            ("CTX_SERVER", &origin),
            ("CTX_SERVER_AUDIENCE", &origin),
            ("GCE_METADATA_HOST", &metadata.address().to_string()),
        ])?;
        let sent: Vec<Option<String>> = server
            .requests()?
            .into_iter()
            .map(|request| request.headers.get("authorization").cloned())
            .collect();
        assert_eq!(client.exit_code, exit, "{second}: {}", client.stderr);
        assert_eq!(sent.len(), sends, "{second}: {sent:?}");
        assert_eq!(
            sent.last().cloned().flatten(),
            Some(format!("Bearer {second}")),
            "{second}"
        );
        assert_eq!(metadata.hits(IDENTITY)?, 2, "{second}");
        if exit != 0 {
            assert!(
                client.stderr.contains("401 Unauthorized"),
                "{}",
                client.stderr
            );
        }
    }
    Ok(())
}

/// A write is sent again after a `401` as well, since the server did nothing with it, and once
/// only: a second `401` ends it.
#[test]
fn a_write_the_server_answers_401_is_sent_once_more_with_a_new_token() -> Result<()> {
    for taken in [true, false] {
        let server = FakeHttp::start()?;
        server.json("/v1/records/put", 401, "<html></html>")?;
        if taken {
            let committed = json!({ "commit": "c0ffee" }).to_string();
            server.then_json("/v1/records/put", 200, &committed)?;
        }
        let metadata = metadata("token-one")?;
        metadata.then_json(IDENTITY, 200, "token-two")?;
        metadata.then_json(IDENTITY, 200, "token-three")?;
        let origin = server.url("");
        let client = run_client(
            &["record", "put", "decisions/example.md", "-"],
            Some("---\ntype: decision\n---\nExample.\n"),
            &[
                ("CTX_SERVER", &origin),
                ("CTX_SERVER_AUDIENCE", &origin),
                ("GCE_METADATA_HOST", &metadata.address().to_string()),
            ],
        )?;
        let sent: Vec<Option<String>> = server
            .requests()?
            .into_iter()
            .filter(|request| request.path == "/v1/records/put")
            .map(|request| request.headers.get("authorization").cloned())
            .collect();
        assert_eq!(client.exit_code == 0, taken, "{}", client.stderr);
        assert_eq!(
            sent,
            ["Bearer token-one", "Bearer token-two"].map(|token| Some(token.to_owned())),
            "{taken}: {}",
            client.stderr
        );
    }
    Ok(())
}

/// Runs `ctx search quarterly` against a stand-in server in `environment`, and returns what the
/// client printed and the session header of each request the server got.
fn sessions_sent(environment: &[(&str, &str)]) -> Result<(Local, Vec<Option<String>>)> {
    let server = FakeHttp::start()?;
    server.json("/v1/command", 200, &answered())?;
    let origin = server.url("");
    let client = search(&[&[("CTX_SERVER", origin.as_str())][..], environment].concat())?;
    let sent = server
        .requests()?
        .into_iter()
        .map(|request| request.headers.get("x-ctx-session").cloned())
        .collect();
    Ok((client, sent))
}

/// One variable a test sets for the client, and its value.
type Binding = (&'static str, &'static str);

/// Every request names the caller's session in `X-Ctx-Session`, so the server's log can tell
/// apart sessions that reach it under one identity: `CTX_SESSION` when it is set, else an
/// exported Oh My Pi id, else the id Oh My Pi's bash tool gives every command its agent runs,
/// else Claude Code's, else none. An empty variable counts as unset.
#[test]
fn every_request_names_the_caller_s_session() -> Result<()> {
    let omp = ("OMP_SESSION_ID", "01a1b2c3-0000-7000-8000-000000000001");
    let pi = ("PI_SESSION_ID", "01a1b2c3-0000-7000-8000-000000000002");
    let claude = (
        "CLAUDE_CODE_SESSION_ID",
        "5f0c7d1e-2222-4333-8444-555566667777",
    );
    let cases: [(&[Binding], Option<&str>); 6] = [
        (
            &[("CTX_SESSION", "ctx-agent-x7k2p"), omp, claude],
            Some("ctx-agent-x7k2p"),
        ),
        (&[omp, pi, claude], Some(omp.1)),
        (&[pi, claude], Some(pi.1)),
        (&[("CTX_SESSION", ""), claude], Some(claude.1)),
        (&[claude], Some(claude.1)),
        (&[], None),
    ];
    for (environment, expected) in cases {
        let (client, sent) = sessions_sent(environment)?;
        assert_eq!(client.exit_code, 0, "{}", client.stderr);
        assert_eq!(client.stderr, "", "{environment:?}");
        assert_eq!(sent, [expected.map(str::to_owned)], "{environment:?}");
    }
    Ok(())
}

/// A session id the header cannot carry, white space included, is not sent, and no later
/// variable is sent in its place: the caller chose that name, so the command still runs,
/// unnamed, and the caller is told in one line which variable did not go.
#[test]
fn a_session_the_header_cannot_carry_is_not_sent_and_the_caller_is_told() -> Result<()> {
    for unfit in ["chief of staff", " "] {
        let (client, sent) = sessions_sent(&[
            ("CTX_SESSION", unfit),
            ("OMP_SESSION_ID", "01a1b2c3-0000-7000-8000-000000000001"),
        ])?;
        assert_eq!(client.exit_code, 0, "{unfit:?}: {}", client.stderr);
        assert_eq!(client.stdout, "answered\n", "{unfit:?}");
        assert_eq!(sent, [None::<String>], "{unfit:?}");
        assert!(
            client
                .stderr
                .starts_with("ctx: CTX_SESSION is not sent to the server as this session's id"),
            "{unfit:?}: {}",
            client.stderr
        );
        assert_eq!(
            client.stderr.lines().count(),
            1,
            "{unfit:?}: {}",
            client.stderr
        );
    }
    Ok(())
}

/// The protocol version this release's client speaks, pinned as the wire carries it, so a
/// release that changes it changes these tests too.
const PROTOCOL: &str = "8";

/// Every request names the protocol version the client speaks in `X-Ctx-Protocol`, so a server
/// can refuse a route whose meaning changed since that version rather than misread it: a read, a
/// write, and the client's own asks for the server's version, at `/v1/protocol` and, for this
/// server that does not answer it, at `/healthz`.
#[test]
fn every_request_names_the_client_s_protocol_version() -> Result<()> {
    let marker = json!({
        "marker": {
            "version": 1,
            "window": "20260102T000000Z-0000",
            "advanced_at": "2026-01-02T01:00:00Z",
            "by": "ada@example.com (s)"
        }
    });
    let server = FakeHttp::start()?;
    server.json("/v1/command", 200, &answered())?;
    server.json("/v1/marker/advance", 200, &marker.to_string())?;
    server.json_with_headers(
        "/healthz",
        200,
        &[("X-Ctx-Protocol", PROTOCOL)],
        &json!({ "ok": true }).to_string(),
    )?;
    let origin = server.url("");
    let environment = [("CTX_SERVER", origin.as_str())];
    let ran = [
        search(&environment)?,
        run_client(
            &["marker", "advance", "20260102T000000Z-0000"],
            None,
            &environment,
        )?,
        run_client(&["protocol"], None, &environment)?,
    ];

    for client in &ran {
        assert_eq!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    }
    let sent: Vec<(String, Option<String>)> = server
        .requests()?
        .into_iter()
        .map(|request| (request.path, request.headers.get("x-ctx-protocol").cloned()))
        .collect();
    let expected: Vec<(String, Option<String>)> = [
        "/v1/command",
        "/v1/marker/advance",
        "/v1/protocol",
        "/healthz",
    ]
    .iter()
    .map(|path| ((*path).to_owned(), Some(PROTOCOL.to_owned())))
    .collect();
    assert_eq!(sent, expected);
    Ok(())
}

/// `ctx protocol` says which protocol version this client speaks and which one its server names
/// in `X-Ctx-Protocol` on `/healthz`, whatever the probe's status: a wedged copy still speaks
/// one. These servers answer `/v1/protocol` with a `404` that names no version, as a server
/// older than the version header does, so the client asks `/healthz` after it. A server older
/// than that header names none, which is protocol 0. An answer that names none and is not a
/// success is not taken for such a server, since a proxy or a load balancer answers like that in
/// the server's place: the command fails and names the status. With no server configured, only
/// the client's version is known.
#[test]
fn ctx_protocol_reports_the_client_s_and_the_server_s_versions() -> Result<()> {
    let reported = |headers: &[(&str, &str)], status: u16| -> Result<Local> {
        let server = FakeHttp::start()?;
        let body = json!({ "ok": status == 200 }).to_string();
        server.json_with_headers("/healthz", status, headers, &body)?;
        run_client(
            &["--json", "protocol"],
            None,
            &[("CTX_SERVER", &server.url(""))],
        )
    };
    let newer = reported(&[("X-Ctx-Protocol", "9")], 200)?;
    let wedged = reported(&[("X-Ctx-Protocol", "9")], 503)?;
    let older = reported(&[], 200)?;
    let proxy = reported(&[], 403)?;
    let alone = run_client(&["--json", "protocol"], None, &[])?;

    for (what, client, server) in [
        ("a newer server", &newer, json!(9)),
        ("a wedged server", &wedged, json!(9)),
        ("a server older than the header", &older, json!(0)),
        ("no server", &alone, serde_json::Value::Null),
    ] {
        assert_eq!(
            client.exit_code, 0,
            "{what}: {}{}",
            client.stdout, client.stderr
        );
        let envelope: serde_json::Value = serde_json::from_str(client.stdout.trim())
            .with_context(|| format!("{what}: decoding {}", client.stdout))?;
        assert_eq!(
            envelope.get("data"),
            Some(&json!({ "client": 8, "server": server })),
            "{what}: {}",
            client.stdout
        );
    }
    assert_ne!(proxy.exit_code, 0, "{}", proxy.stdout);
    assert!(
        format!("{}{}", proxy.stdout, proxy.stderr).contains("403"),
        "the failure does not name the status: {}{}",
        proxy.stdout,
        proxy.stderr
    );
    Ok(())
}

/// One path a stand-in server answers: the path, its status and its headers.
type Answer<'a> = (&'a str, u16, &'a [(&'a str, &'a str)]);

/// Runs `ctx --json protocol` against a server that answers each of `answers`, and every other
/// path `404` naming no version. Returns the client and the paths it asked, in order.
fn protocol_against(answers: &[Answer<'_>]) -> Result<(Local, Vec<String>)> {
    let server = FakeHttp::start()?;
    for (path, status, headers) in answers {
        let body = json!({ "ok": *status == 200 }).to_string();
        server.json_with_headers(path, *status, headers, &body)?;
    }
    let client = run_client(
        &["--json", "protocol"],
        None,
        &[("CTX_SERVER", &server.url(""))],
    )?;
    let asked = server
        .requests()?
        .into_iter()
        .map(|request| request.path)
        .collect();
    Ok((client, asked))
}

/// `ctx protocol` asks `/v1/protocol` first, because on a `run.app` URL Cloud Run's front end
/// answers `/healthz` itself with a `404` that names no version. A server with the route names
/// its version there. A v0.3.2 to v0.3.5 server has no such route, but its `404` names its
/// version as every answer of it does, which is enough: the client does not ask `/healthz`,
/// which Cloud Run would answer in its place. Only a `404` that names no version, a server's
/// older than the version header, sends the client on to `/healthz`.
#[test]
fn ctx_protocol_asks_the_protocol_route_first_and_healthz_only_after_a_bare_404() -> Result<()> {
    let newer = protocol_against(&[
        ("/v1/protocol", 200, &[("X-Ctx-Protocol", "9")]),
        ("/healthz", 200, &[("X-Ctx-Protocol", "8")]),
    ])?;
    // Cloud Run's own 404 at /healthz names no version.
    let without_the_route = protocol_against(&[
        ("/v1/protocol", 404, &[("X-Ctx-Protocol", "1")]),
        ("/healthz", 404, &[]),
    ])?;
    let older_than_the_header = protocol_against(&[("/healthz", 200, &[])])?;

    for (what, (client, asked), server, paths) in [
        ("a server with the route", &newer, 9, &["/v1/protocol"][..]),
        (
            "a v0.3.5 server behind Cloud Run",
            &without_the_route,
            1,
            &["/v1/protocol"][..],
        ),
        (
            "a server older than the header",
            &older_than_the_header,
            0,
            &["/v1/protocol", "/healthz"][..],
        ),
    ] {
        assert_eq!(
            client.exit_code, 0,
            "{what}: {}{}",
            client.stdout, client.stderr
        );
        let envelope: serde_json::Value = serde_json::from_str(client.stdout.trim())
            .with_context(|| format!("{what}: decoding {}", client.stdout))?;
        assert_eq!(
            envelope.get("data"),
            Some(&json!({ "client": 8, "server": server })),
            "{what}: {}",
            client.stdout
        );
        assert_eq!(asked, paths, "{what}");
    }
    Ok(())
}

/// An answer at `/v1/protocol` that names no version and is not a server's `404` — Cloud Run
/// refusing the caller's token, say — fails `ctx protocol` at once, naming the status, as
/// `/healthz`'s did before. A `404` that names no version at both paths is what a proxy answers,
/// or Cloud Run for a server older than the version header: it fails with exit 2 and names both
/// paths, so it is not taken for protocol 0.
#[test]
fn ctx_protocol_fails_when_no_answer_names_a_version() -> Result<()> {
    let refused = protocol_against(&[("/v1/protocol", 403, &[])])?;
    let nowhere = protocol_against(&[])?;

    for (what, (client, asked), words, paths) in [
        (
            "a refusal at the route",
            &refused,
            &[
                "403",
                "/v1/protocol",
                "naming no protocol version",
                "proxy's",
            ][..],
            &["/v1/protocol"][..],
        ),
        (
            "a 404 at both paths",
            &nowhere,
            &[
                "404",
                "/v1/protocol",
                "/healthz",
                "naming no protocol version",
                "proxy's",
            ][..],
            &["/v1/protocol", "/healthz"][..],
        ),
    ] {
        let printed = format!("{}{}", client.stdout, client.stderr);
        assert_eq!(client.exit_code, 2, "{what}: {printed}");
        for word in words {
            assert!(printed.contains(*word), "{what}: no {word:?} in {printed}");
        }
        assert_eq!(asked, paths, "{what}");
    }
    Ok(())
}

/// `ctx protocol` is a probe: a script asks it in a loop until a starting server answers, and
/// checks between two asks that the server is still running. So it asks once, whatever it gets:
/// a gateway's `503` that names no version fails it at once, as before, though the client's
/// budget would let it send again.
#[test]
fn ctx_protocol_asks_once_even_after_a_gateway_answer() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json("/v1/protocol", 503, "upstream connect error")?;

    let client = run_client(
        &["protocol"],
        None,
        &[("CTX_SERVER", &server.url("")), QUICK_PAUSE, SHORT_BUDGET],
    )?;

    let printed = format!("{}{}", client.stdout, client.stderr);
    assert_eq!(client.exit_code, 2, "{printed}");
    assert_eq!(server.hits("/v1/protocol")?, 1, "{printed}");
    assert!(printed.contains("naming no protocol version"), "{printed}");
    assert!(!printed.contains(SENT_AGAIN_AFTER), "{printed}");
    Ok(())
}

/// The ask for the server's protocol that a guarded put makes before it sends is part of that
/// put: a gateway's answer to it is asked again within the put's budget, and the put lands.
#[test]
fn a_guarded_puts_protocol_ask_is_sent_again_after_a_gateway_answer() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json(
        "/v1/protocol",
        502,
        "<html><body>502 Bad Gateway</body></html>",
    )?;
    server.then_json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    server.json(
        "/v1/records/put",
        200,
        &json!({ "commit": "c0ffee" }).to_string(),
    )?;

    let client = run_client(
        &[
            "record",
            "put",
            "decisions/cadence.md",
            "-",
            "--expect-sha256",
            "absent",
        ],
        Some("a record"),
        &[("CTX_SERVER", &server.url("")), QUICK_PAUSE],
    )?;

    assert_eq!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(server.hits("/v1/protocol")?, 2, "{}", client.stderr);
    assert_eq!(server.hits("/v1/records/put")?, 1, "{}", client.stderr);
    assert_eq!(client.stdout, "c0ffee decisions/cadence.md\n");
    Ok(())
}

#[test]
fn session_identity_refuses_http_and_google_mode_before_sending() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json("/v1/command", 200, &answered())?;
    let metadata = metadata("must-not-be-minted")?;
    let origin = server.url("");
    let tree = support::fixture_tree("session-token-file")?;
    let token = tree.join("token");
    std::fs::write(&token, "projected-session-token\n")?;
    let token = token.to_str().context("token file path")?;

    let plain = search(&[("CTX_SERVER", &origin), ("CTX_SESSION_TOKEN_FILE", token)])?;
    let ambiguous = search(&[
        ("CTX_SERVER", "https://ctx.example.invalid"),
        ("CTX_SESSION_TOKEN_FILE", token),
        ("CTX_SERVER_AUDIENCE", "https://ctx.example.invalid"),
        ("GCE_METADATA_HOST", &metadata.address().to_string()),
        ("CTX_TEST_REQUEST_TIMEOUT_MS", "1000"),
        ("CTX_TEST_RETRY_BUDGET_MS", "0"),
    ])?;
    // On an older client the impersonation setting alone is ignored, so bound
    // the negative control's attempt to reach the test-only destination.
    let impersonation = search(&[
        ("CTX_SERVER", "https://ctx.example.invalid"),
        ("CTX_SESSION_TOKEN_FILE", token),
        ("CTX_IMPERSONATE_SA", "an-account@example.invalid"),
        ("CTX_TEST_REQUEST_TIMEOUT_MS", "1000"),
        ("CTX_TEST_RETRY_BUDGET_MS", "0"),
    ])?;
    let absent = run_client(
        &["protocol"],
        None,
        &[
            ("CTX_SERVER", ""),
            ("CTX_SESSION_TOKEN_FILE", token),
            ("XDG_CONFIG_HOME", tree.to_str().context("fixture path")?),
        ],
    )?;
    support::remove_fixture(&tree)?;

    for (reply, error) in [
        (plain, "HTTPS"),
        (ambiguous, "CTX_SERVER_AUDIENCE"),
        (impersonation, "CTX_IMPERSONATE_SA"),
        (absent, "CTX_SERVER"),
    ] {
        assert_ne!(reply.exit_code, 0, "unexpected success: {}", reply.stdout);
        assert!(reply.stderr.contains(error), "{}", reply.stderr);
        assert!(!reply.stderr.contains("projected-session-token"));
    }
    assert!(server.requests()?.is_empty(), "the client sent plain HTTP");
    assert_eq!(metadata.hits(IDENTITY)?, 0, "the client minted a token");
    Ok(())
}

#[test]
fn session_identity_sends_fresh_file_only_to_its_trusted_https_origin() -> Result<()> {
    use support::tls_fixture;

    let server = FakeHttp::start_tls(tls_fixture::config()?)?;
    server.json("/v1/command", 200, &answered())?;
    let elsewhere = FakeHttp::start_tls(tls_fixture::config()?)?;
    let proxy = FakeHttp::start()?;
    let scratch = support::scratch("session-client-tls")?;
    let ca = scratch.join("root.pem");
    let wrong_ca = scratch.join("wrong.pem");
    let token = scratch.join("token");
    std::fs::write(&ca, tls_fixture::CA)?;
    std::fs::write(&wrong_ca, tls_fixture::CERTIFICATE)?;
    let origin = format!("https://{}", server.address());
    let proxy_url = proxy.url("");
    let client = |root: Option<&std::path::Path>| -> Result<Local> {
        let mut environment = vec![
            ("CTX_SERVER", origin.as_str()),
            (
                "CTX_SESSION_TOKEN_FILE",
                token.to_str().context("token path")?,
            ),
            ("HTTPS_PROXY", proxy_url.as_str()),
            ("https_proxy", proxy_url.as_str()),
            ("CTX_TEST_REQUEST_TIMEOUT_MS", "1000"),
            ("CTX_TEST_RETRY_BUDGET_MS", "0"),
        ];
        if let Some(root) = root {
            environment.push(("CTX_SESSION_CA_FILE", root.to_str().context("CA path")?));
        }
        search(&environment)
    };

    std::fs::write(&token, "session-one\n")?;
    let first = client(Some(&ca))?;
    assert_eq!(first.exit_code, 0, "{}", first.stderr);
    std::fs::write(&token, "session-two")?;
    let second = client(Some(&ca))?;
    assert_eq!(second.exit_code, 0, "{}", second.stderr);
    let requests = server.requests()?;
    let bearers: Vec<_> = requests
        .iter()
        .map(|request| request.headers.get("authorization").map(String::as_str))
        .collect();
    assert_eq!(
        bearers,
        [Some("Bearer session-one"), Some("Bearer session-two")]
    );

    assert_ne!(client(None)?.exit_code, 0);
    assert_ne!(client(Some(&wrong_ca))?.exit_code, 0);
    assert_eq!(server.hits("/v1/command")?, 2);

    server.json_with_headers(
        "/v1/command",
        307,
        &[(
            "Location",
            &format!("https://{}/v1/command", elsewhere.address()),
        )],
        "{}",
    )?;
    let redirect = client(Some(&ca))?;
    assert_ne!(redirect.exit_code, 0);
    assert!(
        redirect.stderr.contains("another origin"),
        "{}",
        redirect.stderr
    );
    assert!(elsewhere.requests()?.is_empty());
    assert!(
        proxy.requests()?.is_empty(),
        "the HTTPS proxy was contacted"
    );
    Ok(())
}

#[test]
fn session_identity_reloads_the_projected_token_on_retry() -> Result<()> {
    use std::sync::{Arc, Mutex};
    use support::{fake_http, tls_fixture};

    let scratch = support::scratch("session-token-retry")?;
    let ca = scratch.join("root.pem");
    std::fs::write(&ca, tls_fixture::CA)?;
    for replacement in ["session-two", "invalid token"] {
        let token = scratch.join("token");
        std::fs::write(&token, "session-one")?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let projected = token.clone();
        let server = fake_http::serve_with_tls(
            "session-token-retry",
            Some(tls_fixture::config()?.into()),
            move |request, _| {
                let mut requests = captured
                    .lock()
                    .map_err(|_| anyhow::anyhow!("the request log is poisoned"))?;
                requests.push(request.clone());
                if requests.len() == 1 {
                    let next = projected.with_extension("new");
                    std::fs::write(&next, replacement)?;
                    std::fs::rename(next, &projected)?;
                    Ok(fake_http::Response::json(503, "{}").header("Retry-After", "1"))
                } else {
                    Ok(fake_http::Response::json(200, answered()))
                }
            },
        )?;
        let result = search(&[
            ("CTX_SERVER", &format!("https://{server}")),
            (
                "CTX_SESSION_TOKEN_FILE",
                token.to_str().context("token path")?,
            ),
            ("CTX_SESSION_CA_FILE", ca.to_str().context("CA path")?),
            ("CTX_TEST_REQUEST_TIMEOUT_MS", "2000"),
            ("CTX_TEST_RETRY_BUDGET_MS", "6000"),
        ])?;
        let requests = requests
            .lock()
            .map_err(|_| anyhow::anyhow!("the request log is poisoned"))?;
        let bearers: Vec<_> = requests
            .iter()
            .map(|request| request.headers.get("authorization").map(String::as_str))
            .collect();
        if replacement == "session-two" {
            assert_eq!(result.exit_code, 0, "{}", result.stderr);
            assert_eq!(
                bearers,
                [Some("Bearer session-one"), Some("Bearer session-two")]
            );
            let [first, second] = requests.as_slice() else {
                bail!("expected two requests, got {}", requests.len());
            };
            assert_eq!(first.body, second.body);
        } else {
            assert_ne!(result.exit_code, 0);
            assert_eq!(bearers, [Some("Bearer session-one")]);
            assert!(
                result.stderr.contains("CTX_SESSION_TOKEN_FILE"),
                "{}",
                result.stderr
            );
        }
    }
    Ok(())
}

/// A stand-in `gcloud` in a directory of its own. For any arguments it writes them to `args`
/// beside itself, then prints `token`, or prints `refusal` on standard error and exits 1. The
/// second value is a `PATH` that finds it first.
fn fake_gcloud(label: &str, answer: Result<&str, &str>) -> Result<(support::ScratchDir, String)> {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = support::scratch(label)?;
    let record = "printf '%s\\n' \"$*\" > \"$(dirname \"$0\")/args\"";
    let script = match answer {
        Ok(token) => format!("#!/bin/sh\n{record}\nprintf '%s\\n' '{token}'\n"),
        Err(refusal) => format!("#!/bin/sh\n{record}\nprintf '%s\\n' '{refusal}' >&2\nexit 1\n"),
    };
    let path = dir.join("gcloud");
    std::fs::write(&path, script)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    let search = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Ok((dir, search))
}

/// With `CTX_MEMBER_TOKEN=gcloud`, a member's client sends the identity token of the account
/// gcloud is signed in as. Google names gcloud's client, not this server, as that token's
/// audience, so the client sends it only over HTTPS: to a plain-HTTP server, even on this
/// machine, it runs no gcloud and sends nothing.
#[test]
fn a_member_token_from_gcloud_goes_only_to_an_https_server() -> Result<()> {
    use support::tls_fixture;

    let server = FakeHttp::start_tls(tls_fixture::config()?)?;
    server.json("/v1/command", 200, &answered())?;
    let plain = FakeHttp::start()?;
    plain.json("/v1/command", 200, &answered())?;
    let (gcloud, search_path) = fake_gcloud("member-gcloud", Ok("gcloud-member-token"))?;
    let ca = gcloud.join("root.pem");
    std::fs::write(&ca, tls_fixture::CA)?;
    let ca = ca.to_str().context("CA path")?;
    let client = |origin: &str| {
        search(&[
            ("CTX_SERVER", origin),
            ("CTX_MEMBER_TOKEN", "gcloud"),
            ("PATH", &search_path),
            ("SSL_CERT_FILE", ca),
            ("CTX_TEST_REQUEST_TIMEOUT_MS", "5000"),
            ("CTX_TEST_RETRY_BUDGET_MS", "0"),
        ])
    };

    let signed = client(&format!("https://{}", server.address()))?;
    let asked = std::fs::read_to_string(gcloud.join("args"))?;
    std::fs::remove_file(gcloud.join("args"))?;
    let refused = client(&plain.url(""))?;

    assert_eq!(signed.exit_code, 0, "{}", signed.stderr);
    assert_eq!(signed.stdout, "answered\n");
    assert_eq!(asked, "auth print-identity-token\n");
    let bearers: Vec<_> = server
        .requests()?
        .iter()
        .map(|request| request.headers.get("authorization").cloned())
        .collect();
    assert_eq!(bearers, [Some("Bearer gcloud-member-token".to_owned())]);

    assert_ne!(refused.exit_code, 0);
    assert!(refused.stderr.contains("HTTPS"), "{}", refused.stderr);
    assert!(
        !gcloud.join("args").exists(),
        "gcloud ran for a plain-HTTP server"
    );
    assert!(
        plain.requests()?.is_empty(),
        "the plain-HTTP server was sent a request"
    );
    Ok(())
}

/// One refused member setup: its settings, the `PATH` that finds its gcloud, and what the
/// refusal says.
type GcloudCase<'a> = (&'a [(&'a str, &'a str)], &'a str, &'a str);

/// `CTX_MEMBER_TOKEN` names where a member's token comes from, so a setting that names another
/// source too, or a source other than gcloud (an empty one included), is refused before gcloud
/// runs or a request is sent. So is a server the member did not name in `CTX_SERVER`, such as
/// one saved in the user config: the token opens every service that takes gcloud's tokens. A
/// gcloud that cannot give a token ends the command with gcloud's reason and how to sign in,
/// and nothing is sent.
#[test]
fn a_member_token_from_gcloud_is_refused_when_its_source_is_unclear_or_gcloud_fails() -> Result<()>
{
    use support::tls_fixture;

    let server = FakeHttp::start_tls(tls_fixture::config()?)?;
    server.json("/v1/command", 200, &answered())?;
    let origin = format!("https://{}", server.address());
    let (working, working_path) = fake_gcloud("member-gcloud-unclear", Ok("gcloud-member-token"))?;
    let (failing, failing_path) = fake_gcloud(
        "member-gcloud-fails",
        Err("ERROR: Reauthentication failed. cannot prompt during non-interactive execution."),
    )?;
    let ca = working.join("root.pem");
    std::fs::write(&ca, tls_fixture::CA)?;
    let ca = ca.to_str().context("CA path")?;
    let desktop = working.join("desktop-client.json");
    let desktop = desktop.to_str().context("client path")?;
    let saved = working.join("config");
    std::fs::create_dir_all(saved.join("ctx"))?;
    std::fs::write(
        saved.join("ctx/config.toml"),
        format!("server = \"{origin}\"\n"),
    )?;
    let saved = saved.to_str().context("config path")?;
    let cases: [GcloudCase<'_>; 6] = [
        (
            &[
                ("CTX_MEMBER_TOKEN", "gcloud"),
                ("CTX_GOOGLE_DESKTOP_CLIENT", desktop),
            ],
            &working_path,
            "not both",
        ),
        (
            &[("CTX_MEMBER_TOKEN", "metadata")],
            &working_path,
            "takes only gcloud",
        ),
        (
            &[("CTX_MEMBER_TOKEN", "")],
            &working_path,
            "takes only gcloud",
        ),
        (
            &[
                ("CTX_MEMBER_TOKEN", "gcloud"),
                ("CTX_SERVER", ""),
                ("XDG_CONFIG_HOME", saved),
            ],
            &working_path,
            "set in CTX_SERVER",
        ),
        (
            &[
                ("CTX_MEMBER_TOKEN", "gcloud"),
                ("CTX_SERVER_AUDIENCE", &origin),
            ],
            &working_path,
            "unset one",
        ),
        (
            &[("CTX_MEMBER_TOKEN", "gcloud")],
            &failing_path,
            "Reauthentication failed",
        ),
    ];
    for (setting, search_path, reason) in cases {
        let mut environment = vec![
            ("CTX_SERVER", origin.as_str()),
            ("PATH", search_path),
            ("SSL_CERT_FILE", ca),
            ("CTX_TEST_REQUEST_TIMEOUT_MS", "5000"),
            ("CTX_TEST_RETRY_BUDGET_MS", "0"),
        ];
        environment.extend_from_slice(setting);
        let client = search(&environment)?;
        assert_ne!(client.exit_code, 0, "{setting:?}: {}", client.stderr);
        assert!(
            client.stderr.contains(reason),
            "{setting:?}: the refusal does not say {reason:?}: {}",
            client.stderr
        );
        if search_path == working_path {
            assert!(
                !working.join("args").exists(),
                "{setting:?}: gcloud ran although the setting is refused"
            );
        } else {
            assert!(
                client.stderr.contains("gcloud auth login"),
                "the refusal does not say how to sign in: {}",
                client.stderr
            );
        }
    }
    assert!(
        server.requests()?.is_empty(),
        "a refused client sent a request"
    );
    drop(failing);
    Ok(())
}

/// A token says which server it is for, and the server that receives one minted for another
/// could call that one as the caller. So a `CTX_SERVER_AUDIENCE` that names another server is
/// refused before a token is minted or a request is sent.
#[test]
fn a_token_minted_for_another_server_is_never_sent() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json("/v1/command", 200, &answered())?;
    let metadata = metadata("token-for-another-server")?;
    let origin = server.url("");

    let client = search(&[
        ("CTX_SERVER", &origin),
        ("CTX_SERVER_AUDIENCE", "https://ctx.example.run.app"),
        ("GCE_METADATA_HOST", &metadata.address().to_string()),
    ])?;

    let received = server.requests()?;
    let minted = metadata.hits(IDENTITY)?;
    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert!(
        client.stderr.contains("CTX_SERVER_AUDIENCE") && client.stderr.contains(&origin),
        "the refusal does not name the audience and the origin it must equal: {}",
        client.stderr
    );
    assert!(
        received.is_empty(),
        "the server received a request: {received:?}"
    );
    assert_eq!(minted, 0, "a token was minted for another server");
    Ok(())
}

/// Plain HTTP to a server off this machine and off the tailnet carries the caller's records
/// and token readable by anyone on the way. The client refuses it before it mints a token or
/// sends anything; the proxy stands in for the network a request to such a host would cross.
#[test]
fn plain_http_to_a_host_off_this_machine_is_refused() -> Result<()> {
    let proxy = FakeHttp::start()?;
    let metadata = metadata("token-for-plain-http")?;
    let proxy_url = proxy.url("");

    let client = search(&[
        ("CTX_SERVER", "http://ctx.example.com"),
        ("CTX_SERVER_AUDIENCE", "http://ctx.example.com"),
        ("GCE_METADATA_HOST", &metadata.address().to_string()),
        ("HTTP_PROXY", &proxy_url),
        ("http_proxy", &proxy_url),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
    ])?;

    let sent = proxy.requests()?;
    let minted = metadata.hits(IDENTITY)?;
    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert!(
        client.stderr.contains("http://ctx.example.com") && client.stderr.contains("https://"),
        "the refusal does not name the server and what it takes: {}",
        client.stderr
    );
    assert!(sent.is_empty(), "a request left the client: {sent:?}");
    assert_eq!(minted, 0, "a token was minted for a plain-HTTP server");
    Ok(())
}

/// Plain HTTP is taken only to loopback or a tailnet name, where something other than TLS
/// keeps the record and the token from being read on the way. A proxy named by `HTTP_PROXY`
/// or `ALL_PROXY` would carry both outside that, unencrypted, so plain HTTP goes to the server
/// direct (round-4 review of d5655fc, N4-6). The tailnet name here resolves nowhere, so that
/// request gets no answer, and with no budget to send it again it fails; what matters is that
/// the proxy never saw it. A send again would go through the same client, which takes no proxy.
#[test]
fn plain_http_never_goes_through_a_proxy() -> Result<()> {
    let proxy = FakeHttp::start()?;
    proxy.json(
        "http://ctx-memory.example.ts.net/v1/command",
        200,
        &answered(),
    )?;
    let proxy_url = proxy.url("");
    let server = FakeHttp::start()?;
    server.json("/v1/command", 200, &answered())?;
    let proxied = [
        ("HTTP_PROXY", proxy_url.as_str()),
        ("http_proxy", proxy_url.as_str()),
        ("ALL_PROXY", proxy_url.as_str()),
        ("all_proxy", proxy_url.as_str()),
    ];

    let tailnet = search(
        &[
            &[
                ("CTX_SERVER", "http://ctx-memory.example.ts.net"),
                NO_BUDGET,
            ][..],
            &proxied[..],
        ]
        .concat(),
    )?;
    let loopback_url = server.url("");
    let loopback = search(&[&[("CTX_SERVER", loopback_url.as_str())][..], &proxied[..]].concat())?;

    let sent = proxy.requests()?;
    assert!(
        sent.is_empty(),
        "plain HTTP went through the proxy: {:?}",
        sent.iter()
            .map(|request| request.target.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        !tailnet.stderr.contains("https://"),
        "the tailnet name was refused rather than tried: {}",
        tailnet.stderr
    );
    assert_eq!(loopback.exit_code, 0, "{}", loopback.stderr);
    assert_eq!(loopback.stdout, "answered\n");
    assert_eq!(server.requests()?.len(), 1);
    Ok(())
}

/// An answer that redirects to another origin is not followed: the request, its record and
/// its token are meant for the server named, and go nowhere else.
#[test]
fn a_redirect_to_another_origin_is_not_followed() -> Result<()> {
    let elsewhere = FakeHttp::start()?;
    elsewhere.json("/v1/command", 200, &answered())?;
    let server = FakeHttp::start()?;
    server.json_with_headers(
        "/v1/command",
        307,
        &[("Location", &elsewhere.url("/v1/command"))],
        "{}",
    )?;
    let metadata = metadata("token-for-the-redirecting-server")?;
    let origin = server.url("");

    let client = search(&[
        ("CTX_SERVER", &origin),
        ("CTX_SERVER_AUDIENCE", &origin),
        ("GCE_METADATA_HOST", &metadata.address().to_string()),
    ])?;

    let followed = elsewhere.requests()?;
    let asked = server.requests()?;
    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert!(
        client.stderr.contains("another origin"),
        "the refusal does not say where the redirect went: {}",
        client.stderr
    );
    assert!(
        followed.is_empty(),
        "the client followed the redirect to another origin: {followed:?}"
    );
    assert_eq!(asked.len(), 1, "{asked:?}");
    Ok(())
}

/// Every control character in `text` but a tab or a newline.
fn controls(text: &str) -> Vec<char> {
    text.chars()
        .filter(|character| character.is_control() && !matches!(character, '\t' | '\n'))
        .collect()
}

/// What a server prints is shown without control characters, even from a server that left
/// them in: an older server printed source text as it came.
#[test]
fn a_server_s_output_is_printed_without_control_characters() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json(
        "/v1/command",
        200,
        &json!({
            "stdout": "the vendor \u{1b}]0;owned\u{7}agreed \u{9b}2J\n",
            "stderr": "warning \u{1b}[2Jhere\n",
            "exit_code": 0
        })
        .to_string(),
    )?;

    let client = search(&[("CTX_SERVER", &server.url(""))])?;

    assert_eq!(client.exit_code, 0, "{}", client.stderr);
    assert_eq!(client.stdout, "the vendor ]0;ownedagreed 2J\n");
    assert_eq!(
        controls(&client.stderr),
        Vec::<char>::new(),
        "{:?}",
        client.stderr
    );
    Ok(())
}

/// A server's error message is its own text, and is shown without control characters.
#[test]
fn a_server_s_error_is_printed_without_control_characters() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json(
        "/v1/command",
        400,
        &json!({ "error": "no \u{1b}]0;owned\u{7}such \u{9b}2Jcommand" }).to_string(),
    )?;

    let client = search(&[("CTX_SERVER", &server.url(""))])?;

    assert_eq!(client.exit_code, 2, "{}", client.stdout);
    assert!(
        client.stderr.contains("no ]0;ownedsuch 2Jcommand"),
        "the error is missing: {:?}",
        client.stderr
    );
    assert_eq!(
        controls(&client.stderr),
        Vec::<char>::new(),
        "{:?}",
        client.stderr
    );
    Ok(())
}

/// The words of the one line a client writes on standard error each time it sends a deferred
/// write again.
const SENT_AGAIN: &str = "sending it again in";

/// What the server answers a write with while it hands its write lease over: `503`, with how
/// many seconds to wait in `Retry-After`.
fn deferral(server: &FakeHttp, route: &str, pauses: &[&str]) -> Result<()> {
    let body = json!({ "error": "the server lease is held by server@old-copy" }).to_string();
    for (n, pause) in pauses.iter().enumerate() {
        if n == 0 {
            server.json_with_headers(route, 503, &[("Retry-After", pause)], &body)?;
        } else {
            server.then_json_with_headers(route, 503, &[("Retry-After", pause)], &body)?;
        }
    }
    Ok(())
}

/// A rollout starts the new copy of the server before the old one has given the write lease
/// up, and the new copy answers a write `503` with `Retry-After` until it takes the lease.
/// The ingest cycle's write failed there and the cycle carried on with its records unwritten;
/// each write route now sends the write again after the pause the server asks for, saying so
/// once per try on standard error, and lands it.
#[test]
fn every_write_is_sent_again_after_the_pause_a_deferring_server_asks_for() -> Result<()> {
    let marker = json!({
        "marker": {
            "version": 1,
            "window": "20260102T000000Z-0000",
            "advanced_at": "2026-01-02T01:00:00Z",
            "by": "ada@example.com (s)"
        }
    })
    .to_string();
    let committed = json!({ "commit": "c0ffee" }).to_string();
    let batch = json!([{ "path": "decisions/cadence.md", "content": "a record" }]).to_string();
    let page = json!({
        "page": {
            "version": 1,
            "window": "20260102T000000Z-0000",
            "worked": 3,
            "last": { "ts": "2026-01-01T23:00:00Z", "pointer": "echo:C0EXAMPLE03/record" },
            "recorded_at": "2026-01-02T01:00:00Z",
            "by": "ada@example.com (s)"
        }
    })
    .to_string();
    let writes: [(&[&str], Option<&str>, &str, &str); 5] = [
        (
            &["record", "put", "decisions/cadence.md", "-"],
            Some("a record"),
            "/v1/records/put",
            committed.as_str(),
        ),
        (
            &["record", "put", "--batch", "-"],
            Some(batch.as_str()),
            "/v1/records/put-batch",
            committed.as_str(),
        ),
        (
            &["record", "rm", "decisions/cadence.md"],
            None,
            "/v1/records/delete",
            committed.as_str(),
        ),
        (
            &["marker", "advance", "20260102T000000Z-0000"],
            None,
            "/v1/marker/advance",
            marker.as_str(),
        ),
        (
            &[
                "marker",
                "page",
                "20260102T000000Z-0000",
                "echo:C0EXAMPLE03/record",
            ],
            None,
            "/v1/marker/page",
            page.as_str(),
        ),
    ];
    for (args, input, route, answer) in writes {
        let server = FakeHttp::start()?;
        deferral(&server, route, &["1", "1"])?;
        server.then_json(route, 200, answer)?;

        let started = Instant::now();
        let client = run_client(args, input, &[("CTX_SERVER", &server.url(""))])?;
        let took = started.elapsed();

        assert_eq!(client.exit_code, 0, "{route}: {}", client.stderr);
        assert_eq!(server.hits(route)?, 3, "{route}: {}", client.stderr);
        assert_eq!(
            client
                .stderr
                .lines()
                .filter(|line| line.contains(SENT_AGAIN))
                .count(),
            2,
            "{route}: one line per try sent again: {}",
            client.stderr
        );
        assert!(
            took >= Duration::from_secs(2),
            "{route}: the client did not wait the pauses the server asked for: {took:?}"
        );
    }
    Ok(())
}

/// A write waits at most 180 seconds in all. A pause that would take it past that is not
/// waited: the write fails at once, says why, and says nothing was written.
#[test]
fn a_deferred_write_is_given_up_once_the_next_pause_would_pass_the_bound() -> Result<()> {
    let server = FakeHttp::start()?;
    deferral(&server, "/v1/records/put", &["1", "179"])?;
    server.then_json(
        "/v1/records/put",
        200,
        &json!({ "commit": "c0ffee" }).to_string(),
    )?;

    let started = Instant::now();
    let client = run_client(
        &["record", "put", "decisions/cadence.md", "-"],
        Some("a record"),
        &[("CTX_SERVER", &server.url(""))],
    )?;
    let took = started.elapsed();

    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert_eq!(server.hits("/v1/records/put")?, 2, "{}", client.stderr);
    assert_eq!(
        client
            .stderr
            .lines()
            .filter(|line| line.contains(SENT_AGAIN))
            .count(),
        1,
        "{}",
        client.stderr
    );
    for words in ["180 s", "nothing was written", "server@old-copy"] {
        assert!(
            client.stderr.contains(words),
            "the error does not say {words:?}: {}",
            client.stderr
        );
    }
    assert!(
        took < Duration::from_secs(60),
        "the client waited a pause past its bound: {took:?}"
    );
    Ok(())
}

/// A write that is not safe to send again is sent again only when it is deferred. A `503` with
/// no `Retry-After` is the server saying it cannot tell whether the write landed, which a second
/// send of an unguarded put could write twice. A read is safe to send again whatever it is
/// answered: one deferred is sent again after the pause it was asked to wait.
#[test]
fn an_unguarded_write_is_sent_again_only_when_it_is_deferred() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json(
        "/v1/records/put",
        503,
        &json!({ "error": "the write's outcome is unknown" }).to_string(),
    )?;
    server.json_with_headers(
        "/v1/command",
        503,
        &[("Retry-After", "1")],
        &json!({ "error": "busy" }).to_string(),
    )?;
    server.then_json("/v1/command", 200, &answered())?;

    let unknown = run_client(
        &["record", "put", "decisions/cadence.md", "-"],
        Some("a record"),
        &[("CTX_SERVER", &server.url(""))],
    )?;
    let read = search(&[("CTX_SERVER", &server.url(""))])?;

    assert_ne!(unknown.exit_code, 0, "{}", unknown.stdout);
    assert_eq!(server.hits("/v1/records/put")?, 1, "{}", unknown.stderr);
    assert!(!unknown.stderr.contains(SENT_AGAIN), "{}", unknown.stderr);
    assert_eq!(read.exit_code, 0, "{}{}", read.stdout, read.stderr);
    assert_eq!(read.stdout, "answered\n", "{}", read.stderr);
    assert_eq!(server.hits("/v1/command")?, 2, "{}", read.stderr);
    assert_eq!(
        read.stderr
            .lines()
            .filter(|line| line.contains(SENT_AGAIN))
            .count(),
        1,
        "{}",
        read.stderr
    );
    Ok(())
}

/// `marker advance newest` names no window: the server resolves `newest` when it moves the
/// marker. Sent again after a pause, it could move the marker past a window the fetch completed
/// during that pause, which no session read. So a deferred `newest` is never sent again; the
/// advance fails and the caller names the window it handled.
#[test]
fn a_deferred_advance_to_newest_is_not_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    deferral(&server, "/v1/marker/advance", &["1"])?;

    let client = run_client(
        &["marker", "advance", "newest"],
        None,
        &[("CTX_SERVER", &server.url(""))],
    )?;

    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert_eq!(server.hits("/v1/marker/advance")?, 1, "{}", client.stderr);
    assert!(!client.stderr.contains(SENT_AGAIN), "{}", client.stderr);
    Ok(())
}

#[test]
fn put_json_preserves_per_record_change_evidence_and_text_keeps_the_old_shape() -> Result<()> {
    for batch in [false, true] {
        let server = FakeHttp::start()?;
        let path = "decisions/cadence.md";
        let changes = json!([{"path":path,"changed":!batch}]);
        let route = if batch {
            "/v1/records/put-batch"
        } else {
            "/v1/records/put"
        };
        server.json(
            route,
            200,
            &json!({"commit":"c0ffee","changes":changes}).to_string(),
        )?;
        let input = if batch {
            json!([{"path":path,"content":"a record"}]).to_string()
        } else {
            "a record".to_owned()
        };
        let args = if batch {
            vec!["record", "put", "--batch", "-"]
        } else {
            vec!["record", "put", path, "-"]
        };
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(&args);
        let structured = run_client(&json_args, Some(&input), &[("CTX_SERVER", &server.url(""))])?;
        assert_eq!(structured.exit_code, 0, "{}", structured.stderr);
        let value: serde_json::Value = serde_json::from_str(&structured.stdout)?;
        assert_eq!(value.pointer("/data/commit"), Some(&json!("c0ffee")));
        assert_eq!(value.pointer("/data/changes"), Some(&changes));
        let text = run_client(&args, Some(&input), &[("CTX_SERVER", &server.url(""))])?;
        assert_eq!(text.exit_code, 0, "{}", text.stderr);
        assert_eq!(text.stdout, format!("c0ffee {path}\n"));
    }
    Ok(())
}

/// The local door of a server on one person's machine, which the client reaches with no
/// identity.
const LOCAL_DOOR: [&str; 6] = [
    "--local-listen",
    "127.0.0.1:0",
    "--local-caller",
    "Ada Lovelace <ada@example.org>",
    "--pull-interval",
    "3600",
];

fn sha256(text: &str) -> String {
    use sha2::Digest as _;
    format!("{:x}", sha2::Sha256::digest(text.as_bytes()))
}

/// `ctx record put --expect-sha256` with a hash the record no longer has is refused by the
/// server as stale: the client exits 1 and says `stale_record:` and the path, in the JSON error
/// envelope and in text, and nothing is written. The hash `record show --json` gives then lands.
#[test]
fn record_put_with_a_stale_hash_exits_1_with_a_stale_record_error() -> Result<()> {
    let tree = support::fixture_clone("remote-stale")?;
    support::fetch_window(&tree)?;
    let bare = support::remote_of(&tree)?;
    let server = support::Server::start(&tree, &LOCAL_DOOR)?;
    let origin = format!("http://{}", server.local_address()?);
    let environment = [("CTX_SERVER", origin.as_str())];
    let record = support::cited_record();
    let update = record.replace("Keep the echo cadence", "Keep the echo cadence weekly");
    let wrong = sha256("a text the record never held");
    let put = |arguments: &[&str]| run_client(arguments, Some(&update), &environment);
    let outcome = (|| -> Result<_> {
        let created = run_client(
            &[
                "record",
                "put",
                "--expect-sha256",
                "absent",
                "decisions/g.md",
                "-",
            ],
            Some(&record),
            &environment,
        )?;
        let before = support::git(&bare, &["rev-parse", "main"])?;
        let json = put(&[
            "--json",
            "record",
            "put",
            "--expect-sha256",
            &wrong,
            "decisions/g.md",
            "-",
        ])?;
        let text = put(&[
            "record",
            "put",
            "--expect-sha256",
            &wrong,
            "decisions/g.md",
            "-",
        ])?;
        let after = support::git(&bare, &["rev-parse", "main"])?;
        let shown = run_client(
            &["--json", "record", "show", "decisions/g.md"],
            None,
            &environment,
        )?;
        let envelope: serde_json::Value = serde_json::from_str(shown.stdout.trim())
            .with_context(|| format!("decoding record show: {}", shown.stdout))?;
        let read = envelope
            .pointer("/data/sha256")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let fresh = put(&[
            "record",
            "put",
            "--expect-sha256",
            &read,
            "decisions/g.md",
            "-",
        ])?;
        Ok((created, before, json, text, after, read, fresh))
    })();
    drop(server);
    support::remove_fixture(&tree)?;
    let (created, before, json, text, after, read, fresh) = outcome?;

    assert_eq!(created.exit_code, 0, "{}{}", created.stdout, created.stderr);
    assert_eq!(json.exit_code, 1, "{}{}", json.stdout, json.stderr);
    let envelope: serde_json::Value = serde_json::from_str(json.stdout.trim())
        .with_context(|| format!("decoding the stale answer: {}", json.stdout))?;
    assert!(
        envelope
            .pointer("/error/message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .starts_with("stale_record: decisions/g.md"),
        "{}",
        json.stdout
    );
    assert_eq!(text.exit_code, 1, "{}{}", text.stdout, text.stderr);
    assert!(
        text.stdout.starts_with("stale_record: decisions/g.md"),
        "{}{}",
        text.stdout,
        text.stderr
    );
    assert_eq!(after, before, "a stale write moved main");
    assert_eq!(read, sha256(&record));
    assert_eq!(fresh.exit_code, 0, "{}{}", fresh.stdout, fresh.stderr);
    Ok(())
}

/// `ctx record show --json` gives the SHA-256 of the text it prints, the hash a guarded put
/// names.
#[test]
fn record_show_json_carries_the_texts_sha256() -> Result<()> {
    let tree = support::fixture_tree("remote-show-sha")?;
    let server = support::Server::start(&tree, &LOCAL_DOOR)?;
    let origin = format!("http://{}", server.local_address()?);
    let shown = run_client(
        &["--json", "record", "show", "decisions/renewal.md"],
        None,
        &[("CTX_SERVER", origin.as_str())],
    );
    drop(server);
    let held = std::fs::read_to_string(tree.join("decisions/renewal.md"));
    support::remove_fixture(&tree)?;
    let (shown, held) = (shown?, held?);

    assert_eq!(shown.exit_code, 0, "{}{}", shown.stdout, shown.stderr);
    let envelope: serde_json::Value = serde_json::from_str(shown.stdout.trim())
        .with_context(|| format!("decoding record show: {}", shown.stdout))?;
    assert_eq!(envelope.pointer("/data/text"), Some(&json!(held)));
    assert_eq!(
        envelope.pointer("/data/sha256"),
        Some(&json!(sha256(&held)))
    );
    Ok(())
}

/// A server of protocol 1 takes `expect_sha256` as a field it does not know and writes the record
/// unchecked. So a guarded put, single or batch, asks the server's protocol first and is never
/// sent to such a server: it exits 1 and says why. A put that names no hash is sent as before.
#[test]
fn a_guarded_put_to_a_protocol_1_server_is_refused_before_it_is_sent() -> Result<()> {
    let fake = FakeHttp::start()?;
    let committed = json!({ "commit": "c0ffee" }).to_string();
    fake.json_with_headers(
        "/v1/protocol",
        200,
        &[("X-Ctx-Protocol", "1")],
        &json!({ "protocol": 1 }).to_string(),
    )?;
    fake.json("/v1/records/put", 200, &committed)?;
    fake.json("/v1/records/put-batch", 200, &committed)?;

    let [single, batched] = guarded_puts(&fake, "absent")?;
    let guarded_sends = fake
        .requests()?
        .iter()
        .filter(|request| request.path.starts_with("/v1/records/"))
        .count();
    let server = fake.url("");
    let unguarded = run_client(
        &["record", "put", "decisions/g.md", "-"],
        Some("a record"),
        &[("CTX_SERVER", server.as_str())],
    )?;

    for (what, client) in [&single, &batched] {
        assert_eq!(
            client.exit_code, 1,
            "{what}: {}{}",
            client.stdout, client.stderr
        );
        assert!(
            client
                .stdout
                .contains("server too old for expect_sha256: it speaks protocol 1"),
            "{what}: {}{}",
            client.stdout,
            client.stderr
        );
    }
    assert_eq!(
        guarded_sends, 0,
        "a guarded put reached a protocol 1 server"
    );
    assert_eq!(
        unguarded.exit_code, 0,
        "{}{}",
        unguarded.stdout, unguarded.stderr
    );
    assert_eq!(fake.hits("/v1/records/put")?, 1);
    Ok(())
}

/// Runs one guarded put and one guarded batch against `fake`, each naming `expect` for
/// `decisions/g.md`: the single put with `--json`, the batch as text. A protocol ask answered
/// `503` naming no version fails at once: these runs leave no budget to ask again.
fn guarded_puts(fake: &FakeHttp, expect: &str) -> Result<[(&'static str, Local); 2]> {
    let server = fake.url("");
    let environment = [("CTX_SERVER", server.as_str()), NO_BUDGET];
    let batch =
        json!([{ "path": "decisions/g.md", "content": "a record", "expect_sha256": expect }])
            .to_string();
    let single = run_client(
        &[
            "--json",
            "record",
            "put",
            "--expect-sha256",
            expect,
            "decisions/g.md",
            "-",
        ],
        Some("a record"),
        &environment,
    )?;
    let batched = run_client(
        &["record", "put", "--batch", "-"],
        Some(&batch),
        &environment,
    )?;
    Ok([("a single put", single), ("a batch", batched)])
}

/// A guarded put is sent only once the server has said it speaks protocol 2 or later. A server
/// whose protocol cannot be read may be one that writes the record unchecked, so the put fails
/// and is not sent: an answer that names no version, and a version that is no number. A
/// server older than the version header, protocol 0, is too old, as protocol 1 is.
#[test]
fn a_guarded_put_is_not_sent_unless_the_server_says_it_checks_the_hash() -> Result<()> {
    let committed = json!({ "commit": "c0ffee" }).to_string();
    let unavailable = FakeHttp::start()?;
    unavailable.json("/v1/protocol", 503, "{}")?;
    let malformed = FakeHttp::start()?;
    malformed.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "two")], "{}")?;
    // No answer for `/v1/protocol` is a `404` that names no version, as from a server older
    // than that route; `/healthz` then names none either.
    let oldest = FakeHttp::start()?;
    oldest.json("/healthz", 200, "{}")?;
    for (fake, exit_code, says) in [
        (&unavailable, 2, "naming no protocol version"),
        (&malformed, 2, "is not a protocol version"),
        (
            &oldest,
            1,
            "server too old for expect_sha256: it speaks protocol 0",
        ),
    ] {
        fake.json("/v1/records/put", 200, &committed)?;
        fake.json("/v1/records/put-batch", 200, &committed)?;
        for (what, client) in guarded_puts(fake, "absent")? {
            assert_eq!(
                client.exit_code, exit_code,
                "{what}, {says}: {}{}",
                client.stdout, client.stderr
            );
            assert!(
                format!("{}{}", client.stdout, client.stderr).contains(says),
                "{what}, {says}: {}{}",
                client.stdout,
                client.stderr
            );
        }
        let sent: Vec<String> = fake
            .requests()?
            .into_iter()
            .map(|request| request.path)
            .filter(|path| path.starts_with("/v1/records/"))
            .collect();
        assert!(sent.is_empty(), "{says}: a guarded put was sent: {sent:?}");
    }
    Ok(())
}

/// An `expect_sha256` that is neither a sha256 nor `absent` is refused before anything is sent,
/// as the server would refuse it: exit 2, and a batch's error names the record and not the
/// value, which may be anything at all.
#[test]
fn a_put_that_names_no_hash_form_is_refused_before_anything_is_sent() -> Result<()> {
    let fake = FakeHttp::start()?;
    let committed = json!({ "commit": "c0ffee" }).to_string();
    fake.json_with_headers(
        "/v1/protocol",
        200,
        &[("X-Ctx-Protocol", "2")],
        &json!({ "protocol": 2 }).to_string(),
    )?;
    fake.json("/v1/records/put", 200, &committed)?;
    fake.json("/v1/records/put-batch", 200, &committed)?;
    let value = "NOT-A-HASH";

    let [single, batched] = guarded_puts(&fake, value)?;
    let asked = fake.requests()?.len();

    for (what, client) in [&single, &batched] {
        assert_eq!(
            client.exit_code, 2,
            "{what}: {}{}",
            client.stdout, client.stderr
        );
        assert!(
            format!("{}{}", client.stdout, client.stderr)
                .contains("neither 64 lowercase hexadecimal digits nor `absent`"),
            "{what}: {}{}",
            client.stdout,
            client.stderr
        );
    }
    let (_, batched) = batched;
    assert!(
        batched
            .stderr
            .contains("the expect_sha256 of decisions/g.md in the batch")
            && !batched.stderr.contains(value),
        "{}{}",
        batched.stdout,
        batched.stderr
    );
    assert_eq!(asked, 0, "a put whose hash has no form reached the server");
    Ok(())
}

/// A client that refuses its arguments exits without reading the input it was handed, so the
/// test's write of that input meets a closed pipe once the client has gone; what the test checks
/// is the client's answer. An input larger than a pipe holds makes the write meet the closed pipe
/// every time, rather than only when the client wins the race.
#[test]
fn a_client_that_refuses_before_reading_its_input_is_still_answered() -> Result<()> {
    let fake = FakeHttp::start()?;
    let server = fake.url("");
    let input = "a record ".repeat(1 << 17);
    let client = run_client(
        &[
            "--json",
            "record",
            "put",
            "--expect-sha256",
            "NOT-A-HASH",
            "decisions/g.md",
            "-",
        ],
        Some(&input),
        &[("CTX_SERVER", server.as_str())],
    )?;
    assert_eq!(client.exit_code, 2, "{}{}", client.stdout, client.stderr);
    assert_eq!(fake.requests()?.len(), 0);
    Ok(())
}

/// A batch is guarded when any record of it names a hash, the first or a later one: to a
/// protocol 1 server, which would write it unchecked, a batch whose second record alone names
/// one is not sent, and `ctx` exits 1. A batch that names no hash is sent as before.
#[test]
fn a_batch_guarded_by_a_later_record_is_not_sent_to_a_protocol_1_server() -> Result<()> {
    let fake = FakeHttp::start()?;
    fake.json_with_headers(
        "/v1/protocol",
        200,
        &[("X-Ctx-Protocol", "1")],
        &json!({ "protocol": 1 }).to_string(),
    )?;
    fake.json(
        "/v1/records/put-batch",
        200,
        &json!({ "commit": "c0ffee" }).to_string(),
    )?;
    let server = fake.url("");
    let environment = [("CTX_SERVER", server.as_str())];
    let mixed = json!([
        { "path": "decisions/a.md", "content": "a record" },
        { "path": "decisions/b.md", "content": "a record", "expect_sha256": "absent" },
    ])
    .to_string();
    let plain = json!([
        { "path": "decisions/a.md", "content": "a record" },
        { "path": "decisions/b.md", "content": "a record" },
    ])
    .to_string();

    let guarded = run_client(
        &["record", "put", "--batch", "-"],
        Some(&mixed),
        &environment,
    )?;
    let sent_guarded = fake.hits("/v1/records/put-batch")?;
    let unguarded = run_client(
        &["record", "put", "--batch", "-"],
        Some(&plain),
        &environment,
    )?;

    assert_eq!(guarded.exit_code, 1, "{}{}", guarded.stdout, guarded.stderr);
    assert!(
        guarded
            .stdout
            .contains("server too old for expect_sha256: it speaks protocol 1"),
        "{}{}",
        guarded.stdout,
        guarded.stderr
    );
    assert_eq!(
        sent_guarded, 0,
        "the guarded batch reached a protocol 1 server"
    );
    assert_eq!(
        unguarded.exit_code, 0,
        "{}{}",
        unguarded.stdout, unguarded.stderr
    );
    assert_eq!(fake.hits("/v1/records/put-batch")?, 1);
    Ok(())
}

/// `ctx record put --batch` against a server of this release: a batch whose hashes are the ones
/// `record show` gives lands; one stale hash refuses the whole batch, exit 1 in text and in
/// JSON, the JSON error starting `stale_record:`, and neither record changes.
#[test]
fn record_put_batch_lands_with_fresh_hashes_and_is_refused_whole_with_one_stale() -> Result<()> {
    let tree = support::fixture_clone("remote-batch-guard")?;
    support::fetch_window(&tree)?;
    let bare = support::remote_of(&tree)?;
    let server = support::Server::start(&tree, &LOCAL_DOOR)?;
    let origin = format!("http://{}", server.local_address()?);
    let environment = [("CTX_SERVER", origin.as_str())];
    let titled = |title: &str| support::cited_record().replace("Keep the echo cadence", title);
    let (a, b) = (titled("Record A"), titled("Record B"));
    let (new_a, new_b) = (titled("Record A, updated"), titled("Record B, updated"));
    let batch = |records: &[(&str, &str, &str)]| {
        let records: Vec<serde_json::Value> = records
            .iter()
            .map(|(path, content, expect)| {
                json!({ "path": path, "content": content, "expect_sha256": expect })
            })
            .collect();
        serde_json::Value::Array(records).to_string()
    };
    let put = |arguments: &[&str], stdin: &str| run_client(arguments, Some(stdin), &environment);
    let outcome = (|| -> Result<_> {
        let created = put(
            &["record", "put", "--batch", "-"],
            &batch(&[
                ("decisions/a.md", &a, "absent"),
                ("decisions/b.md", &b, "absent"),
            ]),
        )?;
        let fresh = put(
            &["record", "put", "--batch", "-"],
            &batch(&[
                ("decisions/a.md", &new_a, &sha256(&a)),
                ("decisions/b.md", &new_b, &sha256(&b)),
            ]),
        )?;
        let before = support::git(&bare, &["rev-parse", "main"])?;
        let stale = batch(&[
            (
                "decisions/a.md",
                &titled("Record A, again"),
                &sha256(&new_a),
            ),
            ("decisions/b.md", &titled("Record B, again"), &sha256(&b)),
        ]);
        let text = put(&["record", "put", "--batch", "-"], &stale)?;
        let json = put(&["--json", "record", "put", "--batch", "-"], &stale)?;
        let after = support::git(&bare, &["rev-parse", "main"])?;
        let held = (
            support::git(&bare, &["show", "main:decisions/a.md"])?,
            support::git(&bare, &["show", "main:decisions/b.md"])?,
        );
        Ok((created, fresh, before, text, json, after, held))
    })();
    drop(server);
    support::remove_fixture(&tree)?;
    let (created, fresh, before, text, json, after, (held_a, held_b)) = outcome?;

    assert_eq!(created.exit_code, 0, "{}{}", created.stdout, created.stderr);
    assert_eq!(fresh.exit_code, 0, "{}{}", fresh.stdout, fresh.stderr);
    assert_eq!(text.exit_code, 1, "{}{}", text.stdout, text.stderr);
    assert!(
        text.stdout.starts_with("stale_record: decisions/b.md"),
        "{}{}",
        text.stdout,
        text.stderr
    );
    assert_eq!(json.exit_code, 1, "{}{}", json.stdout, json.stderr);
    let envelope: serde_json::Value = serde_json::from_str(json.stdout.trim())
        .with_context(|| format!("decoding the stale answer: {}", json.stdout))?;
    assert!(
        envelope
            .pointer("/error/message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .starts_with("stale_record:"),
        "{}",
        json.stdout
    );
    assert_eq!(after, before, "a stale batch moved main");
    assert_eq!((held_a + "\n", held_b + "\n"), (new_a, new_b));
    Ok(())
}
#[test]
fn record_put_of_a_new_record_alone_exits_1_naming_the_orphan_and_the_batch_lands() -> Result<()> {
    let tree = support::fixture_clone("remote-orphan")?;
    support::fetch_window(&tree)?;
    let server = support::Server::start(&tree, &LOCAL_DOOR)?;
    let origin = format!("http://{}", server.local_address()?);
    let environment = [("CTX_SERVER", origin.as_str())];
    let record = support::cited_record();
    let args = [
        "record",
        "put",
        "--expect-sha256",
        "absent",
        "decisions/lonely.md",
        "-",
    ];
    let text = run_client(&args, Some(&record), &environment)?;
    let json = run_client(
        &[
            "--json",
            "record",
            "put",
            "--expect-sha256",
            "absent",
            "decisions/lonely.md",
            "-",
        ],
        Some(&record),
        &environment,
    )?;
    let shown = run_client(
        &["--json", "record", "show", "index.md"],
        None,
        &environment,
    )?;
    let envelope: serde_json::Value = serde_json::from_str(&shown.stdout)?;
    let original = envelope
        .pointer("/data/text")
        .and_then(serde_json::Value::as_str)
        .context("index text")?;
    let hash = envelope
        .pointer("/data/sha256")
        .and_then(serde_json::Value::as_str)
        .context("index hash")?;
    let page = format!("{original}\n- [[decisions/lonely.md]]\n");
    let body = json!([{ "path": "decisions/lonely.md", "content": record, "expect_sha256": "absent" }, { "path": "index.md", "content": page, "expect_sha256": hash }]).to_string();
    let landed = run_client(
        &["record", "put", "--batch", "-"],
        Some(&body),
        &environment,
    )?;
    drop(server);
    support::remove_fixture(&tree)?;
    assert_eq!(text.exit_code, 1, "{}{}", text.stdout, text.stderr);
    assert!(
        text.stdout.starts_with("refused decisions/lonely.md"),
        "{}",
        text.stdout
    );
    assert!(
        text.stdout.lines().any(|line| line
            .starts_with("  orphan — no page links to decisions/lonely.md once this write is in")),
        "{}",
        text.stdout
    );
    assert_eq!(json.exit_code, 1, "{}{}", json.stdout, json.stderr);
    let refusal: serde_json::Value = serde_json::from_str(&json.stdout)?;
    assert_eq!(
        refusal.pointer("/data/findings/0/kind"),
        Some(&json!("orphan"))
    );
    assert_eq!(
        refusal.pointer("/data/findings/0/path"),
        Some(&json!("decisions/lonely.md"))
    );
    assert_eq!(landed.exit_code, 0, "{}{}", landed.stdout, landed.stderr);
    let lines: Vec<_> = landed.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", landed.stdout);
    let first = lines
        .first()
        .context("first committed path")?
        .split_once(' ')
        .context("commit and path")?;
    let second = lines
        .get(1)
        .context("second committed path")?
        .split_once(' ')
        .context("commit and path")?;
    assert_eq!(first.0, second.0);
    assert_eq!(first.1, "decisions/lonely.md");
    assert_eq!(second.1, "index.md");
    Ok(())
}

/// The test-only setting that shortens the client's request timeout, in milliseconds, so a
/// timeout takes a second here and not the 120 a client waits.
const SHORT_TIMEOUT: (&str, &str) = ("CTX_TEST_REQUEST_TIMEOUT_MS", "1000");

/// How long a stand-in holds a request before it answers: longer than [`SHORT_TIMEOUT`], so the
/// client gives up on it first.
const HELD: Duration = Duration::from_secs(4);

/// The words of the line a client writes on standard error each time it sends a request that is
/// safe to send again after no answer — a timeout, a connection error — or a gateway's `502`,
/// `503` or `504`.
const SENT_AGAIN_AFTER: &str = "sending the same request again";

/// The test-only setting that shortens the pause before the client first sends a request again,
/// 5 s in a release build, in milliseconds. The pause doubles at each send, to at most twelve
/// times itself, as 5 s doubles to 60 s.
const QUICK_PAUSE: (&str, &str) = ("CTX_TEST_RETRY_PAUSE_MS", "100");

/// The test-only setting that shortens the time within which the client sends a request again,
/// 15 minutes in a release build, to 3 s.
const SHORT_BUDGET: (&str, &str) = ("CTX_TEST_RETRY_BUDGET_MS", "3000");

/// What a client's error says when it stops sending a request again because the next send
/// would pass [`SHORT_BUDGET`]. A line that says a request is sent again names the budget too
/// (`of the 3 s budget spent`), so this is only in the error.
const PAST_THE_BUDGET: &str = "past the 3 s budget";

/// The error a client failed with: the last line it wrote on standard error, after every line
/// that said a request was sent again.
fn final_error(stderr: &str) -> &str {
    stderr.lines().next_back().unwrap_or_default()
}

/// The test-only setting that leaves the client no time to send a request again, for a test
/// whose checks hold on the first answer: a request that would be sent again fails at once, as
/// it does once a longer budget is spent.
const NO_BUDGET: (&str, &str) = ("CTX_TEST_RETRY_BUDGET_MS", "0");

/// What Cloud Run's front end answers, in text, to a request that outlived its timeout there.
const GATEWAY_TIMEOUT: &str = "upstream request timeout";

/// The bodies of the requests `server` got at `route`, oldest first.
fn bodies_at(server: &FakeHttp, route: &str) -> Result<Vec<String>> {
    Ok(server
        .requests()?
        .into_iter()
        .filter(|request| request.path == route)
        .map(|request| request.body)
        .collect())
}

/// What Cloud Run's front end answers when it has no instance free to take a request: `429`, and
/// a `500` in HTML. The server answers every `500` of its own in JSON.
const NO_INSTANCE: [(u16, &str); 2] = [
    (429, "Rate exceeded."),
    (
        500,
        "<html><body>The request failed because no instance was available.</body></html>",
    ),
];

/// Every request that is safe to send again — a read, a put, batch or change whose every record
/// names its hash, and an advance to a window named by its id — is sent again after a
/// gateway's `502`, a `503` with `Retry-After` or without it, a `504`, and Cloud Run's `429` and
/// HTML `500` ([`NO_INSTANCE`]), the same request each time. The client then reports the
/// server's answer as it reports one the server gave at once.
#[test]
fn every_request_safe_to_send_again_is_sent_again_after_a_gateway_answer() -> Result<()> {
    let committed = json!({ "commit": "c0ffee" }).to_string();
    let batch = json!([
        { "path": "decisions/cadence.md", "content": "a record", "expect_sha256": "absent" },
    ])
    .to_string();
    let page = support::scratch("remote-gateway-change")?;
    let file = page.join("p.md");
    std::fs::write(&file, "---\ntype: index\n---\n# Page\n")?;
    let file_text = file.to_str().context("a UTF-8 path")?.to_owned();
    let (hash, page_hash) = (sha256("the record"), sha256("the page as it was read"));
    let change: Vec<&str> = vec![
        "record",
        "rm",
        "decisions/gone.md",
        "--expect-sha256",
        &hash,
        "--put",
        "projects/p.md",
        &file_text,
        &page_hash,
    ];
    let marker = advanced_marker();
    let read = answered();
    let requests: [(&[&str], Option<&str>, &str, &str); 5] = [
        (&["search", "quarterly"], None, "/v1/command", &read),
        (
            &[
                "record",
                "put",
                "decisions/cadence.md",
                "-",
                "--expect-sha256",
                "absent",
            ],
            Some("a record"),
            "/v1/records/put",
            &committed,
        ),
        (
            &["record", "put", "--batch", "-"],
            Some(&batch),
            "/v1/records/put-batch",
            &committed,
        ),
        (change.as_slice(), None, "/v1/records/change", &committed),
        (
            &["marker", "advance", "20260102T000000Z-0000"],
            None,
            "/v1/marker/advance",
            &marker,
        ),
    ];
    let outcome = requests
        .into_iter()
        .try_for_each(|(args, input, route, answer)| {
            sent_again_through_gateways(args, input, route, answer)
        });
    support::remove_scratch(&page)?;
    outcome
}

/// Runs `args`, with `input` on standard input, once against a server whose `route` answers
/// `answer` at once, and once against one whose `route` first gives every gateway's answer
/// [`every_request_safe_to_send_again_is_sent_again_after_a_gateway_answer`] names, then `answer`.
/// The second run must send the same request again after each of them, write one line each
/// time, and report what the first run reported.
fn sent_again_through_gateways(
    args: &[&str],
    input: Option<&str>,
    route: &str,
    answer: &str,
) -> Result<()> {
    let direct = FakeHttp::start()?;
    direct.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    direct.json(route, 200, answer)?;
    let at_once = run_client(args, input, &[("CTX_SERVER", &direct.url(""))])?;
    ensure!(
        at_once.exit_code == 0 && !at_once.stdout.is_empty(),
        "control: {route} answered at once: {}{}",
        at_once.stdout,
        at_once.stderr
    );

    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    server.json(route, 502, "<html><body>502 Bad Gateway</body></html>")?;
    server.then_json(
        route,
        503,
        &json!({ "error": "no copy is ready" }).to_string(),
    )?;
    server.then_json_with_headers(
        route,
        503,
        &[("Retry-After", "1")],
        &json!({ "error": "the server lease is held by server@old-copy" }).to_string(),
    )?;
    server.then_json(route, 504, GATEWAY_TIMEOUT)?;
    for (status, body) in NO_INSTANCE {
        server.then_json(route, status, body)?;
    }
    server.then_json(route, 200, answer)?;

    let client = run_client(args, input, &[("CTX_SERVER", &server.url("")), QUICK_PAUSE])?;

    ensure!(
        client.exit_code == 0,
        "{route}: {}{}",
        client.stdout,
        client.stderr
    );
    let sends = 5 + NO_INSTANCE.len();
    ensure!(
        server.hits(route)? == sends,
        "{route}: {} sends: {}",
        server.hits(route)?,
        client.stderr
    );
    let resent = client
        .stderr
        .lines()
        .filter(|line| line.contains(SENT_AGAIN_AFTER) || line.contains(SENT_AGAIN))
        .count();
    ensure!(
        resent == sends - 1,
        "{route}: {resent} lines say it was sent again: {}",
        client.stderr
    );
    ensure!(
        client.stdout == at_once.stdout,
        "{route}: the client reported {:?}, not what it reports for the same answer given at \
         once, {:?}",
        client.stdout,
        at_once.stdout
    );
    let bodies = bodies_at(&server, route)?;
    ensure!(
        bodies.iter().all(|body| Some(body) == bodies.first()),
        "{route}: a send was not the same request: {bodies:?}"
    );
    Ok(())
}

/// A request that is not safe to send again, as a test runs it: its arguments, its standard
/// input, its route, and each read its error names, in backticks.
type UnsafeRequest<'a> = (&'a [&'a str], Option<&'a str>, &'a str, &'a [&'a str]);

/// A request that is not safe to send again — a put or batch with a record that names no hash,
/// a delete, a page record, and `marker advance newest` — fails at once on a gateway's `502`, a
/// `503` with no `Retry-After`, a `504`, and Cloud Run's `429` and HTML `500`, as on no answer:
/// the server may have run it, and a second send could replace a later write, record a page twice
/// or move the marker past a window no session read. Its error says so, as after no answer: the
/// write may still be applied, and the read that shows whether it was comes before writing again.
#[test]
fn a_request_not_safe_to_send_again_fails_at_once_on_a_gateway_answer() -> Result<()> {
    let batch = json!([
        { "path": "decisions/guarded.md", "content": "guarded", "expect_sha256": "absent" },
        { "path": "decisions/cadence.md", "content": "a record" },
    ])
    .to_string();
    let cadence = "`ctx record show decisions/cadence.md`";
    let requests: [UnsafeRequest<'_>; 5] = [
        (
            &["record", "put", "decisions/cadence.md", "-"],
            Some("a record"),
            "/v1/records/put",
            &[cadence],
        ),
        (
            &["record", "put", "--batch", "-"],
            Some(&batch),
            "/v1/records/put-batch",
            &["`ctx record show decisions/guarded.md`", cadence],
        ),
        (
            &["record", "rm", "decisions/cadence.md"],
            None,
            "/v1/records/delete",
            &[cadence],
        ),
        (
            &[
                "marker",
                "page",
                "20260102T000000Z-0000",
                "echo:C0EXAMPLE01/record",
            ],
            None,
            "/v1/marker/page",
            &["`ctx marker show`"],
        ),
        (
            &["marker", "advance", "newest"],
            None,
            "/v1/marker/advance",
            &["`ctx marker show`"],
        ),
    ];
    let gateways: [(u16, &str); 5] = [
        (502, "<html><body>502 Bad Gateway</body></html>"),
        (503, r#"{"error": "no copy is ready"}"#),
        (504, GATEWAY_TIMEOUT),
        NO_INSTANCE[0],
        NO_INSTANCE[1],
    ];
    for (args, input, route, reads) in requests {
        for (status, body) in gateways {
            let server = FakeHttp::start()?;
            server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
            server.json(route, status, body)?;
            server.then_json(route, 200, &json!({ "commit": "c0ffee" }).to_string())?;

            let client = run_client(args, input, &[("CTX_SERVER", &server.url("")), QUICK_PAUSE])?;

            let what = format!("{route} answered {status}");
            assert_ne!(
                client.exit_code, 0,
                "{what}: {}{}",
                client.stdout, client.stderr
            );
            assert_eq!(server.hits(route)?, 1, "{what}: {}", client.stderr);
            assert!(
                !client.stderr.contains(SENT_AGAIN_AFTER),
                "{what}: {}",
                client.stderr
            );
            let error = final_error(&client.stderr);
            let words = [
                status.to_string(),
                "so this write may still be applied".to_owned(),
            ];
            for word in words
                .iter()
                .map(String::as_str)
                .chain(reads.iter().copied())
            {
                assert!(
                    error.contains(word),
                    "{what}: the error does not say {word:?}: {}",
                    client.stderr
                );
            }
        }
    }
    Ok(())
}

/// The server answers every `500` of its own in JSON, for a request it could not carry out, and
/// a request safe to send again ends on it: sent once, with the server's reason in its error.
#[test]
fn a_server_error_in_json_ends_a_request_safe_to_send_again() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let route = "/v1/records/put";
    server.json(
        route,
        500,
        &json!({ "error": "the write could not be committed" }).to_string(),
    )?;
    server.then_json(route, 200, &json!({ "commit": "c0ffee" }).to_string())?;

    let client = run_client(
        &[
            "record",
            "put",
            "decisions/cadence.md",
            "-",
            "--expect-sha256",
            "absent",
        ],
        Some("a record"),
        &[("CTX_SERVER", &server.url("")), QUICK_PAUSE],
    )?;

    assert_ne!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(server.hits(route)?, 1, "{}", client.stderr);
    assert!(
        !client.stderr.contains(SENT_AGAIN_AFTER),
        "{}",
        client.stderr
    );
    assert!(
        final_error(&client.stderr).contains("the write could not be committed"),
        "{}",
        client.stderr
    );
    Ok(())
}

/// A guarded put whose server stays unavailable is sent again only while the next send would
/// start inside the client's budget, and then fails, naming the budget and the last answer.
#[test]
fn a_guarded_put_whose_server_stays_unavailable_fails_once_its_budget_is_spent() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let route = "/v1/records/put";
    server.json(
        route,
        503,
        &json!({ "error": "no copy is ready" }).to_string(),
    )?;

    let started = Instant::now();
    let client = run_client(
        &[
            "record",
            "put",
            "decisions/cadence.md",
            "-",
            "--expect-sha256",
            "absent",
        ],
        Some("a record"),
        &[("CTX_SERVER", &server.url("")), QUICK_PAUSE, SHORT_BUDGET],
    )?;
    let took = started.elapsed();

    assert_ne!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    let sends = server.hits(route)?;
    assert!(sends >= 3, "sent {sends} times: {}", client.stderr);
    assert_eq!(
        client
            .stderr
            .lines()
            .filter(|line| line.contains(SENT_AGAIN_AFTER))
            .count(),
        sends - 1,
        "{}",
        client.stderr
    );
    for words in [PAST_THE_BUDGET, "503", "no copy is ready"] {
        assert!(
            final_error(&client.stderr).contains(words),
            "the error does not say {words:?}: {}",
            client.stderr
        );
    }
    assert!(
        took < Duration::from_secs(15),
        "the client went on past its budget: {took:?}"
    );
    Ok(())
}

/// A gateway in front of a real server at `server`, as Cloud Run's front end is: it hands each
/// request on and the server's answer back, except that it answers the first request for `lost`
/// `504` once the server has answered it, as Cloud Run answers a request that outlived its
/// timeout there while the server went on to finish it. `after_lost` runs between the server's
/// answer to that request and the `504`. Returns its address and how many requests for `lost` it
/// has handed on.
fn losing_gateway(
    server: std::net::SocketAddr,
    lost: &'static str,
    after_lost: Box<dyn Fn() -> Result<()> + Send + Sync>,
) -> Result<(std::net::SocketAddr, std::sync::Arc<AtomicUsize>)> {
    use support::fake_http::{serve, Recorded, Response};
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()?;
    let sent = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&sent);
    let address = serve(
        "the gateway",
        move |request: &Recorded, body: &[u8]| -> Result<Response> {
            let method = reqwest::Method::from_bytes(request.method.as_bytes())?;
            let mut handed = http
                .request(method, format!("http://{server}{}", request.target))
                .body(body.to_vec());
            for (name, value) in &request.headers {
                if !matches!(
                    name.as_str(),
                    "host" | "content-length" | "connection" | "transfer-encoding"
                ) {
                    handed = handed.header(name.as_str(), value.as_str());
                }
            }
            let answer = handed.send()?;
            let status = answer.status().as_u16();
            let headers = answer
                .headers()
                .iter()
                .filter(|(name, _)| {
                    !matches!(
                        name.as_str(),
                        "content-length" | "connection" | "transfer-encoding"
                    )
                })
                .filter_map(|(name, value)| {
                    Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
                })
                .collect();
            let body = answer.bytes()?.to_vec();
            if request.path == lost && counted.fetch_add(1, Ordering::SeqCst) == 0 {
                after_lost()?;
                return Ok(Response {
                    status: 504,
                    headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
                    body: GATEWAY_TIMEOUT.as_bytes().to_vec(),
                });
            }
            Ok(Response {
                status,
                headers,
                body,
            })
        },
    )?;
    Ok((address, sent))
}

/// A guarded put whose commit landed while a gateway lost its answer is sent again, and the
/// server answers the second send as written: the commit that holds the record, the record
/// marked `sent-again`, and no second commit.
#[test]
fn a_guarded_put_sent_again_after_its_commit_landed_makes_no_second_commit() -> Result<()> {
    let tree = support::fixture_clone("remote-gateway-again")?;
    support::fetch_window(&tree)?;
    let bare = support::remote_of(&tree)?;
    let server = support::Server::start(&tree, &LOCAL_DOOR)?;
    let record = support::cited_record();
    let route = "/v1/records/put";
    let outcome = (|| -> Result<_> {
        let (gateway, sent) = losing_gateway(server.local_address()?, route, Box::new(|| Ok(())))?;
        let origin = format!("http://{gateway}");
        let before: usize = support::git(&bare, &["rev-list", "--count", "main"])?.parse()?;
        let client = run_client(
            &[
                "--json",
                "record",
                "put",
                "--expect-sha256",
                "absent",
                "decisions/g.md",
                "-",
            ],
            Some(&record),
            &[("CTX_SERVER", origin.as_str()), QUICK_PAUSE],
        )?;
        let after: usize = support::git(&bare, &["rev-list", "--count", "main"])?.parse()?;
        let head = support::git(&bare, &["rev-parse", "main"])?;
        let touched = support::git(
            &bare,
            &["log", "--format=%H", "main", "--", "decisions/g.md"],
        )?;
        Ok((
            client,
            sent.load(Ordering::SeqCst),
            before,
            after,
            head,
            touched,
        ))
    })();
    drop(server);
    support::remove_fixture(&tree)?;
    let (client, sends, before, after, head, touched) = outcome?;

    assert_eq!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(sends, 2, "{}", client.stderr);
    assert_eq!(after, before + 1, "not one commit: {}", client.stderr);
    assert_eq!(touched.lines().count(), 1, "{touched}");
    let answer: serde_json::Value = serde_json::from_str(client.stdout.trim())
        .with_context(|| format!("decoding the put's answer: {}", client.stdout))?;
    assert_eq!(answer.pointer("/data/commit"), Some(&json!(head)));
    assert_eq!(
        answer.pointer("/data/changes"),
        Some(&json!([{ "path": "decisions/g.md", "changed": true, "kept": ["sent-again"] }])),
        "{}",
        client.stdout
    );
    Ok(())
}

/// A guarded put whose commit landed while a gateway lost its answer, and whose record another
/// writer changed before the client sent it again, is refused as stale on that second send. The
/// refusal alone reads as if this write had changed nothing; so it also says that an earlier send
/// of this write may be the change, after the `stale_record:` a session's tool reads.
#[test]
fn a_stale_refusal_after_a_resend_says_the_earlier_send_may_have_landed() -> Result<()> {
    let tree = support::fixture_clone("remote-gateway-stale")?;
    support::fetch_window(&tree)?;
    let server = support::Server::start(&tree, &LOCAL_DOOR)?;
    let record = support::cited_record();
    let route = "/v1/records/put";
    let outcome = (|| -> Result<_> {
        let direct = format!("http://{}", server.local_address()?);
        let later = format!("{record}\nA line another writer added.\n");
        let changed = Box::new(move || -> Result<()> {
            let put = run_client(
                &["record", "put", "decisions/g.md", "-"],
                Some(&later),
                &[("CTX_SERVER", direct.as_str())],
            )?;
            ensure!(
                put.exit_code == 0,
                "the other writer's put failed: {}{}",
                put.stdout,
                put.stderr
            );
            Ok(())
        });
        let (gateway, sent) = losing_gateway(server.local_address()?, route, changed)?;
        let origin = format!("http://{gateway}");
        let client = run_client(
            &[
                "--json",
                "record",
                "put",
                "--expect-sha256",
                "absent",
                "decisions/g.md",
                "-",
            ],
            Some(&record),
            &[("CTX_SERVER", origin.as_str()), QUICK_PAUSE],
        )?;
        Ok((client, sent.load(Ordering::SeqCst)))
    })();
    drop(server);
    support::remove_fixture(&tree)?;
    let (client, sends) = outcome?;

    assert_ne!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(sends, 2, "{}", client.stderr);
    let first = client.stdout.lines().next().unwrap_or_default();
    let answer: serde_json::Value = serde_json::from_str(first)
        .with_context(|| format!("decoding the put's answer: {}", client.stdout))?;
    let message = answer
        .pointer("/error/message")
        .and_then(serde_json::Value::as_str)
        .with_context(|| format!("the answer carries no error message: {first}"))?;
    assert!(message.starts_with("stale_record: "), "{message}");
    assert!(
        message.contains(
            "an earlier send of this write got no answer or a gateway's answer and may be the \
             write that changed it"
        ),
        "{message}"
    );
    Ok(())
}

/// A guarded put that times out is sent again: the hash prevents a second send from replacing
/// text another writer committed after the first send.
#[test]
fn a_put_that_times_out_is_sent_again_and_answered_as_written() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let committed = json!({ "commit": "c0ffee" }).to_string();
    server.held_json("/v1/records/put", HELD, 200, &committed)?;
    server.then_json("/v1/records/put", 200, &committed)?;

    let client = run_client(
        &[
            "record",
            "put",
            "decisions/cadence.md",
            "-",
            "--expect-sha256",
            "absent",
        ],
        Some("a record"),
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT, QUICK_PAUSE],
    )?;

    assert_eq!(client.exit_code, 0, "{}", client.stderr);
    assert_eq!(server.hits("/v1/records/put")?, 2, "{}", client.stderr);
    assert_eq!(client.stdout, "c0ffee decisions/cadence.md\n");
    // The line names reqwest's own cause, not only the request it failed.
    assert_eq!(
        client
            .stderr
            .lines()
            .filter(|line| line.contains(SENT_AGAIN_AFTER) && line.contains("operation timed out"))
            .count(),
        1,
        "{}",
        client.stderr
    );
    let sent: Vec<(String, String)> = server
        .requests()?
        .into_iter()
        .filter(|request| request.path == "/v1/records/put")
        .map(|request| {
            let deadline = request
                .headers
                .get("x-ctx-deadline-ms")
                .cloned()
                .context("a send carries no deadline")?;
            Ok((request.body, deadline))
        })
        .collect::<Result<_>>()?;
    let [(first_body, first_deadline), (second_body, second_deadline)] = sent.as_slice() else {
        bail!("not two sends: {sent:?}");
    };
    assert_eq!(
        first_body, second_body,
        "the second send was not the same request"
    );
    // Each send waits its own timeout, so each names the whole of it, 1 s here, as the time it
    // has left: no clock goes into it.
    assert_eq!(
        [first_deadline.as_str(), second_deadline.as_str()],
        ["1000", "1000"]
    );
    Ok(())
}

/// A request sent again keeps getting no answer: the client sends it again while the next send
/// would start inside its budget, then fails with the last error, names the budget and prints
/// nothing as an answer. The last error is reqwest's whole chain, `operation timed out`
/// included, which the job log reads as a timeout.
#[test]
fn a_read_that_never_gets_an_answer_is_given_up_once_its_budget_is_spent() -> Result<()> {
    let server = FakeHttp::start()?;
    server.held_json("/v1/command", HELD, 200, &answered())?;

    let started = Instant::now();
    let client = run_client(
        &["search", "quarterly"],
        None,
        &[
            ("CTX_SERVER", &server.url("")),
            SHORT_TIMEOUT,
            QUICK_PAUSE,
            SHORT_BUDGET,
        ],
    )?;
    let took = started.elapsed();

    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    let sends = server.hits("/v1/command")?;
    assert!(sends >= 2, "sent {sends} times: {}", client.stderr);
    assert_eq!(client.stdout, "", "{}", client.stderr);
    assert_eq!(
        client
            .stderr
            .lines()
            .filter(|line| line.contains(SENT_AGAIN_AFTER))
            .count(),
        sends - 1,
        "{}",
        client.stderr
    );
    for words in [PAST_THE_BUDGET, "operation timed out"] {
        assert!(
            final_error(&client.stderr).contains(words),
            "the error does not say {words:?}: {}",
            client.stderr
        );
    }
    assert!(
        took < Duration::from_secs(15),
        "the client went on past its budget: {took:?}"
    );
    Ok(())
}

/// An unguarded put can replace a concurrent writer's later text if its lost answer triggers
/// another send. One unguarded record makes the whole batch unsafe, even beside guarded ones.
#[test]
fn an_unguarded_put_with_a_lost_answer_is_not_sent_again() -> Result<()> {
    let batch = json!([
        {"path": "decisions/cadence.md", "content": "a record"},
    ])
    .to_string();
    let mixed = json!([
        {"path": "decisions/guarded.md", "content": "guarded", "expect_sha256": "absent"},
        {"path": "decisions/cadence.md", "content": "a record"},
    ])
    .to_string();
    for (route, args, input) in [
        (
            "/v1/records/put",
            vec!["record", "put", "decisions/cadence.md", "-"],
            "a record",
        ),
        (
            "/v1/records/put-batch",
            vec!["record", "put", "--batch", "-"],
            batch.as_str(),
        ),
        (
            "/v1/records/put-batch",
            vec!["record", "put", "--batch", "-"],
            mixed.as_str(),
        ),
    ] {
        let server = FakeHttp::start()?;
        server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
        let committed = json!({"commit": "c0ffee"}).to_string();
        server.json_with_headers(route, 200, &[("Content-Length", "100000")], &committed)?;
        server.then_json(route, 200, &committed)?;
        let client = run_client(&args, Some(input), &[("CTX_SERVER", &server.url(""))])?;
        assert_ne!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
        assert_eq!(server.hits(route)?, 1, "{}", client.stderr);
        assert!(
            !client.stderr.contains(SENT_AGAIN_AFTER),
            "{}",
            client.stderr
        );
        assert!(
            client.stderr.contains("so this write may still be applied"),
            "{}",
            client.stderr
        );
        assert!(
            client.stderr.contains("ctx record show"),
            "{}",
            client.stderr
        );
    }
    Ok(())
}

/// An unguarded batch that loses its answer is not sent again, and the error names each
/// record's own read, `ctx record show <path>` for each path the batch names, never a
/// placeholder. (A change from `ctx record rm` always names each put's hash, so it is sent
/// again instead; its error names its paths the same way.)
#[test]
fn an_unguarded_batch_that_times_out_names_each_records_read() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let route = "/v1/records/put-batch";
    let committed = json!({"commit": "c0ffee"}).to_string();
    server.held_json(route, HELD, 200, &committed)?;
    server.then_json(route, 200, &committed)?;
    let batch = json!([
        {"path": "decisions/a.md", "content": "a"},
        {"path": "decisions/b.md", "content": "b", "expect_sha256": "absent"},
    ])
    .to_string();
    let client = run_client(
        &["record", "put", "--batch", "-"],
        Some(&batch),
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT],
    )?;

    assert_ne!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(server.hits(route)?, 1, "{}", client.stderr);
    assert!(
        client.stderr.contains("so this write may still be applied"),
        "{}",
        client.stderr
    );
    for path in ["decisions/a.md", "decisions/b.md"] {
        assert!(
            client.stderr.contains(&format!("ctx record show {path}")),
            "the error does not name {path}'s read: {}",
            client.stderr
        );
    }
    assert!(!client.stderr.contains("<path>"), "{}", client.stderr);
    Ok(())
}

/// A guarded change that times out is sent again, as it is, and answered as written.
#[test]
fn a_guarded_change_that_times_out_is_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let route = "/v1/records/change";
    let committed = json!({"commit": "c0ffee"}).to_string();
    server.held_json(route, HELD, 200, &committed)?;
    server.then_json(route, 200, &committed)?;
    let page = support::scratch("remote-change-resent")?;
    let file = page.join("p.md");
    std::fs::write(&file, "---\ntype: index\n---\n# Page\n")?;
    let file_text = file.to_str().context("a UTF-8 path")?.to_owned();
    let hash = sha256("the record");
    let page_hash = sha256("the page as it was read");
    let outcome = run_client(
        &[
            "record",
            "rm",
            "decisions/gone.md",
            "--expect-sha256",
            &hash,
            "--put",
            "projects/p.md",
            &file_text,
            &page_hash,
        ],
        None,
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT, QUICK_PAUSE],
    );
    support::remove_scratch(&page)?;
    let client = outcome?;

    assert_eq!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(server.hits(route)?, 2, "{}", client.stderr);
    assert_eq!(
        client.stdout,
        "c0ffee decisions/gone.md\nc0ffee projects/p.md\n"
    );
    let bodies = bodies_at(&server, route)?;
    assert_eq!(
        bodies.first(),
        bodies.get(1),
        "the second send was not the same change"
    );
    Ok(())
}

/// A page record that times out is not sent again: its error says it may still be applied and
/// names `ctx marker show`, the read that shows whether it was.
#[test]
fn a_page_record_that_times_out_is_not_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    let route = "/v1/marker/page";
    let page = recorded_page();
    server.held_json(route, HELD, 200, &page)?;
    server.then_json(route, 200, &page)?;
    let client = run_client(
        &[
            "marker",
            "page",
            "20260102T000000Z-0000",
            "echo:C0EXAMPLE01/record",
        ],
        None,
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT],
    )?;

    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert_eq!(server.hits(route)?, 1, "{}", client.stderr);
    assert!(
        !client.stderr.contains(SENT_AGAIN_AFTER),
        "{}",
        client.stderr
    );
    for words in ["so this write may still be applied", "ctx marker show"] {
        assert!(client.stderr.contains(words), "{words}: {}", client.stderr);
    }
    Ok(())
}

/// One budget covers every way a request safe to send again is sent again: a guarded put that
/// times out, is sent again and deferred for 1 s, then deferred for a pause past what is left of
/// its budget, is not sent a fourth time. It fails at once, naming the budget and the server's
/// reason, with one line for the send after the timeout and one for the deferral it waited.
#[test]
fn a_guarded_write_counts_timeouts_and_deferrals_against_one_budget() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let route = "/v1/records/put";
    let committed = json!({"commit": "c0ffee"}).to_string();
    let handing = json!({"error": "a server is handing its write lease over"}).to_string();
    server.held_json(route, HELD, 200, &committed)?;
    server.then_json_with_headers(route, 503, &[("Retry-After", "1")], &handing)?;
    // Four seconds would fit a fresh six-second budget started after the first timeout.
    // It does not fit the original budget after that timeout, its pause, and the first deferral.
    server.then_json_with_headers(route, 503, &[("Retry-After", "4")], &handing)?;
    server.then_json(route, 200, &committed)?;
    let started = Instant::now();
    let client = run_client(
        &[
            "record",
            "put",
            "decisions/cadence.md",
            "-",
            "--expect-sha256",
            "absent",
        ],
        Some("a record"),
        &[
            ("CTX_SERVER", &server.url("")),
            SHORT_TIMEOUT,
            QUICK_PAUSE,
            ("CTX_TEST_RETRY_BUDGET_MS", "6000"),
        ],
    )?;
    let took = started.elapsed();

    assert_ne!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(server.hits(route)?, 3, "{}", client.stderr);
    for (words, lines) in [(SENT_AGAIN_AFTER, 1), (SENT_AGAIN, 1)] {
        assert_eq!(
            client
                .stderr
                .lines()
                .filter(|line| line.contains(words))
                .count(),
            lines,
            "{words}: {}",
            client.stderr
        );
    }
    for words in ["past the 6 s budget", "handing its write lease over"] {
        assert!(
            final_error(&client.stderr).contains(words),
            "the error does not say {words:?}: {}",
            client.stderr
        );
    }
    assert!(
        took < Duration::from_secs(15),
        "the client waited a pause past its budget: {took:?}"
    );
    Ok(())
}

/// Control for the unguarded batch: every put names a state, so a lost answer can safely be
/// followed by the identical batch, including when one record is newly created.
#[test]
fn a_fully_guarded_batch_that_times_out_is_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let committed = json!({"commit": "c0ffee"}).to_string();
    let route = "/v1/records/put-batch";
    server.held_json(route, HELD, 200, &committed)?;
    server.then_json(route, 200, &committed)?;
    let batch = json!([
        {"path": "decisions/new.md", "content": "new", "expect_sha256": "absent"},
        {"path": "decisions/kept.md", "content": "changed", "expect_sha256": "1".repeat(64)},
    ])
    .to_string();
    let client = run_client(
        &["record", "put", "--batch", "-"],
        Some(&batch),
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT, QUICK_PAUSE],
    )?;
    assert_eq!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(server.hits(route)?, 2, "{}", client.stderr);
    assert!(
        client.stderr.contains(SENT_AGAIN_AFTER),
        "{}",
        client.stderr
    );
    let bodies = bodies_at(&server, route)?;
    assert_eq!(bodies.first(), bodies.get(1));
    Ok(())
}

#[test]
fn an_unguarded_put_that_times_out_says_it_may_still_be_applied() -> Result<()> {
    let server = FakeHttp::start()?;
    let route = "/v1/records/put";
    let committed = json!({"commit": "c0ffee"}).to_string();
    server.held_json(route, HELD, 200, &committed)?;
    server.then_json(route, 200, &committed)?;
    let client = run_client(
        &["record", "put", "decisions/cadence.md", "-"],
        Some("a record"),
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT],
    )?;
    assert_ne!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(server.hits(route)?, 1, "{}", client.stderr);
    for words in [
        "so this write may still be applied",
        "ctx record show decisions/cadence.md",
        "before sending it again",
    ] {
        assert!(client.stderr.contains(words), "{words}: {}", client.stderr);
    }
    assert!(
        !client.stderr.contains(SENT_AGAIN_AFTER),
        "{}",
        client.stderr
    );
    Ok(())
}

/// A read that times out is sent again too: a read changes nothing.
#[test]
fn a_read_that_times_out_is_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    server.held_json("/v1/command", HELD, 200, &answered())?;
    server.then_json("/v1/command", 200, &answered())?;

    let client = run_client(
        &["search", "quarterly"],
        None,
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT, QUICK_PAUSE],
    )?;

    assert_eq!(client.exit_code, 0, "{}", client.stderr);
    assert_eq!(server.hits("/v1/command")?, 2, "{}", client.stderr);
    assert_eq!(client.stdout, "answered\n");
    Ok(())
}

/// An answer whose body the connection cuts off, after its status, is no answer the client
/// read: the stand-in promises more bytes than it sends and closes. A read so cut is sent
/// again, and the second, whole answer is printed.
#[test]
fn a_read_whose_answer_is_cut_off_is_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers(
        "/v1/command",
        200,
        &[("Content-Length", "100000")],
        &answered(),
    )?;
    server.then_json("/v1/command", 200, &answered())?;

    let client = run_client(
        &["search", "quarterly"],
        None,
        &[("CTX_SERVER", &server.url("")), QUICK_PAUSE],
    )?;

    assert_eq!(client.exit_code, 0, "{}", client.stderr);
    assert_eq!(server.hits("/v1/command")?, 2, "{}", client.stderr);
    assert_eq!(client.stdout, "answered\n");
    Ok(())
}

/// A delete whose answer is cut off after its status is not sent again either, and its error
/// says the delete may still be applied and names the read that shows whether it was.
#[test]
fn a_delete_whose_answer_is_cut_off_says_it_may_still_be_applied() -> Result<()> {
    let server = FakeHttp::start()?;
    let committed = json!({ "commit": "c0ffee" }).to_string();
    server.json_with_headers(
        "/v1/records/delete",
        200,
        &[("Content-Length", "100000")],
        &committed,
    )?;
    server.then_json("/v1/records/delete", 200, &committed)?;

    let client = run_client(
        &["record", "rm", "decisions/cadence.md"],
        None,
        &[("CTX_SERVER", &server.url(""))],
    )?;

    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert_eq!(server.hits("/v1/records/delete")?, 1, "{}", client.stderr);
    for words in [
        "so this write may still be applied",
        "ctx record show decisions/cadence.md",
    ] {
        assert!(
            client.stderr.contains(words),
            "the error does not say {words:?}: {}",
            client.stderr
        );
    }
    Ok(())
}

/// A delete names no hash of what it removes, so one sent again could remove a record written
/// at that path since: a delete that times out is not sent again, and its error says the
/// delete may still be applied, to read the record before sending it again, and reqwest's own
/// cause, `operation timed out`, which the job log reads as a timeout.
#[test]
fn a_delete_that_times_out_is_not_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    let committed = json!({ "commit": "c0ffee" }).to_string();
    server.held_json("/v1/records/delete", HELD, 200, &committed)?;
    server.then_json("/v1/records/delete", 200, &committed)?;

    let client = run_client(
        &["record", "rm", "decisions/cadence.md"],
        None,
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT],
    )?;

    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert_eq!(server.hits("/v1/records/delete")?, 1, "{}", client.stderr);
    assert!(
        !client.stderr.contains(SENT_AGAIN_AFTER),
        "{}",
        client.stderr
    );
    for words in [
        "so this write may still be applied",
        "ctx record show decisions/cadence.md",
        "before sending it again",
        "operation timed out",
    ] {
        assert!(
            client.stderr.contains(words),
            "the error does not say {words:?}: {}",
            client.stderr
        );
    }
    Ok(())
}

/// `marker advance newest` is resolved by the server when it runs, so one sent again after a
/// timeout could pass a window the fetch completed meanwhile: it is never sent again.
#[test]
fn an_advance_to_newest_that_times_out_is_not_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    server.held_json("/v1/marker/advance", HELD, 200, &advanced_marker())?;
    server.then_json("/v1/marker/advance", 200, &advanced_marker())?;

    let client = run_client(
        &["marker", "advance", "newest"],
        None,
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT],
    )?;

    assert_ne!(client.exit_code, 0, "{}", client.stdout);
    assert_eq!(server.hits("/v1/marker/advance")?, 1, "{}", client.stderr);
    assert!(
        !client.stderr.contains(SENT_AGAIN_AFTER),
        "{}",
        client.stderr
    );
    assert!(
        client.stderr.contains("so this write may still be applied"),
        "{}",
        client.stderr
    );
    Ok(())
}

/// An advance to a window named by its id means the same however often it is sent: one that
/// times out is sent again.
#[test]
fn an_advance_to_a_named_window_that_times_out_is_sent_again() -> Result<()> {
    let server = FakeHttp::start()?;
    server.held_json("/v1/marker/advance", HELD, 200, &advanced_marker())?;
    server.then_json("/v1/marker/advance", 200, &advanced_marker())?;

    let client = run_client(
        &["marker", "advance", "20260102T000000Z-0000"],
        None,
        &[("CTX_SERVER", &server.url("")), SHORT_TIMEOUT, QUICK_PAUSE],
    )?;

    assert_eq!(client.exit_code, 0, "{}", client.stderr);
    assert_eq!(server.hits("/v1/marker/advance")?, 2, "{}", client.stderr);
    Ok(())
}

fn advanced_marker() -> String {
    json!({
        "marker": {
            "version": 1,
            "window": "20260102T000000Z-0000",
            "advanced_at": "2026-01-02T01:00:00Z",
            "by": "ada@example.com (s)"
        }
    })
    .to_string()
}

/// Every request names in `X-Ctx-Deadline-Ms` the milliseconds the client will still wait for
/// it, its whole 120 s timeout, which the server counts from when the request reaches it, so it
/// can drop one nobody waits for and no clock of the client's goes into it: every route the
/// client sends to, reads, writes, the context reads and both asks for the server's protocol
/// alike.
#[test]
fn every_request_carries_its_deadline() -> Result<()> {
    let committed = json!({ "commit": "c0ffee" }).to_string();
    let server = FakeHttp::start()?;
    server.json("/v1/command", 200, &answered())?;
    for route in [
        "/v1/records/put",
        "/v1/records/put-batch",
        "/v1/records/delete",
        "/v1/records/change",
    ] {
        server.json(route, 200, &committed)?;
    }
    server.json("/v1/marker/advance", 200, &advanced_marker())?;
    server.json("/v1/marker/page", 200, &recorded_page())?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    // A second server names no protocol at `/v1/protocol`, so `ctx protocol` asks `/healthz`.
    let old = FakeHttp::start()?;
    old.json_with_headers("/healthz", 200, &[("X-Ctx-Protocol", "1")], "{\"ok\":true}")?;
    send_to_every_route(&server, &old)?;

    let mut requests = server.requests()?;
    requests.extend(old.requests()?);
    let paths: BTreeSet<String> = requests
        .iter()
        .map(|request| request.path.clone())
        .collect();
    for route in [
        "/v1/command",
        "/v1/records/put",
        "/v1/records/put-batch",
        "/v1/records/delete",
        "/v1/records/change",
        "/v1/marker/advance",
        "/v1/marker/page",
        "/v1/protocol",
        "/healthz",
        "/v1/context",
    ] {
        assert!(
            paths.contains(route),
            "no request reached {route}: {paths:?}"
        );
    }
    for request in requests {
        let deadline = request
            .headers
            .get("x-ctx-deadline-ms")
            .with_context(|| format!("{} carries no deadline", request.path))?;
        assert_eq!(
            deadline, "120000",
            "{}: the deadline is not the client's 120 s timeout",
            request.path
        );
    }
    Ok(())
}

/// Runs, as a client of `server`, one command for each route the client sends to, each of
/// which must succeed, then a context read, whose answer is not one the test builds, and asks
/// `old` for its protocol, which `old` names only at `/healthz`.
fn send_to_every_route(server: &FakeHttp, old: &FakeHttp) -> Result<()> {
    let page = support::scratch("remote-deadline-change")?;
    let file = page.join("p.md");
    std::fs::write(&file, "---\ntype: index\n---\n# Page\n")?;
    let file_text = file.to_str().context("a UTF-8 path")?.to_owned();
    let hash = sha256("the record");
    let batch =
        json!([{"path": "decisions/a.md", "content": "a", "expect_sha256": "absent"}]).to_string();
    let here = [("CTX_SERVER", server.url(""))];
    let at = borrowed(&here);
    let commands: [(&[&str], Option<&str>); 7] = [
        (
            &["record", "put", "decisions/cadence.md", "-"],
            Some("a record"),
        ),
        (&["record", "put", "--batch", "-"], Some(&batch)),
        (&["record", "rm", "decisions/a.md"], None),
        (
            &[
                "record",
                "rm",
                "decisions/gone.md",
                "--expect-sha256",
                &hash,
                "--put",
                "projects/p.md",
                &file_text,
                "absent",
            ],
            None,
        ),
        (&["marker", "advance", "20260102T000000Z-0000"], None),
        (
            &[
                "marker",
                "page",
                "20260102T000000Z-0000",
                "echo:C0EXAMPLE01/record",
            ],
            None,
        ),
        (&["protocol"], None),
    ];
    let outcome = (|| -> Result<()> {
        let read = search(&at)?;
        assert_eq!(read.exit_code, 0, "search: {}", read.stderr);
        for (args, input) in commands {
            let client = run_client(args, input, &at)?;
            assert_eq!(client.exit_code, 0, "{args:?}: {}", client.stderr);
        }
        let there = [("CTX_SERVER", old.url(""))];
        let asked = run_client(&["protocol"], None, &borrowed(&there))?;
        assert_eq!(asked.exit_code, 0, "protocol, old: {}", asked.stderr);
        run_client(&["context", "--record", "decisions/x.md"], None, &at)?;
        Ok(())
    })();
    support::remove_scratch(&page)?;
    outcome
}

/// `environment` as the borrowed pairs [`run_client`] takes.
fn borrowed<'a>(environment: &'a [(&'a str, String)]) -> Vec<(&'a str, &'a str)> {
    environment
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect()
}

/// A server's answer to a page record, in the shape the client reads.
fn recorded_page() -> String {
    json!({"page": {
        "version": 1,
        "window": "20260102T000000Z-0000",
        "worked": 1,
        "last": {"ts": "2026-01-01T23:00:00Z", "pointer": "echo:C0EXAMPLE01/record"},
        "recorded_at": "2026-01-02T01:00:00Z",
        "by": "ada@example.com (s)",
    }})
    .to_string()
}

/// A put in a change names the hash of the text it replaces, as every other write does, so
/// `--put` takes three values: one given only a path and a file is refused by ctx itself, exit
/// 2, and nothing is sent.
#[test]
fn a_put_in_a_change_with_two_values_is_refused() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let hash = sha256("the record");
    let client = run_client(
        &[
            "record",
            "rm",
            "decisions/kept.md",
            "--expect-sha256",
            &hash,
            "--put",
            "projects/p.md",
            "p.md",
        ],
        None,
        &[("CTX_SERVER", &server.url(""))],
    )?;

    assert_eq!(client.exit_code, 2, "{}{}", client.stdout, client.stderr);
    assert!(
        client.stderr.contains("3 values required") && client.stderr.contains("--put"),
        "{}",
        client.stderr
    );
    assert_eq!(
        server.requests()?.len(),
        0,
        "a refused --put sent a request"
    );
    Ok(())
}

/// `ctx record rm <path> --expect-sha256 <h> --rm <other> <h2>` sends one change that removes
/// both, each with its hash, in the order named, and prints the commit with each path: records
/// that link only each other can be removed only together.
#[test]
fn record_rm_with_rm_sends_each_delete_in_one_change() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    server.json(
        "/v1/records/change",
        200,
        &json!({ "commit": "c0ffee" }).to_string(),
    )?;
    let first = sha256("the first record");
    let second = sha256("the second record");
    let client = run_client(
        &[
            "record",
            "rm",
            "smoke/first.md",
            "--expect-sha256",
            &first,
            "--rm",
            "smoke/second.md",
            &second,
        ],
        None,
        &[
            ("CTX_SERVER", &server.url("")),
            ("CTX_SESSION", "cycle-test"),
        ],
    )?;

    assert_eq!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(
        client.stdout,
        "c0ffee smoke/first.md\nc0ffee smoke/second.md\n"
    );
    let sent: Vec<serde_json::Value> = server
        .requests()?
        .into_iter()
        .filter(|request| request.path == "/v1/records/change")
        .map(|request| serde_json::from_str(&request.body))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        sent,
        [json!({
            "deletes": [
                {"expect_sha256": first, "path": "smoke/first.md"},
                {"expect_sha256": second, "path": "smoke/second.md"},
            ],
            "puts": [],
            "session": "cycle-test",
        })]
    );
    Ok(())
}

/// `/v1/records/change` is protocol 3's: a server of protocol 2 has no such route. `ctx record
/// rm --put` asks the server's protocol first and sends nothing to an older one: it exits 1 and
/// says the server is too old for one change.
#[test]
fn a_protocol_2_server_is_sent_no_change() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "2")], "{}")?;
    let page = support::scratch("remote-change-page")?;
    let file = page.join("p.md");
    std::fs::write(&file, "---\ntype: index\n---\n# Page\n")?;
    let file_text = file.to_str().context("a UTF-8 path")?.to_owned();
    let hash = sha256("the record");
    let outcome = run_client(
        &[
            "record",
            "rm",
            "decisions/kept.md",
            "--expect-sha256",
            &hash,
            "--put",
            "projects/p.md",
            &file_text,
            "absent",
        ],
        None,
        &[("CTX_SERVER", &server.url(""))],
    );
    support::remove_scratch(&page)?;
    let client = outcome?;

    assert_eq!(client.exit_code, 1, "{}{}", client.stdout, client.stderr);
    assert!(
        client.stdout.contains("server too old for one change"),
        "{}{}",
        client.stdout,
        client.stderr
    );
    assert_eq!(server.hits("/v1/records/change")?, 0);
    Ok(())
}

/// `ctx dossier --named` is protocol 4's: a server of protocol 3 refuses the flag as an argument
/// it does not know, which reads as if the local `ctx` lacked it. The client asks the server's
/// protocol first and sends nothing to an older one: it exits 1 and says the server is too old
/// for `dossier --named`.
#[test]
fn a_protocol_3_server_is_sent_no_dossier_named() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    let client = run_client(
        &["dossier", "--named", "Ada"],
        None,
        &[("CTX_SERVER", &server.url(""))],
    )?;

    assert_eq!(client.exit_code, 1, "{}{}", client.stdout, client.stderr);
    assert!(
        format!("{}{}", client.stdout, client.stderr)
            .contains("server too old for dossier --named"),
        "{}{}",
        client.stdout,
        client.stderr
    );
    assert_eq!(server.hits("/v1/command")?, 0);
    Ok(())
}

/// `ctx open --kind meeting` is protocol 4's, as `dossier --named` is: the client asks the
/// server's protocol first and sends nothing to a server of protocol 3, which would refuse
/// `--kind` as an argument it does not know; it exits 1 and says the server is too old for
/// `open --kind`. A plain `ctx open` still goes to that server, and asks no protocol first.
#[test]
fn a_protocol_3_server_is_sent_no_open_kind() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    server.json("/v1/command", 200, &answered())?;
    let origin = server.url("");
    let kind = run_client(
        &["open", "--kind", "meeting"],
        None,
        &[("CTX_SERVER", &origin)],
    )?;
    let kind_hits = (server.hits("/v1/protocol")?, server.hits("/v1/command")?);
    let plain = run_client(&["open"], None, &[("CTX_SERVER", &origin)])?;
    let plain_hits = (server.hits("/v1/protocol")?, server.hits("/v1/command")?);

    assert_eq!(kind.exit_code, 1, "{}{}", kind.stdout, kind.stderr);
    assert!(
        format!("{}{}", kind.stdout, kind.stderr).contains("server too old for open --kind"),
        "{}{}",
        kind.stdout,
        kind.stderr
    );
    assert_eq!(kind_hits, (1, 0));
    assert_eq!(plain.exit_code, 0, "{}{}", plain.stdout, plain.stderr);
    assert_eq!(plain.stdout, "answered\n");
    assert_eq!(plain_hits, (1, 1));
    Ok(())
}

/// `ctx thread --unit` is protocol 6's: the client asks the server's protocol first and sends
/// nothing to a server of protocol 5, such as a v0.4.23 server, which would refuse `--unit` as an
/// argument it does not know; it exits 1 and says the server is too old for `thread --unit`. A
/// plain `ctx thread` still goes to that server, and asks no protocol first.
#[test]
fn a_protocol_5_server_is_sent_no_thread_unit() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "5")], "{}")?;
    server.json("/v1/command", 200, &answered())?;
    let origin = server.url("");
    let unit = run_client(
        &["thread", "--unit", "slack:C1/1.2"],
        None,
        &[("CTX_SERVER", &origin)],
    )?;
    let unit_hits = (server.hits("/v1/protocol")?, server.hits("/v1/command")?);
    let plain = run_client(
        &["thread", "slack:C1/1.2"],
        None,
        &[("CTX_SERVER", &origin)],
    )?;
    let plain_hits = (server.hits("/v1/protocol")?, server.hits("/v1/command")?);

    assert_eq!(unit.exit_code, 1, "{}{}", unit.stdout, unit.stderr);
    assert!(
        format!("{}{}", unit.stdout, unit.stderr).contains("server too old for thread --unit"),
        "{}{}",
        unit.stdout,
        unit.stderr
    );
    assert_eq!(unit_hits, (1, 0));
    assert_eq!(plain.exit_code, 0, "{}{}", plain.stdout, plain.stderr);
    assert_eq!(plain.stdout, "answered\n");
    assert_eq!(plain_hits, (1, 1));
    Ok(())
}

/// A remote `thread --unit` prints both join 3 lines the server's run printed, on standard
/// error, as they came: the zone the table does not hold and the table zone that matched no
/// event. Control: a client that drops the server's standard error fails, which the test that a
/// server's output loses its control characters does not catch, since an empty error has none.
#[test]
fn a_remote_thread_unit_passes_on_its_join_three_lines() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "6")], "{}")?;
    let lines = "ctx thread: drive:1a join 3: zone IST not in NOTES_ZONES\nctx thread: drive:1b join 3: no event for zone CST\n";
    server.json(
        "/v1/command",
        200,
        &json!({ "stdout": "{}\n", "stderr": lines, "exit_code": 0 }).to_string(),
    )?;
    let origin = server.url("");
    let run = run_client(
        &["thread", "--unit", "drive:1a"],
        None,
        &[("CTX_SERVER", &origin)],
    )?;
    assert_eq!(run.exit_code, 0, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains(lines), "{}", run.stderr);
    Ok(())
}

/// `ctx record rm <path> --expect-sha256 <h> --put <page> <file> <hash>` sends one change to a
/// server of protocol 3: the delete with its hash and each put with its text, read from its
/// file, and the hash of the text it replaces, and prints the commit with each path.
#[test]
fn record_rm_with_the_puts_that_unlink_it_sends_one_change() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers("/v1/protocol", 200, &[("X-Ctx-Protocol", "3")], "{}")?;
    server.json(
        "/v1/records/change",
        200,
        &json!({ "commit": "c0ffee" }).to_string(),
    )?;
    let page = support::scratch("remote-change-sent")?;
    let file = page.join("p.md");
    std::fs::write(&file, "---\ntype: index\n---\n# Page\n")?;
    let file_text = file.to_str().context("a UTF-8 path")?.to_owned();
    let hash = sha256("the record");
    let page_hash = sha256("the page as it was read");
    let outcome = run_client(
        &[
            "record",
            "rm",
            "decisions/kept.md",
            "--expect-sha256",
            &hash,
            "--put",
            "projects/p.md",
            &file_text,
            &page_hash,
        ],
        None,
        &[
            ("CTX_SERVER", &server.url("")),
            ("CTX_SESSION", "change-test"),
        ],
    );
    support::remove_scratch(&page)?;
    let client = outcome?;

    assert_eq!(client.exit_code, 0, "{}{}", client.stdout, client.stderr);
    assert_eq!(
        client.stdout,
        "c0ffee decisions/kept.md\nc0ffee projects/p.md\n"
    );
    let sent: Vec<serde_json::Value> = server
        .requests()?
        .into_iter()
        .filter(|request| request.path == "/v1/records/change")
        .map(|request| serde_json::from_str(&request.body))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        sent,
        [json!({
            "deletes": [{"expect_sha256": hash, "path": "decisions/kept.md"}],
            "puts": [{
                "content": "---\ntype: index\n---\n# Page\n",
                "expect_sha256": page_hash,
                "path": "projects/p.md",
            }],
            "session": "change-test",
        })]
    );
    Ok(())
}

/// Against a server of this release, `ctx record rm <record> --expect-sha256 <h> --put <page>
/// <file> <hash>` removes a record a page links together with the page's unlink. A put in the
/// change is guarded like any write: one that names a hash the page no longer has is refused as
/// `stale_record`, exit 1, and changes nothing; the hash `record show` gives lands the change in
/// one commit.
#[test]
fn record_rm_with_its_unlinking_put_is_guarded_and_lands_on_a_real_server() -> Result<()> {
    let tree = support::fixture_clone("remote-change-real")?;
    support::fetch_window(&tree)?;
    let bare = support::remote_of(&tree)?;
    let server = support::Server::start(&tree, &LOCAL_DOOR)?;
    let origin = format!("http://{}", server.local_address()?);
    let environment = [("CTX_SERVER", origin.as_str())];
    let record = support::cited_record();
    let linking = "---\ntype: index\n---\n# Page\n\n[[decisions/kept]]\n";
    let unlinked = "---\ntype: index\n---\n# Page\n";
    let scratch = support::scratch("remote-change-real-page")?;
    let page_file = scratch.join("p.md");
    let outcome = (|| -> Result<_> {
        std::fs::write(&page_file, unlinked)?;
        let file = page_file.to_str().context("a UTF-8 path")?;
        let batch = json!([
            {"path": "index.md", "content": "---\ntype: index\n---\n# Index\n\n[[projects/p]]\n"},
            {"path": "projects/p.md", "content": linking, "expect_sha256": "absent"},
            {"path": "decisions/kept.md", "content": record, "expect_sha256": "absent"},
        ])
        .to_string();
        let seeded = run_client(
            &["record", "put", "--batch", "-"],
            Some(&batch),
            &environment,
        )?;
        let rm = |page_hash: &str| {
            run_client(
                &[
                    "record",
                    "rm",
                    "decisions/kept.md",
                    "--expect-sha256",
                    &sha256(&record),
                    "--put",
                    "projects/p.md",
                    file,
                    page_hash,
                ],
                None,
                &environment,
            )
        };
        let before = support::git(&bare, &["rev-parse", "main"])?;
        let stale = rm(&sha256("a text the page never held"))?;
        let after_stale = support::git(&bare, &["rev-parse", "main"])?;
        let landed = rm(&sha256(linking))?;
        let parent = support::git(&bare, &["rev-parse", "main~1"])?;
        let listing = support::git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
        Ok((seeded, before, stale, after_stale, landed, parent, listing))
    })();
    drop(server);
    support::remove_scratch(&scratch)?;
    support::remove_fixture(&tree)?;
    let (seeded, before, stale, after_stale, landed, parent, listing) = outcome?;

    assert_eq!(seeded.exit_code, 0, "{}{}", seeded.stdout, seeded.stderr);
    assert_eq!(stale.exit_code, 1, "{}{}", stale.stdout, stale.stderr);
    assert!(
        stale.stdout.starts_with("stale_record: projects/p.md"),
        "{}{}",
        stale.stdout,
        stale.stderr
    );
    assert_eq!(after_stale, before, "a stale change moved main");
    assert_eq!(landed.exit_code, 0, "{}{}", landed.stdout, landed.stderr);
    assert_eq!(parent, before, "the change is not one commit");
    assert!(!listing.contains("decisions/kept.md"), "{listing}");
    Ok(())
}
