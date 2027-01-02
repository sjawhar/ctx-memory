//! The ingress listener's opt-in Kubernetes service-account bearer authentication.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use reqwest::{redirect, Client, RequestBuilder, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::identity::{Caller, Via, GOOGLE_ISSUERS};
use crate::credentials::{self, Secret};

const REVIEW_PATH: &str = "apis/authentication.k8s.io/v1/tokenreviews";
const POD_NAME: &str = "authentication.kubernetes.io/pod-name";
const POD_UID: &str = "authentication.kubernetes.io/pod-uid";
const REVIEWER_SCOPES: &str =
    "https://www.googleapis.com/auth/cloud-platform,https://www.googleapis.com/auth/userinfo.email";

/// Operator settings for the Kubernetes API, the token it reviews, and the trusted Pod labels.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// HTTPS origin of the Kubernetes API. Enables Kubernetes session authentication on --listen.
    /// Its variable is not `CTX_SERVER_KUBE_API`, the name ctx used before the relay check, so a
    /// deployment that sets it cannot turn this mode on in an older ctx that lacks the check.
    #[arg(long = "kube-api", env = "CTX_SERVER_KUBE_SESSION_API", requires = "listen", requires_all = [
        "issuer", "kube_audience", "namespaces", "service_account", "marker_label", "marker_value",
        "owner_label", "owner_domain", "relay_principal"
    ])]
    api: Option<Url>,
    /// Exact issuer of the projected Kubernetes token; used only to select the verifier.
    #[arg(long = "kube-issuer", env = "CTX_SERVER_KUBE_ISSUER", requires = "api")]
    issuer: Option<String>,
    /// Audience the Kubernetes API must confirm in `TokenReview`.
    #[arg(
        id = "kube_audience",
        long = "kube-audience",
        env = "CTX_SERVER_KUBE_AUDIENCE",
        requires = "api"
    )]
    audience: Option<String>,
    /// Namespaces allowed to use this mode. Repeat the flag or separate names with commas.
    #[arg(
        long = "kube-namespaces",
        env = "CTX_SERVER_KUBE_NAMESPACES",
        value_delimiter = ',',
        requires = "api"
    )]
    namespaces: Vec<String>,
    /// Exact service-account name in each of the allowed namespaces.
    #[arg(
        long = "kube-service-account",
        env = "CTX_SERVER_KUBE_SERVICE_ACCOUNT",
        requires = "api"
    )]
    service_account: Option<String>,
    /// Name of the protected Pod label that identifies a session.
    #[arg(
        long = "kube-marker-label",
        env = "CTX_SERVER_KUBE_MARKER_LABEL",
        requires = "api"
    )]
    marker_label: Option<String>,
    /// Required value of the protected session label.
    #[arg(
        long = "kube-marker-value",
        env = "CTX_SERVER_KUBE_MARKER_VALUE",
        requires = "api"
    )]
    marker_value: Option<String>,
    /// Name of the protected Pod label that supplies the email's local part.
    #[arg(
        long = "kube-owner-label",
        env = "CTX_SERVER_KUBE_OWNER_LABEL",
        requires = "api"
    )]
    owner_label: Option<String>,
    /// Domain appended to the owner label to form the caller's email.
    #[arg(
        long = "kube-owner-domain",
        env = "CTX_SERVER_KUBE_OWNER_DOMAIN",
        requires = "api"
    )]
    owner_domain: Option<String>,
    /// PEM certificate bundle for a private Kubernetes API certificate authority.
    #[arg(
        long = "kube-ca-file",
        env = "CTX_SERVER_KUBE_CA_FILE",
        requires = "api"
    )]
    ca_file: Option<PathBuf>,
    /// Email of the Google account the session relay runs as. A session token counts only in a
    /// request that carries this account's identity token and the sending Pod's address beside
    /// it, and only when that address is the address of the Pod the token is bound to.
    #[arg(
        long = "kube-relay-principal",
        env = "CTX_SERVER_KUBE_RELAY_PRINCIPAL",
        requires = "api"
    )]
    relay_principal: Option<String>,
}

