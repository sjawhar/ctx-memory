//! `ctx db migrate` and `ctx db status` against the test Postgres that `scripts/test-pg` starts,
//! and the grants of each group role, each tried as a user that holds that role alone.
//!
//! Every test makes a database of its own on the server `CTX_TEST_DATABASE_URL` names. Without
//! that variable a test prints `skipped: CTX_TEST_DATABASE_URL is unset` and passes, but under
//! `CI` it fails, so no Postgres test passes in CI by skipping.

mod support;

use std::collections::BTreeSet;
use std::io::Write as _;
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{bail, ensure, Context as _, Result};
use ctx_memory::db::migrate::{self, Migration};
use ctx_memory::db::{Db, Password, DERIVE_VERSION, ROLES};
use regex::Regex;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;

use support::fake_http::FakeHttp;

/// The number of migrations this release holds.
const SCHEMA: u32 = 4;

/// The tables the migrations and `ctx db migrate` itself make.
const TABLES: [&str; 17] = [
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
fn unique(label: &str) -> String {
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
struct Url {
    scheme: String,
    host: String,
    port: u16,
    options: String,
    database: String,
    userinfo: String,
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

    fn render(&self) -> String {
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

    fn with_user(&self, user: &str, password: Option<&str>) -> String {
        Self {
            userinfo: password.map_or_else(|| user.to_owned(), |p| format!("{user}:{p}")),
            ..self.clone()
        }
        .render()
    }

    fn address(&self) -> String {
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
struct TestDb {
    server: Url,
    name: String,
    users: Vec<String>,
}

impl TestDb {
    fn new(test: &str) -> Result<Option<Self>> {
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
    fn database(&self) -> Url {
        Url {
            database: self.name.clone(),
            ..self.server.clone()
        }
    }

    /// The URL of [`TestDb::database`].
    fn url(&self) -> String {
        self.database().render()
    }

    /// A connection as `user`, signed in with `password`.
    fn signed_in(&self, user: &str, password: &str) -> Result<Db> {
        Db::connect(
            &self.database().with_user(user, Some(password)),
            Password::InUrl,
            None,
        )
    }

    fn admin(&self) -> Result<Db> {
        Db::connect(&self.url(), Password::InUrl, None)
    }

    /// Makes a user that signs in with a password and holds no role; returns its name and its
    /// password.
    fn user(&mut self, label: &str) -> Result<(String, String)> {
        let name = unique(label);
        let password = self.user_named(&name)?;
        Ok((name, password))
    }

    /// Makes a user named `name` exactly, which signs in with the password this returns.
    fn user_named(&mut self, name: &str) -> Result<String> {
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
    fn group(&mut self, label: &str) -> Result<String> {
        let name = unique(label);
        self.admin()?
            .blocking(|client| client.batch_execute(&format!("CREATE ROLE {name} NOLOGIN")))?;
        self.users.push(name.clone());
        Ok(name)
    }

    /// A user that holds `role` alone, granted through `ctx db migrate --grant`, and a
    /// connection as it.
    fn as_role(&mut self, role: &str) -> Result<Db> {
        let (user, password) = self.user(role)?;
        succeeded(&self.ctx(&["db", "migrate", "--grant", &format!("{role}={user}")])?)
            .with_context(|| format!("granting {role}"))?;
        self.signed_in(&user, &password)
    }

    /// Runs `ctx` with this database as `CTX_DATABASE_URL`.
    fn ctx(&self, arguments: &[&str]) -> Result<Output> {
        ctx_with(&self.url(), &[], arguments)
    }

    /// Applies this release's migrations as the administrator.
    fn migrate(&self) -> Result<()> {
        ensure!(migrate::migrate(&self.admin()?, &[], &[])? == SCHEMA);
        Ok(())
    }

    /// Two revisions (a load and a configuration copy), the graph head, a record of each origin,
    /// the configuration state, the marker, its page, a mirror position and a window: what the
    /// role tests write beside.
    fn seed(&self) -> Result<()> {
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

/// Runs `ctx` with `url` as `CTX_DATABASE_URL` and `environment` beside it.
fn ctx_with(url: &str, environment: &[(&str, &str)], arguments: &[&str]) -> Result<Output> {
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
}

/// An insert of a record at `path` of `origin`, written by revision `revision`.
fn record(path: &str, origin: &str, revision: i64) -> String {
    format!(
        "INSERT INTO record (path, raw, sha256, origin, revision_id, derive_version, frontmatter,
                             s_title, s_quote, s_statement, s_aliases, s_attributes, s_body)
           VALUES ('{path}', 'text of {path}', '\\x00', '{origin}', {revision}, {DERIVE_VERSION},
                   '{{}}', '', '', '', '', '', '')"
    )
}

/// An insert of a revision of `kind` with id `id`.
fn revision(id: i64, kind: &str) -> String {
    format!(
        "INSERT INTO revision (id, author_name, author_email, kind, subject)
           VALUES ({id}, 'Example Person', 'person@example.com', '{kind}', 'a change')"
    )
}

/// Runs `sql` and returns how many rows it changed; fails the test when Postgres refuses it.
fn allowed(db: &Db, sql: &str) -> Result<u64> {
    db.blocking(|client| client.execute(sql, &[]))
        .with_context(|| format!("expected Postgres to take: {sql}"))
}

/// Fails the test unless Postgres refuses `sql` for want of a privilege or a row level policy.
fn refused(db: &Db, sql: &str) -> Result<()> {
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
fn refused_privilege(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<tokio_postgres::Error>())
        .and_then(tokio_postgres::Error::code)
        == Some(&SqlState::INSUFFICIENT_PRIVILEGE)
}

/// Runs `sql` in a transaction that is rolled back, so it leaves nothing behind.
fn rolled_back(db: &Db, sql: &str) -> Result<u64> {
    db.blocking(|client| {
        // A transaction dropped before its commit rolls back.
        client.transaction()?.execute(sql, &[])
    })
}

/// The id of the configuration copy [`TestDb::seed`] writes.
const CONFIG_REVISION: i64 = 50;

/// A SQL identifier in double quotes.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Every read and write a role could try, each labelled, against the rows [`TestDb::seed`]
/// writes. Each is a statement the database's owner may run, so a role refused it is refused
/// for want of a privilege or a policy, never for a mistake in the statement.
fn surface() -> Vec<(String, String)> {
    let mut statements: Vec<(String, String)> = Vec::new();
    for table in TABLES {
        statements.push((
            format!("read {table}"),
            format!("SELECT count(*) FROM {table}"),
        ));
        statements.push((
            format!("delete {table}"),
            format!("DELETE FROM {table} WHERE false"),
        ));
        statements.push((
            format!("truncate {table}"),
            format!("TRUNCATE {table} CASCADE"),
        ));
    }
    let window = |window: &str| {
        format!(
            "INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                        fetched_at, last_seen, json{columns})
               VALUES ('echo:surface', 'v1', 'echo', 'echo', 'main', 'echo:surface', now(), now(),
                       now(), '{{}}'{window})",
            columns = if window.is_empty() { "" } else { ", window_id" },
        )
    };
    let link = |source: &str, target: &str| {
        format!(
            "INSERT INTO link (source_id, ordinal, target_text, target_id)
               SELECT s.id, 9, 'surface', t.id FROM record s, record t
                WHERE s.path = '{source}' AND t.path = '{target}'"
        )
    };
    let cite = |path: &str| {
        format!(
            "INSERT INTO record_cite (record_id, pointer, thread_key)
               SELECT id, 'echo:surface', 'echo:surface' FROM record WHERE path = '{path}'"
        )
    };
    let file = |revision: i64| {
        format!(
            "INSERT INTO revision_file (revision_id, path, diff) VALUES ({revision}, 'surface.md', '')"
        )
    };
    let embedding = "INSERT INTO embedding (text_sha256, model, v)
                       VALUES ('\\x09', 'm', array_fill(0.5, ARRAY[3072])::vector)";
    for (label, sql) in [
        ("insert schema_migration", "INSERT INTO schema_migration (version, sha256) VALUES (99, 'x')".to_owned()),
        ("update schema_migration", "UPDATE schema_migration SET sha256 = sha256 WHERE false".to_owned()),
        ("insert revision of kind write", revision(90, "write")),
        ("insert revision of kind config", revision(91, "config")),
        ("update revision", "UPDATE revision SET subject = subject WHERE false".to_owned()),
        ("insert graph_head", "INSERT INTO graph_head (revision_id) VALUES (1) ON CONFLICT (one) DO NOTHING".to_owned()),
        ("update graph_head", "UPDATE graph_head SET revision_id = revision_id WHERE false".to_owned()),
        ("insert record of origin server", record("notes/surface.md", "server", 1)),
        ("insert record of origin reviewed", record("schemas/surface.json", "reviewed", 1)),
        ("update record", "UPDATE record SET raw = raw WHERE false".to_owned()),
        ("insert link of a reviewed record", link("rules.md", "notes/server.md")),
        ("insert link of a server record", link("notes/server.md", "rules.md")),
        ("update link", "UPDATE link SET target_text = target_text WHERE false".to_owned()),
        ("insert record_cite of a reviewed record", cite("rules.md")),
        ("insert record_cite of a server record", cite("notes/server.md")),
        ("update record_cite", "UPDATE record_cite SET thread_key = thread_key WHERE false".to_owned()),
        ("insert revision_file of a config revision", file(CONFIG_REVISION)),
        ("insert revision_file of a load revision", file(1)),
        ("update revision_file", "UPDATE revision_file SET diff = diff WHERE false".to_owned()),
        ("insert config_file", "INSERT INTO config_file (path, raw, revision_id) VALUES ('ctx.toml', '', 1)".to_owned()),
        ("update config_file", "UPDATE config_file SET raw = raw WHERE false".to_owned()),
        ("insert config_state", "INSERT INTO config_state (git_commit) VALUES ('c') ON CONFLICT (one) DO NOTHING".to_owned()),
        ("insert config_state with fenced_by", "INSERT INTO config_state (git_commit, fenced_by) VALUES ('c', 'f') ON CONFLICT (one) DO NOTHING".to_owned()),
        ("insert config_state with restoring", "INSERT INTO config_state (git_commit, restoring) VALUES ('c', true) ON CONFLICT (one) DO NOTHING".to_owned()),
        ("update config_state git_commit", "UPDATE config_state SET git_commit = git_commit WHERE false".to_owned()),
        ("update config_state blocked", "UPDATE config_state SET blocked = blocked WHERE false".to_owned()),
        ("update config_state fenced_by", "UPDATE config_state SET fenced_by = fenced_by WHERE false".to_owned()),
        ("update config_state restoring", "UPDATE config_state SET restoring = restoring WHERE false".to_owned()),
        ("insert mirror_position", "INSERT INTO mirror_position (branch, revision_id, git_commit) VALUES ('surface', 1, 'c')".to_owned()),
        ("update mirror_position", "UPDATE mirror_position SET git_commit = git_commit WHERE false".to_owned()),
        ("insert marker", "INSERT INTO marker (body) VALUES ('{}') ON CONFLICT (one) DO NOTHING".to_owned()),
        ("update marker", "UPDATE marker SET body = body WHERE false".to_owned()),
        ("insert marker_page", "INSERT INTO marker_page (body) VALUES ('{}') ON CONFLICT (one) DO NOTHING".to_owned()),
        ("update marker_page", "UPDATE marker_page SET body = body WHERE false".to_owned()),
        ("insert marker_event", "INSERT INTO marker_event (caller, route, body) VALUES ('c', 'r', '{}')".to_owned()),
        ("update marker_event", "UPDATE marker_event SET body = body WHERE false".to_owned()),
        ("insert fetch_window", "INSERT INTO fetch_window (id, generated_at) VALUES ('w9', now())".to_owned()),
        ("update fetch_window", "UPDATE fetch_window SET generated_at = generated_at WHERE false".to_owned()),
        ("insert source_record without a window", window("")),
        ("insert source_record in a window", window(", 'w1'")),
        ("update source_record last_seen", "UPDATE source_record SET last_seen = last_seen WHERE false".to_owned()),
        ("update source_record json", "UPDATE source_record SET json = json WHERE false".to_owned()),
        ("insert source_declaration", "INSERT INTO source_declaration (source, verbatim) VALUES ('echo', true)".to_owned()),
        ("update source_declaration", "UPDATE source_declaration SET verbatim = verbatim WHERE false".to_owned()),
        ("insert embedding", embedding.to_owned()),
        ("update embedding", "UPDATE embedding SET model = model WHERE false".to_owned()),
        ("next revision id", "SELECT nextval('revision_id_seq')".to_owned()),
        ("set revision id", "SELECT setval('revision_id_seq', 1000)".to_owned()),
    ] {
        statements.push((label.to_owned(), sql));
    }
    statements
}

/// The reads of every table, which each of the four roles a workload signs in with holds.
fn reads() -> Vec<String> {
    TABLES.iter().map(|table| format!("read {table}")).collect()
}

/// Checks that `role` may run exactly the statements of [`surface`] that `allowed` labels and
/// is refused every other for want of a privilege or a policy. Each statement runs first as
/// the database's owner, so a statement that is wrong in itself fails the check instead of
/// passing as a refusal. Every statement is rolled back.
fn check_surface(owner: &Db, role: &Db, allowed: &[String]) -> Result<()> {
    let statements = surface();
    for label in allowed {
        ensure!(
            statements.iter().any(|(known, _)| known == label),
            "the surface has no statement labelled {label:?}"
        );
    }
    let mut wrong = Vec::new();
    for (label, sql) in &statements {
        rolled_back(owner, sql).with_context(|| format!("the owner could not run {label:?}"))?;
        let outcome = rolled_back(role, sql);
        match (allowed.contains(label), outcome) {
            (true, Ok(_)) => {}
            (true, Err(error)) => wrong.push(format!("{label}: refused: {error:#}")),
            (false, Ok(rows)) => wrong.push(format!("{label}: taken ({rows} rows)")),
            (false, Err(error)) if refused_privilege(&error) => {}
            (false, Err(error)) => wrong.push(format!("{label}: failed otherwise: {error:#}")),
        }
    }
    ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// The labels of [`surface`] that each group role may run.
fn may(role: &str) -> Vec<String> {
    let mut allowed: Vec<String> = match role {
        "ctx_writer" | "ctx_fetcher" | "ctx_syncer" | "ctx_reader" => reads(),
        "ctx_replayer" => ["config_file", "config_state", "mirror_position"]
            .iter()
            .map(|table| format!("read {table}"))
            .collect(),
        _ => ["marker", "marker_page", "mirror_position", "config_state"]
            .iter()
            .map(|table| format!("read {table}"))
            .collect(),
    };
    let writes: &[&str] = match role {
        "ctx_writer" => &[
            "insert revision of kind write",
            "insert revision of kind config",
            "insert graph_head",
            "update graph_head",
            "insert record of origin server",
            "insert record of origin reviewed",
            "update record",
            "delete record",
            "insert link of a reviewed record",
            "insert link of a server record",
            "update link",
            "delete link",
            "insert record_cite of a reviewed record",
            "insert record_cite of a server record",
            "update record_cite",
            "delete record_cite",
            "insert revision_file of a config revision",
            "insert revision_file of a load revision",
            "insert marker",
            "update marker",
            "insert marker_page",
            "update marker_page",
            "insert marker_event",
            "insert embedding",
            "insert source_record without a window",
            "next revision id",
        ],
        "ctx_fetcher" => &[
            "insert fetch_window",
            "insert source_record without a window",
            "insert source_record in a window",
            "update source_record last_seen",
            "insert source_declaration",
            "update source_declaration",
            "insert embedding",
        ],
        "ctx_syncer" => &[
            "insert revision of kind config",
            "insert graph_head",
            "update graph_head",
            "insert record of origin reviewed",
            "update record",
            "delete record",
            "insert link of a reviewed record",
            "update link",
            "delete link",
            "insert record_cite of a reviewed record",
            "update record_cite",
            "delete record_cite",
            "insert revision_file of a config revision",
            "insert config_file",
            "update config_file",
            "delete config_file",
            "insert config_state",
            "update config_state git_commit",
            "update config_state blocked",
            "insert mirror_position",
            "update mirror_position",
            "next revision id",
        ],
        "ctx_replayer" => &[
            "insert config_file",
            "update config_file",
            "delete config_file",
            "insert config_state",
            "update config_state git_commit",
            "update config_state blocked",
            "insert mirror_position",
            "update mirror_position",
        ],
        "ctx_restorer" => &[
            "next revision id",
            "set revision id",
            "update marker",
            "update marker_page",
            "update mirror_position",
            "update config_state restoring",
        ],
        _ => &[],
    };
    allowed.extend(writes.iter().map(|label| (*label).to_owned()));
    allowed
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// What a `ctx` run that passed wrote to standard output; a run that failed fails the test
/// with its standard error.
fn succeeded(output: &Output) -> Result<String> {
    ensure!(output.status.success(), "{}", stderr(output));
    Ok(stdout(output))
}

/// The text of the first column of every row `sql` returns.
fn names(db: &Db, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<BTreeSet<String>> {
    db.blocking(|client| {
        Ok(client
            .query(sql, params)?
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect())
    })
}

/// The roles `user` is a member of, by name.
fn memberships(db: &Db, user: &str) -> Result<BTreeSet<String>> {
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
fn encrypted(db: &Db) -> Result<bool> {
    db.blocking(|client| {
        Ok(client
            .query_one(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )?
            .get(0))
    })
}

#[test]
fn migrate_creates_every_table_once() -> Result<()> {
    let Some(db) = TestDb::new("migrate_creates_every_table_once")? else {
        return Ok(());
    };
    assert_eq!(
        succeeded(&db.ctx(&["db", "migrate"])?)?,
        format!("ctx db migrate: schema at {SCHEMA}\n")
    );

    let admin = db.admin()?;
    let applied = |admin: &Db| {
        admin.blocking(|client| {
            Ok(client
                .query("SELECT version, sha256, applied_at::text FROM schema_migration ORDER BY version", &[])?
                .iter()
                .map(|row| (row.get::<_, i32>(0), row.get::<_, String>(1), row.get::<_, String>(2)))
                .collect::<Vec<_>>())
        })
    };
    let once = applied(&admin)?;
    let versions: Vec<i32> = once.iter().map(|(version, _, _)| *version).collect();
    assert_eq!(versions, vec![1, 2, 3, 4]);

    let tables = names(
        &admin,
        "SELECT table_name::text FROM information_schema.tables
          WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
        &[],
    )?;
    assert_eq!(
        tables,
        TABLES.iter().map(|table| (*table).to_owned()).collect()
    );

    let bm25 = names(
        &admin,
        "SELECT i.relname::text FROM pg_index x
           JOIN pg_class i ON i.oid = x.indexrelid
           JOIN pg_am a ON a.oid = i.relam
          WHERE a.amname = 'bm25'",
        &[],
    )?;
    let fields = [
        "title",
        "quote",
        "statement",
        "aliases",
        "attributes",
        "body",
    ];
    assert_eq!(
        bm25,
        fields
            .iter()
            .map(|field| format!("record_s_{field}_bm25"))
            .collect()
    );
    let extensions = names(&admin, "SELECT extname::text FROM pg_extension", &[])?;
    for extension in ["vector", "pg_textsearch", "unaccent"] {
        assert!(
            extensions.contains(extension),
            "no extension {extension}: {extensions:?}"
        );
    }

    assert_eq!(
        succeeded(&db.ctx(&["db", "migrate"])?)?,
        format!("ctx db migrate: schema at {SCHEMA}\n")
    );
    assert_eq!(
        applied(&admin)?,
        once,
        "the second run applied a migration again"
    );
    Ok(())
}

/// The search configuration folds accents as FTS5's tokenizer does, and each of the six BM25
/// indexes scores its own field through it.
#[test]
fn each_search_index_finds_a_word_without_its_accent() -> Result<()> {
    let Some(db) = TestDb::new("each_search_index_finds_a_word_without_its_accent")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let admin = db.admin()?;
    for field in [
        "title",
        "quote",
        "statement",
        "aliases",
        "attributes",
        "body",
    ] {
        // The accented word only in this field of one record, and nowhere else.
        allowed(
            &admin,
            "UPDATE record SET s_title = '', s_quote = '', s_statement = '', s_aliases = '',
                               s_attributes = '', s_body = ''",
        )?;
        allowed(
            &admin,
            &format!("UPDATE record SET s_{field} = 'Café plan' WHERE path = 'notes/server.md'"),
        )?;
        let scores: Vec<(String, f64)> = admin.blocking(|client| {
            client
                .query(
                    &format!(
                        "SELECT path, s_{field} <@> to_bm25query('cafe', 'record_s_{field}_bm25')
                           FROM record ORDER BY 2, path"
                    ),
                    &[],
                )?
                .iter()
                .map(|row| Ok((row.try_get::<_, String>(0)?, row.try_get::<_, f64>(1)?)))
                .collect()
        })?;
        let (best, score) = scores.first().context("no record scored")?;
        assert_eq!(best, "notes/server.md", "{field}: {scores:?}");
        assert!(
            *score < 0.0,
            "{field}: BM25 scores a match below 0: {scores:?}"
        );
        assert!(
            scores.iter().skip(1).all(|(_, other)| *other == 0.0),
            "{field}: only the accented field matches: {scores:?}"
        );
    }
    Ok(())
}

#[test]
fn a_changed_migration_file_is_refused() -> Result<()> {
    let Some(db) = TestDb::new("a_changed_migration_file_is_refused")? else {
        return Ok(());
    };
    let admin = db.admin()?;
    assert_eq!(migrate::migrate(&admin, &[], &[])?, SCHEMA);

    let mut edited: Vec<Migration> = migrate::embedded();
    let second = edited.get_mut(1).context("no second migration")?;
    second
        .sql
        .push_str("\n-- an edit after the migration was applied\n");
    let error = migrate::migrate_with(&admin, &edited, &[], &[])
        .err()
        .context("an edited applied migration was taken")?;
    let message = format!("{error:#}");
    assert!(
        message.contains("migration 2 (0002_sources.sql)") && message.contains("changed"),
        "{message}"
    );

    // Control: the same copy without the edit is taken, so the edit is what was refused.
    assert_eq!(
        migrate::migrate_with(&admin, &migrate::embedded(), &[], &[])?,
        SCHEMA
    );
    Ok(())
}

#[test]
fn grant_makes_a_user_a_member_and_revoke_removes_it() -> Result<()> {
    let Some(mut db) = TestDb::new("grant_makes_a_user_a_member_and_revoke_removes_it")? else {
        return Ok(());
    };
    let (user, password) = db.user("member")?;
    let granted = db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={user}"),
        "--grant",
        &format!("ctx_writer={user}"),
    ])?;
    assert_eq!(
        succeeded(&granted)?,
        format!("ctx db migrate: schema at {SCHEMA}; granted ctx_reader to {user}; granted ctx_writer to {user}\n")
    );
    let admin = db.admin()?;
    assert_eq!(
        memberships(&admin, &user)?,
        BTreeSet::from(["ctx_reader".to_owned(), "ctx_writer".to_owned()])
    );
    let signed_in = db.signed_in(&user, &password)?;
    allowed(&signed_in, "SELECT count(*) FROM record")?;

    let revoked = db.ctx(&[
        "db",
        "migrate",
        "--revoke",
        &format!("ctx_writer={user}"),
        "--revoke",
        &format!("ctx_reader={user}"),
    ])?;
    assert_eq!(
        succeeded(&revoked)?,
        format!("ctx db migrate: schema at {SCHEMA}; revoked ctx_writer from {user}; revoked ctx_reader from {user}\n")
    );
    assert!(memberships(&admin, &user)?.is_empty());
    refused(&signed_in, "SELECT count(*) FROM record")?;
    Ok(())
}

#[test]
fn a_revoke_of_a_role_the_user_lacks_is_no_error() -> Result<()> {
    let Some(mut db) = TestDb::new("a_revoke_of_a_role_the_user_lacks_is_no_error")? else {
        return Ok(());
    };
    let (user, _) = db.user("lacks")?;
    let revoked = db.ctx(&["db", "migrate", "--revoke", &format!("ctx_restorer={user}")])?;
    assert_eq!(
        succeeded(&revoked)?,
        format!("ctx db migrate: schema at {SCHEMA}; revoked ctx_restorer from {user}\n")
    );
    assert!(memberships(&db.admin()?, &user)?.is_empty());

    // A user that does not exist holds no membership either.
    let nobody = unique("nobody");
    let revoked = db.ctx(&[
        "db",
        "migrate",
        "--revoke",
        &format!("ctx_restorer={nobody}"),
    ])?;
    assert_eq!(
        succeeded(&revoked)?,
        format!("ctx db migrate: schema at {SCHEMA}; revoked ctx_restorer from {nobody}\n")
    );
    Ok(())
}

#[test]
fn a_grant_of_an_unknown_role_is_refused() -> Result<()> {
    let Some(mut db) = TestDb::new("a_grant_of_an_unknown_role_is_refused")? else {
        return Ok(());
    };
    let (user, _) = db.user("unknown")?;
    for flag in ["--grant", "--revoke"] {
        let refused = db.ctx(&["db", "migrate", flag, &format!("cloudsqlsuperuser={user}")])?;
        assert_eq!(
            refused.status.code(),
            Some(2),
            "{flag}: {}",
            stdout(&refused)
        );
        let message = stderr(&refused);
        assert!(
            message.contains("cloudsqlsuperuser is not one of the roles ctx db migrate grants")
                && ROLES.iter().all(|role| message.contains(role)),
            "{flag}: {message}"
        );
    }
    // The refusal comes before anything is applied.
    let schema: bool = db.admin()?.blocking(|client| {
        Ok(client
            .query_one("SELECT to_regclass('schema_migration') IS NOT NULL", &[])?
            .get(0))
    })?;
    assert!(!schema, "a refused grant applied the migrations");
    assert!(memberships(&db.admin()?, &user)?.is_empty());
    Ok(())
}

/// Whether the database holds the migration record.
fn has_ledger(db: &Db) -> Result<bool> {
    db.blocking(|client| {
        Ok(client
            .query_one("SELECT to_regclass('schema_migration') IS NOT NULL", &[])?
            .try_get(0)?)
    })
}

#[test]
fn the_library_refuses_an_unknown_role() -> Result<()> {
    let Some(mut db) = TestDb::new("the_library_refuses_an_unknown_role")? else {
        return Ok(());
    };
    let (user, _) = db.user("library")?;
    let admin = db.admin()?;
    // pg_monitor exists on every server, so only ctx's own check can refuse it.
    let unknown = vec![("pg_monitor".to_owned(), user.clone())];
    for (grants, revokes) in [(unknown.clone(), Vec::new()), (Vec::new(), unknown)] {
        let error = migrate::migrate(&admin, &grants, &revokes)
            .err()
            .context("migrate took a role outside the six")?;
        let message = format!("{error:#}");
        assert!(
            message.contains("pg_monitor is not one of the roles ctx db migrate grants"),
            "{message}"
        );
    }
    assert!(
        !has_ledger(&admin)?,
        "a refused grant applied the migrations"
    );
    assert!(memberships(&admin, &user)?.is_empty());

    // Control: one of the six is granted.
    migrate::migrate(&admin, &[("ctx_reader".to_owned(), user.clone())], &[])?;
    assert_eq!(
        memberships(&admin, &user)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    Ok(())
}

#[test]
fn membership_edits_roll_back_after_a_later_failure() -> Result<()> {
    let Some(mut db) = TestDb::new("membership_edits_roll_back_after_a_later_failure")? else {
        return Ok(());
    };
    db.migrate()?;
    let (user, _) = db.user("rollback")?;
    let nobody = unique("nobody");
    let failed = db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={user}"),
        "--grant",
        &format!("ctx_writer={nobody}"),
    ])?;
    assert_eq!(failed.status.code(), Some(2), "{}", stdout(&failed));
    assert!(
        stderr(&failed).contains(&format!("granting ctx_writer to {nobody}")),
        "{}",
        stderr(&failed)
    );
    assert!(
        memberships(&db.admin()?, &user)?.is_empty(),
        "the first grant stayed after the second failed"
    );

    // Control: the first grant alone is taken.
    succeeded(&db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={user}")])?)?;
    assert_eq!(
        memberships(&db.admin()?, &user)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    Ok(())
}

#[test]
fn rejects_overlong_membership_without_changing_prefix_user() -> Result<()> {
    let Some(mut db) = TestDb::new("rejects_overlong_membership_without_changing_prefix_user")?
    else {
        return Ok(());
    };
    db.migrate()?;
    // Postgres keeps the first 63 bytes of a longer name, so the longer name would reach this
    // user.
    let mut prefix = unique("prefix");
    while prefix.len() < 63 {
        prefix.push('x');
    }
    db.user_named(&prefix)?;
    let longer = format!("{prefix}y");
    let admin = db.admin()?;
    let long_grant = [("ctx_reader".to_owned(), longer.clone())];

    let error = migrate::migrate(&admin, &long_grant, &[])
        .err()
        .context("a 64-byte user name was granted a role")?;
    assert!(format!("{error:#}").contains("1 to 63 bytes"), "{error:#}");
    assert!(memberships(&admin, &prefix)?.is_empty());

    migrate::migrate(&admin, &[("ctx_reader".to_owned(), prefix.clone())], &[])?;
    let error = migrate::migrate(&admin, &[], &long_grant)
        .err()
        .context("a 64-byte user name had a role revoked")?;
    assert!(format!("{error:#}").contains("1 to 63 bytes"), "{error:#}");
    let refused = db.ctx(&["db", "migrate", "--revoke", &format!("ctx_reader={longer}")])?;
    assert_eq!(refused.status.code(), Some(2), "{}", stdout(&refused));
    assert!(
        stderr(&refused).contains("1 to 63 bytes"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(
        memberships(&admin, &prefix)?,
        BTreeSet::from(["ctx_reader".to_owned()]),
        "a refused name changed the user its first 63 bytes name"
    );
    Ok(())
}

#[test]
fn quoted_user_membership_round_trip() -> Result<()> {
    let Some(mut db) = TestDb::new("quoted_user_membership_round_trip")? else {
        return Ok(());
    };
    db.migrate()?;
    let name = format!("{} has \"quotes\" and spaces", unique("odd"));
    db.user_named(&name)?;
    let (bystander, _) = db.user("bystander")?;
    let admin = db.admin()?;

    let granted = db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={name}")])?;
    assert_eq!(
        succeeded(&granted)?,
        format!("ctx db migrate: schema at {SCHEMA}; granted ctx_reader to {name}\n")
    );
    assert_eq!(
        memberships(&admin, &name)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    assert!(memberships(&admin, &bystander)?.is_empty());

    succeeded(&db.ctx(&["db", "migrate", "--revoke", &format!("ctx_reader={name}")])?)?;
    assert!(memberships(&admin, &name)?.is_empty());
    Ok(())
}

#[test]
fn a_revoke_takes_a_role_granted_by_several_grantors() -> Result<()> {
    let Some(mut db) = TestDb::new("a_revoke_takes_a_role_granted_by_several_grantors")? else {
        return Ok(());
    };
    db.migrate()?;
    // The user first, so it is dropped before the role that granted it a membership.
    let (user, _) = db.user("twice")?;
    let grantor = db.group("grantor")?;
    let admin = db.admin()?;
    admin.blocking(|client| {
        client.batch_execute(&format!(
            "GRANT ctx_reader TO {grantor} WITH ADMIN OPTION;
             GRANT ctx_reader TO {user} GRANTED BY {grantor};
             GRANT ctx_reader TO {user};"
        ))
    })?;
    let grants = |admin: &Db| -> Result<i64> {
        admin.blocking(|client| {
            Ok(client
                .query_one(
                    "SELECT count(*) FROM pg_auth_members m
                       JOIN pg_roles r ON r.oid = m.roleid
                       JOIN pg_roles u ON u.oid = m.member
                      WHERE r.rolname = 'ctx_reader' AND u.rolname = $1",
                    &[&user],
                )?
                .try_get(0)?)
        })
    };
    assert_eq!(grants(&admin)?, 2, "the fixture gave two grants");
    succeeded(&db.ctx(&["db", "migrate", "--revoke", &format!("ctx_reader={user}")])?)?;
    assert_eq!(grants(&admin)?, 0, "a grant survived the revoke");
    Ok(())
}

#[test]
fn concurrent_migrations_with_repeatable_read_defaults() -> Result<()> {
    let Some(db) = TestDb::new("concurrent_migrations_with_repeatable_read_defaults")? else {
        return Ok(());
    };
    let admin = db.admin()?;
    admin.blocking(|client| {
        client.batch_execute(&format!(
            "ALTER DATABASE {} SET default_transaction_isolation = 'repeatable read'",
            db.name
        ))
    })?;
    // A migration that holds the lock long enough for the other run to wait for it.
    let migrations = vec![Migration {
        version: 1,
        name: "0001_raced.sql".to_owned(),
        sql: "CREATE TABLE raced (); SELECT pg_sleep(1);".to_owned(),
    }];
    let url = db.url();
    let results = db.admin()?.blocking(|client| {
        // Hold the lock while both runs start, so both wait for it and then take turns.
        let mut holder = client.transaction()?;
        holder.execute("SELECT pg_advisory_xact_lock($1)", &[&migrate::LOCK_KEY])?;
        let runs: Vec<_> = (0..2)
            .map(|_| {
                let url = url.clone();
                let migrations = migrations.clone();
                std::thread::spawn(move || -> Result<u32> {
                    migrate::migrate_with(
                        &Db::connect(&url, Password::InUrl, None)?,
                        &migrations,
                        &[],
                        &[],
                    )
                })
            })
            .collect();
        let mut waiting = 0;
        for _ in 0..600 {
            waiting = holder
                .query_one(
                    "SELECT count(*) FROM pg_locks
                      WHERE locktype = 'advisory' AND NOT granted
                        AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
                    &[],
                )?
                .try_get::<_, i64>(0)?;
            if waiting == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        ensure!(waiting == 2, "the two runs never both waited for the lock");
        holder.commit()?;
        runs.into_iter()
            .map(|run| run.join().map_err(|_| anyhow::anyhow!("a run panicked"))?)
            .collect::<Result<Vec<u32>>>()
    })?;
    assert_eq!(results, vec![1, 1]);
    let applied: i64 = admin.blocking(|client| {
        Ok(client
            .query_one("SELECT count(*) FROM schema_migration", &[])?
            .try_get(0)?)
    })?;
    assert_eq!(applied, 1);
    Ok(())
}

#[test]
fn a_failed_migration_leaves_the_ones_before_it_applied() -> Result<()> {
    let Some(mut db) = TestDb::new("a_failed_migration_leaves_the_ones_before_it_applied")? else {
        return Ok(());
    };
    let (user, _) = db.user("kept")?;
    let admin = db.admin()?;
    let mut migrations = vec![
        Migration {
            version: 1,
            name: "0001_first.sql".to_owned(),
            sql: "CREATE TABLE first_table ();".to_owned(),
        },
        Migration {
            version: 2,
            name: "0002_broken.sql".to_owned(),
            sql: "CREATE TABLE second_table (); SELECT 1 / 0;".to_owned(),
        },
    ];
    let error = migrate::migrate_with(
        &admin,
        &migrations,
        &[("ctx_reader".to_owned(), user.clone())],
        &[],
    )
    .err()
    .context("a failing migration was applied")?;
    assert!(
        format!("{error:#}").contains("applying migration 2 (0002_broken.sql)"),
        "{error:#}"
    );
    let tables = names(
        &admin,
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'public'",
        &[],
    )?;
    assert_eq!(
        tables,
        BTreeSet::from(["first_table".to_owned(), "schema_migration".to_owned()])
    );
    let versions = names(&admin, "SELECT version::text FROM schema_migration", &[])?;
    assert_eq!(versions, BTreeSet::from(["1".to_owned()]));
    assert!(
        memberships(&admin, &user)?.is_empty(),
        "a run that failed granted its memberships"
    );

    // A corrected migration is applied by the next run.
    if let Some(second) = migrations.get_mut(1) {
        second.sql = "CREATE TABLE second_table ();".to_owned();
    }
    assert_eq!(migrate::migrate_with(&admin, &migrations, &[], &[])?, 2);
    Ok(())
}

#[test]
fn the_link_key_waits_for_the_end_of_the_change() -> Result<()> {
    let Some(db) = TestDb::new("the_link_key_waits_for_the_end_of_the_change")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let admin = db.admin()?;
    admin.blocking(|client| {
        client.batch_execute(&format!(
            "{}; {}",
            link_row("rules.md", 0, "notes/server.md"),
            link_row("rules.md", 1, "people/example.md")
        ))
    })?;

    // The target first and the link after it, in one change: taken.
    admin.blocking(|client| {
        let mut change = client.transaction()?;
        change.execute("DELETE FROM record WHERE path = 'notes/server.md'", &[])?;
        change.execute("DELETE FROM link WHERE ordinal = 0", &[])?;
        change.commit()
    })?;

    // A delete that leaves a link to its record is taken by the statement and refused at the
    // commit.
    let refused = admin.blocking(|client| {
        let mut change = client.transaction()?;
        change.execute("DELETE FROM record WHERE path = 'people/example.md'", &[])?;
        Ok(change.commit().err())
    })?;
    let error = refused.context("a delete that left a link to its record was committed")?;
    let code = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<tokio_postgres::Error>())
        .and_then(tokio_postgres::Error::code);
    assert_eq!(code, Some(&SqlState::FOREIGN_KEY_VIOLATION), "{error:#}");
    let kept = names(&admin, "SELECT path FROM record", &[])?;
    assert!(kept.contains("people/example.md"), "{kept:?}");

    let key: (String, bool, bool) = admin.blocking(|client| {
        let row = client.query_one(
            "SELECT confdeltype::text, condeferrable, condeferred FROM pg_constraint
              WHERE conrelid = 'link'::regclass AND contype = 'f'
                AND conkey = ARRAY[(SELECT attnum FROM pg_attribute
                                     WHERE attrelid = 'link'::regclass AND attname = 'target_id')]",
            &[],
        )?;
        Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
    })?;
    assert_eq!(
        key,
        ("a".to_owned(), true, true),
        "NO ACTION, deferrable, deferred"
    );
    Ok(())
}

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
fn status_lists_each_sign_in_with_the_roles_it_holds() -> Result<()> {
    let Some(mut db) = TestDb::new("status_lists_each_sign_in_with_the_roles_it_holds")? else {
        return Ok(());
    };
    db.migrate()?;
    // The users first, so each is dropped before the group it belongs to.
    let (direct, _) = db.user("direct")?;
    let (through, _) = db.user("through")?;
    let (settable, _) = db.user("settable")?;
    let (admin_only, _) = db.user("adminonly")?;
    let (none, _) = db.user("none")?;
    let group = db.group("group")?;
    // A user that inherits nothing still takes a role's rights with SET ROLE.
    db.admin()?
        .blocking(|client| client.batch_execute(&format!("ALTER ROLE {settable} NOINHERIT")))?;
    succeeded(&db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={direct}"),
        "--grant",
        &format!("ctx_restorer={settable}"),
    ])?)?;
    db.admin()?.blocking(|client| {
        client.batch_execute(&format!(
            "GRANT ctx_writer TO {group};
             GRANT {group} TO {through};
             GRANT ctx_fetcher TO {admin_only} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE;"
        ))
    })?;
    let lines = succeeded(&db.ctx(&["db", "status"])?)?;
    let ours: BTreeSet<&str> = lines
        .lines()
        .filter(|line| {
            [&direct, &through, &settable, &admin_only, &none, &group]
                .iter()
                .any(|name| line.contains(name.as_str()))
        })
        .collect();
    let expected = [
        format!("ctx db status: member {direct}: ctx_reader"),
        format!("ctx db status: member {through}: ctx_writer"),
        format!("ctx db status: member {settable}: ctx_restorer"),
    ];
    assert_eq!(
        ours,
        expected.iter().map(String::as_str).collect(),
        "a sign-in holds the roles whose rights reach it, through a group or by SET ROLE; a \
         group, a membership that carries no rights, and a sign-in with no role are not \
         listed:\n{lines}"
    );
    Ok(())
}

#[test]
fn status_of_a_partly_migrated_database_says_so() -> Result<()> {
    let Some(db) = TestDb::new("status_of_a_partly_migrated_database_says_so")? else {
        return Ok(());
    };
    let admin = db.admin()?;
    assert_eq!(migrate::migrate_with(&admin, &[], &[], &[])?, 0);
    let refused = db.ctx(&["db", "status"])?;
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stderr(&refused).contains("holds no ctx schema; ctx db migrate makes it"),
        "{}",
        stderr(&refused)
    );

    let first = migrate::embedded().into_iter().take(1).collect::<Vec<_>>();
    assert_eq!(migrate::migrate_with(&admin, &first, &[], &[])?, 1);
    let refused = db.ctx(&["db", "status"])?;
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stderr(&refused).contains(
            "holds ctx schema 1; ctx db status reads schema 2 or later, which ctx db migrate makes"
        ),
        "{}",
        stderr(&refused)
    );
    Ok(())
}

#[test]
fn migrate_json_names_each_memberships_role_and_user() -> Result<()> {
    let Some(mut db) = TestDb::new("migrate_json_names_each_memberships_role_and_user")? else {
        return Ok(());
    };
    let (user, _) = db.user("json")?;
    let out = succeeded(&db.ctx(&[
        "--json",
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={user}"),
        "--revoke",
        &format!("ctx_writer={user}"),
    ])?)?;
    let value: serde_json::Value = serde_json::from_str(&out)?;
    assert_eq!(
        value.pointer("/command"),
        Some(&serde_json::json!("db migrate"))
    );
    assert_eq!(
        value.pointer("/data/schema"),
        Some(&serde_json::json!(SCHEMA))
    );
    assert_eq!(
        value.pointer("/data/granted"),
        Some(&serde_json::json!([{"role": "ctx_reader", "user": user}]))
    );
    assert_eq!(
        value.pointer("/data/revoked"),
        Some(&serde_json::json!([{"role": "ctx_writer", "user": user}]))
    );
    Ok(())
}

#[test]
fn status_prints_each_users_memberships() -> Result<()> {
    let Some(mut db) = TestDb::new("status_prints_each_users_memberships")? else {
        return Ok(());
    };
    let (first, _) = db.user("first")?;
    let (second, _) = db.user("second")?;
    let granted = db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_writer={first}"),
        "--grant",
        &format!("ctx_reader={first}"),
        "--grant",
        &format!("ctx_fetcher={second}"),
    ])?;
    succeeded(&granted)?;
    let lines = succeeded(&db.ctx(&["db", "status"])?)?;
    for expected in [
        format!("ctx db status: member {first}: ctx_reader, ctx_writer"),
        format!("ctx db status: member {second}: ctx_fetcher"),
    ] {
        assert!(
            lines.lines().any(|line| line == expected),
            "no line {expected:?} in:\n{lines}"
        );
    }
    Ok(())
}

#[test]
fn status_prints_the_schema_version() -> Result<()> {
    let Some(db) = TestDb::new("status_prints_the_schema_version")? else {
        return Ok(());
    };
    let before = db.ctx(&["db", "status"])?;
    assert_eq!(before.status.code(), Some(2));
    assert!(
        stderr(&before).contains("holds no ctx schema; ctx db migrate makes it"),
        "{}",
        stderr(&before)
    );

    db.migrate()?;
    assert_eq!(
        succeeded(&db.ctx(&["db", "status"])?)?.lines().next(),
        Some(format!(
            "ctx db status: schema {SCHEMA}, revision none, records 0 (0 below derive version {DERIVE_VERSION}), source records 0, fenced no"
        ).as_str())
    );

    db.seed()?;
    db.admin()?.blocking(|client| {
        client.batch_execute(&format!(
            "{}; UPDATE graph_head SET revision_id = 7;
             UPDATE record SET derive_version = {} WHERE path = 'rules.md';
             UPDATE config_state SET fenced_by = 'cutover';
             INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                        fetched_at, last_seen, json, window_id)
               VALUES ('echo:1', 'v1', 'echo', 'echo', 'main', 'echo:1', now(), now(), now(), '{{}}', 'w1')",
            revision(7, "write"),
            DERIVE_VERSION - 1
        ))
    })?;
    assert_eq!(
        succeeded(&db.ctx(&["db", "status"])?)?.lines().next(),
        Some(format!(
            "ctx db status: schema {SCHEMA}, revision 7, records 3 (1 below derive version {DERIVE_VERSION}), source records 1, fenced cutover"
        ).as_str())
    );
    Ok(())
}

/// One migration's text as Postgres reads it: its code with comments taken out and each string
/// literal and quoted identifier replaced by an empty one, and what was taken out of it.
#[derive(Default)]
struct Lexed {
    code: String,
    literals: Vec<String>,
    identifiers: Vec<String>,
}

fn lex(sql: &str) -> Lexed {
    let mut lexed = Lexed::default();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '-' if chars.peek() == Some(&'-') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                lexed.code.push('\n');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let (mut depth, mut previous) = (1, ' ');
                for c in chars.by_ref() {
                    match (previous, c) {
                        ('/', '*') => (depth, previous) = (depth + 1, ' '),
                        ('*', '/') => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                            previous = ' ';
                        }
                        _ => previous = c,
                    }
                }
                lexed.code.push(' ');
            }
            '\'' | '"' => {
                let mut text = String::new();
                while let Some(next) = chars.next() {
                    if next != c {
                        text.push(next);
                    } else if chars.peek() == Some(&c) {
                        chars.next();
                        text.push(c);
                    } else {
                        break;
                    }
                }
                if c == '\'' {
                    lexed.literals.push(text);
                    lexed.code.push_str("''");
                } else {
                    lexed.identifiers.push(text);
                    lexed.code.push_str("\"\"");
                }
            }
            // A dollar quote's body is the code of a DO block here, so it is read as code.
            '$' => {
                while chars
                    .peek()
                    .is_some_and(|next| next.is_alphanumeric() || *next == '_')
                {
                    chars.next();
                }
                if chars.peek() == Some(&'$') {
                    chars.next();
                }
                lexed.code.push(' ');
            }
            _ => lexed.code.push(c),
        }
    }
    lexed
}

/// The string literals a migration may hold beside the six roles' names: record origins,
/// revision kinds, the JSON key the author index reads and the search configuration's name.
const LITERALS: [&str; 9] = [
    "server",
    "reviewed",
    "entities",
    "write",
    "replay",
    "load",
    "config",
    "author_id",
    "public.ctx_simple",
];

/// What in one migration's text could name an account, or gives a right to anything but the
/// six group roles.
///
/// In the whole text, comments too: an address (`@`), a service account (`.iam.`,
/// `gserviceaccount`) and a word shaped like a cloud project id (6 to 30 lowercase letters,
/// digits and hyphens, a hyphen among them; one with no hyphen looks like any SQL word, and in
/// code the next two rules catch it). In code alone: any quoted identifier, since an account
/// name needs quotes for its `@`, `.` and `-`; and any string literal but [`LITERALS`] and the
/// six roles' names. Then what the code does with roles: it makes or changes only the six, as
/// roles that sign in to nothing, with no password and no owner; it grants rights and
/// memberships to the six alone, and memberships of the six alone; and a policy for every role
/// may only read.
fn account_findings(name: &str, sql: &str) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let lower = sql.to_lowercase();
    for needle in ["@", ".iam.", "gserviceaccount"] {
        if lower.contains(needle) {
            found.push(format!("{name} holds {needle:?}"));
        }
    }
    for word in Regex::new(r"\b[a-z][a-z0-9]*(?:-[a-z0-9]+)+\b")?.find_iter(sql) {
        if (6..=30).contains(&word.as_str().len()) {
            found.push(format!(
                "{name} holds a word shaped like a project id: {}",
                word.as_str()
            ));
        }
    }

    let lexed = lex(sql);
    for identifier in &lexed.identifiers {
        found.push(format!("{name} quotes the identifier {identifier:?}"));
    }
    for literal in &lexed.literals {
        if !(LITERALS.contains(&literal.as_str()) || ROLES.contains(&literal.as_str())) {
            found.push(format!("{name} holds the string literal {literal:?}"));
        }
    }
    let code = &lexed.code;
    for role in
        Regex::new(r"(?i)\b(CREATE|ALTER)\s+(ROLE|USER|GROUP)\s+(\w+)([^;]*)")?.captures_iter(code)
    {
        let part = |index| role.get(index).map_or("", |m| m.as_str());
        let (verb, kind, role_name) = (part(1).to_uppercase(), part(2).to_uppercase(), part(3));
        if kind != "ROLE" {
            found.push(format!("{name} makes or changes a {kind}: {role_name}"));
        }
        if !ROLES.contains(&role_name) {
            found.push(format!("{name} makes or changes the role {role_name}"));
        }
        if verb == "CREATE" && !part(4).to_uppercase().contains("NOLOGIN") {
            found.push(format!("{name} does not hold {role_name} to NOLOGIN"));
        }
    }
    for login in Regex::new(r"(?i)\b(NO)?LOGIN\b")?.captures_iter(code) {
        if login.get(1).is_none() {
            found.push(format!("{name} lets a role sign in"));
        }
    }
    if Regex::new(r"(?i)\bPASSWORD\b")?.is_match(code) {
        found.push(format!("{name} sets a password"));
    }
    if Regex::new(r"(?i)\bOWNER\s+TO\b")?.is_match(code) {
        found.push(format!("{name} gives an object to an owner"));
    }
    let audience = Regex::new(r"(?is)\bTO\s+(.*?)\s*(?:\bWITH\b|\bGRANTED\b|\bUSING\b|$)")?;
    let command = Regex::new(r"(?i)\bFOR\s+(\w+)")?;
    let on = Regex::new(r"(?i)\bON\b")?;
    for statement in code.split(';') {
        let statement = statement.trim();
        let upper = statement.to_uppercase();
        let to: Vec<&str> = audience
            .captures(statement)
            .and_then(|captures| captures.get(1))
            .map(|list| list.as_str().split(',').map(str::trim).collect())
            .unwrap_or_default();
        if upper.starts_with("GRANT") {
            for grantee in &to {
                if !ROLES.contains(grantee) {
                    found.push(format!("{name} grants to {grantee}"));
                }
            }
            // What comes between GRANT and TO: rights on an object, or roles to belong to.
            let granted = upper
                .find(" TO ")
                .and_then(|end| statement.get(5..end))
                .unwrap_or_default();
            if !on.is_match(granted) {
                for role in granted.split(',').map(str::trim) {
                    if !ROLES.contains(&role) {
                        found.push(format!("{name} grants the role {role}"));
                    }
                }
            }
        }
        if upper.starts_with("CREATE POLICY") {
            let command = command
                .captures(statement)
                .and_then(|captures| captures.get(1))
                .map_or_else(|| "ALL".to_owned(), |m| m.as_str().to_uppercase());
            let to = if to.is_empty() { vec!["PUBLIC"] } else { to };
            for role in to {
                if role.eq_ignore_ascii_case("PUBLIC") {
                    if command != "SELECT" {
                        found.push(format!("{name} gives every role a policy for {command}"));
                    }
                } else if !ROLES.contains(&role) {
                    found.push(format!("{name} gives the policy to {role}"));
                }
            }
        }
    }
    Ok(found)
}

#[test]
fn the_migrations_name_no_account() -> Result<()> {
    let migrations = migrate::embedded();
    for migration in &migrations {
        let found = account_findings(&migration.name, &migration.sql)?;
        assert!(found.is_empty(), "{found:#?}");
    }
    // Controls: each rule finds the line planted for it in the real roles migration.
    let roles = &migrations
        .iter()
        .find(|migration| migration.name == "0004_roles.sql")
        .context("no roles migration")?
        .sql;
    for (planted, expected) in [
        (
            "GRANT ctx_reader TO \"someone\";",
            "quotes the identifier \"someone\"",
        ),
        (
            "INSERT INTO config_state (git_commit) VALUES ('stray');",
            "holds the string literal \"stray\"",
        ),
        ("-- the owner is someone@example.com", "holds \"@\""),
        ("-- a .iam. address", "holds \".iam.\""),
        ("-- a gserviceaccount", "holds \"gserviceaccount\""),
        (
            "-- see example-project-123",
            "shaped like a project id: example-project-123",
        ),
        (
            "CREATE USER ctx_reader;",
            "makes or changes a USER: ctx_reader",
        ),
        (
            "CREATE ROLE ctx_admin NOLOGIN;",
            "makes or changes the role ctx_admin",
        ),
        (
            "CREATE ROLE ctx_reader;",
            "does not hold ctx_reader to NOLOGIN",
        ),
        ("ALTER ROLE ctx_writer LOGIN;", "lets a role sign in"),
        ("ALTER ROLE ctx_reader PASSWORD NULL;", "sets a password"),
        (
            "ALTER TABLE record OWNER TO ctx_reader;",
            "gives an object to an owner",
        ),
        ("GRANT SELECT ON record TO PUBLIC;", "grants to PUBLIC"),
        (
            "GRANT ctx_reader TO ctx_server_account;",
            "grants to ctx_server_account",
        ),
        (
            "GRANT pg_monitor TO ctx_reader;",
            "grants the role pg_monitor",
        ),
        (
            "CREATE POLICY every ON record FOR INSERT WITH CHECK (true);",
            "gives every role a policy for INSERT",
        ),
        (
            "CREATE POLICY other ON record FOR SELECT TO pg_monitor USING (true);",
            "gives the policy to pg_monitor",
        ),
    ] {
        let found = account_findings("0004_roles.sql", &format!("{roles}\n{planted}\n"))?;
        assert!(
            found.iter().any(|finding| finding.contains(expected)),
            "{planted}: {found:#?}"
        );
    }

    let Some(db) = TestDb::new("the_migrations_name_no_account")? else {
        return Ok(());
    };
    db.migrate()?;
    the_database_gives_rights_to_the_six_alone(&db.admin()?)
}

/// What the migrations made, read from the database: no role but the six, each of them
/// signing in to nothing and belonging to nothing, rights granted to the six alone, and a
/// policy for every role that only reads.
fn the_database_gives_rights_to_the_six_alone(admin: &Db) -> Result<()> {
    // Roles belong to the whole server: leave out its own, its administrator and the users the
    // tests make.
    let made = names(
        admin,
        "SELECT rolname::text FROM pg_roles
          WHERE rolname !~ '^pg_' AND rolname <> current_user AND rolname !~ '^ctx_test_'",
        &[],
    )?;
    assert_eq!(
        made,
        ROLES.iter().map(|role| (*role).to_owned()).collect(),
        "the server holds a role the migrations made besides the six"
    );
    let signs_in = names(
        admin,
        "SELECT rolname::text FROM pg_roles WHERE rolname = ANY($1) AND rolcanlogin",
        &[&ROLES.as_slice()],
    )?;
    assert!(signs_in.is_empty(), "a group role signs in: {signs_in:?}");
    let belongs = names(
        admin,
        "SELECT u.rolname::text FROM pg_auth_members m JOIN pg_roles u ON u.oid = m.member
          WHERE u.rolname = ANY($1)",
        &[&ROLES.as_slice()],
    )?;
    assert!(
        belongs.is_empty(),
        "a group role belongs to another role: {belongs:?}"
    );

    let grantees = names(
        admin,
        "SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END
           FROM pg_class c, aclexplode(c.relacl) a
          WHERE c.relnamespace = 'public'::regnamespace AND a.grantee <> c.relowner
         UNION
         SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END
           FROM pg_attribute t JOIN pg_class c ON c.oid = t.attrelid, aclexplode(t.attacl) a
          WHERE c.relnamespace = 'public'::regnamespace AND a.grantee <> c.relowner",
        &[],
    )?;
    ensure!(
        !grantees.is_empty(),
        "UNKNOWN: the database lists no grant at all"
    );
    for grantee in &grantees {
        assert!(
            ROLES.contains(&grantee.as_str()),
            "the migrations grant to {grantee}: {grantees:?}"
        );
    }
    let policies: Vec<(String, String)> = admin.blocking(|client| {
        client
            .query(
                "SELECT unnest(roles)::text, cmd FROM pg_policies WHERE schemaname = 'public'",
                &[],
            )?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    })?;
    ensure!(
        !policies.is_empty(),
        "UNKNOWN: the database lists no policy at all"
    );
    for (role, command) in &policies {
        assert!(
            ROLES.contains(&role.as_str()) || (role == "public" && command == "SELECT"),
            "a policy for {command} goes to {role}: {policies:?}"
        );
    }
    Ok(())
}

#[test]
fn ctx_writer_writes_a_server_record() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_writer_writes_a_server_record")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let writer = db.as_role("ctx_writer")?;
    check_surface(&db.admin()?, &writer, &may("ctx_writer"))?;
    allowed(&writer, "SELECT nextval('revision_id_seq')")?;
    assert_eq!(allowed(&writer, &revision(2, "write"))?, 1);
    assert_eq!(allowed(&writer, &record("notes/new.md", "server", 2))?, 1);
    assert_eq!(
        allowed(
            &writer,
            "INSERT INTO link (source_id, ordinal, target_text, target_id)
               SELECT n.id, 0, 'server', s.id FROM record n, record s
                WHERE n.path = 'notes/new.md' AND s.path = 'notes/server.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &writer,
            "INSERT INTO record_cite (record_id, pointer, thread_key)
               SELECT id, 'echo:1', 'echo:1' FROM record WHERE path = 'notes/new.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &writer,
            "INSERT INTO revision_file (revision_id, path, after_sha256, after_raw, diff)
               VALUES (2, 'notes/new.md', '\\x00', 'text', '+text')"
        )?,
        1
    );
    assert_eq!(
        allowed(&writer, "UPDATE graph_head SET revision_id = 2")?,
        1
    );
    assert_eq!(
        allowed(
            &writer,
            "UPDATE record SET raw = 'changed' WHERE path = 'rules.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(&writer, "UPDATE marker SET body = '{\"window\": \"w2\"}'")?,
        1
    );
    assert_eq!(
        allowed(
            &writer,
            "UPDATE marker_page SET body = '{\"window\": \"w2\"}'"
        )?,
        1
    );
    assert_eq!(
        allowed(&writer, "INSERT INTO marker_event (caller, route, body) VALUES ('ingest', '/v1/marker/advance', '{}')")?,
        1
    );
    assert_eq!(
        allowed(&writer, "INSERT INTO embedding (text_sha256, model, v) VALUES ('\\x01', 'm', array_fill(0.5, ARRAY[3072])::vector)")?,
        1
    );
    // A live resolve's record, which carries no window.
    assert_eq!(
        allowed(
            &writer,
            "INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                        fetched_at, last_seen, json)
               VALUES ('echo:live', 'v1', 'echo', 'echo', 'main', 'echo:live', now(), now(), now(), '{}')"
        )?,
        1
    );
    assert_eq!(
        allowed(&writer, "DELETE FROM record WHERE path = 'notes/new.md'")?,
        1
    );

    for write in [
        "INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                    fetched_at, last_seen, json, window_id)
           VALUES ('echo:2', 'v1', 'echo', 'echo', 'main', 'echo:2', now(), now(), now(), '{}', 'w1')",
        "UPDATE source_record SET last_seen = now()",
        "INSERT INTO fetch_window (id, generated_at) VALUES ('w2', now())",
        "INSERT INTO source_declaration (source, verbatim) VALUES ('echo', true)",
        "INSERT INTO config_file (path, raw, revision_id) VALUES ('ctx.toml', '', 1)",
        "UPDATE config_state SET git_commit = 'c2'",
        "UPDATE config_state SET fenced_by = 'writer'",
        "INSERT INTO mirror_position (branch, revision_id, git_commit) VALUES ('other', 1, 'c1')",
    ] {
        refused(&writer, write)?;
    }
    Ok(())
}

#[test]
fn ctx_syncer_writes_reviewed_and_entities_records() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_writes_reviewed_and_entities_records")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let syncer = db.as_role("ctx_syncer")?;
    check_surface(&db.admin()?, &syncer, &may("ctx_syncer"))?;
    let paths = names(&syncer, "SELECT path FROM record", &[])?;
    assert!(
        paths.contains("notes/server.md"),
        "the syncer reads every record: {paths:?}"
    );

    allowed(&syncer, "SELECT nextval('revision_id_seq')")?;
    assert_eq!(allowed(&syncer, &revision(2, "config"))?, 1);
    assert_eq!(allowed(&syncer, &revision(3, "entities"))?, 1);
    assert_eq!(
        allowed(&syncer, &record("schemas/commitment.json", "reviewed", 2))?,
        1
    );
    assert_eq!(
        allowed(&syncer, &record("orgs/example.md", "entities", 3))?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE record SET raw = 'new rules' WHERE path = 'rules.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "DELETE FROM record WHERE path = 'people/example.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "INSERT INTO link (source_id, ordinal, target_text, target_id)
               SELECT o.id, 0, 'server', s.id FROM record o, record s
                WHERE o.path = 'orgs/example.md' AND s.path = 'notes/server.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "INSERT INTO revision_file (revision_id, path, after_sha256, after_raw, diff)
               VALUES (3, 'orgs/example.md', '\\x00', 'text', '+text')"
        )?,
        1
    );
    assert_eq!(
        allowed(&syncer, "UPDATE graph_head SET revision_id = 3")?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "INSERT INTO config_file (path, raw, revision_id) VALUES ('ctx.toml', '', 2)"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE config_state SET git_commit = 'c2', blocked = NULL"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE mirror_position SET revision_id = 3, git_commit = 'c3' WHERE branch = 'main'"
        )?,
        1
    );
    refused(&syncer, "UPDATE config_state SET fenced_by = 'syncer'")?;
    refused(&syncer, "UPDATE config_state SET restoring = true")?;
    refused(&syncer, "INSERT INTO embedding (text_sha256, model, v) VALUES ('\\x01', 'm', array_fill(0.5, ARRAY[3072])::vector)")?;
    Ok(())
}

