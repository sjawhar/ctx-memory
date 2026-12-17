//! The test database each test makes on the server `CTX_TEST_DATABASE_URL` names, the users it
//! signs in as, and the statements and readings more than one test uses.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{bail, ensure, Context as _, Result};
use ctx_memory::db::migrate;
use ctx_memory::db::{Db, Password, DERIVE_VERSION};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;

use crate::support;

/// The number of migrations this release holds.
pub(super) const SCHEMA: u32 = 4;

/// The tables the migrations and `ctx db migrate` itself make.
pub(super) const TABLES: [&str; 17] = [
    "config_file",
    "config_state",
    "embedding",
    "fetch_window",
    "graph_head",
    "link",
    "marker",
    "marker_event",
    "marker_page",
    "mirror_position",
    "record",
    "record_cite",
    "revision",
    "revision_file",
    "schema_migration",
    "source_declaration",
    "source_record",
];

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A name no other test of any run on the same server uses.
pub(super) fn unique(label: &str) -> String {
    let name = format!(
        "ctx_test_{}_{}_{label}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    name.chars().take(63).collect()
}

/// Writes past the test harness's capture, so a skip shows in the run's output.
fn say(line: &str) {
    let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
}

/// The URL of the test server, or `None` once the skip is said. Under `CI` a missing URL
/// fails the test.
fn server_url(test: &str) -> Result<Option<String>> {
    match std::env::var("CTX_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Ok(Some(url)),
        _ => {
            ensure!(
                std::env::var_os("CI").is_none(),
                "CTX_TEST_DATABASE_URL is unset: CI starts the test Postgres with \
                 scripts/test-pg, and no Postgres test may pass there by skipping"
            );
            say(&format!(
                "skipped: CTX_TEST_DATABASE_URL is unset (db_migrate::{test})"
            ));
            Ok(None)
        }
    }
}

/// The parts of a `postgres://user:password@host:port/database?options` URL.
#[derive(Clone)]
pub(super) struct Url {
    pub(super) scheme: String,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) options: String,
    pub(super) database: String,
    pub(super) userinfo: String,
}

impl Url {
    fn parse(url: &str) -> Result<Self> {
        let (scheme, rest) = url.split_once("://").context("the URL has no scheme")?;
        let (authority, path) = rest.split_once('/').context("the URL names no database")?;
        let (userinfo, hostport) = authority
            .rsplit_once('@')
            .context("the URL names no user")?;
        let (host, port) = hostport.rsplit_once(':').context("the URL names no port")?;
        let (database, options) = path.split_once('?').unwrap_or((path, ""));
        Ok(Self {
            scheme: scheme.to_owned(),
            host: host.to_owned(),
            port: port.parse().context("the URL's port is not a number")?,
            options: options.to_owned(),
            database: database.to_owned(),
            userinfo: userinfo.to_owned(),
        })
    }

    pub(super) fn render(&self) -> String {
        let options = if self.options.is_empty() {
            String::new()
        } else {
            format!("?{}", self.options)
        };
        format!(
            "{}://{}@{}:{}/{}{options}",
            self.scheme, self.userinfo, self.host, self.port, self.database
        )
    }

    pub(super) fn with_user(&self, user: &str, password: Option<&str>) -> String {
        Self {
            userinfo: password.map_or_else(|| user.to_owned(), |p| format!("{user}:{p}")),
            ..self.clone()
        }
        .render()
    }

    pub(super) fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// A password no other test user has: the hex SHA-256 of sixteen random bytes.
fn random_hex() -> Result<String> {
    let mut bytes = [0_u8; 16];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut bytes)?;
    Ok(ctx_memory::protocol::sha256_hex(&bytes))
}

/// One test's own database on the test server, and the users it made; both are dropped with it.
pub(super) struct TestDb {
    server: Url,
    pub(super) name: String,
    users: Vec<String>,
}

