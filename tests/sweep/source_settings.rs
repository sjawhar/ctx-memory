use anyhow::{Context as _, Result};

use super::{remove_test_root, run_ctx, test_root, write};

fn sweep(sources: &str) -> Result<std::process::Output> {
    let root = test_root("source-settings")?;
    write(
        &root,
        "ctx.toml",
        &format!("version = 1\nid = \"sweep-sources\"\n{sources}"),
    )?;
    write(&root, "rules.md", "---\ntype: rules\n---\n# Rules\n")?;
    let root_text = root.to_str().context("test tree path is not valid UTF-8")?;
    let output = run_ctx(root_text, &["sweep"]);
    remove_test_root(&root)?;
    output
}

fn rejects_unknown_setting(kind: &str, settings: &str, key: &str) -> Result<()> {
    let output = sweep(&format!(
        "[[sources]]\nid = \"example-feed\"\nkind = {kind:?}\n{settings}\n"
    ))?;
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "sweep accepted {kind}.{key}");
    assert!(
        error.contains(kind) && error.contains("example-feed"),
        "{error}"
    );
    assert!(
        error.contains("unknown field") && error.contains(key),
        "{error}"
    );
    Ok(())
}

#[test]
fn rejects_unknown_github_setting() -> Result<()> {
    rejects_unknown_setting("github", "request_budgett = 750", "request_budgett")
}

#[test]
fn rejects_unknown_slack_setting() -> Result<()> {
    rejects_unknown_setting(
        "slack",
        "workspace = \"example\"\nchannelss = []",
        "channelss",
    )
}

#[test]
fn rejects_unknown_gmail_setting() -> Result<()> {
    rejects_unknown_setting("gmail", "queryy = \"in:inbox\"", "queryy")
}

#[test]
fn rejects_unknown_drive_setting() -> Result<()> {
    rejects_unknown_setting("drive", "shared_drivess = []", "shared_drivess")
}

#[test]
fn rejects_unknown_calendar_setting() -> Result<()> {
    rejects_unknown_setting(
        "calendar",
        "calendars = [\"primary\"]\ncalendarss = []",
        "calendarss",
    )
}

#[test]
fn rejects_blank_matrix_room() -> Result<()> {
    let output = sweep(
        r#"
[[sources]]
id = "room-feed"
kind = "matrix"
homeserver = "https://matrix.example.invalid"
rooms = [" "]
"#,
    )?;
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "sweep accepted a blank Matrix room"
    );
    assert!(error.contains("matrix source room-feed"), "{error}");
    assert!(
        error.contains("rooms") && error.contains("entry is empty"),
        "{error}"
    );
    Ok(())
}

#[test]
fn rejects_a_wrong_type_in_a_later_source() -> Result<()> {
    let output = sweep(
        r#"
[[sources]]
id = "mail"
kind = "gmail"

[[sources]]
id = "review-feed"
kind = "github"
request_budget = "many"
"#,
    )?;
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "sweep accepted a string request budget"
    );
    assert!(
        error.contains("github") && error.contains("review-feed"),
        "{error}"
    );
    assert!(
        error.contains("invalid type") && error.contains("expected u32"),
        "{error}"
    );
    Ok(())
}

#[test]
fn accepts_every_builtin_and_opaque_external_settings() -> Result<()> {
    let output = sweep(
        r#"
[[sources]]
id = "reviews"
kind = "github"
request_budget = 750

[[sources]]
id = "chat"
kind = "slack"
workspace = "example"
exclude_terms = ["irrelevant conversation"]

[[sources]]
id = "mail"
kind = "gmail"
query = "in:inbox"

[[sources]]
id = "files"
kind = "drive"
shared_drives = ["0AExampleSharedDrive"]

[[sources]]
id = "events"
kind = "calendar"
calendars = ["primary"]

[[sources]]
id = "rooms"
kind = "matrix"
homeserver = "https://matrix.example.invalid"

[[sources]]
id = "external"
kind = "sweep-test-no-such-executable"
scheme = "example"
custom = { nested = ["opaque"] }
"#,
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