/// The policy text the control of [`ctx_syncer_cannot_write_a_server_record`] loosens.
const SYNCER_RECORD_POLICY: &str =
    "CREATE POLICY ctx_syncer_origins ON record FOR ALL TO ctx_syncer
  USING (origin IN ('reviewed', 'entities'))
  WITH CHECK (origin IN ('reviewed', 'entities'));";

#[test]
fn ctx_syncer_cannot_write_a_server_record() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_cannot_write_a_server_record")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let syncer = db.as_role("ctx_syncer")?;
    refused(&syncer, &record("notes/written.md", "server", 1))?;
    refused(
        &syncer,
        "UPDATE record SET origin = 'server' WHERE path = 'rules.md'",
    )?;
    refused(&syncer, &revision(2, "write"))?;
    // A server record is not among the rows the syncer may change, so these change nothing.
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE record SET raw = 'taken' WHERE path = 'notes/server.md'"
        )?,
        0
    );
    assert_eq!(
        allowed(&syncer, "DELETE FROM record WHERE path = 'notes/server.md'")?,
        0
    );
    let raw: String = db.admin()?.blocking(|client| {
        Ok(client
            .query_one("SELECT raw FROM record WHERE path = 'notes/server.md'", &[])?
            .get(0))
    })?;
    assert_eq!(raw, "text of notes/server.md");

    // Control: in a copy whose ctx_syncer_origins admits every origin, the same write passes,
    // so the policy's origins are what refused it, not a missing grant.
    let mut loosened = migrate::embedded();
    let roles = loosened
        .iter_mut()
        .find(|migration| migration.name == "0004_roles.sql")
        .context("no roles migration")?;
    ensure!(
        roles.sql.contains(SYNCER_RECORD_POLICY),
        "the roles migration no longer holds the policy text this control loosens"
    );
    roles.sql = roles.sql.replace(
        SYNCER_RECORD_POLICY,
        "CREATE POLICY ctx_syncer_origins ON record FOR ALL TO ctx_syncer USING (true) WITH CHECK (true);",
    );
    let mut control = TestDb::new("ctx_syncer_cannot_write_a_server_record")?
        .context("the test server was there a moment ago")?;
    // `ctx db migrate` would refuse the loosened copy as a changed migration, so the control
    // grants through the library with the copy itself.
    let (user, password) = control.user("loose")?;
    let grant = [("ctx_syncer".to_owned(), user.clone())];
    ensure!(migrate::migrate_with(&control.admin()?, &loosened, &grant, &[])? == SCHEMA);
    control.seed()?;
    let loose = control.signed_in(&user, &password)?;
    assert_eq!(
        allowed(&loose, &record("notes/written.md", "server", 1))?,
        1
    );
    Ok(())
}

