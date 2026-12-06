//! Isolated trees, real binaries, and exact window comparisons for the Slack timelines.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use ctx_memory::windows::SourcedRecord;
use serde_json::{json, Value};

use crate::support;
use crate::support::fake_http::{query, FakeHttp, Recorded};
use crate::support::fake_slack::{timestamp, FakeSlack, TOKEN};

pub const CHANNEL: &str = "C0EXAMPLE01";
pub const SECOND_CHANNEL: &str = "C0EXAMPLE02";

pub fn origin() -> Result<DateTime<Utc>> {
    Ok("2026-10-01T00:00:00Z".parse()?)
}

pub fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn pointer(channel: &str, ts: &str) -> String {
    format!("slack:{channel}/{ts}")
}

pub fn baseline() -> Result<PathBuf> {
    let path = std::env::var_os("CTX_TEST_BASELINE_CTX").context(
        "this test needs CTX_TEST_BASELINE_CTX, a ctx built from legion/INFRA-8167-baseline",
    )?;
    let path = PathBuf::from(path);
    assert!(
        path.is_file(),
        "CTX_TEST_BASELINE_CTX does not name a file: {}",
        path.display()
    );
    Ok(path)
}

pub struct Fixture {
    root: PathBuf,
    tree: PathBuf,
    binary: PathBuf,
    pub slack: FakeSlack,
    pub proxy: FakeHttp,
}

impl Fixture {
    pub fn new(label: &str, binary: &Path, backfill_hours: u32, poll_days: u32) -> Result<Self> {
        let root = support::scratch(label)?;
        let tree = root.join("tree");
        std::fs::create_dir_all(&tree)?;
        std::fs::write(
            tree.join("ctx.toml"),
            format!(
                "version = 1\nid = \"example\"\n\n[ingest]\nbackfill_hours = {backfill_hours}\n\n[[sources]]\nid = \"slack\"\nkind = \"slack\"\nworkspace = \"acme\"\nthread_poll_days = {poll_days}\n"
            ),
        )?;
        let slack = FakeSlack::start()?;
        slack.channel(CHANNEL, "general", None)?;
        Ok(Self {
            root,
            tree,
            binary: binary.to_path_buf(),
            slack,
            proxy: FakeHttp::start()?,
        })
    }

    pub fn head(label: &str, backfill_hours: u32, poll_days: u32) -> Result<Self> {
        Self::new(
            label,
            Path::new(env!("CARGO_BIN_EXE_ctx")),
            backfill_hours,
            poll_days,
        )
    }

