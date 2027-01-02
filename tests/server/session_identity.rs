use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{borrowed, lease_env, support, Server, AUDIENCE, PRINCIPALS};
use support::{fake_http::FakeHttp, tls_fixture};

#[path = "session_identity/real.rs"]
mod real;

const ISSUER: &str = "https://issuer.example.invalid";
const POD_AUDIENCE: &str = "https://ctx.sessions.example.invalid";
const REVIEW: &str = "/apis/authentication.k8s.io/v1/tokenreviews";
const MARKER: &str = "ctx.example.com/access";
const OWNER: &str = "session.example.com/owner";
const SEARCH: &str = "/v1/command";
const PUT: &str = "/v1/records/put";
const RELAY: &str = "relay@example.com";
const ADDRESS_A: &str = "10.0.0.1";
const ADDRESS_B: &str = "10.0.0.2";

fn relay_bearer() -> Result<String> {
    Ok(format!(
        "Bearer {}",
        support::google_token(AUDIENCE, RELAY)?
    ))
}

fn review(namespace: &str, pod: &str, uid: &str) -> Value {
    json!({"apiVersion": "authentication.k8s.io/v1", "kind": "TokenReview", "status": {
        "authenticated": true, "audiences": [POD_AUDIENCE], "user": {
            "username": format!("system:serviceaccount:{namespace}:session"),
            "uid": "account-id", "groups": ["system:serviceaccounts", "system:authenticated"],
            "extra": {"authentication.kubernetes.io/pod-name": [pod], "authentication.kubernetes.io/pod-uid": [uid]}
        }
    }})
}

fn pod_path(namespace: &str, name: &str) -> String {
    format!("/api/v1/namespaces/{namespace}/pods/{name}")
}

fn pod(namespace: &str, name: &str, uid: &str, owner: &str, address: &str) -> Value {
    json!({"apiVersion": "v1", "kind": "Pod", "metadata": {
        "namespace": namespace, "name": name, "uid": uid,
        "labels": {MARKER: "session", OWNER: owner}
    }, "spec": {"serviceAccountName": "session", "hostNetwork": false},
    "status": {"phase": "Running", "podIP": address, "podIPs": [{"ip": address}]}})
}

fn token(issuer: &str, audience: &str, expired: bool) -> Result<String> {
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    let now = chrono::Utc::now().timestamp();
    let key = EncodingKey::from_rsa_pem(support::signing_key_pkcs1()?.as_bytes())?;
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(support::KEY_ID.to_owned());
    Ok(jsonwebtoken::encode(
        &header,
        &json!({
            "iss": issuer, "aud": [audience], "sub": "system:serviceaccount:team-a:session",
            "iat": now - 600, "nbf": now - 600, "exp": if expired {now - 120} else {now + 3600},
            "kubernetes.io": {"namespace": "unverified", "pod": {"name":"ignore-me", "uid":"ignore-me"}},
        }),
        &key,
    )?)
}