/// A link and a citation of the server record and of the reviewed record [`TestDb::seed`]
/// writes, so an update and a delete have rows of each to reach.
fn seed_hanging_rows(db: &TestDb) -> Result<()> {
    db.admin()?.blocking(|client| {
        client.batch_execute(&format!(
            "{}; {}; {}; {}",
            link_row("notes/server.md", 0, "rules.md"),
            link_row("rules.md", 0, "notes/server.md"),
            cite_row("notes/server.md", "echo:1"),
            cite_row("rules.md", "echo:9"),
        ))
    })
}

/// An insert of a link from the record at `source`, at `ordinal`, to the record at `target`.
fn link_row(source: &str, ordinal: i32, target: &str) -> String {
    format!(
        "INSERT INTO link (source_id, ordinal, target_text, target_id)
           SELECT s.id, {ordinal}, 'first', t.id FROM record s, record t
            WHERE s.path = '{source}' AND t.path = '{target}'"
    )
}

/// An insert of a citation of `pointer` by the record at `path`.
fn cite_row(path: &str, pointer: &str) -> String {
    format!(
        "INSERT INTO record_cite (record_id, pointer, thread_key)
           SELECT id, '{pointer}', 'thread' FROM record WHERE path = '{path}'"
    )
}

/// The condition that picks the rows of the record at `path` by `column`.
fn of(column: &str, path: &str) -> String {
    format!("{column} = (SELECT id FROM record WHERE path = '{path}')")
}

