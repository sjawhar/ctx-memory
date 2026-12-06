//! `ctx fetch` stores only the GitHub messages the eligibility rule keeps, once a tree names a
//! `person_login`.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::fixtures::{scratch, Busy, BUSY};

const WINDOW_END: &str = "2026-10-27T00:00:00Z";

/// An issue an agent opened, with three comments: a person's, an agent's that names the person,
/// and an agent's that does not.
fn busy() -> Busy {
    let comment = |id: u64, login: &str, kind: &str, body: &str| {
        json!({
            "id": id,
            "body": body,
            "user": { "login": login, "id": id, "type": kind },
            "updated_at": format!("2026-10-26T1{}:00:00Z", id - 10),
        })
    };
    Busy {
        issues: vec![json!({
            "id": 5007,
            "number": 7,
            "title": "Issue 7",
            "body": "the issue body",
            "state": "open",
            "assignees": [],
            "user": { "login": "example-implementer[bot]", "id": 99, "type": "Bot" },
            "updated_at": "2026-10-26T10:00:00Z",
        })],
        comments: std::collections::BTreeMap::from([(
            7,
            vec![
                comment(11, "ada", "User", "looks fine to me"),
                comment(
                    12,
                    "example-reviewer[bot]",
                    "Bot",
                    "@example-person please take a look",
                ),
                comment(13, "example-reviewer[bot]", "Bot", "lint passed"),
            ],
        )]),
        facts: Some(json!({
            "__typename": "Issue",
            "number": 7,
            "state": "OPEN",
            "title": "Issue 7",
            "url": "https://github.com/example-org/busy/issues/7",
            "assignees": {"nodes": []},
            "timelineItems": {"nodes": []},
        })),
        ..Busy::default()
    }
}

/// Runs `ctx --json fetch` once against the GitHub at `api`, with `person_login` set or not.
fn fetch(api: std::net::SocketAddr, root: &Path, ruled: bool) -> Result<Output> {
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree).with_context(|| format!("creating {}", tree.display()))?;
    let rule = if ruled {
        "person_login = \"example-person\"\nagent_logins = [\"*-agent\"]\n"
    } else {
        ""
    };
    std::fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\n{rule}"),
    )?;
    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .arg("--json")
        .arg("--memory")
        .arg(&tree)
        .args(["fetch", "--window-end", WINDOW_END])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CTX_GITHUB_API", format!("http://{api}"))
        .env("CTX_CREDENTIAL_GITHUB_APP", credential)
        .env("CTX_GITHUB_INSTALLATIONS", "1000002");
    for name in [
        "CTX_SERVER",
        "CTX_MEMORY",
        "CTX_MEMORY_REMOTE",
        "CTX_EXCLUDE",
        "CTX_LEASE_BUCKET",
        "CLOUD_RUN_JOB",
        "CTX_EMBED_MODEL",
        "CTX_SECRET_GITHUB_APP",
        "CTX_CREDENTIAL_GITHUB_APP_FILE",
    ] {
        command.env_remove(name);
    }
    command.output().context("running ctx fetch")
}

/// The one window the fetch wrote: its records' pointers, and its manifest's warnings.
fn window(root: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let windows = root.join("data/windows");
    let entry = std::fs::read_dir(&windows)
        .with_context(|| format!("reading {}", windows.display()))?
        .filter_map(Result::ok)
        .find(|entry| entry.path().join("manifest.json").is_file())
        .context("the fetch wrote a window")?;
    let records = std::fs::read_to_string(entry.path().join("records.jsonl"))?;
    let mut pointers = records
        .lines()
        .map(|line| {
            let value: Value = serde_json::from_str(line)?;
            value
                .pointer("/record/pointer")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .context("a record has a pointer")
        })
        .collect::<Result<Vec<_>>>()?;
    pointers.sort();
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(
        entry.path().join("manifest.json"),
    )?)?;
    let warnings = manifest
        .get("warnings")
        .and_then(Value::as_array)
        .map(|warnings| {
            warnings
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok((pointers, warnings))
}

/// Control: without `person_login`, the same fetch stores the issue and every comment.
#[test]
fn a_fetch_stores_only_eligible_github_messages() -> Result<()> {
    let _environment = super::fixtures::guard();
    let mut found = Vec::new();
    for ruled in [true, false] {
        let (api, served) = busy().serve()?;
        let root = scratch(&format!("eligibility-{ruled}"))?;
        let output = fetch(api, &root, ruled)?;
        let window = window(&root);
        std::fs::remove_dir_all(&root)?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let asked = served
            .lock()
            .map(|busy| busy.requests.clone())
            .unwrap_or_default();
        found.push((window?, asked));
    }
    let [((ruled, ruled_warnings), ruled_requests), ((unruled, _), unruled_requests)] =
        found.as_slice()
    else {
        anyhow::bail!("two runs");
    };
    assert_eq!(
        ruled,
        &vec![
            "github:example-org/busy#7/comment/11".to_owned(),
            "github:example-org/busy#7/comment/12".to_owned(),
        ]
    );
    assert!(
        ruled_warnings.contains(
            &"source github: 2 message(s) were not eligible and are not stored".to_owned()
        ),
        "{ruled_warnings:?}"
    );
    assert!(!ruled_requests
        .iter()
        .any(|target| target.starts_with(&format!("{BUSY}/commits"))));
    assert_eq!(
        unruled,
        &vec![
            "github:example-org/busy#7".to_owned(),
            "github:example-org/busy#7/comment/11".to_owned(),
            "github:example-org/busy#7/comment/12".to_owned(),
            "github:example-org/busy#7/comment/13".to_owned(),
        ]
    );
    assert!(unruled_requests
        .iter()
        .any(|target| target.starts_with(&format!("{BUSY}/commits"))));
    Ok(())
}
