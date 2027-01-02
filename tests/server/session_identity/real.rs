//! Exercise the running ctx server against a disposable local Kubernetes API.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{ensure, Context as _, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use jsonwebtoken::{dangerous::insecure_decode, encode, EncodingKey};
use serde_json::{json, Value};

use super::{
    change_fields, relay_bearer, start, support, FakeHttp, ADDRESS_A, ADDRESS_B, MARKER, OWNER,
    POD_AUDIENCE, PUT, SEARCH,
};

fn kubectl(args: &[&str], input: Option<&Value>) -> Result<String> {
    let kubeconfig = std::env::var_os("CTX_TEST_KUBE_CONFIG").context("test kubeconfig file")?;
    let mut cmd = Command::new("kubectl");
    cmd.arg("--kubeconfig")
        .arg(kubeconfig)
        .arg("--request-timeout=10s")
        .args(args);
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    if let Some(value) = input {
        child
            .stdin
            .take()
            .context("kubectl stdin")?
            .write_all(value.to_string().as_bytes())?;
    }
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "kubectl {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn local_api(ca: &Path) -> Result<String> {
    let setting = |pointer: &str| {
        kubectl(
            &[
                "config",
                "view",
                "--minify",
                "--raw",
                "--flatten",
                "-o",
                &format!("jsonpath={{{pointer}}}"),
            ],
            None,
        )
    };
    let api = setting(".clusters[0].cluster.server")?;
    ensure!(
        reqwest::Url::parse(&api)?.host_str() == Some("127.0.0.1"),
        "use a disposable loopback cluster"
    );
    assert_eq!(kubectl(&["get", "--raw=/readyz"], None)?, "ok");
    std::fs::write(
        ca,
        STANDARD.decode(setting(".clusters[0].cluster.certificate-authority-data")?)?,
    )?;
    Ok(api)
}

fn provision() -> Result<String> {
    let create = |value: Value| kubectl(&["create", "-f", "-"], Some(&value));
    let role = "ctx-fixture-tokenreview";
    let reviewer = "fixture-reviewer";
    let subject = json!({"kind":"ServiceAccount","namespace":"team-a","name":reviewer});
    create(
        json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole","metadata":{"name":role},
        "rules":[{"apiGroups":["authentication.k8s.io"],"resources":["tokenreviews"],"verbs":["create"]}]}),
    )?;
    for (namespace, owner, address) in [("team-a", "ada", ADDRESS_A), ("team-b", "bea", ADDRESS_B)]
    {
        create(json!({"apiVersion":"v1","kind":"Namespace","metadata":{"name":namespace}}))?;
        create(
            json!({"apiVersion":"v1","kind":"ServiceAccount","metadata":{"namespace":namespace,"name":"session"}}),
        )?;
        create(
            json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"Role","metadata":{"namespace":namespace,"name":role},
            "rules":[{"apiGroups":[""],"resources":["pods"],"verbs":["get"]}]}),
        )?;
        create(
            json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding","metadata":{"namespace":namespace,"name":role},
            "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"Role","name":role},"subjects":[subject]}),
        )?;
        create(
            json!({"apiVersion":"v1","kind":"Pod","metadata":{"namespace":namespace,"name":"worker",
            "labels":{MARKER:"session",OWNER:owner}},"spec":{"serviceAccountName":"session",
            "containers":[{"name":"idle","image":"registry.k8s.io/pause:3.10"}]}}),
        )?;
        // A disposable API server schedules no Pod, so nothing else gives the Pod an address.
        let status = json!({"status": {"podIP": address, "podIPs": [{"ip": address}]}});
        kubectl(
            &[
                "-n",
                namespace,
                "patch",
                "pod",
                "worker",
                "--subresource=status",
                "--type=merge",
                "-p",
                &status.to_string(),
            ],
            None,
        )?;
    }
    create(
        json!({"apiVersion":"v1","kind":"ServiceAccount","metadata":{"namespace":"team-a","name":reviewer}}),
    )?;
    create(
        json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRoleBinding","metadata":{"name":role},
        "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":role},"subjects":[subject]}),
    )?;
    kubectl(&["-n", "team-a", "create", "token", reviewer], None)
}

fn pod_token(namespace: &str, audience: &str) -> Result<String> {
    kubectl(
        &[
            "-n",
            namespace,
            "create",
            "token",
            "session",
            "--audience",
            audience,
            "--bound-object-kind",
            "Pod",
            "--bound-object-name",
            "worker",
        ],
        None,
    )
}