fn start(
    tree: &std::path::Path,
    google: &FakeHttp,
    api: &str,
    issuer: &str,
    ca: &str,
) -> Result<Server> {
    google.json("/certs", 200, support::JWKS)?;
    let mut env = lease_env(google)?;
    env.extend(
        [
            ("CTX_SERVER_KUBE_SESSION_API", api),
            ("CTX_SERVER_KUBE_ISSUER", issuer),
            ("CTX_SERVER_KUBE_AUDIENCE", POD_AUDIENCE),
            ("CTX_SERVER_KUBE_NAMESPACES", "team-a,team-b"),
            ("CTX_SERVER_KUBE_SERVICE_ACCOUNT", "session"),
            ("CTX_SERVER_KUBE_MARKER_LABEL", MARKER),
            ("CTX_SERVER_KUBE_MARKER_VALUE", "session"),
            ("CTX_SERVER_KUBE_OWNER_LABEL", OWNER),
            ("CTX_SERVER_KUBE_OWNER_DOMAIN", "example.com"),
            ("CTX_SERVER_KUBE_CA_FILE", ca),
            ("CTX_SERVER_KUBE_RELAY_PRINCIPAL", RELAY),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    Server::start_with_env(
        tree,
        &[
            "--listen",
            "127.0.0.1:0",
            "--audience",
            AUDIENCE,
            "--allow-principal",
            PRINCIPALS,
            "--google-keys",
            &google.url("/certs"),
        ],
        &borrowed(&env),
    )
}

/// `CTX_SERVER_KUBE_API`, the switch's name before the relay check, no longer turns the mode
/// on: a Pod token is then no identity, and Kubernetes is never asked.
#[test]
fn session_identity_is_off_under_the_old_switch_name() -> Result<()> {
    let tree = support::fixture_clone("session-owners")?;
    support::fetch_window(&tree)?;
    let google = FakeHttp::start()?;
    let api = FakeHttp::start_tls(tls_fixture::config()?)?;
    google.json("/certs", 200, support::JWKS)?;
    let mut env = lease_env(&google)?;
    env.push((
        "CTX_SERVER_KUBE_API".to_owned(),
        format!("https://{}", api.address()),
    ));
    let server = Server::start_with_env(
        &tree,
        &[
            "--listen",
            "127.0.0.1:0",
            "--audience",
            AUDIENCE,
            "--allow-principal",
            PRINCIPALS,
            "--google-keys",
            &google.url("/certs"),
        ],
        &borrowed(&env),
    )?;
    let pod_token = format!("Bearer {}", token(ISSUER, POD_AUDIENCE, false)?);
    let relay = relay_bearer()?;
    let reply = server.post(
        server.ingress_address()?,
        SEARCH,
        &json!({"argv":["rules"]}),
        &[
            ("Authorization", pod_token.as_str()),
            ("X-Ctx-Relay-Authorization", relay.as_str()),
            ("X-Ctx-Session-Peer", ADDRESS_A),
        ],
    )?;
    assert_eq!(reply.status, 401, "{}", reply.body);
    assert_eq!(api.requests()?.len(), 0, "Kubernetes was asked");
    Ok(())
}

#[test]
fn session_identity_authenticates_both_namespaces_and_checks_live_pods() -> Result<()> {
    let tree = support::fixture_clone("session-owners")?;
    support::fetch_window(&tree)?;
    let bare = support::remote_of(&tree)?;
    let metadata = FakeHttp::start()?;
    let api = FakeHttp::start_tls(tls_fixture::config()?)?;
    let ca = tree.parent().context("fixture root")?.join("ca.pem");
    std::fs::write(&ca, tls_fixture::CA)?;
    let server = start(
        &tree,
        &metadata,
        &format!("https://{}", api.address()),
        ISSUER,
        ca.to_str().context("CA path")?,
    )?;
    let addr = server.ingress_address()?;
    let good_token = token(ISSUER, POD_AUDIENCE, false)?;
    let bearer = format!("Bearer {good_token}");
    let relay = relay_bearer()?;
    let authorization = ("Authorization", bearer.as_str());
    let relayed = ("X-Ctx-Relay-Authorization", relay.as_str());
    let read = json!({"argv": ["search", "cadence"]});
    let review_ok = review("team-a", "worker-a", "uid-a");
    let a_path = pod_path("team-a", "worker-a");
    let a_pod = pod("team-a", "worker-a", "uid-a", "ada", ADDRESS_A);
    api.json(REVIEW, 201, &review_ok.to_string())?;
    api.json(&a_path, 200, &a_pod.to_string())?;
    let duplicate = server.post(addr, SEARCH, &read, &[authorization, authorization])?;
    assert_eq!(duplicate.status, 401, "{}", duplicate.body);
    assert_eq!(api.hits(REVIEW)?, 0, "duplicate reached TokenReview");
    let put_a = json!({"path": "decisions/first.md", "content": support::cited_record()});
    let initial = support::git(&bare, &["rev-parse", "refs/heads/main"])?;
    let mismatch = server.post(
        addr,
        PUT,
        &put_a,
        &[
            authorization,
            relayed,
            ("X-Ctx-Session-Peer", ADDRESS_A),
            ("Ctx-Actor", "bea@example.com"),
        ],
    )?;
    assert_eq!(mismatch.status, 403, "{}", mismatch.body);
    assert_eq!(
        support::git(&bare, &["rev-parse", "refs/heads/main"])?,
        initial
    );
    assert_eq!(support::git(&tree, &["rev-parse", "HEAD"])?, initial);
    assert!(!tree.join("decisions/first.md").exists());
    assert_both_owners_write(&server, &api, &bare, &bearer)?;
    assert_reviewer_exchange(&api, &metadata, &good_token, &a_path)?;
    assert_kubernetes_refusals(&server, &api, &good_token)?;
    assert_relay_refusals(&server, &api, &good_token)?;
    assert_cross_pod_refusal(&server, &api, &bare, &good_token)?;
    assert_legacy_doors(&server, &bearer)
}

/// Each namespace's Pod writes and reads as its own owner, from its own address; a forged
/// Tailscale login on the same request changes nothing.
fn assert_both_owners_write(
    server: &Server,
    api: &FakeHttp,
    bare: &std::path::Path,
    bearer: &str,
) -> Result<()> {
    let addr = server.ingress_address()?;
    let relay = relay_bearer()?;
    let read = json!({"argv": ["search", "cadence"]});
    for (namespace, name, uid, owner, address, path) in [
        (
            "team-a",
            "worker-a",
            "uid-a",
            "ada",
            ADDRESS_A,
            "decisions/first.md",
        ),
        (
            "team-b",
            "worker-b",
            "uid-b",
            "bea",
            ADDRESS_B,
            "decisions/second.md",
        ),
    ] {
        api.json(REVIEW, 201, &review(namespace, name, uid).to_string())?;
        api.json(
            &pod_path(namespace, name),
            200,
            &pod(namespace, name, uid, owner, address).to_string(),
        )?;
        let headers = [
            ("Authorization", bearer),
            ("X-Ctx-Relay-Authorization", relay.as_str()),
            ("X-Ctx-Session-Peer", address),
            ("Tailscale-User-Login", "forged@example.com"),
        ];
        let reply = server.post(
            addr,
            PUT,
            &json!({"path": path, "content": support::cited_record()}),
            &headers,
        )?;
        assert_eq!(reply.status, 200, "{}", reply.body);
        let searched = server.post(addr, SEARCH, &read, &headers)?;
        assert_eq!(searched.status, 200, "{}", searched.body);
        assert!(
            searched.text("stdout")?.contains("Keep the echo cadence"),
            "{}",
            searched.body
        );
        assert_eq!(
            support::git(bare, &["log", "-1", "--format=%an <%ae>", "--", path])?,
            format!("{owner} <{owner}@example.com>")
        );
    }
    Ok(())
}

fn assert_reviewer_exchange(
    api: &FakeHttp,
    metadata: &FakeHttp,
    good_token: &str,
    a_path: &str,
) -> Result<()> {
    let requests = api.requests()?;
    let b_path = pod_path("team-b", "worker-b");
    assert_eq!(
        requests.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        [REVIEW, a_path, REVIEW, a_path, REVIEW, a_path, REVIEW, &b_path, REVIEW, &b_path],
    );
    for request in &requests {
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer ya29.server")
        );
        if request.path == REVIEW {
            assert_eq!(request.method, "POST");
            assert_eq!(
                serde_json::from_str::<Value>(&request.body)?,
                json!({"apiVersion":"authentication.k8s.io/v1","kind":"TokenReview",
                    "spec":{"token":good_token,"audiences":[POD_AUDIENCE]}}),
            );
        } else {
            assert_eq!(request.method, "GET");
        }
    }
    let request = metadata
        .requests()?
        .into_iter()
        .find(|r| r.target.contains("scopes="))
        .context("reviewer metadata token scopes")?;
    assert!(request.target.contains("cloud-platform") && request.target.contains("userinfo.email"));
    assert_eq!(
        request.headers.get("metadata-flavor").map(String::as_str),
        Some("Google")
    );
    Ok(())
}

type Deny<'a> = dyn Fn(&str, &str, Option<&Value>, Option<(u16, &Value)>) -> Result<()> + 'a;

fn assert_kubernetes_refusals(server: &Server, api: &FakeHttp, good_token: &str) -> Result<()> {
    let addr = server.ingress_address()?;
    let read = json!({"argv":["rules"]});
    let review_ok = review("team-a", "worker-a", "uid-a");
    let a_path = pod_path("team-a", "worker-a");
    let a_pod = pod("team-a", "worker-a", "uid-a", "ada", ADDRESS_A);
    let relay = relay_bearer()?;
    let deny = |label: &str,
                bad: &str,
                review_reply: Option<&Value>,
                pod_reply: Option<(u16, &Value)>|
     -> Result<()> {
        api.json(REVIEW, 201, &review_reply.unwrap_or(&review_ok).to_string())?;
        let (status, pod) = pod_reply.unwrap_or((200, &a_pod));
        api.json(&a_path, status, &pod.to_string())?;
        let before = (api.hits(REVIEW)?, api.hits(&a_path)?, api.requests()?.len());
        let reply = server.post(
            addr,
            SEARCH,
            &read,
            &[
                ("Authorization", &format!("Bearer {bad}")),
                ("X-Ctx-Relay-Authorization", &relay),
                ("X-Ctx-Session-Peer", ADDRESS_A),
                ("Tailscale-User-Login", "forged@example.com"),
            ],
        )?;
        assert_eq!(reply.status, 401, "{label}: {}", reply.body);
        if review_reply.is_some() || pod_reply.is_some() {
            assert_eq!(
                reply.text("error")?,
                "Kubernetes session authentication failed",
                "{label}: caller received verifier details"
            );
        }
        assert!(
            !reply.body.to_string().contains(bad),
            "{label}: token echoed in refusal"
        );
        let reviews = usize::from(review_reply.is_some() || pod_reply.is_some());
        let pods = usize::from(pod_reply.is_some());
        assert_eq!(api.hits(REVIEW)? - before.0, reviews, "{label}");
        assert_eq!(api.hits(&a_path)? - before.1, pods, "{label}");
        assert_eq!(
            api.requests()?.len() - before.2,
            reviews + pods,
            "{label}: unexpected request"
        );
        assert!(
            !reply.text("error")?.contains("identity token"),
            "{label}: Kubernetes failure fell back to Google: {}",
            reply.body
        );
        Ok(())
    };
    assert_review_refusals(&deny, good_token, &review_ok)?;
    assert_pod_refusals(&deny, good_token, &a_pod)
}

fn assert_review_refusals(deny: &Deny<'_>, good_token: &str, review: &Value) -> Result<()> {
    deny(
        "expired",
        &token(ISSUER, POD_AUDIENCE, true)?,
        Some(&json!({"status":{"authenticated":false,"error":"token has expired"}})),
        None,
    )?;
    deny(
        "wrong issuer",
        &token("https://other.example.invalid", POD_AUDIENCE, false)?,
        None,
        None,
    )?;
    deny(
        "wrong audience",
        &token(ISSUER, "some-other-service", false)?,
        Some(&json!({"status":{"authenticated":false}})),
        None,
    )?;
    for (label, pointer, value) in [
        ("no explicit audience", "/status/audiences", json!([])),
        (
            "wrong returned audience",
            "/status/audiences",
            json!(["another-service"]),
        ),
        (
            "wrong namespace",
            "/status/user/username",
            json!("system:serviceaccount:another-team:session"),
        ),
        (
            "wrong subject",
            "/status/user/username",
            json!("system:serviceaccount:team-a:another-account"),
        ),
        ("unbound", "/status/user/extra", json!({})),
        (
            "ambiguous pod name",
            "/status/user/extra/authentication.kubernetes.io~1pod-name",
            json!(["worker-a", "worker-b"]),
        ),
        (
            "ambiguous pod UID",
            "/status/user/extra/authentication.kubernetes.io~1pod-uid",
            json!(["uid-a", "uid-b"]),
        ),
        (
            "pod name path traversal",
            "/status/user/extra/authentication.kubernetes.io~1pod-name",
            json!(["../worker-a"]),
        ),
    ] {
        let altered = change_fields(review, [(pointer, value)])?;
        deny(label, good_token, Some(&altered), None)?;
    }
    Ok(())
}

fn assert_pod_refusals(deny: &Deny<'_>, token: &str, pod: &Value) -> Result<()> {
    deny(
        "deleted before lookup",
        token,
        None,
        Some((404, &json!({"kind":"Status","reason":"NotFound"}))),
    )?;
    for (label, pointer, value) in [
        ("replaced before lookup", "/metadata/uid", json!("new-uid")),
        (
            "not marked",
            "/metadata/labels/ctx.example.com~1access",
            json!("ordinary"),
        ),
        (
            "bad owner",
            "/metadata/labels/session.example.com~1owner",
            json!("ada@other.example"),
        ),
        (
            "wrong live pod service account",
            "/spec/serviceAccountName",
            json!("default"),
        ),
        ("pod has completed", "/status/phase", json!("Succeeded")),
        ("on its node's network", "/spec/hostNetwork", json!(true)),
    ] {
        let altered = change_fields(pod, [(pointer, value)])?;
        deny(label, token, None, Some((200, &altered)))?;
    }
    let mut terminating = pod.clone();
    let metadata = terminating
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .context("fixture pod metadata")?;
    let _ = metadata.insert(
        "deletionTimestamp".to_owned(),
        json!("2020-01-01T00:00:00Z"),
    );
    deny("terminating", token, None, Some((200, &terminating)))?;
    let moved = change_fields(
        pod,
        [
            ("/status/podIP", json!("10.0.0.9")),
            ("/status/podIPs", json!([{"ip": "10.0.0.9"}])),
        ],
    )?;
    deny(
        "restarted at another address",
        token,
        None,
        Some((200, &moved)),
    )?;
    let unaddressed = change_fields(
        pod,
        [("/status/podIP", json!("")), ("/status/podIPs", json!([]))],
    )?;
    deny("reports no address", token, None, Some((200, &unaddressed)))
}

/// A relay identity token with some claims changed, signed with the fixture key as Google's
/// would be. With no change it is a valid relay token, the control for each change.
fn relay_bearer_with<const N: usize>(fields: [(&str, Value); N]) -> Result<String> {
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "iss": support::GOOGLE_ISSUER, "aud": AUDIENCE, "sub": "100000000000000000002",
        "email": RELAY, "email_verified": true, "iat": now, "exp": now + 3600,
    });
    let key = EncodingKey::from_rsa_pem(support::signing_key_pkcs1()?.as_bytes())?;
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(support::KEY_ID.to_owned());
    let token = jsonwebtoken::encode(&header, &change_fields(&claims, fields)?, &key)?;
    Ok(format!("Bearer {token}"))
}

