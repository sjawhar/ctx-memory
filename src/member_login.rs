//! A member's identity token for a remote ctx server: from a Google Desktop sign-in, or from
//! the account gcloud is signed in as.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Read as _;
use std::net::TcpListener;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use axum::http::{header, StatusCode, Uri};
use axum::routing::get;
use axum::Router;
use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::{oneshot, Notify};

use crate::config::{self, UserConfig};
use crate::output::{self, Outcome, Sink};

const CLIENT_FILE: &str = "CTX_GOOGLE_DESKTOP_CLIENT";
const TOKEN_SOURCE: &str = "CTX_MEMBER_TOKEN";
const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const CALLBACK_TIMEOUT: Duration = Duration::from_mins(5);
const PASTE_PORT: u16 = 47113;

#[derive(Deserialize)]
struct ClientFile {
    installed: DesktopClient,
}

#[derive(Deserialize)]
struct DesktopClient {
    client_id: String,
    client_secret: String,
}

impl DesktopClient {
    fn load(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {CLIENT_FILE}"))?;
        let ClientFile { installed } = serde_json::from_reader(file)
            .map_err(|_| anyhow!("{CLIENT_FILE} must contain Google Desktop app JSON"))?;
        validate_client_id(&installed.client_id)?;
        if installed.client_secret.is_empty() {
            bail!("the Google Desktop app has no client_secret");
        }
        Ok(installed)
    }
}

pub(crate) fn validate_client_id(value: &str) -> Result<()> {
    let valid = value
        .strip_suffix(".apps.googleusercontent.com")
        .is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        });
    if !valid {
        bail!("expected a Google OAuth client ID ending in .apps.googleusercontent.com");
    }
    Ok(())
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
}

#[derive(Serialize, Deserialize)]
struct SavedLogin {
    origin: String,
    client_id: String,
    token: String,
    refresh_token: String,
    expires_at: DateTime<Utc>,
}

impl SavedLogin {
    fn load(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .context("reading the saved sign-in; run ctx login")?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
            bail!("the saved sign-in must be a file readable only by you; run ctx login");
        }
        serde_json::from_reader(file)
            .map_err(|_| anyhow!("the saved sign-in is invalid; run ctx login"))
    }

    fn save(&self, path: &Path) -> Result<()> {
        crate::atomic::write_private(path, &serde_json::to_vec(self)?)
    }

    fn matches(&self, origin: &str, client_id: &str) -> bool {
        self.origin == origin && self.client_id == client_id
    }

    fn update(&mut self, response: TokenResponse) -> Result<()> {
        if response.id_token.is_empty() || !(1..=86_400).contains(&response.expires_in) {
            bail!("Google returned no usable identity token");
        }
        if let Some(refresh) = response.refresh_token.filter(|token| !token.is_empty()) {
            self.refresh_token = refresh;
        }
        self.token = response.id_token;
        self.expires_at = Utc::now() + chrono::Duration::seconds(response.expires_in);
        Ok(())
    }
}

fn lock(path: &Path) -> Result<File> {
    fs::create_dir_all(path)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.join("member-login.lock"))?;
    if !file.metadata()?.is_file() {
        bail!("the sign-in lock is not a file");
    }
    fs2::FileExt::lock_exclusive(&file).context("locking the saved sign-in")?;
    Ok(file)
}

/// Refuses a Desktop sign-in that remote commands would not send: another token setting
/// decides what they send.
fn refuse_other_token_settings() -> Result<()> {
    if std::env::var_os("CTX_SESSION_TOKEN_FILE").is_some() {
        bail!(
            "unset CTX_SESSION_TOKEN_FILE to sign in as a member: remote commands send that token"
        );
    }
    if std::env::var_os("CTX_SERVER_AUDIENCE").is_some_and(|value| !value.is_empty()) {
        bail!("unset CTX_SERVER_AUDIENCE to sign in as a member rather than as a service account");
    }
    if std::env::var_os(TOKEN_SOURCE).is_some() {
        bail!(
            "{TOKEN_SOURCE} takes the member token from gcloud: sign in with `gcloud auth login`, \
             or unset {TOKEN_SOURCE} to sign in with a Google Desktop app"
        );
    }
    Ok(())
}

