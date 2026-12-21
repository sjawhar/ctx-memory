//! The one model call of a thread: a request to the Messages API at the address and with the
//! key the runner uses, as the job's own user, outside any agent session.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::Value;

use super::line::{Prices, Usage};

/// Where the runner writes the model key, readable only by the job's user.
pub const KEY_FILE: &str = "/run/ctx-agent/model-key";

/// The most output tokens a call may give: the widest unit measured needs about 8,400.
pub const MAX_OUTPUT_TOKENS: u32 = 32_000;

/// The API version every request names.
const API_VERSION: &str = "2023-06-01";

/// How many times a call that got no answer, or a busy or failing service's, is sent again.
const RETRIES: u32 = 3;

/// The longest pause before a call is sent again, whatever `Retry-After` asks.
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// How long one request may take: a forced tool call over a large unit can run for minutes.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// The model, as the runner configures it.
pub struct Model {
    url: String,
    key: String,
    /// The id a request sends: `CTX_MODEL` less its provider.
    pub id: String,
    pub prices: Prices,
    http: reqwest::blocking::Client,
}

/// One answered call.
pub struct Answer {
    pub body: Value,
    pub usage: Usage,
    /// The API's `stop_reason`.
    pub stop_reason: String,
    pub duration: Duration,
}

/// A call that got no usable answer past its retries: a name for why, which a log line may
/// carry, and the status of the last answer when there was one. The service's own words stay
/// off the log, since they may quote the request.
pub struct Failed {
    pub cause: &'static str,
    pub status: Option<u16>,
    pub duration: Duration,
}

/// The file the model key is read from: `CTX_MODEL_KEY_FILE`, `set`, when it names one, and
/// [`KEY_FILE`] when it does not.
#[must_use]
pub fn key_file(set: Option<String>) -> String {
    set.filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| KEY_FILE.to_owned())
}

/// The setting `name`, which must be set and not empty.
fn setting(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("{name} is not set; ctx extract needs it to call the model"))
}

/// The model `CTX_MODEL` names (`<provider>/<model id>`): its id, which a request sends and the
/// extractor version holds. `ctx extract --version` and `release` need only this.
///
/// # Errors
///
/// Returns an error when `CTX_MODEL` is not set.
pub fn id_from_env() -> Result<String> {
    let name = setting("CTX_MODEL")?;
    Ok(name
        .split_once('/')
        .map_or(name.as_str(), |(_, id)| id)
        .to_owned())
}

impl Model {
    /// The model `CTX_MODEL` names, at `CTX_MODEL_BASE_URL`, with the key in
    /// `CTX_MODEL_KEY_FILE` (by default [`KEY_FILE`]) and the prices `CTX_MODELS_FILE` gives it.
    ///
    /// # Errors
    ///
    /// Returns an error when a setting is missing, or the key or the prices cannot be read.
    pub fn from_env() -> Result<Self> {
        let prices = Prices::from_models_file(
            &PathBuf::from(setting("CTX_MODELS_FILE")?),
            &setting("CTX_MODEL")?,
        )?;
        let base = setting("CTX_MODEL_BASE_URL")?;
        let key_file = key_file(std::env::var("CTX_MODEL_KEY_FILE").ok());
        let key = std::fs::read_to_string(&key_file)
            .with_context(|| format!("reading the model key {key_file}"))?
            .trim()
            .to_owned();
        if key.is_empty() {
            bail!("the model key {key_file} is empty");
        }
        Ok(Self {
            url: format!("{}/v1/messages", base.trim_end_matches('/')),
            key,
            id: id_from_env()?,
            prices,
            http: reqwest::blocking::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()
                .context("building the model client")?,
        })
    }

    /// Sends `request` and reads its answer, sending it again after a pause when it gets no
    /// answer or the service answers that it is busy or failing (`429`, `5xx`), at most
    /// [`RETRIES`] times. A refusal, a stop at `max_tokens` and any other `200` are answers.
    ///
    /// # Errors
    ///
    /// Returns why, and the last status, when no answer came past the retries, the service
    /// refused the request, or the answer is not JSON.
    pub fn call(&self, request: &Value) -> Result<Answer, Failed> {
        let started = Instant::now();
        let mut tried = 0;
        loop {
            let sent = self
                .http
                .post(&self.url)
                .bearer_auth(&self.key)
                .header("anthropic-version", API_VERSION)
                .json(request)
                .send();
            let (status, pause, cause) = match sent {
                Ok(response) => {
                    let status = response.status();
                    let pause = response
                        .headers()
                        .get("retry-after")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.trim().parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let text = response.text().unwrap_or_default();
                    if status.is_success() {
                        return match serde_json::from_str::<Value>(&text) {
                            Ok(body) => Ok(Answer {
                                usage: Usage::from_api(body.get("usage")),
                                stop_reason: body
                                    .get("stop_reason")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown")
                                    .to_owned(),
                                body,
                                duration: started.elapsed(),
                            }),
                            Err(_) => Err(Failed {
                                cause: "answer-not-json",
                                status: Some(status.as_u16()),
                                duration: started.elapsed(),
                            }),
                        };
                    }
                    let again = status.as_u16() == 429 || status.is_server_error();
                    (
                        Some(status.as_u16()),
                        again.then_some(pause),
                        if again {
                            "busy-past-retries"
                        } else {
                            "request-refused"
                        },
                    )
                }
                Err(_) => (None, Some(None), "no-answer-past-retries"),
            };
            match pause {
                Some(asked) if tried < RETRIES => {
                    tried += 1;
                    let backoff = Duration::from_secs(1 << tried);
                    std::thread::sleep(asked.unwrap_or(backoff).min(LONGEST_PAUSE));
                }
                _ => {
                    return Err(Failed {
                        cause,
                        status,
                        duration: started.elapsed(),
                    })
                }
            }
        }
    }
}
