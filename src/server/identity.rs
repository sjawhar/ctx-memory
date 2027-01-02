//! Who called the server, and how they proved it.
//!
//! Three ports, three rules. Cloud Run ingress checks a Google identity token against Google's
//! keys or a session token against the configured Kubernetes API. It trusts no identity header.
//! The loopback port behind the Tailscale sidecar carries the login header
//! Tailscale Serve sets for a signed-in user device and strips for a tagged one. A tagged node
//! is identified, when the deployment allows its tag, by asking tailscaled's local API who the
//! address in `X-Forwarded-For` is: Tailscale Serve overwrites that header with the tailnet
//! address the request came from, and only the sidecar can reach the loopback port. A request
//! with neither has no caller. The local port, on a machine with one person on it, asks for no
//! proof: every request there is the one caller the server was started with, unless a web page
//! in the machine's browser sent it.

use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use axum::http::header::{AUTHORIZATION, HOST, ORIGIN};
use axum::http::HeaderMap;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::Mutex;

use super::kubernetes;

/// Where Google publishes the keys that sign identity tokens.
pub const GOOGLE_KEYS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";

/// The issuer values Google puts in an identity token.
pub(super) const GOOGLE_ISSUERS: [&str; 2] = ["https://accounts.google.com", "accounts.google.com"];

/// The header Tailscale Serve sets for a signed-in user device.
pub const TAILSCALE_LOGIN_HEADER: &str = "Tailscale-User-Login";

/// The header Tailscale Serve overwrites with the tailnet address a request came from.
pub const FORWARDED_FOR_HEADER: &str = "X-Forwarded-For";

/// The host name tailscaled's local API requires on every request to it.
const LOCAL_API_HOST: &str = "local-tailscaled.sock";

/// How long one question to tailscaled's local API may take.
const WHOIS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a fetched key set is used before it is fetched again.
const KEYS_LIFETIME: Duration = Duration::from_secs(3600);

/// Who asked for a command, and how they proved it.
#[derive(Clone, Debug)]
pub struct Caller {
    pub name: String,
    pub email: String,
    pub via: Via,
}

/// How a caller proved who they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    GoogleToken,
    /// A projected Kubernetes token for a Pod whose protected label names its owner.
    KubernetesSession,
    Tailscale,
    /// A tagged tailnet node, by a tag the deployment allows; tailscaled named its tags.
    TailscaleTag,
    /// The local listener of a machine with one person on it, who was named when the server
    /// started.
    Local,
}

/// The claims this server reads from a Google identity token.
#[derive(Debug, Deserialize)]
struct Claims {
    aud: Audiences,
    email: Option<String>,
    email_verified: Option<bool>,
    /// The domain Google hosts the account for. Google names it only for an account of a
    /// Google Workspace or Cloud Identity organization.
    hd: Option<String>,
    name: Option<String>,
}

/// A token's `aud`: one audience, as Google writes it, or a list.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Audiences {
    One(String),
    Many(Vec<String>),
}

impl Audiences {
    fn names(&self, audience: &str) -> bool {
        match self {
            Self::One(one) => one == audience,
            Self::Many(many) => many.iter().any(|one| one == audience),
        }
    }
}

/// Who may call the ingress listener, or read a window's context.
///
/// A Google identity token proves which account minted it, nothing more: every Google account
/// and every service account in every project can mint one for any audience it is told. The
/// audience says which server the caller meant to reach. This list says who the server will
/// answer, and it is the only such check this program has of its own — the Cloud Run invoker
/// check lives in the deployment, which this program cannot read.
#[derive(Clone, Debug)]
pub struct Allowed {
    /// Full account emails, lowercased.
    accounts: Vec<String>,
    /// Domains, lowercased and without the `@`.
    domains: Vec<String>,
    /// Tailnet tags (`tag:<name>`); only [`Allowed::callers`] takes them.
    tags: Vec<String>,
}

impl Allowed {
    /// Reads the list the deployment configured for the ingress listener.
    ///
    /// An entry is an account email, or `@domain` for every account in one domain.
    ///
    /// # Errors
    ///
    /// Returns an error when the list is empty or an entry is neither of those, because a
    /// server that would answer anybody must not start by accident.
    pub fn parse(entries: &[String]) -> Result<Self> {
        Self::read(entries, false)
    }

    /// Reads a list of callers that may come through either door: an account email, `@domain`,
    /// or a tailnet tag (`tag:<name>`) for a tagged node `--tailnet-allow-tag` admits.
    ///
    /// # Errors
    ///
    /// Returns an error when the list is empty or an entry is none of those.
    pub fn callers(entries: &[String]) -> Result<Self> {
        Self::read(entries, true)
    }

