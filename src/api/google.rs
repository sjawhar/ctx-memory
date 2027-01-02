//! Google Workspace, called with the signed-in user's OAuth credential through the Gmail, Drive
//! and Calendar MCP servers ([`Mcp`]).
//!
//! The credential is named `google` and comes from `credentials::load`: a Secret Manager
//! version in Google Cloud, and a file or an environment variable on a dev box. A source runs
//! behind the same boundary as an external one, which receives credentials only through the
//! environment, so this module reads no tree configuration. The value is either the broker's
//! `authorized_user` JSON (`client_id`, `client_secret`, `refresh_token`), which this module
//! exchanges for an access token, or a bare access token, which a dev-box session receives
//! from `agent-secrets`.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::Value;

use crate::api::client;
use crate::credentials::{self, Secret};

mod mcp;
pub mod usage;

pub use mcp::{pacific_date, DailyLimit, Mcp, Product, ToolError};
pub use usage::Usage;

// The loopback server the fake Google answers on, for the tests in this crate.
#[cfg(test)]
#[allow(
    clippy::duplicate_mod,
    reason = "the Slack source's tests load the same shared test server as their own module"
)]
#[path = "../../tests/support/fake_http.rs"]
pub(crate) mod fake_http;

// The fake Google the integration tests use, for the tests in this crate: a source's tests point
// `Mcp::for_test` at its base.
#[cfg(test)]
#[path = "../../tests/support/fake_google.rs"]
pub(crate) mod fake_google;

/// Where an `authorized_user` credential is exchanged for an access token.
const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// The credential's name, which `credentials::load` resolves.
const CREDENTIAL: &str = "google";
/// Overrides the scheme and host of every product's MCP server, and the token endpoint with
/// them; a test or a staging run points this at its own server.
const API_BASE_VAR: &str = "CTX_GOOGLE_API_BASE";
/// Overrides the token endpoint. Defaults to `<API base>/token` when the base is overridden.
const TOKEN_URL_VAR: &str = "CTX_GOOGLE_TOKEN_URL";
/// A cached access token is reused until this long before it expires.
const EXPIRY_MARGIN: Duration = Duration::from_secs(300);
/// How many times one request is sent before its back-off reply is final.
///
/// Gmail counts its quota in minutes, so the pauses have to add up to more than one.
const RETRY_ATTEMPTS: u32 = 8;
/// The first pause after a back-off reply; each later pause doubles it.
const RETRY_FIRST_PAUSE: Duration = Duration::from_secs(1);
/// No pause is longer than this.
const RETRY_MAX_PAUSE: Duration = Duration::from_secs(60);

/// A refusal whose reason is what was asked for itself, with its status and Google's own words:
/// what [`Mcp::call_unless_refused`] answers in place of an error result its caller takes for
/// one about the item, such as a file Drive will not give.
#[derive(Debug, Eq, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub message: String,
}

/// A short-lived Google access token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccessToken {
    pub value: String,
    pub expires_in: Option<i64>,
}

/// OAuth access tokens for the Workspace credential.
pub struct Token;

impl Token {
    /// Exchanges `credential` for an access token at `token_url`.
    ///
    /// A credential that is not an `authorized_user` JSON object is already an access token and
    /// is returned unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error when the credential is JSON without a refresh token, the token endpoint
    /// cannot be reached, or it refuses the credential.
    pub fn refresh(credential: &Secret, token_url: &str) -> Result<AccessToken> {
        let Some(form) = refresh_form(credential)? else {
            return Ok(AccessToken {
                value: credential.expose().trim().to_owned(),
                expires_in: None,
            });
        };
        let (status, _headers, body) =
            client::post_form(token_url, &form).context("refreshing the Google access token")?;
        if !status.is_success() {
            bail!(
                "{token_url} refused the Google credential: {status} {}",
                error_message(&body)
            );
        }
        access_token(&body)
    }
}

/// The reason of a Google error reply, which names its cause more narrowly than its status.
fn reason(body: &Value) -> Option<&str> {
    body.pointer("/error/errors/0/reason")
        .and_then(Value::as_str)
}

/// Whether Google asks the caller to wait for quota, rather than refusing the request.
fn rate_limited(status: u16, body: &Value) -> bool {
    match status {
        429 => true,
        403 => {
            let reason = reason(body).unwrap_or_default().to_ascii_lowercase();
            let message = error_message(body).to_ascii_lowercase();
            reason.contains("ratelimit")
                || reason.contains("quota")
                || message.contains("rate limit")
                || message.contains("quota exceeded")
        }
        _ => false,
    }
}

