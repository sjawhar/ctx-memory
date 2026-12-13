mod support;

use std::process::Command;

use anyhow::Result;
use support::{fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};

#[test]
fn the_write_smoke_passes_against_a_local_server() -> Result<()> {
    let tree = fixture_clone("remote-smoke")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(
        &tree,
        &[
            "--local-listen",
            "127.0.0.1:0",
            "--local-caller",
            "Ada Example <ada@example.com>",
            "--pull-interval",
            "3600",
        ],
    )?;
    let output = Command::new("sh")
        .args(["scripts/remote-smoke.sh", "--write"])
        .env("CTX_BIN", env!("CARGO_BIN_EXE_ctx"))
        .env("CTX_SERVER", format!("http://{}", server.local_address()?))
        .env_remove("CTX_MEMORY")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA")
        .env_remove("GCE_METADATA_HOST")
        .env_remove("CTX_IAM_CREDENTIALS_URL")
        .env_remove("CTX_SESSION")
        .env_remove("OMP_SESSION_ID")
        .env_remove("PI_SESSION_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()?;
    let files = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    let count = git(&bare, &["rev-list", "--count", &format!("{start}..main")])?;
    drop(server);
    remove_fixture(&tree)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("write round trip finished"), "{stdout}");
    assert!(
        !files.lines().any(|path| path.starts_with("smoke/")),
        "{files}"
    );
    assert_eq!(count, "3");
    Ok(())
}