    fn read(entries: &[String], take_tags: bool) -> Result<Self> {
        let mut accounts = Vec::new();
        let mut domains = Vec::new();
        let mut tags = Vec::new();
        for entry in entries {
            let trimmed = entry.trim();
            if take_tags && trimmed.starts_with("tag:") {
                tags.push(tag(trimmed)?);
                continue;
            }
            let entry = trimmed.to_lowercase();
            if let Some(domain) = entry.strip_prefix('@') {
                if domain.is_empty() || domain.contains('@') {
                    bail!("{entry} is not a domain");
                }
                domains.push(domain.to_owned());
            } else if entry.contains('@') {
                accounts.push(entry);
            } else if !entry.is_empty() {
                if take_tags {
                    bail!("{entry} is neither an account email, an @domain nor a tag:<name>");
                }
                bail!("{entry} is neither an account email nor an @domain");
            }
        }
        if accounts.is_empty() && domains.is_empty() && tags.is_empty() {
            bail!("no principal is allowed to call this server");
        }
        Ok(Self {
            accounts,
            domains,
            tags,
        })
    }

    /// Whether this server answers a caller, named by its email or, for a tagged tailnet
    /// node, by its tag.
    #[must_use]
    pub fn admits(&self, email: &str) -> bool {
        let trimmed = email.trim();
        if trimmed.starts_with("tag:") {
            return self.tags.iter().any(|allowed| allowed == trimmed);
        }
        let email = trimmed.to_lowercase();
        if self.accounts.iter().any(|allowed| allowed == &email) {
            return true;
        }
        let Some((_, domain)) = email.split_once('@') else {
            return false;
        };
        self.domains.iter().any(|allowed| allowed == domain)
    }
}

/// One tailnet tag, checked: `tag:` and a name of ASCII letters, digits and dashes that starts
/// with a letter, as Tailscale's policy file takes them.
///
/// # Errors
///
/// Returns an error when the entry is not of that shape.
pub fn tag(entry: &str) -> Result<String> {
    let entry = entry.trim();
    let name = entry
        .strip_prefix("tag:")
        .ok_or_else(|| anyhow!("{entry:?} is not a tailnet tag: a tag is tag:<name>"))?;
    let starts_with_letter = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
    if !starts_with_letter || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!(
            "{entry:?} is not a tailnet tag: the name after tag: is ASCII letters, digits and \
             dashes, starting with a letter"
        );
    }
    Ok(entry.to_owned())
}