/// Keeps Google's quota and 5xx schedule, independently of unanswered reads.
fn with_retries<F, S>(run: &client::RetryRun, mut request: F, mut pause: S) -> Result<(u16, Value)>
where
    F: FnMut(std::time::Instant) -> Result<client::JsonAnswer>,
    S: FnMut(Duration),
{
    let mut rate_wait = RETRY_FIRST_PAUSE;
    let mut rate_attempt = 1;
    let mut retry = client::ReadRetry::default();
    loop {
        let error = match request(retry.deadline()) {
            Ok((status, headers, body)) => {
                let hint = client::retry_after(&headers);
                let server_error = status.is_server_error();
                let quota = status.as_u16() == 429
                    || body
                        .as_ref()
                        .is_ok_and(|body| rate_limited(status.as_u16(), body));
                if !quota && (!server_error || run.exhausted()) {
                    return Ok((status.as_u16(), body?));
                }
                let wait = if server_error {
                    hint.unwrap_or_default().max(rate_wait)
                } else {
                    hint.unwrap_or(rate_wait)
                };
                if rate_attempt >= RETRY_ATTEMPTS || wait > RETRY_MAX_PAUSE {
                    if server_error {
                        run.exhaust();
                    }
                    return Ok((status.as_u16(), body?));
                }
                pause(wait);
                rate_wait = rate_wait.saturating_mul(2).min(RETRY_MAX_PAUSE);
                rate_attempt += 1;
                retry.restart_deadline();
                continue;
            }
            Err(error) => error,
        };
        let Some(hint) = client::transient(&error) else {
            return Err(error);
        };
        retry
            .after_failure(run, error, hint, true, |_, wait, _| pause(wait))
            .map_err(client::StopRetry::failure)?;
    }
}

/// The form fields of a refresh request, or `None` when the credential is an access token.
fn refresh_form(credential: &Secret) -> Result<Option<Vec<(&'static str, String)>>> {
    let trimmed = credential.expose().trim();
    if !trimmed.starts_with('{') {
        if trimmed.is_empty() {
            bail!("the Google credential is empty");
        }
        return Ok(None);
    }
    let value: Value = serde_json::from_str(trimmed).map_err(|error| {
        anyhow!(
            "parsing the Google credential: it is not the expected JSON ({})",
            credentials::json_refusal(
                &error,
                "a JSON object with client_id, client_secret and refresh_token"
            )
        )
    })?;
    let field = |name: &str| -> Result<String> {
        value
            .get(name)
            .and_then(Value::as_str)
            .filter(|field| !field.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("the Google credential is missing {name}"))
    };
    Ok(Some(vec![
        ("grant_type", "refresh_token".to_owned()),
        ("client_id", field("client_id")?),
        ("client_secret", field("client_secret")?),
        ("refresh_token", field("refresh_token")?),
    ]))
}

fn access_token(body: &Value) -> Result<AccessToken> {
    let value = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| anyhow!("the Google token response has no access_token"))?;
    Ok(AccessToken {
        value: value.to_owned(),
        expires_in: body.get("expires_in").and_then(Value::as_i64),
    })
}

fn error_message(body: &Value) -> String {
    body.pointer("/error/message")
        .or_else(|| body.pointer("/error_description"))
        .or_else(|| body.pointer("/error"))
        .and_then(Value::as_str)
        .or_else(|| body.as_str())
        .map_or_else(|| body.to_string(), str::to_owned)
}

/// The host `CTX_GOOGLE_API_BASE` puts in place of Google's, without a trailing slash, when it
/// is set.
fn base_override() -> Option<String> {
    std::env::var(API_BASE_VAR)
        .ok()
        .filter(|base| !base.trim().is_empty())
        .map(|base| base.trim_end_matches('/').to_owned())
}

fn token_url() -> String {
    if let Some(url) = std::env::var(TOKEN_URL_VAR)
        .ok()
        .filter(|url| !url.trim().is_empty())
    {
        return url;
    }
    base_override().map_or_else(
        || DEFAULT_TOKEN_URL.to_owned(),
        |base| format!("{base}/token"),
    )
}

