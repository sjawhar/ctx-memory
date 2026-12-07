//! A fill fetch the REST request budget stopped. The next `ctx fetch` reads on from where the
//! stopped one left off, so its `rest-budget` facts-unread lines are retryable and the driver
//! fills again; a budget too small to finish still leaves facts unread, and facts still unread
//! at `--fill-runs` make the fill `UNKNOWN`.
//!
//! The emulated GitHub holds three repositories in one installation, listed in this order:
//! `example-org/alpha`, unchanged unless a test changes it; `example-org/busy`, whose issues
//! feed lists five pull requests changed after the setup run, each costing three follow-up
//! listings; and `example-org/quiet`, which the GraphQL pre-pass finds unchanged, whose pull
//! request #601 is on the watch list and asks the person for a code-owner review, so its facts
//! need one REST read of the base branch's rules. A budget of 10 requests pays for busy's feed
//! and the follow-ups of #1 to #3, and stops the run with one line for busy's stopped feed and
//! one for #601's unread facts.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{anyhow, ensure};

use super::*;
use support::fake_http::{Recorded, Response};

/// The window end of the setup run, which stands in for production's last run.
const SETUP_END: &str = "2026-10-27T00:00:00Z";
/// The window end of the first fetch after it.
const FIRST_END: &str = "2026-10-27T01:00:00Z";
/// The window end of the second.
const SECOND_END: &str = "2026-10-27T02:00:00Z";
/// The head of every pull request.
const HEAD: &str = "1111111111111111111111111111111111111111";
const PERSON: &str = "example-person";

/// The line a fetch logs for busy's feed the budget stopped, whose item count it cannot know.
const BUSY_STOPPED: &str = r#"{"event":"facts-unread","stream":"github:example-org/busy","reason":"rest-budget","count":null,"retryable":true}"#;
/// The line a fetch logs for #601, whose base branch's rules the budget left unread.
const QUIET_UNREAD: &str = r#"{"event":"facts-unread","stream":"github:example-org/quiet","reason":"rest-budget","count":1,"retryable":true}"#;

/// The emulated GitHub's data, and every request it received, as `<method> <target>`.
#[derive(Default)]
struct Github {
    /// The pull requests of `example-org/alpha`: none until a test adds one.
    alpha: Vec<Value>,
    /// The pull requests of `example-org/busy`: none until the setup run has run.
    busy: Vec<Value>,
    requests: Vec<String>,
}

/// Pull request `number` of `example-org/<repo>`, by a person, changed at `updated`.
fn pull(repo: &str, number: u64, updated: &str) -> Value {
    json!({
        "id": 7000 + number, "number": number, "title": format!("Change {number}"),
        "body": "a change", "state": "open", "user": {"login": "ada", "id": 1, "type": "User"},
        "updated_at": updated,
        "html_url": format!("https://github.com/example-org/{repo}/pull/{number}"),
        "pull_request": {
            "url": format!("https://api.github.com/repos/example-org/{repo}/pulls/{number}"),
        },
    })
}

/// The GraphQL facts of pull request `number` of `example-org/<repo>`; `code_owner` makes it
/// ask the person for a code-owner review.
fn item(repo: &str, number: u64, code_owner: bool) -> Value {
    let page = json!({"hasNextPage": false, "hasPreviousPage": false});
    let reviewer = json!({"__typename": "User", "login": PERSON});
    let (requests, timeline) = if code_owner {
        (
            json!([{"asCodeOwner": true, "requestedReviewer": reviewer}]),
            json!([{"__typename": "ReviewRequestedEvent", "createdAt": "2026-10-26T12:00:00Z",
                "actor": {"__typename": "User", "login": "ada"}, "requestedReviewer": reviewer}]),
        )
    } else {
        (json!([]), json!([]))
    };
    json!({
        "__typename": "PullRequest", "number": number, "state": "OPEN", "isDraft": false,
        "title": "A change", "url": format!("https://github.com/example-org/{repo}/pull/{number}"),
        "headRefOid": HEAD, "baseRefName": "main", "baseRef": null,
        "reviewDecision": "REVIEW_REQUIRED",
        "assignees": {"pageInfo": page, "nodes": []},
        "reviewRequests": {"pageInfo": page, "nodes": requests},
        "timelineItems": {"pageInfo": page, "nodes": timeline},
    })
}