/// Reads the tailnet tags a deployment allows, skipping repeats. Every entry must be a tag: a
/// blank one (`--tailnet-allow-tag ''`, a stray comma) is refused rather than dropped, since
/// dropping it would start a server that meant to admit a tag without the checks that go with
/// one.
///
/// # Errors
///
/// Returns an error when an entry is not a tailnet tag ([`tag`]).
pub fn tags(entries: &[String]) -> Result<Vec<String>> {
    let mut tags: Vec<String> = Vec::new();
    for entry in entries {
        let tag = tag(entry)?;
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    Ok(tags)
}

/// Verifies the bearer at the ingress listener against the configured issuer.
pub struct Ingress {
    google: Google,
    kubernetes: Option<kubernetes::Verifier>,
}

impl Ingress {
    pub(super) const fn new(google: Google, kubernetes: Option<kubernetes::Verifier>) -> Self {
        Self { google, kubernetes }
    }

    pub(super) async fn caller(&self, headers: &HeaderMap) -> Result<Caller> {
        let Some(kubernetes) = &self.kubernetes else {
            return self.google.caller(headers).await;
        };
        if headers.get_all(AUTHORIZATION).iter().nth(1).is_some() {
            bail!("the request carries more than one Authorization header");
        }
        let token = bearer(headers)?;
        if kubernetes.selects(token)? {
            return kubernetes.caller(token).await.map_err(|cause| {
                eprintln!(
                    "checking Kubernetes session identity: {}",
                    crate::redact::one_line(&format!("{cause:#}"))
                );
                anyhow!("Kubernetes session authentication failed")
            });
        }
        self.google.verify_token(token).await
    }
}

fn bearer(headers: &HeaderMap) -> Result<&str> {
    let authorization = headers
        .get(AUTHORIZATION)
        .ok_or_else(|| anyhow!("no Authorization header"))?
        .to_str()
        .context("the Authorization header is not text")?;
    Ok(authorization
        .strip_prefix("Bearer ")
        .ok_or_else(|| anyhow!("the Authorization header is not a bearer token"))?
        .trim())
}

/// One key set, with the moment it was fetched.
struct Cached {
    fetched: Instant,
    keys: JwkSet,
}

/// Checks Google identity tokens against the configured audiences and allowed principals.
pub struct Google {
    keys_url: String,
    validation: Validation,
    member_audience: Option<String>,
    allowed: Allowed,
    client: reqwest::Client,
    cached: Mutex<Option<Cached>>,
}

impl Google {
    /// Prepares the checker with the machine audience and optional member audience.
    ///
    /// # Errors
    ///
    /// Returns an error when the member audience is the machine audience, or when the HTTP
    /// client cannot be built.
    pub fn new(
        keys_url: String,
        audience: &str,
        member_audience: Option<&str>,
        allowed: Allowed,
    ) -> Result<Self> {
        let mut validation = Validation::new(Algorithm::RS256);
        if let Some(member) = member_audience {
            // A member token needs a hosted domain and a machine token does not, so the
            // audience is what tells them apart, and one audience cannot name both.
            if member.trim() == audience.trim() {
                bail!(
                    "--member-audience is the same as --audience ({audience}): a member token \
                     must come from an account an organization hosts and a machine token need \
                     not, so give machine callers an audience of their own, such as this \
                     server's URL"
                );
            }
            validation.set_audience(&[audience, member]);
        } else {
            validation.set_audience(&[audience]);
        }
        validation.set_issuer(&GOOGLE_ISSUERS);
        validation.set_required_spec_claims(&["exp", "aud", "iss"]);
        Ok(Self {
            keys_url,
            validation,
            member_audience: member_audience.map(str::to_owned),
            allowed,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .context("building the identity HTTP client")?,
            cached: Mutex::new(None),
        })
    }

    /// Identifies the caller of a request that carries a Google identity token.
    ///
    /// # Errors
    ///
    /// Returns an error when the token is missing, unreadable, signed by an unknown key,
    /// meant for another audience, expired, carries no verified email, is a member token from
    /// an account no organization hosts, or names an account this server does not answer.
    pub async fn caller(&self, headers: &HeaderMap) -> Result<Caller> {
        self.verify_token(bearer(headers)?).await
    }

    async fn verify_token(&self, token: &str) -> Result<Caller> {
        let header = decode_header(token).context("reading the token header")?;
        if header.alg != Algorithm::RS256 {
            bail!("identity tokens must be signed with RS256");
        }
        let key_id = header
            .kid
            .ok_or_else(|| anyhow!("the token names no signing key"))?;
        let key = self.key(&key_id).await?;
        let decoded = decode::<Claims>(token, &key, &self.validation)
            .context("checking the identity token")?;
        let email = decoded
            .claims
            .email
            .ok_or_else(|| anyhow!("the identity token carries no email"))?;
        // Google states for itself whether it checked the address. An unchecked one names
        // nobody, and the allow list below is read against the name.
        if decoded.claims.email_verified != Some(true) {
            bail!("the identity token's email is not verified");
        }
        // The member audience can be a client any Google account signs in to, such as the one
        // gcloud uses, and an account outside an organization can still have verified an
        // address in the organization's domain. Google names the domain it hosts an account for
        // in `hd`, so a member token without one names nobody the allow list can mean.
        let member = self
            .member_audience
            .as_deref()
            .is_some_and(|audience| decoded.claims.aud.names(audience));
        if member && decoded.claims.hd.as_deref().is_none_or(str::is_empty) {
            bail!(
                "{email} signed in with an account no organization hosts: a member token needs \
                 a hosted domain (hd)"
            );
        }
        if !self.allowed.admits(&email) {
            bail!("{email} is not allowed to call this server");
        }
        let name = decoded
            .claims
            .name
            .unwrap_or_else(|| local_part(&email).to_owned());
        Ok(Caller {
            name,
            email,
            via: Via::GoogleToken,
        })
    }

    /// The signing key with this id, fetching the key set when it is missing or stale.
    async fn key(&self, key_id: &str) -> Result<DecodingKey> {
        let mut cached = self.cached.lock().await;
        let fresh = cached.as_ref().is_some_and(|cached| {
            cached.fetched.elapsed() < KEYS_LIFETIME && cached.keys.find(key_id).is_some()
        });
        if !fresh {
            let keys: JwkSet = self
                .client
                .get(&self.keys_url)
                .send()
                .await
                .with_context(|| format!("fetching {}", self.keys_url))?
                .error_for_status()
                .with_context(|| format!("fetching {}", self.keys_url))?
                .json()
                .await
                .with_context(|| format!("decoding {}", self.keys_url))?;
            *cached = Some(Cached {
                fetched: Instant::now(),
                keys,
            });
        }
        let keys = cached
            .as_ref()
            .ok_or_else(|| anyhow!("no signing keys were loaded"))?;
        let key = keys
            .keys
            .find(key_id)
            .ok_or_else(|| anyhow!("no signing key {key_id} in {}", self.keys_url))?;
        DecodingKey::from_jwk(key).context("reading a Google signing key")
    }
}

/// The tagged tailnet nodes the tailnet listener answers, and how it asks who a node is.
///
/// Tailscale Serve sends no login header for a tagged node, so the node is named by the address
/// Serve writes into `X-Forwarded-For`, which tailscaled's local API maps to the node and its
/// tags. Only a node carrying one of these tags is answered, and it is named by that tag.
#[derive(Debug)]
pub struct TailnetTags {
    tags: Vec<String>,
    whois: reqwest::Client,
}

/// What this server reads from the local API's answer to `whois`.
#[derive(Debug, Deserialize)]
struct WhoIs {
    #[serde(rename = "Node")]
    node: Option<WhoIsNode>,
}

#[derive(Debug, Deserialize)]
struct WhoIsNode {
    #[serde(rename = "Tags", default)]
    tags: Option<Vec<String>>,
}

impl TailnetTags {
    /// Answers the nodes carrying one of `tags`, asking the tailscaled whose local API listens
    /// on `socket`. The socket is not opened until a request needs it.
    ///
    /// # Errors
    ///
    /// Returns an error when `tags` is empty or the HTTP client cannot be built.
    pub fn new(tags: Vec<String>, socket: &Path) -> Result<Self> {
        if tags.is_empty() {
            bail!("no tailnet tag is allowed");
        }
        let whois = reqwest::Client::builder()
            .unix_socket(socket)
            .timeout(WHOIS_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building the tailscaled local API client")?;
        Ok(Self { tags, whois })
    }

    /// Identifies a request without a login header by the node it came from.
    async fn caller(&self, headers: &HeaderMap) -> Result<Caller> {
        let address = forwarded_for(headers)?;
        // A failure to reach or read the local API is logged here and answered with a fixed
        // message: its error chain names the socket path and the local API's URL, which the
        // caller has no need of.
        let unanswered = |error: &dyn std::fmt::Display| {
            eprintln!(
                "asking tailscaled who {address} is: {}",
                crate::redact::one_line(&error.to_string())
            );
            anyhow!("tailscaled's local API did not say who {address} is")
        };
        let response = self
            .whois
            .get(format!("http://{LOCAL_API_HOST}/localapi/v0/whois"))
            .query(&[("addr", address.to_string())])
            .send()
            .await
            .map_err(|error| unanswered(&format!("{:#}", anyhow::Error::from(error))))?;
        let status = response.status();
        if !status.is_success() {
            bail!("tailscaled does not name a node at {address} (status {status})");
        }
        let whois: WhoIs = response
            .json()
            .await
            .map_err(|error| unanswered(&format!("{:#}", anyhow::Error::from(error))))?;
        let node_tags = whois.node.and_then(|node| node.tags).unwrap_or_default();
        if node_tags.is_empty() {
            bail!("no {TAILSCALE_LOGIN_HEADER} header, and the node at {address} carries no tag");
        }
        let tag = self
            .tags
            .iter()
            .find(|allowed| node_tags.contains(allowed))
            .ok_or_else(|| {
                anyhow!(
                    "the node at {address} carries {}, and --tailnet-allow-tag allows none of them",
                    node_tags.join(", ")
                )
            })?;
        Ok(Caller {
            name: tag.clone(),
            email: tag.clone(),
            via: Via::TailscaleTag,
        })
    }
}

/// The one address Tailscale Serve wrote into `X-Forwarded-For`.
fn forwarded_for(headers: &HeaderMap) -> Result<IpAddr> {
    let mut values = headers.get_all(FORWARDED_FOR_HEADER).iter();
    let value = values.next().ok_or_else(|| {
        anyhow!("no {TAILSCALE_LOGIN_HEADER} header, and no {FORWARDED_FOR_HEADER} header")
    })?;
    if values.next().is_some() {
        bail!("more than one {FORWARDED_FOR_HEADER} header");
    }
    value
        .to_str()
        .ok()
        .and_then(|text| text.trim().parse::<IpAddr>().ok())
        .ok_or_else(|| anyhow!("the {FORWARDED_FOR_HEADER} header is not exactly one IP address"))
}

/// Identifies the caller of a request that came through the Tailscale sidecar.
///
/// The login header names a signed-in user device whenever it is there. Without it, a tagged
/// node is identified by its tag when `tags` allows one ([`TailnetTags`]).
///
/// # Errors
///
/// Returns an error when the login header is empty, or missing and the request's node is not
/// one `tags` admits (or `tags` is `None`).
pub async fn tailscale(headers: &HeaderMap, tags: Option<&TailnetTags>) -> Result<Caller> {
    match tags {
        Some(tags) if !headers.contains_key(TAILSCALE_LOGIN_HEADER) => tags.caller(headers).await,
        _ => login(headers),
    }
}

/// Identifies a signed-in user device by the login header Tailscale Serve sets.
fn login(headers: &HeaderMap) -> Result<Caller> {
    let login = headers
        .get(TAILSCALE_LOGIN_HEADER)
        .ok_or_else(|| anyhow!("no {TAILSCALE_LOGIN_HEADER} header"))?
        .to_str()
        .context("the Tailscale login header is not text")?
        .trim();
    if login.is_empty() {
        bail!("the {TAILSCALE_LOGIN_HEADER} header is empty");
    }
    Ok(Caller {
        name: local_part(login).to_owned(),
        email: login.to_owned(),
        via: Via::Tailscale,
    })
}

/// Reads the one caller of the local listener from `Name <email>`, the form git writes an
/// author in.
///
/// # Errors
///
/// Returns an error when the text is not one name and one address in that form, which git
/// would refuse as an author or read as someone else: a part that begins or ends with a
/// character git strips there ([`git_strips`]) is written without it, and a name of nothing
/// else is refused.
pub fn local(text: &str) -> Result<Caller> {
    let refused = || anyhow!("{text:?} is not `Name <email>`, the form git writes an author in");
    let (name, email) = text
        .trim()
        .strip_suffix('>')
        .and_then(|inner| inner.split_once('<'))
        .ok_or_else(refused)?;
    let name = name.trim();
    let well_formed = !text.contains(char::is_control)
        && !name.is_empty()
        && !name.contains(['<', '>'])
        && !email.contains(['<', '>'])
        && !email.contains(char::is_whitespace)
        && email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && !domain.is_empty() && !domain.contains('@')
        })
        && ![name, email]
            .iter()
            .any(|part| part.starts_with(git_strips) || part.ends_with(git_strips));
    if !well_formed {
        return Err(refused());
    }
    Ok(Caller {
        name: name.to_owned(),
        email: email.to_owned(),
        via: Via::Local,
    })
}