/// One access token per credential, shared by every Google source in a run.
static TOKEN_CACHE: LazyLock<Mutex<BTreeMap<String, (String, Instant)>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// An access token for `credential`, the cached one until shortly before it expires.
fn cached_token(credential: &Secret) -> Result<String> {
    let token_url = token_url();
    let key = format!("{token_url}\n{}", credential.expose());
    let mut cache = TOKEN_CACHE
        .lock()
        .map_err(|error| anyhow!("reading the Google token cache: {error}"))?;
    if let Some((token, expiry)) = cache.get(&key) {
        if Instant::now() < *expiry {
            return Ok(token.clone());
        }
    }
    let token = Token::refresh(credential, &token_url)?;
    let lifetime = token
        .expires_in
        .and_then(|seconds| u64::try_from(seconds).ok())
        .map_or(EXPIRY_MARGIN, |seconds| {
            Duration::from_secs(seconds).saturating_sub(EXPIRY_MARGIN)
        });
    if let Some(expiry) = Instant::now().checked_add(lifetime) {
        cache.insert(key, (token.value.clone(), expiry));
    }
    Ok(token.value)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn secret(value: &str) -> Secret {
        Secret::new(value.to_owned())
    }

    fn reply(status: u16, body: Value) -> Result<client::JsonAnswer> {
        Ok((
            reqwest::StatusCode::from_u16(status)?,
            reqwest::header::HeaderMap::new(),
            Ok(body),
        ))
    }

    #[test]
    fn an_authorized_user_credential_becomes_a_refresh_request() -> Result<()> {
        let form = refresh_form(&secret(
            r#"{"type":"authorized_user","client_id":"id","client_secret":"secret","refresh_token":"refresh"}"#,
        ))?
        .ok_or_else(|| anyhow!("an authorized_user credential needs a refresh request"))?;

        assert_eq!(
            form,
            vec![
                ("grant_type", "refresh_token".to_owned()),
                ("client_id", "id".to_owned()),
                ("client_secret", "secret".to_owned()),
                ("refresh_token", "refresh".to_owned()),
            ]
        );
        Ok(())
    }

    #[test]
    fn a_bare_access_token_is_used_as_it_is() -> Result<()> {
        assert_eq!(refresh_form(&secret("ya29.example\n"))?, None);
        let token = Token::refresh(&secret("ya29.example\n"), "http://127.0.0.1:1/unused")?;
        assert_eq!(token.value, "ya29.example");
        Ok(())
    }

    #[test]
    fn a_credential_without_a_refresh_token_is_named() {
        let error = refresh_form(&secret(r#"{"type":"authorized_user","client_id":"id"}"#)).err();
        assert_eq!(
            error.map(|error| error.to_string()),
            Some("the Google credential is missing client_secret".to_owned())
        );
    }

    #[test]
    fn a_token_response_carries_its_lifetime() -> Result<()> {
        let token = access_token(&json!({"access_token": "ya29.example", "expires_in": 3599}))?;
        assert_eq!(token.value, "ya29.example");
        assert_eq!(token.expires_in, Some(3599));
        Ok(())
    }

    #[test]
    fn a_rate_limited_reply_is_retried_after_a_pause() -> Result<()> {
        let quota = json!({"error": {"code": 403, "errors": [{"reason": "rateLimitExceeded"}],
            "message": "Quota exceeded for quota metric 'Total Query Cost'"}});
        let mut replies = vec![
            (403, quota.clone()),
            (403, quota),
            (200, json!({"id": "message"})),
        ]
        .into_iter();
        let mut pauses = Vec::new();
        let (status, body) = with_retries(
            &client::RetryRun::new(),
            |_| {
                let (status, body) = replies
                    .next()
                    .ok_or_else(|| anyhow!("the fake caller ran out of replies"))?;
                reply(status, body)
            },
            |wait| pauses.push(wait),
        )?;

        assert_eq!(status, 200);
        assert_eq!(body.get("id").and_then(Value::as_str), Some("message"));
        assert_eq!(pauses, vec![Duration::from_secs(1), Duration::from_secs(2)]);
        Ok(())
    }

    #[test]
    fn a_refusal_that_is_not_a_rate_limit_is_final() -> Result<()> {
        let mut calls = 0_u32;
        let mut pauses = Vec::new();
        let (status, _body) = with_retries(
            &client::RetryRun::new(),
            |_| {
                calls += 1;
                reply(404, json!({"error": {"message": "Not Found"}}))
            },
            |wait| pauses.push(wait),
        )?;

        assert_eq!(status, 404);
        assert_eq!(calls, 1);
        assert_eq!(pauses, [] as [Duration; 0]);
        Ok(())
    }

    #[test]
    fn a_back_off_pause_never_passes_its_cap() -> Result<()> {
        let mut pauses = Vec::new();
        let (_status, _body) = with_retries(
            &client::RetryRun::new(),
            |_| reply(429, json!({"error": {"message": "Too Many Requests"}})),
            |wait| pauses.push(wait),
        )?;

        assert_eq!(pauses.first().copied(), Some(Duration::from_secs(1)));
        assert_eq!(pauses.last().copied(), Some(RETRY_MAX_PAUSE));
        assert!(
            pauses.iter().sum::<Duration>() > Duration::from_secs(60),
            "{pauses:?}"
        );
        Ok(())
    }

    #[test]
    fn a_back_off_that_never_clears_returns_its_last_reply() -> Result<()> {
        let mut calls = 0_u32;
        let mut pauses = Vec::new();
        let (status, _body) = with_retries(
            &client::RetryRun::new(),
            |_| {
                calls += 1;
                reply(429, json!({"error": {"message": "Too Many Requests"}}))
            },
            |wait| pauses.push(wait),
        )?;

        assert_eq!(status, 429);
        assert_eq!(calls, RETRY_ATTEMPTS);
        assert_eq!(pauses.len(), usize::try_from(RETRY_ATTEMPTS)? - 1);
        Ok(())
    }
}
