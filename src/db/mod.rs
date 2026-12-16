//! The Postgres store: a pool of connections to the database a URL names, signed in with the
//! password the URL carries or with an access token from Google's metadata server, over TLS that
//! trusts one certificate authority when one is given; and `ctx db status`.
//!
//! `ctx db migrate` and the migrations live in [`migrate`].

pub mod migrate;

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use deadpool::managed::{
    self, Metrics, Object, Pool, PoolError, RecycleError, RecycleResult, TimeoutType,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use serde::Serialize;
use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinHandle;
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres::types::ToSql;
use tokio_postgres::{NoTls, Row};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::credentials;

/// The group roles the migrations make and `ctx db migrate --grant` hands out. None of them
/// signs in.
pub const ROLES: [&str; 6] = [
    "ctx_writer",
    "ctx_fetcher",
    "ctx_syncer",
    "ctx_reader",
    "ctx_replayer",
    "ctx_restorer",
];

/// The version of the code that derives a record row's columns from its text. A release that
/// changes that derivation raises it, and `ctx db status` counts the rows written below it.
pub const DERIVE_VERSION: i32 = 1;

/// The most connections one process holds.
const MAX_CONNECTIONS: usize = 8;

/// How long a new connection may take to reach the server, unless the URL sets
/// `connect_timeout`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a new connection may take to be ready, its password and TLS handshake included.
const CREATE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a caller waits for a connection when all of them are in use.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a pool that closes waits for its connections to leave the server.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// Where a connection's password comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Password {
    /// The URL's own, or none.
    InUrl,
    /// An access token of the identity this process runs as, from Google's metadata server,
    /// minted for each new connection: Cloud SQL's IAM sign-in takes it as the password, and a
    /// token lasts an hour.
    GoogleMetadata,
}

impl Password {
    /// What `CTX_DATABASE_PASSWORD` says: unset or empty for [`Password::InUrl`], and
    /// `google-metadata` for [`Password::GoogleMetadata`].
    ///
    /// # Errors
    ///
    /// Returns an error for any other value.
    pub fn from_setting(value: Option<&str>) -> Result<Self> {
        match value.map(str::trim) {
            None | Some("") => Ok(Self::InUrl),
            Some("google-metadata") => Ok(Self::GoogleMetadata),
            Some(_) => bail!(
                "ctx db: CTX_DATABASE_PASSWORD is neither unset nor google-metadata; a password \
                 goes in CTX_DATABASE_URL"
            ),
        }
    }
}

/// A pool of connections to one database.
///
/// Its calls block, so it is used from threads that run no async code: a command's own thread,
/// or a `spawn_blocking` thread of the runtime that was current when it connected.
pub struct Db {
    pool: Pool<Manager>,
    handle: Handle,
    address: String,
    /// The runtime this pool made for itself, when no runtime was current at [`Db::connect`].
    runtime: Option<Runtime>,
}

