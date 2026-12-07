//! `ctx fetch` stores only the GitHub messages the eligibility rule keeps, once a tree names a
//! `person_login`.

use anyhow::Result;
use serde_json::json;

use super::fixtures::{ctx_fetch, fetched_window, scratch, Busy, BUSY};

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

/// Control: without `person_login`, the same fetch stores the issue and every comment.
#[test]
fn a_fetch_stores_only_eligible_github_messages() -> Result<()> {
    let _environment = super::fixtures::guard();
    let mut found = Vec::new();
    for ruled in [true, false] {
        let (api, served) = busy().serve()?;
        let root = scratch(&format!("eligibility-{ruled}"))?;
        let output = ctx_fetch(api, &root, ruled)?;
        let window = fetched_window(&root);
        std::fs::remove_dir_all(&root)?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let asked = served.lock().map_or_default(|busy| busy.requests.clone());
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
