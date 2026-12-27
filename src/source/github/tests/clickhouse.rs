//! The event store's two queries, the bounds and the window, sent by the store client itself to a
//! real `ClickHouse` of release 26.8, as a user set up like the GitHub event store's fetch login:
//! a read-only settings profile whose limits a query cannot change, and `SELECT` on
//! `events.github_lane` alone. The client sends no `ClickHouse` credentials, so a front door in
//! the test signs each query in as that user, as the store's front door does.
//! The test makes the database `events` and the login, and fails on a server that has either, so
//! it needs a server of its own: each run of `scripts/test-clickhouse` starts one and prints
//! `CTX_TEST_CLICKHOUSE_URL`. Without that variable the test says it skipped and passes, but
//! under `CI` it fails.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::{Arc, Mutex};

use anyhow::ensure;
use axum::{extract::RawQuery, http::StatusCode, routing::post, Router};
use chrono::{TimeDelta, Timelike};

use super::super::bus::{owners, Liveness, Mode, PAGE};
use super::super::cursor_state::Catalog;
use super::fixtures::*;

const CHILD: &str = "CTX_TEST_CLICKHOUSE_NOW";
const SERVER: &str = "CTX_TEST_CLICKHOUSE_URL";
/// The fetch login, which the front door signs every query in as.
const USER: &str = "ctx_fetch";

/// The fetch login's settings profile: read-only, at most 20,000 result rows, and no setting a
/// query may change.
const PROFILE: &str = "CREATE SETTINGS PROFILE ctx_fetch SETTINGS \
    readonly = 1 READONLY, max_execution_time = 60 READONLY, \
    timeout_overflow_mode = 'throw' READONLY, max_threads = 2 READONLY, \
    max_memory_usage = 2000000000 READONLY, max_bytes_to_read = 2000000000 READONLY, \
    read_overflow_mode = 'throw' READONLY, max_result_rows = 20000 READONLY, \
    result_overflow_mode = 'throw' READONLY, apply_patch_parts READONLY, \
    apply_deleted_mask READONLY, use_query_cache READONLY, log_comment = 'ctx_fetch' READONLY";

#[test]
fn the_store_queries_answer_on_clickhouse_as_a_read_only_user() -> Result<()> {
    if let Ok(now) = std::env::var(CHILD) {
        return reads_the_lane(at(&now)?);
    }
    let Some(server) = Server::from_environment()? else {
        return Ok(());
    };
    let now = Utc::now()
        .with_nanosecond(0)
        .context("rounding the test clock")?;
    let key = format!("ctx-fetch-{}-{}", std::process::id(), now.timestamp());
    server.load(now, &key)?;
    let door = FrontDoor::open(&server, &key)?;
    // Control: the door signs in as the fetch login, under its profile and with its one grant,
    // so the store client's queries below run as that login.
    assert_eq!(
        door.ask(
            "SELECT currentUser(), getSetting('readonly'), getSetting('max_execution_time'), \
             getSetting('max_result_rows') FORMAT TSV"
        )?,
        format!("{USER}\t1\t60\t20000\n")
    );
    assert_eq!(
        door.ask("SHOW GRANTS FORMAT TSV")?,
        format!("GRANT SELECT ON events.github_lane TO {USER}\n")
    );
    let output = child("the_store_queries_answer_on_clickhouse_as_a_read_only_user")?
        .env(
            CHILD,
            now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
        .env("CTX_GITHUB_EVENTS", "on")
        .env("CTX_GITHUB_EVENTS_URL", &door.url)
        .env_remove("CTX_GITHUB_EVENTS_PROXY")
        .env_remove("CTX_GITHUB_EVENTS_AUDIENCE")
        .env_remove("CTX_GITHUB_EVENTS_ADDRESS")
        .output()?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    let refusals = door.refusals()?;
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{stderr}\nWhat the store refused:\n{refusals}"
    );
    // One bounds query and two window pages, each answered.
    assert_eq!(door.statuses("maxOrNull(written_at)")?, [200]);
    assert_eq!(door.statuses("ORDER BY written_at, subject")?, [200, 200]);
    Ok(())
}

