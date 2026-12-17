//! A repository `public_repositories` names that the deployment excludes, by GitHub's id of
//! it or by a pattern that names its every pointer.

use anyhow::Result;
use serde_json::json;

use super::super::fixtures::{ctx_fetch_in, scratch, FETCH_WINDOW_END};
use super::super::lag::manifest_text;
use super::{asked_of, printed, public_repository, ruled, stderr, Github};

/// A repository `public_repositories` names and GitHub answers is private is warned of by
/// name, unless the deployment excludes its id: then it is withheld as a listed one is, and
/// neither the window's manifest nor the fetch's answer names it, while the job log does.
/// Control: with its id not excluded, the window's warning names it. A name GitHub answers
/// `404` or `403` for comes with no id to check against the excluded ones, so the window never
/// names it, and the job log does.
#[test]
fn a_public_repository_the_deployment_may_exclude_is_named_in_the_job_log_only() -> Result<()> {
    let hidden = "example-upstream/hidden";
    let private = json!({"id": 3003, "name": "hidden", "full_name": hidden, "private": true,
        "default_branch": "main", "owner": {"login": "example-upstream"}});
    for (label, status, body, excluded) in [
        ("private", 200, private.clone(), false),
        ("private-excluded", 200, private, true),
        ("missing", 404, json!({"message": "Not Found"}), false),
        (
            "refused",
            403,
            json!({"message": "Resource not accessible by integration"}),
            false,
        ),
    ] {
        let mut github = Github::new();
        github.rest(&format!("/repos/{hidden}"), status, body);
        let (api, _) = github.serve()?;
        let root = scratch(&format!("public-excluded-{label}"))?;
        let (arguments, environment): (&[&str], &[(&str, &str)]) = if excluded {
            (
                &["--content-net"],
                &[("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS", "3003")],
            )
        } else {
            (&[], &[])
        };
        let output = ctx_fetch_in(
            api,
            &root,
            &ruled(&format!("public_repositories = [\"{hidden}\"]\n")),
            FETCH_WINDOW_END,
            arguments,
            environment,
        )?;
        assert!(output.status.success(), "{label}: {}", printed(&output));
        let manifest = manifest_text(&root, &output)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let named = [
            ("manifest.json", manifest.as_str()),
            ("stdout", stdout.as_ref()),
        ]
        .into_iter()
        .filter(|(_, text)| text.contains(hidden))
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
        if label == "private" {
            assert!(
                manifest.contains(&format!("github:{hidden}: GitHub facts unread")),
                "{label}: {manifest}"
            );
        } else {
            assert_eq!(named, Vec::<&str>::new(), "{label}: {manifest}");
        }
        assert!(
            stderr(&output).lines().any(|line| line.contains(hidden)),
            "{label}: {}",
            stderr(&output)
        );
    }
    Ok(())
}

/// A repository `public_repositories` names, whose every pointer a pattern of the deployment
/// names, is neither read nor named, whatever case the key, the pattern or GitHub writes its
/// name in, and under the name GitHub answers with when the key names an old one: GitHub's
/// names are the same in any case, and a renamed repository answers at its old name. A name the
/// pattern covers as the key writes it is not even asked of GitHub. Control: with no pattern,
/// each is read, or warned of by the name the key gives.
#[test]
fn a_public_repository_a_pattern_excludes_wholly_is_neither_read_nor_named() -> Result<()> {
    let private = |full_name: &str| {
        let (owner, name) = full_name.split_once('/').unwrap_or((full_name, ""));
        json!({"id": 3003, "name": name, "full_name": full_name, "private": true,
            "default_branch": "main", "owner": {"login": owner}})
    };
    let hidden = "example-upstream/hidden";
    let cases = [
        // (label, key, GitHub's answer at the key's name, pattern)
        (
            "configured",
            hidden,
            public_repository(hidden, 3003),
            "github:example-upstream/hidden*",
        ),
        (
            "key-case",
            "example-upstream/Hidden",
            private(hidden),
            "github:example-upstream/hidden*",
        ),
        (
            "pattern-case",
            hidden,
            public_repository(hidden, 3003),
            "github:Example-Upstream/Hidden*",
        ),
        (
            "renamed-private",
            "example-upstream/old",
            private(hidden),
            "github:example-upstream/hidden*",
        ),
        (
            "renamed-public",
            "example-upstream/old",
            public_repository(hidden, 3003),
            "github:example-upstream/hidden*",
        ),
    ];
    for (label, key, answer, pattern) in cases {
        for patterned in [false, true] {
            let mut github = Github::new();
            github.rest(&format!("/repos/{key}"), 200, answer.clone());
            github.rest(&format!("/repos/{hidden}/issues"), 200, json!([]));
            let (api, served) = github.serve()?;
            let root = scratch(&format!("public-patterned-{label}-{patterned}"))?;
            let environment = [("CTX_EXCLUDE", pattern)];
            let output = ctx_fetch_in(
                api,
                &root,
                &ruled(&format!("public_repositories = [\"{key}\"]\n")),
                FETCH_WINDOW_END,
                &[],
                if patterned { &environment } else { &[] },
            )?;
            let manifest = manifest_text(&root, &output)?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let names =
                |text: &str| text.to_ascii_lowercase().contains(hidden) || text.contains(key);
            if patterned {
                assert!(output.status.success(), "{label}: {}", printed(&output));
                assert!(
                    !names(&manifest) && !names(&stdout),
                    "{label}: {manifest}\n{stdout}"
                );
                if label == "configured" {
                    assert_eq!(
                        asked_of(&served, &format!("/repos/{hidden}"))?,
                        Vec::new(),
                        "{label}"
                    );
                }
            } else {
                assert!(names(&manifest), "control {label}: {manifest}");
            }
        }
    }
    Ok(())
}
