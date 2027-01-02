//! The connection: the certificate authority a server must chain to, and the metadata token
//! that signs each new connection in.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context as _, Result};
use ctx_memory::db::{Db, Password};

use super::harness::{ctx_with, encrypted, stderr, stdout, succeeded, TestDb, Url};
use crate::support;
use crate::support::fake_http::FakeHttp;

#[test]
fn an_empty_or_unreadable_ca_is_refused_not_ignored() -> Result<()> {
    use std::os::unix::ffi::OsStrExt as _;

    let Some(db) = TestDb::new("an_empty_or_unreadable_ca_is_refused_not_ignored")? else {
        return Ok(());
    };
    db.migrate()?;
    for empty in ["", "  \n"] {
        let refused = ctx_with(&db.url(), &[("CTX_DATABASE_CA", empty)], &["db", "status"])?;
        assert_eq!(
            refused.status.code(),
            Some(2),
            "{empty:?}: {}",
            stdout(&refused)
        );
        assert!(
            stderr(&refused).contains("CTX_DATABASE_CA holds no certificate"),
            "{empty:?}: {}",
            stderr(&refused)
        );
    }
    let unreadable = support::binary()
        .args(["db", "status"])
        .env("CTX_DATABASE_URL", db.url())
        .env("CTX_DATABASE_CA", std::ffi::OsStr::from_bytes(b"\xff"))
        .env_remove("CTX_DATABASE_PASSWORD")
        .env_remove("CTX_SERVER")
        .output()?;
    assert_eq!(unreadable.status.code(), Some(2), "{}", stdout(&unreadable));
    assert!(
        stderr(&unreadable).contains("CTX_DATABASE_CA is not UTF-8"),
        "{}",
        stderr(&unreadable)
    );

    // Control: the server's own authority is taken.
    let ca_file = std::env::var("CTX_TEST_DATABASE_CA_FILE").context(
        "CTX_TEST_DATABASE_CA_FILE is unset; scripts/test-pg prints it beside CTX_TEST_DATABASE_URL",
    )?;
    let ca = std::fs::read_to_string(&ca_file).with_context(|| format!("reading {ca_file}"))?;
    succeeded(&ctx_with(
        &db.url(),
        &[("CTX_DATABASE_CA", &ca)],
        &["db", "status"],
    )?)?;
    Ok(())
}

#[test]
fn sslmode_text_in_an_application_name_is_not_an_option() -> Result<()> {
    let Some(db) = TestDb::new("sslmode_text_in_an_application_name_is_not_an_option")? else {
        return Ok(());
    };
    let url = Url {
        options: "application_name=sslmode=verify-ca".to_owned(),
        ..db.database()
    };
    let connection = Db::connect(&url.render(), Password::InUrl, None)?;
    connection.blocking(|client| {
        let name: String = client.query_one("SHOW application_name", &[])?.get(0);
        assert_eq!(name, "sslmode=verify-ca");
        Ok(())
    })
}