impl TestDb {
    pub(super) fn new(test: &str) -> Result<Option<Self>> {
        let Some(url) = server_url(test)? else {
            return Ok(None);
        };
        let server = Url::parse(&url)?;
        let name = unique("db");
        let admin = Db::connect(&url, Password::InUrl, None)?;
        admin.blocking(|client| client.batch_execute(&format!("CREATE DATABASE {name}")))?;
        Ok(Some(Self {
            server,
            name,
            users: Vec::new(),
        }))
    }

    /// This database on the test server, as the server's own administrator.
    pub(super) fn database(&self) -> Url {
        Url {
            database: self.name.clone(),
            ..self.server.clone()
        }
    }

    /// The URL of [`TestDb::database`].
    pub(super) fn url(&self) -> String {
        self.database().render()
    }

    /// A connection as `user`, signed in with `password`.
    pub(super) fn signed_in(&self, user: &str, password: &str) -> Result<Db> {
        Db::connect(
            &self.database().with_user(user, Some(password)),
            Password::InUrl,
            None,
        )
    }

    pub(super) fn admin(&self) -> Result<Db> {
        Db::connect(&self.url(), Password::InUrl, None)
    }

    /// Makes a user that signs in with a password and holds no role; returns its name and its
    /// password.
    pub(super) fn user(&mut self, label: &str) -> Result<(String, String)> {
        let name = unique(label);
        let password = self.user_named(&name)?;
        Ok((name, password))
    }

    /// Makes a user named `name` exactly, which signs in with the password this returns.
    pub(super) fn user_named(&mut self, name: &str) -> Result<String> {
        let password = random_hex()?;
        self.admin()?.blocking(|client| {
            client.batch_execute(&format!(
                "CREATE ROLE {} LOGIN PASSWORD '{password}'",
                quoted(name)
            ))
        })?;
        self.users.push(name.to_owned());
        Ok(password)
    }

    /// Makes a role that signs in to nothing, a group other roles belong to.
    pub(super) fn group(&mut self, label: &str) -> Result<String> {
        let name = unique(label);
        self.admin()?
            .blocking(|client| client.batch_execute(&format!("CREATE ROLE {name} NOLOGIN")))?;
        self.users.push(name.clone());
        Ok(name)
    }

    /// A user that holds `role` alone, granted through `ctx db migrate --grant`, and a
    /// connection as it.
    pub(super) fn as_role(&mut self, role: &str) -> Result<Db> {
        let (user, password) = self.user(role)?;
        succeeded(&self.ctx(&["db", "migrate", "--grant", &format!("{role}={user}")])?)
            .with_context(|| format!("granting {role}"))?;
        self.signed_in(&user, &password)
    }

    /// Runs `ctx` with this database as `CTX_DATABASE_URL`.
    pub(super) fn ctx(&self, arguments: &[&str]) -> Result<Output> {
        ctx_with(&self.url(), &[], arguments)
    }

    /// Applies this release's migrations as the administrator.
    pub(super) fn migrate(&self) -> Result<()> {
        ensure!(migrate::migrate(&self.admin()?, &[], &[])? == SCHEMA);
        Ok(())
    }

    /// Two revisions (a load and a configuration copy), the graph head, a record of each origin,
    /// the configuration state, the marker, its page, a mirror position and a window: what the
    /// role tests write beside.
    pub(super) fn seed(&self) -> Result<()> {
        self.admin()?.blocking(|client| {
            client.batch_execute(&format!(
                "INSERT INTO revision (id, author_name, author_email, kind, subject)
                   VALUES (1, 'Example Person', 'person@example.com', 'load', 'load');
                 {config};
                 INSERT INTO graph_head (revision_id) VALUES (1);
                 {server}; {reviewed}; {entities};
                 INSERT INTO config_state (git_commit) VALUES ('c1');
                 INSERT INTO marker (body) VALUES ('{{\"window\": \"w1\"}}');
                 INSERT INTO marker_page (body) VALUES ('{{\"window\": \"w1\"}}');
                 INSERT INTO mirror_position (branch, revision_id, git_commit) VALUES ('main', 1, 'c1');
                 INSERT INTO fetch_window (id, generated_at) VALUES ('w1', now());",
                config = revision(CONFIG_REVISION, "config"),
                server = record("notes/server.md", "server", 1),
                reviewed = record("rules.md", "reviewed", 1),
                entities = record("people/example.md", "entities", 1),
            ))
        })
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let dropped = Db::connect(&self.server.render(), Password::InUrl, None).and_then(|admin| {
            admin.blocking(|client| {
                client.batch_execute(&format!(
                    "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                    self.name
                ))?;
                for user in &self.users {
                    client.batch_execute(&format!("DROP ROLE IF EXISTS {}", quoted(user)))?;
                }
                Ok(())
            })
        });
        if let Err(error) = dropped {
            say(&format!("dropping test database {}: {error:#}", self.name));
        }
    }
}