impl Args {
    pub(super) fn verifier(&self) -> Result<Option<Verifier>> {
        let Some(api) = &self.api else {
            return Ok(None);
        };
        ensure!(
            credentials::is_https_origin(api),
            "--kube-api must be an HTTPS origin"
        );
        let issuer = required(self.issuer.as_deref(), "--kube-issuer")?;
        ensure!(
            !GOOGLE_ISSUERS.contains(&issuer),
            "--kube-issuer must be distinct from Google's issuers"
        );
        let audience = required(self.audience.as_deref(), "--kube-audience")?;
        let account = required(self.service_account.as_deref(), "--kube-service-account")?;
        ensure!(
            kubernetes_name(account),
            "--kube-service-account must be a Kubernetes name"
        );
        ensure!(
            !self.namespaces.is_empty() && self.namespaces.iter().all(|name| dns_label(name)),
            "--kube-namespaces must contain Kubernetes namespace names"
        );
        let subjects = self
            .namespaces
            .iter()
            .map(|namespace| {
                (
                    format!("system:serviceaccount:{namespace}:{account}"),
                    namespace.clone(),
                )
            })
            .collect();
        let marker_label = required(self.marker_label.as_deref(), "--kube-marker-label")?;
        let owner_label = required(self.owner_label.as_deref(), "--kube-owner-label")?;
        ensure!(
            marker_label != owner_label,
            "the Kubernetes marker and owner labels must differ"
        );
        let marker_value = required(self.marker_value.as_deref(), "--kube-marker-value")?;
        let domain = required(self.owner_domain.as_deref(), "--kube-owner-domain")?;
        ensure!(
            domain.len() <= 253 && domain.contains('.') && domain.split('.').all(dns_label),
            "--kube-owner-domain must be a DNS domain"
        );
        let relay_principal = required(self.relay_principal.as_deref(), "--kube-relay-principal")?;
        ensure!(
            relay_principal
                .split_once('@')
                .is_some_and(|(local, host)| !local.is_empty() && host.contains('.')),
            "--kube-relay-principal must be the relay account's email"
        );
        let mut client = direct().https_only(true);
        if let Some(path) = &self.ca_file {
            client = client.tls_certs_only(credentials::ca_bundle(path)?);
        }
        let metadata_endpoint = format!(
            "{}/computeMetadata/v1/instance/service-accounts/default/token",
            credentials::metadata_base()
        );
        Ok(Some(Verifier {
            api: api.clone(),
            review_endpoint: api.join(REVIEW_PATH)?,
            issuer: issuer.to_owned(),
            audience: audience.to_owned(),
            subjects,
            account: account.to_owned(),
            marker_label: marker_label.to_owned(),
            marker_value: marker_value.to_owned(),
            owner_label: owner_label.to_owned(),
            domain: domain.to_owned(),
            api_client: client
                .build()
                .context("building the Kubernetes API client")?,
            metadata_client: direct()
                .build()
                .context("building the reviewer metadata client")?,
            metadata_endpoint,
            relay_principal: relay_principal.to_owned(),
        }))
    }
}

fn required<'a>(value: Option<&'a str>, flag: &str) -> Result<&'a str> {
    value
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_whitespace))
        .ok_or_else(|| anyhow!("{flag} needs a nonempty value without whitespace"))
}

fn direct() -> reqwest::ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(5))
}

/// Connects only to the configured API; the claims of a token cannot change its destination.
pub(super) struct Verifier {
    api: Url,
    review_endpoint: Url,
    issuer: String,
    audience: String,
    subjects: HashMap<String, String>,
    account: String,
    marker_label: String,
    marker_value: String,
    owner_label: String,
    domain: String,
    api_client: Client,
    metadata_client: Client,
    metadata_endpoint: String,
    relay_principal: String,
}