impl Drop for Db {
    fn drop(&mut self) {
        // Closing the pool drops each idle connection's client, on which its driver says
        // goodbye to the server and ends. A thread that may block waits for that, briefly; on a
        // runtime that keeps running the drivers end by themselves.
        self.pool.close();
        let drivers = self.pool.manager().drivers();
        if Handle::try_current().is_err() {
            self.handle.block_on(async {
                let _ = tokio::time::timeout(SHUTDOWN_WAIT, async {
                    for driver in drivers {
                        let _ = driver.await;
                    }
                })
                .await;
            });
        }
        // A runtime dropped the usual way waits for its tasks, which a thread running async
        // code may not do.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Db {
    /// Connects to the database `url` names and opens its first connection, so a wrong address,
    /// certificate authority or sign-in fails here, as `ctx db: connect <address>: <why>`.
    ///
    /// With `ca_pem`, every connection is TLS, and the server's certificate must chain to a
    /// certificate in it; the name the certificate gives is not checked, as libpq's
    /// `verify-ca` does not, since a client reaches the server by its address.
    ///
    /// # Errors
    ///
    /// Returns an error when the URL does not parse or asks for a certificate check ctx does
    /// not make, when `ca_pem` holds no certificate, when a metadata token would leave this
    /// machine without TLS, or when the first connection fails.
    pub fn connect(url: &str, password: Password, ca_pem: Option<&str>) -> Result<Self> {
        // libpq spells a certificate check in the URL; tokio-postgres knows only disable,
        // prefer and require, and ctx takes the authority from its own setting.
        if let Some(mode) = ["verify-ca", "verify-full"]
            .into_iter()
            .find(|mode| url.contains(&format!("sslmode={mode}")))
        {
            bail!(
                "ctx db: the database URL asks for sslmode={mode}, which ctx does not read; set \
                 CTX_DATABASE_CA to the authority the server's certificate must chain to"
            );
        }
        // A raw '@' in a password puts what follows it, up to the next '/', in the host, which
        // an error names and a resolver is asked for. The driver takes the user and password up
        // to the first '@' anywhere in the URL, a '?' before it included, so the text counted
        // runs to the first '?' after the first '@': an '@' in an option after it, such as a
        // user name given as `?user=`, is no part of the password.
        let credentials_end = url
            .find('@')
            .and_then(|at| url.get(at..)?.find('?').map(|query| at + query))
            .unwrap_or(url.len());
        ensure!(
            !(url.starts_with("postgres://") || url.starts_with("postgresql://"))
                || url
                    .get(..credentials_end)
                    .unwrap_or(url)
                    .matches('@')
                    .count()
                    <= 1,
            "ctx db: the database URL does not parse; percent-encode '@' in its password"
        );
        // A malformed URL can become an "unknown option" whose name contains its password.
        let mut config: tokio_postgres::Config = url
            .parse()
            .map_err(|_| anyhow!("ctx db: the database URL does not parse"))?;
        ensure!(
            !config
                .get_hosts()
                .iter()
                .any(|host| matches!(host, Host::Tcp(host) if host.contains('@'))),
            "ctx db: the database URL does not parse; percent-encode '@' in its password"
        );
        ensure!(
            ca_pem.is_some() || config.get_ssl_mode() != SslMode::Require,
            "ctx db: the database URL asks for sslmode=require; set CTX_DATABASE_CA to the \
             authority the server's certificate must chain to"
        );
        // An access token signs in as this process's identity everywhere it reaches, so it goes
        // only over TLS, or to this machine, where a local proxy carries it on.
        ensure!(
            password != Password::GoogleMetadata || ca_pem.is_some() || on_this_machine(&config),
            "ctx db: a metadata token (CTX_DATABASE_PASSWORD google-metadata) needs \
             CTX_DATABASE_CA unless the database is on this machine: an access token goes only \
             over TLS"
        );
        let address = address_of(&config);
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(CONNECT_TIMEOUT);
        }
        let tls = match ca_pem {
            Some(pem) => {
                config.ssl_mode(SslMode::Require);
                Some(trusting(pem).with_context(|| format!("ctx db: connect {address}"))?)
            }
            None => None,
        };
        let (handle, runtime) = if let Ok(handle) = Handle::try_current() {
            (handle, None)
        } else {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("ctx-db")
                .enable_all()
                .build()
                .context("ctx db: starting the runtime of the connection pool")?;
            (runtime.handle().clone(), Some(runtime))
        };
        let pool = pool(Manager {
            config,
            password,
            tls,
            drivers: std::sync::Mutex::new(Vec::new()),
        })?;
        let db = Self {
            pool,
            handle,
            address,
            runtime,
        };
        db.blocking(|client| client.batch_execute("SELECT 1"))?;
        Ok(db)
    }