/// The characters git strips from each end of an author's name and address (`crud` in git's
/// `ident.c`).
fn git_strips(c: char) -> bool {
    c <= ' ' || matches!(c, ',' | ':' | ';' | '<' | '>' | '"' | '\\' | '\'')
}

/// Refuses a request at the local listener that a web page made.
///
/// That port asks for no proof, which holds for the processes of the one person on the
/// machine, but a page from anywhere on the web runs in that person's browser too. A browser
/// names the page's origin in `Origin` on every request a page posts to another origin, so a
/// request that carries `Origin` is refused. A page's `<img>`, `<script>` or no-cors `fetch` is
/// a GET that carries no `Origin`, but a browser adds the Fetch Metadata headers
/// (`Sec-Fetch-Site` and the rest) to every request it sends to a loopback address, so a
/// request that carries any `Sec-Fetch-*` header is refused too. A page whose own host name was
/// pointed at this machine (DNS rebinding) is of the port's origin, and could read its answers,
/// but it still names its own host in `Host`, so a `Host` other than `localhost` or a loopback
/// address is refused as well. The `ctx` client sends neither `Origin` nor any `Sec-Fetch-*`
/// header, and names the loopback address it was given.
///
/// # Errors
///
/// Returns an error naming the header that shows a web page sent the request.
pub fn local_request(headers: &HeaderMap) -> Result<()> {
    if headers.contains_key(ORIGIN) {
        bail!("the local listener answers no web page, and this request carries an Origin header");
    }
    if let Some(name) = headers
        .keys()
        .find(|name| name.as_str().starts_with("sec-fetch-"))
    {
        bail!(
            "the local listener answers no web page, and this request carries {name}, a header \
             only a browser sends"
        );
    }
    let Some(host) = headers.get(HOST) else {
        return Ok(());
    };
    if !host.to_str().is_ok_and(names_this_machine) {
        bail!(
            "the local listener answers only requests to localhost or a loopback address, and \
             this one names {host:?} as its Host"
        );
    }
    Ok(())
}