/// Runs `f` while no other test of this binary edits memberships.
///
/// A grant or a revoke locks its role, and roles belong to the whole server, so two tests'
/// transactions can each hold a role the other waits for. Where one of them waits in a test's
/// own polling loop rather than on a lock, Postgres sees no cycle and neither run gives way.
pub(super) fn editing_memberships<T>(f: impl FnOnce() -> T) -> T {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _held = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _holder = Holder::enter();
    f()
}

/// The thread that holds the membership lock, if one does.
static HOLDER: std::sync::Mutex<Option<std::thread::ThreadId>> = std::sync::Mutex::new(None);

/// Names the current thread as the lock's holder until it is dropped, a panic included.
struct Holder;

impl Holder {
    fn enter() -> Self {
        *HOLDER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::thread::current().id());
        Self
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        *HOLDER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// The thread that holds the membership lock now, if one does.
fn membership_lock_holder() -> Option<std::thread::ThreadId> {
    *HOLDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs `ctx` with `url` as `CTX_DATABASE_URL` and `environment` beside it. Every `ctx db
/// migrate` run waits for every other test's membership edits: the command line takes a grant
/// as `--grant ROLE=USER` or as `--grant=ROLE=USER`, and its global flags between `db` and
/// `migrate`, so the lock goes with the command, not with one spelling of it.
pub(super) fn ctx_with(
    url: &str,
    environment: &[(&str, &str)],
    arguments: &[&str],
) -> Result<Output> {
    let membership = arguments.contains(&"migrate");
    let run = || {
        support::binary()
            .args(arguments)
            .env("CTX_DATABASE_URL", url)
            .env_remove("CTX_DATABASE_PASSWORD")
            .env_remove("CTX_DATABASE_CA")
            .env_remove("CTX_MEMORY")
            .env_remove("CTX_SERVER")
            .envs(environment.iter().copied())
            .output()
            .context("running ctx")
    };
    if membership {
        editing_memberships(run)
    } else {
        run()
    }
}

/// The command line reads `--grant=ROLE=USER` as well as `--grant ROLE=USER`, and takes its
/// global flags, such as `--json`, between `db` and `migrate` too, so a run spelt any of these
/// ways must wait for every other test's membership edits.
#[test]
fn every_spelling_of_a_migrate_run_takes_the_membership_lock() -> Result<()> {
    for arguments in [
        &["db", "migrate", "--grant=ctx_reader=someone"][..],
        &["db", "migrate", "--revoke=ctx_reader=someone"][..],
        &["db", "--json", "migrate", "--grant=ctx_reader=someone"][..],
    ] {
        let spelling = arguments.join(" ");
        // A listener that accepts the run's connection and says nothing: once it has the
        // connection the run is under way, and it stays so while the test reads the lock.
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!("postgres://someone@{}/db", listener.local_addr()?);
        let run = std::thread::spawn(move || ctx_with(&url, &[], arguments));
        let runner = run.thread().id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let connection = loop {
            match listener.accept() {
                Ok((connection, _)) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    ensure!(
                        !run.is_finished(),
                        "{spelling}: the run ended before it connected"
                    );
                    ensure!(
                        std::time::Instant::now() < deadline,
                        "{spelling}: the run did not connect within 600 s"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => return Err(error.into()),
            }
        };
        let holder = membership_lock_holder();
        drop(connection);
        drop(listener);
        run.join()
            .map_err(|_| anyhow::anyhow!("{spelling}: the run panicked"))??;
        assert_eq!(
            holder,
            Some(runner),
            "{spelling}: the run went ahead without the membership lock"
        );
    }
    Ok(())
}

/// An insert of a record at `path` of `origin`, written by revision `revision`.
pub(super) fn record(path: &str, origin: &str, revision: i64) -> String {
    format!(
        "INSERT INTO record (path, raw, sha256, origin, revision_id, derive_version, frontmatter,
                             s_title, s_quote, s_statement, s_aliases, s_attributes, s_body)
           VALUES ('{path}', 'text of {path}', '\\x00', '{origin}', {revision}, {DERIVE_VERSION},
                   '{{}}', '', '', '', '', '', '')"
    )
}

/// An insert of a revision of `kind` with id `id`.
pub(super) fn revision(id: i64, kind: &str) -> String {
    format!(
        "INSERT INTO revision (id, author_name, author_email, kind, subject)
           VALUES ({id}, 'Example Person', 'person@example.com', '{kind}', 'a change')"
    )
}

/// Runs `sql` and returns how many rows it changed; fails the test when Postgres refuses it.
pub(super) fn allowed(db: &Db, sql: &str) -> Result<u64> {
    db.blocking(|client| client.execute(sql, &[]))
        .with_context(|| format!("expected Postgres to take: {sql}"))
}

/// Fails the test unless Postgres refuses `sql` for want of a privilege or a row level policy.
pub(super) fn refused(db: &Db, sql: &str) -> Result<()> {
    match db.blocking(|client| client.execute(sql, &[])) {
        Ok(rows) => bail!("expected Postgres to refuse, and it changed {rows} rows: {sql}"),
        Err(error) => {
            ensure!(
                refused_privilege(&error),
                "expected a refused privilege for {sql}, got {error:#}"
            );
            Ok(())
        }
    }
}

/// Whether Postgres refused for want of a privilege or a row level policy.
pub(super) fn refused_privilege(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<tokio_postgres::Error>())
        .and_then(tokio_postgres::Error::code)
        == Some(&SqlState::INSUFFICIENT_PRIVILEGE)
}

/// Runs `sql` in a transaction that is rolled back, so it leaves nothing behind.
pub(super) fn rolled_back(db: &Db, sql: &str) -> Result<u64> {
    db.blocking(|client| {
        // A transaction dropped before its commit rolls back.
        client.transaction()?.execute(sql, &[])
    })
}

/// The id of the configuration copy [`TestDb::seed`] writes.
pub(super) const CONFIG_REVISION: i64 = 50;

/// A SQL identifier in double quotes.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub(super) fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// What a `ctx` run that passed wrote to standard output; a run that failed fails the test
/// with its standard error.
pub(super) fn succeeded(output: &Output) -> Result<String> {
    ensure!(output.status.success(), "{}", stderr(output));
    Ok(stdout(output))
}

/// The text of the first column of every row `sql` returns.
pub(super) fn names(
    db: &Db,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<BTreeSet<String>> {
    db.blocking(|client| {
        Ok(client
            .query(sql, params)?
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect())
    })
}

/// The roles `user` is a member of, by name.
pub(super) fn memberships(db: &Db, user: &str) -> Result<BTreeSet<String>> {
    names(
        db,
        "SELECT r.rolname FROM pg_auth_members m
           JOIN pg_roles r ON r.oid = m.roleid
           JOIN pg_roles u ON u.oid = m.member
          WHERE u.rolname = $1",
        &[&user],
    )
}

/// Whether a connection of `db` is TLS.
pub(super) fn encrypted(db: &Db) -> Result<bool> {
    db.blocking(|client| {
        Ok(client
            .query_one(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )?
            .get(0))
    })
}

/// An insert of a link from the record at `source`, at `ordinal`, to the record at `target`.
pub(super) fn link_row(source: &str, ordinal: i32, target: &str) -> String {
    format!(
        "INSERT INTO link (source_id, ordinal, target_text, target_id)
           SELECT s.id, {ordinal}, 'first', t.id FROM record s, record t
            WHERE s.path = '{source}' AND t.path = '{target}'"
    )
}