    /// Connects as `CTX_DATABASE_URL`, `CTX_DATABASE_PASSWORD` and `CTX_DATABASE_CA` (the
    /// certificate authority's PEM text) say. A `CTX_DATABASE_CA` that is set holds a
    /// certificate: set and empty, or not UTF-8, it is refused rather than read as no TLS.
    ///
    /// # Errors
    ///
    /// Returns an error when `CTX_DATABASE_URL` is unset, a setting is not UTF-8,
    /// `CTX_DATABASE_CA` holds no certificate, or [`Db::connect`] fails.
    pub fn from_env() -> Result<Self> {
        let url = setting("CTX_DATABASE_URL")?
            .filter(|url| !url.trim().is_empty())
            .context("ctx db: CTX_DATABASE_URL is unset; it names the database")?;
        let password = Password::from_setting(setting("CTX_DATABASE_PASSWORD")?.as_deref())?;
        let ca = setting("CTX_DATABASE_CA")?;
        Self::connect(&url, password, ca.as_deref())
    }

    /// The host and port connections go to, as errors name them.
    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Runs `f` with a connection of the pool, opening one when none is free.
    ///
    /// # Errors
    ///
    /// Returns an error when no connection can be opened (`ctx db: connect <address>: <why>`)
    /// or `f` fails.
    pub fn blocking<T>(&self, f: impl FnOnce(&mut Client<'_>) -> Result<T>) -> Result<T> {
        let mut connection: Object<Manager> = self
            .handle
            .block_on(self.pool.get())
            .map_err(pool_error)
            .with_context(|| format!("ctx db: connect {}", self.address))?;
        f(&mut Client {
            client: &mut connection.client,
            handle: &self.handle,
        })
    }
}

/// The pool of at most [`MAX_CONNECTIONS`] connections `manager` opens, which waits at most
/// [`CREATE_TIMEOUT`] for a connection to open and [`WAIT_TIMEOUT`] for one to be free.
fn pool(manager: Manager) -> Result<Pool<Manager>> {
    Pool::builder(manager)
        .max_size(MAX_CONNECTIONS)
        .runtime(deadpool::Runtime::Tokio1)
        .create_timeout(Some(CREATE_TIMEOUT))
        .wait_timeout(Some(WAIT_TIMEOUT))
        .build()
        .context("ctx db: building the connection pool")
}

/// Whether every server `config` names, and every address it gives them, is on this machine:
/// a Unix socket, `localhost` or a loopback address.
fn on_this_machine(config: &tokio_postgres::Config) -> bool {
    let loopback = |name: &str| {
        name == "localhost"
            || name
                .trim_matches(|c| c == '[' || c == ']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    };
    !config.get_hosts().is_empty()
        && config.get_hosts().iter().all(|host| match host {
            Host::Tcp(name) => loopback(name),
            #[cfg(unix)]
            Host::Unix(_) => true,
        })
        && config
            .get_hostaddrs()
            .iter()
            .all(std::net::IpAddr::is_loopback)
}

/// The host and port of the first server `config` names.
fn address_of(config: &tokio_postgres::Config) -> String {
    let port = config.get_ports().first().copied().unwrap_or(5432);
    match config.get_hosts().first() {
        Some(Host::Tcp(host)) if host.contains(':') => format!("[{host}]:{port}"),
        Some(Host::Tcp(host)) => format!("{host}:{port}"),
        #[cfg(unix)]
        Some(Host::Unix(path)) => format!("{}:{port}", path.display()),
        None => format!("(no host):{port}"),
    }
}

/// The value of the environment variable `name`, or `None` when it is unset.
fn setting(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => bail!("ctx db: {name} is not UTF-8"),
    }
}

/// What a pool error says, without deadpool's own words around a failed connection's error.
fn pool_error(error: PoolError<anyhow::Error>) -> anyhow::Error {
    match error {
        PoolError::Backend(error) => error,
        PoolError::Timeout(TimeoutType::Wait) => {
            anyhow!("all {MAX_CONNECTIONS} connections stayed in use for {WAIT_TIMEOUT:?}")
        }
        PoolError::Timeout(_) => anyhow!("no connection was ready within {CREATE_TIMEOUT:?}"),
        other => anyhow!("{other}"),
    }
}

/// A TLS connector that trusts the certificates of `pem` and checks the chain, not the name.
fn trusting(pem: &str) -> Result<MakeRustlsConnect> {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        roots
            .add(certificate.context("CTX_DATABASE_CA is not a PEM certificate")?)
            .context("CTX_DATABASE_CA holds a certificate rustls cannot use")?;
    }
    ensure!(!roots.is_empty(), "CTX_DATABASE_CA holds no certificate");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let chain = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
        .build()
        .context("building the certificate check of CTX_DATABASE_CA")?;
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("choosing the TLS versions")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ChainOnly(chain)))
        .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