#[test]
fn ctx_syncer_cannot_write_a_server_records_links() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_cannot_write_a_server_records_links")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    seed_hanging_rows(&db)?;
    let syncer = db.as_role("ctx_syncer")?;
    let server = of("source_id", "notes/server.md");
    let reviewed = of("source_id", "rules.md");

    refused(&syncer, &link_row("notes/server.md", 1, "rules.md"))?;
    let changed = format!("UPDATE link SET target_text = 'taken' WHERE {server}");
    assert_eq!(allowed(&syncer, &changed)?, 0);
    assert_eq!(
        allowed(&syncer, &format!("DELETE FROM link WHERE {server}"))?,
        0
    );
    refused(
        &syncer,
        &format!(
            "UPDATE link SET ordinal = 5, {} WHERE {reviewed}",
            of("source_id", "notes/server.md")
        ),
    )?;
    let kept: Vec<String> = names(
        &db.admin()?,
        &format!("SELECT target_text FROM link WHERE {server}"),
        &[],
    )?
    .into_iter()
    .collect();
    assert_eq!(kept, ["first"]);

    // Control: the same writes to a reviewed record's links are taken, so the record's origin
    // is what refused them, not a missing grant.
    assert_eq!(
        allowed(&syncer, &link_row("rules.md", 1, "notes/server.md"))?,
        1
    );
    let changed =
        format!("UPDATE link SET target_text = 'changed' WHERE {reviewed} AND ordinal = 0");
    assert_eq!(allowed(&syncer, &changed)?, 1);
    let removed = format!("DELETE FROM link WHERE {reviewed} AND ordinal = 1");
    assert_eq!(allowed(&syncer, &removed)?, 1);
    Ok(())
}