/// The child's side: the store loads from the environment and reads its bounds, then the window
/// of the last 30 minutes for the owner `example-org`, as a fetch does.
fn reads_the_lane(now: DateTime<Utc>) -> Result<()> {
    let Mode::Events(store) = Mode::load()? else {
        return Err(anyhow!("CTX_GITHUB_EVENTS=on did not load the event store"));
    };
    let Liveness::Live(window) = store.bounds(now)? else {
        return Err(anyhow!("the event store read as stale"));
    };
    // The oldest row of the whole lane, though over an hour old; the newest row, 30 seconds old,
    // is live, and the window ends a minute before the clock.
    assert_eq!(window.oldest, now - TimeDelta::hours(2));
    assert_eq!(window.to, now - TimeDelta::minutes(1));
    let tasks = repo("Example-Org", "tasks");
    let bulk = repo("example-org", "bulk");
    let other = repo("other-org", "tasks");
    let batch = store.window(
        window,
        now - TimeDelta::minutes(30),
        owners([&tasks, &bulk]),
    )?;
    // The owner's rows in either spelling of its name, and none before or after the window.
    let keys: BTreeSet<_> = batch
        .events(&tasks)
        .map(|event| event.key.as_str())
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from(["github.lower-case-owner", "github.mixed-case-owner"])
    );
    assert_eq!(batch.events(&bulk).count(), PAGE);
    assert_eq!(batch.events(&other).count(), 0);
    // The installation delivery came back: it refreshes installation 42's listing alone.
    let catalog = Catalog {
        scope: String::new(),
        checked: now - TimeDelta::hours(1),
        repos: BTreeMap::new(),
    };
    let request = request(BTreeMap::new())?;
    assert!(batch.refreshes(&[42], &catalog, &request, window.to));
    assert!(!batch.refreshes(&[7], &catalog, &request, window.to));
    Ok(())
}

/// This test binary, set to run only the test `name` of this module, for a child that reads
/// the environment it is given.
fn child(name: &str) -> Result<std::process::Command> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.args([
        "--exact",
        &format!(
            "{}::{name}",
            module_path!().trim_start_matches("ctx_memory::")
        ),
        "--nocapture",
    ]);
    Ok(command)
}

