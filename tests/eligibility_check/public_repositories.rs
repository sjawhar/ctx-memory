//! A repository `public_repositories` names that GitHub does not show the installation's token
//! leaves its items unread: the driver reports `UNKNOWN` naming it, while the installed
//! repository's messages are fetched and judged as ever.

use super::real_fill::{fill_facts, fill_listing, FillFacts};
use super::*;

const HIDDEN: &str = "example-upstream/hidden";

/// The kept rows of the window the driver's fill wrote into its copy, by pointer.
fn fill_window_kept(fixture: &Fixture) -> Result<Vec<String>> {
    let windows = fixture.path("work/data/windows");
    let mut ids = fs::read_dir(&windows)
        .with_context(|| format!("reading {}", windows.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|id| id.as_str() != WINDOW)
        .collect::<Vec<_>>();
    ids.sort();
    let id = ids.pop().context("the fill wrote a window")?;
    let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .arg("--json")
        .arg("--memory")
        .arg(fixture.path("work/tree"))
        .args(["eligible", "--window", &id, "--only", "kept"])
        .env("CTX_DATA_DIR", fixture.path("work/data"))
        .env("CTX_STATE_DIR", fixture.path("work/state"))
        .env_remove("CTX_EXCLUDE")
        .output()
        .context("running ctx eligible")?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer: Value = serde_json::from_slice(&output.stdout)?;
    Ok(answer
        .pointer("/data/windows/0/messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| message.get("pointer").and_then(Value::as_str))
        .map(str::to_owned)
        .collect())
}

/// For each of the three answers that mean the token cannot read a repository — `private:
/// true`, `404` and `403` — the fill warns once, logs the repository's items unread, and the
/// driver reports `UNKNOWN` naming it; the installed repository's ten review requests are
/// fetched and kept all the same. The fill's answer, which prints the window's manifest, names
/// the private one, whose id GitHub gave and the deployment does not exclude, and not the
/// others, which came with no id to check against the excluded ones.
#[test]
fn an_unreadable_public_repository_makes_the_driver_unknown_beside_healthy_rows() -> Result<()> {
    for (label, status, body) in [
        (
            "private",
            200,
            json!({"id": 3003, "full_name": HIDDEN, "private": true, "default_branch": "main"}),
        ),
        ("missing", 404, json!({"message": "Not Found"})),
        (
            "refused",
            403,
            json!({"message": "Resource not accessible by integration"}),
        ),
    ] {
        let fixture = Fixture::new(&format!("public-{label}"), true)?;
        fixture.write(
            "tree/ctx.toml",
            &format!(
                "{}installations = [1000002]\nfacts_query_budget = 1\npublic_repositories = [\"{HIDDEN}\"]\n",
                config()
            ),
        )?;
        let api = support::fake_http::FakeHttp::start()?;
        fill_listing(&api, &[1_000_002], FillFacts::Complete)?;
        api.json("/repos/example-org/tasks/issues", 200, "[]")?;
        fill_facts(&api, FillFacts::Complete)?;
        api.json(&format!("/repos/{HIDDEN}"), status, &body.to_string())?;
        let mut seed = String::new();
        for number in 1..=10 {
            writeln!(seed, "github:example-org/tasks#{number}")?;
        }
        let seed = fixture.write("seed.txt", &seed)?;
        let seed = seed.display().to_string();
        let output = fixture
            .driver_command(
                Path::new(env!("CARGO_BIN_EXE_ctx")),
                &["--fill-runs", "1", "--seed", &seed],
                None,
            )
            .env("CTX_GITHUB_API", api.url(""))
            .env("CTX_GITHUB_EVENTS_URL", support::fake_lane::url()?)
            .env(
                "CTX_CREDENTIAL_GITHUB_APP",
                support::fake_github::FakeGithub::app_credential(),
            )
            .env_remove("CTX_SECRET_GITHUB_APP")
            .env_remove("CTX_CREDENTIAL_GITHUB_APP_FILE")
            .env_remove("CTX_SECRET_GITHUB_TOKENS")
            .output()?;

        assert_eq!(
            output.status.code(),
            Some(1),
            "{label}: {}",
            stdout(&output)
        );
        let report = fs::read_to_string(fixture.path("out/report.txt"))?;
        assert!(
            report.starts_with("UNKNOWN: GitHub left facts unread\n"),
            "{label}: {report}"
        );
        assert!(
            report.lines().any(|line| line
                == format!("github:{HIDDEN}: item count unknown; reason=unreadable-repository")),
            "{label}: {report}"
        );
        let fill = fs::read_to_string(fixture.path("out/fill-1.json"))?;
        assert_eq!(
            fill.lines().filter(|line| line.contains(HIDDEN)).count(),
            usize::from(label == "private"),
            "{label}: {fill}"
        );
        let kept = fill_window_kept(&fixture)?;
        assert_eq!(
            kept.iter()
                .filter(|pointer| pointer.starts_with("github:example-org/tasks#")
                    && pointer.contains("/review-request/"))
                .count(),
            10,
            "{label}: {kept:?}"
        );
        assert!(
            !kept.iter().any(|pointer| pointer.contains(HIDDEN)),
            "{label}: {kept:?}"
        );
        assert_eq!(api.hits(&format!("/repos/{HIDDEN}"))?, 1, "{label}");
        assert!(
            api.requests()?
                .iter()
                .all(|request| !request.path.starts_with(&format!("/repos/{HIDDEN}/"))),
            "{label}"
        );
    }
    Ok(())
}