#[test]
fn ctx_syncer_cannot_write_a_server_records_citations() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_cannot_write_a_server_records_citations")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    seed_hanging_rows(&db)?;
    let syncer = db.as_role("ctx_syncer")?;
    let server = of("record_id", "notes/server.md");
    let reviewed = of("record_id", "rules.md");

    refused(&syncer, &cite_row("notes/server.md", "echo:2"))?;
    let changed = format!("UPDATE record_cite SET thread_key = 'taken' WHERE {server}");
    assert_eq!(allowed(&syncer, &changed)?, 0);
    let removed = format!("DELETE FROM record_cite WHERE {server}");
    assert_eq!(allowed(&syncer, &removed)?, 0);
    refused(
        &syncer,
        &format!(
            "UPDATE record_cite SET {} WHERE {reviewed}",
            of("record_id", "notes/server.md")
        ),
    )?;
    let kept: Vec<String> = names(
        &db.admin()?,
        &format!("SELECT pointer FROM record_cite WHERE {server}"),
        &[],
    )?
    .into_iter()
    .collect();
    assert_eq!(kept, ["echo:1"]);

    // Control: the same writes to a reviewed record's citations are taken.
    assert_eq!(allowed(&syncer, &cite_row("rules.md", "echo:2"))?, 1);
    let changed = format!("UPDATE record_cite SET thread_key = 'changed' WHERE {reviewed}");
    assert_eq!(allowed(&syncer, &changed)?, 2);
    let removed = format!("DELETE FROM record_cite WHERE {reviewed} AND pointer = 'echo:2'");
    assert_eq!(allowed(&syncer, &removed)?, 1);
    Ok(())
}