pub(crate) fn run(
    sink: &mut Sink<'_>,
    json: bool,
    port: Option<u16>,
    paste: bool,
) -> Result<Outcome> {
    refuse_other_token_settings()?;
    let client_file = std::env::var_os(CLIENT_FILE)
        .ok_or_else(|| anyhow!("set {CLIENT_FILE} to the Google Desktop app JSON file"))?;
    let client = DesktopClient::load(Path::new(&client_file))?;
    let user = UserConfig::load()?;
    let base = crate::remote::server_url(&user).ok_or_else(|| {
        anyhow!("set CTX_SERVER or server to the HTTPS server you want to sign in to")
    })?;
    let url = Url::parse(&base).context("reading the configured server URL")?;
    let origin = url.origin().ascii_serialization();
    if url.scheme() != "https"
        || url.host_str().is_none()
        || url.path() != "/"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("sign-in needs an HTTPS server origin, with no credentials, path, query or fragment");
    }
    let state_dir = config::state_base(&user)?;
    let port = port.unwrap_or(if paste { PASTE_PORT } else { 0 });
    let listener = if paste {
        None
    } else {
        Some(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))?)
    };
    let port = listener.as_ref().map_or(Ok(port), |listener| {
        listener.local_addr().map(|addr| addr.port())
    })?;
    if port == 0 {
        bail!("choose a nonzero callback port with --paste");
    }
    let redirect = Url::parse(&format!("http://127.0.0.1:{port}/"))?;
    let state = random_value()?;
    let verifier = random_value()?;
    let authorize = authorize_url(&client, &redirect, &state, &verifier)?;
    writeln!(
        sink.err,
        "Open this URL in your browser to sign in:\n\n{authorize}\n"
    )?;
    let code = if let Some(listener) = listener {
        writeln!(sink.err, "Waiting for the browser on {redirect}")?;
        wait_for_browser(listener, redirect.clone(), state)?
    } else {
        writeln!(
            sink.err,
            "Paste the full {redirect} redirect URL and press Enter:"
        )?;
        let mut pasted = String::new();
        std::io::stdin().read_line(&mut pasted)?;
        let url = Url::parse(pasted.trim()).context("the pasted text is not a redirect URL")?;
        callback_code(&url, &redirect, &state)?
    };
    let code = code.ok_or_else(|| anyhow!("Google did not authorize this sign-in"))?;
    let response = exchange(
        &client,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", redirect.as_str()),
        ],
    )?;
    let mut login = SavedLogin {
        origin,
        client_id: client.client_id,
        token: String::new(),
        refresh_token: String::new(),
        expires_at: Utc::now(),
    };
    login.update(response)?;
    if login.refresh_token.is_empty() {
        bail!("Google returned no refresh token; sign in again and grant consent");
    }
    let _lock = lock(&state_dir)?;
    login.save(&state_dir.join("member-login.json"))?;
    output::emit(
        sink,
        json,
        "login",
        &serde_json::json!({"server": login.origin}),
        |_, out| {
            writeln!(out, "Signed in for {}", login.origin)?;
            Ok(())
        },
    )?;
    Ok(Outcome::Pass)
}

pub(crate) fn identity_token(origin: &str) -> Result<Option<String>> {
    if let Some(source) = std::env::var_os(TOKEN_SOURCE) {
        return gcloud_token(origin, &source).map(Some);
    }
    let Some(client_file) = std::env::var_os(CLIENT_FILE) else {
        return Ok(None);
    };
    if !origin.starts_with("https://") {
        bail!("member sign-in is only sent to the HTTPS origin you signed in to");
    }
    let client = DesktopClient::load(Path::new(&client_file))?;
    let dir = config::state_base(&UserConfig::load()?)?;
    let path = dir.join("member-login.json");
    let use_login = |login: SavedLogin| {
        if !login.matches(origin, &client.client_id) {
            bail!("the saved sign-in is for another server or client; run ctx login");
        }
        Ok(login)
    };
    let fresh = |login: &SavedLogin| login.expires_at > Utc::now() + chrono::Duration::seconds(30);
    let login = use_login(SavedLogin::load(&path)?)?;
    if fresh(&login) {
        return Ok(Some(login.token));
    }
    // Two callers can discover expiration together. Only the first needs to refresh.
    let _lock = lock(&dir)?;
    let mut login = use_login(SavedLogin::load(&path)?)?;
    if !fresh(&login) {
        let response = exchange(
            &client,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &login.refresh_token),
            ],
        )
        .context("renewing the member sign-in; if it was revoked, run ctx login")?;
        login.update(response)?;
        login.save(&path)?;
    }
    Ok(Some(login.token))
}