    pub fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .arg("--memory")
            .arg(&self.tree)
            .arg("--json")
            .args(arguments)
            .current_dir(&self.tree)
            .env("CTX_STATE_DIR", self.root.join("state"))
            .env("CTX_DATA_DIR", self.root.join("data"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("CTX_SLACK_API_BASE", self.slack.url())
            .env(
                "CTX_CREDENTIAL_SLACK",
                json!({
                    "kind": "app", "access": TOKEN, "refresh": "invented-refresh-token",
                    "expires": "2099-01-01T00:00:00Z", "client_id": "123.456",
                    "token_url": "https://unused.example/token",
                    "team_id": "T0EXAMPLE01", "user_id": "U0EXAMPLE01"
                })
                .to_string(),
            );
        for name in [
            "CTX_CREDENTIAL_SLACK_FILE",
            "CTX_SECRET_SLACK",
            "CTX_SECRET_SLACK_APP",
            "CTX_SERVER",
            "CTX_MEMORY_REMOTE",
            "CTX_EXCLUDE",
            "CTX_EMBED_MODEL",
            "CTX_LEASE_BUCKET",
            "CLOUD_RUN_JOB",
        ] {
            command.env_remove(name);
        }
        for variable in ctx_memory::source::EXCLUSION_VARIABLES {
            command.env_remove(variable);
        }
        // Remove inherited spellings first. Every non-loopback HTTP(S) request, CONNECT
        // included, is recorded and never forwarded.
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with("_proxy")
            {
                command.env_remove(name);
            }
        }
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            command.env(name, self.proxy.url(""));
        }
        command
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost");
        command
    }

    pub fn run(&self, arguments: &[&str]) -> Result<Output> {
        self.command(arguments)
            .output()
            .context("running ctx against fake Slack")
    }

    pub fn fetch_output(&self, end: DateTime<Utc>, base: Option<&OsStr>) -> Result<Output> {
        self.slack.clock(end)?;
        let end = rfc3339(end);
        let mut command = self.command(&["fetch", "--window-end", &end]);
        match base {
            Some(base) => command.env("CTX_SLACK_API_BASE", base),
            None => command.env_remove("CTX_SLACK_API_BASE"),
        };
        command.output().context("running an address-control fetch")
    }

    pub fn fetch(&self, end: DateTime<Utc>) -> Result<Window> {
        self.slack.clock(end)?;
        let before = self.slack.request_count()?;
        let output = self.run(&["fetch", "--window-end", &rfc3339(end)])?;
        assert_success(&output);
        let envelope = stdout_json(&output)?;
        let id = envelope
            .pointer("/data/window")
            .and_then(Value::as_str)
            .context("the fetch names its published window")?;
        let mut window = self.window(id)?;
        window.requests = self.slack.requests_since(before)?;
        assert_eq!(
            window.manifest.get("exit_status").and_then(Value::as_str),
            Some("ok")
        );
        assert_eq!(
            window
                .manifest
                .pointer("/sources/slack/status")
                .and_then(Value::as_str),
            Some("ok")
        );
        let streams = window
            .manifest
            .pointer("/sources/slack/streams")
            .and_then(Value::as_object)
            .context("the Slack stream manifests")?;
        assert!(!streams.is_empty(), "the fetch discovers a stream");
        for (stream, manifest) in streams {
            assert_eq!(
                manifest.get("status").and_then(Value::as_str),
                Some("ok"),
                "{stream}: {manifest}"
            );
            assert_eq!(
                manifest.get("error"),
                Some(&Value::Null),
                "{stream}: {manifest}"
            );
            let count = window
                .records
                .iter()
                .filter(|held| held.record.stream == *stream)
                .count();
            assert_eq!(manifest.get("records"), Some(&json!(count)));
        }
        Ok(window)
    }

    pub fn window(&self, id: &str) -> Result<Window> {
        let directory = self.root.join("data/windows").join(id);
        let jsonl = std::fs::read_to_string(directory.join("records.jsonl"))?;
        let lines: Vec<String> = jsonl.lines().map(str::to_owned).collect();
        let records = lines
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<std::result::Result<Vec<SourcedRecord>, _>>()?;
        Ok(Window {
            id: id.to_owned(),
            lines,
            records,
            rendered: std::fs::read_to_string(directory.join("rendered.md"))?,
            manifest: serde_json::from_slice(&std::fs::read(directory.join("manifest.json"))?)?,
            requests: Vec::new(),
        })
    }

    pub fn seed_threads(&self, threads: &BTreeMap<String, String>) -> Result<()> {
        let directory = self.root.join("data/sources/slack");
        std::fs::create_dir_all(&directory)?;
        std::fs::write(
            directory.join("threads.json"),
            serde_json::to_vec(&json!({(CHANNEL): threads}))?,
        )?;
        Ok(())
    }

    pub fn threads(&self) -> Result<Value> {
        let path = self.root.join("data/sources/slack/threads.json");
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }

    pub fn assert_cursor(&self, channel: &str, at: DateTime<Utc>, window: &Window) -> Result<()> {
        let output = self.run(&["cursor", "show"])?;
        assert_success(&output);
        let shown = stdout_json(&output)?;
        let held = shown
            .pointer("/data/cursors/sources/slack")
            .and_then(|slack| slack.get(channel))
            .context("the channel cursor")?;
        let cursor = rfc3339(at);
        assert_eq!(
            held.get("cursor").and_then(Value::as_str),
            Some(cursor.as_str())
        );
        assert_eq!(
            held.get("window").and_then(Value::as_str),
            Some(window.id.as_str())
        );
        assert_eq!(
            window
                .manifest
                .pointer("/sources/slack/streams")
                .and_then(|streams| streams.get(channel))
                .and_then(|stream| stream.get("cursor_next"))
                .and_then(Value::as_str),
            Some(cursor.as_str())
        );
        Ok(())
    }

    pub fn assert_isolated(&self) -> Result<()> {
        let requests = self.proxy.requests()?;
        assert!(requests.is_empty(), "a request left loopback: {requests:?}");
        self.slack.assert_expected_requests()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = support::remove_scratch(&self.root);
    }
}

