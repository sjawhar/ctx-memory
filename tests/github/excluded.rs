//! What a fetch leaves of a repository the deployment excludes by GitHub's id of it.

use anyhow::Result;

use super::fixtures::{busy_issue, scratch, Busy};
use super::lag::{fetch_with, manifest_text};

/// A repository excluded by id reaches no window, under its name or in its List-ID. When its
/// Gmail List-ID is not excluded too, the job log names the repository and that List-ID, so the
/// deployment sees a rename, while the window's manifest and the fetch's answer, which the
/// ingest reads, give only its id. Control: with its List-ID declared, neither the manifest nor
/// the job log speaks of the List-ID.
#[test]
fn the_manifest_never_names_a_repository_excluded_by_id() -> Result<()> {
    for declared in [false, true] {
        let (api, _) = Busy {
            issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
            ..Busy::default()
        }
        .serve()?;
        let root = scratch(&format!("excluded-manifest-{declared}"))?;
        let mut environment = vec![("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS", "9000000001")];
        if declared {
            environment.push(("CTX_GMAIL_EXCLUDE_LIST_IDS", "busy.example-org.github.com"));
        }
        let output = fetch_with(
            api,
            &root,
            "2026-10-27T00:00:00Z",
            None,
            &["--content-net"],
            &environment,
        )?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        let manifest = manifest_text(&root, &output)?;

        let naming = [
            ("manifest.json", manifest.as_str()),
            ("stdout", stdout.as_ref()),
        ]
        .into_iter()
        .filter(|(_, text)| {
            text.contains("example-org/busy") || text.contains("busy.example-org.github.com")
        })
        .map(|(output, _)| output)
        .collect::<Vec<_>>();
        assert_eq!(
            naming,
            Vec::<&str>::new(),
            "declared {declared}: {manifest}\n{stdout}"
        );
        assert_eq!(
            manifest.contains("repository 9000000001"),
            !declared,
            "declared {declared}: {manifest}"
        );
        assert_eq!(
            stderr
                .lines()
                .any(|line| line.contains("example-org/busy now")
                    && line.contains("busy.example-org.github.com")),
            !declared,
            "declared {declared}: {stderr}"
        );
    }
    Ok(())
}