/// Checks that the server's certificate chains to a trusted authority, and not the name it
/// gives: libpq's `verify-ca`.
#[derive(Debug)]
struct ChainOnly(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        // webpki checks the chain before the name, so a name refusal comes only after the chain
        // was found good.
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            checked => checked,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0
            .verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0
            .verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// Opens each connection of the pool, with a password minted for it when the metadata server
/// gives it, and keeps the task that drives each one until it ends.
struct Manager {
    config: tokio_postgres::Config,
    password: Password,
    tls: Option<MakeRustlsConnect>,
    drivers: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

impl Manager {
    /// The drivers of connections not yet ended, taken out of the manager.
    fn drivers(&self) -> Vec<JoinHandle<()>> {
        self.drivers
            .lock()
            .map(|mut drivers| std::mem::take(&mut *drivers))
            .unwrap_or_default()
    }

    fn keep(&self, driver: JoinHandle<()>) {
        if let Ok(mut drivers) = self.drivers.lock() {
            drivers.retain(|driver| !driver.is_finished());
            drivers.push(driver);
        }
    }
}

/// One open connection. Dropping it drops its client, on which the task that drives the
/// connection tells the server it is leaving and ends.
struct Connection {
    client: tokio_postgres::Client,
}

impl managed::Manager for Manager {
    type Type = Connection;
    type Error = anyhow::Error;

    async fn create(&self) -> Result<Connection> {
        let mut config = self.config.clone();
        if self.password == Password::GoogleMetadata {
            let token = tokio::task::spawn_blocking(credentials::metadata_token)
                .await
                .map_err(anyhow::Error::from)
                .flatten()
                .context("minting the password from the metadata server")?;
            config.password(token.expose());
        }
        let (client, driver) = if let Some(tls) = &self.tls {
            let (client, connection) = config.connect(tls.clone()).await?;
            (client, tokio::spawn(async move { drop(connection.await) }))
        } else {
            let (client, connection) = config.connect(NoTls).await?;
            (client, tokio::spawn(async move { drop(connection.await) }))
        };
        self.keep(driver);
        Ok(Connection { client })
    }

    async fn recycle(
        &self,
        connection: &mut Connection,
        _: &Metrics,
    ) -> RecycleResult<anyhow::Error> {
        if connection.client.is_closed() {
            return Err(RecycleError::message("the connection closed"));
        }
        connection
            .client
            .simple_query("")
            .await
            .map(drop)
            .map_err(|error| RecycleError::Backend(error.into()))
    }
}

/// A connection, for code that blocks: each call waits for Postgres's answer.
pub struct Client<'a> {
    client: &'a mut tokio_postgres::Client,
    handle: &'a Handle,
}

/// A transaction on a [`Client`]; dropped without [`Transaction::commit`], it rolls back.
pub struct Transaction<'a> {
    transaction: tokio_postgres::Transaction<'a>,
    handle: &'a Handle,
}