type Headers = Vec<(&'static str, String)>;

/// Requests that carry a valid Pod token for Pod A but no valid relay proof or address.
fn relay_refusal_cases(good_token: &str) -> Result<Vec<(&'static str, Headers)>> {
    let auth = ("Authorization", format!("Bearer {good_token}"));
    let peer = ("X-Ctx-Session-Peer", ADDRESS_A.to_owned());
    let relay = relay_bearer()?;
    let proof = |value: String| ("X-Ctx-Relay-Authorization", value);
    let now = chrono::Utc::now().timestamp();
    let unsigned = format!(
        "{}.SIGNATURE_REMOVED_BY_GOOGLE",
        relay
            .rsplit_once('.')
            .context("the relay fixture is a JWT")?
            .0
    );
    let with_proof = |value: String| vec![auth.clone(), proof(value), peer.clone()];
    Ok(vec![
        ("no relay identity token", vec![auth.clone(), peer.clone()]),
        (
            "two relay identity tokens",
            vec![
                auth.clone(),
                proof(relay.clone()),
                proof(relay.clone()),
                peer.clone(),
            ],
        ),
        (
            "the address from a caller that is not the relay",
            with_proof(format!(
                "Bearer {}",
                support::google_token(AUDIENCE, "allowed@example.com")?
            )),
        ),
        (
            "a relay token for another audience",
            with_proof(format!(
                "Bearer {}",
                support::google_token("https://another.example.invalid", RELAY)?
            )),
        ),
        ("a relay token without its signature", with_proof(unsigned)),
        (
            "an expired relay token",
            with_proof(relay_bearer_with([
                ("/iat", json!(now - 7200)),
                ("/exp", json!(now - 600)),
            ])?),
        ),
        (
            "a relay token whose email Google did not verify",
            with_proof(relay_bearer_with([("/email_verified", json!(false))])?),
        ),
        ("no address", vec![auth.clone(), proof(relay.clone())]),
        (
            "two addresses",
            vec![
                auth.clone(),
                proof(relay.clone()),
                peer.clone(),
                ("X-Ctx-Session-Peer", ADDRESS_B.to_owned()),
            ],
        ),
        (
            "an address that is no address",
            vec![
                auth,
                proof(relay),
                ("X-Ctx-Session-Peer", "worker-a".to_owned()),
            ],
        ),
    ])
}

/// The relay's proof and the address it names are checked before Kubernetes is asked.
fn assert_relay_refusals(server: &Server, api: &FakeHttp, good_token: &str) -> Result<()> {
    let addr = server.ingress_address()?;
    let read = json!({"argv":["rules"]});
    api.json(
        REVIEW,
        201,
        &review("team-a", "worker-a", "uid-a").to_string(),
    )?;
    api.json(
        &pod_path("team-a", "worker-a"),
        200,
        &pod("team-a", "worker-a", "uid-a", "ada", ADDRESS_A).to_string(),
    )?;
    for (label, owned) in relay_refusal_cases(good_token)? {
        let headers: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let before = api.requests()?.len();
        let reply = server.post(addr, SEARCH, &read, &headers)?;
        assert_eq!(reply.status, 401, "{label}: {}", reply.body);
        assert_eq!(
            reply.text("error")?,
            "Kubernetes session authentication failed",
            "{label}"
        );
        assert_eq!(
            api.requests()?.len(),
            before,
            "{label}: Kubernetes was asked before the relay was checked"
        );
    }
    // The control for the changed relay tokens: the same helper with no change is accepted.
    let control = relay_bearer_with([])?;
    let reply = server.post(
        addr,
        SEARCH,
        &read,
        &[
            ("Authorization", &format!("Bearer {good_token}")),
            ("X-Ctx-Relay-Authorization", &control),
            ("X-Ctx-Session-Peer", ADDRESS_A),
        ],
    )?;
    assert_eq!(reply.status, 200, "unchanged relay token: {}", reply.body);
    Ok(())
}

/// Pod A's address with Pod B's token: Kubernetes confirms the token is B's, and B lives at
/// another address, so nothing is written as B's owner.
fn assert_cross_pod_refusal(
    server: &Server,
    api: &FakeHttp,
    bare: &std::path::Path,
    good_token: &str,
) -> Result<()> {
    let addr = server.ingress_address()?;
    let bearer = format!("Bearer {good_token}");
    let relay = relay_bearer()?;
    let read = json!({"argv":["rules"]});
    let authorization = ("Authorization", bearer.as_str());
    api.json(
        REVIEW,
        201,
        &review("team-b", "worker-b", "uid-b").to_string(),
    )?;
    api.json(
        &pod_path("team-b", "worker-b"),
        200,
        &pod("team-b", "worker-b", "uid-b", "bea", ADDRESS_B).to_string(),
    )?;
    let head = support::git(bare, &["rev-parse", "refs/heads/main"])?;
    let stolen = server.post(
        addr,
        PUT,
        &json!({"path": "decisions/stolen.md", "content": support::cited_record()}),
        &[
            authorization,
            ("X-Ctx-Relay-Authorization", relay.as_str()),
            ("X-Ctx-Session-Peer", ADDRESS_A),
        ],
    )?;
    assert_eq!(stolen.status, 401, "{}", stolen.body);
    assert_eq!(support::git(bare, &["rev-parse", "refs/heads/main"])?, head);
    // The control: the same token from B's own address is B's.
    let own = server.post(
        addr,
        SEARCH,
        &read,
        &[
            authorization,
            ("X-Ctx-Relay-Authorization", relay.as_str()),
            ("X-Ctx-Session-Peer", ADDRESS_B),
        ],
    )?;
    assert_eq!(own.status, 200, "{}", own.body);
    Ok(())
}

fn change_fields<const N: usize>(value: &Value, fields: [(&str, Value); N]) -> Result<Value> {
    let mut altered = value.clone();
    for (pointer, value) in fields {
        *altered
            .pointer_mut(pointer)
            .with_context(|| format!("missing control field {pointer}"))? = value;
    }
    Ok(altered)
}

fn assert_legacy_doors(server: &Server, pod_bearer: &str) -> Result<()> {
    let addr = server.ingress_address()?;
    let read = json!({"argv":["rules"]});
    for (email, status) in [
        ("allowed@example.com", 200),
        ("not-allowed@example.net", 401),
    ] {
        let google = support::google_token(AUDIENCE, email)?;
        let reply = server.post(
            addr,
            SEARCH,
            &read,
            &[
                ("Authorization", &format!("Bearer {google}")),
                ("X-Ctx-Protocol", "4"),
                ("X-Ctx-Session-Peer", "10.9.9.9"),
            ],
        )?;
        assert_eq!(reply.status, status, "{}", reply.body);
    }
    assert_eq!(server.command(&["rules"])?.status, 200);
    let pod = server.post(
        server.tailnet_address()?,
        SEARCH,
        &read,
        &[("Authorization", pod_bearer)],
    )?;
    assert_eq!(pod.status, 401, "{}", pod.body);
    Ok(())
}