/// The identity token of the account gcloud is signed in as, when `CTX_MEMBER_TOKEN=gcloud`.
///
/// Google names gcloud's own OAuth client as the audience of that token, not this server, so
/// every server that takes gcloud's tokens takes this one as well. It goes only to the HTTPS
/// origin the member sets in `CTX_SERVER`, never to a server saved in the user config.
fn gcloud_token(origin: &str, source: &OsStr) -> Result<String> {
    if source != "gcloud" {
        bail!("{TOKEN_SOURCE} takes only gcloud; unset it to send no token from gcloud");
    }
    if std::env::var_os(CLIENT_FILE).is_some() {
        bail!("set {TOKEN_SOURCE} or {CLIENT_FILE}, not both: each names where the member token comes from");
    }
    let named = std::env::var("CTX_SERVER")
        .ok()
        .and_then(|value| reqwest::Url::parse(value.trim()).ok())
        .is_some_and(|url| url.scheme() == "https" && url.origin().ascii_serialization() == origin);
    if !named {
        bail!("a member token from gcloud is only sent to an HTTPS origin set in CTX_SERVER");
    }
    let output = Command::new("gcloud")
        .args(["auth", "print-identity-token"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| {
            format!(
                "running gcloud auth print-identity-token; install gcloud or unset {TOKEN_SOURCE}"
            )
        })?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let last = said
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("");
        bail!(
            "gcloud auth print-identity-token failed ({}): {}; sign in with gcloud auth login",
            output.status,
            crate::redact::one_line(last.trim())
        );
    }
    let printed = String::from_utf8(output.stdout).unwrap_or_default();
    let token = printed.trim();
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("gcloud printed no identity token; sign in with gcloud auth login");
    }
    Ok(token.to_owned())
}

fn random_value() -> Result<String> {
    let mut bytes = [0_u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(BASE64_URL_SAFE_NO_PAD.encode(bytes))
}

fn authorize_url(
    client: &DesktopClient,
    redirect: &Url,
    state: &str,
    verifier: &str,
) -> Result<Url> {
    let challenge = BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok(Url::parse_with_params(
        AUTHORIZE_URL,
        [
            ("client_id", client.client_id.as_str()),
            ("redirect_uri", redirect.as_str()),
            ("response_type", "code"),
            ("scope", "openid email"),
            ("state", state),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
            ("access_type", "offline"),
            ("prompt", "consent select_account"),
        ],
    )?)
}

fn callback_code(url: &Url, redirect: &Url, expected_state: &str) -> Result<Option<String>> {
    if url.origin() != redirect.origin()
        || url.path() != redirect.path()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("the callback did not come back to the sign-in redirect address");
    }
    let mut state = None;
    let mut code = None;
    let mut refused = false;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "state" if state.is_none() => state = Some(value),
            "code" if code.is_none() => code = Some(value),
            "code" | "state" => bail!("the callback repeated a sign-in field"),
            "error" => refused = true,
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        bail!("the callback state did not match this sign-in");
    }
    if refused && code.is_none() {
        return Ok(None);
    }
    code.filter(|code| !refused && !code.is_empty())
        .map(|code| Some(code.into_owned()))
        .ok_or_else(|| anyhow!("the callback had no authorization code"))
}

fn wait_for_browser(listener: TcpListener, redirect: Url, state: String) -> Result<Option<String>> {
    listener.set_nonblocking(true)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let (send, receive) = oneshot::channel();
            let send = Arc::new(Mutex::new(Some(send)));
            let stop = Arc::new(Notify::new());
            let app = Router::new().route(
                "/",
                get({
                    let stop = Arc::clone(&stop);
                    move |uri: Uri| {
                        let stop = Arc::clone(&stop);
                        let send = Arc::clone(&send);
                        let result = redirect
                            .join(&uri.to_string())
                            .ok()
                            .and_then(|url| callback_code(&url, &redirect, &state).ok());
                        async move {
                            let mut reply = (
                                StatusCode::BAD_REQUEST,
                                [
                                    (header::CACHE_CONTROL, "no-store"),
                                    (header::REFERRER_POLICY, "no-referrer"),
                                ],
                                "Not a callback for this sign-in.",
                            );
                            if let Some((code, send)) = result
                                .and_then(|code| send.lock().ok()?.take().map(|send| (code, send)))
                            {
                                drop(send.send(code));
                                stop.notify_one();
                                reply.0 = StatusCode::OK;
                                reply.2 = "Return to ctx to see whether the sign-in completed.";
                            }
                            reply
                        }
                    }
                }),
            );
            let listener = tokio::net::TcpListener::from_std(listener)?;
            tokio::time::timeout(CALLBACK_TIMEOUT, async {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        stop.notified().await;
                    })
                    .await?;
                Ok(receive.await?)
            })
            .await
            .context("timed out waiting for the browser sign-in")?
        })
}

fn exchange(client: &DesktopClient, fields: &[(&str, &str)]) -> Result<TokenResponse> {
    let mut form = Vec::with_capacity(fields.len() + 2);
    form.extend_from_slice(fields);
    form.extend([
        ("client_id", client.client_id.as_str()),
        ("client_secret", client.client_secret.as_str()),
    ]);
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .post(TOKEN_URL)
        .form(&form)
        .send()
        .map_err(|_| anyhow!("could not reach Google's token endpoint"))?;
    if !response.status().is_success() {
        bail!(
            "Google's token endpoint refused the sign-in (HTTP {})",
            response.status().as_u16()
        );
    }
    response
        .json()
        .map_err(|_| anyhow!("Google returned no usable identity token"))
}

#[cfg(test)]
mod tests;