/// The blocking calls [`Client`] and [`Transaction`] share.
macro_rules! blocking_calls {
    ($field:ident) => {
        /// Runs one or more statements separated by semicolons, with no parameters.
        ///
        /// # Errors
        ///
        /// Returns Postgres's error.
        pub fn batch_execute(&mut self, sql: &str) -> Result<()> {
            Ok(self.handle.block_on(self.$field.batch_execute(sql))?)
        }

        /// Runs one statement and returns how many rows it changed.
        ///
        /// # Errors
        ///
        /// Returns Postgres's error.
        pub fn execute(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
            Ok(self.handle.block_on(self.$field.execute(sql, params))?)
        }

        /// Runs one statement and returns its rows.
        ///
        /// # Errors
        ///
        /// Returns Postgres's error.
        pub fn query(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>> {
            Ok(self.handle.block_on(self.$field.query(sql, params))?)
        }

        /// Runs one statement that returns exactly one row.
        ///
        /// # Errors
        ///
        /// Returns Postgres's error, or an error when the statement returns no row or several.
        pub fn query_one(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row> {
            Ok(self.handle.block_on(self.$field.query_one(sql, params))?)
        }

        /// Runs one statement that returns at most one row.
        ///
        /// # Errors
        ///
        /// Returns Postgres's error, or an error when the statement returns several rows.
        pub fn query_opt(
            &mut self,
            sql: &str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<Option<Row>> {
            Ok(self.handle.block_on(self.$field.query_opt(sql, params))?)
        }
    };
}

impl Client<'_> {
    blocking_calls!(client);

    /// Starts a transaction.
    ///
    /// # Errors
    ///
    /// Returns Postgres's error.
    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        let transaction = self.handle.block_on(self.client.transaction())?;
        Ok(Transaction {
            transaction,
            handle: self.handle,
        })
    }
}

impl Transaction<'_> {
    blocking_calls!(transaction);

    /// Commits the transaction.
    ///
    /// # Errors
    ///
    /// Returns Postgres's error.
    pub fn commit(self) -> Result<()> {
        Ok(self.handle.block_on(self.transaction.commit())?)
    }
}

/// What `ctx db status` reads.
#[derive(Debug, Serialize)]
pub struct Status {
    /// The newest migration applied.
    pub schema: u32,
    /// The revision `graph_head` names; none before the first load.
    pub revision: Option<i64>,
    pub records: i64,
    /// The records whose derived columns an older derivation wrote.
    pub below_derive_version: i64,
    pub derive_version: i32,
    pub source_records: i64,
    /// Who holds the graph still, when someone does.
    pub fenced_by: Option<String>,
    /// Each sign-in that holds the rights of a group role, with those roles.
    pub members: Vec<Member>,
}

/// One sign-in, a role that may log in, and the group roles whose rights it holds.
#[derive(Debug, Serialize)]
pub struct Member {
    pub user: String,
    pub roles: Vec<String>,
}

/// The oldest schema `ctx db status` reads: it reads the tables of migrations 1 and 2.
const STATUS_SCHEMA: i32 = 2;

