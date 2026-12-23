//! Obtain a Google identity token for the model gateway. The gateway verifies the token;
//! the client reads its expiry only to decide when to fetch a replacement.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::Deserialize;
use tokio::sync::Mutex;

const IDENTITY_PATH: &str = "/computeMetadata/v1/instance/service-accounts/default/identity";
const AUDIENCE: &str = "model-gateway-gce";
const RENEW_BEFORE_SECONDS: i64 = 300;

pub(crate) struct Tokens {
    http: reqwest::Client,
    endpoint: String,
    cached: Mutex<Option<Token>>,
}

struct Token {
    value: Arc<str>,
    expires_at: i64,
}

impl Tokens {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(8))
                .build()
                .context("building the metadata client")?,
            endpoint: format!("{}{IDENTITY_PATH}", crate::credentials::metadata_base()),
            cached: Mutex::new(None),
        })
    }

    /// Take the cached token if still fresh. When a gateway refused a token, replace it unless
    /// another caller has already replaced it. Do not reuse a token the gateway refused even
    /// when the request for its replacement fails.
    pub(crate) async fn get(&self, refused: Option<&Arc<str>>) -> Result<Arc<str>> {
        let mut cached = self.cached.lock().await;
        let now = chrono::Utc::now().timestamp();
        if let Some(token) = cached.as_ref() {
            if token.expires_at > now + RENEW_BEFORE_SECONDS
                && refused.is_none_or(|old| !Arc::ptr_eq(old, &token.value))
            {
                return Ok(Arc::clone(&token.value));
            }
        }
        *cached = None;
        let response = self
            .http
            .get(&self.endpoint)
            .query(&[("audience", AUDIENCE), ("format", "full")])
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("asking metadata for a model identity token")?;
        if !response.status().is_success() {
            bail!(
                "metadata refused the model identity token: {}",
                response.status()
            );
        }
        let text = response
            .text()
            .await
            .context("reading the model identity token")?;
        let value = text.trim();
        let expires_at =
            expiration(value).context("the model identity token has no valid expiry")?;
        if expires_at <= chrono::Utc::now().timestamp() {
            bail!("metadata returned an expired model identity token");
        }
        let value: Arc<str> = value.into();
        *cached = Some(Token {
            value: Arc::clone(&value),
            expires_at,
        });
        Ok(value)
    }

    /// Drop a refused replacement without fetching again in the same model call.
    pub(crate) async fn forget(&self, refused: &Arc<str>) {
        let mut cached = self.cached.lock().await;
        if cached
            .as_ref()
            .is_some_and(|token| Arc::ptr_eq(&token.value, refused))
        {
            *cached = None;
        }
    }
}

fn expiration(token: &str) -> Option<i64> {
    #[derive(Deserialize)]
    struct Claims {
        exp: i64,
    }

    let (header, rest) = token.split_once('.')?;
    let (payload, signature) = rest.split_once('.')?;
    if header.is_empty() || signature.is_empty() || signature.contains('.') {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    Some(serde_json::from_slice::<Claims>(&decoded).ok()?.exp)
}