#[test]
fn ctx_syncer_cannot_write_the_files_of_another_kind_of_revision() -> Result<()> {
    let Some(mut db) =
        TestDb::new("ctx_syncer_cannot_write_the_files_of_another_kind_of_revision")?
    else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    db.admin()?
        .blocking(|client| client.batch_execute(&revision(7, "write")))?;
    let syncer = db.as_role("ctx_syncer")?;
    let file = |revision: i64, path: &str| {
        format!(
            "INSERT INTO revision_file (revision_id, path, after_raw, diff)
               VALUES ({revision}, '{path}', 'text', '+text')"
        )
    };
    // The files of the server's write and of the load: refused.
    refused(&syncer, &file(7, "notes/server.md"))?;
    refused(&syncer, &file(1, "notes/server.md"))?;
    // Control: the files of a configuration copy are taken.
    assert_eq!(allowed(&syncer, &file(CONFIG_REVISION, "rules.md"))?, 1);
    Ok(())
}

#[test]
fn a_widened_grant_fails_the_permission_check() -> Result<()> {
    let Some(mut db) = TestDb::new("a_widened_grant_fails_the_permission_check")? else {
        return Ok(());
    };
    let mut widened = migrate::embedded();
    widened
        .iter_mut()
        .find(|migration| migration.name == "0004_roles.sql")
        .context("no roles migration")?
        .sql
        .push_str("\nGRANT UPDATE (blocked) ON config_state TO ctx_restorer;\n");
    let (user, password) = db.user("widened")?;
    let grant = [("ctx_restorer".to_owned(), user.clone())];
    ensure!(migrate::migrate_with(&db.admin()?, &widened, &grant, &[])? == SCHEMA);
    db.seed()?;
    let restorer = db.signed_in(&user, &password)?;
    let error = check_surface(&db.admin()?, &restorer, &may("ctx_restorer"))
        .err()
        .context("a widened grant passed the permission check")?;
    let message = format!("{error:#}");
    assert_eq!(
        message, "update config_state blocked: taken (0 rows)",
        "{message}"
    );
    Ok(())
}

