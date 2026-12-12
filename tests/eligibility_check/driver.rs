//! `scripts/eligibility-check`, the driver: it links the share's window into a work directory
//! and leaves the share unchanged, seeds the watch list, fills through `ctx fetch` again while
//! the facts it left unread are retryable, and runs the check only on a complete fill, printing
//! each phase with its time, on bash and coreutils alone.

use super::*;

#[test]
fn the_driver_links_windows_and_leaves_the_share_unchanged() -> Result<()> {
    let fixture = Fixture::new("driver-links", true)?;
    let records = fixture.window_file("records.jsonl");
    let before = std::fs::read(&records)?;
    let output = fixture.driver(Path::new(env!("CARGO_BIN_EXE_ctx")), &["--no-fill"], None)?;
    let printed = stdout(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let linked = fixture.path("work/data/windows").join(WINDOW);
    assert!(
        std::fs::symlink_metadata(&linked).is_ok_and(|meta| meta.is_dir()),
        "the window is a real directory"
    );
    assert_eq!(
        std::fs::read_link(linked.join("records.jsonl"))?,
        records,
        "each file links the share's"
    );
    assert_eq!(std::fs::read(&records)?, before);
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(printed.contains(&report), "{printed}");
    for check in ["expected-kept", "expected-ready", "requests-not-stored"] {
        assert!(
            report.contains(&format!("{check}: not checked (no list given)")),
            "{report}"
        );
    }
    assert!(
        report.contains("not checked: expected-kept, expected-ready, requests-not-stored"),
        "{report}"
    );
    assert!(!report.contains("all checks passed"), "{report}");
    assert!(
        printed
            .trim_end()
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("work used: ")),
        "{printed}"
    );
    Ok(())
}

#[test]
fn the_fill_runs_watch_waiting_then_until_the_budget_warning_stops() -> Result<()> {
    let fixture = Fixture::new("driver-fill", true)?;
    let log = fixture.path("calls.log");
    let ctx = fake_ctx(
        &fixture.root,
        &log,
        &format!(
            "  if [ \"$n\" -le 2 ]; then echo '{}' >&2; echo '{REQUEST_LINE}' >&2; fi",
            unread_line(
                Some("github:example-org/tasks"),
                "graphql-budget",
                Some(2),
                true
            )
        ),
    )?;
    let output = fixture.driver(&ctx, &[], None)?;
    let calls = logged(&log)?;
    let fetches: Vec<&String> = calls
        .iter()
        .filter(|call| call.contains(" fetch "))
        .collect();
    assert_eq!(fetches.len(), 3, "{calls:?}");
    assert!(
        fetches
            .first()
            .is_some_and(|call| call.ends_with("fetch --source github --watch-waiting")),
        "{calls:?}"
    );
    assert!(
        fetches
            .iter()
            .skip(1)
            .all(|call| call.ends_with("fetch --source github")),
        "{calls:?}"
    );
    let requests = std::fs::read_to_string(fixture.path("out/requests.jsonl"))?;
    assert_eq!(requests.lines().count(), 2, "{requests}");
    assert!(
        calls.iter().any(|call| call.contains("--requests")),
        "{calls:?}"
    );
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    Ok(())
}

#[test]
fn the_negative_seed_writes_only_the_listed_items() -> Result<()> {
    let fixture = Fixture::new("driver-seed", true)?;
    let seed = fixture.write(
        "seed.txt",
        "github:example-org/tasks#58\ngithub:example-org/other#3\n",
    )?;
    let log = fixture.path("calls.log");
    let aside = fixture.path("watch-aside.json");
    let watch = fixture.path("work/data/sources/github/watch.json");
    // The first fetch runs the real `ctx fetch`, which seeds the watch list before it reads
    // the GitHub source (and fails there, with no credentials), and keeps a copy of the list.
    let ctx = fake_ctx(
        &fixture.root,
        &log,
        &format!(
            "  if [ \"$n\" -eq 1 ]; then env -u CTX_CREDENTIAL_GITHUB_APP -u CTX_CREDENTIAL_GITHUB_APP_FILE -u CTX_SECRET_GITHUB_APP -u CTX_SECRET_GITHUB_TOKENS '{}' \"$@\" >/dev/null 2>&1; cat '{}' > '{}'; echo '{REQUEST_LINE}' >&2; fi",
            env!("CARGO_BIN_EXE_ctx"),
            watch.display(),
            aside.display()
        ),
    )?;
    let output = fixture.driver(&ctx, &["--seed", &seed.display().to_string()], None)?;
    let calls = logged(&log)?;
    let copied: Value = serde_json::from_str(&std::fs::read_to_string(&aside)?)?;
    assert_eq!(
        copied,
        json!({"version": 1, "items": {
            "github:example-org/other": [3],
            "github:example-org/tasks": [58],
        }})
    );
    let first = calls
        .iter()
        .find(|call| call.contains(" fetch "))
        .context("a fetch ran")?;
    assert!(
        first.ends_with(&format!(
            "fetch --source github --watch-items {}",
            seed.display()
        )),
        "{calls:?}"
    );
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    Ok(())
}