/// Reads the schema version, the graph's revision, the record counts, the fence and each
/// sign-in's group roles, in one snapshot.
///
/// A sign-in holds a group role when it holds that role's rights, directly or through other
/// roles it inherits, or can take them with `SET ROLE`: a membership that only lets it
/// administer the role, as a role's creator holds, is not counted, nor is a superuser, which
/// holds every right anyway.
///
/// # Errors
///
/// Returns an error when the database holds no ctx schema or one older than 2, or a read fails.
pub fn status(db: &Db) -> Result<Status> {
    db.blocking(|client| {
        let mut transaction = client.transaction()?;
        transaction.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")?;
        let migrated: bool = transaction
            .query_one("SELECT to_regclass('schema_migration') IS NOT NULL", &[])?
            .try_get(0)?;
        let schema: i32 = if migrated {
            transaction
                .query_one(
                    "SELECT coalesce(max(version), 0) FROM schema_migration",
                    &[],
                )?
                .try_get(0)?
        } else {
            0
        };
        ensure!(
            schema > 0,
            "ctx db: the database at {} holds no ctx schema; ctx db migrate makes it",
            db.address()
        );
        ensure!(
            schema >= STATUS_SCHEMA,
            "ctx db: the database at {} holds ctx schema {schema}; ctx db status reads schema \
             {STATUS_SCHEMA} or later, which ctx db migrate makes",
            db.address()
        );
        let revision: Option<i64> = transaction
            .query_opt("SELECT revision_id FROM graph_head", &[])?
            .map(|row| row.try_get(0))
            .transpose()?;
        let counts = transaction.query_one(
            "SELECT count(*), count(*) FILTER (WHERE derive_version < $1) FROM record",
            &[&DERIVE_VERSION],
        )?;
        let source_records: i64 = transaction
            .query_one("SELECT count(*) FROM source_record", &[])?
            .try_get(0)?;
        // No row, and a row whose fenced_by is NULL, both read as no fence.
        let fenced_by: Option<String> = transaction
            .query_opt("SELECT fenced_by FROM config_state", &[])?
            .map(|row| row.try_get::<_, Option<String>>(0))
            .transpose()?
            .flatten();
        let members: Vec<Member> = transaction
            .query(
                "SELECT u.rolname::text, array_agg(r.rolname::text ORDER BY r.rolname::text)
                   FROM pg_roles u CROSS JOIN pg_roles r
                  WHERE u.rolcanlogin AND NOT u.rolsuper AND r.rolname = ANY($1)
                    AND (pg_has_role(u.oid, r.oid, 'USAGE') OR pg_has_role(u.oid, r.oid, 'SET'))
                  GROUP BY u.rolname
                  ORDER BY u.rolname",
                &[&ROLES.as_slice()],
            )?
            .iter()
            .map(|row| -> Result<Member> {
                Ok(Member {
                    user: row.try_get(0)?,
                    roles: row.try_get(1)?,
                })
            })
            .collect::<Result<_>>()?;
        transaction.commit()?;
        Ok(Status {
            schema: u32::try_from(schema).context("the schema version is negative")?,
            revision,
            records: counts.try_get(0)?,
            below_derive_version: counts.try_get(1)?,
            derive_version: DERIVE_VERSION,
            source_records,
            fenced_by,
            members,
        })
    })
}