/// The time as the lane stores it.
fn written(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

/// A lane row: `subject` after `notifications.github.`, written at `written_at`, whose delivery
/// envelope is keyed `key`, names the GitHub event `event` and carries `body` when given.
fn lane_row(
    written_at: DateTime<Utc>,
    subject: &str,
    key: &str,
    event: &str,
    body: Option<String>,
) -> Value {
    let mut envelope = json!({"source": "github", "dedupe_key": format!("github.{key}"),
        "github_event": event});
    if let (Some(body), Some(fields)) = (body, envelope.as_object_mut()) {
        fields.insert("github_body".to_owned(), json!(body));
    }
    json!({"subject": format!("notifications.github.{subject}"), "written_at": written(written_at),
        "body": envelope.to_string()})
}

/// The lane's rows beside the bulk: those the window returns, from the owner under two spellings
/// of its name and from an installation, and those it does not, from before the window, from
/// another owner and from after the window's end. The oldest is two hours old and the newest 30
/// seconds, so the window ends a minute before the clock.
fn rows(now: DateTime<Utc>) -> Vec<Value> {
    let installation = json!({"action": "created", "installation": {"id": 42}}).to_string();
    vec![
        lane_row(
            now - TimeDelta::hours(2),
            "other-org.tasks.issue.1",
            "oldest",
            "issues",
            None,
        ),
        lane_row(
            now - TimeDelta::minutes(40),
            "example-org.tasks.issue.5",
            "before-the-window",
            "issues",
            None,
        ),
        lane_row(
            now - TimeDelta::minutes(20),
            "unknown.unknown.installation",
            "installation",
            "installation",
            Some(installation),
        ),
        lane_row(
            now - TimeDelta::minutes(4),
            "other-org.tasks.issue.2",
            "other-owner",
            "issues",
            None,
        ),
        lane_row(
            now - TimeDelta::minutes(3),
            "example-org.tasks.issue.9",
            "lower-case-owner",
            "issues",
            None,
        ),
        lane_row(
            now - TimeDelta::seconds(90),
            "Example-Org.Tasks.issue.7.comment.8",
            "mixed-case-owner",
            "issue_comment",
            None,
        ),
        lane_row(
            now - TimeDelta::seconds(30),
            "example-org.tasks.issue.11",
            "after-the-window",
            "issues",
            None,
        ),
    ]
}

/// The test `ClickHouse`: its URL without credentials, and the user that sets it up.
struct Server {
    client: reqwest::blocking::Client,
    url: reqwest::Url,
    user: String,
    password: Option<String>,
}

impl Server {
    /// The server `CTX_TEST_CLICKHOUSE_URL` names, or `None` once the skip is said. Under `CI` a
    /// missing URL fails the test.
    fn from_environment() -> Result<Option<Self>> {
        let url = match std::env::var(SERVER) {
            Ok(url) if !url.trim().is_empty() => url,
            _ => {
                ensure!(
                    std::env::var_os("CI").is_none(),
                    "{SERVER} is unset: CI starts the test ClickHouse with \
                     scripts/test-clickhouse, and the event-store test may not pass there by \
                     skipping"
                );
                let _ = std::io::stderr().write_all(
                    format!("skipped: {SERVER} is unset (github::tests::clickhouse)\n").as_bytes(),
                );
                return Ok(None);
            }
        };
        let mut url = reqwest::Url::parse(&url).with_context(|| format!("{SERVER} is no URL"))?;
        let user = if url.username().is_empty() {
            "default".to_owned()
        } else {
            url.username().to_owned()
        };
        let password = url.password().map(str::to_owned);
        url.set_username("")
            .map_err(|()| anyhow!("{SERVER} cannot drop its user"))?;
        url.set_password(None)
            .map_err(|()| anyhow!("{SERVER} cannot drop its password"))?;
        Ok(Some(Self {
            client: reqwest::blocking::Client::builder().no_proxy().build()?,
            url,
            user,
            password,
        }))
    }

    /// Runs `sql` as the setup user, with `params` as its query parameters.
    fn run(&self, sql: &str, params: &[(&str, String)]) -> Result<()> {
        let response = self
            .client
            .post(self.url.clone())
            .query(params)
            .basic_auth(&self.user, self.password.as_deref())
            .body(sql.to_owned())
            .send()
            .with_context(|| format!("sending {sql:.80}"))?;
        let status = response.status();
        let answer = response.text()?;
        ensure!(
            status.is_success(),
            "the test ClickHouse refused {sql:.80}: HTTP {status}: {answer}"
        );
        Ok(())
    }

    /// Makes the store's lane, with [`rows`] and a page of one owner's rows, and the fetch login,
    /// whose password is `key`. Each statement creates and none drops or replaces, so on a server
    /// that already holds the database `events`, the fetch login or its profile, the test fails
    /// and leaves them as they were.
    fn load(&self, now: DateTime<Utc>, key: &str) -> Result<()> {
        self.run("CREATE DATABASE events", &[]).context(
            "the test makes the database events, so it needs a ClickHouse of its own, as each \
             run of scripts/test-clickhouse starts",
        )?;
        // The store's columns and sort order.
        self.run(
            "CREATE TABLE events.github_lane (subject String, written_at DateTime64(3, 'UTC'), \
             body String) ENGINE = MergeTree ORDER BY (written_at, subject)",
            &[],
        )?;
        let mut insert = String::from("INSERT INTO events.github_lane FORMAT JSONEachRow\n");
        for row in rows(now) {
            writeln!(insert, "{row}")?;
        }
        self.run(&insert, &[])?;
        // A full page of the owner's rows, a millisecond apart and older than the rest of the
        // window, so that the window reads them on its first page and the rest on a second.
        self.run(
            &format!(
                "INSERT INTO events.github_lane SELECT \
                 concat('notifications.github.example-org.bulk.issue.', toString(number)), \
                 {{start:DateTime64(3, 'UTC')}} + toIntervalMillisecond(number), \
                 concat('{{\"source\":\"github\",\"dedupe_key\":\"github.bulk-', \
                 toString(number), '\",\"github_event\":\"issues\"}}') FROM numbers({PAGE})"
            ),
            &[("param_start", written(now - TimeDelta::minutes(25)))],
        )?;
        self.run(PROFILE, &[])?;
        self.run(
            &format!(
                "CREATE USER {USER} IDENTIFIED WITH sha256_password BY '{key}' \
                 SETTINGS PROFILE '{USER}'"
            ),
            &[],
        )?;
        self.run(
            &format!("GRANT SELECT ON events.github_lane TO {USER}"),
            &[],
        )
    }
}

/// A statement the front door passed on and the server's answer: its status, and its body when
/// it refused.
struct Forwarded {
    sql: String,
    status: u16,
    refusal: Option<String>,
}

/// The front door: it passes each query on to the test server signed in as [`USER`], as the
/// store's front door does for the fetch job, and logs it.
struct FrontDoor {
    _runtime: tokio::runtime::Runtime,
    url: String,
    log: Arc<Mutex<Vec<Forwarded>>>,
}

impl FrontDoor {
    fn open(server: &Server, key: &str) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let url = format!("http://{}/", listener.local_addr()?);
        let client = reqwest::Client::builder().no_proxy().build()?;
        let (upstream, key) = (server.url.clone(), key.to_owned());
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&log);
        let door = Router::new().route(
            "/",
            post(move |RawQuery(query): RawQuery, sql: String| {
                let (client, mut target) = (client.clone(), upstream.clone());
                let (key, seen) = (key.clone(), Arc::clone(&seen));
                async move {
                    target.set_query(query.as_deref());
                    let answer = async {
                        let response = client
                            .post(target)
                            .header("X-ClickHouse-User", USER)
                            .header("X-ClickHouse-Key", key)
                            .body(sql.clone())
                            .send()
                            .await?;
                        let status = response.status().as_u16();
                        Ok::<_, reqwest::Error>((status, response.text().await?))
                    }
                    .await;
                    let (status, body) = answer.unwrap_or_else(|error| (502, format!("{error:#}")));
                    if let Ok(mut seen) = seen.lock() {
                        seen.push(Forwarded {
                            sql,
                            status,
                            refusal: (status != 200).then(|| body.clone()),
                        });
                    }
                    (
                        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                        body,
                    )
                }
            }),
        );
        runtime.spawn(async move { axum::serve(listener, door).await });
        Ok(Self {
            _runtime: runtime,
            url,
            log,
        })
    }

    /// Sends `sql` through the door, as the store client does, and returns the answer.
    fn ask(&self, sql: &str) -> Result<String> {
        let response = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()?
            .post(&self.url)
            .body(sql.to_owned())
            .send()?;
        let status = response.status();
        let answer = response.text()?;
        ensure!(
            status.is_success(),
            "the front door answered {sql:?} with HTTP {status}: {answer}"
        );
        Ok(answer)
    }

    /// The status of the answer to each statement the door passed on that holds `marker`.
    fn statuses(&self, marker: &str) -> Result<Vec<u16>> {
        Ok(self
            .log
            .lock()
            .map_err(|_| anyhow!("the front door's log was poisoned"))?
            .iter()
            .filter(|forwarded| forwarded.sql.contains(marker))
            .map(|forwarded| forwarded.status)
            .collect())
    }

    /// Each refusal the door passed back, with its status.
    fn refusals(&self) -> Result<String> {
        Ok(self
            .log
            .lock()
            .map_err(|_| anyhow!("the front door's log was poisoned"))?
            .iter()
            .filter_map(|forwarded| {
                let refusal = forwarded.refusal.as_deref()?;
                Some(format!("HTTP {}: {}", forwarded.status, refusal.trim()))
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }
}