struct Controls {
    issuer: String,
    signed_control: String,
    rejected: [(&'static str, String); 6],
}

fn controls(valid: &str) -> Result<Controls> {
    let jwt = insecure_decode::<Value>(valid).map_err(|_| anyhow::anyhow!("bad fixture token"))?;
    let issuer = jwt
        .claims
        .get("iss")
        .and_then(Value::as_str)
        .context("fixture issuer")?;
    // The signing key belongs to this disposable cluster, not to a shared or deployed cluster.
    let signing = std::env::var_os("CTX_TEST_KUBE_SIGNING_KEY")
        .context("disposable cluster signing key path")?;
    let key = EncodingKey::from_rsa_pem(&std::fs::read(signing)?)?;
    let unrelated_key = EncodingKey::from_rsa_pem(support::signing_key_pkcs1()?.as_bytes())?;
    let sign = |claims| encode(&jwt.header, &claims, &key);
    let now = chrono::Utc::now().timestamp();
    Ok(Controls {
        issuer: issuer.to_owned(),
        signed_control: sign(jwt.claims.clone())?,
        rejected: [
            (
                "expired",
                sign(change_fields(
                    &jwt.claims,
                    [
                        ("/iat", json!(now - 600)),
                        ("/nbf", json!(now - 600)),
                        ("/exp", json!(now - 120)),
                    ],
                )?)?,
            ),
            (
                "wrong issuer",
                sign(change_fields(
                    &jwt.claims,
                    [("/iss", json!("https://wrong-issuer.example.invalid"))],
                )?)?,
            ),
            (
                "wrong UID",
                sign(change_fields(
                    &jwt.claims,
                    [("/kubernetes.io/pod/uid", json!("not-the-pod-uid"))],
                )?)?,
            ),
            (
                "wrong signature",
                encode(&jwt.header, &jwt.claims, &unrelated_key)?,
            ),
            ("wrong audience", pod_token("team-a", "another-service")?),
            (
                "unbound",
                kubectl(
                    &[
                        "-n",
                        "team-a",
                        "create",
                        "token",
                        "session",
                        "--audience",
                        POD_AUDIENCE,
                    ],
                    None,
                )?,
            ),
        ],
    })
}

/// The server under test, asking the disposable cluster as the reviewer `provision` made.
fn start_reviewed(
    tree: &Path,
    api: &str,
    issuer: &str,
    ca: &Path,
    reviewer_token: &str,
) -> Result<(FakeHttp, super::Server)> {
    let metadata = FakeHttp::start()?;
    let server = start(
        tree,
        &metadata,
        api,
        issuer,
        ca.to_str().context("CA path")?,
    )?;
    metadata.json(
        "/computeMetadata/v1/instance/service-accounts/default/token",
        200,
        &json!({"access_token": reviewer_token, "expires_in": 3599}).to_string(),
    )?;
    Ok((metadata, server))
}

fn delete_pod(namespace: &str, name: &str) -> Result<()> {
    kubectl(
        &[
            "-n",
            namespace,
            "delete",
            "pod",
            name,
            "--grace-period=0",
            "--force",
        ],
        None,
    )?;
    Ok(())
}

#[test]
#[ignore = "needs CTX_TEST_KUBE_CONFIG and CTX_TEST_KUBE_SIGNING_KEY for a disposable loopback cluster"]
fn session_identity_real_kubernetes_tokenreview() -> Result<()> {
    let tree = support::fixture_clone("real-kubernetes-session-auth")?;
    support::fetch_window(&tree)?;
    let ca = tree.parent().context("fixture root")?.join("api-ca.pem");
    let api = local_api(&ca)?;
    let reviewer_token = provision()?;
    let ada = pod_token("team-a", POD_AUDIENCE)?;
    let bea = pod_token("team-b", POD_AUDIENCE)?;
    let controls = controls(&ada)?;
    let (_metadata, server) = start_reviewed(&tree, &api, &controls.issuer, &ca, &reviewer_token)?;
    let addr = server.ingress_address()?;
    let relay = relay_bearer()?;
    let read_from = |token: &str, peer: &str| {
        server.post(
            addr,
            SEARCH,
            &json!({"argv":["search","cadence"]}),
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("X-Ctx-Relay-Authorization", &relay),
                ("X-Ctx-Session-Peer", peer),
            ],
        )
    };
    let read = |token: &str| read_from(token, ADDRESS_A);
    let put = |token: &str, peer: &str, path: &str, actor: &str| {
        server.post(
            addr,
            PUT,
            &json!({"path":path,"content":support::cited_record()}),
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("X-Ctx-Relay-Authorization", &relay),
                ("X-Ctx-Session-Peer", peer),
                ("Ctx-Actor", actor),
            ],
        )
    };
    let bare = support::remote_of(&tree)?;
    let head = || support::git(&bare, &["rev-parse", "refs/heads/main"]);
    let initial = head()?;
    let mismatch = put(&ada, ADDRESS_A, "decisions/first.md", "bea@example.com")?;
    assert_eq!(mismatch.status, 403, "{}", mismatch.body);
    assert_eq!(support::git(&tree, &["rev-parse", "HEAD"])?, initial);
    assert!(!tree.join("decisions/first.md").exists());
    assert_eq!(head()?, initial);
    let stolen = put(&bea, ADDRESS_A, "decisions/first.md", "bea@example.com")?;
    assert_eq!(stolen.status, 401, "{}", stolen.body);
    assert_eq!(head()?, initial);
    for (label, token) in &controls.rejected {
        let denied = read(token)?;
        assert_eq!(denied.status, 401, "{label}: {}", denied.body);
    }
    let signed = read(&controls.signed_control)?;
    assert_eq!(
        signed.status, 200,
        "the test signer must work: {}",
        signed.body
    );
    for (token, address, path, owner) in [
        (&ada, ADDRESS_A, "decisions/first.md", "ada"),
        (&bea, ADDRESS_B, "decisions/second.md", "bea"),
    ] {
        let email = format!("{owner}@example.com");
        let reply = put(token, address, path, &email)?;
        assert_eq!(reply.status, 200, "{}", reply.body);
        let result = read_from(token, address)?;
        assert_eq!(result.status, 200, "{}", result.body);
        assert!(
            result.text("stdout")?.contains("Keep the echo cadence"),
            "{}",
            result.body
        );
        assert_eq!(
            support::git(&bare, &["log", "-1", "--format=%ae", "--", path])?,
            email
        );
    }
    delete_pod("team-a", "worker")?;
    let deleted = read(&ada)?;
    assert_eq!(deleted.status, 401, "{}", deleted.body);
    assert_eq!(
        read_from(&bea, ADDRESS_B)?.status,
        200,
        "the other namespace lost access"
    );
    Ok(())
}