#[test]
fn a_wrong_address_or_ca_fails_the_first_connection_naming_it() -> Result<()> {
    let Some(db) = TestDb::new("a_wrong_address_or_ca_fails_the_first_connection_naming_it")?
    else {
        return Ok(());
    };
    let url = db.database();

    // An address with no database behind it: a listener this test holds, which closes each
    // connection it accepts without a word, so no other program can take its port meanwhile.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let free = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            drop(connection);
        }
    });
    let nowhere = Url {
        host: "127.0.0.1".to_owned(),
        port: free,
        ..url.clone()
    };
    let error = Db::connect(&nowhere.render(), Password::InUrl, None)
        .err()
        .context("a connection to a port with no database behind it was made")?;
    let message = format!("{error:#}");
    assert!(
        message.starts_with(&format!("ctx db: connect 127.0.0.1:{free}: ")),
        "{message}"
    );
    assert!(
        !message.contains(&url.userinfo),
        "the error carries the URL's credentials: {message}"
    );

    let ca_file = std::env::var("CTX_TEST_DATABASE_CA_FILE").context(
        "CTX_TEST_DATABASE_CA_FILE is unset; scripts/test-pg prints it beside CTX_TEST_DATABASE_URL",
    )?;
    let ca = std::fs::read_to_string(&ca_file).with_context(|| format!("reading {ca_file}"))?;
    let other = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/db-other-ca.pem"
    ))?;

    // A certificate authority from another server.
    let error = Db::connect(&db.url(), Password::InUrl, Some(&other))
        .err()
        .context("a server whose certificate another authority signed was trusted")?;
    let message = format!("{error:#}");
    assert!(
        message.starts_with(&format!("ctx db: connect {}: ", url.address()))
            && message.contains("certificate"),
        "{message}"
    );
    assert!(
        !message.contains(&url.userinfo),
        "the error carries the URL's credentials: {message}"
    );

    // Control: the server's own authority is trusted, over TLS, though the certificate names
    // another host than the address: the check is the chain, not the name.
    let tls = Db::connect(&db.url(), Password::InUrl, Some(&ca))?;
    assert!(
        encrypted(&tls)?,
        "a connection with a certificate authority was not TLS"
    );
    let plain = Db::connect(&db.url(), Password::InUrl, None)?;
    assert!(
        !encrypted(&plain)?,
        "a connection without a certificate authority used TLS"
    );
    Ok(())
}

/// The metadata server's token path.
const TOKEN_PATH: &str = "/computeMetadata/v1/instance/service-accounts/default/token";

#[test]
fn a_failing_metadata_server_is_named_as_a_token_error() -> Result<()> {
    let Some(mut db) = TestDb::new("a_failing_metadata_server_is_named_as_a_token_error")? else {
        return Ok(());
    };
    db.migrate()?;
    let (user, password) = db.user("token")?;
    let granted = db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={user}")])?;
    succeeded(&granted)?;
    let url = db.database();
    let signed_out = url.with_user(&user, None);

    let metadata = FakeHttp::start()?;
    metadata.json(TOKEN_PATH, 500, "{\"error\": \"unavailable\"}")?;
    let host = metadata.address().to_string();
    let environment = [
        ("CTX_DATABASE_PASSWORD", "google-metadata"),
        ("GCE_METADATA_HOST", host.as_str()),
    ];
    let failed = ctx_with(&signed_out, &environment, &["db", "status"])?;
    assert_eq!(failed.status.code(), Some(2));
    let message = stderr(&failed);
    assert!(
        message.contains(&format!(
            "ctx db: connect {}: minting the password",
            url.address()
        )) && message.contains("500")
            && !message.contains("password authentication failed"),
        "{message}"
    );

    // Control: the same sign in with a metadata server that answers the user's password works.
    metadata.json(
        TOKEN_PATH,
        200,
        &format!("{{\"access_token\": \"{password}\", \"expires_in\": 3599}}"),
    )?;
    succeeded(&ctx_with(&signed_out, &environment, &["db", "status"])?)?;
    Ok(())
}

/// The variable that hands the child of the next test its URL.
const TOKEN_URL: &str = "CTX_TEST_TOKEN_DATABASE_URL";