/// The GraphQL facts of a pull request's head, whose one required check passed.
fn head_facts() -> Value {
    let page = json!({"hasNextPage": false, "hasPreviousPage": false});
    json!({
        "headRefOid": HEAD,
        "latestOpinionatedReviews": {"pageInfo": page, "nodes": []},
        "commits": {"nodes": [{"commit": {"oid": HEAD, "statusCheckRollup": {"contexts": {
            "pageInfo": {"hasNextPage": false, "hasPreviousPage": false, "endCursor": null},
            "nodes": [{"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                "conclusion": "SUCCESS", "completedAt": "2026-10-26T12:00:00Z", "isRequired": true}],
        }}}}]},
    })
}

/// The query parameter `key` of the request target `target`, decoded.
fn param(target: &str, key: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.replace("%3A", ":").replace("%7C", "|"))
}

impl Github {
    fn pulls(&self, repo: &str) -> &[Value] {
        match repo {
            "alpha" => &self.alpha,
            "busy" => &self.busy,
            _ => &[],
        }
    }

    fn answer(&self, request: &Recorded) -> Result<Response> {
        let path = request.path.as_str();
        let ok = |body: Value| Ok(Response::json(200, body.to_string()));
        if path == "/app/installations/1000002/access_tokens" {
            return Ok(Response::json(
                201,
                json!({"token": "ghs_fixture", "expires_at": "2099-01-01T00:00:00Z"}).to_string(),
            ));
        }
        if path == "/installation/repositories" {
            return ok(json!({"total_count": 3, "repositories": [
                {"id": 9000, "full_name": "example-org/alpha", "default_branch": "main"},
                {"id": 9001, "full_name": "example-org/busy", "default_branch": "main"},
                {"id": 9002, "full_name": "example-org/quiet", "default_branch": "main"},
            ]}));
        }
        if path == "/graphql" {
            return ok(self.graphql(request)?);
        }
        if path == "/repos/example-org/quiet/rules/branches/main" {
            return ok(json!([{"type": "pull_request", "parameters": {
                "require_code_owner_review": true, "required_approving_review_count": 1}}]));
        }
        if let Some(repo) = path
            .strip_prefix("/repos/example-org/")
            .and_then(|rest| rest.strip_suffix("/issues"))
        {
            // The issues feed: the items changed since `since`, oldest first.
            let since = param(&request.target, "since").unwrap_or_default();
            let changed = |pull: &&Value| {
                pull.get("updated_at")
                    .and_then(Value::as_str)
                    .is_some_and(|updated| updated >= since.as_str())
            };
            let mut listed: Vec<Value> = self.pulls(repo).iter().filter(changed).cloned().collect();
            listed.sort_by_key(|pull| {
                pull.get("updated_at")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            return ok(Value::Array(listed));
        }
        if path.ends_with("/comments") || path.ends_with("/reviews") {
            return ok(json!([]));
        }
        Ok(Response::json(
            404,
            json!({"message": format!("no answer for {path}")}).to_string(),
        ))
    }

    /// A GraphQL answer: item facts, head facts, or the pre-pass's newest change of each
    /// repository it names.
    fn graphql(&self, request: &Recorded) -> Result<Value> {
        let body: Value = serde_json::from_str(&request.body)?;
        let query = body
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let variables = body.get("variables").cloned().unwrap_or_default();
        let repo = variables
            .get("n")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let numbers: Vec<u64> = (0..)
            .map_while(|index| variables.get(format!("i{index}")).and_then(Value::as_u64))
            .collect();
        let mut aliases = serde_json::Map::new();
        if query.contains("issueOrPullRequest") {
            for (index, number) in numbers.iter().enumerate() {
                let code_owner = repo == "quiet" && *number == 601;
                aliases.insert(format!("i{index}"), item(repo, *number, code_owner));
            }
            return Ok(json!({"data": {"repository": aliases}}));
        }
        if query.contains("pullRequest(number:") {
            for index in 0..numbers.len() {
                aliases.insert(format!("i{index}"), head_facts());
            }
            return Ok(json!({"data": {"repository": aliases}}));
        }
        let names = (0..).map_while(|index| {
            variables
                .get(format!("n{index}"))
                .and_then(Value::as_str)
                .map(|name| (index, name))
        });
        for (index, name) in names {
            let newest = self
                .pulls(name)
                .iter()
                .filter_map(|pull| pull.get("updated_at").and_then(Value::as_str))
                .max()
                .unwrap_or("2026-01-01T00:00:00Z");
            aliases.insert(
                format!("r{index}"),
                json!({"pushedAt": null, "defaultBranchRef": null, "issues": {"nodes": []},
                    "pullRequests": {"nodes": [{"updatedAt": newest}]}}),
            );
        }
        Ok(json!({"data": aliases}))
    }
}

/// A scratch directory, a tree and a data directory read through the emulated GitHub.
struct Scenario {
    root: PathBuf,
    api: SocketAddr,
    github: Arc<Mutex<Github>>,
    /// The seed that puts `example-org/quiet#601` on the watch list.
    seed: PathBuf,
}

impl Scenario {
    /// A data directory a setup run at a budget of 600 fetched, so every stream is settled as
    /// production's are when C1 copies them; then busy's five pull requests change.
    fn settled(label: &str) -> Result<Self> {
        let root = support::scratch(label)?;
        fs::create_dir_all(root.join("tree"))?;
        let github = Arc::new(Mutex::new(Github::default()));
        let serving = Arc::clone(&github);
        let api = support::fake_http::serve("an emulated GitHub", move |request, _| {
            let mut github = serving
                .lock()
                .map_err(|_| anyhow!("the emulated GitHub's lock is poisoned"))?;
            github
                .requests
                .push(format!("{} {}", request.method, request.target));
            github.answer(request)
        })?;
        let seed = root.join("seed.txt");
        fs::write(&seed, "github:example-org/quiet#601\n")?;
        let scenario = Self {
            root,
            api,
            github,
            seed,
        };
        let setup = scenario.fetch(600, SETUP_END, false)?;
        ensure!(
            setup.output.status.success() && setup.lines("facts-unread").is_empty(),
            "the setup run: {}",
            setup.stderr()
        );
        scenario.github()?.busy = (1..=5)
            .map(|number| pull("busy", number, &format!("2026-10-27T00:0{number}:00Z")))
            .collect();
        Ok(scenario)
    }

    fn github(&self) -> Result<MutexGuard<'_, Github>> {
        self.github
            .lock()
            .map_err(|_| anyhow!("the emulated GitHub's lock is poisoned"))
    }

    /// Writes `name` under the scenario's root: the tree's `ctx.toml`, its REST request budget
    /// `budget`.
    fn config(&self, name: &str, budget: u32) -> Result<PathBuf> {
        let path = self.root.join(name);
        fs::write(
            &path,
            format!(
                "{}agent_logins = [\"*-agent\"]\nrequest_budget = {budget}\nfacts_query_budget = 1000\n",
                config()
            ),
        )?;
        Ok(path)
    }

    fn environment(&self, command: &mut Command) {
        command
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("CTX_GITHUB_API", format!("http://{}", self.api))
            .env(
                "CTX_CREDENTIAL_GITHUB_APP",
                support::fake_github::FakeGithub::app_credential(),
            )
            .env("CTX_GITHUB_INSTALLATIONS", "1000002");
        for name in [
            "CTX_SERVER",
            "CTX_SERVER_AUDIENCE",
            "CTX_IMPERSONATE_SA",
            "CTX_MEMORY",
            "CTX_MEMORY_REMOTE",
            "CTX_EXCLUDE",
            "CTX_LEASE_BUCKET",
            "CLOUD_RUN_JOB",
            "CTX_EMBED_MODEL",
            "CTX_SECRET_GITHUB_APP",
            "CTX_CREDENTIAL_GITHUB_APP_FILE",
            "CTX_SECRET_GITHUB_TOKENS",
            "CTX_GITHUB_EXCLUDE_REPOSITORY_IDS",
        ] {
            command.env_remove(name);
        }
    }

    /// One `ctx fetch --source github` on the data directory, as the driver runs it, for the
    /// window that ends at `window_end`, at the REST request budget `budget`, and with
    /// `--watch-items` naming #601 when `seeded`.
    fn fetch(&self, budget: u32, window_end: &str, seeded: bool) -> Result<Fetch> {
        self.config("tree/ctx.toml", budget)?;
        let before = self.github()?.requests.len();
        let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
        command
            .arg("--memory")
            .arg(self.root.join("tree"))
            .arg("--content-net")
            .args(["fetch", "--source", "github", "--window-end", window_end])
            .env("CTX_STATE_DIR", self.root.join("state"))
            .env("CTX_DATA_DIR", self.root.join("data"));
        if seeded {
            command.arg("--watch-items").arg(&self.seed);
        }
        self.environment(&mut command);
        let output = command.output().context("running ctx fetch")?;
        let requests = self
            .github()?
            .requests
            .iter()
            .skip(before)
            .filter(|request| request.starts_with("GET /repos/"))
            .cloned()
            .collect();
        Ok(Fetch { output, requests })
    }

    /// `scripts/eligibility-check` on a copy of the data directory from the setup run's window
    /// on, seeded with #601, at the REST request budget `budget` and with `--fill-runs` set to
    /// `fill_runs`.
    fn driver(&self, budget: u32, fill_runs: u32) -> Result<Driver> {
        let config = self.config(&format!("ctx-{budget}.toml"), budget)?;
        let mut windows = Vec::new();
        for entry in fs::read_dir(self.root.join("data/windows"))? {
            windows.push(entry?.file_name().to_string_lossy().into_owned());
        }
        let window = windows
            .into_iter()
            .min()
            .context("the setup run's window")?;
        let out = self.root.join("out");
        let mut command =
            Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/eligibility-check"));
        command
            .arg("--share")
            .arg(self.root.join("data"))
            .args(["--from", &window])
            .arg("--tree")
            .arg(self.root.join("tree"))
            .arg("--config")
            .arg(&config)
            .arg("--work")
            .arg(self.root.join("work"))
            .arg("--out")
            .arg(&out)
            .arg("--seed")
            .arg(&self.seed)
            .args(["--fill-runs", &fill_runs.to_string()])
            .env("CTX_BIN", env!("CARGO_BIN_EXE_ctx"));
        self.environment(&mut command);
        let output = command
            .output()
            .context("running scripts/eligibility-check")?;
        Ok(Driver { output, out })
    }
}

impl Drop for Scenario {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// What one `ctx fetch` did: its output, and the REST reads of repositories it made.
struct Fetch {
    output: Output,
    requests: Vec<String>,
}

impl Fetch {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    /// The lines of standard error for `event`.
    fn lines(&self, event: &str) -> Vec<String> {
        event_lines(&self.stderr(), event)
    }
}

/// The lines of `log` that are the source's JSON lines for `event`.
fn event_lines(log: &str, event: &str) -> Vec<String> {
    let event = format!("\"event\":\"{event}\"");
    log.lines()
        .filter(|line| line.starts_with('{') && line.contains(&event))
        .map(str::to_owned)
        .collect()
}

/// How many of `requests` hold `needle`.
fn count(requests: &[String], needle: &str) -> usize {
    requests
        .iter()
        .filter(|request| request.contains(needle))
        .count()
}

/// What one run of the driver did: its output, and its `--out` directory.
struct Driver {
    output: Output,
    out: PathBuf,
}

impl Driver {
    /// The facts-unread lines fill `fill` logged.
    fn unread(&self, fill: u32) -> Result<Vec<String>> {
        self.events(fill, "facts-unread")
    }

    /// The lines fill `fill` logged for `event`.
    fn events(&self, fill: u32, event: &str) -> Result<Vec<String>> {
        let log = fs::read_to_string(self.out.join(format!("fill-{fill}.log")))
            .with_context(|| format!("fill {fill}'s log"))?;
        Ok(event_lines(&log, event))
    }

    fn report(&self) -> Result<String> {
        fs::read_to_string(self.out.join("report.txt")).context("the driver's report")
    }
}

/// The first fetch stops at the budget with two `rest-budget` lines, both retryable: busy's
/// stopped feed, and #601, whose base branch's rules it could not read. The next fetch, at the
/// same budget and with no seed, reads on from where the first stopped: busy's feed after #3,
/// the last issue the first finished, so only #4 and #5 are followed; then #601's rules, as
/// the item stayed on the watch list. It leaves no facts unread.
#[test]
fn the_next_fetch_reads_on_after_a_rest_budget_stop() -> Result<()> {
    let scenario = Scenario::settled("rest-budget-reads-on")?;

    let first = scenario.fetch(10, FIRST_END, true)?;
    assert!(first.output.status.success(), "{}", first.stderr());
    assert_eq!(
        first.lines("facts-unread"),
        [BUSY_STOPPED, QUIET_UNREAD],
        "{}",
        first.stderr()
    );
    assert_eq!(first.requests.len(), 10, "{:#?}", first.requests);
    for number in 1..=3 {
        assert_eq!(
            count(&first.requests, &format!("/busy/issues/{number}/comments")),
            1
        );
    }
    assert_eq!(count(&first.requests, "/busy/issues/4/comments"), 0);
    assert_eq!(count(&first.requests, "/quiet/rules/branches/main"), 0);

    let second = scenario.fetch(10, SECOND_END, false)?;
    assert!(second.output.status.success(), "{}", second.stderr());
    assert_eq!(
        second.lines("facts-unread"),
        Vec::<String>::new(),
        "{}",
        second.stderr()
    );
    assert!(
        second.requests.first().is_some_and(|request| {
            request.starts_with("GET /repos/example-org/busy/issues?")
                && request.contains("since=2026-10-27T00%3A03%3A00Z")
        }),
        "{:#?}",
        second.requests
    );
    for number in 1..=3 {
        assert_eq!(
            count(&second.requests, &format!("/busy/issues/{number}/comments")),
            0
        );
    }
    for number in 4..=5 {
        assert_eq!(
            count(&second.requests, &format!("/busy/issues/{number}/comments")),
            1
        );
        assert_eq!(
            count(&second.requests, &format!("/busy/pulls/{number}/reviews")),
            1
        );
    }
    assert_eq!(count(&second.requests, "/quiet/rules/branches/main"), 1);
    let requests = second.lines("review-request");
    assert!(
        requests
            .iter()
            .any(|line| line.contains("\"item\":\"github:example-org/quiet#601\"")),
        "{requests:#?}"
    );
    Ok(())
}

/// The next fetch starts at the repository the budget stopped, not at the first one listed:
/// `alpha`, listed first and changed between the two fetches, is read after busy and quiet, at
/// the end of the round.
#[test]
fn the_next_fetch_starts_at_the_repository_the_budget_stopped() -> Result<()> {
    let scenario = Scenario::settled("rest-budget-start")?;
    let first = scenario.fetch(10, FIRST_END, true)?;
    assert_eq!(
        first.lines("facts-unread"),
        [BUSY_STOPPED, QUIET_UNREAD],
        "{}",
        first.stderr()
    );
    assert_eq!(
        count(&first.requests, "/alpha/"),
        0,
        "{:#?}",
        first.requests
    );
    scenario.github()?.alpha = vec![pull("alpha", 9, "2026-10-27T01:30:00Z")];

    let second = scenario.fetch(20, SECOND_END, false)?;
    assert_eq!(
        second.lines("facts-unread"),
        Vec::<String>::new(),
        "{}",
        second.stderr()
    );
    let position = |needle: &str| {
        second
            .requests
            .iter()
            .position(|request| request.contains(needle))
            .with_context(|| format!("no request for {needle}: {:#?}", second.requests))
    };
    let busy = position("/busy/issues?")?;
    let quiet = position("/quiet/rules/branches/main")?;
    let alpha = position("/alpha/issues?")?;
    assert_eq!(busy, 0, "{:#?}", second.requests);
    assert!(busy < quiet && quiet < alpha, "{:#?}", second.requests);
    Ok(())
}

/// Control: a next fetch whose budget cannot pay for the rest leaves facts unread, so the
/// empty list of [`the_next_fetch_reads_on_after_a_rest_budget_stop`] is not a blind reading.
/// It still reads on: it follows #4, and leaves #5 for the fetch after it.
#[test]
fn a_next_fetch_short_of_budget_still_leaves_facts_unread() -> Result<()> {
    let scenario = Scenario::settled("rest-budget-short")?;
    let first = scenario.fetch(10, FIRST_END, true)?;
    assert_eq!(
        first.lines("facts-unread"),
        [BUSY_STOPPED, QUIET_UNREAD],
        "{}",
        first.stderr()
    );

    let second = scenario.fetch(4, SECOND_END, false)?;
    let unread = second.lines("facts-unread");
    assert!(!unread.is_empty(), "{}", second.stderr());
    assert!(
        unread
            .iter()
            .all(|line| line.contains(r#""reason":"rest-budget""#)),
        "{unread:#?}"
    );
    assert_eq!(count(&second.requests, "/busy/issues/4/comments"), 1);
    assert_eq!(count(&second.requests, "/busy/issues/5/comments"), 0);
    Ok(())
}

/// The driver as C1 runs it: the first fill, which the budget stopped, logs only `rest-budget`
/// lines, so the driver fills again; the second fill reads #601's facts, which the first left
/// unread, logs no unread facts, and the check runs.
#[test]
fn the_driver_fills_again_after_a_rest_budget_stop_and_runs_the_check() -> Result<()> {
    let scenario = Scenario::settled("rest-budget-driver")?;
    let driver = scenario.driver(10, 5)?;
    let printed = stdout(&driver.output);
    assert_eq!(driver.unread(1)?, [BUSY_STOPPED, QUIET_UNREAD], "{printed}");
    assert_eq!(driver.unread(2)?, Vec::<String>::new(), "{printed}");
    // An empty list of unread facts is no reading of #601 unless the fill logged its request.
    let requests = driver.events(2, "review-request")?;
    assert!(
        requests
            .iter()
            .any(|line| line.contains("\"item\":\"github:example-org/quiet#601\"")),
        "{requests:#?}"
    );
    assert!(!driver.out.join("fill-3.log").exists(), "{printed}");
    assert!(
        printed
            .lines()
            .any(|line| line.starts_with("eligibility-check: check started ")),
        "{printed}"
    );
    assert_eq!(driver.output.status.code(), Some(0), "{printed}");
    assert!(
        printed.contains("summary: checks with inputs passed"),
        "{printed}"
    );
    // The check judged all five of busy's pull requests: #1 to #3 from the first fill, #4 and
    // #5 from the second.
    assert!(
        printed.lines().any(|line| line == "  rows verdict kept: 5"),
        "{printed}"
    );
    Ok(())
}

/// A fill still stopped at `--fill-runs` is unknown, and the check does not run: at a budget of
/// 4, each fill follows one more of busy's pull requests and stops again.
#[test]
fn a_fill_still_stopped_at_the_fill_run_limit_is_unknown() -> Result<()> {
    let scenario = Scenario::settled("rest-budget-limit")?;
    let driver = scenario.driver(4, 2)?;
    let printed = stdout(&driver.output);
    for fill in 1..=2 {
        let unread = driver.unread(fill)?;
        assert!(
            unread.contains(&BUSY_STOPPED.to_owned()),
            "fill {fill}: {unread:#?}"
        );
    }
    assert!(!driver.out.join("fill-3.log").exists(), "{printed}");
    assert_eq!(driver.output.status.code(), Some(1), "{printed}");
    let report = driver.report()?;
    assert!(
        report.starts_with("UNKNOWN: the fill run limit was reached with GitHub facts unread\n"),
        "{report}"
    );
    assert!(
        report
            .lines()
            .any(|line| line == "github:example-org/busy: item count unknown; reason=rest-budget"),
        "{report}"
    );
    assert!(!driver.out.join("rows.jsonl").exists(), "{printed}");
    Ok(())
}