#[test]
fn ctx_fetcher_writes_source_records_and_no_record() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_fetcher_writes_source_records_and_no_record")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let fetcher = db.as_role("ctx_fetcher")?;
    check_surface(&db.admin()?, &fetcher, &may("ctx_fetcher"))?;
    assert_eq!(
        allowed(
            &fetcher,
            "INSERT INTO fetch_window (id, generated_at) VALUES ('w2', now())"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &fetcher,
            "INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                        fetched_at, last_seen, json, window_id)
               VALUES ('echo:1', 'v1', 'echo', 'echo', 'main', 'echo:1', now(), now(), now(), '{}', 'w2')
               ON CONFLICT DO NOTHING"
        )?,
        1
    );
    assert_eq!(
        allowed(&fetcher, "UPDATE source_record SET last_seen = now() WHERE pointer = 'echo:1' AND version = 'v1'")?,
        1
    );
    for verbatim in ["true", "false"] {
        assert_eq!(
            allowed(
                &fetcher,
                &format!(
                    "INSERT INTO source_declaration (source, verbatim) VALUES ('echo', {verbatim})
                       ON CONFLICT (source) DO UPDATE SET verbatim = excluded.verbatim"
                )
            )?,
            1
        );
    }
    let vector = pgvector::Vector::from(vec![0.25_f32; 3072]);
    let stored = fetcher.blocking(|client| {
        client.execute(
            "INSERT INTO embedding (text_sha256, model, v) VALUES ($1, $2, $3)",
            &[&vec![1_u8, 2, 3], &"example-model", &vector],
        )
    })?;
    assert_eq!(stored, 1);
    allowed(&fetcher, "SELECT count(*) FROM record")?;

    refused(&fetcher, &record("notes/fetched.md", "server", 1))?;
    refused(&fetcher, &revision(2, "write"))?;
    refused(&fetcher, "UPDATE graph_head SET revision_id = 1")?;
    refused(&fetcher, "UPDATE marker SET body = '{}'")?;
    refused(&fetcher, "UPDATE source_record SET json = '{}'")?;
    refused(&fetcher, "DELETE FROM source_record")?;
    refused(
        &fetcher,
        "INSERT INTO config_file (path, raw, revision_id) VALUES ('ctx.toml', '', 1)",
    )?;
    Ok(())
}