#[test]
fn a_metadata_token_is_the_password_of_each_new_connection() -> Result<()> {
    if let Ok(url) = std::env::var(TOKEN_URL) {
        // The child: two connections at once, each signed in with a token of its own.
        let db = Db::connect(&url, Password::GoogleMetadata, None)?;
        let users = db.blocking(|outer| {
            let first: String = outer.query_one("SELECT current_user::text", &[])?.get(0);
            let second: String =
                db.blocking(|inner| Ok(inner.query_one("SELECT current_user::text", &[])?.get(0)))?;
            Ok((first, second))
        })?;
        ensure!(users.0 == users.1, "{users:?}");
        return Ok(());
    }
    let Some(mut db) = TestDb::new("a_metadata_token_is_the_password_of_each_new_connection")?
    else {
        return Ok(());
    };
    db.migrate()?;
    let (user, password) = db.user("tokens")?;
    let granted = db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={user}")])?;
    succeeded(&granted)?;
    let metadata = FakeHttp::start()?;
    metadata.json(
        TOKEN_PATH,
        200,
        &format!("{{\"access_token\": \"{password}\", \"expires_in\": 3599}}"),
    )?;
    let signed_out = db.database().with_user(&user, None);
    let host = metadata.address().to_string();
    support::test_environment::run_child(
        "tls_and_tokens::a_metadata_token_is_the_password_of_each_new_connection",
        &[
            (TOKEN_URL, signed_out.as_str()),
            ("GCE_METADATA_HOST", host.as_str()),
        ],
        &[],
    )?;
    let asked = metadata.requests()?;
    assert_eq!(
        asked.len(),
        2,
        "one token for each of the two connections: {asked:?}"
    );
    assert!(
        asked.iter().all(
            |request| request.headers.get("metadata-flavor").map(String::as_str) == Some("Google")
        ),
        "{asked:?}"
    );
    Ok(())
}

/// The variable that hands the child of the next test its URL.
const SECOND_TOKEN_URL: &str = "CTX_TEST_SECOND_TOKEN_DATABASE_URL";

#[test]
fn a_second_connection_signs_in_with_a_token_of_its_own() -> Result<()> {
    if let Ok(url) = std::env::var(SECOND_TOKEN_URL) {
        // The child: the first connection signs in with the first token; the second gets the
        // second, wrong, token, so it must be refused.
        let db = Db::connect(&url, Password::GoogleMetadata, None)?;
        let second =
            db.blocking(|_first| Ok(db.blocking(|second| second.batch_execute("SELECT 1"))))?;
        let error = second
            .err()
            .context("the second connection signed in with the first connection's token")?;
        ensure!(
            format!("{error:#}").contains("password authentication failed"),
            "{error:#}"
        );
        return Ok(());
    }
    let Some(mut db) = TestDb::new("a_second_connection_signs_in_with_a_token_of_its_own")? else {
        return Ok(());
    };
    db.migrate()?;
    let (user, password) = db.user("second")?;
    succeeded(&db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={user}")])?)?;
    let metadata = FakeHttp::start()?;
    let token = |token: &str| format!("{{\"access_token\": \"{token}\", \"expires_in\": 3599}}");
    metadata.json(TOKEN_PATH, 200, &token(&password))?;
    metadata.then_json(TOKEN_PATH, 200, &token("not-the-password"))?;
    let signed_out = db.database().with_user(&user, None);
    let host = metadata.address().to_string();
    support::test_environment::run_child(
        "tls_and_tokens::a_second_connection_signs_in_with_a_token_of_its_own",
        &[
            (SECOND_TOKEN_URL, signed_out.as_str()),
            ("GCE_METADATA_HOST", host.as_str()),
        ],
        &[],
    )?;
    assert_eq!(metadata.requests()?.len(), 2);
    Ok(())
}

/// A server that answers as Postgres does when it offers no TLS and asks for a cleartext
/// password, and keeps every byte each connection sent it.
struct PlainServer {
    address: SocketAddr,
    received: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl PlainServer {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let received = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let bytes = answer(stream);
                if let Ok(mut all) = kept.lock() {
                    all.push(bytes);
                }
            }
        });
        Ok(Self { address, received })
    }

    /// What each connection sent, in the order the connections ended.
    fn received(&self) -> Result<Vec<Vec<u8>>> {
        Ok(self
            .received
            .lock()
            .map_err(|_| anyhow::anyhow!("a connection's thread panicked"))?
            .clone())
    }
}

/// The code of the request a client sends to ask for TLS before its startup message.
const SSL_REQUEST: u32 = 80_877_103;