impl Verifier {
    /// An issuer hint only chooses which verifier to call. No identity comes from this JWT decode.
    pub(super) fn selects(&self, token: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Hint {
            iss: String,
        }
        let token = jsonwebtoken::dangerous::insecure_decode::<Hint>(token)
            .map_err(|_| anyhow!("the bearer token has no readable issuer"))?;
        let issuer = token.claims.iss.as_str();
        if issuer == self.issuer {
            Ok(true)
        } else if GOOGLE_ISSUERS.contains(&issuer) {
            Ok(false)
        } else {
            bail!("the bearer token's issuer is not accepted")
        }
    }

    /// The email of the account the session relay runs as.
    pub(super) fn relay_principal(&self) -> &str {
        &self.relay_principal
    }

    /// The person a session token names, when `peer`, the address the relay saw the request
    /// come from, is an address of the Pod the token is bound to.
    pub(super) async fn caller(&self, token: &str, peer: IpAddr) -> Result<Caller> {
        let reviewer = self.reviewer_token().await?;
        let review: Review = receive(
            self.api_client
                .post(self.review_endpoint.clone())
                .bearer_auth(reviewer.expose())
                .json(&ReviewRequest::new(token, &self.audience)),
            "Kubernetes TokenReview",
        )
        .await?;
        let review = review.status;
        ensure!(
            review.authenticated
                && review.error.is_empty()
                && review.audiences == [self.audience.as_str()],
            "Kubernetes did not authenticate the session token for this audience"
        );
        let user = review
            .user
            .ok_or_else(|| anyhow!("Kubernetes did not name a user"))?;
        let namespace = self
            .subjects
            .get(&user.username)
            .ok_or_else(|| anyhow!("the Kubernetes session service account is not allowed"))?;
        let name = single_extra(&user.extra, POD_NAME)
            .filter(|name| kubernetes_name(name))
            .ok_or_else(|| anyhow!("Kubernetes did not authenticate one valid pod name"))?;
        let uid = single_extra(&user.extra, POD_UID)
            .ok_or_else(|| anyhow!("Kubernetes did not authenticate one pod UID"))?;

        let path = format!("api/v1/namespaces/{namespace}/pods/{name}");
        let pod: Pod = receive(
            self.api_client
                .get(self.api.join(&path)?)
                .bearer_auth(reviewer.expose()),
            "Kubernetes Pod lookup",
        )
        .await?;
        let addresses: Vec<IpAddr> = pod
            .status
            .pod_ips
            .iter()
            .map(|address| address.ip.as_str())
            .chain(std::iter::once(pod.status.pod_ip.as_str()))
            .filter_map(|address| address.parse::<IpAddr>().ok())
            .map(|address| address.to_canonical())
            .collect();
        let metadata = pod.metadata;
        ensure!(
            metadata.namespace == *namespace
                && metadata.name == name
                && metadata.uid == uid
                && metadata.deletion_timestamp.is_none()
                && pod.spec.service_account_name == self.account
                && !matches!(pod.status.phase.as_str(), "Succeeded" | "Failed"),
            "Kubernetes did not return the same live session pod"
        );
        ensure!(
            metadata.labels.get(&self.marker_label) == Some(&self.marker_value),
            "the pod does not carry the protected session marker"
        );
        let owner = metadata
            .labels
            .get(&self.owner_label)
            .filter(|owner| owner_name(owner))
            .ok_or_else(|| anyhow!("the session pod does not name a valid owner"))?;
        // A Pod on its node's network reports the node's address, which every other such Pod on
        // that node shares, so the address would not tell one of those Pods from another.
        ensure!(
            !pod.spec.host_network,
            "the session pod uses its node's network"
        );
        ensure!(
            addresses.contains(&peer),
            "the session token did not come from its pod's address"
        );
        Ok(Caller {
            name: owner.clone(),
            email: format!("{owner}@{}", self.domain),
            via: Via::KubernetesSession,
        })
    }

