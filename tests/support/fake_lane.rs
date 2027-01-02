//! A GitHub event store whose lane is live and begins at the moment it is asked, as a lane does
//! that began after every cursor a test holds: a fetch reads each installed repository through
//! its REST backfill, and no delivery comes from the lane.

use std::net::SocketAddr;
use std::sync::LazyLock;

use anyhow::{anyhow, ensure, Result};
use chrono::Utc;
use serde_json::json;

use super::fake_http::{self, Recorded, Response};

/// The lane, started on first use; it answers until the process exits.
static LANE: LazyLock<Result<SocketAddr, String>> = LazyLock::new(|| {
    fake_http::serve("the GitHub event lane", answer).map_err(|error| format!("{error:#}"))
});

/// The URL of this test process's lane, for `CTX_GITHUB_EVENTS_URL`.
///
/// # Errors
///
/// Returns an error when the lane's port could not be bound.
pub fn url() -> Result<String> {
    let address = LANE.as_ref().map_err(|error| anyhow!("{error}"))?;
    Ok(format!("http://{address}/"))
}

/// Points `CTX_GITHUB_EVENTS_URL` at [`url`] for the GitHub source runs of this process. The
/// setting is never taken out again, so a run on another thread always finds it.
///
/// # Errors
///
/// Returns an error when the lane's port cannot be bound.
pub fn set_for_this_process() -> Result<()> {
    std::env::set_var("CTX_GITHUB_EVENTS_URL", url()?);
    Ok(())
}

fn answer(request: &Recorded, body: &[u8]) -> Result<Response> {
    ensure!(
        request.method == "POST",
        "the event store is read with POST"
    );
    let sql = std::str::from_utf8(body)?;
    if sql.contains("maxOrNull(written_at)") {
        let now = Utc::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        return Ok(Response::json(
            200,
            format!("{}\n", json!({"newest": now, "oldest": now})),
        ));
    }
    Ok(Response::json(200, ""))
}