/// Declines TLS, asks the startup message's sender for a cleartext password, and returns
/// every byte the client sent before it closed or went quiet.
fn answer(mut stream: TcpStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    if stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .is_err()
    {
        return bytes;
    }
    // The first messages carry no type byte: a TLS request, then the startup message.
    loop {
        let mut length = [0_u8; 4];
        if stream.read_exact(&mut length).is_err() {
            return bytes;
        }
        let size = usize::try_from(u32::from_be_bytes(length)).unwrap_or(0);
        let mut body = vec![0_u8; size.saturating_sub(4)];
        if stream.read_exact(&mut body).is_err() {
            return bytes;
        }
        bytes.extend_from_slice(&length);
        bytes.extend_from_slice(&body);
        let code = body
            .get(..4)
            .and_then(|code| <[u8; 4]>::try_from(code).ok())
            .map(u32::from_be_bytes);
        if code == Some(SSL_REQUEST) {
            if stream.write_all(b"N").is_err() {
                return bytes;
            }
            continue;
        }
        // AuthenticationCleartextPassword: 'R', length 8, code 3.
        if stream.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).is_err() {
            return bytes;
        }
        break;
    }
    // The password message: its type byte, its length, then the password.
    let mut head = [0_u8; 5];
    if stream.read_exact(&mut head).is_err() {
        return bytes;
    }
    bytes.extend_from_slice(&head);
    let length = head
        .get(1..)
        .and_then(|length| <[u8; 4]>::try_from(length).ok())
        .map_or(0, u32::from_be_bytes);
    let mut body = vec![0_u8; usize::try_from(length).unwrap_or(0).saturating_sub(4)];
    if stream.read_exact(&mut body).is_ok() {
        bytes.extend_from_slice(&body);
    }
    bytes
}

/// Whether `needle` is somewhere in `haystack`.
fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The variables that hand the child of the next test its two servers' URLs.
const TLS_URL: &str = "CTX_TEST_TLS_TOKEN_URL";
const CLEAR_URL: &str = "CTX_TEST_CLEAR_TOKEN_URL";

/// The token the fake metadata server hands out; the fixture marks it as no secret.
const TOKEN: &str = "not-a-secret-metadata-token";

#[test]
fn a_metadata_token_travels_only_over_tls() -> Result<()> {
    if let (Ok(tls), Ok(clear)) = (std::env::var(TLS_URL), std::env::var(CLEAR_URL)) {
        // The child. With an authority, a server that offers no TLS is refused before the
        // token is sent.
        let ca = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/db-other-ca.pem"
        ))?;
        let error = Db::connect(&tls, Password::GoogleMetadata, Some(&ca))
            .err()
            .context("a server that offers no TLS was signed in to")?;
        ensure!(format!("{error:#}").contains("TLS"), "{error:#}");
        // Control: with no authority, to this machine, the token is the cleartext password.
        let error = Db::connect(&clear, Password::GoogleMetadata, None)
            .err()
            .context("the fake server let a connection through")?;
        ensure!(!format!("{error:#}").contains(TOKEN), "{error:#}");
        return Ok(());
    }
    let metadata = FakeHttp::start()?;
    metadata.json(
        TOKEN_PATH,
        200,
        &format!("{{\"access_token\": \"{TOKEN}\", \"expires_in\": 3599}}"),
    )?;
    let (tls, clear) = (PlainServer::start()?, PlainServer::start()?);
    let url = |server: &PlainServer| format!("postgres://someone@{}/db", server.address);
    let host = metadata.address().to_string();
    support::test_environment::run_child(
        "tls_and_tokens::a_metadata_token_travels_only_over_tls",
        &[
            (TLS_URL, url(&tls).as_str()),
            (CLEAR_URL, url(&clear).as_str()),
            ("GCE_METADATA_HOST", host.as_str()),
        ],
        &[],
    )?;
    let sent = tls.received()?;
    ensure!(
        !sent.is_empty(),
        "UNKNOWN: the TLS server saw no connection"
    );
    for bytes in &sent {
        ensure!(
            !holds(bytes, TOKEN.as_bytes()),
            "the token reached a server that offers no TLS: {bytes:?}"
        );
    }
    let sent = clear.received()?;
    ensure!(
        sent.iter().any(|bytes| holds(bytes, TOKEN.as_bytes())),
        "the control server never saw the token, so the check above could not see it either: \
         {sent:?}"
    );
    Ok(())
}