#[test]
fn the_seed_replaces_a_watch_list_copied_from_the_share() -> Result<()> {
    let shared = "{\"version\":1,\"items\":{\"github:example-org/old\":[9]}}\n";
    // Control: a share with no watch list. Then a share whose list names another item.
    for copied_list in [false, true] {
        let fixture = Fixture::new(
            if copied_list {
                "seed-copied-list"
            } else {
                "seed-no-list"
            },
            true,
        )?;
        if copied_list {
            std::fs::create_dir_all(fixture.path("share/sources/github"))?;
            fixture.write("share/sources/github/watch.json", shared)?;
        }
        let seed = fixture.write("seed.txt", "github:example-org/tasks#58\n")?;
        let log = fixture.path("calls.log");
        let aside = fixture.path("watch-aside.json");
        let watch = fixture.path("work/data/sources/github/watch.json");
        let ctx = fake_ctx(
            &fixture.root,
            &log,
            &format!(
                "  if [ \"$n\" -eq 1 ]; then env -u CTX_CREDENTIAL_GITHUB_APP -u CTX_CREDENTIAL_GITHUB_APP_FILE -u CTX_SECRET_GITHUB_APP -u CTX_SECRET_GITHUB_TOKENS '{}' \"$@\" >/dev/null 2>&1; cat '{}' > '{}'; echo '{REQUEST_LINE}' >&2; fi",
                env!("CARGO_BIN_EXE_ctx"),
                watch.display(),
                aside.display()
            ),
        )?;
        let output = fixture.driver(&ctx, &["--seed", &seed.display().to_string()], None)?;
        let copied: Value = serde_json::from_str(&std::fs::read_to_string(&aside)?)?;
        assert_eq!(
            copied,
            json!({"version": 1, "items": {"github:example-org/tasks": [58]}}),
            "copied_list={copied_list}"
        );
        if copied_list {
            assert_eq!(
                std::fs::read_to_string(fixture.path("share/sources/github/watch.json"))?,
                shared,
                "the share's list is never written"
            );
        }
        assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    }
    Ok(())
}

#[test]
fn an_unanswered_fact_query_makes_the_fill_unknown() -> Result<()> {
    let fixture = Fixture::new("driver-unknown", true)?;
    let log = fixture.path("calls.log");
    let ctx = fake_ctx(
        &fixture.root,
        &log,
        &format!(
            "  echo '{}' >&2",
            unread_line(
                Some("github:example-org/tasks"),
                "unanswered-query",
                Some(1),
                false
            )
        ),
    )?;
    let output = fixture.driver(&ctx, &[], None)?;
    let printed = stdout(&output);
    let calls = logged(&log)?;
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.lines().any(|line| line.starts_with("UNKNOWN: ")),
        "{printed}"
    );
    assert!(
        !calls.iter().any(|call| call.contains(" eligible ")),
        "{calls:?}"
    );
    Ok(())
}

#[test]
fn the_driver_prints_each_phase_with_its_time() -> Result<()> {
    let fixture = Fixture::new("driver-phases", true)?;
    let output = fixture.driver(Path::new(env!("CARGO_BIN_EXE_ctx")), &["--no-fill"], None)?;
    let printed = stdout(&output);
    for phase in ["link", "fill", "check"] {
        for event in ["started", "finished"] {
            let prefix = format!("eligibility-check: {phase} {event} ");
            let line = printed
                .lines()
                .find(|line| line.starts_with(&prefix))
                .with_context(|| format!("no {phase} {event} line: {printed}"))?;
            let time = line.trim_start_matches(&prefix);
            anyhow::ensure!(
                time.len() == 20
                    && time.ends_with('Z')
                    && chrono::DateTime::parse_from_rfc3339(time).is_ok(),
                "{line}"
            );
        }
    }
    Ok(())
}

#[test]
fn the_driver_runs_with_only_bash_and_coreutils() -> Result<()> {
    let fixture = Fixture::new("driver-path", true)?;
    let bin = fixture.path("bin");
    std::fs::create_dir_all(&bin)?;
    for tool in [
        "bash", "env", "cp", "ln", "mkdir", "du", "cat", "sort", "rm",
    ] {
        let found = Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()?;
        let path = String::from_utf8_lossy(&found.stdout).trim().to_owned();
        anyhow::ensure!(!path.is_empty(), "{tool} is not installed");
        std::os::unix::fs::symlink(&path, bin.join(tool))?;
    }
    let output = fixture.driver(
        Path::new(env!("CARGO_BIN_EXE_ctx")),
        &["--no-fill"],
        Some(&bin),
    )?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn exhausting_fill_runs_is_unknown_and_does_not_run_the_check() -> Result<()> {
    let fixture = Fixture::new("fill-exhausted", true)?;
    let log = fixture.path("calls");
    let fake = fake_ctx(
        &fixture.root,
        &log,
        &format!(
            "echo '{}' >&2",
            unread_line(None, "graphql-budget", Some(1), true)
        ),
    )?;
    let output = fixture.driver(&fake, &["--fill-runs", "2"], None)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.starts_with("UNKNOWN:"));
    let calls = logged(&log)?;
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls.iter().all(|call| call.contains(" fetch ")),
        "{calls:?}"
    );
    Ok(())
}