    async fn reviewer_token(&self) -> Result<Secret> {
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
        }
        let token: Token = receive(
            self.metadata_client
                .get(&self.metadata_endpoint)
                .header("Metadata-Flavor", "Google")
                .query(&[("scopes", REVIEWER_SCOPES)]),
            "Kubernetes reviewer metadata token",
        )
        .await?;
        ensure!(
            !token.access_token.is_empty(),
            "the metadata server did not supply a reviewer token"
        );
        Ok(Secret::new(token.access_token))
    }
}

/// A `TokenReview` response can echo the submitted token. Never include its body or a JSON error
/// containing a fragment of it in a refusal. A 3xx is not a successful API response.
async fn receive<T: DeserializeOwned>(request: RequestBuilder, what: &str) -> Result<T> {
    let response = request
        .send()
        .await
        .with_context(|| format!("requesting {what}"))?;
    let status = response.status();
    ensure!(status.is_success(), "{what} answered {status}");
    response
        .json()
        .await
        .map_err(|_| anyhow!("{what} returned invalid JSON or fields"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReviewRequest<'a> {
    api_version: &'static str,
    kind: &'static str,
    spec: ReviewSpec<'a>,
}

impl<'a> ReviewRequest<'a> {
    const fn new(token: &'a str, audience: &'a str) -> Self {
        Self {
            api_version: "authentication.k8s.io/v1",
            kind: "TokenReview",
            spec: ReviewSpec {
                token,
                audiences: [audience],
            },
        }
    }
}

#[derive(Serialize)]
struct ReviewSpec<'a> {
    token: &'a str,
    audiences: [&'a str; 1],
}

#[derive(Deserialize)]
struct Review {
    status: ReviewStatus,
}

#[derive(Deserialize)]
struct ReviewStatus {
    #[serde(default)]
    authenticated: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    audiences: Vec<String>,
    user: Option<ReviewedUser>,
}

#[derive(Deserialize)]
struct ReviewedUser {
    username: String,
    #[serde(default)]
    extra: HashMap<String, Vec<String>>,
}

#[derive(Deserialize)]
struct Pod {
    metadata: PodMetadata,
    spec: PodSpec,
    #[serde(default)]
    status: PodStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PodMetadata {
    namespace: String,
    name: String,
    uid: String,
    deletion_timestamp: Option<String>,
    #[serde(default)]
    labels: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PodSpec {
    service_account_name: String,
    #[serde(default)]
    host_network: bool,
}

#[derive(Default, Deserialize)]
struct PodStatus {
    #[serde(default)]
    phase: String,
    #[serde(default, rename = "podIP")]
    pod_ip: String,
    #[serde(default, rename = "podIPs")]
    pod_ips: Vec<PodAddress>,
}

#[derive(Deserialize)]
struct PodAddress {
    ip: String,
}

fn single_extra<'a>(extra: &'a HashMap<String, Vec<String>>, key: &str) -> Option<&'a str> {
    let [value] = extra.get(key)?.as_slice() else {
        return None;
    };
    (!value.is_empty()).then_some(value.as_str())
}

fn kubernetes_name(name: &str) -> bool {
    name.len() <= 253 && name.split('.').all(name_part)
}

fn dns_label(label: &str) -> bool {
    label.len() <= 63 && name_part(label)
}

fn name_part(label: &str) -> bool {
    alphanumeric_ends(label) && label.bytes().all(|c| lower_alphanumeric(c) || c == b'-')
}

fn owner_name(name: &str) -> bool {
    name.len() <= 63
        && alphanumeric_ends(name)
        && !name.contains("..")
        && name
            .bytes()
            .all(|c| lower_alphanumeric(c) || matches!(c, b'.' | b'_' | b'-'))
}

fn alphanumeric_ends(text: &str) -> bool {
    text.bytes().next().is_some_and(lower_alphanumeric)
        && text.bytes().next_back().is_some_and(lower_alphanumeric)
}

const fn lower_alphanumeric(c: u8) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}