#[test]
fn ctx_reader_reads_and_writes_nothing() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_reader_reads_and_writes_nothing")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let reader = db.as_role("ctx_reader")?;
    // Every read is taken, and every insert, update, delete and truncate of every table, and
    // each use of the revision sequence, is refused.
    check_surface(&db.admin()?, &reader, &may("ctx_reader"))?;
    assert_eq!(may("ctx_reader"), reads());
    Ok(())
}

#[test]
fn ctx_replayer_writes_config_and_mirror_position() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_replayer_writes_config_and_mirror_position")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let replayer = db.as_role("ctx_replayer")?;
    check_surface(&db.admin()?, &replayer, &may("ctx_replayer"))?;
    assert_eq!(
        allowed(
            &replayer,
            "INSERT INTO config_file (path, raw, revision_id) VALUES ('rules.md', 'one', 1)"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &replayer,
            "UPDATE config_file SET raw = 'two' WHERE path = 'rules.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(&replayer, "DELETE FROM config_file WHERE path = 'rules.md'")?,
        1
    );
    assert_eq!(
        allowed(
            &replayer,
            "UPDATE config_state SET git_commit = 'c2', blocked = '[]'"
        )?,
        1
    );
    assert_eq!(
        allowed(&replayer, "INSERT INTO mirror_position (branch, revision_id, git_commit) VALUES ('mirror-shadow', 1, 'c1')")?,
        1
    );
    assert_eq!(
        allowed(
            &replayer,
            "UPDATE mirror_position SET git_commit = 'c3' WHERE branch = 'main'"
        )?,
        1
    );

    refused(&replayer, "UPDATE config_state SET fenced_by = 'replayer'")?;
    refused(&replayer, "UPDATE config_state SET restoring = true")?;
    refused(&replayer, &revision(2, "replay"))?;
    refused(&replayer, &record("notes/replayed.md", "server", 1))?;
    refused(&replayer, "UPDATE graph_head SET revision_id = 1")?;
    refused(&replayer, "DELETE FROM mirror_position")?;
    refused(&replayer, "SELECT setval('revision_id_seq', 5)")?;
    Ok(())
}

#[test]
fn ctx_restorer_clears_restoring_and_nothing_else() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_restorer_clears_restoring_and_nothing_else")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    db.admin()?.blocking(|client| {
        client.batch_execute("UPDATE config_state SET fenced_by = 'restore', restoring = true")
    })?;
    let restorer = db.as_role("ctx_restorer")?;
    check_surface(&db.admin()?, &restorer, &may("ctx_restorer"))?;
    assert_eq!(
        allowed(&restorer, "UPDATE config_state SET restoring = false")?,
        1
    );
    allowed(&restorer, "SELECT setval('revision_id_seq', 42)")?;
    assert_eq!(
        allowed(&restorer, "UPDATE marker SET body = '{\"window\": \"w9\"}'")?,
        1
    );
    assert_eq!(
        allowed(
            &restorer,
            "UPDATE marker_page SET body = '{\"window\": \"w9\"}'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &restorer,
            "UPDATE mirror_position SET revision_id = 1, git_commit = 'c9' WHERE branch = 'main'"
        )?,
        1
    );

    refused(&restorer, "UPDATE config_state SET fenced_by = NULL")?;
    refused(&restorer, "UPDATE config_state SET git_commit = 'c9'")?;
    refused(&restorer, "UPDATE config_state SET blocked = '[]'")?;
    let state: (Option<String>, bool) = db.admin()?.blocking(|client| {
        let row = client.query_one("SELECT fenced_by, restoring FROM config_state", &[])?;
        Ok((row.get(0), row.get(1)))
    })?;
    assert_eq!(state, (Some("restore".to_owned()), false));
    Ok(())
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
        "a_metadata_token_is_the_password_of_each_new_connection",
        &[
            (TOKEN_URL, signed_out.as_str()),
            ("GCE_METADATA_HOST", host.as_str()),
        ],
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
        "a_second_connection_signs_in_with_a_token_of_its_own",
        &[
            (SECOND_TOKEN_URL, signed_out.as_str()),
            ("GCE_METADATA_HOST", host.as_str()),
        ],
    )?;
    assert_eq!(metadata.requests()?.len(), 2);
    Ok(())
}