/// `ctx db status`'s lines: the state, then one line for each sign-in that holds a group role.
///
/// # Errors
///
/// Returns the writer's error.
pub fn print_status(status: &Status, out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(
        out,
        "ctx db status: schema {}, revision {}, records {} ({} below derive version {}), source records {}, fenced {}",
        status.schema,
        status
            .revision
            .map_or_else(|| "none".to_owned(), |revision| revision.to_string()),
        status.records,
        status.below_derive_version,
        status.derive_version,
        status.source_records,
        status.fenced_by.as_deref().unwrap_or("no"),
    )?;
    for member in &status.members {
        writeln!(
            out,
            "ctx db status: member {}: {}",
            member.user,
            member.roles.join(", ")
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        on_this_machine, pool, Db, Manager, Password, CREATE_TIMEOUT, MAX_CONNECTIONS, WAIT_TIMEOUT,
    };
    use anyhow::{Context as _, Result};

    /// A caller that finds every connection in use waits a bounded time, as does a connection
    /// that is slow to open: a pool built without either timeout would wait for ever.
    #[test]
    fn the_pool_waits_a_bounded_time_for_a_connection() -> Result<()> {
        let pool = pool(Manager {
            config: "postgres://nobody@127.0.0.1:1/none".parse()?,
            password: Password::InUrl,
            tls: None,
            drivers: std::sync::Mutex::new(Vec::new()),
        })?;
        let timeouts = pool.timeouts();
        assert_eq!(timeouts.wait, Some(WAIT_TIMEOUT));
        assert_eq!(timeouts.create, Some(CREATE_TIMEOUT));
        assert_eq!(pool.status().max_size, MAX_CONNECTIONS);
        Ok(())
    }

    #[test]
    fn an_invalid_url_does_not_repeat_its_password() -> Result<()> {
        for (url, secrets) in [
            // The fixtures' passwords say not-a-secret, so the public text check knows them.
            (
                "POSTGRES://user:private-not-a-secret@localhost/db?sslmode=disable",
                &["private-not-a-secret"][..],
            ),
            (
                "postgres://user:not-a-secret@suffix-password@localhost/db",
                &["suffix-password"][..],
            ),
            // An '@' and then a '/' in the password would put its middle in the host, which
            // an error names and a resolver is asked for.
            (
                "postgres://u:pw@leakhost/restsecret@127.0.0.1:1/db",
                &["leakhost", "restsecret"][..],
            ),
            // The driver takes the user and password up to the first '@', even past a '?'.
            (
                "postgres://u:not-a-secret?x@leakhost/restsecret@127.0.0.1:1/db",
                &["leakhost", "restsecret"][..],
            ),
        ] {
            let error = Db::connect(url, Password::InUrl, None)
                .err()
                .context("the invalid URL was accepted")?;
            let message = format!("{error:#}");
            assert!(
                message.contains("the database URL does not parse"),
                "{message}"
            );
            for secret in secrets {
                assert!(!message.contains(secret), "{message}");
            }
        }
        // Control: past the user and the host, an '@' in an option is no part of the password,
        // so the URL is taken and the connection tried. (With no user before the host, the
        // driver itself reads up to an option's '@' as the user, and the URL cannot work.)
        let url = "postgres://u%40p@127.0.0.1:1/db?application_name=a@b&connect_timeout=2";
        let error = Db::connect(url, Password::InUrl, None)
            .err()
            .context("a connection to port 1 was made")?;
        let message = format!("{error:#}");
        assert!(
            message.starts_with("ctx db: connect 127.0.0.1:1: "),
            "{url}: {message}"
        );
        Ok(())
    }

    /// libpq spells a certificate check in the URL; here the authority is its own setting.
    #[test]
    fn a_url_that_asks_libpq_to_check_the_certificate_says_where_the_check_is() -> Result<()> {
        // `require` with no authority would need TLS that checks nothing.
        for mode in ["verify-ca", "verify-full", "require"] {
            let error = Db::connect(
                &format!("postgres://user:secret@127.0.0.1:1/db?sslmode={mode}"),
                Password::InUrl,
                None,
            )
            .err()
            .context("a libpq certificate mode was accepted")?;
            let message = format!("{error:#}");
            assert!(
                message.contains(&format!("sslmode={mode}")) && message.contains("CTX_DATABASE_CA"),
                "{message}"
            );
            assert!(!message.contains("secret"), "{message}");
        }
        Ok(())
    }

    /// An access token is worth far more than a database password, so it is sent only over TLS
    /// or to this machine itself, where a local proxy carries it on.
    #[test]
    fn a_metadata_token_goes_only_over_tls_or_to_this_machine() -> Result<()> {
        for host in ["192.0.2.1", "db.example.com"] {
            let error = Db::connect(
                &format!("postgres://user@{host}:5432/db"),
                Password::GoogleMetadata,
                None,
            )
            .err()
            .context("a token would have gone to another machine without TLS")?;
            let message = format!("{error:#}");
            assert!(
                message.contains("(CTX_DATABASE_PASSWORD google-metadata) needs CTX_DATABASE_CA"),
                "{host}: {message}"
            );
        }
        // Control: the same rule takes a database on this machine, read without a connection,
        // so no token is fetched.
        for (url, local) in [
            ("postgres://user@127.0.0.1:5432/db", true),
            ("postgres://user@localhost:5432/db", true),
            ("postgres://user@[::1]:5432/db", true),
            ("host=/var/run/postgresql user=user", true),
            ("postgres://user@192.0.2.1:5432/db", false),
            ("host=localhost hostaddr=192.0.2.1 user=user", false),
            ("host=localhost,192.0.2.1 user=user", false),
        ] {
            let config: tokio_postgres::Config = url.parse()?;
            assert_eq!(on_this_machine(&config), local, "{url}");
        }
        Ok(())
    }
}