/// Whether `host`, a `Host` header's value, is `localhost` or a loopback address, with or
/// without a port.
fn names_this_machine(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(rest, |(address, _)| address),
        None => host.split_once(':').map_or(host, |(name, _)| name),
    };
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn local_part(email: &str) -> &str {
    email.split('@').next().unwrap_or(email)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    use super::{
        local, local_part, local_request, tag, tags, tailscale, Allowed, Google, TailnetTags, Via,
        FORWARDED_FOR_HEADER, TAILSCALE_LOGIN_HEADER,
    };
    use anyhow::{ensure, Context as _};
    use axum::http::header::{HOST, ORIGIN};
    use axum::http::HeaderMap;

    #[tokio::test]
    async fn tailscale_login_names_the_caller() -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        headers.insert(TAILSCALE_LOGIN_HEADER, "ada@example.com".parse()?);
        let caller = tailscale(&headers, None).await?;
        assert_eq!(caller.email, "ada@example.com");
        assert_eq!(caller.name, "ada");
        assert_eq!(caller.via, Via::Tailscale);
        Ok(())
    }

    #[tokio::test]
    async fn a_tagged_device_has_no_caller_without_an_allowed_tag() {
        let error = tailscale(&HeaderMap::new(), None)
            .await
            .err()
            .map(|e| e.to_string());
        assert_eq!(error, Some(format!("no {TAILSCALE_LOGIN_HEADER} header")));
    }

    #[test]
    fn a_login_without_a_domain_is_its_own_name() {
        assert_eq!(local_part("ada"), "ada");
    }

    #[test]
    fn the_local_caller_is_a_name_and_an_email() -> anyhow::Result<()> {
        let caller = local("  Ada Lovelace  <ada@example.org> ")?;
        assert_eq!(caller.name, "Ada Lovelace");
        assert_eq!(caller.email, "ada@example.org");
        assert_eq!(caller.via, Via::Local);
        Ok(())
    }

    /// Each part git needs for an author is there, once, and holds nothing that would change
    /// what git reads: no angle bracket in the name, no second address, no line break.
    #[test]
    fn a_local_caller_that_is_not_a_name_and_an_email_is_refused() {
        for text in [
            "",
            "ada@example.org",
            "Ada Lovelace",
            "<ada@example.org>",
            "Ada Lovelace <>",
            "Ada Lovelace <ada>",
            "Ada Lovelace <@example.org>",
            "Ada Lovelace <ada@>",
            "Ada Lovelace <ada@example.org> again",
            "Ada <Lovelace> <ada@example.org>",
            "Ada Lovelace <ada@example.org",
            "Ada Lovelace <ada <ada@example.org>>",
            "Ada Lovelace <ada example@example.org>",
            "Ada\nLovelace <ada@example.org>",
            "Ada Lovelace <ada@example.org\n>",
            "' <ada@example.org>",
            "Ada, <ada@example.org>",
            "Ada Lovelace <\"ada\"@example.org>",
            "Ada Lovelace <ada@example.org;>",
            "Ada <ada<x@example.org>",
            "Ada <a@b@example.org>",
            "Ada > Lovelace <ada@example.org>",
        ] {
            let refused = local(text).err().map(|error| error.to_string());
            assert!(
                refused
                    .as_deref()
                    .is_some_and(|why| why.contains("Name <email>")),
                "{text:?}: {refused:?}"
            );
        }
    }

    /// The `ctx` client names the loopback address it was given and sends neither `Origin` nor
    /// any `Sec-Fetch-*` header; a web page in the browser sends `Origin` on a post, the browser
    /// adds the `Sec-Fetch-*` headers to every request to a loopback address, and a page reached
    /// by DNS rebinding names its own host.
    #[test]
    fn the_local_listener_answers_no_web_page() -> anyhow::Result<()> {
        for host in [
            None,
            Some("127.0.0.1:4100"),
            Some("127.0.0.1"),
            Some("LOCALHOST:4100"),
            Some("[::1]:4100"),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(host) = host {
                headers.insert(HOST, host.parse()?);
            }
            assert!(local_request(&headers).is_ok(), "{host:?}");
        }
        for host in [
            "example.org:4100",
            "127.0.0.1.example.org:4100",
            "localhost.example.org",
            "[2001:db8::1]:4100",
            "0.0.0.0:4100",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(HOST, host.parse()?);
            assert!(local_request(&headers).is_err(), "{host:?}");
        }
        let mut headers = HeaderMap::new();
        headers.insert(HOST, "127.0.0.1:4100".parse()?);
        headers.insert(ORIGIN, "https://example.org".parse()?);
        assert!(local_request(&headers).is_err());
        // An `<img>`, a `<script>` or a no-cors `fetch` from any page is a GET without `Origin`.
        for (name, value) in [
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "no-cors"),
            ("sec-fetch-dest", "image"),
            ("sec-fetch-user", "?1"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(HOST, "127.0.0.1:4100".parse()?);
            headers.insert(name, value.parse()?);
            let refused = local_request(&headers).err().map(|error| error.to_string());
            assert!(
                refused.as_deref().is_some_and(|why| why.contains(name)),
                "{name}: {refused:?}"
            );
        }
        Ok(())
    }

    /// A fake tailscaled local API on a unix socket: `whois?addr=` answers each known address
    /// with its node's tags, and 404 for any other, as tailscaled does. Every request line is
    /// recorded with its Host header. Its short socket path does not depend on `TMPDIR`.
    struct FakeLocalApi {
        dir: PathBuf,
        socket: PathBuf,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl FakeLocalApi {
        fn start(label: &str, nodes: &[(&str, Option<&[&str]>)]) -> anyhow::Result<Self> {
            let output = Command::new("mktemp")
                .args(["-d", &format!("/tmp/ctx-localapi-{label}.XXXXXX")])
                .output()
                .context("creating a short socket directory")?;
            ensure!(
                output.status.success(),
                "creating a short socket directory: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let dir = PathBuf::from(
                String::from_utf8(output.stdout)
                    .context("socket directory is not UTF-8")?
                    .trim_end(),
            );
            let api = Self {
                socket: dir.join("tailscaled.sock"),
                dir,
                asked: Arc::new(Mutex::new(Vec::new())),
            };
            let listener = UnixListener::bind(&api.socket)?;
            let record = Arc::clone(&api.asked);
            let nodes: Vec<(String, Option<Vec<String>>)> = nodes
                .iter()
                .map(|(address, tags)| {
                    (
                        (*address).to_owned(),
                        tags.map(|tags| tags.iter().map(|t| (*t).to_owned()).collect()),
                    )
                })
                .collect();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let Ok(reader) = stream.try_clone() else {
                        return;
                    };
                    let mut reader = BufReader::new(reader);
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).is_err() {
                        continue;
                    }
                    let mut host = String::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("host") {
                                value.trim().clone_into(&mut host);
                            }
                        }
                    }
                    let target = request_line.split(' ').nth(1).unwrap_or("").to_owned();
                    if let Ok(mut asked) = record.lock() {
                        asked.push(format!("{host} {target}"));
                    }
                    let address = target
                        .split_once("addr=")
                        .map_or_default(|(_, address)| address.replace("%3A", ":"));
                    let (status, body) = match nodes.iter().find(|(known, _)| *known == address) {
                        Some((_, tags)) => (
                            "200 OK",
                            serde_json::json!({
                                "Node": { "Name": "node.example.ts.net.", "Tags": tags },
                                "UserProfile": { "LoginName": "tagged-devices" },
                            })
                            .to_string(),
                        ),
                        None => ("404 Not Found", "no match for IP:port\n".to_owned()),
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Ok(api)
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().map_or_default(|asked| asked.clone())
        }
    }

    impl Drop for FakeLocalApi {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn allow(socket: &Path) -> anyhow::Result<TailnetTags> {
        TailnetTags::new(
            vec!["tag:ctx-ingest".to_owned(), "tag:ctx-legion".to_owned()],
            socket,
        )
    }

    fn forwarded(values: &[&str]) -> anyhow::Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(FORWARDED_FOR_HEADER, value.parse()?);
        }
        Ok(headers)
    }

    async fn refusal(headers: &HeaderMap, tags: &TailnetTags) -> String {
        match tailscale(headers, Some(tags)).await {
            Ok(caller) => format!("admitted {caller:?}"),
            Err(error) => format!("{error:#}"),
        }
    }

    /// A tagged node carrying an allowed tag is named by that tag, as name and email both, and
    /// the local API is asked with the host name tailscaled requires.
    #[tokio::test]
    async fn an_allowed_tag_names_the_caller() -> anyhow::Result<()> {
        let api = FakeLocalApi::start(
            "allowed",
            &[
                ("100.64.0.7", Some(&["tag:other", "tag:ctx-ingest"])),
                ("fd7a:115c:a1e0::7", Some(&["tag:ctx-legion"])),
            ],
        )?;
        let tags = allow(&api.socket)?;
        let caller = tailscale(&forwarded(&["100.64.0.7"])?, Some(&tags)).await?;
        assert_eq!(
            (caller.name.as_str(), caller.email.as_str(), caller.via),
            ("tag:ctx-ingest", "tag:ctx-ingest", Via::TailscaleTag)
        );
        let caller = tailscale(&forwarded(&["fd7a:115c:a1e0::7"])?, Some(&tags)).await?;
        assert_eq!(caller.email, "tag:ctx-legion");
        assert_eq!(
            api.asked().first().map(String::as_str),
            Some("local-tailscaled.sock /localapi/v0/whois?addr=100.64.0.7")
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_node_whose_tags_are_not_allowed_is_refused() -> anyhow::Result<()> {
        let api = FakeLocalApi::start("not-allowed", &[("100.64.0.8", Some(&["tag:other"]))])?;
        let tags = allow(&api.socket)?;
        assert_eq!(
            refusal(&forwarded(&["100.64.0.8"])?, &tags).await,
            "the node at 100.64.0.8 carries tag:other, and --tailnet-allow-tag allows none of them"
        );
        Ok(())
    }

    /// A user device without the login header is no tagged node: Serve always sends the header
    /// for one, so its absence there means something is wrong, and nobody is admitted.
    #[tokio::test]
    async fn an_untagged_node_without_a_login_header_is_refused() -> anyhow::Result<()> {
        let api = FakeLocalApi::start(
            "untagged",
            &[("100.64.0.9", None), ("100.64.0.10", Some(&[]))],
        )?;
        let tags = allow(&api.socket)?;
        for address in ["100.64.0.9", "100.64.0.10"] {
            assert_eq!(
                refusal(&forwarded(&[address])?, &tags).await,
                format!(
                    "no {TAILSCALE_LOGIN_HEADER} header, and the node at {address} carries no tag"
                )
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unknown_address_is_refused() -> anyhow::Result<()> {
        let api = FakeLocalApi::start("unknown", &[])?;
        let tags = allow(&api.socket)?;
        assert_eq!(
            refusal(&forwarded(&["100.64.0.11"])?, &tags).await,
            "tailscaled does not name a node at 100.64.0.11 (status 404 Not Found)"
        );
        Ok(())
    }

    /// Serve writes exactly one address; anything else did not come from Serve.
    #[tokio::test]
    async fn a_missing_or_repeated_forwarded_for_is_refused() -> anyhow::Result<()> {
        let api = FakeLocalApi::start("forwarded", &[("100.64.0.7", Some(&["tag:ctx-ingest"]))])?;
        let tags = allow(&api.socket)?;
        assert_eq!(
            refusal(&HeaderMap::new(), &tags).await,
            format!("no {TAILSCALE_LOGIN_HEADER} header, and no {FORWARDED_FOR_HEADER} header")
        );
        assert_eq!(
            refusal(&forwarded(&["100.64.0.7", "100.64.0.7"])?, &tags).await,
            format!("more than one {FORWARDED_FOR_HEADER} header")
        );
        for value in ["100.64.0.7, 100.64.0.8", "", "ctx-ingest", "100.64.0.7:443"] {
            assert_eq!(
                refusal(&forwarded(&[value])?, &tags).await,
                format!("the {FORWARDED_FOR_HEADER} header is not exactly one IP address"),
                "{value:?}"
            );
        }
        assert!(api.asked().is_empty(), "{:?}", api.asked());
        Ok(())
    }

    #[tokio::test]
    async fn an_absent_socket_is_refused() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("ctx-localapi-absent-{}", std::process::id()));
        let tags = allow(&dir.join("tailscaled.sock"))?;
        let refused = refusal(&forwarded(&["100.64.0.7"])?, &tags).await;
        assert!(
            refused == "tailscaled's local API did not say who 100.64.0.7 is",
            "{refused}"
        );
        Ok(())
    }

    /// The login header names a signed-in user wherever it is present, and the local API is
    /// never asked about that request.
    #[tokio::test]
    async fn a_login_header_wins_and_asks_nobody() -> anyhow::Result<()> {
        let api = FakeLocalApi::start("login", &[("100.64.0.7", Some(&["tag:ctx-ingest"]))])?;
        let tags = allow(&api.socket)?;
        let mut headers = forwarded(&["100.64.0.7"])?;
        headers.insert(TAILSCALE_LOGIN_HEADER, "ada@example.com".parse()?);
        let caller = tailscale(&headers, Some(&tags)).await?;
        assert_eq!(
            (caller.email.as_str(), caller.via),
            ("ada@example.com", Via::Tailscale)
        );
        headers.insert(TAILSCALE_LOGIN_HEADER, "".parse()?);
        assert_eq!(
            refusal(&headers, &tags).await,
            format!("the {TAILSCALE_LOGIN_HEADER} header is empty")
        );
        assert!(api.asked().is_empty(), "{:?}", api.asked());
        Ok(())
    }

    #[test]
    fn a_tag_is_tag_and_a_name() {
        for good in ["tag:ctx-ingest", " tag:ctx-legion ", "tag:a1"] {
            assert_eq!(tag(good).ok(), Some(good.trim().to_owned()), "{good}");
        }
        for bad in [
            "ctx-ingest",
            "tag:",
            "tag:-x",
            "tag:1x",
            "tag:a b",
            "tag:a,b",
            "TAG:x",
        ] {
            assert!(tag(bad).is_err(), "{bad}");
        }
        assert_eq!(
            tags(&["tag:a".to_owned(), "tag:a".to_owned(), "tag:b".to_owned()]).ok(),
            Some(vec!["tag:a".to_owned(), "tag:b".to_owned()])
        );
        for blank in ["", "  "] {
            assert!(
                tags(&["tag:a".to_owned(), blank.to_owned()]).is_err(),
                "{blank:?}"
            );
        }
    }

    /// A context source's callers may name a tagged node by its tag; the ingress list may not,
    /// since no Google token is ever minted for a tag.
    #[test]
    fn callers_take_tags_and_the_ingress_list_does_not() -> anyhow::Result<()> {
        let callers = Allowed::callers(&["tag:ctx-ingest".to_owned(), "@example.com".to_owned()])?;
        assert!(callers.admits("tag:ctx-ingest"));
        assert!(callers.admits("ada@example.com"));
        assert!(!callers.admits("tag:ctx-legion"));
        assert!(Allowed::callers(&["tag:".to_owned()]).is_err());
        assert!(Allowed::parse(&["tag:ctx-ingest".to_owned()]).is_err());
        let ingress = Allowed::parse(&["@example.com".to_owned()])?;
        assert!(!ingress.admits("tag:ctx-ingest"));
        Ok(())
    }

    /// The server tells a member token from a machine token by its audience, so it refuses one
    /// audience for both rather than ask every machine caller for a hosted domain.
    #[test]
    fn one_audience_cannot_be_both_the_machine_and_the_member_audience() -> anyhow::Result<()> {
        let allowed = || Allowed::parse(&["@example.com".to_owned()]);
        let member = "1234567890-fixture.apps.googleusercontent.com";
        let keys = "https://keys.example.invalid/certs".to_owned();
        let Err(error) = Google::new(keys.clone(), member, Some(member), allowed()?) else {
            anyhow::bail!("the checker took one audience for machines and members");
        };
        assert!(
            error.to_string().contains("same as --audience"),
            "{error:#}"
        );
        Google::new(
            keys,
            "https://ctx.example.invalid",
            Some(member),
            allowed()?,
        )?;
        Ok(())
    }
}