pub fn assert_success(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub fn stdout_json(output: &Output) -> Result<Value> {
    serde_json::from_slice(&output.stdout).with_context(|| {
        format!(
            "decoding ctx output: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

pub struct Window {
    pub id: String,
    pub lines: Vec<String>,
    pub records: Vec<SourcedRecord>,
    pub rendered: String,
    pub manifest: Value,
    pub requests: Vec<Recorded>,
}

impl Window {
    pub fn assert_message(&self, channel: &str, ts: &str, context: bool) {
        let pointer = pointer(channel, ts);
        let mut matches = self
            .records
            .iter()
            .filter(|held| held.record.pointer == pointer);
        let held = matches.next();
        assert!(held.is_some(), "{pointer} is missing from {}", self.id);
        assert!(
            matches.next().is_none(),
            "{pointer} is duplicated in {}",
            self.id
        );
        if let Some(held) = held {
            assert_eq!(held.source, "slack");
            assert_eq!(held.record.context, context, "{pointer} in {}", self.id);
        }
    }

    pub fn calls(&self, method: &str, channel: &str) -> Vec<BTreeMap<String, String>> {
        self.requests
            .iter()
            .filter(|request| request.path.strip_prefix('/') == Some(method))
            .map(|request| query(&request.target))
            .filter(|params| params.get("channel").is_some_and(|id| id == channel))
            .collect()
    }

    pub fn assert_history(&self, channel: &str, oldest: DateTime<Utc>, latest: DateTime<Utc>) {
        let calls = self.calls("conversations.history", channel);
        assert_eq!(calls.len(), 1, "history calls: {calls:?}");
        for params in calls {
            assert_eq!(params.get("oldest"), Some(&timestamp(oldest)));
            assert_eq!(params.get("latest"), Some(&timestamp(latest)));
            assert_eq!(params.get("inclusive").map(String::as_str), Some("true"));
        }
    }
}

pub fn assert_absent(windows: &[Window], channel: &str, ts: &str) {
    let pointer = pointer(channel, ts);
    for window in windows {
        assert!(
            !window
                .records
                .iter()
                .any(|held| held.record.pointer == pointer),
            "{pointer} unexpectedly appears in {}",
            window.id
        );
    }
}

pub fn assert_once(windows: &[Window], channel: &str, ts: &str) {
    let pointer = pointer(channel, ts);
    let mut matches = windows
        .iter()
        .flat_map(|window| &window.records)
        .filter(|held| held.record.pointer == pointer);
    let held = matches.next();
    assert!(held.is_some(), "{pointer} must appear in a window");
    assert!(matches.next().is_none(), "{pointer} appears more than once");
    if let Some(held) = held {
        assert!(
            !held.record.context,
            "{pointer} is a new reply, not context"
        );
    }
}

/// Removes only named records, their exact rendered blocks, and the documented manifest fields.
pub fn assert_same_window(
    head: &Window,
    baseline: &Window,
    omitted: &[String],
    idle_warning: Option<(&str, &str)>,
) -> Result<()> {
    assert_eq!(head.id, baseline.id);
    let mut removed = Vec::new();
    let lines: Vec<_> = head
        .lines
        .iter()
        .zip(&head.records)
        .filter_map(|(line, held)| {
            if omitted.contains(&held.record.pointer) {
                removed.push(&held.record);
                None
            } else {
                Some(line)
            }
        })
        .collect();
    assert_eq!(
        removed.len(),
        omitted.len(),
        "every named exception is present"
    );
    assert_eq!(
        lines,
        baseline.lines.iter().collect::<Vec<_>>(),
        "records in {}",
        head.id
    );
    let mut rendered = head.rendered.clone();
    for record in &removed {
        let block = format!("{}\n\n", ctx_memory::record::render(record));
        assert_eq!(
            rendered.matches(&block).count(),
            1,
            "one exact rendered block for {}",
            record.pointer
        );
        rendered = rendered.replacen(&block, "", 1);
    }
    assert_eq!(
        rendered, baseline.rendered,
        "rendered blocks in {}",
        head.id
    );
    let mut head_manifest = head.manifest.clone();
    let mut baseline_manifest = baseline.manifest.clone();
    for manifest in [&mut head_manifest, &mut baseline_manifest] {
        manifest
            .as_object_mut()
            .context("a manifest object")?
            .remove("generated_at")
            .context("the manifest has generated_at")?;
    }
    let mut counts = BTreeMap::<&str, usize>::new();
    for record in removed {
        *counts.entry(&record.stream).or_default() += 1;
    }
    for (stream, removed) in counts {
        let count = head_manifest
            .pointer_mut("/sources/slack/streams")
            .and_then(|streams| streams.get_mut(stream))
            .and_then(|manifest| manifest.get_mut("records"))
            .context("a stream record count")?;
        let actual = count.as_u64().context("a stream record count")?;
        *count = json!(actual
            .checked_sub(u64::try_from(removed)?)
            .context("removed records fit the count")?);
    }
    if let Some((head_warning, baseline_warning)) = idle_warning {
        let warnings = baseline_manifest
            .get_mut("warnings")
            .and_then(Value::as_array_mut)
            .context("manifest warnings")?;
        assert_eq!(
            warnings
                .iter()
                .filter(|warning| warning.as_str() == Some(baseline_warning))
                .count(),
            1
        );
        assert_eq!(
            head_manifest
                .get("warnings")
                .and_then(Value::as_array)
                .context("head warnings")?
                .iter()
                .filter(|warning| warning.as_str() == Some(head_warning))
                .count(),
            1
        );
        for warning in warnings {
            if warning.as_str() == Some(baseline_warning) {
                *warning = json!(head_warning);
            }
        }
    }
    assert_eq!(head_manifest, baseline_manifest, "manifest in {}", head.id);
    Ok(())
}
